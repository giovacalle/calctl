use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::Value;

use crate::protocol::{ErrorBody, PROTOCOL_VERSION, Request};

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

fn next_request_id() -> String {
    let seq = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    format!("{}-{seq}", std::process::id())
}

pub fn default_app_dir() -> Result<PathBuf, ErrorBody> {
    let home = std::env::var_os("HOME").ok_or_else(|| {
        ErrorBody::new(
            "daemon_unavailable",
            "cannot resolve default application directory: HOME is not set",
        )
    })?;

    #[cfg(target_os = "macos")]
    {
        Ok(PathBuf::from(home).join("Library/Application Support/calctl"))
    }
    #[cfg(not(target_os = "macos"))]
    {
        Ok(PathBuf::from(home).join(".local/state/calctl"))
    }
}

fn socket_dir() -> Result<PathBuf, ErrorBody> {
    if let Some(dir) = std::env::var_os("CALCTL_SOCKET")
        && !dir.is_empty()
    {
        return Ok(PathBuf::from(dir));
    }

    default_app_dir()
}

pub fn send_read(op: &str, params: Value) -> Result<Value, ErrorBody> {
    let sock_path = socket_dir()?.join("read.sock");
    send_read_at(&sock_path, op, params)
}

pub fn send_write(op: &str, params: Value) -> Result<Value, ErrorBody> {
    let sock_path = socket_dir()?.join("write.sock");
    send_at(&sock_path, op, params)
}

pub fn send_read_at(sock_path: &Path, op: &str, params: Value) -> Result<Value, ErrorBody> {
    send_at(sock_path, op, params)
}

fn send_at(sock_path: &Path, op: &str, params: Value) -> Result<Value, ErrorBody> {
    let mut stream = UnixStream::connect(sock_path).map_err(|e| {
        ErrorBody::new(
            "daemon_unavailable",
            format!("cannot connect to daemon at {}: {e}", sock_path.display()),
        )
    })?;

    let req = Request {
        v: PROTOCOL_VERSION,
        id: next_request_id(),
        op: op.to_string(),
        params,
    };

    let mut payload = serde_json::to_string(&req).expect("request serialization cannot fail");
    payload.push('\n');

    stream.write_all(payload.as_bytes()).map_err(|e| {
        ErrorBody::new(
            "daemon_unavailable",
            format!("failed to send request to daemon: {e}"),
        )
    })?;
    stream.flush().map_err(|e| {
        ErrorBody::new(
            "daemon_unavailable",
            format!("failed to flush request to daemon: {e}"),
        )
    })?;

    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    let n = reader.read_line(&mut line).map_err(|e| {
        ErrorBody::new(
            "daemon_unavailable",
            format!("failed to read response from daemon: {e}"),
        )
    })?;
    if n == 0 {
        return Err(ErrorBody::new(
            "daemon_unavailable",
            "daemon closed connection without responding",
        ));
    }

    let val: Value = serde_json::from_str(&line).map_err(|e| {
        ErrorBody::new(
            "daemon_unavailable",
            format!("invalid JSON response from daemon: {e}"),
        )
    })?;

    match val.get("v") {
        Some(v) if v.as_u64() == Some(u64::from(PROTOCOL_VERSION)) => {}
        Some(v) if v.is_i64() || v.is_u64() => {
            return Err(ErrorBody::new(
                "protocol_mismatch",
                format!("client expects protocol v{PROTOCOL_VERSION}, daemon answered v{v}"),
            ));
        }
        _ => {
            return Err(ErrorBody::new(
                "daemon_unavailable",
                "invalid response from daemon: missing protocol version",
            ));
        }
    }

    match val.get("ok").and_then(Value::as_bool) {
        Some(true) => Ok(val.get("result").cloned().unwrap_or(Value::Null)),
        Some(false) => {
            let err: ErrorBody = val
                .get("error")
                .cloned()
                .and_then(|v| serde_json::from_value(v).ok())
                .ok_or_else(|| {
                    ErrorBody::new(
                        "daemon_unavailable",
                        "invalid error response from daemon: missing error object",
                    )
                })?;
            Err(err)
        }
        None => Err(ErrorBody::new(
            "daemon_unavailable",
            "invalid response from daemon: missing `ok` field",
        )),
    }
}
