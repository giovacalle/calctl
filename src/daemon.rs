use std::fs::{self, DirBuilder, Permissions};
use std::io::{self, BufRead, BufReader, BufWriter, ErrorKind, Read, Write};
use std::net::Shutdown;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::Serialize;

use crate::core::{self, SocketKind};
use crate::protocol::{ErrorBody, MAX_REQUEST_BYTES, Response};
use crate::store::CalendarStore;

const DEFAULT_READ_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Serialize)]
struct LogLine<'a> {
    ts: u64,
    op: &'static str,
    ms: u64,
    outcome: &'a str,
}

/// `daemon.log` starts over when it is opened past this size, so it stays bounded.
#[cfg(any(target_os = "macos", test))]
const MAX_LOG_BYTES: u64 = 1024 * 1024;

#[cfg(any(target_os = "macos", test))]
fn truncate_if_over(file: &fs::File, cap: u64) -> io::Result<()> {
    if file.metadata()?.len() > cap {
        file.set_len(0)?;
    }
    Ok(())
}

pub enum LogSink {
    Stderr,
    #[cfg(target_os = "macos")]
    File(Mutex<fs::File>),
}

impl LogSink {
    #[cfg(target_os = "macos")]
    pub fn open_file(path: &Path) -> Result<Self, ErrorBody> {
        use std::os::unix::fs::OpenOptionsExt;

        if let Some(parent) = path.parent()
            && !parent.exists()
        {
            DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(parent)
                .map_err(|e| {
                    ErrorBody::new(
                        "daemon_unavailable",
                        format!("failed to create log directory {}: {e}", parent.display()),
                    )
                })?;
        }

        let file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(path)
            .map_err(|e| {
                ErrorBody::new(
                    "daemon_unavailable",
                    format!("failed to open daemon log {}: {e}", path.display()),
                )
            })?;
        let _ = fs::set_permissions(path, Permissions::from_mode(0o600));
        truncate_if_over(&file, MAX_LOG_BYTES).map_err(|e| {
            ErrorBody::new(
                "daemon_unavailable",
                format!("failed to truncate daemon log {}: {e}", path.display()),
            )
        })?;
        Ok(Self::File(Mutex::new(file)))
    }

    fn log_event(&self, op: &'static str, elapsed: Duration, outcome: &str) {
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let ms = u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX);
        let entry = LogLine {
            ts,
            op,
            ms,
            outcome,
        };
        let line = serde_json::to_string(&entry).expect("log line serialization cannot fail");
        match self {
            Self::Stderr => {
                let mut err = io::stderr().lock();
                let _ = writeln!(err, "{line}");
            }
            #[cfg(target_os = "macos")]
            Self::File(file) => {
                let mut f = file.lock().unwrap_or_else(|e| e.into_inner());
                let _ = writeln!(f, "{line}");
                let _ = f.flush();
            }
        }
    }
}

#[cfg(target_os = "macos")]
fn verify_peer_uid(stream: &UnixStream) -> bool {
    use std::os::unix::io::AsRawFd;

    let mut euid: libc::uid_t = 0;
    let mut egid: libc::gid_t = 0;
    let rc = unsafe { libc::getpeereid(stream.as_raw_fd(), &mut euid, &mut egid) };
    if rc != 0 {
        return false;
    }
    let my_euid = unsafe { libc::geteuid() };
    euid == my_euid
}

fn response_outcome(response: &Response) -> &str {
    if response.ok {
        "ok"
    } else {
        response
            .error
            .as_ref()
            .map_or("invalid_input", |e| e.code.as_str())
    }
}

struct ActivityState {
    active: usize,
    last_activity: Instant,
}

struct ActivityTracker {
    state: Mutex<ActivityState>,
}

impl ActivityTracker {
    fn new() -> Self {
        Self {
            state: Mutex::new(ActivityState {
                active: 0,
                last_activity: Instant::now(),
            }),
        }
    }

    fn enter(self: &Arc<Self>) -> ActiveGuard {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.active += 1;
        state.last_activity = Instant::now();
        ActiveGuard {
            tracker: Arc::clone(self),
        }
    }

    fn touch(&self) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.last_activity = Instant::now();
    }

    fn is_idle_for(&self, timeout: Duration) -> bool {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.active == 0 && state.last_activity.elapsed() >= timeout
    }
}

struct ActiveGuard {
    tracker: Arc<ActivityTracker>,
}

