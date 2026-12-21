use serde_derive::{Deserialize, Serialize};
use std::{collections::HashMap, fs::File, io::BufReader, path::Path};

#[derive(Serialize, Deserialize, Debug)]
#[serde(deny_unknown_fields)]
pub struct ConfigContainer {
    pub destinations: HashMap<String, DestinationConfig>,
    pub sources: HashMap<String, SourceConfig>,
    pub retryagent: SQLiteRetryAgentConfig,
    pub mappings: HashMap<String, Vec<String>>,
}
impl ConfigContainer {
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
    Plain { user: String, password: String },
    #[serde(rename = "login")]
    Login { user: String, password: String },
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

// #############
// # RetryAgent
// #############

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
pub struct SQLiteRetryAgentConfig {
    pub delay: u64,
    pub path: String,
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
}
