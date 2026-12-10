mod client;
mod core;
mod daemon;
mod dates;
mod protocol;
mod rrule;
mod store;

use std::io::{self, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

use clap::{Parser, Subcommand, error::ErrorKind};
use serde_json::{Value, json};

use crate::dates::{format_timestamp_in_tz, parse_date_input, process_timezone, today_in};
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
    /// List events in a date range
    Events {
        /// Range start (default: today)
        #[arg(long)]
        from: Option<String>,
        /// Range end (default: +7d)
        #[arg(long)]
        to: Option<String>,
        /// Filter by calendar id or title (repeatable)
        #[arg(long = "calendar")]
        calendars: Vec<String>,
        /// Case-insensitive substring search in title, location, and notes
        #[arg(long)]
        search: Option<String>,
        /// Maximum number of events to return
        #[arg(long)]
        limit: Option<usize>,
    },
    /// Get a single event or occurrence by id
    Get {
        /// Event id or occurrence id (<seriesId>@<UTC start>)
        id: String,
    },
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
    },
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
        Command::Events {
            from,
            to,
            calendars,
            search,
            limit,
        } => {
            if limit == Some(0) {
                return Err(ErrorBody::new(
                    "invalid_input",
                    "`--limit` must be at least 1",
                ));
            }

            let tz = process_timezone();
            let today = today_in(&tz);
            let from_raw = from.as_deref().unwrap_or("today");
            let to_raw = to.as_deref().unwrap_or("+7d");

            let from_ts = parse_date_input(from_raw, &tz, today, false)
                .map_err(|e| ErrorBody::new("invalid_input", e))?;
            let to_ts = parse_date_input(to_raw, &tz, today, true)
                .map_err(|e| ErrorBody::new("invalid_input", e))?;

            if from_ts >= to_ts {
                return Err(ErrorBody::new(
                    "invalid_input",
                    "invalid range: `--from` must be before `--to`",
                ));
            }

            let params = json!({
                "from": format_timestamp_in_tz(from_ts, &tz),
                "to": format_timestamp_in_tz(to_ts, &tz),
                "calendars": calendars,
                "search": search,
                "limit": limit,
            });
            client::send_read("events", params).map(Some)
        }
        Command::Get { id } => client::send_read("get", json!({ "id": id })).map(Some),
        Command::Daemon {
            command: DaemonCommand::Serve { socket_dir },
        } => {
            let store = Arc::new(InMemoryStore::seeded());
            daemon::serve(&socket_dir, store)?;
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
