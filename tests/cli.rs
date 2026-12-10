use std::collections::BTreeSet;
use std::fs;
use std::io::{BufRead, BufReader, ErrorKind as IoErrorKind, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::process::{Child, Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tempfile::TempDir;

const BIN: &str = env!("CARGO_BIN_EXE_calctl");
const MAX_REQUEST_BYTES: usize = 1_048_576;

struct Daemon {
    child: Child,
    dir: TempDir,
}

impl Daemon {
    fn start() -> Self {
        let dir = temp_socket_dir();
        let child = Command::new(BIN)
            .args(["daemon", "serve", "--socket-dir"])
            .arg(dir.path())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn calctl daemon serve");
        Self::wait_ready(child, dir)
    }

    fn start_via_env() -> Self {
        let dir = temp_socket_dir();
        let child = Command::new(BIN)
            .args(["daemon", "serve"])
            .env("CALCTL_SOCKET", dir.path())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn calctl daemon serve via env");
        Self::wait_ready(child, dir)
    }

    fn wait_ready(mut child: Child, dir: TempDir) -> Self {
        let sock_path = dir.path().join("read.sock");
        let deadline = Instant::now() + Duration::from_secs(5);

        loop {
            if let Some(status) = child.try_wait().expect("poll daemon child") {
                panic!("daemon exited before becoming ready: {status}");
            }

            if let Ok(resp) = raw_request(
                &sock_path,
                r#"{"v":1,"id":"ready","op":"ping","params":{}}"#,
            ) && resp["ok"] == true
            {
                return Self { child, dir };
            }

            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!(
                    "timed out waiting for daemon readiness on {}",
                    sock_path.display()
                );
            }

            thread::sleep(Duration::from_millis(10));
        }
    }

    fn socket_dir(&self) -> &Path {
        self.dir.path()
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn raw_request(sock_path: &Path, line: &str) -> Result<Value, String> {
    let mut stream = UnixStream::connect(sock_path).map_err(|e| format!("connect: {e}"))?;
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .map_err(|e| format!("set_read_timeout: {e}"))?;
    stream
        .set_write_timeout(Some(Duration::from_secs(2)))
        .map_err(|e| format!("set_write_timeout: {e}"))?;

    stream
        .write_all(line.as_bytes())
        .map_err(|e| format!("write: {e}"))?;
    stream
        .write_all(b"\n")
        .map_err(|e| format!("write newline: {e}"))?;
    stream.flush().map_err(|e| format!("flush: {e}"))?;

    let mut reader = BufReader::new(stream);
    let mut resp = String::new();
    let n = reader
        .read_line(&mut resp)
        .map_err(|e| format!("read_line: {e}"))?;
    if n == 0 {
        return Err("EOF before response".to_string());
    }
    serde_json::from_str(&resp).map_err(|e| format!("parse JSON ({e}): {resp:?}"))
}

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

#[test]
fn ping_answers_on_read_and_write_sockets() {
    let daemon = Daemon::start();
    let read_sock = daemon.socket_dir().join("read.sock");
    let write_sock = daemon.socket_dir().join("write.sock");

    for sock in [&read_sock, &write_sock] {
        let mode = fs::metadata(sock)
            .unwrap_or_else(|e| panic!("stat {}: {e}", sock.display()))
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(
            mode,
            0o600,
            "expected mode 0600 on {}, got {mode:#o}",
            sock.display()
        );
    }

    let out = run_calctl(&["ping"], daemon.socket_dir());
    assert_eq!(
        out.status.code(),
        Some(0),
        "expected exit 0, stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.stderr.is_empty());
    let stdout: Value = serde_json::from_slice(&out.stdout).expect("ping stdout JSON");
    assert_eq!(stdout["protocol"], 1);
    assert_eq!(stdout["daemon"], env!("CARGO_PKG_VERSION"));

    let write_resp = raw_request(&write_sock, r#"{"v":1,"id":"w1","op":"ping","params":{}}"#)
        .expect("ping on write.sock");
    assert_eq!(write_resp["v"], 1);
    assert_eq!(write_resp["id"], "w1");
    assert_eq!(write_resp["ok"], true);
    assert_eq!(write_resp["result"]["protocol"], 1);
}

#[test]
fn daemon_serve_accepts_calctl_socket_env() {
    let daemon = Daemon::start_via_env();
    let out = run_calctl(&["ping"], daemon.socket_dir());
    assert_eq!(
        out.status.code(),
        Some(0),
        "expected exit 0, stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout: Value = serde_json::from_slice(&out.stdout).expect("ping stdout JSON");
    assert_eq!(stdout["protocol"], 1);
}

#[test]
fn calendars_returns_spec_shape() {
    let daemon = Daemon::start();
    let out = run_calctl(&["calendars"], daemon.socket_dir());
    assert_eq!(
        out.status.code(),
        Some(0),
        "expected exit 0, stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.stderr.is_empty());

    let calendars: Value = serde_json::from_slice(&out.stdout).expect("calendars stdout JSON");
    let list = calendars
        .as_array()
        .expect("calendars must be a JSON array");
    assert!(!list.is_empty(), "seeded calendars must not be empty");

    let expected_keys: BTreeSet<&str> = [
        "id",
        "title",
        "source",
        "source_type",
        "color",
        "writable",
        "default",
    ]
    .into_iter()
    .collect();
    let valid_source_types = [
        "local",
        "exchange",
        "caldav",
        "mobileme",
        "subscribed",
        "birthdays",
    ];

    let mut default_count = 0usize;
    let mut read_only_count = 0usize;

    for cal in list {
        let obj = cal.as_object().expect("calendar entry must be an object");
        let keys: BTreeSet<&str> = obj.keys().map(String::as_str).collect();
        assert_eq!(keys, expected_keys, "unexpected calendar keys: {cal}");

        assert!(obj["id"].as_str().is_some_and(|s| !s.is_empty()));
        assert!(obj["title"].as_str().is_some_and(|s| !s.is_empty()));
        assert!(obj["source"].as_str().is_some_and(|s| !s.is_empty()));

        let source_type = obj["source_type"].as_str().expect("source_type string");
        assert!(
            valid_source_types.contains(&source_type),
            "unexpected source_type: {source_type}"
        );

        let color = obj["color"].as_str().expect("color string");
        assert_eq!(color.len(), 7, "color must be #RRGGBB: {color}");
        assert!(color.starts_with('#'), "color must start with #: {color}");
        assert!(
            color[1..].bytes().all(|b| b.is_ascii_hexdigit()),
            "color must be hex: {color}"
        );

        let writable = obj["writable"].as_bool().expect("writable bool");
        let default = obj["default"].as_bool().expect("default bool");
        if default {
            default_count += 1;
        }
        if !writable {
            read_only_count += 1;
        }
    }

    assert_eq!(default_count, 1, "expected exactly one default calendar");
    assert!(
        read_only_count >= 1,
        "expected at least one read-only calendar"
    );
}

#[test]
fn version_reports_client_daemon_protocol() {
    let daemon = Daemon::start();
    let out = run_calctl(&["version"], daemon.socket_dir());
    assert_eq!(
        out.status.code(),
        Some(0),
        "expected exit 0, stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.stderr.is_empty());

    let stdout: Value = serde_json::from_slice(&out.stdout).expect("version stdout JSON");
    let obj = stdout.as_object().expect("version must be JSON object");
    let keys: BTreeSet<&str> = obj.keys().map(String::as_str).collect();
    let expected: BTreeSet<&str> = ["client", "daemon", "protocol"].into_iter().collect();
    assert_eq!(keys, expected);
    assert_eq!(obj["client"], env!("CARGO_PKG_VERSION"));
    assert_eq!(obj["daemon"], env!("CARGO_PKG_VERSION"));
    assert_eq!(obj["protocol"], 1);
}

#[test]
fn daemon_rejects_protocol_mismatch() {
    let daemon = Daemon::start();
    let read_sock = daemon.socket_dir().join("read.sock");

    for (raw, expected_id) in [
        (r#"{"v":2,"id":"x","op":"ping","params":{}}"#, "x"),
        (r#"{"v":2,"id":"x2","future_payload":true}"#, "x2"),
    ] {
        let resp = raw_request(&read_sock, raw).expect("mismatch response");
        assert_eq!(resp["v"], 1);
        assert_eq!(resp["id"], expected_id);
        assert_eq!(resp["ok"], false);
        assert_eq!(resp["error"]["code"], "protocol_mismatch");
        assert!(
            resp["error"]["message"]
                .as_str()
                .is_some_and(|m| !m.is_empty()),
            "expected non-empty error message: {resp}"
        );
    }
}

#[test]
fn oversized_request_rejected_daemon_survives() {
    let daemon = Daemon::start();
    let read_sock = daemon.socket_dir().join("read.sock");

    // Pin exact boundary: 1_048_576 bytes before '\n' is accepted.
    let prefix = r#"{"v":1,"id":"exact-limit","op":"ping","params":{"#;
    let suffix = "}}";
    let pad_len = MAX_REQUEST_BYTES - prefix.len() - suffix.len();
    let mut exact_req = String::with_capacity(MAX_REQUEST_BYTES);
    exact_req.push_str(prefix);
    exact_req.extend(std::iter::repeat_n(' ', pad_len));
    exact_req.push_str(suffix);
    assert_eq!(exact_req.len(), MAX_REQUEST_BYTES);

    let exact_resp = raw_request(&read_sock, &exact_req).expect("exact-limit request");
    assert_eq!(exact_resp["v"], 1);
    assert_eq!(exact_resp["id"], "exact-limit");
    assert_eq!(exact_resp["ok"], true);
    assert_eq!(exact_resp["result"]["protocol"], 1);

    // Oversized: 1_048_577 bytes before '\n' is rejected and closes the connection.
    let stream = UnixStream::connect(&read_sock).expect("connect for oversized request");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("set_read_timeout");
    let mut writer_stream = stream.try_clone().expect("clone stream");

    let writer = thread::spawn(move || {
        let mut payload = vec![b'a'; MAX_REQUEST_BYTES + 1];
        payload.push(b'\n');
        match writer_stream.write_all(&payload) {
            Ok(()) => {
                let _ = writer_stream.flush();
            }
            Err(e)
                if matches!(
                    e.kind(),
                    IoErrorKind::BrokenPipe | IoErrorKind::ConnectionReset
                ) => {}
            Err(e) => panic!("unexpected write error on oversized request: {e}"),
        }
    });

    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    let n = reader
        .read_line(&mut line)
        .expect("read oversized error response");
    assert!(n > 0, "expected error response before close");
    let resp: Value = serde_json::from_str(&line).expect("parse oversized error JSON");
    assert_eq!(resp["v"], 1);
    assert_eq!(resp["ok"], false);
    assert_eq!(resp["error"]["code"], "invalid_input");

    // Verify the connection is closed after the error response (EOF or ECONNRESET).
    let mut extra = String::new();
    match reader.read_line(&mut extra) {
        Ok(0) => {}
        Err(e) if e.kind() == IoErrorKind::ConnectionReset => {}
        other => panic!("expected closed connection after oversized request, got: {other:?}"),
    }

    writer.join().expect("join writer thread");

    // Daemon survives and serves subsequent requests normally.
    let out = run_calctl(&["calendars"], daemon.socket_dir());
    assert_eq!(
        out.status.code(),
        Some(0),
        "expected daemon to survive, stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let calendars: Value = serde_json::from_slice(&out.stdout).expect("calendars JSON");
    assert!(calendars.is_array());
}

#[test]
fn daemon_log_records_ops_without_personal_data() {
    let dir = temp_socket_dir();
    let mut child = Command::new(BIN)
        .args(["daemon", "serve", "--socket-dir"])
        .arg(dir.path())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn calctl daemon serve");

    let mut stderr_pipe = child.stderr.take().expect("stderr pipe");
    let daemon = Daemon::wait_ready(child, dir);
    let read_sock = daemon.socket_dir().join("read.sock");

    let ping = raw_request(&read_sock, r#"{"v":1,"id":"1","op":"ping","params":{}}"#)
        .expect("ping request");
    assert_eq!(ping["ok"], true);

    let cals = raw_request(
        &read_sock,
        r#"{"v":1,"id":"2","op":"calendars","params":{}}"#,
    )
    .expect("calendars request");
    assert_eq!(cals["ok"], true);

    let unknown = raw_request(
        &read_sock,
        r#"{"v":1,"id":"x","op":"Dentist with Anna","params":{}}"#,
    )
    .expect("unknown op request");
    assert_eq!(unknown["ok"], false);
    assert_eq!(unknown["error"]["code"], "invalid_input");

    let malformed = raw_request(&read_sock, "not valid json { Dentist Anna").expect("malformed");
    assert_eq!(malformed["ok"], false);
    assert_eq!(malformed["error"]["code"], "invalid_input");

    let mismatch = raw_request(&read_sock, r#"{"v":2,"id":"m","op":"ping","params":{}}"#)
        .expect("protocol mismatch");
    assert_eq!(mismatch["ok"], false);
    assert_eq!(mismatch["error"]["code"], "protocol_mismatch");

    // Oversized request containing personal data.
    {
        let stream = UnixStream::connect(&read_sock).expect("connect for oversized request");
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("set_read_timeout");
        let mut writer_stream = stream.try_clone().expect("clone stream");
        let writer = thread::spawn(move || {
            let pattern = b"Dentist Anna ";
            let mut payload = Vec::with_capacity(MAX_REQUEST_BYTES + pattern.len() + 1);
            while payload.len() <= MAX_REQUEST_BYTES {
                payload.extend_from_slice(pattern);
            }
            payload.push(b'\n');
            let _ = writer_stream.write_all(&payload);
            let _ = writer_stream.flush();
        });
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        let n = reader
            .read_line(&mut line)
            .expect("read oversized error response");
        assert!(n > 0);
        let resp: Value = serde_json::from_str(&line).expect("parse oversized error");
        assert_eq!(resp["error"]["code"], "invalid_input");
        writer.join().expect("join oversized writer");
    }

    // One final request ensures prior log lines have been written before termination.
    let final_ping = raw_request(&read_sock, r#"{"v":1,"id":"end","op":"ping","params":{}}"#)
        .expect("final ping");
    assert_eq!(final_ping["ok"], true);

    drop(daemon);

    let mut stderr = String::new();
    stderr_pipe
        .read_to_string(&mut stderr)
        .expect("read daemon stderr");

    for forbidden in ["Home", "Work", "Holidays", "Dentist", "Anna"] {
        assert!(
            !stderr.contains(forbidden),
            "daemon log leaked {forbidden:?}:\n{stderr}"
        );
    }

    let lines: Vec<&str> = stderr.lines().filter(|l| !l.trim().is_empty()).collect();
    assert!(
        lines.len() >= 7,
        "expected at least 7 log lines, got {}:\n{stderr}",
        lines.len()
    );

    let expected_keys: BTreeSet<&str> = ["ts", "op", "ms", "outcome"].into_iter().collect();
    let allowed_ops = ["ping", "calendars", "invalid"];
    let allowed_outcomes = ["ok", "invalid_input", "protocol_mismatch"];

    let mut seen_ping_ok = false;
    let mut seen_calendars_ok = false;
    let mut invalid_input_count = 0usize;
    let mut seen_protocol_mismatch = false;

    for line in lines {
        let entry: Value = serde_json::from_str(line)
            .unwrap_or_else(|e| panic!("log line is not valid JSON ({e}): {line:?}"));
        let obj = entry.as_object().expect("log line must be JSON object");
        let keys: BTreeSet<&str> = obj.keys().map(String::as_str).collect();
        assert_eq!(keys, expected_keys, "unexpected log keys: {entry}");
        assert!(obj["ts"].as_u64().is_some_and(|t| t > 0), "bad ts: {entry}");
        assert!(obj["ms"].as_u64().is_some(), "bad ms: {entry}");

        let op = obj["op"].as_str().expect("op must be string");
        let outcome = obj["outcome"].as_str().expect("outcome must be string");
        assert!(allowed_ops.contains(&op), "unexpected op {op:?}: {entry}");
        assert!(
            allowed_outcomes.contains(&outcome),
            "unexpected outcome {outcome:?}: {entry}"
        );

        match (op, outcome) {
            ("ping", "ok") => seen_ping_ok = true,
            ("calendars", "ok") => seen_calendars_ok = true,
            ("invalid", "invalid_input") => invalid_input_count += 1,
            ("invalid", "protocol_mismatch") => seen_protocol_mismatch = true,
            _ => {}
        }
    }

    assert!(seen_ping_ok, "missing ping/ok log line:\n{stderr}");
    assert!(
        seen_calendars_ok,
        "missing calendars/ok log line:\n{stderr}"
    );
    assert!(
        invalid_input_count >= 3,
        "expected >=3 invalid/invalid_input log lines (unknown op, malformed JSON, oversized), got {invalid_input_count}:\n{stderr}"
    );
    assert!(
        seen_protocol_mismatch,
        "missing invalid/protocol_mismatch log line:\n{stderr}"
    );
}

#[test]
fn ping_reports_calendar_access() {
    let daemon = Daemon::start();
    let out = run_calctl(&["ping"], daemon.socket_dir());
    assert_eq!(
        out.status.code(),
        Some(0),
        "expected exit 0, stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout: Value = serde_json::from_slice(&out.stdout).expect("ping stdout JSON");
    assert_eq!(stdout["calendar_access"], "granted");
}

#[test]
fn daemon_exits_after_idle_timeout() {
    let dir = temp_socket_dir();
    let child = Command::new(BIN)
        .args(["daemon", "serve", "--socket-dir"])
        .arg(dir.path())
        .args(["--idle-timeout", "1"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn calctl daemon serve --idle-timeout 1");

    let mut daemon = Daemon::wait_ready(child, dir);
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(status) = daemon.child.try_wait().expect("poll daemon exit") {
            assert_eq!(status.code(), Some(0), "expected clean idle exit 0");
            return;
        }
        assert!(
            Instant::now() < deadline,
            "daemon did not exit within 5s after 1s idle timeout"
        );
        thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn daemon_idle_timer_resets_on_activity() {
    let dir = temp_socket_dir();
    let child = Command::new(BIN)
        .args(["daemon", "serve", "--socket-dir"])
        .arg(dir.path())
        .args(["--idle-timeout", "2"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn calctl daemon serve --idle-timeout 2");

    let mut daemon = Daemon::wait_ready(child, dir);
    let read_sock = daemon.socket_dir().join("read.sock");

    // Keep pinging every 0.5s for 3s: daemon must remain alive.
    for i in 0..6 {
        thread::sleep(Duration::from_millis(500));
        assert!(
            daemon.child.try_wait().expect("poll daemon").is_none(),
            "daemon exited prematurely during active period (iteration {i})"
        );
        let resp = raw_request(
            &read_sock,
            r#"{"v":1,"id":"keepalive","op":"ping","params":{}}"#,
        )
        .expect("keepalive ping");
        assert_eq!(resp["ok"], true);
    }

    // Now stay idle and confirm daemon exits cleanly.
    let deadline = Instant::now() + Duration::from_secs(6);
    loop {
        if let Some(status) = daemon.child.try_wait().expect("poll daemon exit") {
            assert_eq!(status.code(), Some(0), "expected clean idle exit 0");
            return;
        }
        assert!(
            Instant::now() < deadline,
            "daemon did not exit within 6s after activity stopped"
        );
        thread::sleep(Duration::from_millis(50));
    }
}

#[cfg(not(target_os = "macos"))]
#[test]
fn daemon_install_is_macos_only() {
    let dir = temp_socket_dir();
    for args in [
        ["daemon", "install"],
        ["daemon", "status"],
        ["daemon", "uninstall"],
    ] {
        let out = run_calctl(&args, dir.path());
        assert_eq!(
            out.status.code(),
            Some(2),
            "expected exit 2 for {args:?}, stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(out.stdout.is_empty());
        let err = parse_stderr_error(&out);
        assert_eq!(err["error"]["code"], "usage");
    }
}
