#![allow(dead_code)]

pub mod seam2;

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::{Child, Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;
use tempfile::TempDir;

pub const BIN: &str = env!("CARGO_BIN_EXE_calctl");
pub const MAX_REQUEST_BYTES: usize = 1_048_576;

pub struct Daemon {
    pub child: Child,
    dir: TempDir,
}

impl Daemon {
    pub fn start() -> Self {
        Self::start_with_env(&[])
    }

    pub fn start_with_env(envs: &[(&str, &str)]) -> Self {
        let dir = temp_socket_dir();
        let mut cmd = Command::new(BIN);
        cmd.args(["daemon", "serve", "--socket-dir"])
            .arg(dir.path())
            .env_remove("CALCTL_HOST")
            .env_remove("CALCTL_SSH")
            .env("XDG_CONFIG_HOME", dir.path().join("xdg"))
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        for (k, v) in envs {
            cmd.env(k, v);
        }
        let child = cmd.spawn().expect("spawn calctl daemon serve");
        Self::wait_ready(child, dir)
    }

    pub fn start_via_env() -> Self {
        let dir = temp_socket_dir();
        let child = Command::new(BIN)
            .args(["daemon", "serve"])
            .env_remove("CALCTL_HOST")
            .env_remove("CALCTL_SSH")
            .env("XDG_CONFIG_HOME", dir.path().join("xdg"))
            .env("CALCTL_SOCKET", dir.path())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn calctl daemon serve via env");
        Self::wait_ready(child, dir)
    }

    pub fn wait_ready(mut child: Child, dir: TempDir) -> Self {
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

    pub fn socket_dir(&self) -> &Path {
        self.dir.path()
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

pub fn raw_request(sock_path: &Path, line: &str) -> Result<Value, String> {
    raw_request_with_timeout(sock_path, line, Duration::from_secs(2))
}

pub fn raw_request_with_timeout(
    sock_path: &Path,
    line: &str,
    timeout: Duration,
) -> Result<Value, String> {
    let mut stream = UnixStream::connect(sock_path).map_err(|e| format!("connect: {e}"))?;
    stream
        .set_read_timeout(Some(timeout))
        .map_err(|e| format!("set_read_timeout: {e}"))?;
    stream
        .set_write_timeout(Some(timeout))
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

pub fn temp_socket_dir() -> TempDir {
    tempfile::Builder::new()
        .prefix("cc-")
        .tempdir()
        .expect("create tempdir")
}

pub fn run_calctl(args: &[&str], socket_dir: &Path) -> Output {
    run_calctl_env(args, socket_dir, &[])
}

pub fn run_calctl_env(args: &[&str], socket_dir: &Path, envs: &[(&str, &str)]) -> Output {
    let xdg_dir = temp_socket_dir();
    let mut cmd = Command::new(BIN);
    cmd.args(args)
        .env_remove("CALCTL_HOST")
        .env_remove("CALCTL_SSH")
        .env("XDG_CONFIG_HOME", xdg_dir.path())
        .env("CALCTL_SOCKET", socket_dir);
    for (k, v) in envs {
        cmd.env(k, v);
    }
    cmd.output().expect("run calctl")
}

pub fn parse_stderr_error(output: &Output) -> Value {
    let stderr = String::from_utf8_lossy(&output.stderr);
    serde_json::from_str(&stderr)
        .unwrap_or_else(|e| panic!("stderr is not valid JSON ({e}): {stderr:?}"))
}
