use crate::{
    config::SQLiteRetryAgentConfig,
    hub::{Mail, MailAgent, RetryAgentMessage},
};
use log::{error, info, warn};
use rusqlite::{Connection, params};
use std::{
    sync::mpsc,
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use super::MailRetryAgent;

struct DueRetryMail {
    id: i64,
    dstname: String,
    mail_from_src: String,
    mail_data: Vec<u8>,
}

fn initialize_database(connection: &Connection) -> rusqlite::Result<()> {
    connection.execute_batch(
        "CREATE TABLE IF NOT EXISTS retry_mails (
            id INTEGER PRIMARY KEY,
            due_time INTEGER NOT NULL,
            dstname TEXT NOT NULL,
            mail_from_src TEXT NOT NULL,
            mail_data BLOB NOT NULL
        );
        CREATE INDEX IF NOT EXISTS retry_mails_due_time
            ON retry_mails (due_time, id);",
    )
}

fn store_mail(
    connection: &Connection,
    due_time: i64,
    dstname: &str,
    mail: &Mail,
) -> rusqlite::Result<()> {
    connection.execute(
        "INSERT INTO retry_mails (due_time, dstname, mail_from_src, mail_data)
         VALUES (?1, ?2, ?3, ?4)",
        params![due_time, dstname, mail.from_src, mail.data],
    )?;
    Ok(())
}

fn due_mails(connection: &Connection, now: i64) -> rusqlite::Result<Vec<DueRetryMail>> {
    let mut statement = connection.prepare(
        "SELECT id, dstname, mail_from_src, mail_data
         FROM retry_mails
         WHERE due_time <= ?1
         ORDER BY due_time, id",
    )?;
    let rows = statement.query_map([now], |row| {
        Ok(DueRetryMail {
            id: row.get(0)?,
            dstname: row.get(1)?,
            mail_from_src: row.get(2)?,
            mail_data: row.get(3)?,
        })
    })?;
    rows.collect()
}

pub struct SQLiteRetryAgent {
    log_target: String,
    config: SQLiteRetryAgentConfig,
    worker: Option<thread::JoinHandle<()>>,
}

impl SQLiteRetryAgent {
    pub fn new(config: &SQLiteRetryAgentConfig) -> Self {
        Self {
            log_target: "RetryAgent[SQLite]".to_string(),
            config: config.clone(),
            worker: None,
        }
    }
}

impl MailAgent for SQLiteRetryAgent {
    fn join(&mut self) {
        if let Some(worker) = self.worker.take() {
            worker.join().expect("Thread exited with errors");
        }
    }
}

impl MailRetryAgent for SQLiteRetryAgent {
    fn start(&mut self, channel: crate::hub::HubRetryAgentChannel) {
        let config = self.config.clone();
        let log_target = self.log_target.clone();

        self.worker = Some(thread::spawn(move || {
            info!(
                target: &log_target,
                "Opening retry database: {}", config.path
            );
            let connection = match Connection::open(&config.path) {
                Ok(connection) => connection,
                Err(e) => {
                    error!(
                        target: &log_target,
                        "Failed to open retry database {}: {}", config.path, e
                    );
                    return;
                }
            };
            if let Err(e) = initialize_database(&connection) {
                error!(
                    target: &log_target,
                    "Failed to initialize retry database {}: {}", config.path, e
                );
                return;
            }

            let mut suspended = false;
            loop {
                match channel.next_timeout(Duration::from_secs(1)) {
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    Ok(RetryAgentMessage::QueueMail { dstname, mail }) => {
                        let due_time = SystemTime::now()
                            .checked_add(Duration::from_secs(config.delay))
                            .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                            .and_then(|duration| i64::try_from(duration.as_secs()).ok());
                        match due_time {
                            Some(due_time) => {
                                info!(
                                    target: &log_target,
                                    "Queueing mail {} for retransmission in {}s",
                                    mail.hash,
                                    config.delay
                                );
                                if let Err(e) = store_mail(&connection, due_time, &dstname, &mail) {
                                    error!(
                                        target: &log_target,
                                        "Failed to store retry-mail {}: {}", mail.hash, e
                                    );
                                }
                            }
                            None => error!(
                                target: &log_target,
                                "Failed to calculate retry time for mail {}", mail.hash
                            ),
                        }
                    }
                    Ok(RetryAgentMessage::Suspend) => {
                        info!(target: &log_target, "Suspending");
                        suspended = true;
                        channel.confirm_suspension();
                    }
                }

                if !suspended {
                    let now = SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .ok()
                        .and_then(|duration| i64::try_from(duration.as_secs()).ok());
                    let Some(now) = now else {
                        error!(target: &log_target, "Failed to read current system time");
                        continue;
                    };
                    let mails = match due_mails(&connection, now) {
                        Ok(mails) => mails,
                        Err(e) => {
                            error!(
                                target: &log_target,
                                "Failed to read due retry-mails: {}", e
                            );
                            continue;
                        }
                    };
                    for retry_mail in mails {
                        let mail =
                            Mail::from_rfc822(retry_mail.mail_from_src, retry_mail.mail_data);
                        info!(
                            target: &log_target,
                            "Mail {} due for retransmission. Queueing.",
                            mail.hash
                        );
                        channel.notify_retry_mail(retry_mail.dstname, mail);
                        if let Err(e) = connection
                            .execute("DELETE FROM retry_mails WHERE id = ?1", [retry_mail.id])
                        {
                            warn!(
                                target: &log_target,
                                "Failed to delete retry-mail {}: {}",
                                retry_mail.id,
                                e
                            );
                        }
                    }
                }
            }
            info!(target: &log_target, "Stopping");
        }));
    }
}

#[cfg(test)]
mod tests {
    use super::{due_mails, initialize_database, store_mail};
    use crate::hub::Mail;
    use rusqlite::Connection;

    #[test]
    fn queued_mail_survives_database_reopen() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("retry.sqlite");

        {
            let connection = Connection::open(&path).unwrap();
            initialize_database(&connection).unwrap();
            store_mail(
                &connection,
                100,
                "destination",
                &Mail::from_rfc822("source".into(), b"message body".to_vec()),
            )
            .unwrap();
        }

        let connection = Connection::open(path).unwrap();
        initialize_database(&connection).unwrap();
        let stored = due_mails(&connection, 100).unwrap();
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].dstname, "destination");
        assert_eq!(stored[0].mail_from_src, "source");
        assert_eq!(stored[0].mail_data, b"message body");
    }
}
