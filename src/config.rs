use serde_derive::{Deserialize, Serialize};
use std::{collections::HashMap, fs::File, io::BufReader, path::Path};

#[derive(Serialize, Deserialize, Debug)]
#[serde(deny_unknown_fields)]
pub struct ConfigContainer {
    pub destinations: HashMap<String, DestinationConfig>,
    pub sources: HashMap<String, SourceConfig>,
    pub retryagent: SQLiteRetryAgentConfig,
    pub mappings: HashMap<String, Vec<String>>,
    #[serde(default)]
    pub filters: HashMap<String, FilterConfig>,
    /// Source name -> ordered list of filter names applied before queueing
    #[serde(default)]
    pub filter_mappings: HashMap<String, Vec<String>>,
    #[serde(skip)]
    pub db_key: Option<String>,
}

#[derive(Deserialize, Debug)]
#[serde(deny_unknown_fields)]
pub struct Secrets {
    #[serde(default)]
    pub db_key: Option<String>,
    #[serde(default)]
    pub passwords: HashMap<String, String>,
}
impl Secrets {
    /// Reads systemd credentials: `db_key` and one `password.<name>` file per password.
    pub fn from_credentials_dir<P: AsRef<Path>>(dir: P) -> Result<Secrets, String> {
        let read = |path: &Path| {
            std::fs::read_to_string(path)
                .map_err(|e| format!("Failed to read credential {}: {}", path.display(), e))
        };
        let entries = std::fs::read_dir(dir.as_ref())
            .map_err(|e| format!("Failed to read credentials directory: {}", e))?;
        let mut secrets = Secrets {
            db_key: None,
            passwords: HashMap::new(),
        };
        for entry in entries {
            let path = entry.map_err(|e| e.to_string())?.path();
            let name = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or_default()
                .to_string();
            if name == "db_key" {
                secrets.db_key = Some(read(&path)?);
            } else if let Some(pw) = name.strip_prefix("password.") {
                secrets.passwords.insert(pw.to_string(), read(&path)?);
            }
        }
        Ok(secrets)
    }

    pub fn from_file<P: AsRef<Path>>(path: P) -> Result<Secrets, String> {
        let file =
            File::open(path.as_ref()).map_err(|e| format!("Failed to open secrets file: {}", e))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = file
                .metadata()
                .map_err(|e| format!("Failed to stat secrets file: {}", e))?
                .permissions()
                .mode();
            if mode & 0o077 != 0 {
                return Err(format!(
                    "Secrets file {} must not be accessible by group or others (mode {:o}), use chmod 600",
                    path.as_ref().display(),
                    mode & 0o777
                ));
            }
        }
        serde_json::from_reader(BufReader::new(file))
            .map_err(|e| format!("Failed to parse secrets file: {}", e))
    }
}

impl AuthMethod {
    fn resolve(&mut self, secrets: &Secrets) -> Result<(), String> {
        if let AuthMethod::Plain {
            password_ref,
            password,
            ..
        }
        | AuthMethod::Login {
            password_ref,
            password,
            ..
        } = self
        {
            *password = secrets
                .passwords
                .get(password_ref.as_str())
                .ok_or_else(|| format!("Unknown password reference: {}", password_ref))?
                .clone();
        }
        Ok(())
    }
}

impl ConfigContainer {
    /// Fills in all passwords and the database key from the secrets file.
    pub fn resolve_secrets(&mut self, secrets: Secrets) -> Result<(), String> {
        for src in self.sources.values_mut() {
            match src {
                SourceConfig::ImapPoll(c) => c.auth.resolve(&secrets)?,
                SourceConfig::ImapIdle(c) => c.auth.resolve(&secrets)?,
                SourceConfig::Test(_) => {}
            }
        }
        for filter in self.filters.values_mut() {
            if let FilterConfig::Rspamd(c) = filter
                && let Some(r) = &c.password_ref
            {
                c.password = Some(
                    secrets
                        .passwords
                        .get(r.as_str())
                        .ok_or_else(|| format!("Unknown password reference: {}", r))?
                        .clone(),
                );
            }
        }
        for dst in self.destinations.values_mut() {
            if let DestinationConfig::Smtp(SmtpDestinationConfig {
                auth: Some(auth), ..
            }) = dst
            {
                auth.resolve(&secrets)?;
            }
        }
        self.db_key = secrets.db_key;
        Ok(())
    }

