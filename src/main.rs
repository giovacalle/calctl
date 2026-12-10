mod client;
mod core;
mod daemon;
#[cfg(target_os = "macos")]
mod eventkit;
#[cfg(target_os = "macos")]
mod install;
#[cfg(target_os = "macos")]
mod launchd;
mod protocol;
mod store;

use std::io::{self, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use clap::{Parser, Subcommand, error::ErrorKind};
use serde_json::{Value, json};

use crate::protocol::{ErrorBody, ErrorEnvelope, exit_code};
use crate::store::InMemoryStore;

#[derive(Parser)]
#[command(name = "calctl", version, about = "Apple Calendar CLI and daemon")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Check daemon connectivity
    Ping,
    /// Print client, daemon and protocol versions
    Version,
    /// List calendars
    Calendars,
    /// Manage the local daemon
    Daemon {
        #[command(subcommand)]
        command: DaemonCommand,
    },
}

#[derive(Subcommand)]
enum DaemonCommand {
    /// Serve the protocol on local Unix sockets
    Serve {
        /// Directory where read.sock and write.sock are created
        #[arg(long, env = "CALCTL_SOCKET")]
        socket_dir: PathBuf,
        /// Exit after this many seconds with no active requests
        #[arg(long, value_parser = clap::value_parser!(u64).range(1..))]
        idle_timeout: Option<u64>,
    },
    /// Build, sign, and register the macOS EventKit LaunchAgent
    #[cfg(target_os = "macos")]
    Install {
        /// Maximum seconds to wait for Calendar access consent
        #[arg(long, default_value_t = 120)]
        wait: u64,
    },
    /// Report LaunchAgent load state, Calendar access, and daemon version
    #[cfg(target_os = "macos")]
    Status,
    /// Remove the LaunchAgent, app bundle, sockets, signing keychain, and TCC entry
    #[cfg(target_os = "macos")]
    Uninstall,
    /// Run as a launchd socket-activated EventKit daemon (internal)
    #[cfg(target_os = "macos")]
    #[command(hide = true)]
    Agent,
}

fn print_json(value: &Value) {
    let mut out = io::stdout().lock();
    let line = serde_json::to_string(value).expect("JSON serialization cannot fail");
    let _ = writeln!(out, "{line}");
}

fn print_error(error: ErrorBody) -> ExitCode {
    let code = exit_code(&error.code);
    let envelope = ErrorEnvelope { error };
    let line = serde_json::to_string(&envelope).expect("error JSON serialization cannot fail");
    let mut err = io::stderr().lock();
    let _ = writeln!(err, "{line}");
    ExitCode::from(code)
}

fn run(command: Command) -> Result<Option<Value>, ErrorBody> {
    match command {
        Command::Ping => client::send_read("ping", json!({})).map(Some),
        Command::Version => {
            let ping = client::send_read("ping", json!({}))?;
            let daemon = ping.get("daemon").and_then(Value::as_str).ok_or_else(|| {
                ErrorBody::new(
                    "daemon_unavailable",
                    "invalid ping response: missing `daemon` version",
                )
            })?;
            let proto = ping
                .get("protocol")
                .and_then(Value::as_u64)
                .ok_or_else(|| {
                    ErrorBody::new(
                        "daemon_unavailable",
                        "invalid ping response: missing `protocol` version",
                    )
                })?;
            Ok(Some(json!({
                "client": env!("CARGO_PKG_VERSION"),
                "daemon": daemon,
                "protocol": proto,
            })))
        }
        Command::Calendars => client::send_read("calendars", json!({})).map(Some),
        Command::Daemon {
            command:
                DaemonCommand::Serve {
                    socket_dir,
                    idle_timeout,
                },
        } => {
            let store = Arc::new(InMemoryStore::seeded());
            daemon::serve(&socket_dir, store, idle_timeout.map(Duration::from_secs))?;
            Ok(None)
        }
        #[cfg(target_os = "macos")]
        Command::Daemon {
            command: DaemonCommand::Install { wait },
        } => install::install(wait).map(Some),
        #[cfg(target_os = "macos")]
        Command::Daemon {
            command: DaemonCommand::Status,
        } => install::status().map(Some),
        #[cfg(target_os = "macos")]
        Command::Daemon {
            command: DaemonCommand::Uninstall,
        } => install::uninstall().map(Some),
        #[cfg(target_os = "macos")]
        Command::Daemon {
            command: DaemonCommand::Agent,
        } => {
            launchd::run_agent()?;
            Ok(None)
        }
    }
}

fn main() -> ExitCode {
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(err) => match err.kind() {
            ErrorKind::DisplayHelp | ErrorKind::DisplayVersion => {
                let _ = err.print();
                return ExitCode::SUCCESS;
            }
            _ => {
                return print_error(ErrorBody::new("usage", err.to_string().trim_end()));
            }
        },
    };

    match run(cli.command) {
        Ok(Some(value)) => {
            print_json(&value);
            ExitCode::SUCCESS
        }
        Ok(None) => ExitCode::SUCCESS,
        Err(error) => print_error(error),
    }
}
