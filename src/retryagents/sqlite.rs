use crate::{
    config::SQLiteRetryAgentConfig,
    hub::{Mail, MailAgent, RetryAgentMessage, message_id},
};
use log::{error, info, warn};
use rusqlite::{Connection, params};
use std::{
    path::Path,
    sync::mpsc,
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use super::MailRetryAgent;

/// Matches the in-memory window of the hub
const DEDUP_TTL_SECS: i64 = 24 * 60 * 60;

struct DueRetryMail {
    id: i64,
    dstname: String,
    mail_from_src: String,
    mail_data: Vec<u8>,
}

fn probe(connection: &Connection) -> rusqlite::Result<()> {
    connection.query_row("SELECT count(*) FROM sqlite_master", [], |_| Ok(()))
}

fn open_encrypted(path: &str, key: &str) -> rusqlite::Result<Connection> {
    let connection = Connection::open(path)?;
    connection.pragma_update(None, "key", key)?;
    // Fails here (instead of later) if the key is wrong or the file is not encrypted
    probe(&connection)?;
    Ok(connection)
}

/// Encrypts an existing plaintext database in place via a verified temporary copy.
fn encrypt_plaintext_database(path: &str, key: &str) -> rusqlite::Result<()> {
    let temp_path = format!("{}.encrypting", path);
    let _ = std::fs::remove_file(&temp_path);
    {
        let plain = Connection::open(path)?;
        plain.execute("ATTACH DATABASE ?1 AS enc KEY ?2", params![temp_path, key])?;
        plain.query_row("SELECT sqlcipher_export('enc')", [], |_| Ok(()))?;
        plain.execute("DETACH DATABASE enc", [])?;
    }
    open_encrypted(&temp_path, key)?;
    std::fs::rename(&temp_path, path)
        .map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))
}

/// Writes a consistent copy of the database (same encryption as the source) and
/// atomically replaces `backup_path` once the copy has been verified.
fn backup_database(
    connection: &Connection,
    backup_path: &str,
    key: Option<&str>,
) -> rusqlite::Result<()> {
    let temp_path = format!("{}.tmp", backup_path);
    let io_err = |e: std::io::Error| rusqlite::Error::ToSqlConversionFailure(Box::new(e));
    if let Some(dir) = Path::new(backup_path).parent()
        && !dir.as_os_str().is_empty()
    {
        std::fs::create_dir_all(dir).map_err(io_err)?;
    }
    let _ = std::fs::remove_file(&temp_path);
    match key {
        Some(key) => {
            connection.execute(
                "ATTACH DATABASE ?1 AS backup KEY ?2",
                params![temp_path, key],
            )?;
            let exported =
                connection.query_row("SELECT sqlcipher_export('backup')", [], |_| Ok(()));
            connection.execute("DETACH DATABASE backup", [])?;
            exported?;
        }
        None => {
            connection.execute("VACUUM INTO ?1", params![temp_path])?;
        }
    }
    let copy = match key {
        Some(key) => open_encrypted(&temp_path, key)?,
        None => Connection::open(&temp_path)?,
    };
    let result: String = copy.query_row("PRAGMA integrity_check", [], |row| row.get(0))?;
    drop(copy);
    if result != "ok" {
        let _ = std::fs::remove_file(&temp_path);
        return Err(rusqlite::Error::ToSqlConversionFailure(
            format!("integrity check of backup failed: {}", result).into(),
        ));
    }
    std::fs::rename(&temp_path, backup_path).map_err(io_err)
}

fn is_corruption(error: &rusqlite::Error) -> bool {
    matches!(
        error,
        rusqlite::Error::SqliteFailure(failure, _)
            if matches!(
                failure.code,
                rusqlite::ErrorCode::DatabaseCorrupt | rusqlite::ErrorCode::NotADatabase
            )
    )
}

