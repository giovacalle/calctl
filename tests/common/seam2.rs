use std::path::{Path, PathBuf};
use std::process::Output;
use std::sync::Mutex;
#[cfg(target_os = "macos")]
use std::sync::Once;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use jiff::Timestamp;
use jiff::civil::{Date, DateTime};
use jiff::fmt::temporal::DateTimePrinter;
use jiff::tz::TimeZone;
use serde_json::{Value, json};

use super::{Daemon, raw_request_with_timeout, run_calctl_env};

const SEAM2_TIMEOUT: Duration = Duration::from_secs(30);
const IN_MEMORY_TZ: &str = "Europe/Rome";
const TEST_CALENDAR_PREFIX: &str = "calctl-test-";
/// Names the calendar source (account title, e.g. `iCloud`) for EventKit test calendars.
/// Unset, the daemon only uses a local ("On My Mac") source.
const TEST_SOURCE_ENV: &str = "CALCTL_TEST_SOURCE";

static CAL_COUNTER: AtomicU64 = AtomicU64::new(1);
#[cfg(target_os = "macos")]
static EVENTKIT_SWEEP: Once = Once::new();

fn unique_test_calendar_title() -> String {
    let pid = std::process::id();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let seq = CAL_COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("calctl-test-{pid:x}{nanos:x}{seq:x}")
}

const SOURCE_OPT_IN_HINT: &str = "Test calendars go to a local (\"On My Mac\") source unless \
     CALCTL_TEST_SOURCE names one. macOS hides the local source while iCloud calendars are on. \
     To opt in to a synced source, set CALCTL_TEST_SOURCE=<source title>, knowing every test \
     calendar then syncs to all devices on that account.";

/// Asks the daemon which source a test calendar would go to, without creating one. A daemon
/// that predates this check would put test calendars in its default (possibly synced) source,
/// so it is refused before anything is created.
fn check_test_calendar_source(socket_dir: &Path, source: Option<&str>) {
    let write_sock = socket_dir.join("write.sock");
    let req = json!({
        "v": 1,
        "id": "seam2-test-source",
        "op": "test_calendar_source",
        "params": { "source": source },
    });
    let resp = raw_request_with_timeout(&write_sock, &req.to_string(), SEAM2_TIMEOUT)
        .unwrap_or_else(|e| {
            panic!(
                "test_calendar_source failed on {}: {e}",
                write_sock.display()
            )
        });
    if resp["ok"] == true {
        return;
    }
    let message = resp["error"]["message"].as_str().unwrap_or("");
    if message.starts_with("unknown op") {
        panic!(
            "the daemon on {} predates the test calendar source guard and would create test \
             calendars in its default (possibly synced) source; reinstall it from this checkout \
             (`cargo build --locked && ./target/debug/calctl daemon install`) before running \
             the EventKit tests ({resp})",
            write_sock.display()
        );
    }
    panic!("test_calendar_source failed: {resp}\n{SOURCE_OPT_IN_HINT}");
}

fn create_test_calendar(socket_dir: &Path, source: Option<&str>) -> (String, String) {
    check_test_calendar_source(socket_dir, source);
    let title = unique_test_calendar_title();
    let write_sock = socket_dir.join("write.sock");
    let req = json!({
        "v": 1,
        "id": "seam2-create-cal",
        "op": "test_calendar_create",
        "params": { "title": title, "source": source },
    });
    let resp = raw_request_with_timeout(&write_sock, &req.to_string(), SEAM2_TIMEOUT)
        .unwrap_or_else(|e| {
            panic!(
                "test_calendar_create failed on {}: {e}",
                write_sock.display()
            )
        });
    assert_eq!(
        resp["ok"], true,
        "test_calendar_create failed: {resp}\n{SOURCE_OPT_IN_HINT}"
    );
    let id = resp["result"]["id"]
        .as_str()
        .unwrap_or_else(|| panic!("test_calendar_create missing calendar id: {resp}"))
        .to_string();
    let returned_title = resp["result"]["title"]
        .as_str()
        .unwrap_or(&title)
        .to_string();
    (id, returned_title)
}

fn delete_test_calendar_best_effort(socket_dir: &Path, id: &str) {
    let write_sock = socket_dir.join("write.sock");
    let req = json!({
        "v": 1,
        "id": "seam2-delete-cal",
        "op": "test_calendar_delete",
        "params": { "id": id },
    });
    match raw_request_with_timeout(&write_sock, &req.to_string(), SEAM2_TIMEOUT) {
        Ok(resp) if resp["ok"] == true => {}
        Ok(resp) => {
            eprintln!("seam-2 cleanup warning: test_calendar_delete({id}) failed: {resp}");
        }
        Err(e) => {
            eprintln!("seam-2 cleanup warning: test_calendar_delete({id}) transport error: {e}");
        }
    }
}

