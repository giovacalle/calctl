mod client;
mod config;
mod core;
mod daemon;
mod dates;
mod protocol;
mod remote;
mod rrule;
mod store;

use std::ffi::OsString;
use std::io::{self, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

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
        /// Alarm in minutes before start (repeatable)
        #[arg(long = "alarm", allow_hyphen_values = true)]
        alarms: Vec<i64>,
        /// Recurrence rule (RRULE without `RRULE:` prefix)
        #[arg(long)]
        repeat: Option<String>,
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
    let raw_args: Vec<OsString> = std::env::args_os().skip(1).collect();
    if !remote::should_handle_locally(&raw_args) {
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
