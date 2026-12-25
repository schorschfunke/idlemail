use crate::config::AuthMethod;
use anyhow::{Context, Result, anyhow, bail};
use async_imap::types::{NameAttribute, Seq};
use async_std::{
    future::timeout,
    net::TcpStream,
    sync::{Mutex, MutexGuard},
    task,
};
use futures::StreamExt;
use futures_rustls::{
    TlsConnector,
    client::TlsStream,
    rustls::{ClientConfig, RootCertStore, pki_types::ServerName},
};
use std::{collections::VecDeque, future::Future, sync::Arc, time::Duration, vec};

/// Limit for connecting, TLS handshake, greeting and login. A silently dead peer would otherwise block forever.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
/// Limit for a single IMAP operation (scan, fetch, acknowledge, ...)
const OP_TIMEOUT: Duration = Duration::from_secs(120);

/// Exponential backoff for reconnect attempts
pub struct Backoff {
    current: Duration,
}
impl Backoff {
    pub const INITIAL: Duration = Duration::from_secs(5);
    pub const MAX: Duration = Duration::from_secs(300);

    pub fn new() -> Self {
        Self {
            current: Self::INITIAL,
        }
    }
    /// Returns the delay to wait now and doubles the next one
    pub fn next_delay(&mut self) -> Duration {
        let delay = self.current;
        self.current = (self.current * 2).min(Self::MAX);
        delay
    }
    pub fn reset(&mut self) {
        self.current = Self::INITIAL;
    }
}

#[derive(Debug)]
struct MessageTooLarge {
    message_id: String,
    size: u32,
    limit: u32,
}
impl std::fmt::Display for MessageTooLarge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Rejected message {}: size {} bytes exceeds limit of {} bytes",
            self.message_id, self.size, self.limit
        )
    }
}
impl std::error::Error for MessageTooLarge {}

pub type ImapClient = async_imap::Client<TlsStream<TcpStream>>;
pub type MailboxName = async_imap::types::Name;
pub type ImapSession = async_imap::Session<TlsStream<TcpStream>>;
pub type ImapResult<T> = async_imap::error::Result<T>;
pub type ImapIdleHandle = async_imap::extensions::idle::Handle<TlsStream<TcpStream>>;

struct SessionHandle<'a> {
    session: MutexGuard<'a, Option<ImapSession>>,
}
impl<'a> SessionHandle<'a> {
    pub fn new(session: MutexGuard<'a, Option<ImapSession>>) -> Self {
        Self { session }
    }
    pub fn get(&mut self) -> &mut ImapSession {
        self.session.as_mut().unwrap()
    }
    pub fn take(&mut self) -> Option<ImapSession> {
        self.session.take()
    }
}

pub trait MailPath {
    fn path(&self) -> String;
}
impl MailPath for MailboxName {
    fn path(&self) -> String {
        match self.delimiter() {
            Some(delimiter) => self.name().to_owned().replace(delimiter, "/"),
            None => self.name().to_owned(),
        }
    }
}

pub struct ImapConnection {
    server: String,
    port: u16,
    auth: AuthMethod,
    /// Messages larger than this (in bytes) are rejected without downloading them
    max_message_size: u32,
    log_target: String,
    session: Mutex<Option<ImapSession>>,
}
impl ImapConnection {
    pub fn new(
        server: String,
        port: u16,
        auth: AuthMethod,
        max_message_size: u32,
        log_target: String,
    ) -> Self {
        Self {
            server,
            port,
            auth,
            max_message_size,
            log_target,
            session: Mutex::new(None),
        }
    }
    fn client(&self) -> Result<ImapClient> {
        let tcp = task::block_on(timeout(
            CONNECT_TIMEOUT,
            TcpStream::connect((self.server.as_str(), self.port)),
        ))
        .map_err(|_| anyhow!("Timed out connecting to IMAP server."))?
        .context("Failed to connect to IMAP server.")?;
        let root_store = RootCertStore {
            roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
        };
        let provider = futures_rustls::rustls::crypto::aws_lc_rs::default_provider();
        let config = ClientConfig::builder_with_provider(Arc::new(provider))
            .with_safe_default_protocol_versions()
            .context("Failed to configure TLS protocol versions.")?
            .with_root_certificates(root_store)
            .with_no_client_auth();
        let tls = TlsConnector::from(Arc::new(config));
        let server_name =
            ServerName::try_from(self.server.clone()).context("Invalid IMAP server name.")?;
        let tls_stream = task::block_on(timeout(CONNECT_TIMEOUT, tls.connect(server_name, tcp)))
            .map_err(|_| anyhow!("Timed out during TLS handshake with IMAP server."))?
            .context("Failed to establish TLS for IMAP server.")?;
        let mut client = async_imap::Client::new(tls_stream);
        task::block_on(timeout(CONNECT_TIMEOUT, client.read_response()))
            .map_err(|_| anyhow!("Timed out waiting for the IMAP server greeting."))?
            .context("Failed to read the IMAP server greeting.")?;
        Ok(client)
    }
    async fn session(&self) -> Result<SessionHandle<'_>> {
        if self.session.lock().await.is_none() {
            let client = self.client()?;
            let session = match self.auth.clone() {
                AuthMethod::Login { user, password, .. } => {
                    task::block_on(timeout(CONNECT_TIMEOUT, client.login(user, password)))
                        .map_err(|_| anyhow!("Timed out logging in to the IMAP server."))?
                }
                _ => {
                    //TODO: implement
                    unimplemented!();
                }
            }
            .map_err(|(e, _)| e)
            .context("Failed to authenticate with the IMAP server.")?;
            self.session.lock().await.replace(session);
        }

