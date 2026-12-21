use super::{MailSource, common::ImapConnection};
use crate::{
    config::ImapIdleSourceConfig,
    hub::{HubSourceChannel, Mail, MailAgent},
};
use async_std::task;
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
impl MailSource for ImapIdleSource {
    fn start(&mut self, channel: HubSourceChannel) {
        info!(target: &self.log_target, "Starting");
        trace!(target: &self.log_target, "Using Configuration:\n{:?}", self.config);

        let name = self.name.clone();
        let log_target = self.log_target.clone();
        let config = self.config.clone();

        self.worker = Some(thread::spawn(move || {
            let mut con =
                ImapConnection::new(config.server.clone(), config.port, config.auth.clone());

            let stop_future = channel.next().fuse();
            pin_mut!(stop_future);

            loop {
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
                    thread::sleep(Duration::from_secs(5));
                    continue;
                }

                loop {
                    // inner loop used only if something fails while entering IDLE state and we need to retry
                    debug!(
                        target: &log_target,
                        "Entering IMAP IDLE to wait for server notification"
                    );
                    match task::block_on(
                        con.run(|sess| task::block_on(sess.select(config.path.clone()))),
                    ) {
                        Ok(_) => {}
                        Err(e) => {
                            error!(
                                target: &log_target,
                                "Failed to enter IMAP IDLE state:\n{}",
                                e.backtrace()
                            );
                            // connection-lost errors should be handled by the connection, so this could
                            // be an authentication error, or a temporary unavailable server. Wait a bit and retry
                            thread::sleep(Duration::from_secs(5));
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
                            thread::sleep(Duration::from_secs(5));
                            continue;
                        }
                    };
                    // dropping the StopSource interrupts idle, the variable thus needs a name.
                    let (idle_future, _stopsrc) =
                        idle_handle.wait_with_timeout(Duration::from_secs(config.renewinterval));

                    // await either a wake-up from the IMAP server, or a request to shutdown
                    let idle_future = idle_future.fuse();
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
