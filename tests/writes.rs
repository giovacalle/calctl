mod common;

use std::collections::BTreeSet;
use std::fs;

use serde_json::{Value, json};

use common::{Daemon, parse_stderr_error, raw_request, run_calctl_env, temp_socket_dir};

fn expected_event_keys() -> BTreeSet<&'static str> {
    [
        "id",
        "series_id",
        "calendar_id",
        "calendar_title",
        "title",
        "start",
        "end",
        "all_day",
        "timezone",
        "location",
        "notes",
        "url",
        "recurrence",
        "alarms",
        "attendees",
        "organizer",
        "availability",
    ]
    .into_iter()
    .collect()
}

fn run_json(args: &[&str], daemon: &Daemon, tz: &str) -> Value {
    let out = run_calctl_env(args, daemon.socket_dir(), &[("TZ", tz)]);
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

#[test]
fn add_returns_created_event() {
    let tz = "Europe/Rome";
    let daemon = Daemon::start_with_env(&[("TZ", tz)]);

    let created = run_json(
        &[
            "add",
            "--calendar",
            "Home",
            "--title",
            "Lunch",
            "--start",
            "2030-02-01T12:00",
            "--duration",
            "1h",
            "--location",
            "X",
            "--notes",
            "Y",
            "--url",
            "https://example.com",
            "--alarm",
            "10",
            "--alarm",
            "30",
        ],
        &daemon,
        tz,
    );

    let obj = created.as_object().expect("created event must be object");
    let keys: BTreeSet<&str> = obj.keys().map(String::as_str).collect();
    assert_eq!(keys, expected_event_keys(), "unexpected keys: {created}");

    let id = obj["id"].as_str().expect("id string");
    assert!(!id.is_empty());
    assert_eq!(obj["series_id"], id);
    assert_eq!(obj["calendar_id"], "cal-home");
    assert_eq!(obj["calendar_title"], "Home");
    assert_eq!(obj["title"], "Lunch");
    assert_eq!(obj["start"], "2030-02-01T12:00:00+01:00");
    assert_eq!(obj["end"], "2030-02-01T13:00:00+01:00");
    assert_eq!(obj["all_day"], false);
    assert_eq!(obj["timezone"], "Europe/Rome");
    assert_eq!(obj["location"], "X");
    assert_eq!(obj["notes"], "Y");
    assert_eq!(obj["url"], "https://example.com");
    assert!(obj["recurrence"].is_null());
    assert_eq!(obj["alarms"], json!([10, 30]));
    assert_eq!(obj["attendees"], json!([]));
    assert!(obj["organizer"].is_null());
    assert_eq!(obj["availability"], "busy");

    let fetched = run_json(&["get", id], &daemon, tz);
    assert_eq!(fetched, created);

    // Timed add with explicit --end also succeeds.
    let with_end = run_json(
        &[
            "add",
            "--calendar",
            "cal-work",
            "--title",
            "Design review",
            "--start",
            "2030-02-02T10:00",
            "--end",
            "2030-02-02T11:30",
        ],
        &daemon,
        tz,
    );
    assert_eq!(with_end["calendar_id"], "cal-work");
    assert_eq!(with_end["start"], "2030-02-02T10:00:00+01:00");
    assert_eq!(with_end["end"], "2030-02-02T11:30:00+01:00");

    // Passing both --end and --duration exits 2 via clap conflict.
    let conflict = run_calctl_env(
        &[
            "add",
            "--calendar",
            "Home",
            "--title",
            "Bad",
            "--start",
            "2030-02-02T10:00",
            "--end",
            "2030-02-02T11:00",
            "--duration",
            "1h",
        ],
        daemon.socket_dir(),
        &[("TZ", tz)],
    );
    assert_eq!(conflict.status.code(), Some(2));
    assert_eq!(parse_stderr_error(&conflict)["error"]["code"], "usage");

    // Timed event with neither --end nor --duration exits 14.
    let missing_end = run_calctl_env(
        &[
            "add",
            "--calendar",
            "Home",
            "--title",
            "Bad",
            "--start",
            "2030-02-02T10:00",
        ],
        daemon.socket_dir(),
        &[("TZ", tz)],
    );
    assert_eq!(missing_end.status.code(), Some(14));
    assert_eq!(
        parse_stderr_error(&missing_end)["error"]["code"],
        "invalid_input"
    );
}

#[test]
fn add_all_day_event() {
    let tz = "Europe/Rome";
    let daemon = Daemon::start_with_env(&[("TZ", tz)]);

    let single = run_json(
        &[
            "add",
            "--calendar",
            "Home",
            "--title",
            "Birthday",
            "--start",
            "2030-02-05",
            "--all-day",
        ],
        &daemon,
        tz,
    );
    assert_eq!(single["all_day"], true);
    assert!(single["timezone"].is_null());
    assert_eq!(single["start"], "2030-02-05T00:00:00+01:00");
    assert_eq!(single["end"], "2030-02-06T00:00:00+01:00");

    let multi = run_json(
        &[
            "add",
            "--calendar",
            "Work",
            "--title",
            "Conference",
            "--start",
            "2030-02-10",
            "--end",
            "2030-02-12",
            "--all-day",
        ],
        &daemon,
        tz,
    );
    assert_eq!(multi["all_day"], true);
    assert!(multi["timezone"].is_null());
    assert_eq!(multi["start"], "2030-02-10T00:00:00+01:00");
    assert_eq!(multi["end"], "2030-02-13T00:00:00+01:00");

    // Date-time passed to --all-day or --end before --start exits 14.
    for args in [
        &[
            "add",
            "--calendar",
            "Home",
            "--title",
            "Bad",
            "--start",
            "2030-02-05T10:00",
            "--all-day",
        ][..],
        &[
            "add",
            "--calendar",
            "Home",
            "--title",
            "Bad",
            "--start",
            "2030-02-12",
            "--end",
            "2030-02-10",
            "--all-day",
        ][..],
    ] {
        let out = run_calctl_env(args, daemon.socket_dir(), &[("TZ", tz)]);
        assert_eq!(out.status.code(), Some(14));
        assert_eq!(parse_stderr_error(&out)["error"]["code"], "invalid_input");
    }
}

#[test]
fn write_to_read_only_calendar_exits_14() {
    let tz = "Europe/Rome";
    let daemon = Daemon::start_with_env(&[("TZ", tz)]);

    let out = run_calctl_env(
        &[
            "add",
            "--calendar",
            "Holidays",
            "--title",
            "Custom holiday",
            "--start",
            "2030-02-01",
            "--all-day",
        ],
        daemon.socket_dir(),
        &[("TZ", tz)],
    );
    assert_eq!(out.status.code(), Some(14));
    assert!(out.stdout.is_empty());
    assert_eq!(parse_stderr_error(&out)["error"]["code"], "invalid_input");
}

#[test]
fn write_ops_rejected_on_read_socket() {
    let tz = "Europe/Rome";
    let daemon = Daemon::start_with_env(&[("TZ", tz)]);
    let read_sock = daemon.socket_dir().join("read.sock");

    for raw in [
        r#"{"v":1,"id":"w1","op":"add","params":{"calendar":"Home","title":"X","start":"2030-02-01T12:00:00+01:00","end":"2030-02-01T13:00:00+01:00"}}"#,
        r#"{"v":1,"id":"w2","op":"update","params":{"id":"evt-dentist","changes":{"title":"Y"}}}"#,
        r#"{"v":1,"id":"w3","op":"delete","params":{"id":"evt-dentist"}}"#,
    ] {
        let resp = raw_request(&read_sock, raw).expect("read socket response");
        assert_eq!(resp["ok"], false, "expected error for {raw}");
        assert_eq!(resp["error"]["code"], "invalid_input");
        assert!(
            resp["error"]["message"]
                .as_str()
                .is_some_and(|m| m.contains("write op on read socket")),
            "unexpected message: {resp}"
        );
    }
}

#[test]
fn writes_disabled_toggle_without_restart() {
    let tz = "Europe/Rome";
    let xdg_dir = temp_socket_dir();
    let cfg_dir = xdg_dir.path().join("calctl");
    fs::create_dir_all(&cfg_dir).expect("create config dir");
    let cfg_path = cfg_dir.join("config.toml");
    fs::write(&cfg_path, "writes = false\n").expect("write writes=false");

    let daemon = Daemon::start_with_env(&[
        ("TZ", tz),
        ("XDG_CONFIG_HOME", xdg_dir.path().to_str().expect("utf8")),
    ]);

    // ping reflects writes_enabled = false.
    let ping_off = run_json(&["ping"], &daemon, tz);
    assert_eq!(ping_off["writes_enabled"], false);

    // Reads still succeed.
    let cals = run_json(&["calendars"], &daemon, tz);
    assert!(cals.is_array());
    let evts = run_json(
        &["events", "--from", "2030-01-06", "--to", "2030-01-10"],
        &daemon,
        tz,
    );
    assert!(evts.is_array());

    // add exits 13 (writes_disabled), even with invalid repeat (writes check runs first).
    let add_off = run_calctl_env(
        &[
            "add",
            "--calendar",
            "Home",
            "--title",
            "Blocked",
            "--start",
            "2030-02-01T12:00",
            "--duration",
            "1h",
            "--repeat",
            "FREQ=HOURLY",
        ],
        daemon.socket_dir(),
        &[("TZ", tz)],
    );
    assert_eq!(add_off.status.code(), Some(13));
    assert!(add_off.stdout.is_empty());
    assert_eq!(
        parse_stderr_error(&add_off)["error"]["code"],
        "writes_disabled"
    );

    // Raw write ops with invalid params also get writes_disabled before validation.
    let write_sock = daemon.socket_dir().join("write.sock");
    for raw in [
        r#"{"v":1,"id":"d1","op":"add","params":{}}"#,
        r#"{"v":1,"id":"d2","op":"update","params":{}}"#,
        r#"{"v":1,"id":"d3","op":"delete","params":{}}"#,
    ] {
        let resp = raw_request(&write_sock, raw).expect("write sock response");
        assert_eq!(resp["ok"], false);
        assert_eq!(resp["error"]["code"], "writes_disabled");
    }

    // Toggle writes = true on the same daemon without restart.
    fs::write(&cfg_path, "writes = true\n").expect("write writes=true");
    let ping_on = run_json(&["ping"], &daemon, tz);
    assert_eq!(ping_on["writes_enabled"], true);

    let created = run_json(
        &[
            "add",
            "--calendar",
            "Home",
            "--title",
            "Allowed now",
            "--start",
            "2030-02-01T12:00",
            "--duration",
            "1h",
        ],
        &daemon,
        tz,
    );
    assert_eq!(created["title"], "Allowed now");

    // Malformed config on the same daemon makes writes fail with invalid_input (14).
    fs::write(&cfg_path, "writes = [broken\n").expect("write malformed config");
    let add_bad_cfg = run_calctl_env(
        &[
            "add",
            "--calendar",
            "Home",
            "--title",
            "Bad config",
            "--start",
            "2030-02-01T14:00",
            "--duration",
            "1h",
        ],
        daemon.socket_dir(),
        &[("TZ", tz)],
    );
    assert_eq!(add_bad_cfg.status.code(), Some(14));
    assert_eq!(
        parse_stderr_error(&add_bad_cfg)["error"]["code"],
        "invalid_input"
    );
}