        Ok(SessionHandle::new(self.session.lock().await))
    }
    async fn take_session(&mut self) -> Result<ImapSession> {
        self.session()
            .await?
            .take()
            .ok_or_else(|| anyhow!("Failed to take IMAP session"))
    }
    /// Runs an operation with a time limit. On timeout the session is dropped, because the
    /// protocol state of an interrupted command is unknown and the peer may be dead.
    async fn guarded<T>(&self, what: &str, op: impl Future<Output = Result<T>>) -> Result<T> {
        match timeout(OP_TIMEOUT, op).await {
            Ok(result) => result,
            Err(_) => {
                self.session.lock().await.take();
                bail!("IMAP operation timed out: {}", what)
            }
        }
    }

    /// Selects a mailbox, reconnecting if the cached session turns out to be unusable
    pub async fn select(&self, mailbox_name: &str) -> Result<()> {
        let mut retry = 0;
        loop {
            let result = self
                .guarded("select mailbox", async {
                    let mut session_handle = self.session().await?;
                    session_handle.get().select(mailbox_name).await?;
                    Ok(())
                })
                .await;
            match result {
                Ok(()) => return Ok(()),
                Err(e) => {
                    self.session.lock().await.take();
                    retry += 1;
                    if retry >= 3 {
                        return Err(e).context("IMAP request failed");
                    }
                }
            }
        }
    }

    async fn recursive_mailbox_list(&self) -> Result<Vec<async_imap::types::Name>> {
        self.guarded("list mailboxes", async {
            let mut session_handle = self.session().await?;
            let result: Vec<ImapResult<_>> = session_handle
                .get()
                .list(None, Some("*"))
                .await
                .context("Failed to acquire recursive list of mailboxes")?
                .collect::<_>()
                .await;
            // fail if any single item in the stream failed
            let result: ImapResult<Vec<_>> = result.into_iter().collect();
            Ok(result?)
        })
        .await
    }

    async fn fetch_mail(&self, message_id: String) -> Result<async_imap::types::Fetch> {
        self.guarded("fetch message", async {
            let mut session_borrow = self.session().await?;
            let session_borrow = session_borrow.get();
            let size = {
                let mut size_stream = session_borrow.fetch(&message_id, "RFC822.SIZE").await?;
                let mut size = None;
                while let Some(item) = size_stream.next().await {
                    size = size.or(item?.size);
                }
                size
            };
            if let Some(size) = size
                && size > self.max_message_size
            {
                return Err(MessageTooLarge {
                    message_id: message_id.clone(),
                    size,
                    limit: self.max_message_size,
                }
                .into());
            }
            let mut message_stream = session_borrow.fetch(&message_id, "BODY.PEEK[]").await?;
            if let Some(message) = message_stream.next().await {
                Ok(message?)
            } else {
                Err(anyhow!("Failed to fetch message: {}", message_id))
            }
        })
        .await
    }

    pub async fn acknowledge_mails(&self, message_ids: &[Seq], delete: bool) -> Result<()> {
        if message_ids.is_empty() {
            return Ok(());
        }
        let id_list: String = message_ids.iter().fold("".to_owned(), |a, b| {
            if a.is_empty() {
                b.to_string()
            } else {
                format!("{},{}", a, b)
            }
        });

        let flag = if delete {
            "+FLAGS (\\Deleted)"
        } else {
            "+FLAGS (\\Seen)"
        };
        self.guarded("acknowledge mails", async {
            let flag_result: Vec<ImapResult<_>> = self
                .session()
                .await?
                .get()
                .store(id_list, flag)
                .await
                .context("Failed to acknowledge mails on the IMAP server")?
                .collect()
                .await;
            let flag_result: ImapResult<Vec<_>> = flag_result.into_iter().collect();

            flag_result?;
            if delete {
                let expunge_result: Vec<ImapResult<_>> = self
                    .session()
                    .await?
                    .get()
                    .expunge()
                    .await
                    .context("Failed to delete messages marked for deletion")?
                    .collect()
                    .await;
                let expunge_result: ImapResult<Vec<_>> = expunge_result.into_iter().collect();
                expunge_result?;
            }
            Ok(())
        })
        .await
    }

    pub fn iter_mailboxes_recursive(
        &self,
        path_filter: Option<&str>,
    ) -> Result<vec::IntoIter<MailboxName>> {
        // get a (linearized) list of the folder structure
        let mut mailboxes = task::block_on(self.recursive_mailbox_list())?;
        mailboxes.retain(|mailbox| !mailbox.attributes().contains(&NameAttribute::NoSelect));
        if let Some(filter) = path_filter {
            mailboxes.retain(|mailbox| {
                // Match the given filter against the "/"-delimited absolute path
                mailbox.path().starts_with(filter)
            });
        }
        Ok(mailboxes.into_iter())
    }

    pub async fn iter_unseen(&self, mailbox: &MailboxName) -> Result<UnseenMailIterator<'_>> {
        // select new mailbox and get a list of new/unseen messages
        self.iter_unseen_by_name(mailbox.name()).await
    }

    pub async fn iter_unseen_by_name(&self, mailbox_name: &str) -> Result<UnseenMailIterator<'_>> {
        // select new mailbox and get a list of new/unseen messages
        let mut retry = 0;
        let unread_mails: Vec<_> = loop {
            let result = self
                .guarded("scan mailbox", async {
                    let mut session_handle = self.session().await?;
                    session_handle.get().select(mailbox_name).await?;
                    Ok(session_handle.get().search("UNDELETED UNSEEN").await?)
                })
                .await;
            match result {
                Ok(ids) => break ids.into_iter().collect(),
                Err(e) => {
                    self.session.lock().await.take();
                    retry += 1;
                    if retry >= 3 {
                        return Err(e).context("IMAP request failed");
                    }
                }
            }
        };
        Ok(UnseenMailIterator {
            con: self,
            unread_mails: VecDeque::from(unread_mails),
        })
    }

    pub async fn idle(&mut self) -> Result<ImapIdleHandle> {
        let mut idle_handle = self.take_session().await?.idle();
        // the session is already taken out of the cache, so a timeout only abandons this handle
        timeout(OP_TIMEOUT, idle_handle.init())
            .await
            .map_err(|_| anyhow!("Timed out initializing IDLE session with IMAP server"))?
            .context("Failed to initialize IDLE session with IMAP server")?;
        Ok(idle_handle)
    }
}
impl Drop for ImapConnection {
    fn drop(&mut self) {
        if let Some(session) = self.session.get_mut().take() {
            let mut session = session;
            let _ = task::block_on(timeout(CONNECT_TIMEOUT, session.logout()));
        }
    }
}

pub struct UnseenMailIterator<'a> {
    con: &'a ImapConnection,
    unread_mails: VecDeque<Seq>,
}
impl Iterator for UnseenMailIterator<'_> {
    type Item = Result<(Seq, Vec<u8>)>;

    fn next(&mut self) -> Option<Self::Item> {
        self.unread_mails.pop_front().map(|message_id| {
            match task::block_on(self.con.fetch_mail(message_id.to_string())) {
                Ok(fetch_result) => fetch_result
                    .body()
                    .map(|body| (message_id, body.to_vec()))
                    .ok_or_else(|| anyhow!("Failed to fetch message: {}", message_id)),
                Err(err) => {
                    log::warn!(target: &self.con.log_target, "{:#}", err);
                    if err.is::<MessageTooLarge>()
                        && let Err(e) =
                            task::block_on(self.con.acknowledge_mails(&[message_id], false))
                    {
                        log::warn!(target: &self.con.log_target, "Failed to mark rejected message as seen: {:#}", e);
                    }
                    Err(err)
                }
            }
        })
    }
}