impl Drop for ActiveGuard {
    fn drop(&mut self) {
        let mut state = self.tracker.state.lock().unwrap_or_else(|e| e.into_inner());
        state.active = state.active.saturating_sub(1);
        state.last_activity = Instant::now();
    }
}

fn bind_socket(path: &Path) -> Result<UnixListener, ErrorBody> {
    // A socket that still accepts connections belongs to a live daemon: removing it
    // would leave that daemon running but unreachable.
    if UnixStream::connect(path).is_ok() {
        return Err(ErrorBody::new(
            "daemon_unavailable",
            format!("a daemon is already serving on {}", path.display()),
        ));
    }

    if let Err(e) = fs::remove_file(path)
        && e.kind() != ErrorKind::NotFound
    {
        return Err(ErrorBody::new(
            "daemon_unavailable",
            format!("failed to remove stale socket {}: {e}", path.display()),
        ));
    }

    let listener = UnixListener::bind(path).map_err(|e| {
        ErrorBody::new(
            "daemon_unavailable",
            format!("failed to bind socket {}: {e}", path.display()),
        )
    })?;

    fs::set_permissions(path, Permissions::from_mode(0o600)).map_err(|e| {
        ErrorBody::new(
            "daemon_unavailable",
            format!("failed to chmod socket {}: {e}", path.display()),
        )
    })?;

    Ok(listener)
}

fn write_response(writer: &mut BufWriter<UnixStream>, response: &Response) -> std::io::Result<()> {
    let mut line = serde_json::to_string(response).expect("Response serialization cannot fail");
    line.push('\n');
    writer.write_all(line.as_bytes())?;
    writer.flush()
}

fn handle_connection(
    stream: UnixStream,
    store: &dyn CalendarStore,
    socket: SocketKind,
    activity: &ActivityTracker,
    logger: &LogSink,
    read_timeout: Duration,
) {
    #[cfg(target_os = "macos")]
    if !verify_peer_uid(&stream) {
        logger.log_event("connect", Duration::ZERO, "peer_rejected");
        return;
    }

    let _ = stream.set_read_timeout(Some(read_timeout));
    let Ok(read_stream) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::new(read_stream);
    let mut writer = BufWriter::new(stream);
    let mut buf = Vec::new();
    let max_read = (MAX_REQUEST_BYTES + 1) as u64;

    loop {
        buf.clear();
        let bytes_read = match reader.by_ref().take(max_read).read_until(b'\n', &mut buf) {
            Ok(n) => n,
            Err(_) => break,
        };

        if bytes_read == 0 {
            break;
        }

        let started = Instant::now();

        if buf.ends_with(b"\n") {
            buf.pop();
            if buf.ends_with(b"\r") {
                buf.pop();
            }
            let (op, response) = core::handle(&buf, store, socket);
            let outcome = response_outcome(&response);
            let write_res = write_response(&mut writer, &response);
            logger.log_event(op, started.elapsed(), outcome);
            activity.touch();
            if write_res.is_err() {
                break;
            }
        } else if buf.len() > MAX_REQUEST_BYTES {
            let response = Response::err(
                "",
                "invalid_input",
                format!("request exceeds maximum size of {MAX_REQUEST_BYTES} bytes"),
            );
            let _ = write_response(&mut writer, &response);
            let _ = writer.get_ref().shutdown(Shutdown::Write);
            logger.log_event("invalid", started.elapsed(), "invalid_input");
            activity.touch();
            break;
        } else {
            if buf.ends_with(b"\r") {
                buf.pop();
            }
            let (op, response) = core::handle(&buf, store, socket);
            let outcome = response_outcome(&response);
            let _ = write_response(&mut writer, &response);
            logger.log_event(op, started.elapsed(), outcome);
            activity.touch();
            break;
        }
    }
}

fn accept_loop(
    listener: UnixListener,
    store: Arc<dyn CalendarStore>,
    socket: SocketKind,
    activity: Arc<ActivityTracker>,
    logger: Arc<LogSink>,
    read_timeout: Duration,
) {
    for incoming in listener.incoming() {
        let Ok(stream) = incoming else {
            continue;
        };
        let guard = activity.enter();
        let store = Arc::clone(&store);
        let activity_ref = Arc::clone(&activity);
        let logger_ref = Arc::clone(&logger);
        let _ = thread::Builder::new().spawn(move || {
            let _guard = guard;
            handle_connection(
                stream,
                store.as_ref(),
                socket,
                &activity_ref,
                logger_ref.as_ref(),
                read_timeout,
            );
        });
    }
}

