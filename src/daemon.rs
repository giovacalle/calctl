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

use crate::core;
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

fn log_event(op: &'static str, elapsed: Duration, outcome: &str) {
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
    let mut err = io::stderr().lock();
    let _ = writeln!(err, "{line}");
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
    activity: &ActivityTracker,
    read_timeout: Duration,
) {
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
            let (op, response) = core::handle(&buf, store);
            let outcome = response_outcome(&response);
            let write_res = write_response(&mut writer, &response);
            log_event(op, started.elapsed(), outcome);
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
            log_event("invalid", started.elapsed(), "invalid_input");
            activity.touch();
            break;
        } else {
            if buf.ends_with(b"\r") {
                buf.pop();
            }
            let (op, response) = core::handle(&buf, store);
            let outcome = response_outcome(&response);
            let _ = write_response(&mut writer, &response);
            log_event(op, started.elapsed(), outcome);
            activity.touch();
            break;
        }
    }
}

fn accept_loop(
    listener: UnixListener,
    store: Arc<dyn CalendarStore>,
    activity: Arc<ActivityTracker>,
    read_timeout: Duration,
) {
    for incoming in listener.incoming() {
        let Ok(stream) = incoming else {
            continue;
        };
        let guard = activity.enter();
        let store = Arc::clone(&store);
        let activity_ref = Arc::clone(&activity);
        let _ = thread::Builder::new().spawn(move || {
            let _guard = guard;
            handle_connection(stream, store.as_ref(), &activity_ref, read_timeout);
        });
    }
}

pub fn spawn_listeners(
    read_listener: UnixListener,
    write_listener: UnixListener,
    store: Arc<dyn CalendarStore>,
    idle_timeout: Option<Duration>,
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
    let write_thread = thread::Builder::new()
        .name("calctl-write-accept".to_string())
        .spawn(move || accept_loop(write_listener, write_store, write_activity, read_timeout))
        .map_err(|e| {
            ErrorBody::new(
                "daemon_unavailable",
                format!("failed to start write socket accept thread: {e}"),
            )
        })?;

    let read_thread = thread::Builder::new()
        .name("calctl-read-accept".to_string())
        .spawn(move || accept_loop(read_listener, store, activity, read_timeout))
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

    let handles = spawn_listeners(read_listener, write_listener, store, idle_timeout)?;
    for handle in handles {
        let _ = handle.join();
    }
    Ok(())
}