/// Deletes any leftover `calctl-test-*` calendars (for example from a previous run
/// killed by SIGKILL or a timeout before `Drop` could execute).
pub fn sweep_leftover_test_calendars(socket_dir: &Path) {
    let read_sock = socket_dir.join("read.sock");
    let resp = match raw_request_with_timeout(
        &read_sock,
        r#"{"v":1,"id":"seam2-sweep-list","op":"calendars","params":{}}"#,
        SEAM2_TIMEOUT,
    ) {
        Ok(resp) if resp["ok"] == true => resp,
        Ok(resp) => {
            eprintln!("seam-2 sweep warning: calendars failed: {resp}");
            return;
        }
        Err(e) => {
            eprintln!("seam-2 sweep warning: calendars transport error: {e}");
            return;
        }
    };
    let Some(list) = resp["result"].as_array() else {
        return;
    };
    for cal in list {
        let Some(title) = cal["title"].as_str() else {
            continue;
        };
        if !title.starts_with(TEST_CALENDAR_PREFIX) {
            continue;
        }
        if let Some(id) = cal["id"].as_str() {
            delete_test_calendar_best_effort(socket_dir, id);
        }
    }
}

#[cfg(target_os = "macos")]
fn installed_socket_dir() -> PathBuf {
    let home = std::env::var_os("HOME").expect("HOME must be set for EventKit seam-2 tests");
    PathBuf::from(home).join("Library/Application Support/calctl")
}

pub struct Harness {
    _daemon: Option<Daemon>,
    socket_dir: PathBuf,
    tz: TimeZone,
    tz_env: Option<String>,
    calendar_id: String,
    calendar_title: String,
    source: Option<String>,
    extra_calendar_ids: Mutex<Vec<String>>,
}

impl Harness {
    /// Starts an isolated in-memory daemon in `Europe/Rome` with a fresh temporary calendar.
    pub fn in_memory() -> Self {
        let daemon = Daemon::start_with_env(&[("TZ", IN_MEMORY_TZ)]);
        let socket_dir = daemon.socket_dir().to_path_buf();
        Self::new_with_daemon(Some(daemon), socket_dir, IN_MEMORY_TZ)
    }

    /// Connects to an already-running in-memory daemon at `socket_dir` (in `Europe/Rome`)
    /// so the caller controls the daemon's lifetime across harness drop/unwind.
    pub fn in_memory_at(socket_dir: &Path) -> Self {
        Self::new_with_daemon(None, socket_dir.to_path_buf(), IN_MEMORY_TZ)
    }

    fn new_with_daemon(daemon: Option<Daemon>, socket_dir: PathBuf, tz_name: &str) -> Self {
        let tz = TimeZone::get(tz_name).expect("valid timezone");
        Self::preflight(&socket_dir);
        let (calendar_id, calendar_title) = create_test_calendar(&socket_dir, None);
        Self {
            _daemon: daemon,
            socket_dir,
            tz,
            tz_env: Some(tz_name.to_string()),
            calendar_id,
            calendar_title,
            source: None,
            extra_calendar_ids: Mutex::new(Vec::new()),
        }
    }

    /// Connects to the installed, Calendar-granted macOS daemon with a fresh temporary calendar
    /// in a local source, or in the source named by `CALCTL_TEST_SOURCE`.
    #[cfg(target_os = "macos")]
    pub fn eventkit() -> Self {
        let socket_dir = installed_socket_dir();
        Self::preflight(&socket_dir);
        EVENTKIT_SWEEP.call_once(|| sweep_leftover_test_calendars(&socket_dir));
        let tz = TimeZone::system();
        let source = std::env::var(TEST_SOURCE_ENV)
            .ok()
            .filter(|s| !s.is_empty());
        let (calendar_id, calendar_title) = create_test_calendar(&socket_dir, source.as_deref());
        Self {
            _daemon: None,
            socket_dir,
            tz,
            tz_env: None,
            calendar_id,
            calendar_title,
            source,
            extra_calendar_ids: Mutex::new(Vec::new()),
        }
    }

