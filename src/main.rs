mod client;
mod protocol;

use std::io::{self, Write};
use std::process::ExitCode;

use clap::{Parser, Subcommand, error::ErrorKind};
use serde_json::{Value, json};

use crate::protocol::{ErrorBody, ErrorEnvelope, exit_code};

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

fn run(command: Command) -> Result<Value, ErrorBody> {
    match command {
        Command::Ping => client::send_read("ping", json!({})),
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
            Ok(json!({
                "client": env!("CARGO_PKG_VERSION"),
                "daemon": daemon,
                "protocol": proto,
            }))
        }
        Command::Calendars => client::send_read("calendars", json!({})),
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
        Ok(value) => {
            print_json(&value);
            ExitCode::SUCCESS
        }
        Err(error) => print_error(error),
    }
}