pub fn spawn_listeners(
    read_listener: UnixListener,
    write_listener: UnixListener,
    store: Arc<dyn CalendarStore>,
    idle_timeout: Option<Duration>,
    logger: Arc<LogSink>,
) -> Result<Vec<JoinHandle<()>>, ErrorBody> {
    let activity = Arc::new(ActivityTracker::new());
    let read_timeout = idle_timeout.map_or(DEFAULT_READ_TIMEOUT, |t| {
        t.clamp(Duration::from_secs(1), DEFAULT_READ_TIMEOUT)
    });

    if let Some(timeout) = idle_timeout {
        let watchdog_activity = Arc::clone(&activity);
        let poll = (timeout / 4).clamp(Duration::from_millis(50), Duration::from_millis(250));
        thread::Builder::new()
            .name("calctl-idle-watchdog".to_string())
            .spawn(move || {
                loop {
                    thread::sleep(poll);
                    if watchdog_activity.is_idle_for(timeout) {
                        std::process::exit(0);
                    }
                }
            })
            .map_err(|e| {
                ErrorBody::new(
                    "daemon_unavailable",
                    format!("failed to start idle watchdog thread: {e}"),
                )
            })?;
    }

    let write_store = Arc::clone(&store);
    let write_activity = Arc::clone(&activity);
    let write_logger = Arc::clone(&logger);
    let write_thread = thread::Builder::new()
        .name("calctl-write-accept".to_string())
        .spawn(move || {
            accept_loop(
                write_listener,
                write_store,
                SocketKind::Write,
                write_activity,
                write_logger,
                read_timeout,
            )
        })
        .map_err(|e| {
            ErrorBody::new(
                "daemon_unavailable",
                format!("failed to start write socket accept thread: {e}"),
            )
        })?;

    let read_thread = thread::Builder::new()
        .name("calctl-read-accept".to_string())
        .spawn(move || {
            accept_loop(
                read_listener,
                store,
                SocketKind::Read,
                activity,
                logger,
                read_timeout,
            )
        })
        .map_err(|e| {
            ErrorBody::new(
                "daemon_unavailable",
                format!("failed to start read socket accept thread: {e}"),
            )
        })?;

    Ok(vec![read_thread, write_thread])
}

pub fn serve(
    socket_dir: &Path,
    store: Arc<dyn CalendarStore>,
    idle_timeout: Option<Duration>,
) -> Result<(), ErrorBody> {
    if !socket_dir.exists() {
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(socket_dir)
            .map_err(|e| {
                ErrorBody::new(
                    "daemon_unavailable",
                    format!(
                        "failed to create socket directory {}: {e}",
                        socket_dir.display()
                    ),
                )
            })?;
    }

    // Bind and chmod both sockets before accepting any connection so readiness on
    // read.sock guarantees write.sock is also ready with mode 0600.
    let read_listener = bind_socket(&socket_dir.join("read.sock"))?;
    let write_listener = bind_socket(&socket_dir.join("write.sock"))?;

    let handles = spawn_listeners(
        read_listener,
        write_listener,
        store,
        idle_timeout,
        Arc::new(LogSink::Stderr),
    )?;
    for handle in handles {
        let _ = handle.join();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file_with(len: usize) -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("daemon.log");
        fs::write(&path, vec![b'x'; len]).expect("write log");
        (dir, path)
    }

    fn open_append(path: &Path) -> fs::File {
        fs::OpenOptions::new()
            .append(true)
            .open(path)
            .expect("open log")
    }

    #[test]
    fn log_over_cap_starts_over_and_appends_from_zero() {
        let (_dir, path) = file_with(MAX_LOG_BYTES as usize + 1);
        let mut file = open_append(&path);
        truncate_if_over(&file, MAX_LOG_BYTES).expect("truncate");
        writeln!(file, "fresh").expect("append");
        assert_eq!(fs::read_to_string(&path).expect("read"), "fresh\n");
    }

    #[test]
    fn log_at_or_under_cap_is_kept() {
        let (_dir, path) = file_with(MAX_LOG_BYTES as usize);
        let file = open_append(&path);
        truncate_if_over(&file, MAX_LOG_BYTES).expect("truncate");
        assert_eq!(fs::metadata(&path).expect("stat").len(), MAX_LOG_BYTES);
    }
}