    pub fn from_file<P: AsRef<Path>>(path: P) -> Result<ConfigContainer, String> {
        let config_file =
            File::open(path).map_err(|e| format!("Failed to open config file: {}", e))?;
        let reader = BufReader::new(config_file);
        let config: ConfigContainer = serde_json::from_reader(reader)
            .map_err(|e| format!("Failed to parse config file: {}", e))?;
        config.validate()?;
        Ok(config)
    }
    fn validate(&self) -> Result<(), String> {
        for (srcname, dsts) in &self.mappings {
            if !self.sources.contains_key(srcname) {
                return Err(format!("Unknown source: {} specified in mappings", srcname));
            }
            for dstname in dsts {
                if !self.destinations.contains_key(dstname) {
                    return Err(format!(
                        "Unknown destination: {} specified in mappings",
                        dstname
                    ));
                }
            }
        }
        for (filtername, filter) in &self.filters {
            let route = filter.route();
            for (field, dstname) in route
                .drop_to
                .iter()
                .map(|d| ("drop_to", d))
                .chain(route.greylist_to.iter().map(|d| ("greylist_to", d)))
            {
                if !self.destinations.contains_key(dstname) {
                    return Err(format!(
                        "Unknown destination: {} specified in {} of filter {}",
                        dstname, field, filtername
                    ));
                }
            }
        }
        for (srcname, filters) in &self.filter_mappings {
            if !self.sources.contains_key(srcname) {
                return Err(format!(
                    "Unknown source: {} specified in filter_mappings",
                    srcname
                ));
            }
            for filtername in filters {
                if !self.filters.contains_key(filtername) {
                    return Err(format!(
                        "Unknown filter: {} specified in filter_mappings",
                        filtername
                    ));
                }
            }
        }
        for srcname in self.sources.keys() {
            if !self.mappings.contains_key(srcname) {
                return Err(format!("Source: {} has no mapping", srcname));
            }
        }
        Ok(())
    }
}

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
#[serde(tag = "type")]
pub enum AuthMethod {
    #[serde(rename = "none")]
    None,
    #[serde(rename = "plain")]
    Plain {
        user: String,
        /// Name of the entry in the secrets file's `passwords` map
        password_ref: String,
        #[serde(skip)]
        password: String,
    },
    #[serde(rename = "login")]
    Login {
        user: String,
        password_ref: String,
        #[serde(skip)]
        password: String,
    },
}

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
#[serde(tag = "type")]
pub enum Encryption {
    #[serde(rename = "none")]
    None,
    #[serde(rename = "ssl")]
    Ssl,
    #[serde(rename = "starttls")]
    Starttls,
}

