mod config;
mod crypto;
mod destinations;
mod hub;
mod retryagents;
mod sources;

use log::{debug, error, info};
use signal::{trap::Trap, Signal};
use std::time::{Duration, Instant};
use clap::{CommandFactory, Parser, Subcommand};

#[derive(Parser)]
#[command(author,version, about, long_about = None)]
#[command(
    help_template = "{about-section}\n{author-with-newline} \n{usage-heading}  {usage} \n\n{all-args} {tab}"
)]
struct Cli {
    /// Path to config file
    #[arg(short = 'c', long, value_name = "config")]
    config: Option<String>,
    /// Path to secrets file (must have mode 0600). If omitted, systemd credentials
    /// from $CREDENTIALS_DIRECTORY are used
    #[arg(short = 's', long, value_name = "secrets", global = true)]
    secrets: Option<String>,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Reads a password from stdin and prints it as `password_enc` value, encrypted
    /// with the master_key from the secrets
    EncryptPassword,
}

fn encrypt_password_command(secrets_file: Option<&str>) -> Result<(), String> {
    let secrets = config::Secrets::load(secrets_file)?;
    let master_key = secrets
        .master_key
        .ok_or("No master_key set in the secrets")?;
    let mut password = String::new();
    std::io::Read::read_to_string(&mut std::io::stdin(), &mut password)
        .map_err(|e| format!("Failed to read password from stdin: {}", e))?;
    let password = password.strip_suffix('\n').unwrap_or(&password);
    println!("{}", crypto::encrypt_password(&master_key, password)?);
    Ok(())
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
    if let Some(Command::EncryptPassword) = cli.command {
        if let Err(err) = encrypt_password_command(cli.secrets.as_deref()) {
            eprintln!("{}", err);
            std::process::exit(1);
        }
        return;
    }
    let Some(config_file) = cli.config else {
        Cli::command()
            .error(
                clap::error::ErrorKind::MissingRequiredArgument,
                "the following required arguments were not provided:\n  --config <config>",
            )
            .exit()
    };

    info!(target: "Idlemail", "Parsing configuration file");
    let secrets_file = cli.secrets;
    let config = match config::ConfigContainer::from_file(&config_file).and_then(|mut config| {
        let secrets = config::Secrets::load(secrets_file.as_deref())?;
        config.resolve_secrets(secrets)?;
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
