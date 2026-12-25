use super::{
    MailSource,
    common::{ImapConnection, MailPath},
};
use crate::{
    config::ImapPollSourceConfig,
    hub::{HubSourceChannel, Mail, MailAgent},
};
use async_std::task;
use log::{debug, error, info, trace, warn};
use std::{sync::mpsc, thread, time::Duration};

pub struct ImapPollSource {
    name: String,
    log_target: String,
    config: ImapPollSourceConfig,
    worker: Option<thread::JoinHandle<()>>,
}
impl ImapPollSource {
    pub fn new(name: String, config: &ImapPollSourceConfig) -> Self {
        Self {
            log_target: format!("ImapPoll[{}]", name),
            name,
            config: config.clone(),
            worker: None,
        }
    }
}
impl MailAgent for ImapPollSource {
    fn join(&mut self) {
        self.worker
            .take()
            .unwrap()
            .join()
            .expect("Thread exited with errors");
    }
}
impl MailSource for ImapPollSource {
    fn is_finished(&self) -> bool {
        self.worker.as_ref().is_some_and(|w| w.is_finished())
    }
    fn heartbeat_timeout(&self) -> Option<Duration> {
        Some(Duration::from_secs(self.config.interval * 2 + 600))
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
            let con = ImapConnection::new(
                config.server.clone(),
                config.port,
                config.auth.clone(),
                config.max_message_size,
                log_target.clone(),
            );
            loop {
                channel.heartbeat();
                debug!(target: &log_target, "Polling for unread mails");
                match con.iter_mailboxes_recursive(None) {
                    Ok(mailboxes) => {
                        mailboxes.for_each(|mailbox| {
                            channel.heartbeat();
                            let mut unread_mails = Vec::new();
                            match task::block_on(con.iter_unseen(&mailbox)) {
                                Ok(unseen_messages) => unseen_messages.for_each(|unseen_message| {
                                    if let Ok((message_id, unseen_message)) = unseen_message {
                                        if config.logging {
                                            info!(
                                                target: &log_target,
                                                "Received IMAP message: source={}, mailbox={}, sequence_id={}, size={}",
                                                name,
                                                mailbox.path(),
                                                message_id,
                                                unseen_message.len()
                                            );
                                        }
                                        match channel.notify_new_mail(Mail::from_rfc822(
                                            name.clone(),
                                            unseen_message,
                                        )) {
                                            Ok(()) => unread_mails.push(message_id),
                                            Err(e) => warn!(
                                                target: &log_target,
                                                "Failed to persist received mail; leaving it on the IMAP server: {}",
                                                e
                                            ),
                                        }
                                    }
                                }),
                                Err(e) => {
                                    warn!(
                                        target: &log_target,
                                        "Failed to scan mailbox {}:\n{}",
                                        mailbox.path(),
                                        e
                                    );
                                }
                            }
                            if !unread_mails.is_empty()
                                && let Err(e) = task::block_on(
                                    con.acknowledge_mails(&unread_mails, !config.keep),
                                )
                            {
                                warn!(
                                    target: &log_target,
                                    "Failed to acknowledge messages in mailbox\n{}", e
                                );
                            }
                        });
                    }
                    Err(e) => {
                        error!(
                            target: &log_target,
                            "Failed to get recursive list of mailboxes to iterate\n{}",
                            e.backtrace()
                        );
                    }
                }

                // sleep until next poll is due - interrupt if requested to stop
                match channel.next_timeout(Duration::from_secs(config.interval)) {
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Err(mpsc::RecvTimeoutError::Disconnected) => break, // shutdown
                    _ => panic!(), // There currently are no SourceMessages
                }
            }
            info!(target: &log_target, "Stopping");
        }));
    }
}
