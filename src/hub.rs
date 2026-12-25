use super::config::{ConfigContainer, DestinationConfig, SourceConfig};
use crate::config::FilterRoute;
use crate::filters::{self, MailFilter, Verdict};
use crate::systemd;
use crate::{
    destinations::{
        MailDestination, exec::ExecDestination, smtp::SmtpDestination, testdst::TestDestination,
    },
    retryagents::{MailRetryAgent, sqlite::SQLiteRetryAgent},
    sources::{
        MailSource, imap_idle::ImapIdleSource, imap_poll::ImapPollSource, testsrc::TestSource,
    },
};
use async_std::{channel as async_mpsc, future::timeout as await_timeout, task};
use log::{info, warn};
use mpsc::RecvError;
use std::{
    collections::{HashMap, hash_map::DefaultHasher},
    hash::{Hash, Hasher},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
        mpsc,
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

/// How often the hub checks whether the source workers are still healthy
const SUPERVISE_INTERVAL: Duration = Duration::from_secs(10);

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[derive(Clone, Debug)]
pub struct Mail {
    pub from_src: String,
    pub data: Vec<u8>,
    pub hash: String,
    pub queue_id: Option<i64>,
}
impl Mail {
    pub fn from_rfc822(srcname: String, body: Vec<u8>) -> Self {
        let mut hasher = DefaultHasher::new();
        body.hash(&mut hasher);
        Self {
            from_src: srcname,
            data: body,
            hash: hasher.finish().to_string(),
            queue_id: None,
        }
    }
}

pub enum HubMessage {
    NewMail {
        srcname: String,
        mail: Mail,
        persisted: mpsc::SyncSender<Result<(), String>>,
    },
    RetryMail {
        dstname: String,
        mail: Mail,
    },
    SendingMailFailed {
        dstname: String,
        mail: Mail,
    },
    SendingMailSucceeded {
        mail: Mail,
    },
    SendingMailPermanentlyFailed {
        mail: Mail,
    },
    Shutdown,
    /// Message sent by the RetryAgent to confirm successfull suspension
    RetryAgentSuspended,
}
/// The source must wait longer than the hub waits for SQLite, otherwise the source gives up
/// on mails that are (or are about to be) stored, leaving them on the IMAP server as well.
/// The hub runs filters (e.g. rspamd, default timeout 30s) before persisting, so this must exceed those.
const SQLITE_PERSIST_TIMEOUT: Duration = Duration::from_secs(15);
const HUB_PERSIST_TIMEOUT: Duration = Duration::from_secs(120);
/// How long a delivered Message-ID is remembered to suppress duplicates from other sources
const DEDUP_TTL: Duration = Duration::from_secs(24 * 60 * 60);

/// Extracts the Message-ID header value (unfolded) from the header section of a mail.
pub(crate) fn message_id(data: &[u8]) -> Option<String> {
    let mut found: Option<String> = None;
    for line in data.split(|&b| b == b'\n') {
        let line = String::from_utf8_lossy(line);
        let line = line.trim_end_matches('\r');
        if line.is_empty() {
            break;
        }
        if let Some(value) = found.as_mut() {
            if line.starts_with([' ', '\t']) {
                value.push_str(line.trim());
                continue;
            }
            break;
        }
        if let Some((name, value)) = line.split_once(':')
            && name.eq_ignore_ascii_case("message-id")
        {
            found = Some(value.trim().to_owned());
        }
    }
    found.filter(|id| !id.is_empty())
}

/// Remembers which Message-ID was queued for which destination, so the same mail arriving
/// through several sources (e.g. one filtered, one not) is only delivered once per destination.
#[derive(Default)]
struct DeliveryDedup {
    seen: HashMap<(String, String), Instant>,
}
impl DeliveryDedup {
    /// Returns the destinations that did not receive this mail yet, and remembers them.
    fn claim(&mut self, data: &[u8], dstnames: Vec<String>) -> Vec<String> {
        let Some(id) = message_id(data) else {
            return dstnames;
        };
        let now = Instant::now();
        self.seen
            .retain(|_, at| now.duration_since(*at) < DEDUP_TTL);
        dstnames
            .into_iter()
            .filter(|dst| self.seen.insert((id.clone(), dst.clone()), now).is_none())
            .collect()
    }
    /// Forgets a claim, if queueing the mail failed and the source will deliver it again.
    fn release(&mut self, data: &[u8], dstnames: &[String]) {
        if let Some(id) = message_id(data) {
            for dst in dstnames {
                self.seen.remove(&(id.clone(), dst.clone()));
            }
        }
    }
}

pub struct HubChannel {
    sender: mpsc::Sender<HubMessage>,
    recv: mpsc::Receiver<HubMessage>,
    destinations: HashMap<String, mpsc::Sender<DestinationMessage>>,
    sources: HashMap<String, async_mpsc::Sender<SourceMessage>>,
    source_heartbeats: HashMap<String, Arc<AtomicU64>>,
    retryagent_sender: Option<mpsc::Sender<RetryAgentMessage>>,
    retryagent_recv: Option<mpsc::Receiver<RetryAgentMessage>>,
}
impl HubChannel {
    pub fn new() -> Self {
        let (main_sender, main_recv) = mpsc::channel();
        let (retryagent_sender, retryagent_recv) = mpsc::channel();
        Self {
            sender: main_sender,
            recv: main_recv,
            destinations: HashMap::new(),
            sources: HashMap::new(),
            source_heartbeats: HashMap::new(),
            retryagent_sender: Some(retryagent_sender),
            retryagent_recv: Some(retryagent_recv),
        }
    }

    pub fn next(&self) -> HubMessage {
        self.recv.recv().unwrap()
    }
    pub fn next_timeout(&self, timeout: Duration) -> Option<HubMessage> {
        self.recv.recv_timeout(timeout).ok()
    }
    /// Seconds since the source last reported a sign of life
    pub fn source_heartbeat_age(&self, name: &str) -> Option<u64> {
        let last = self.source_heartbeats.get(name)?.load(Ordering::Relaxed);
        Some(unix_now().saturating_sub(last))
    }
    pub fn try_next(&self) -> Option<HubMessage> {
        self.recv.try_recv().ok()
    }

    pub fn queue_mail_for_sending(&self, dstname: &str, mail: Mail) -> Result<(), ()> {
        let dst_comm = self.destinations.get(dstname).ok_or(())?;
        dst_comm
            .send(DestinationMessage::Mail { mail })
            .map_err(|_| ())
    }

    pub fn queue_mail_for_retry(&self, dstname: String, mail: Mail) {
        if self
            .retryagent_sender
            .as_ref()
            .unwrap()
            .send(RetryAgentMessage::QueueMail { dstname, mail })
            .is_err()
        {
            warn!(target: "HubChannel", "Failed to queue mail for retransmission; SQLite RetryAgent unavailable.");
        }
    }

    fn queue_new_mail(&self, dstnames: Vec<String>, mail: Mail) -> Result<(), String> {
        let (persisted, receiver) = mpsc::sync_channel(0);
        self.retryagent_sender
            .as_ref()
            .ok_or_else(|| "Retry agent is not running".to_string())?
            .send(RetryAgentMessage::QueueIncomingMail {
                dstnames,
                mail,
                persisted,
            })
            .map_err(|e| format!("Failed to queue mail in SQLite: {}", e))?;
        let started = Instant::now();
        let result = receiver
            .recv_timeout(SQLITE_PERSIST_TIMEOUT)
            .map_err(|e| format!("Timed out waiting for SQLite queue: {}", e));
        if started.elapsed() > Duration::from_secs(1) {
            warn!(target: "HubChannel", "SQLite queue took {:?} to persist a mail", started.elapsed());
        }
        result?
    }

    fn update_queued_mail(&self, id: i64, outcome: QueuedMailOutcome) {
        let message = match outcome {
            QueuedMailOutcome::Delivered => RetryAgentMessage::MailDelivered { id },
            QueuedMailOutcome::Retry => RetryAgentMessage::RetryQueuedMail { id },
            QueuedMailOutcome::PermanentlyFailed => RetryAgentMessage::MailPermanentlyFailed { id },
        };
        if self
            .retryagent_sender
            .as_ref()
            .is_none_or(|sender| sender.send(message).is_err())
        {
            warn!(target: "HubChannel", "Failed to update SQLite delivery queue for mail {}", id);
        }
    }

    pub fn shutdown_sources(&mut self) {
        info!(target: "HubChannel", "Signaling shutdown to sources");
        self.sources.clear();
    }
    pub fn shutdown_destinations(&mut self) {
        info!(target: "HubChannel", "Signaling shutdown to destinations");
        self.destinations.clear();
    }
    pub fn suspend_retryagent(&mut self) {
        info!(target: "HubChannel", "Suspending retryagent");
        let _ = self
            .retryagent_sender
            .as_ref()
            .unwrap()
            .send(RetryAgentMessage::Suspend);
    }
    pub fn shutdown_retryagent(&mut self) {
        info!(target: "HubChannel", "Signaling shutdown to retryagent");
        drop(self.retryagent_sender.take());
    }

    pub fn get_stop_channel(&self) -> HubStopSender {
        HubStopSender {
            sender: self.sender.clone(),
        }
    }
    pub fn get_destination_channel(&mut self, name: String) -> HubDestinationChannel {
        let (dst_send, dst_recv) = mpsc::channel();
        self.destinations.insert(name.clone(), dst_send);
        HubDestinationChannel {
            name,
            sender: self.sender.clone(),
            recv: dst_recv,
        }
    }
    pub fn get_source_channel(&mut self, name: String) -> HubSourceChannel {
        let (src_send, src_recv) = async_mpsc::bounded(1);
        // replacing a previous sender closes the channel of a previous (abandoned) worker
        self.sources.insert(name.clone(), src_send);
        let heartbeat = Arc::new(AtomicU64::new(unix_now()));
        self.source_heartbeats
            .insert(name.clone(), heartbeat.clone());
        HubSourceChannel {
            heartbeat,
            name,
            sender: self.sender.clone(),
            recv: src_recv,
        }
    }
    pub fn get_retryagent_channel(&mut self) -> HubRetryAgentChannel {
        HubRetryAgentChannel {
            sender: self.sender.clone(),
            recv: self.retryagent_recv.take().unwrap(),
        }
    }
}

pub struct HubStopSender {
    pub(crate) sender: mpsc::Sender<HubMessage>,
}
impl HubStopSender {
    pub fn stop(&self) {
        self.sender.send(HubMessage::Shutdown).unwrap();
    }
}

pub enum DestinationMessage {
    Mail { mail: Mail },
}
pub struct HubDestinationChannel {
    pub(crate) name: String,
    pub(crate) sender: mpsc::Sender<HubMessage>,
    pub(crate) recv: mpsc::Receiver<DestinationMessage>,
}
impl HubDestinationChannel {
    pub fn next(&self) -> Result<DestinationMessage, RecvError> {
        self.recv.recv()
    }

    pub fn notify_failed_send(&self, mail: Mail) {
        self.sender
            .send(HubMessage::SendingMailFailed {
                dstname: self.name.clone(),
                mail,
            })
            .unwrap();
    }

    pub fn notify_successful_send(&self, mail: Mail) {
        self.sender
            .send(HubMessage::SendingMailSucceeded { mail })
            .unwrap();
    }

    pub fn notify_permanent_failure(&self, mail: Mail) {
        self.sender
            .send(HubMessage::SendingMailPermanentlyFailed { mail })
            .unwrap();
    }
}

pub enum SourceMessage {}
pub struct HubSourceChannel {
    heartbeat: Arc<AtomicU64>,
    pub(crate) name: String,
    pub(crate) sender: mpsc::Sender<HubMessage>,
    pub(crate) recv: async_mpsc::Receiver<SourceMessage>,
}
impl HubSourceChannel {
    /// Reports that the source is alive and making progress
    pub fn heartbeat(&self) {
        self.heartbeat.store(unix_now(), Ordering::Relaxed);
    }
    /// True if the hub asked this worker to stop (shutdown or replacement)
    pub fn is_closed(&self) -> bool {
        self.recv.is_closed()
    }
    pub async fn next(&self) -> Option<SourceMessage> {
        self.recv.recv().await.ok()
    }
    pub fn next_timeout(&self, timeout: Duration) -> Result<SourceMessage, mpsc::RecvTimeoutError> {
        // match async interface to synchrnous std interface for consistency
        match task::block_on(await_timeout(timeout, self.recv.recv())) {
            Ok(Ok(msg)) => Ok(msg),
            Ok(Err(_)) => Err(mpsc::RecvTimeoutError::Disconnected),
            Err(_) => Err(mpsc::RecvTimeoutError::Timeout),
        }
    }
    pub fn notify_new_mail(&self, mail: Mail) -> Result<(), String> {
        let (persisted, receiver) = mpsc::sync_channel(0);
        self.sender
            .send(HubMessage::NewMail {
                srcname: self.name.clone(),
                mail,
                persisted,
            })
            .map_err(|e| format!("Failed to submit mail to hub: {}", e))?;
        receiver
            .recv_timeout(HUB_PERSIST_TIMEOUT)
            .map_err(|e| format!("Hub did not persist/accept mail: {}", e))?
    }
}

pub enum RetryAgentMessage {
    QueueMail {
        dstname: String,
        mail: Mail,
    },
    QueueIncomingMail {
        dstnames: Vec<String>,
        mail: Mail,
        persisted: mpsc::SyncSender<Result<(), String>>,
    },
    MailDelivered {
        id: i64,
    },
    RetryQueuedMail {
        id: i64,
    },
    MailPermanentlyFailed {
        id: i64,
    },
    /// Sending this message to a running RetryAgent suspends its re-submission attempts.
    /// This means, that the RetryAgent will still receive and handle incomming messages
    /// to be re-submitted, but no actual resubmission will be sent to the hub.
    /// This is used during shutdown, so persistent RetryAgents can store the incomming
    /// messages for resubmission, but does not attempt actual resubmission so the destinations
    /// can shut down.
    Suspend,
}
enum QueuedMailOutcome {
    Delivered,
    Retry,
    PermanentlyFailed,
}
pub struct HubRetryAgentChannel {
    sender: mpsc::Sender<HubMessage>,
    recv: mpsc::Receiver<RetryAgentMessage>,
}
impl HubRetryAgentChannel {
    pub fn next_timeout(
        &self,
        timeout: Duration,
    ) -> Result<RetryAgentMessage, mpsc::RecvTimeoutError> {
        self.recv.recv_timeout(timeout)
    }
    pub fn notify_retry_mail(&self, dstname: String, mail: Mail) {
        self.sender
            .send(HubMessage::RetryMail { dstname, mail })
            .unwrap();
    }
    pub fn confirm_suspension(&self) {
        self.sender.send(HubMessage::RetryAgentSuspended).unwrap();
    }
}

pub trait MailAgent {
    fn join(&mut self);
}

enum Filtered {
    Deliver(Mail),
    Redirect(Mail, Vec<String>),
    Dropped,
}

pub struct MailHub {
    destination_agents: HashMap<String, Box<dyn MailDestination>>,
    source_agents: HashMap<String, Box<dyn MailSource>>,
    source_logging: HashMap<String, bool>,
    retry_logging: bool,
    retryagent: Box<dyn MailRetryAgent>,
    mappings: HashMap<String, Vec<String>>,
    filters: HashMap<String, Box<dyn MailFilter>>,
    filter_mappings: HashMap<String, Vec<String>>,
    filter_routes: HashMap<String, FilterRoute>,
    /// Failed filter attempts per (source, filter, mail hash)
    filter_failures: std::sync::Mutex<HashMap<(String, String, String), u32>>,
    dedup: std::sync::Mutex<DeliveryDedup>,
    hubchannel: HubChannel,
}
impl MailHub {
    pub fn from_config(config: &ConfigContainer) -> Self {
        let mut destination_agents = HashMap::new();
        let mut source_agents = HashMap::new();
        let mut source_logging = HashMap::new();
        let hubchannel = HubChannel::new();

        // Create destinations
        for (dstname, dstcfg) in &config.destinations {
            let destination_agent: Box<dyn MailDestination> = match dstcfg {
                DestinationConfig::Test(config) => {
                    Box::new(TestDestination::new(dstname.clone(), config))
                }
                DestinationConfig::Smtp(config) => {
                    Box::new(SmtpDestination::new(dstname.clone(), config))
                }
                DestinationConfig::Exec(config) => {
                    Box::new(ExecDestination::new(dstname.clone(), config))
                }
            };
            destination_agents.insert(dstname.clone(), destination_agent);
        }

        // Create sources
        for (srcname, srccfg) in &config.sources {
            let logging = match srccfg {
                SourceConfig::Test(_) => true,
                SourceConfig::ImapPoll(config) => config.logging,
                SourceConfig::ImapIdle(config) => config.logging,
            };
            source_logging.insert(srcname.clone(), logging);

            let source_agent: Box<dyn MailSource> = match srccfg {
                SourceConfig::Test(config) => Box::new(TestSource::new(srcname.clone(), config)),
                SourceConfig::ImapPoll(config) => {
                    Box::new(ImapPollSource::new(srcname.clone(), config))
                }
                SourceConfig::ImapIdle(config) => {
                    Box::new(ImapIdleSource::new(srcname.clone(), config))
                }
            };
            source_agents.insert(srcname.clone(), source_agent);
        }

        let retryagent: Box<dyn MailRetryAgent> = Box::new(SQLiteRetryAgent::new(
            &config.retryagent,
            config.db_key.clone(),
        ));

        Self {
            destination_agents,
            source_agents,
            source_logging,
            retry_logging: config.retryagent.logging,
            retryagent,
            mappings: config.mappings.clone(),
            filters: config
                .filters
                .iter()
                .map(|(name, cfg)| (name.clone(), filters::from_config(name, cfg)))
                .collect(),
            filter_mappings: config.filter_mappings.clone(),
            filter_routes: config
                .filters
                .iter()
                .map(|(name, cfg)| (name.clone(), cfg.route()))
                .collect(),
            filter_failures: std::sync::Mutex::new(HashMap::new()),
            dedup: std::sync::Mutex::new(DeliveryDedup::default()),
            hubchannel,
        }
    }

    /// Returns `Ok(None)` when the filter failed `max_attempts` times and must be skipped.
    fn check_with_limit(
        &self,
        filter: &dyn MailFilter,
        name: &str,
        route: &FilterRoute,
        mail: &Mail,
    ) -> Result<Option<Verdict>, String> {
        let key = (mail.from_src.clone(), name.to_owned(), mail.hash.clone());
        match filter.check(&mail.from_src, mail.data.clone()) {
            Ok(v) => {
                self.filter_failures.lock().unwrap().remove(&key);
                Ok(Some(v))
            }
            Err(e) => {
                let Some(max) = route.max_attempts else {
                    return Err(e);
                };
                let mut failures = self.filter_failures.lock().unwrap();
                let count = failures.entry(key.clone()).or_insert(0);
                *count += 1;
                if *count >= max {
                    failures.remove(&key);
                    warn!(target: "MailHub", "Filter {} failed {} times ({}); delivering mail from {} unfiltered", name, max, e, mail.from_src);
                    Ok(None)
                } else {
                    Err(e)
                }
            }
        }
    }

    /// Runs the source's filter chain. A mail dropped by a filter with `drop_to`
    /// is redirected to those destinations instead of being discarded.
    fn apply_filters(&self, srcname: &str, mut mail: Mail) -> Result<Filtered, String> {
        let Some(names) = self.filter_mappings.get(srcname) else {
            return Ok(Filtered::Deliver(mail));
        };
        for name in names {
            let filter = self.filters.get(name).expect("Unknown filter");
            let route = self.filter_routes.get(name).cloned().unwrap_or_default();
            let (data, reason, targets, also_deliver) =
                match match self.check_with_limit(filter.as_ref(), name, &route, &mail)? {
                    None => {
                        // header is prepended so downstream sees the mail was not filtered
                        let mut data =
                            format!("X-Imapfetch-Filter-Skipped: {}\r\n", name).into_bytes();
                        data.extend_from_slice(&mail.data);
                        mail = Mail::from_rfc822(srcname.to_owned(), data);
                        continue;
                    }
                    Some(verdict) => verdict,
                } {
                    Verdict::Accept(data) => {
                        mail = Mail::from_rfc822(srcname.to_owned(), data);
                        continue;
                    }
                    Verdict::Greylist(data) if route.greylist_to.is_empty() => {
                        // no greylist target configured: deliver normally (tagged)
                        mail = Mail::from_rfc822(srcname.to_owned(), data);
                        continue;
                    }
                    Verdict::Greylist(data) => (
                        data,
                        "greylisted".to_owned(),
                        route.greylist_to,
                        route.greylist_also_deliver,
                    ),
                    Verdict::Drop(reason) => (
                        mail.data.clone(),
                        reason,
                        route.drop_to,
                        route.drop_also_deliver,
                    ),
                };
            if targets.is_empty() {
                if self.logging_enabled(srcname) {
                    info!(target: "MailHub", "Mail from source {} dropped: {}", srcname, reason);
                }
                return Ok(Filtered::Dropped);
            }
            let mut dstlist = targets;
            if also_deliver {
                for dst in self.mappings.get(srcname).into_iter().flatten() {
                    if !dstlist.contains(dst) {
                        dstlist.push(dst.clone());
                    }
                }
            }
            if self.logging_enabled(srcname) {
                info!(target: "MailHub", "Mail from source {} redirected to {:?}: {}", srcname, dstlist, reason);
            }
            return Ok(Filtered::Redirect(
                Mail::from_rfc822(srcname.to_owned(), data),
                dstlist,
            ));
        }
        Ok(Filtered::Deliver(mail))
    }

    fn logging_enabled(&self, srcname: &str) -> bool {
        self.source_logging.get(srcname).copied().unwrap_or(true)
    }

    /// Queues the mail for the destinations that did not get a mail with the same Message-ID yet.
    fn queue_deduplicated(
        &self,
        srcname: &str,
        dstlist: Vec<String>,
        mail: Mail,
    ) -> Result<(), String> {
        let claimed = self
            .dedup
            .lock()
            .unwrap()
            .claim(&mail.data, dstlist.clone());
        if claimed.len() < dstlist.len() && self.logging_enabled(srcname) {
            info!(target: "MailHub", "Mail from source {} already delivered to {} destination(s) (same Message-ID)", srcname, dstlist.len() - claimed.len());
        }
        if claimed.is_empty() {
            return Ok(());
        }
        let data = mail.data.clone();
        let result = self.hubchannel.queue_new_mail(claimed.clone(), mail);
        if result.is_err() {
            self.dedup.lock().unwrap().release(&data, &claimed);
        }
        result
    }

    fn handle_message(&self, msg: HubMessage) -> bool {
        match msg {
            HubMessage::Shutdown => {
                return true;
            }
            HubMessage::RetryAgentSuspended => {
                return true;
            }
            HubMessage::NewMail {
                srcname,
                mail,
                persisted,
            } => {
                let logging = *self
                    .source_logging
                    .get(&srcname)
                    .expect("Mail received from an unconfigured source");
                if logging {
                    info!(target: "MailHub", "Mail from source {}", srcname);
                }
                let result = match self.apply_filters(&srcname, mail) {
                    Ok(Filtered::Deliver(mail)) => {
                        let dstlist = self.mappings.get(&srcname).cloned().unwrap_or_default();
                        self.queue_deduplicated(&srcname, dstlist, mail)
                    }
                    Ok(Filtered::Redirect(mail, dstlist)) => {
                        self.queue_deduplicated(&srcname, dstlist, mail)
                    }
                    // dropped by a filter: report success so the source treats it as handled
                    Ok(Filtered::Dropped) => Ok(()),
                    Err(e) => Err(e),
                };
                let _ = persisted.send(result);
            }
            HubMessage::SendingMailFailed { dstname, mail } => {
                if self.retry_logging {
                    info!(target: "MailHub", "Queueing failed mail for retransmission");
                }
                if let Some(id) = mail.queue_id {
                    self.hubchannel
                        .update_queued_mail(id, QueuedMailOutcome::Retry);
                } else {
                    self.hubchannel.queue_mail_for_retry(dstname, mail);
                }
            }
            HubMessage::SendingMailSucceeded { mail } => {
                if let Some(id) = mail.queue_id {
                    self.hubchannel
                        .update_queued_mail(id, QueuedMailOutcome::Delivered);
                }
            }
            HubMessage::SendingMailPermanentlyFailed { mail } => {
                if let Some(id) = mail.queue_id {
                    self.hubchannel
                        .update_queued_mail(id, QueuedMailOutcome::PermanentlyFailed);
                }
            }
            HubMessage::RetryMail { dstname, mail } => {
                if self.retry_logging {
                    info!(target: "MailHub", "Distributing Mail [retry] => {}", dstname);
                }
                if self
                    .hubchannel
                    .queue_mail_for_sending(&dstname, mail.clone())
                    .is_err()
                {
                    if let Some(id) = mail.queue_id {
                        self.hubchannel
                            .update_queued_mail(id, QueuedMailOutcome::Retry);
                    } else {
                        panic!("Failed to distribute mail");
                    }
                }
            }
        }
        false
    }

    /// Restarts sources whose worker died or stopped reporting heartbeats.
    /// Returns true if all sources were healthy.
    fn supervise_sources(&mut self) -> bool {
        let mut all_healthy = true;
        for (src_name, src) in &mut self.source_agents {
            let reason = if src.is_finished() {
                "worker thread exited unexpectedly".to_string()
            } else if let (Some(limit), Some(age)) = (
                src.heartbeat_timeout(),
                self.hubchannel.source_heartbeat_age(src_name),
            ) && age > limit.as_secs()
            {
                format!("no heartbeat for {}s", age)
            } else {
                continue;
            };
            all_healthy = false;
            warn!(target: "MailHub", "Source {} unhealthy ({}); restarting", src_name, reason);
            src.abandon();
            let comm = self.hubchannel.get_source_channel(src_name.clone());
            src.start(comm);
        }
        all_healthy
    }

    pub fn run(&mut self) {
        info!(target: "MailHub", "Starting.");
        for (dst_name, dst) in &mut self.destination_agents {
            info!(target: "MailHub", "Starting destination: {}", dst_name);
            let comm = self.hubchannel.get_destination_channel(dst_name.clone());
            dst.start(comm);
        }
        info!(target: "MailHub", "Starting retryagent");
        let comm = self.hubchannel.get_retryagent_channel();
        self.retryagent.start(comm);
        for (src_name, src) in &mut self.source_agents {
            info!(target: "MailHub", "Starting source: {}", src_name);
            let comm = self.hubchannel.get_source_channel(src_name.clone());
            src.start(comm);
        }

        info!(target: "MailHub", "Starting distribution loop");
        // systemd watchdog: ping at least twice per WatchdogSec, but only while all sources are healthy
        let supervise_interval = systemd::watchdog_interval()
            .map(|w| (w / 2).min(SUPERVISE_INTERVAL))
            .unwrap_or(SUPERVISE_INTERVAL);
        systemd::notify("READY=1");
        let mut last_supervision = Instant::now();
        loop {
            if let Some(msg) = self.hubchannel.next_timeout(supervise_interval)
                && self.handle_message(msg)
            {
                break;
            }
            if last_supervision.elapsed() >= supervise_interval {
                if self.supervise_sources() {
                    systemd::notify("WATCHDOG=1");
                }
                last_supervision = Instant::now();
            }
        }
        systemd::notify("STOPPING=1");
        info!(target: "MailHub", "Exited distribution loop");
        info!(target: "MailHub", "Shutting down");

        // Shutdown procedure
        // ####################

        // First, we suspend the sources to stop the stream of new mails incomming
        self.hubchannel.shutdown_sources();
        for (src_name, src) in &mut self.source_agents {
            src.join();
            info!(target: "MailHub", "Source: {} stopped", src_name);
        }

        // Then, we suspend the retry-agent, so it does still take incomming mails to-be
        // retried, but it does not actually schedule them (send them to the hub).
        self.hubchannel.suspend_retryagent();

        // Wait for retryagent to confirm suspension and handle all messages until then
        // (there might still be some resubmissions sent to destinations here)
        loop {
            let msg = self.hubchannel.next();
            if self.handle_message(msg) {
                break;
            }
        }

        // The destinations can now finish the mails they have queued (which might schedule
        // new mails in the retryagents), but no new mails are queued into destinations to send.
        self.hubchannel.shutdown_destinations();
        for (dst_name, dst) in &mut self.destination_agents {
            dst.join();
            info!(target: "MailHub", "Destination: {} stopped", dst_name);
        }

        // Handle all resubmission HubMessages that have accumulated before we tell the retryagent to shut down
        // If the retryagent is a persistent one, it can store the new mails to be retried, it won't
        // try to schedule them, since it's suspended.
        while let Some(msg) = self.hubchannel.try_next() {
            self.handle_message(msg);
        }

        // Last, the retryagent is shutdown.
        self.hubchannel.shutdown_retryagent();
        self.retryagent.join();
        info!(target: "MailHub", "Retryagent stopped");
    }

    pub fn get_stop_sender(&self) -> HubStopSender {
        self.hubchannel.get_stop_channel()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn message_id_is_read_from_headers_only() {
        let mail = b"Subject: x\r\nmessage-id:\r\n <a@b>\r\n\r\nMessage-ID: <body@x>\r\n";
        assert_eq!(message_id(mail).as_deref(), Some("<a@b>"));
        assert_eq!(message_id(b"Subject: x\r\n\r\nMessage-ID: <b@x>"), None);
    }

    #[test]
    fn same_message_id_is_delivered_once_per_destination() {
        let mut dedup = DeliveryDedup::default();
        let mail = b"Message-ID: <1@x>\r\n\r\nbody";
        assert_eq!(dedup.claim(mail, vec!["a".into()]), vec!["a".to_string()]);
        assert!(dedup.claim(mail, vec!["a".into()]).is_empty());
        assert_eq!(
            dedup.claim(mail, vec!["a".into(), "b".into()]),
            vec!["b".to_string()]
        );
        dedup.release(mail, &["a".to_string()]);
        assert_eq!(dedup.claim(mail, vec!["a".into()]), vec!["a".to_string()]);
        // mails without Message-ID are never suppressed
        assert_eq!(
            dedup.claim(b"Subject: x\r\n\r\n", vec!["a".into()]).len(),
            1
        );
    }

    /// Runs a hub with one test source (single mail) until `done` holds, then shuts it down.
    /// Returns the retry database path's directory for further inspection.
    fn run_workflow(config: serde_json::Value, done: impl Fn() -> bool) -> (bool, Option<i64>) {
        let config: ConfigContainer = serde_json::from_value(config).unwrap();
        let db_path = config.retryagent.path.clone();
        let (tx, rx) = mpsc::channel();
        let runner = std::thread::spawn(move || {
            let mut hub = MailHub::from_config(&config);
            tx.send(hub.get_stop_sender()).unwrap();
            hub.run();
        });
        let stop = rx.recv().unwrap();
        let deadline = Instant::now() + Duration::from_secs(20);
        while !done() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(100));
        }
        let ok = done();
        stop.stop();
        runner.join().unwrap();
        let rows = rusqlite::Connection::open(db_path)
            .and_then(|c| c.query_row("SELECT COUNT(*) FROM retry_mails", [], |r| r.get(0)))
            .ok();
        (ok, rows)
    }

    fn sink(dir: &std::path::Path, name: &str, fail_first: bool) -> serde_json::Value {
        let out = dir.join(name);
        let marker = dir.join(format!("{}.attempted", name));
        let script = if fail_first {
            format!(
                "if [ -e {m} ]; then cat >> {o}; else touch {m}; exit 1; fi",
                m = marker.display(),
                o = out.display()
            )
        } else {
            format!("cat >> {}", out.display())
        };
        serde_json::json!({"type": "exec", "executable": "/bin/sh", "arguments": ["-c", script]})
    }

    fn base_config(dir: &std::path::Path, fail_first: bool) -> serde_json::Value {
        serde_json::json!({
            "destinations": {
                "main": sink(dir, "main", fail_first),
                "spam": sink(dir, "spam", false)
            },
            "sources": {"src": {"type": "test", "delay": 0, "interval": 3600}},
            "retryagent": {"delay": 1, "path": dir.join("retry.sqlite")},
            "mappings": {"src": ["main"]}
        })
    }

    fn delivered(dir: &std::path::Path, name: &str) -> bool {
        std::fs::read_to_string(dir.join(name)).is_ok_and(|s| s.contains("Subject: Test Email"))
    }

    fn filter(script: &str) -> serde_json::Value {
        serde_json::json!({
            "type": "exec", "executable": "/bin/sh", "arguments": ["-c", script],
            "drop_to": ["spam"]
        })
    }

    #[test]
    fn mail_without_filter_is_delivered_and_removed_from_database() {
        let dir = tempfile::tempdir().unwrap();
        let (ok, rows) = run_workflow(base_config(dir.path(), false), || {
            delivered(dir.path(), "main")
        });
        assert!(ok);
        assert_eq!(rows, Some(0));
    }

    #[test]
    fn accepted_mail_passes_filter_to_destination() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = base_config(dir.path(), false);
        config["filters"] = serde_json::json!({"f": filter("cat >/dev/null")});
        config["filter_mappings"] = serde_json::json!({"src": ["f"]});
        let (ok, rows) = run_workflow(config, || delivered(dir.path(), "main"));
        assert!(ok);
        assert!(!delivered(dir.path(), "spam"));
        assert_eq!(rows, Some(0));
    }

    #[test]
    fn spam_is_redirected_to_drop_target_only() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = base_config(dir.path(), false);
        config["filters"] = serde_json::json!({"f": filter("cat >/dev/null; exit 1")});
        config["filter_mappings"] = serde_json::json!({"src": ["f"]});
        let (ok, rows) = run_workflow(config, || delivered(dir.path(), "spam"));
        assert!(ok);
        assert!(!delivered(dir.path(), "main"));
        assert_eq!(rows, Some(0));
    }

    #[test]
    fn failed_delivery_is_retried_until_it_succeeds() {
        let dir = tempfile::tempdir().unwrap();
        let (ok, rows) = run_workflow(base_config(dir.path(), true), || {
            delivered(dir.path(), "main")
        });
        assert!(ok);
        assert_eq!(rows, Some(0));
    }
}