    fn preflight(socket_dir: &Path) {
        let read_sock = socket_dir.join("read.sock");
        let resp = raw_request_with_timeout(
            &read_sock,
            r#"{"v":1,"id":"seam2-ping","op":"ping","params":{}}"#,
            SEAM2_TIMEOUT,
        )
        .unwrap_or_else(|e| {
            panic!(
                "seam-2 preflight ping failed on {}: {e}",
                read_sock.display()
            )
        });
        assert_eq!(
            resp["ok"], true,
            "seam-2 preflight ping returned error: {resp}"
        );
        let access = resp["result"]["calendar_access"].as_str().unwrap_or("");
        assert_eq!(
            access, "granted",
            "seam-2 requires calendar_access == \"granted\", got {access:?} ({resp})"
        );
        let writes = resp["result"]["writes_enabled"].as_bool().unwrap_or(false);
        assert!(
            writes,
            "seam-2 requires writes_enabled == true, got false ({resp})"
        );
    }

    pub fn calendar_id(&self) -> &str {
        &self.calendar_id
    }

    pub fn calendar_title(&self) -> &str {
        &self.calendar_title
    }

    /// The calendar source named through `CALCTL_TEST_SOURCE`, if any.
    pub fn source(&self) -> Option<&str> {
        self.source.as_deref()
    }

    pub fn tz(&self) -> &TimeZone {
        &self.tz
    }

    /// Creates a second guarded temporary test calendar deleted automatically on `Drop`.
    pub fn extra_calendar(&self) -> (String, String) {
        let (id, title) = create_test_calendar(&self.socket_dir, self.source.as_deref());
        self.extra_calendar_ids
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(id.clone());
        (id, title)
    }

    /// Finds a read-only calendar, preferring `birthdays` and falling back to the first
    /// non-writable calendar. Returns `None` (printing a skip note) if none exists.
    pub fn read_only_calendar(&self) -> Option<(String, String)> {
        let cals = self.run_json(&["calendars"]);
        let list = cals.as_array().expect("calendars must be a JSON array");
        let picked = list
            .iter()
            .find(|c| {
                c["writable"].as_bool() == Some(false)
                    && c["source_type"].as_str() == Some("birthdays")
            })
            .or_else(|| list.iter().find(|c| c["writable"].as_bool() == Some(false)));

        match picked {
            Some(c) => Some((
                c["id"].as_str().expect("calendar id").to_string(),
                c["title"].as_str().expect("calendar title").to_string(),
            )),
            None => {
                eprintln!("seam-2 skip: no read-only calendar available");
                None
            }
        }
    }

    pub fn run(&self, args: &[&str]) -> Output {
        match &self.tz_env {
            Some(tz) => run_calctl_env(args, &self.socket_dir, &[("TZ", tz.as_str())]),
            None => run_calctl_env(args, &self.socket_dir, &[]),
        }
    }

    pub fn run_json(&self, args: &[&str]) -> Value {
        let out = self.run(args);
        assert_eq!(
            out.status.code(),
            Some(0),
            "expected exit 0 for {args:?}, stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            out.stderr.is_empty(),
            "expected empty stderr for {args:?}, got: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
            panic!(
                "stdout is not valid JSON for {args:?} ({e}): {}",
                String::from_utf8_lossy(&out.stdout)
            )
        })
    }

    /// Formats `ts` as ISO-8601 with the offset of `self.tz()` at that instant.
    pub fn fmt(&self, ts: Timestamp) -> String {
        let offset = self.tz.to_offset(ts);
        let mut buf = String::new();
        DateTimePrinter::new()
            .print_timestamp_with_offset(&ts, offset, &mut buf)
            .expect("writing into String cannot fail");
        buf
    }

    /// Resolves a civil wall-clock datetime in `self.tz()` to a `Timestamp`.
    pub fn local_ts(&self, year: i16, month: i8, day: i8, hour: i8, min: i8, sec: i8) -> Timestamp {
        self.tz
            .to_timestamp(
                DateTime::new(year, month, day, hour, min, sec, 0).expect("valid datetime"),
            )
            .expect("resolvable in harness timezone")
    }

    /// Formats a civil wall-clock datetime in `self.tz()` with offset.
    pub fn fmt_local(&self, year: i16, month: i8, day: i8, hour: i8, min: i8, sec: i8) -> String {
        self.fmt(self.local_ts(year, month, day, hour, min, sec))
    }

    /// Returns today's civil date in `self.tz()`.
    pub fn today(&self) -> Date {
        self.tz.to_datetime(Timestamp::now()).date()
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        // Never panic inside Drop (would abort during test failure unwind).
        let extras: Vec<String> = {
            let mut guard = self
                .extra_calendar_ids
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            std::mem::take(&mut *guard)
        };
        for id in extras {
            delete_test_calendar_best_effort(&self.socket_dir, &id);
        }
        delete_test_calendar_best_effort(&self.socket_dir, &self.calendar_id);
    }
}