/// Opens, initializes and integrity-checks a database.
fn open_checked(path: &str, key: Option<&str>) -> rusqlite::Result<Connection> {
    let connection = open_database(path, key)?;
    initialize_database(&connection)?;
    let result: String = connection.query_row("PRAGMA quick_check", [], |row| row.get(0))?;
    if result != "ok" {
        return Err(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CORRUPT),
            Some(format!("quick_check failed: {}", result)),
        ));
    }
    Ok(connection)
}

/// Opens the retry database. If it is corrupt and a valid backup exists, the corrupt files are
/// set aside as `<path>.corrupt-<timestamp>*` and the backup is restored.
fn open_with_recovery(
    config: &SQLiteRetryAgentConfig,
    key: Option<&str>,
    log_target: &str,
) -> Result<Connection, String> {
    let error = match open_checked(&config.path, key) {
        Ok(connection) => return Ok(connection),
        Err(e) if is_corruption(&e) => e,
        Err(e) => return Err(e.to_string()),
    };
    let Some(backup_path) = config
        .backup_path
        .as_deref()
        .filter(|path| Path::new(path).exists())
    else {
        return Err(error.to_string());
    };
    error!(
        target: log_target,
        "Retry database {} is corrupt ({}); trying backup {}", config.path, error, backup_path
    );
    // Validate the backup in place first, so an unusable backup never replaces anything
    open_checked(backup_path, key).map_err(|e| {
        format!(
            "{}; backup {} is not usable either: {}",
            error, backup_path, e
        )
    })?;

    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    for suffix in ["", "-wal", "-shm"] {
        let from = format!("{}{}", config.path, suffix);
        if Path::new(&from).exists() {
            let to = format!("{}.corrupt-{}{}", config.path, timestamp, suffix);
            std::fs::rename(&from, &to)
                .map_err(|e| format!("Failed to set aside corrupt file {}: {}", from, e))?;
        }
    }
    std::fs::copy(backup_path, &config.path)
        .map_err(|e| format!("Failed to restore backup {}: {}", backup_path, e))?;
    let connection = open_checked(&config.path, key).map_err(|e| e.to_string())?;
    warn!(
        target: log_target,
        "Restored retry database {} from backup {}; mails received since that backup are lost, the corrupt files were kept as {}.corrupt-{}*",
        config.path, backup_path, config.path, timestamp
    );
    Ok(connection)
}

/// Writes a backup from a fresh connection, but only if the live database passes `quick_check`,
/// so a damaged database never replaces the last good backup.
fn emergency_backup(config: &SQLiteRetryAgentConfig, key: Option<&str>) -> Result<(), String> {
    let backup_path = config
        .backup_path
        .as_deref()
        .ok_or("backups are disabled")?;
    let connection = match key {
        Some(key) => open_encrypted(&config.path, key),
        None => Connection::open(&config.path),
    }
    .map_err(|e| e.to_string())?;
    connection
        .busy_timeout(Duration::from_secs(5))
        .map_err(|e| e.to_string())?;
    let result: String = connection
        .query_row("PRAGMA quick_check", [], |row| row.get(0))
        .map_err(|e| e.to_string())?;
    if result != "ok" {
        return Err(format!("database failed quick_check: {}", result));
    }
    backup_database(&connection, backup_path, key).map_err(|e| e.to_string())
}

/// On a panic anywhere in the process, tries to write one last backup (if backups are enabled
/// and the database is intact) before the default panic handling continues.
pub fn install_panic_backup(config: &SQLiteRetryAgentConfig, db_key: Option<String>) {
    if config.backup_path.is_none() {
        return;
    }
    let config = config.clone();
    let previous = std::panic::take_hook();
    let done = std::sync::atomic::AtomicBool::new(false);
    std::panic::set_hook(Box::new(move |info| {
        previous(info);
        // Only once, and never recursively if the backup itself panics
        if done.swap(true, std::sync::atomic::Ordering::SeqCst) {
            return;
        }
        match emergency_backup(&config, db_key.as_deref()) {
            Ok(()) => info!("Wrote emergency database backup after panic"),
            Err(e) => error!("Emergency database backup after panic failed: {}", e),
        }
    }));
}

