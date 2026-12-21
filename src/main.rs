mod config;
mod destinations;
mod hub;
mod retryagents;
mod sources;

use log::{debug, error, info};
use signal::{trap::Trap, Signal};
use std::time::{Duration, Instant};
use clap::Parser;

#[derive(Parser)]
#[command(author,version, about, long_about = None)]
#[command(
    help_template = "{about-section}\n{author-with-newline} \n{usage-heading}  {usage} \n\n{all-args} {tab}"
)]
struct Cli {
    /// Path to config file
    #[arg(short = 'c', long, value_name = "config",required=true,)]
    config: Option<String>,
    /// Path to secrets file (passwords and database key, must have mode 0600)
    #[arg(short = 's', long, value_name = "secrets", required = true)]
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

    info!(target: "Idlemail", "Parsing configuration file");
    let secrets_file = cli.secrets.unwrap();
    let config = match config::ConfigContainer::from_file(&config_file).and_then(|mut config| {
        config.resolve_secrets(config::Secrets::from_file(&secrets_file)?)?;
        Ok(config)
    }) {
        Ok(config) => config,
        Err(err) => {
            error!(target: "Idlemail", "Failed to parse configuration file: {}\n{}", config_file, err);
            std::process::exit(1);
        }
    };
    let mut mailhub = hub::MailHub::from_config(&config);

    #[cfg(target_os = "linux")]
    {
        debug!(target: "Idlemail", "Registering Signal traps (INT, TERM)");
        let trap = Trap::trap(&[Signal::SIGINT, Signal::SIGTERM]);
        let stop_token = mailhub.get_stop_sender();
        debug!(target: "Idlemail", "Starting signal observer thread");
        std::thread::spawn(move || loop {
            match trap.wait(Instant::now() + Duration::from_millis(50)) {
                Some(Signal::SIGINT) | Some(Signal::SIGTERM) => {
                    info!(target: "Idlemail", "Received termination signal");
                    info!(target: "Idlemail", "Initiating shutdown");
                    stop_token.stop();
                    return;
                }
                _ => {}
            }
        });
    }

    mailhub.run();
}
