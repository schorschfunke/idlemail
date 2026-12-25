use super::{
    MailSource,
    common::{Backoff, ImapConnection},
};
use crate::{
    config::ImapIdleSourceConfig,
    hub::{HubSourceChannel, Mail, MailAgent},
};
use async_std::{future::timeout, task};
use futures::{future::FutureExt, pin_mut, select};
use log::{debug, error, info, trace, warn};
use std::{thread, time::Duration};

pub struct ImapIdleSource {
    name: String,
    log_target: String,
    config: ImapIdleSourceConfig,
    worker: Option<thread::JoinHandle<()>>,
}
impl ImapIdleSource {
    pub fn new(name: String, config: &ImapIdleSourceConfig) -> Self {
        Self {
            log_target: format!("ImapIdle[{}]", name),
            name,
            config: config.clone(),
            worker: None,
        }
    }
}
impl MailAgent for ImapIdleSource {
    fn join(&mut self) {
        self.worker
            .take()
            .unwrap()
            .join()
            .expect("Thread exited with errors");
    }
}
/// Waits before the next reconnect attempt; returns true if the source was asked to stop meanwhile
fn backoff_sleep(channel: &HubSourceChannel, backoff: &mut Backoff) -> bool {
    channel.heartbeat();
    let delay = backoff.next_delay();
    matches!(
        channel.next_timeout(delay),
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected)
    )
}

impl MailSource for ImapIdleSource {
    fn is_finished(&self) -> bool {
        self.worker.as_ref().is_some_and(|w| w.is_finished())
    }
    fn heartbeat_timeout(&self) -> Option<Duration> {
        // an idle wait lasts up to renewinterval, plus reconnect backoff and scan time
        Some(
            Duration::from_secs(self.config.renewinterval * 2)
                + Backoff::MAX
                + Duration::from_secs(600),
        )
    }
    fn abandon(&mut self) {
        self.worker.take();
    }
    fn start(&mut self, channel: HubSourceChannel) {
        info!(target: &self.log_target, "Starting");
        trace!(target: &self.log_target, "Using Configuration:\n{:?}", self.config);

        let name = self.name.clone();
        let log_target = self.log_target.clone();
        let config = self.config.clone();

        self.worker = Some(thread::spawn(move || {
            let mut con = ImapConnection::new(
                config.server.clone(),
                config.port,
                config.auth.clone(),
                config.max_message_size,
                log_target.clone(),
            );

            let stop_future = channel.next().fuse();
            pin_mut!(stop_future);
            let mut backoff = Backoff::new();

            loop {
                if channel.is_closed() {
                    return;
                }
                channel.heartbeat();
                let mut unread_mails = Vec::new();
                let mut retry_scan = false;
                match task::block_on(con.iter_unseen_by_name(&config.path)) {
                    Ok(unseen_messages) => unseen_messages.for_each(|unseen_message| {
                        if let Ok((message_id, unseen_message)) = unseen_message {
                            if config.logging {
                                info!(
                                    target: &log_target,
                                    "Received IMAP message: source={}, mailbox={}, sequence_id={}, size={}",
                                    name,
                                    config.path,
                                    message_id,
                                    unseen_message.len()
                                );
                            }
                            match channel
                                .notify_new_mail(Mail::from_rfc822(name.clone(), unseen_message))
                            {
                                Ok(()) => unread_mails.push(message_id),
                                Err(e) => {
                                    warn!(
                                        target: &log_target,
                                        "Failed to persist received mail; leaving it on the IMAP server: {}",
                                        e
                                    );
                                    retry_scan = true;
                                }
                            }
                        }
                    }),
                    Err(e) => {
                        warn!(
                            target: &log_target,
                            "Failed to scan mailbox {}:\n{}",
                            config.path,
                            e
                        );
                    }
                }
                if !unread_mails.is_empty()
                    && let Err(e) =
                        task::block_on(con.acknowledge_mails(&unread_mails, !config.keep))
                {
                    warn!(
                        target: &log_target,
                        "Failed to acknowledge messages in mailbox\n{}", e
                    );
                    retry_scan = true;
                }
                if retry_scan {
                    if backoff_sleep(&channel, &mut backoff) {
                        info!(target: &log_target, "Stopping");
                        return;
                    }
                    continue;
                }

                loop {
                    // inner loop used only if something fails while entering IDLE state and we need to retry
                    debug!(
                        target: &log_target,
                        "Entering IMAP IDLE to wait for server notification"
                    );
                    match task::block_on(con.select(&config.path)) {
                        Ok(_) => {}
                        Err(e) => {
                            error!(
                                target: &log_target,
                                "Failed to enter IMAP IDLE state:\n{}",
                                e.backtrace()
                            );
                            // connection-lost errors should be handled by the connection, so this could
                            // be an authentication error, or a temporary unavailable server. Wait a bit and retry
                            if backoff_sleep(&channel, &mut backoff) {
                                info!(target: &log_target, "Stopping");
                                return;
                            }
                            continue;
                        }
                    }
                    let mut idle_handle = match task::block_on(con.idle()) {
                        Ok(idle_handle) => idle_handle,
                        Err(e) => {
                            error!(
                                target: &log_target,
                                "Failed to enter IMAP IDLE state:\n{}",
                                e.backtrace()
                            );
                            if backoff_sleep(&channel, &mut backoff) {
                                info!(target: &log_target, "Stopping");
                                return;
                            }
                            continue;
                        }
                    };
                    backoff.reset();
                    channel.heartbeat();
                    // dropping the StopSource interrupts idle, the variable thus needs a name.
                    let (idle_future, _stopsrc) =
                        idle_handle.wait_with_timeout(Duration::from_secs(config.renewinterval));

                    // async-imap resets its timeout on every server response (including "* OK Still here"
                    // keepalives), so the renew interval has to be enforced here
                    let idle_future =
                        timeout(Duration::from_secs(config.renewinterval), idle_future).fuse();
                    // await either a wake-up from the IMAP server, or a request to shutdown
                    pin_mut!(idle_future);
                    let should_exit = task::block_on(async {
                        select! {
                            _ = idle_future => false,
                            _ = stop_future => true,
                            complete => unreachable!()
                        }
                    });
                    if should_exit {
                        info!(target: &log_target, "Stopping");
                        return;
                    }
                    debug!(target: &log_target, "IDLE interrupted");
                    break; // no error -> go to outer loop to fetch mails and return to the IDLE state
                }
            }
        }));
    }
}