fn run_backup(
    connection: &Connection,
    config: &SQLiteRetryAgentConfig,
    key: Option<&str>,
    log_target: &str,
) {
    let Some(backup_path) = &config.backup_path else {
        return;
    };
    match backup_database(connection, backup_path, key) {
        Ok(()) => info!(target: log_target, "Database backed up to {}", backup_path),
        Err(e) => error!(
            target: log_target,
            "Failed to back up database to {}: {}", backup_path, e
        ),
    }
}

fn open_database(path: &str, key: Option<&str>) -> rusqlite::Result<Connection> {
    let Some(key) = key else {
        return Connection::open(path);
    };
    match open_encrypted(path, key) {
        Err(err) => {
            let is_plaintext = Connection::open(path).and_then(|c| probe(&c)).is_ok();
            if !is_plaintext {
                return Err(err);
            }
            info!("Encrypting existing plaintext retry database {}", path);
            encrypt_plaintext_database(path, key)?;
            open_encrypted(path, key)
        }
        ok => ok,
    }
}

fn initialize_database(connection: &Connection) -> rusqlite::Result<()> {
    // WAL survives crashes better; FULL fsyncs each commit so an acknowledged mail is never lost.
    // journal_mode returns a row, so it must go through query_row. In-memory DBs report "memory".
    connection.query_row("PRAGMA journal_mode = WAL", [], |_| Ok(()))?;
    connection.pragma_update(None, "synchronous", "FULL")?;
    connection.busy_timeout(Duration::from_secs(5))?;
    connection.execute_batch(
        "CREATE TABLE IF NOT EXISTS retry_mails (
            id INTEGER PRIMARY KEY,
            due_time INTEGER NOT NULL,
            dstname TEXT NOT NULL,
            mail_from_src TEXT NOT NULL,
            mail_data BLOB NOT NULL,
            status TEXT NOT NULL DEFAULT 'pending'
        );",
    )?;
    let has_status: bool = connection
        .prepare("PRAGMA table_info(retry_mails)")?
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<rusqlite::Result<Vec<_>>>()?
        .iter()
        .any(|column| column == "status");
    if !has_status {
        connection.execute(
            "ALTER TABLE retry_mails ADD COLUMN status TEXT NOT NULL DEFAULT 'pending'",
            [],
        )?;
    }
    let has_message_id: bool = connection
        .prepare("PRAGMA table_info(retry_mails)")?
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<rusqlite::Result<Vec<_>>>()?
        .iter()
        .any(|column| column == "message_id");
    if !has_message_id {
        connection.execute("ALTER TABLE retry_mails ADD COLUMN message_id TEXT", [])?;
    }
    connection.execute_batch(
        "CREATE TABLE IF NOT EXISTS delivered_mails (
            message_id TEXT NOT NULL,
            dstname TEXT NOT NULL,
            delivered_at INTEGER NOT NULL,
            PRIMARY KEY (message_id, dstname)
        );
        CREATE INDEX IF NOT EXISTS retry_mails_message_id
            ON retry_mails (message_id, dstname);
        CREATE INDEX IF NOT EXISTS retry_mails_due_time
            ON retry_mails (status, due_time, id);",
    )?;
    connection.execute(
        "UPDATE retry_mails SET status = 'pending' WHERE status = 'sending'",
        [],
    )?;
    Ok(())
}

fn store_mail(
    connection: &Connection,
    due_time: i64,
    dstname: &str,
    mail: &Mail,
) -> rusqlite::Result<()> {
    connection.execute(
        "INSERT INTO retry_mails (due_time, dstname, mail_from_src, mail_data, message_id)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![
            due_time,
            dstname,
            mail.from_src,
            mail.data,
            message_id(&mail.data)
        ],
    )?;
    Ok(())
}

