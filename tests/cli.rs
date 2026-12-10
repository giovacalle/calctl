use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixListener;
use std::path::Path;
use std::process::{Command, Output};
use std::thread;

use serde_json::{Value, json};
use tempfile::TempDir;

const BIN: &str = env!("CARGO_BIN_EXE_calctl");

fn temp_socket_dir() -> TempDir {
    tempfile::Builder::new()
        .prefix("cc-")
        .tempdir()
        .expect("create tempdir")
}

fn run_calctl(args: &[&str], socket_dir: &Path) -> Output {
    Command::new(BIN)
        .args(args)
        .env("CALCTL_SOCKET", socket_dir)
        .output()
        .expect("run calctl")
}

fn parse_stderr_error(output: &Output) -> Value {
    let stderr = String::from_utf8_lossy(&output.stderr);
    let json: Value = serde_json::from_str(&stderr)
        .unwrap_or_else(|e| panic!("stderr is not valid JSON ({e}): {stderr:?}"));
    json
}

#[test]
fn missing_socket_exits_10() {
    let dir = temp_socket_dir();

    for cmd in [["calendars"], ["ping"], ["version"]] {
        let out = run_calctl(&cmd, dir.path());
        assert_eq!(
            out.status.code(),
            Some(10),
            "expected exit 10 for {cmd:?}, stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            out.stdout.is_empty(),
            "expected empty stdout for {cmd:?}, got: {}",
            String::from_utf8_lossy(&out.stdout)
        );
        let err = parse_stderr_error(&out);
        assert_eq!(err["error"]["code"], "daemon_unavailable");
        assert!(
            err["error"]["message"]
                .as_str()
                .is_some_and(|m| !m.is_empty()),
            "expected non-empty error message for {cmd:?}: {err}"
        );
    }
}

#[test]
fn bad_flags_exit_2() {
    let dir = temp_socket_dir();

    for args in [
        vec!["calendars", "--no-such-flag"],
        vec![],
        vec!["no-such-subcommand"],
    ] {
        let out = run_calctl(&args, dir.path());
        assert_eq!(
            out.status.code(),
            Some(2),
            "expected exit 2 for {args:?}, stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            out.stdout.is_empty(),
            "expected empty stdout for {args:?}, got: {}",
            String::from_utf8_lossy(&out.stdout)
        );
        let err = parse_stderr_error(&out);
        assert_eq!(err["error"]["code"], "usage");
        assert!(
            err["error"]["message"]
                .as_str()
                .is_some_and(|m| !m.is_empty()),
            "expected non-empty usage message for {args:?}: {err}"
        );
    }

    for help_args in [vec!["--help"], vec!["calendars", "--help"]] {
        let out = run_calctl(&help_args, dir.path());
        assert_eq!(
            out.status.code(),
            Some(0),
            "expected exit 0 for {help_args:?}, stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

#[test]
fn version_protocol_mismatch_exits_15() {
    let dir = temp_socket_dir();
    let sock_path = dir.path().join("read.sock");
    let listener = UnixListener::bind(&sock_path).expect("bind fake read.sock");

    let server = thread::spawn(move || {
        let (stream, _) = listener.accept().expect("accept client");
        let mut reader = BufReader::new(stream.try_clone().expect("clone stream"));
        let mut line = String::new();
        reader.read_line(&mut line).expect("read request");
        let req: Value = serde_json::from_str(&line).expect("parse client request");
        let id = req["id"].as_str().expect("request id").to_string();

        let resp = json!({
            "v": 2,
            "id": id,
            "ok": true,
            "result": { "daemon": "9.9.9", "protocol": 2 }
        });
        let mut writer = stream;
        writeln!(writer, "{resp}").expect("write response");
        writer.flush().expect("flush response");
    });

    let out = run_calctl(&["version"], dir.path());
    server.join().expect("fake server thread");

    assert_eq!(
        out.status.code(),
        Some(15),
        "expected exit 15, stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        out.stdout.is_empty(),
        "expected empty stdout, got: {}",
        String::from_utf8_lossy(&out.stdout)
    );
    let err = parse_stderr_error(&out);
    assert_eq!(err["error"]["code"], "protocol_mismatch");
    assert!(
        err["error"]["message"]
            .as_str()
            .is_some_and(|m| !m.is_empty()),
        "expected non-empty message: {err}"
    );
}