// #############
// # Sources
// #############

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
pub struct ImapPollSourceConfig {
    pub server: String,
    pub port: u16,
    pub interval: u64,
    pub keep: bool,
    #[serde(default = "default_logging")]
    pub logging: bool,
    pub auth: AuthMethod,
    #[serde(default = "default_max_message_size")]
    pub max_message_size: u32,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
pub struct ImapIdleSourceConfig {
    pub server: String,
    pub port: u16,
    pub path: String,
    pub renewinterval: u64,
    pub keep: bool,
    #[serde(default = "default_logging")]
    pub logging: bool,
    pub auth: AuthMethod,
    #[serde(default = "default_max_message_size")]
    pub max_message_size: u32,
}

fn default_max_message_size() -> u32 {
    100 * 1024
}

fn default_logging() -> bool {
    true
}

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
pub struct TestSourceConfig {
    pub delay: u64,
    pub interval: u64,
}

#[derive(Serialize, Deserialize, Debug)]
#[serde(deny_unknown_fields)]
#[serde(tag = "type")]
pub enum SourceConfig {
    #[serde(rename = "test")]
    Test(TestSourceConfig),
    #[serde(rename = "imap_poll")]
    ImapPoll(ImapPollSourceConfig),
    #[serde(rename = "imap_idle")]
    ImapIdle(ImapIdleSourceConfig),
}

// #############
// # Destinations
// #############

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
pub struct SmtpDestinationConfig {
    pub server: String,
    pub port: u16,
    pub encryption: Encryption,
    pub auth: Option<AuthMethod>,
    pub recipient: String,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
pub struct TestDestinationConfig {
    pub fail_n_first: u16,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
pub struct ExecDestinationConfig {
    pub executable: String,
    pub arguments: Option<Vec<String>>,
    pub environment: Option<HashMap<String, String>>,
}

#[derive(Serialize, Deserialize, Debug)]
#[serde(deny_unknown_fields)]
#[serde(tag = "type")]
pub enum DestinationConfig {
    #[serde(rename = "test")]
    Test(TestDestinationConfig),
    #[serde(rename = "smtp")]
    Smtp(SmtpDestinationConfig),
    #[serde(rename = "exec")]
    Exec(ExecDestinationConfig),
}

// #########
// # Filters
// #########

fn default_rspamd_port() -> u16 {
    11333
}
fn default_rspamd_timeout() -> u64 {
    30
}
fn default_rspamd_drop_actions() -> Vec<String> {
    vec!["reject".to_owned()]
}

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
pub struct RspamdFilterConfig {
    pub server: String,
    #[serde(default = "default_rspamd_port")]
    pub port: u16,
    /// Reference into the secrets file for the rspamd controller/worker password
    pub password_ref: Option<String>,
    #[serde(skip)]
    pub password: Option<String>,
    /// Timeout in seconds for the whole request
    #[serde(default = "default_rspamd_timeout")]
    pub timeout: u64,
    /// rspamd actions for which the mail is dropped instead of being tagged
    #[serde(default = "default_rspamd_drop_actions")]
    pub drop_actions: Vec<String>,
    /// Destinations that receive mails this filter would drop, instead of discarding them
    #[serde(default)]
    pub drop_to: Vec<String>,
    /// Destinations that receive greylisted mails (rspamd action "greylist")
    #[serde(default)]
    pub greylist_to: Vec<String>,
    /// Also deliver greylisted mails to the source's regular destinations
    #[serde(default)]
    pub greylist_also_deliver: bool,
    /// Also deliver dropped mails (see `drop_to`) to the source's regular destinations
    #[serde(default)]
    pub drop_also_deliver: bool,
    /// After this many failed attempts the filter is skipped and the mail is delivered
    /// to the source's regular destinations; unset retries indefinitely
    #[serde(default)]
    pub max_attempts: Option<u32>,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
pub struct ExecFilterConfig {
    pub executable: String,
    pub arguments: Option<Vec<String>>,
    pub environment: Option<HashMap<String, String>>,
    /// Destinations that receive mails this filter would drop, instead of discarding them
    #[serde(default)]
    pub drop_to: Vec<String>,
    /// Also deliver dropped mails (see `drop_to`) to the source's regular destinations
    #[serde(default)]
    pub drop_also_deliver: bool,
    /// See `RspamdFilterConfig::max_attempts`
    #[serde(default)]
    pub max_attempts: Option<u32>,
}

#[derive(Debug, Clone, Default)]
pub struct FilterRoute {
    pub max_attempts: Option<u32>,
    pub drop_to: Vec<String>,
    pub drop_also_deliver: bool,
    pub greylist_to: Vec<String>,
    pub greylist_also_deliver: bool,
}

impl FilterConfig {
    pub fn route(&self) -> FilterRoute {
        match self {
            FilterConfig::Rspamd(c) => FilterRoute {
                drop_to: c.drop_to.clone(),
                drop_also_deliver: c.drop_also_deliver,
                greylist_to: c.greylist_to.clone(),
                greylist_also_deliver: c.greylist_also_deliver,
                max_attempts: c.max_attempts,
            },
            FilterConfig::Exec(c) => FilterRoute {
                drop_to: c.drop_to.clone(),
                drop_also_deliver: c.drop_also_deliver,
                max_attempts: c.max_attempts,
                ..Default::default()
            },
        }
    }
}

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
#[serde(tag = "type")]
pub enum FilterConfig {
    #[serde(rename = "rspamd")]
    Rspamd(RspamdFilterConfig),
    #[serde(rename = "exec")]
    Exec(ExecFilterConfig),
}

// #############
// # RetryAgent
// #############

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
pub struct SQLiteRetryAgentConfig {
    pub delay: u64,
    pub path: String,
    #[serde(default = "default_logging")]
    pub logging: bool,
    /// Where to write periodic consistent copies of the database (disabled if unset)
    #[serde(default)]
    pub backup_path: Option<String>,
    /// Seconds between backups
    #[serde(default = "default_backup_interval")]
    pub backup_interval: u64,
}

fn default_backup_interval() -> u64 {
    3600
}

#[cfg(test)]
mod tests {
    use super::{ConfigContainer, SQLiteRetryAgentConfig, SourceConfig};
    use std::io::Write;

    #[test]
    fn from_file_accepts_valid_json_config() {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        write!(
            file,
            r#"{{"destinations":{{}},"sources":{{}},"retryagent":{{"delay":60,"path":"retries.sqlite"}},"mappings":{{}}}}"#
        )
        .unwrap();

        assert!(ConfigContainer::from_file(file.path()).is_ok());
    }

    #[test]
    fn filter_drop_to_must_reference_a_known_destination() {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        write!(
            file,
            r#"{{"destinations":{{}},"sources":{{}},"filters":{{"f":{{"type":"exec","executable":"x","drop_to":["nope"]}}}},"retryagent":{{"delay":60,"path":"r.sqlite"}},"mappings":{{}}}}"#
        )
        .unwrap();
        assert!(ConfigContainer::from_file(file.path()).is_err());
    }