fn queue_incoming_mail(
    connection: &mut Connection,
    dstnames: &[String],
    mail: &Mail,
    now: i64,
) -> rusqlite::Result<()> {
    let transaction = connection.transaction()?;
    let id = message_id(&mail.data);
    for dstname in dstnames {
        // Already queued, or delivered before a restart: skip instead of delivering twice
        if let Some(id) = &id {
            let known: bool = transaction.query_row(
                "SELECT EXISTS (SELECT 1 FROM delivered_mails WHERE message_id = ?1 AND dstname = ?2)
                     OR EXISTS (SELECT 1 FROM retry_mails WHERE message_id = ?1 AND dstname = ?2)",
                params![id, dstname],
                |row| row.get(0),
            )?;
            if known {
                continue;
            }
        }
        transaction.execute(
            "INSERT INTO retry_mails (due_time, dstname, mail_from_src, mail_data, status, message_id)
             VALUES (?1, ?2, ?3, ?4, 'pending', ?5)",
            params![now, dstname, mail.from_src, mail.data, id],
        )?;
    }
    transaction.commit()
}

/// Removes a delivered mail from the queue and remembers its Message-ID for `DEDUP_TTL_SECS`.
fn mark_delivered(connection: &mut Connection, id: i64, now: i64) -> rusqlite::Result<()> {
    let transaction = connection.transaction()?;
    transaction.execute(
        "INSERT OR REPLACE INTO delivered_mails (message_id, dstname, delivered_at)
         SELECT message_id, dstname, ?2 FROM retry_mails WHERE id = ?1 AND message_id IS NOT NULL",
        params![id, now],
    )?;
    transaction.execute("DELETE FROM retry_mails WHERE id = ?1", [id])?;
    transaction.execute(
        "DELETE FROM delivered_mails WHERE delivered_at < ?1",
        [now - DEDUP_TTL_SECS],
    )?;
    transaction.commit()
}

