use super::{
    common::{ImapConnection, MailPath},
    MailSource,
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
    log_imap_mails: bool,
    worker: Option<thread::JoinHandle<()>>,
}
impl ImapPollSource {
    pub fn new(name: String, config: &ImapPollSourceConfig, log_imap_mails: bool) -> Self {
        Self {
            log_target: format!("ImapPoll[{}]", name),
            name,
            config: config.clone(),
            log_imap_mails,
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
    fn start(&mut self, channel: HubSourceChannel) {
        info!(target: &self.log_target, "Starting");
        trace!(target: &self.log_target, "Using Configuration:\n{:?}", self.config);

        let name = self.name.clone();
        let log_target = self.log_target.clone();
        let config = self.config.clone();
        let log_imap_mails = self.log_imap_mails;

        self.worker = Some(thread::spawn(move || {
            let con = ImapConnection::new(config.server.clone(), config.port, config.auth.clone());
            loop {
                debug!(target: &log_target, "Polling for unread mails");
                match con.iter_mailboxes_recursive(None) {
                    Ok(mailboxes) => {
                        mailboxes.for_each(|mailbox| {
                            let mut unread_mails = Vec::new();
                            match task::block_on(con.iter_unseen(&mailbox)) {
                                Ok(unseen_messages) => unseen_messages.for_each(|unseen_message| {
                                    if let Ok((message_id, unseen_message)) = unseen_message {
                                        if log_imap_mails {
                                            info!(
                                                target: &log_target,
                                                "Received IMAP message: source={}, mailbox={}, sequence_id={}, size={}",
                                                name,
                                                mailbox.path(),
                                                message_id,
                                                unseen_message.len()
                                            );
                                        }
                                        unread_mails.push(message_id);
                                        channel.notify_new_mail(Mail::from_rfc822(
                                            name.clone(),
                                            unseen_message,
                                        ));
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
                            if !config.keep && !unread_mails.is_empty() {
                                if let Err(e) = task::block_on(con.delete_mails(&unread_mails)) {
                                    warn!(
                                        target: &log_target,
                                        "Failed to deleted messages from mailbox\n{}", e
                                    );
                                }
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
