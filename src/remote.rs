use std::env;
use std::ffi::OsString;
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::process::{Command, ExitCode, Stdio};
use std::thread;

use crate::protocol::ErrorBody;

/// Returns true when the invocation must stay local instead of forwarding over SSH:
/// invocations without a subcommand (empty args, `--help`, `--version`, top-level
/// flags) and the `daemon` subcommand. Help for a subcommand is decided in `main`,
/// from [`mentions_help`] and local clap parsing.
pub fn should_handle_locally(args: &[OsString]) -> bool {
    match first_subcommand(args) {
        None => true,
        Some(cmd) => cmd.as_bytes() == b"daemon",
    }
}

/// Returns true when the arguments ask for help: `-h` or `--help` before a `--`
/// separator, or `help` as the subcommand. Text that merely contains `--help`
/// (`--title 'see --help'`, `--title=--help`) does not count.
pub fn mentions_help(args: &[OsString]) -> bool {
    let help_flag = args
        .iter()
        .map(|arg| arg.as_bytes())
        .take_while(|arg| *arg != b"--")
        .any(|arg| arg == b"-h" || arg == b"--help");
    help_flag || first_subcommand(args).is_some_and(|cmd| cmd.as_bytes() == b"help")
}

fn first_subcommand(args: &[OsString]) -> Option<&OsString> {
    args.iter().find(|arg| !arg.as_bytes().starts_with(b"-"))
}

pub fn shell_quote(arg: &str) -> String {
    let mut quoted = String::with_capacity(arg.len() + 2);
    quoted.push('\'');
    for ch in arg.chars() {
        if ch == '\'' {
            quoted.push_str("'\\''");
        } else {
            quoted.push(ch);
        }
    }
    quoted.push('\'');
    quoted
}

fn resolve_ssh_command() -> Result<(String, Vec<String>), ErrorBody> {
    let Some(raw) = env::var_os("CALCTL_SSH") else {
        return Ok(("ssh".to_string(), Vec::new()));
    };
    if raw.is_empty() {
        return Ok(("ssh".to_string(), Vec::new()));
    }
    let text = raw
        .into_string()
        .map_err(|_| ErrorBody::new("invalid_input", "CALCTL_SSH must be valid UTF-8"))?;
    let mut parts = text.split_ascii_whitespace();
    let Some(program) = parts.next() else {
        return Ok(("ssh".to_string(), Vec::new()));
    };
    let prefix_args = parts.map(str::to_string).collect();
    Ok((program.to_string(), prefix_args))
}

pub fn exec(host: &str, raw_args: &[OsString]) -> Result<ExitCode, ErrorBody> {
    let (ssh_prog, ssh_prefix_args) = resolve_ssh_command()?;

    let mut quoted_args = Vec::with_capacity(raw_args.len());
    for arg in raw_args {
        let Some(s) = arg.to_str() else {
            return Err(ErrorBody::new(
                "invalid_input",
                "remote arguments must be valid UTF-8",
            ));
        };
        quoted_args.push(shell_quote(s));
    }

    let mut cmd = Command::new(&ssh_prog);
    cmd.args(&ssh_prefix_args)
        .arg(host)
        .arg("calctl")
        .args(&quoted_args)
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::piped());

    let mut child = cmd.spawn().map_err(|err| {
        ErrorBody::new(
            "host_unreachable",
            format!("failed to start `{ssh_prog}` for host `{host}`: {err}"),
        )
    })?;

    let mut stderr_pipe = child.stderr.take().expect("stderr was configured as piped");

    let (status_res, stderr_bytes) = thread::scope(|s| {
        let reader = s.spawn(move || {
            let mut buf = Vec::new();
            let _ = stderr_pipe.read_to_end(&mut buf);
            buf
        });
        let status = child.wait();
        let buf = reader.join().unwrap_or_default();
        (status, buf)
    });

    let status = status_res.map_err(|err| {
        ErrorBody::new(
            "host_unreachable",
            format!("failed waiting on `{ssh_prog}` for host `{host}`: {err}"),
        )
    })?;

    match status.code() {
        Some(255) => {
            let stderr_text = String::from_utf8_lossy(&stderr_bytes);
            let trimmed = stderr_text.trim();
            let message = if trimmed.is_empty() {
                format!("ssh to `{host}` failed (exit 255)")
            } else {
                format!("ssh to `{host}` failed: {trimmed}")
            };
            Err(ErrorBody::new("host_unreachable", message))
        }
        other => {
            if !stderr_bytes.is_empty() {
                let mut err = io::stderr().lock();
                let _ = err.write_all(&stderr_bytes);
                let _ = err.flush();
            }
            let code = other.and_then(|c| u8::try_from(c).ok()).unwrap_or(1);
            Ok(ExitCode::from(code))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_quote_handles_special_chars() {
        assert_eq!(shell_quote("plain"), "'plain'");
        assert_eq!(shell_quote(""), "''");
        assert_eq!(shell_quote("it's"), "'it'\\''s'");
        assert_eq!(shell_quote("$HOME * \"hi\""), "'$HOME * \"hi\"'");
    }

    #[test]
    fn should_handle_locally_detects_daemon_and_empty_or_flag_only() {
        let to_os = |s: &[&str]| s.iter().map(OsString::from).collect::<Vec<_>>();
        assert!(should_handle_locally(&to_os(&[])));
        assert!(should_handle_locally(&to_os(&["--help"])));
        assert!(should_handle_locally(&to_os(&["--human", "--help"])));
        assert!(should_handle_locally(&to_os(&["daemon", "serve"])));
        assert!(should_handle_locally(&to_os(&[
            "--human", "daemon", "serve"
        ])));
        assert!(!should_handle_locally(&to_os(&["ping"])));
        assert!(!should_handle_locally(&to_os(&["--human", "events"])));
        assert!(!should_handle_locally(&to_os(&["get", "--leading-dash"])));
    }

    #[test]
    fn mentions_help_finds_help_flags_before_separator_and_help_subcommand() {
        let to_os = |s: &[&str]| s.iter().map(OsString::from).collect::<Vec<_>>();
        assert!(mentions_help(&to_os(&["events", "--help"])));
        assert!(mentions_help(&to_os(&["events", "-h"])));
        assert!(mentions_help(&to_os(&["--human", "help", "events"])));
        assert!(mentions_help(&to_os(&["add", "--title", "--help"])));
        assert!(!mentions_help(&to_os(&["add", "--title", "see --help"])));
        assert!(!mentions_help(&to_os(&["add", "--title=--help"])));
        assert!(!mentions_help(&to_os(&["get", "--", "--help"])));
        assert!(!mentions_help(&to_os(&["events", "--search", "help"])));
    }
}