fn due_mails(connection: &mut Connection, now: i64) -> rusqlite::Result<Vec<DueRetryMail>> {
    let transaction = connection.transaction()?;
    let mut statement = transaction.prepare(
        "SELECT id, dstname, mail_from_src, mail_data
         FROM retry_mails
         WHERE due_time <= ?1 AND status = 'pending'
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
    let mails = rows.collect::<rusqlite::Result<Vec<_>>>()?;
    drop(statement);
    for mail in &mails {
        transaction.execute(
            "UPDATE retry_mails SET status = 'sending' WHERE id = ?1",
            [mail.id],
        )?;
    }
    transaction.commit()?;
    Ok(mails)
}

fn reject_queue_messages(channel: &crate::hub::HubRetryAgentChannel, reason: &str) {
    loop {
        match channel.next_timeout(Duration::from_secs(1)) {
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Ok(RetryAgentMessage::QueueIncomingMail { persisted, .. }) => {
                let _ = persisted.send(Err(reason.to_string()));
            }
            Ok(RetryAgentMessage::Suspend) => channel.confirm_suspension(),
            Ok(_) => {}
        }
    }
}

pub struct SQLiteRetryAgent {
    log_target: String,
    config: SQLiteRetryAgentConfig,
    db_key: Option<String>,
    worker: Option<thread::JoinHandle<()>>,
}

impl SQLiteRetryAgent {
    pub fn new(config: &SQLiteRetryAgentConfig, db_key: Option<String>) -> Self {
        Self {
            log_target: "RetryAgent[SQLite]".to_string(),
            config: config.clone(),
            db_key,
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
        let db_key = self.db_key.clone();
        let log_target = self.log_target.clone();

        self.worker = Some(thread::spawn(move || {
            info!(
                target: &log_target,
                "Opening retry database: {}", config.path
            );
            let parent = Path::new(&config.path).parent();
            let dir_result = match parent {
                Some(dir) if !dir.as_os_str().is_empty() => std::fs::create_dir_all(dir),
                _ => Ok(()),
            };
            let mut connection = match dir_result
                .map_err(|e| e.to_string())
                .and_then(|_| open_with_recovery(&config, db_key.as_deref(), &log_target))
            {
                Ok(connection) => connection,
                Err(e) => {
                    let reason = format!("Failed to open retry database {}: {}", config.path, e);
                    error!(
                        target: &log_target,
                        "{}", reason
                    );
                    reject_queue_messages(&channel, &reason);
                    return;
                }
            };

            let backup_interval = Duration::from_secs(config.backup_interval.max(1));
            let mut last_backup = Instant::now();
            let mut suspended = false;
            loop {
                if config.backup_path.is_some() && last_backup.elapsed() >= backup_interval {
                    last_backup = Instant::now();
                    run_backup(&connection, &config, db_key.as_deref(), &log_target);
                }
                match channel.next_timeout(Duration::from_secs(1)) {
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    Ok(RetryAgentMessage::QueueIncomingMail {
                        dstnames,
                        mail,
                        persisted,
                    }) => {
                        let now = SystemTime::now()
                            .duration_since(UNIX_EPOCH)
                            .ok()
                            .and_then(|duration| i64::try_from(duration.as_secs()).ok());
                        let result = match now {
                            Some(now) => {
                                queue_incoming_mail(&mut connection, &dstnames, &mail, now)
                                    .map_err(|e| format!("Failed to store mail: {}", e))
                            }
                            None => Err("Failed to read current system time".to_string()),
                        };
                        if let Err(e) = &result {
                            error!(target: &log_target, "{}", e);
                        }
                        let _ = persisted.send(result);
                    }
                    Ok(RetryAgentMessage::QueueMail { dstname, mail }) => {
                        let due_time = SystemTime::now()
                            .checked_add(Duration::from_secs(config.delay))
                            .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                            .and_then(|duration| i64::try_from(duration.as_secs()).ok());
                        match due_time {
                            Some(due_time) => {
                                if config.logging {
                                    info!(
                                        target: &log_target,
                                        "Queueing mail {} for retransmission in {}s",
                                        mail.hash,
                                        config.delay
                                    );
                                }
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
                    Ok(RetryAgentMessage::MailDelivered { id }) => {
                        let now = SystemTime::now()
                            .duration_since(UNIX_EPOCH)
                            .ok()
                            .and_then(|duration| i64::try_from(duration.as_secs()).ok())
                            .unwrap_or(0);
                        if let Err(e) = mark_delivered(&mut connection, id, now) {
                            error!(target: &log_target, "Failed to remove delivered mail {}: {}", id, e);
                        }
                    }
                    Ok(RetryAgentMessage::MailPermanentlyFailed { id }) => {
                        if let Err(e) = connection.execute(
                            "UPDATE retry_mails SET status = 'failed' WHERE id = ?1",
                            [id],
                        ) {
                            error!(
                                target: &log_target,
                                "Failed to retain permanently failed mail {}: {}",
                                id,
                                e
                            );
                        }
                    }
                    Ok(RetryAgentMessage::RetryQueuedMail { id }) => {
                        let due_time = SystemTime::now()
                            .checked_add(Duration::from_secs(config.delay))
                            .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                            .and_then(|duration| i64::try_from(duration.as_secs()).ok());
                        if let Some(due_time) = due_time
                            && let Err(e) = connection.execute(
                                "UPDATE retry_mails SET due_time = ?1, status = 'pending' WHERE id = ?2",
                                params![due_time, id],
                            )
                        {
                            error!(target: &log_target, "Failed to schedule retry for mail {}: {}", id, e);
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
                    let mails = match due_mails(&mut connection, now) {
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
                        let mut mail =
                            Mail::from_rfc822(retry_mail.mail_from_src, retry_mail.mail_data);
                        mail.queue_id = Some(retry_mail.id);
                        if config.logging {
                            info!(
                                target: &log_target,
                                "Mail {} due for delivery. Queueing.",
                                mail.hash
                            );
                        }
                        channel.notify_retry_mail(retry_mail.dstname, mail);
                    }
                }
            }
            // Final backup on orderly shutdown: all in-flight deliveries have been recorded by now
            run_backup(&connection, &config, db_key.as_deref(), &log_target);
            info!(target: &log_target, "Stopping");
        }));
    }
}

#[cfg(test)]
mod tests {
    use super::{
        backup_database, due_mails, initialize_database, mark_delivered, open_database,
        open_with_recovery, queue_incoming_mail, store_mail,
    };
    use crate::{config::SQLiteRetryAgentConfig, hub::Mail};
    use rusqlite::Connection;

    fn test_config(directory: &std::path::Path, backup: &str) -> SQLiteRetryAgentConfig {
        SQLiteRetryAgentConfig {
            delay: 1,
            path: directory.join("live.sqlite").to_str().unwrap().into(),
            logging: false,
            backup_path: Some(directory.join(backup).to_str().unwrap().into()),
            backup_interval: 3600,
        }
    }

    #[test]
    fn backup_creates_missing_directory() {
        let directory = tempfile::tempdir().unwrap();
        let connection = Connection::open_in_memory().unwrap();
        initialize_database(&connection).unwrap();
        let backup = directory.path().join("new/dir/backup.sqlite");

        backup_database(&connection, backup.to_str().unwrap(), None).unwrap();

        assert!(backup.exists());
    }

    #[test]
    fn corrupt_database_is_restored_from_backup() {
        let directory = tempfile::tempdir().unwrap();
        let config = test_config(directory.path(), "backup.sqlite");
        let backup = config.backup_path.clone().unwrap();
        {
            let mut connection = open_with_recovery(&config, None, "test").unwrap();
            let mail = Mail::from_rfc822("source".into(), b"message body".to_vec());
            queue_incoming_mail(&mut connection, &["d".into()], &mail, 100).unwrap();
            backup_database(&connection, &backup, None).unwrap();
        }
        std::fs::write(&config.path, vec![0x42u8; 8192]).unwrap();
        let _ = std::fs::remove_file(format!("{}-wal", config.path));
        let _ = std::fs::remove_file(format!("{}-shm", config.path));

        let mut restored = open_with_recovery(&config, None, "test").unwrap();
        assert_eq!(due_mails(&mut restored, 100).unwrap().len(), 1);
        assert!(std::fs::read_dir(directory.path()).unwrap().any(|e| {
            e.unwrap()
                .file_name()
                .to_string_lossy()
                .contains(".corrupt-")
        }));
    }

    #[test]
    fn emergency_backup_requires_an_intact_database() {
        let directory = tempfile::tempdir().unwrap();
        let config = test_config(directory.path(), "backup.sqlite");
        let backup = config.backup_path.clone().unwrap();
        {
            let mut connection = open_with_recovery(&config, None, "test").unwrap();
            let mail = Mail::from_rfc822("source".into(), b"message body".to_vec());
            queue_incoming_mail(&mut connection, &["d".into()], &mail, 100).unwrap();
        }

        super::emergency_backup(&config, None).unwrap();
        let mut restored = open_database(&backup, None).unwrap();
        assert_eq!(due_mails(&mut restored, 100).unwrap().len(), 1);
        drop(restored);

        let good_backup = std::fs::read(&backup).unwrap();
        std::fs::write(&config.path, vec![0x42u8; 8192]).unwrap();
        let _ = std::fs::remove_file(format!("{}-wal", config.path));
        let _ = std::fs::remove_file(format!("{}-shm", config.path));
        assert!(super::emergency_backup(&config, None).is_err());
        assert_eq!(std::fs::read(&backup).unwrap(), good_backup);
    }

    #[test]
    fn corrupt_database_without_usable_backup_is_left_untouched() {
        let directory = tempfile::tempdir().unwrap();
        let config = test_config(directory.path(), "missing.sqlite");
        std::fs::write(&config.path, vec![0x42u8; 8192]).unwrap();

        assert!(open_with_recovery(&config, None, "test").is_err());
        assert_eq!(std::fs::read(&config.path).unwrap(), vec![0x42u8; 8192]);
    }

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

        let mut connection = Connection::open(path).unwrap();
        initialize_database(&connection).unwrap();
        let stored = due_mails(&mut connection, 100).unwrap();
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].dstname, "destination");
        assert_eq!(stored[0].mail_from_src, "source");
        assert_eq!(stored[0].mail_data, b"message body");
    }

    #[test]
    fn existing_retry_database_is_migrated_without_losing_queued_mail() {
        let connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch(
                "CREATE TABLE retry_mails (
                    id INTEGER PRIMARY KEY,
                    due_time INTEGER NOT NULL,
                    dstname TEXT NOT NULL,
                    mail_from_src TEXT NOT NULL,
                    mail_data BLOB NOT NULL
                );
                INSERT INTO retry_mails (due_time, dstname, mail_from_src, mail_data)
                VALUES (100, 'destination', 'source', X'6D65737361676520626F6479');",
            )
            .unwrap();

        initialize_database(&connection).unwrap();
        let mut connection = connection;
        let stored = due_mails(&mut connection, 100).unwrap();
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].mail_data, b"message body");
    }

    #[test]
    fn incoming_mail_remains_queued_until_delivery_is_confirmed() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("queue.sqlite");
        let mail = Mail::from_rfc822("source".into(), b"message body".to_vec());
        let dstnames = vec!["destination-a".into(), "destination-b".into()];

        {
            let mut connection = Connection::open(&path).unwrap();
            initialize_database(&connection).unwrap();
            queue_incoming_mail(&mut connection, &dstnames, &mail, 100).unwrap();

            let due = due_mails(&mut connection, 100).unwrap();
            assert_eq!(due.len(), 2);
            assert!(due.iter().all(|mail| mail.mail_data == b"message body"));
            assert!(due_mails(&mut connection, 100).unwrap().is_empty());
        }

        let mut connection = Connection::open(&path).unwrap();
        initialize_database(&connection).unwrap();
        let recovered = due_mails(&mut connection, 100).unwrap();
        assert_eq!(recovered.len(), 2);

        connection
            .execute("DELETE FROM retry_mails WHERE id = ?1", [recovered[0].id])
            .unwrap();
        assert_eq!(
            connection
                .query_row("SELECT COUNT(*) FROM retry_mails", [], |row| row
                    .get::<_, i64>(0))
                .unwrap(),
            1
        );
    }

    #[test]
    fn duplicate_message_id_is_not_queued_again_even_after_delivery() {
        let mut connection = Connection::open_in_memory().unwrap();
        initialize_database(&connection).unwrap();
        let mail = Mail::from_rfc822("source".into(), b"Message-ID: <a@b>\r\n\r\nbody".to_vec());
        let dst = ["d".to_string()];

        queue_incoming_mail(&mut connection, &dst, &mail, 100).unwrap();
        queue_incoming_mail(&mut connection, &dst, &mail, 100).unwrap();
        let queued = due_mails(&mut connection, 100).unwrap();
        assert_eq!(queued.len(), 1);

        mark_delivered(&mut connection, queued[0].id, 100).unwrap();
        queue_incoming_mail(&mut connection, &dst, &mail, 101).unwrap();
        assert!(due_mails(&mut connection, 101).unwrap().is_empty());

        // Forgotten after the TTL, e.g. when another mail is delivered later
        let other = Mail::from_rfc822("source".into(), b"Message-ID: <c@d>\r\n\r\nx".to_vec());
        queue_incoming_mail(&mut connection, &dst, &other, 100).unwrap();
        let queued = due_mails(&mut connection, 100).unwrap();
        mark_delivered(
            &mut connection,
            queued[0].id,
            100 + super::DEDUP_TTL_SECS + 1,
        )
        .unwrap();
        queue_incoming_mail(&mut connection, &dst, &mail, 200).unwrap();
        assert_eq!(due_mails(&mut connection, 200).unwrap().len(), 1);
    }

    #[test]
    fn backup_contains_queued_mail_and_honors_encryption() {
        let directory = tempfile::tempdir().unwrap();
        for key in [None, Some("secret")] {
            let path = directory.path().join("live.sqlite");
            let backup = directory.path().join("backup.sqlite");
            let _ = std::fs::remove_file(&path);
            let mut connection = open_database(path.to_str().unwrap(), key).unwrap();
            initialize_database(&connection).unwrap();
            let mail = Mail::from_rfc822("source".into(), b"message body".to_vec());
            queue_incoming_mail(&mut connection, &["destination".into()], &mail, 100).unwrap();

            backup_database(&connection, backup.to_str().unwrap(), key).unwrap();

            let mut restored = open_database(backup.to_str().unwrap(), key).unwrap();
            assert_eq!(due_mails(&mut restored, 100).unwrap().len(), 1);
            if key.is_some() {
                assert!(
                    Connection::open(&backup)
                        .and_then(|c| super::probe(&c))
                        .is_err()
                );
            }
        }
    }

    #[test]
    fn permanent_failures_are_retained_without_being_retried() {
        let mut connection = Connection::open_in_memory().unwrap();
        initialize_database(&connection).unwrap();
        let mail = Mail::from_rfc822("source".into(), b"message body".to_vec());
        queue_incoming_mail(&mut connection, &["destination".into()], &mail, 100).unwrap();
        let queued = due_mails(&mut connection, 100).unwrap();

        connection
            .execute(
                "UPDATE retry_mails SET status = 'failed' WHERE id = ?1",
                [queued[0].id],
            )
            .unwrap();

        assert!(due_mails(&mut connection, 100).unwrap().is_empty());
        assert_eq!(
            connection
                .query_row("SELECT COUNT(*) FROM retry_mails", [], |row| row
                    .get::<_, i64>(0))
                .unwrap(),
            1
        );
    }

    #[test]
    fn plaintext_database_is_encrypted_automatically() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("plain.sqlite");
        let path = path.to_str().unwrap();
        {
            let connection = Connection::open(path).unwrap();
            initialize_database(&connection).unwrap();
            connection
                .execute(
                    "INSERT INTO retry_mails (due_time, dstname, mail_from_src, mail_data) VALUES (1, 'd', 's', x'00')",
                    [],
                )
                .unwrap();
        }

        let connection = open_database(path, Some("key")).unwrap();
        let count: i64 = connection
            .query_row("SELECT count(*) FROM retry_mails", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 1);
        drop(connection);
        assert!(
            Connection::open(path)
                .unwrap()
                .prepare("SELECT 1 FROM retry_mails")
                .is_err()
        );
        assert!(open_database(path, Some("other")).is_err());
    }

    #[test]
    fn encrypted_database_requires_the_key() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("enc.sqlite");
        let path = path.to_str().unwrap();
        let connection = open_database(path, Some("right")).unwrap();
        initialize_database(&connection).unwrap();
        drop(connection);

        assert!(open_database(path, Some("wrong")).is_err());
        assert!(
            open_database(path, None)
                .unwrap()
                .prepare("SELECT 1 FROM retry_mails")
                .is_err()
        );
        assert!(open_database(path, Some("right")).is_ok());
    }
}