    #[test]
    fn from_file_rejects_invalid_json() {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        write!(file, r#"{{"destinations":"#).unwrap();

        let err = ConfigContainer::from_file(file.path()).unwrap_err();
        assert!(err.starts_with("Failed to parse config file:"));
    }

    #[test]
    fn imap_source_logging_can_be_configured_independently() {
        let poll: SourceConfig = serde_json::from_str(
            r#"{"type":"imap_poll","server":"imap.example.org","port":993,"interval":30,"keep":false,"logging":false,"auth":{"type":"none"}}"#,
        )
        .unwrap();
        let idle: SourceConfig = serde_json::from_str(
            r#"{"type":"imap_idle","server":"imap.example.org","port":993,"path":"INBOX","renewinterval":1700,"keep":true,"logging":true,"auth":{"type":"none"}}"#,
        )
        .unwrap();

        assert!(matches!(poll, SourceConfig::ImapPoll(config) if !config.logging));
        assert!(matches!(idle, SourceConfig::ImapIdle(config) if config.logging));
    }

    #[test]
    fn imap_logging_defaults_to_enabled() {
        let poll: SourceConfig = serde_json::from_str(
            r#"{"type":"imap_poll","server":"imap.example.org","port":993,"interval":30,"keep":false,"auth":{"type":"none"}}"#,
        )
        .unwrap();

        assert!(matches!(poll, SourceConfig::ImapPoll(config) if config.logging));
    }

    #[test]
    fn sqlite_retry_agent_config_is_supported_without_a_type_selector() {
        let config: SQLiteRetryAgentConfig =
            serde_json::from_str(r#"{"delay":60,"path":"retries.sqlite"}"#).unwrap();
        assert_eq!(config.delay, 60);
        assert_eq!(config.path, "retries.sqlite");
        assert!(config.logging);
    }

    #[test]
    fn sqlite_retry_agent_logging_can_be_disabled() {
        let config: SQLiteRetryAgentConfig =
            serde_json::from_str(r#"{"delay":60,"path":"r.sqlite","logging":false}"#).unwrap();
        assert!(!config.logging);
    }

    #[test]
    fn retry_agent_type_selector_is_rejected() {
        assert!(
            serde_json::from_str::<SQLiteRetryAgentConfig>(
                r#"{"type":"sqlite","delay":60,"path":"retries.sqlite"}"#
            )
            .is_err()
        );
    }

    #[test]
    fn retry_agent_configuration_is_required() {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        write!(
            file,
            r#"{{"destinations":{{}},"sources":{{}},"mappings":{{}}}}"#
        )
        .unwrap();

        assert!(ConfigContainer::from_file(file.path()).is_err());
    }

    #[test]
    fn secrets_resolve_passwords_and_db_key() {
        let mut config: ConfigContainer = serde_json::from_str(
            r#"{"destinations":{},"sources":{"a":{"type":"imap_poll","server":"s","port":993,"interval":30,"keep":false,"auth":{"type":"login","user":"u","password_ref":"pw"}}},"retryagent":{"delay":60,"path":"r.sqlite"},"mappings":{}}"#,
        )
        .unwrap();
        let secrets = |json: &str| serde_json::from_str::<super::Secrets>(json).unwrap();

        assert!(
            config
                .resolve_secrets(secrets(r#"{"passwords":{}}"#))
                .is_err()
        );
        config
            .resolve_secrets(secrets(r#"{"db_key":"k","passwords":{"pw":"secret"}}"#))
            .unwrap();
        assert_eq!(config.db_key.as_deref(), Some("k"));
        match &config.sources["a"] {
            SourceConfig::ImapPoll(c) => match &c.auth {
                super::AuthMethod::Login { password, .. } => assert_eq!(password, "secret"),
                _ => panic!("unexpected auth"),
            },
            _ => panic!("unexpected source"),
        }
    }

    #[test]
    fn secrets_are_read_from_systemd_credentials_dir() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("db_key"), "k").unwrap();
        std::fs::write(dir.path().join("password.a"), "pw").unwrap();
        std::fs::write(dir.path().join("unrelated"), "x").unwrap();

        let secrets = super::Secrets::from_credentials_dir(dir.path()).unwrap();
        assert_eq!(secrets.db_key.as_deref(), Some("k"));
        assert_eq!(secrets.passwords.len(), 1);
        assert_eq!(secrets.passwords["a"], "pw");
    }

    #[cfg(unix)]
    #[test]
    fn secrets_file_with_open_permissions_is_rejected() {
        use std::os::unix::fs::PermissionsExt;
        let mut file = tempfile::NamedTempFile::new().unwrap();
        write!(file, r#"{{"passwords":{{}}}}"#).unwrap();
        let set = |mode| {
            std::fs::set_permissions(file.path(), std::fs::Permissions::from_mode(mode)).unwrap()
        };

        set(0o644);
        assert!(super::Secrets::from_file(file.path()).is_err());
        set(0o600);
        assert!(super::Secrets::from_file(file.path()).is_ok());
    }
}
