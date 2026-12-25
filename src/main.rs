mod config;
mod destinations;
mod filters;
mod hub;
mod retryagents;
mod sources;
mod systemd;

use clap::Parser;
use log::{debug, error, info};
use signal::{Signal, trap::Trap};
use std::time::{Duration, Instant};

#[derive(Parser)]
#[command(author,version, about, long_about = None)]
#[command(
    help_template = "{about-section}\n{author-with-newline} \n{usage-heading}  {usage} \n\n{all-args} {tab}"
)]
struct Cli {
    /// Path to config file
    #[arg(short = 'c', long, value_name = "config", required = true)]
    config: Option<String>,
    /// Path to secrets file (must have mode 0600). If omitted, systemd credentials
    /// from $CREDENTIALS_DIRECTORY are used
    #[arg(short = 's', long, value_name = "secrets")]
    secrets: Option<String>,
}
fn init_logging() {
    let mut log_builder = pretty_env_logger::formatted_builder();
    log_builder.filter_level(log::LevelFilter::Info);

    if let Ok(level) = std::env::var("RUST_LOG") {
        log_builder.parse_filters(&level);
    }
    if let Ok(write_style) = std::env::var("RUST_LOG_STYLE") {
        log_builder.parse_write_style(&write_style);
    }

    log_builder.init();
}

fn main() {
    init_logging();

    // commandline parsing
    let cli = Cli::parse();
    let config_file = cli.config.unwrap();

    info!(target: "Imapfetch", "Parsing configuration file");
    let secrets_file = cli.secrets;
    let config = match config::ConfigContainer::from_file(&config_file).and_then(|mut config| {
        let secrets = match &secrets_file {
            Some(file) => config::Secrets::from_file(file)?,
            None => {
                let dir = std::env::var("CREDENTIALS_DIRECTORY").map_err(|_| {
                    "No --secrets file given and CREDENTIALS_DIRECTORY is not set".to_string()
                })?;
                config::Secrets::from_credentials_dir(dir)?
            }
        };
        config.resolve_secrets(secrets)?;
        Ok(config)
    }) {
        Ok(config) => config,
        Err(err) => {
            error!(target: "Imapfetch", "Failed to parse configuration file: {}\n{}", config_file, err);
            std::process::exit(1);
        }
    };
    retryagents::sqlite::install_panic_backup(&config.retryagent, config.db_key.clone());
    let mut mailhub = hub::MailHub::from_config(&config);

    #[cfg(target_os = "linux")]
    {
        debug!(target: "Imapfetch", "Registering Signal traps (INT, TERM)");
        let trap = Trap::trap(&[Signal::SIGINT, Signal::SIGTERM]);
        let stop_token = mailhub.get_stop_sender();
        debug!(target: "Imapfetch", "Starting signal observer thread");
        std::thread::spawn(move || {
            loop {
                match trap.wait(Instant::now() + Duration::from_millis(50)) {
                    Some(Signal::SIGINT) | Some(Signal::SIGTERM) => {
                        info!(target: "Imapfetch", "Received termination signal");
                        info!(target: "Imapfetch", "Initiating shutdown");
                        stop_token.stop();
                        return;
                    }
                    _ => {}
                }
            }
        });
    }

    mailhub.run();
}
