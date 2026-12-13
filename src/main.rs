mod client;
mod config;
mod core;
mod daemon;
mod dates;
#[cfg(target_os = "macos")]
mod eventkit;
#[cfg(target_os = "macos")]
mod install;
#[cfg(target_os = "macos")]
mod launchd;
mod protocol;
mod remote;
mod rrule;
mod store;

use std::ffi::OsString;
use std::io::{self, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use clap::{Parser, Subcommand, error::ErrorKind};
use serde_json::{Value, json};

use crate::dates::{
    format_timestamp_in_tz, parse_civil_date, parse_date_input, parse_duration, process_timezone,
    today_in,
};
use crate::protocol::{ErrorBody, ErrorEnvelope, exit_code};
use crate::store::InMemoryStore;

#[derive(Parser)]
#[command(name = "calctl", version, about = "Apple Calendar CLI and daemon")]
struct Cli {
    /// Print readable tables instead of JSON
    #[arg(long, global = true)]
    human: bool,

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
    /// Find free time slots in a date range
    Free {
        /// Range start
        #[arg(long)]
        from: String,
        /// Range end
        #[arg(long)]
        to: String,
        /// Minimum slot duration (e.g. 30m, 1h30m, PT1H)
        #[arg(long, allow_hyphen_values = true)]
        duration: String,
        /// Filter by calendar id or title (repeatable)
        #[arg(long = "calendar")]
        calendars: Vec<String>,
        /// Treat all-day events as busy
        #[arg(long)]
        all_day_blocks: bool,
    },
    /// Create a new event
    Add {
        /// Target calendar id or title
        #[arg(long)]
        calendar: String,
        /// Event title
        #[arg(long)]
        title: String,
        /// Event start (ISO-8601, today, tomorrow, +Nd; date-only for --all-day)
        #[arg(long)]
        start: String,
        /// Event end (ISO-8601; inclusive date for --all-day)
        #[arg(long, conflicts_with = "duration")]
        end: Option<String>,
        /// Event duration (e.g. 30m, 1h, PT1H)
        #[arg(long, conflicts_with = "end", allow_hyphen_values = true)]
        duration: Option<String>,
        /// Create an all-day event
        #[arg(long)]
        all_day: bool,
        /// Event location
        #[arg(long)]
        location: Option<String>,
        /// Event notes
        #[arg(long)]
        notes: Option<String>,
        /// Event URL
        #[arg(long)]
        url: Option<String>,
        /// Alarm in minutes before start (repeatable); replaces the calendar's default alert
        #[arg(long = "alarm", allow_hyphen_values = true)]
        alarms: Vec<i64>,
        /// Recurrence rule (RRULE without `RRULE:` prefix)
        #[arg(long)]
        repeat: Option<String>,
    },
    /// Update an existing event or occurrence
    Update {
        /// Event id or occurrence id (<seriesId>@<UTC start>)
        id: String,
        /// Target calendar id or title
        #[arg(long)]
        calendar: Option<String>,
        /// Event title
        #[arg(long)]
        title: Option<String>,
        /// Event start
        #[arg(long)]
        start: Option<String>,
        /// Event end
        #[arg(long, conflicts_with = "duration")]
        end: Option<String>,
        /// Event duration (e.g. 30m, 1h, PT1H)
        #[arg(long, conflicts_with = "end", allow_hyphen_values = true)]
        duration: Option<String>,
        /// Set or clear all-day mode
        #[arg(long, num_args = 0..=1, default_missing_value = "true")]
        all_day: Option<bool>,
        /// Event location (empty string clears)
        #[arg(long)]
        location: Option<String>,
        /// Event notes (empty string clears)
        #[arg(long)]
        notes: Option<String>,
        /// Event URL (empty string clears)
        #[arg(long)]
        url: Option<String>,
        /// Replace alarms, default alert included, in minutes before start (repeatable)
        #[arg(long = "alarm", allow_hyphen_values = true)]
        alarms: Option<Vec<i64>>,
        /// Recurrence rule (RRULE without `RRULE:` prefix)
        #[arg(long, conflicts_with = "no_repeat")]
        repeat: Option<String>,
        /// Remove the recurrence rule (valid only with `--span all`)
        #[arg(long, conflicts_with = "repeat")]
        no_repeat: bool,
        /// Span for recurring events: this, future, or all
        #[arg(long, default_value = "this")]
        span: String,
    },
    /// Delete an event or occurrence
    Delete {
        /// Event id or occurrence id (<seriesId>@<UTC start>)
        id: String,
        /// Span for recurring events: this, future, or all
        #[arg(long, default_value = "this")]
        span: String,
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

fn print_table(headers: &[&str], rows: &[Vec<String>]) {
    let mut widths: Vec<usize> = headers.iter().map(|h| h.chars().count()).collect();
    for row in rows {
        for (idx, cell) in row.iter().enumerate() {
            if let Some(w) = widths.get_mut(idx) {
                *w = (*w).max(cell.chars().count());
            }
        }
    }

    let mut out = io::stdout().lock();
    let write_row = |out: &mut io::StdoutLock<'_>, cells: &[&str]| {
        let last = cells.len().saturating_sub(1);
        for (idx, cell) in cells.iter().enumerate() {
            if idx == last {
                let _ = write!(out, "{cell}");
            } else {
                let pad = widths[idx].saturating_sub(cell.chars().count()) + 2;
                let _ = write!(out, "{cell}{:pad$}", "");
            }
        }
        let _ = writeln!(out);
    };

    write_row(&mut out, headers);
    for row in rows {
        let refs: Vec<&str> = row.iter().map(String::as_str).collect();
        write_row(&mut out, &refs);
    }
}

fn print_human_calendars(value: &Value) {
    let rows: Vec<Vec<String>> = value
        .as_array()
        .map(|arr| {
            arr.iter()
                .map(|c| {
                    vec![
                        c["id"].as_str().unwrap_or("").to_string(),
                        c["title"].as_str().unwrap_or("").to_string(),
                        c["source"].as_str().unwrap_or("").to_string(),
                        if c["writable"].as_bool().unwrap_or(false) {
                            "yes"
                        } else {
                            "no"
                        }
                        .to_string(),
                        if c["default"].as_bool().unwrap_or(false) {
                            "yes"
                        } else {
                            "no"
                        }
                        .to_string(),
                    ]
                })
                .collect()
        })
        .unwrap_or_default();
    print_table(&["ID", "TITLE", "SOURCE", "WRITABLE", "DEFAULT"], &rows);
}

fn print_human_events(value: &Value) {
    let rows: Vec<Vec<String>> = value
        .as_array()
        .map(|arr| {
            arr.iter()
                .map(|e| {
                    vec![
                        e["start"].as_str().unwrap_or("").to_string(),
                        e["end"].as_str().unwrap_or("").to_string(),
                        e["calendar_title"].as_str().unwrap_or("").to_string(),
                        e["title"].as_str().unwrap_or("").to_string(),
                        e["id"].as_str().unwrap_or("").to_string(),
                    ]
                })
                .collect()
        })
        .unwrap_or_default();
    print_table(&["START", "END", "CALENDAR", "TITLE", "ID"], &rows);
}

fn print_human_free(value: &Value) {
    let rows: Vec<Vec<String>> = value
        .as_array()
        .map(|arr| {
            arr.iter()
                .map(|slot| {
                    vec![
                        slot["start"].as_str().unwrap_or("").to_string(),
                        slot["end"].as_str().unwrap_or("").to_string(),
                    ]
                })
                .collect()
        })
        .unwrap_or_default();
    print_table(&["START", "END"], &rows);
}

fn print_error(error: ErrorBody) -> ExitCode {
    let code = exit_code(&error.code);
    let envelope = ErrorEnvelope { error };
    let line = serde_json::to_string(&envelope).expect("error JSON serialization cannot fail");
    let mut err = io::stderr().lock();
    let _ = writeln!(err, "{line}");
    ExitCode::from(code)
}

fn parse_cli_range(
    from_raw: &str,
    to_raw: &str,
    tz: &jiff::tz::TimeZone,
) -> Result<(jiff::Timestamp, jiff::Timestamp), ErrorBody> {
    let today = today_in(tz);
    let from_ts = parse_date_input(from_raw, tz, today, false)
        .map_err(|e| ErrorBody::new("invalid_input", e))?;
    let to_ts = parse_date_input(to_raw, tz, today, true)
        .map_err(|e| ErrorBody::new("invalid_input", e))?;

    if from_ts >= to_ts {
        return Err(ErrorBody::new(
            "invalid_input",
            "invalid range: `--from` must be before `--to`",
        ));
    }

    Ok((from_ts, to_ts))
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
            let from_raw = from.as_deref().unwrap_or("today");
            let to_raw = to.as_deref().unwrap_or("+7d");
            let (from_ts, to_ts) = parse_cli_range(from_raw, to_raw, &tz)?;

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
        Command::Free {
            from,
            to,
            duration,
            calendars,
            all_day_blocks,
        } => {
            let tz = process_timezone();
            let (from_ts, to_ts) = parse_cli_range(&from, &to, &tz)?;
            let dur = parse_duration(&duration).map_err(|e| ErrorBody::new("invalid_input", e))?;

            let params = json!({
                "from": format_timestamp_in_tz(from_ts, &tz),
                "to": format_timestamp_in_tz(to_ts, &tz),
                "duration_seconds": dur.as_secs(),
                "calendars": calendars,
                "all_day_blocks": all_day_blocks,
            });
            client::send_read("free", params).map(Some)
        }
        Command::Add {
            calendar,
            title,
            start,
            end,
            duration,
            all_day,
            location,
            notes,
            url,
            alarms,
            repeat,
        } => {
            let tz = process_timezone();
            let today = today_in(&tz);

            let (start_param, end_param) = if all_day {
                if duration.is_some() {
                    return Err(ErrorBody::new(
                        "invalid_input",
                        "`--duration` cannot be used with `--all-day`",
                    ));
                }
                let start_date = parse_civil_date(&start, today)
                    .map_err(|e| ErrorBody::new("invalid_input", e))?;
                let end_date = match end {
                    Some(raw) => parse_civil_date(&raw, today)
                        .map_err(|e| ErrorBody::new("invalid_input", e))?,
                    None => start_date,
                };
                if end_date < start_date {
                    return Err(ErrorBody::new(
                        "invalid_input",
                        "`--end` date must be on or after `--start` date",
                    ));
                }
                (start_date.to_string(), end_date.to_string())
            } else {
                let start_ts = parse_date_input(&start, &tz, today, false)
                    .map_err(|e| ErrorBody::new("invalid_input", e))?;
                let end_ts = match (end, duration) {
                    (Some(raw_end), None) => parse_date_input(&raw_end, &tz, today, false)
                        .map_err(|e| ErrorBody::new("invalid_input", e))?,
                    (None, Some(raw_dur)) => {
                        let dur = parse_duration(&raw_dur)
                            .map_err(|e| ErrorBody::new("invalid_input", e))?;
                        start_ts.checked_add(dur).map_err(|e| {
                            ErrorBody::new("invalid_input", format!("event end out of range: {e}"))
                        })?
                    }
                    (None, None) => {
                        return Err(ErrorBody::new(
                            "invalid_input",
                            "timed event requires either `--end` or `--duration`",
                        ));
                    }
                    (Some(_), Some(_)) => unreachable!("clap enforces --end/--duration conflict"),
                };
                if end_ts <= start_ts {
                    return Err(ErrorBody::new(
                        "invalid_input",
                        "`--end` must be after `--start`",
                    ));
                }
                (
                    format_timestamp_in_tz(start_ts, &tz),
                    format_timestamp_in_tz(end_ts, &tz),
                )
            };

            let params = json!({
                "calendar": calendar,
                "title": title,
                "all_day": all_day,
                "start": start_param,
                "end": end_param,
                "location": location,
                "notes": notes,
                "url": url,
                "alarms": alarms,
                "repeat": repeat,
            });
            client::send_write("add", params).map(Some)
        }
        Command::Update {
            id,
            calendar,
            title,
            start,
            end,
            duration,
            all_day,
            location,
            notes,
            url,
            alarms,
            repeat,
            no_repeat,
            span,
        } => {
            let tz = process_timezone();
            let today = today_in(&tz);
            let mut changes = serde_json::Map::new();

            if let Some(cal) = calendar {
                changes.insert("calendar".to_string(), json!(cal));
            }
            if let Some(t) = title {
                changes.insert("title".to_string(), json!(t));
            }
            if let Some(ad) = all_day {
                changes.insert("all_day".to_string(), json!(ad));
            }

            if all_day == Some(true) {
                if duration.is_some() {
                    return Err(ErrorBody::new(
                        "invalid_input",
                        "`--duration` cannot be used with `--all-day`",
                    ));
                }
                if let Some(raw_start) = start {
                    let d = parse_civil_date(&raw_start, today)
                        .map_err(|e| ErrorBody::new("invalid_input", e))?;
                    changes.insert("start_date".to_string(), json!(d.to_string()));
                }
                if let Some(raw_end) = end {
                    let d = parse_civil_date(&raw_end, today)
                        .map_err(|e| ErrorBody::new("invalid_input", e))?;
                    changes.insert("end_date".to_string(), json!(d.to_string()));
                }
            } else {
                if let Some(raw_start) = start {
                    let ts = parse_date_input(&raw_start, &tz, today, false)
                        .map_err(|e| ErrorBody::new("invalid_input", e))?;
                    changes.insert("start".to_string(), json!(format_timestamp_in_tz(ts, &tz)));
                }
                if let Some(raw_end) = end {
                    let ts = parse_date_input(&raw_end, &tz, today, false)
                        .map_err(|e| ErrorBody::new("invalid_input", e))?;
                    changes.insert("end".to_string(), json!(format_timestamp_in_tz(ts, &tz)));
                }
                if let Some(raw_dur) = duration {
                    let dur =
                        parse_duration(&raw_dur).map_err(|e| ErrorBody::new("invalid_input", e))?;
                    changes.insert("duration_seconds".to_string(), json!(dur.as_secs()));
                }
            }

            if let Some(loc) = location {
                changes.insert("location".to_string(), json!(loc));
            }
            if let Some(n) = notes {
                changes.insert("notes".to_string(), json!(n));
            }
            if let Some(u) = url {
                changes.insert("url".to_string(), json!(u));
            }
            if let Some(a) = alarms {
                changes.insert("alarms".to_string(), json!(a));
            }
            if let Some(r) = repeat {
                changes.insert("repeat".to_string(), json!(r));
            } else if no_repeat {
                changes.insert("repeat".to_string(), Value::Null);
            }

            let params = json!({
                "id": id,
                "span": span,
                "changes": Value::Object(changes),
            });
            client::send_write("update", params).map(Some)
        }
        Command::Delete { id, span } => {
            client::send_write("delete", json!({ "id": id, "span": span })).map(Some)
        }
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

/// True when the invocation asks for help and the local binary answers it: help is
/// requested (`-h`/`--help` before `--`, or the `help` subcommand) and local parsing
/// stops, either to print help or with the usage error found first. Such invocations
/// never reach SSH. When the command parses, the help token was an option value
/// (`--duration --help`), so the command is forwarded as usual.
fn is_local_help(raw_args: &[OsString]) -> bool {
    let argv = std::iter::once(OsString::from("calctl")).chain(raw_args.iter().cloned());
    remote::mentions_help(raw_args) && Cli::try_parse_from(argv).is_err()
}

fn main() -> ExitCode {
    let raw_args: Vec<OsString> = std::env::args_os().skip(1).collect();
    if !remote::should_handle_locally(&raw_args) && !is_local_help(&raw_args) {
        match config::resolve_host() {
            Ok(Some(host)) => {
                return match remote::exec(&host, &raw_args) {
                    Ok(code) => code,
                    Err(error) => print_error(error),
                };
            }
            Ok(None) => {}
            Err(error) => return print_error(error),
        }
    }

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

    let human_kind = match &cli.command {
        Command::Calendars => Some("calendars"),
        Command::Events { .. } => Some("events"),
        Command::Free { .. } => Some("free"),
        _ => None,
    };

    match run(cli.command) {
        Ok(Some(value)) => {
            if cli.human {
                match human_kind {
                    Some("calendars") => print_human_calendars(&value),
                    Some("events") => print_human_events(&value),
                    Some("free") => print_human_free(&value),
                    _ => print_json(&value),
                }
            } else {
                print_json(&value);
            }
            ExitCode::SUCCESS
        }
        Ok(None) => ExitCode::SUCCESS,
        Err(error) => print_error(error),
    }
}
