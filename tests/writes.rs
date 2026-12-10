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

    let move_ro = run_calctl_env(
        &["update", "evt-dentist", "--calendar", "Holidays"],
        daemon.socket_dir(),
        &[("TZ", tz)],
    );
    assert_eq!(move_ro.status.code(), Some(14));
    assert!(move_ro.stdout.is_empty());
    assert_eq!(
        parse_stderr_error(&move_ro)["error"]["code"],
        "invalid_input"
    );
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

    // update and delete via CLI also exit 13 (even with invalid --span).
    for args in [
        &[
            "update",
            "evt-dentist",
            "--title",
            "Blocked",
            "--span",
            "sometimes",
        ][..],
        &["delete", "evt-dentist", "--span", "sometimes"][..],
    ] {
        let out = run_calctl_env(args, daemon.socket_dir(), &[("TZ", tz)]);
        assert_eq!(
            out.status.code(),
            Some(13),
            "expected exit 13 for {args:?}, stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(out.stdout.is_empty());
        assert_eq!(parse_stderr_error(&out)["error"]["code"], "writes_disabled");
    }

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

#[test]
fn delete_returns_id_and_span() {
    let tz = "Europe/Rome";
    let daemon = Daemon::start_with_env(&[("TZ", tz)]);

    let res = run_json(&["delete", "evt-dentist"], &daemon, tz);
    assert_eq!(
        res,
        json!({
            "deleted": "evt-dentist",
            "span": "this"
        })
    );

    let after = run_calctl_env(&["get", "evt-dentist"], daemon.socket_dir(), &[("TZ", tz)]);
    assert_eq!(after.status.code(), Some(12));
    assert_eq!(parse_stderr_error(&after)["error"]["code"], "not_found");

    // Non-recurring delete with explicit --span all accepts and echoes the span.
    let res_all = run_json(&["delete", "evt-offsite", "--span", "all"], &daemon, tz);
    assert_eq!(
        res_all,
        json!({
            "deleted": "evt-offsite",
            "span": "all"
        })
    );
}

#[test]
fn update_changes_only_passed_fields() {
    let tz = "Europe/Rome";
    let daemon = Daemon::start_with_env(&[("TZ", tz)]);

    let updated = run_json(
        &["update", "evt-dentist", "--title", "Dentist checkup"],
        &daemon,
        tz,
    );
    assert_eq!(updated["id"], "evt-dentist");
    assert_eq!(updated["title"], "Dentist checkup");
    assert_eq!(updated["start"], "2030-01-08T14:00:00+01:00");
    assert_eq!(updated["end"], "2030-01-08T15:00:00+01:00");
    assert_eq!(updated["location"], "Via Roma 1");
    assert_eq!(updated["notes"], "Bring X-rays");
    assert_eq!(updated["url"], "https://dentist.example.com");

    // Empty string clears location/notes/url; --alarm replaces the alarm list.
    let cleared = run_json(
        &[
            "update",
            "evt-dentist",
            "--location",
            "",
            "--notes",
            "",
            "--url",
            "",
            "--alarm",
            "15",
            "--alarm",
            "5",
        ],
        &daemon,
        tz,
    );
    assert_eq!(cleared["title"], "Dentist checkup");
    assert!(cleared["location"].is_null());
    assert!(cleared["notes"].is_null());
    assert!(cleared["url"].is_null());
    assert_eq!(cleared["alarms"], json!([15, 5]));
}

#[test]
fn update_span_this_changes_one_occurrence() {
    let tz = "Europe/Rome";
    let daemon = Daemon::start_with_env(&[("TZ", tz)]);

    let target_id = "evt-standup@2030-01-14T08:00:00Z";
    let updated = run_json(
        &[
            "update",
            target_id,
            "--title",
            "Special standup",
            "--start",
            "2030-01-14T11:00",
            "--duration",
            "30m",
            "--location",
            "Room 9",
        ],
        &daemon,
        tz,
    );

    // Occurrence id keeps the original occurrence start suffix even after moving start.
    assert_eq!(updated["id"], target_id);
    assert_eq!(updated["series_id"], "evt-standup");
    assert_eq!(updated["title"], "Special standup");
    assert_eq!(updated["start"], "2030-01-14T11:00:00+01:00");
    assert_eq!(updated["end"], "2030-01-14T11:30:00+01:00");
    assert_eq!(updated["location"], "Room 9");

    // `get <old id>` still works and returns the moved start and updated fields.
    let fetched = run_json(&["get", target_id], &daemon, tz);
    assert_eq!(fetched, updated);

    // Neighboring occurrences remain untouched.
    let first = run_json(&["get", "evt-standup@2030-01-07T08:00:00Z"], &daemon, tz);
    assert_eq!(first["title"], "Team standup");
    assert_eq!(first["start"], "2030-01-07T09:00:00+01:00");
    assert_eq!(first["location"], "Room 4");

    let third = run_json(&["get", "evt-standup@2030-01-21T08:00:00Z"], &daemon, tz);
    assert_eq!(third["title"], "Team standup");
    assert_eq!(third["start"], "2030-01-21T09:00:00+01:00");
    assert_eq!(third["location"], "Room 4");

    // Listing across the range includes the moved occurrence at its new time.
    let list = run_json(
        &[
            "events",
            "--from",
            "2030-01-06",
            "--to",
            "2030-01-22",
            "--calendar",
            "Work",
        ],
        &daemon,
        tz,
    );
    let standups: Vec<&Value> = list
        .as_array()
        .expect("array")
        .iter()
        .filter(|e| e["series_id"] == "evt-standup")
        .collect();
    assert_eq!(standups.len(), 3);
    assert_eq!(standups[1]["id"], target_id);
    assert_eq!(standups[1]["start"], "2030-01-14T11:00:00+01:00");
}

#[test]
fn update_span_future_changes_tail() {
    let tz = "Europe/Rome";
    let daemon = Daemon::start_with_env(&[("TZ", tz)]);

    let updated = run_json(
        &[
            "update",
            "evt-standup@2030-01-21T08:00:00Z",
            "--span",
            "future",
            "--title",
            "New standup",
            "--start",
            "2030-01-21T10:00",
            "--duration",
            "30m",
        ],
        &daemon,
        tz,
    );

    let new_series_id = updated["series_id"].as_str().expect("new series_id");
    assert_ne!(new_series_id, "evt-standup");
    assert_eq!(updated["title"], "New standup");
    assert_eq!(updated["start"], "2030-01-21T10:00:00+01:00");
    assert_eq!(updated["end"], "2030-01-21T10:30:00+01:00");

    let all_events = run_json(
        &[
            "events",
            "--from",
            "2030-01-01",
            "--to",
            "2030-04-01",
            "--calendar",
            "Work",
        ],
        &daemon,
        tz,
    );
    let arr = all_events.as_array().expect("events array");
    let old_tail: Vec<&Value> = arr
        .iter()
        .filter(|e| e["series_id"] == "evt-standup")
        .collect();
    let new_tail: Vec<&Value> = arr
        .iter()
        .filter(|e| e["series_id"] == new_series_id)
        .collect();

    assert_eq!(old_tail.len(), 2, "expected 2 old standups: {old_tail:?}");
    assert_eq!(old_tail[0]["start"], "2030-01-07T09:00:00+01:00");
    assert_eq!(old_tail[1]["start"], "2030-01-14T09:00:00+01:00");
    assert!(old_tail.iter().all(|e| e["title"] == "Team standup"));

    assert_eq!(new_tail.len(), 8, "expected 8 new standups: {new_tail:?}");
    assert_eq!(new_tail[0]["start"], "2030-01-21T10:00:00+01:00");
    assert_eq!(new_tail[0]["end"], "2030-01-21T10:30:00+01:00");
    assert_eq!(new_tail[7]["start"], "2030-03-11T10:00:00+01:00");
    assert!(new_tail.iter().all(|e| e["title"] == "New standup"));
}

#[test]
fn update_span_all_changes_series() {
    let tz = "Europe/Rome";
    let daemon = Daemon::start_with_env(&[("TZ", tz)]);

    let updated = run_json(
        &[
            "update",
            "evt-standup@2030-01-14T08:00:00Z",
            "--span",
            "all",
            "--title",
            "All standup",
            "--start",
            "2030-01-14T10:00",
            "--duration",
            "30m",
        ],
        &daemon,
        tz,
    );
    assert_eq!(updated["series_id"], "evt-standup");
    assert_eq!(updated["title"], "All standup");
    assert_eq!(updated["start"], "2030-01-14T10:00:00+01:00");
    assert_eq!(updated["end"], "2030-01-14T10:30:00+01:00");

    let all_events = run_json(
        &[
            "events",
            "--from",
            "2030-01-01",
            "--to",
            "2030-04-01",
            "--calendar",
            "Work",
        ],
        &daemon,
        tz,
    );
    let standups: Vec<&Value> = all_events
        .as_array()
        .expect("events array")
        .iter()
        .filter(|e| e["series_id"] == "evt-standup")
        .collect();
    assert_eq!(standups.len(), 10);
    assert_eq!(standups[0]["start"], "2030-01-07T10:00:00+01:00");
    assert_eq!(standups[0]["end"], "2030-01-07T10:30:00+01:00");
    assert_eq!(standups[1]["start"], "2030-01-14T10:00:00+01:00");
    assert!(standups.iter().all(|e| e["title"] == "All standup"));
}

#[test]
fn delete_span_this_future_all() {
    let tz = "Europe/Rome";
    let daemon = Daemon::start_with_env(&[("TZ", tz)]);

    let count_standups = |daemon: &Daemon| -> usize {
        let evts = run_json(
            &[
                "events",
                "--from",
                "2030-01-01",
                "--to",
                "2030-04-01",
                "--calendar",
                "Work",
            ],
            daemon,
            tz,
        );
        evts.as_array()
            .expect("array")
            .iter()
            .filter(|e| e["series_id"] == "evt-standup")
            .count()
    };

    assert_eq!(count_standups(&daemon), 10);

    // Delete 5th occurrence with --span this -> 9 left.
    let del_one = run_json(
        &[
            "delete",
            "evt-standup@2030-02-04T08:00:00Z",
            "--span",
            "this",
        ],
        &daemon,
        tz,
    );
    assert_eq!(
        del_one,
        json!({
            "deleted": "evt-standup@2030-02-04T08:00:00Z",
            "span": "this"
        })
    );
    assert_eq!(count_standups(&daemon), 9);

    // Delete future from the 3rd occurrence -> leaves 2 (Jan 7 and Jan 14).
    let del_future = run_json(
        &[
            "delete",
            "evt-standup@2030-01-21T08:00:00Z",
            "--span",
            "future",
        ],
        &daemon,
        tz,
    );
    assert_eq!(
        del_future,
        json!({
            "deleted": "evt-standup@2030-01-21T08:00:00Z",
            "span": "future"
        })
    );
    assert_eq!(count_standups(&daemon), 2);

    // Delete all -> leaves 0, and `get evt-standup` exits 12.
    let del_all = run_json(&["delete", "evt-standup", "--span", "all"], &daemon, tz);
    assert_eq!(
        del_all,
        json!({
            "deleted": "evt-standup",
            "span": "all"
        })
    );
    assert_eq!(count_standups(&daemon), 0);

    let after = run_calctl_env(&["get", "evt-standup"], daemon.socket_dir(), &[("TZ", tz)]);
    assert_eq!(after.status.code(), Some(12));
    assert_eq!(parse_stderr_error(&after)["error"]["code"], "not_found");
}

#[test]
fn ambiguous_bare_series_id_exits_14() {
    let tz = "Europe/Rome";

    // Case 1: first occurrence deleted -> bare series id with --span this or --span future is ambiguous (14),
    // while --span all still works.
    let daemon1 = Daemon::start_with_env(&[("TZ", tz)]);
    let _ = run_json(
        &[
            "delete",
            "evt-standup@2030-01-07T08:00:00Z",
            "--span",
            "this",
        ],
        &daemon1,
        tz,
    );

    for args in [
        &["update", "evt-standup", "--span", "this", "--title", "X"][..],
        &["delete", "evt-standup", "--span", "this"][..],
        &["update", "evt-standup", "--span", "future", "--title", "X"][..],
        &["delete", "evt-standup", "--span", "future"][..],
    ] {
        let out = run_calctl_env(args, daemon1.socket_dir(), &[("TZ", tz)]);
        assert_eq!(
            out.status.code(),
            Some(14),
            "expected exit 14 for {args:?}, stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(parse_stderr_error(&out)["error"]["code"], "invalid_input");
    }

    let ok_all = run_json(
        &[
            "update",
            "evt-standup",
            "--span",
            "all",
            "--title",
            "Renamed all",
        ],
        &daemon1,
        tz,
    );
    assert_eq!(ok_all["title"], "Renamed all");

    // Case 2: first occurrence detached via --span this -> bare series id with --span this exits 14.
    let daemon2 = Daemon::start_with_env(&[("TZ", tz)]);
    let _ = run_json(
        &[
            "update",
            "evt-standup@2030-01-07T08:00:00Z",
            "--span",
            "this",
            "--title",
            "Detached first",
        ],
        &daemon2,
        tz,
    );
    let out_detached = run_calctl_env(
        &["update", "evt-standup", "--span", "this", "--title", "Y"],
        daemon2.socket_dir(),
        &[("TZ", tz)],
    );
    assert_eq!(out_detached.status.code(), Some(14));
    assert_eq!(
        parse_stderr_error(&out_detached)["error"]["code"],
        "invalid_input"
    );
}

#[test]
fn bad_span_exits_14() {
    let tz = "Europe/Rome";
    let daemon = Daemon::start_with_env(&[("TZ", tz)]);

    for args in [
        &[
            "update",
            "evt-standup",
            "--span",
            "sometimes",
            "--title",
            "X",
        ][..],
        &["delete", "evt-standup", "--span", "sometimes"][..],
    ] {
        let out = run_calctl_env(args, daemon.socket_dir(), &[("TZ", tz)]);
        assert_eq!(out.status.code(), Some(14));
        assert!(out.stdout.is_empty());
        assert_eq!(parse_stderr_error(&out)["error"]["code"], "invalid_input");
    }
}

#[test]
fn unknown_id_write_exits_12() {
    let tz = "Europe/Rome";
    let daemon = Daemon::start_with_env(&[("TZ", tz)]);

    for args in [
        &["update", "nope", "--title", "X"][..],
        &["delete", "nope"][..],
        &["update", "evt-standup@2030-01-14T08:30:00Z", "--title", "X"][..],
        &["delete", "evt-standup@2030-01-14T08:30:00Z"][..],
        &[
            "add",
            "--calendar",
            "NoSuchCalendar",
            "--title",
            "X",
            "--start",
            "2030-02-01T12:00",
            "--duration",
            "1h",
        ][..],
    ] {
        let out = run_calctl_env(args, daemon.socket_dir(), &[("TZ", tz)]);
        assert_eq!(
            out.status.code(),
            Some(12),
            "expected exit 12 for {args:?}, stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(out.stdout.is_empty());
        assert_eq!(parse_stderr_error(&out)["error"]["code"], "not_found");
    }
}

#[test]
fn add_recurring_event_expands() {
    let tz = "Europe/Rome";
    let daemon = Daemon::start_with_env(&[("TZ", tz)]);

    let created = run_json(
        &[
            "add",
            "--calendar",
            "Home",
            "--title",
            "Tuesday sync",
            "--start",
            "2030-02-05T09:00",
            "--duration",
            "30m",
            "--repeat",
            "FREQ=WEEKLY;BYDAY=TU;COUNT=3",
        ],
        &daemon,
        tz,
    );
    let series_id = created["series_id"].as_str().expect("series_id");
    assert_eq!(created["id"], format!("{series_id}@2030-02-05T08:00:00Z"));
    assert_eq!(created["recurrence"], "FREQ=WEEKLY;BYDAY=TU;COUNT=3");

    let events = run_json(
        &[
            "events",
            "--from",
            "2030-02-01",
            "--to",
            "2030-03-01",
            "--calendar",
            "Home",
        ],
        &daemon,
        tz,
    );
    let occs: Vec<&Value> = events
        .as_array()
        .expect("array")
        .iter()
        .filter(|e| e["series_id"] == series_id)
        .collect();
    assert_eq!(occs.len(), 3);
    let starts: Vec<&str> = occs
        .iter()
        .map(|e| e["start"].as_str().expect("start"))
        .collect();
    assert_eq!(
        starts,
        vec![
            "2030-02-05T09:00:00+01:00",
            "2030-02-12T09:00:00+01:00",
            "2030-02-19T09:00:00+01:00",
        ]
    );
}

#[test]
fn add_repeat_expands_full_rrule_subset_and_dst() {
    let tz = "Europe/Rome";
    let daemon = Daemon::start_with_env(&[("TZ", tz)]);

    let list_series = |daemon: &Daemon, series_id: &str, from: &str, to: &str| -> Vec<Value> {
        let evts = run_json(
            &["events", "--from", from, "--to", to, "--calendar", "Home"],
            daemon,
            tz,
        );
        evts.as_array()
            .expect("array")
            .iter()
            .filter(|e| e["series_id"] == series_id)
            .cloned()
            .collect()
    };

    // 1. FREQ=DAILY;INTERVAL=2;COUNT=3
    let daily = run_json(
        &[
            "add",
            "--calendar",
            "Home",
            "--title",
            "Every other day",
            "--start",
            "2030-03-01T10:00",
            "--duration",
            "1h",
            "--repeat",
            "FREQ=DAILY;INTERVAL=2;COUNT=3",
        ],
        &daemon,
        tz,
    );
    let daily_occs = list_series(
        &daemon,
        daily["series_id"].as_str().expect("series_id"),
        "2030-03-01",
        "2030-03-10",
    );
    assert_eq!(
        daily_occs
            .iter()
            .map(|e| e["start"].as_str().expect("start"))
            .collect::<Vec<_>>(),
        vec![
            "2030-03-01T10:00:00+01:00",
            "2030-03-03T10:00:00+01:00",
            "2030-03-05T10:00:00+01:00",
        ]
    );

    // 2a. FREQ=WEEKLY;BYDAY=TU;UNTIL=<YYYYMMDD> (inclusive boundary)
    let until_date = run_json(
        &[
            "add",
            "--calendar",
            "Home",
            "--title",
            "Tuesday until date",
            "--start",
            "2030-04-02T09:00",
            "--duration",
            "30m",
            "--repeat",
            "FREQ=WEEKLY;BYDAY=TU;UNTIL=20300416",
        ],
        &daemon,
        tz,
    );
    let until_date_occs = list_series(
        &daemon,
        until_date["series_id"].as_str().expect("series_id"),
        "2030-04-01",
        "2030-05-01",
    );
    assert_eq!(
        until_date_occs
            .iter()
            .map(|e| e["start"].as_str().expect("start"))
            .collect::<Vec<_>>(),
        vec![
            "2030-04-02T09:00:00+02:00",
            "2030-04-09T09:00:00+02:00",
            "2030-04-16T09:00:00+02:00",
        ]
    );

    // 2b. FREQ=WEEKLY;BYDAY=TU;UNTIL=<YYYYMMDDTHHMMSSZ> (inclusive boundary)
    let until_utc = run_json(
        &[
            "add",
            "--calendar",
            "Home",
            "--title",
            "Tuesday until utc",
            "--start",
            "2030-05-07T09:00",
            "--duration",
            "30m",
            "--repeat",
            "FREQ=WEEKLY;BYDAY=TU;UNTIL=20300521T070000Z",
        ],
        &daemon,
        tz,
    );
    let until_utc_occs = list_series(
        &daemon,
        until_utc["series_id"].as_str().expect("series_id"),
        "2030-05-01",
        "2030-06-01",
    );
    assert_eq!(
        until_utc_occs
            .iter()
            .map(|e| e["start"].as_str().expect("start"))
            .collect::<Vec<_>>(),
        vec![
            "2030-05-07T09:00:00+02:00",
            "2030-05-14T09:00:00+02:00",
            "2030-05-21T09:00:00+02:00",
        ]
    );

    // 3. FREQ=MONTHLY;BYMONTHDAY=31 (RFC 5545 skips short months: Feb, Apr)
    let monthly = run_json(
        &[
            "add",
            "--calendar",
            "Home",
            "--title",
            "Month-end 31st",
            "--start",
            "2030-01-31T10:00",
            "--duration",
            "1h",
            "--repeat",
            "FREQ=MONTHLY;BYMONTHDAY=31;COUNT=3",
        ],
        &daemon,
        tz,
    );
    let monthly_occs = list_series(
        &daemon,
        monthly["series_id"].as_str().expect("series_id"),
        "2030-01-01",
        "2030-07-01",
    );
    assert_eq!(
        monthly_occs
            .iter()
            .map(|e| e["start"].as_str().expect("start"))
            .collect::<Vec<_>>(),
        vec![
            "2030-01-31T10:00:00+01:00",
            "2030-03-31T10:00:00+02:00",
            "2030-05-31T10:00:00+02:00",
        ]
    );

    // 4. FREQ=YEARLY
    let yearly = run_json(
        &[
            "add",
            "--calendar",
            "Home",
            "--title",
            "Anniversary",
            "--start",
            "2030-06-15T18:00",
            "--duration",
            "2h",
            "--repeat",
            "FREQ=YEARLY;COUNT=3",
        ],
        &daemon,
        tz,
    );
    let yearly_occs = list_series(
        &daemon,
        yearly["series_id"].as_str().expect("series_id"),
        "2030-01-01",
        "2034-01-01",
    );
    assert_eq!(
        yearly_occs
            .iter()
            .map(|e| e["start"].as_str().expect("start"))
            .collect::<Vec<_>>(),
        vec![
            "2030-06-15T18:00:00+02:00",
            "2031-06-15T18:00:00+02:00",
            "2032-06-15T18:00:00+02:00",
        ]
    );

    // 5. Weekly series crossing Europe/Rome DST transition (Sunday 2030-03-31):
    // local time stays 09:00 while offset shifts +01:00 -> +02:00 and UTC id suffix shifts 08:00Z -> 07:00Z.
    let dst = run_json(
        &[
            "add",
            "--calendar",
            "Home",
            "--title",
            "DST weekly",
            "--start",
            "2030-03-25T09:00",
            "--duration",
            "15m",
            "--repeat",
            "FREQ=WEEKLY;BYDAY=MO;COUNT=3",
        ],
        &daemon,
        tz,
    );
    let dst_series = dst["series_id"].as_str().expect("series_id");
    let dst_occs = list_series(&daemon, dst_series, "2030-03-20", "2030-04-15");
    assert_eq!(
        dst_occs
            .iter()
            .map(|e| e["start"].as_str().expect("start"))
            .collect::<Vec<_>>(),
        vec![
            "2030-03-25T09:00:00+01:00",
            "2030-04-01T09:00:00+02:00",
            "2030-04-08T09:00:00+02:00",
        ]
    );
    assert_eq!(
        dst_occs
            .iter()
            .map(|e| e["id"].as_str().expect("id"))
            .collect::<Vec<_>>(),
        vec![
            format!("{dst_series}@2030-03-25T08:00:00Z"),
            format!("{dst_series}@2030-04-01T07:00:00Z"),
            format!("{dst_series}@2030-04-08T07:00:00Z"),
        ]
    );
}

#[test]
fn update_no_repeat_clears_recurrence() {
    let tz = "Europe/Rome";
    let daemon = Daemon::start_with_env(&[("TZ", tz)]);

    // --no-repeat requires --span all; with this or future it exits 14.
    for span in ["this", "future"] {
        let bad = run_calctl_env(
            &["update", "evt-standup", "--no-repeat", "--span", span],
            daemon.socket_dir(),
            &[("TZ", tz)],
        );
        assert_eq!(
            bad.status.code(),
            Some(14),
            "expected exit 14 for --no-repeat --span {span}, stderr: {}",
            String::from_utf8_lossy(&bad.stderr)
        );
        assert_eq!(parse_stderr_error(&bad)["error"]["code"], "invalid_input");
    }

    // --no-repeat + --repeat is a clap conflict (exit 2).
    let conflict = run_calctl_env(
        &[
            "update",
            "evt-standup",
            "--no-repeat",
            "--repeat",
            "FREQ=DAILY;COUNT=2",
            "--span",
            "all",
        ],
        daemon.socket_dir(),
        &[("TZ", tz)],
    );
    assert_eq!(conflict.status.code(), Some(2));
    assert_eq!(parse_stderr_error(&conflict)["error"]["code"], "usage");

    // --no-repeat with --span all turns the series into a single event at the first occurrence.
    let single = run_json(
        &["update", "evt-standup", "--no-repeat", "--span", "all"],
        &daemon,
        tz,
    );
    assert_eq!(single["id"], "evt-standup");
    assert_eq!(single["series_id"], "evt-standup");
    assert!(single["recurrence"].is_null());
    assert_eq!(single["start"], "2030-01-07T09:00:00+01:00");
    assert_eq!(single["end"], "2030-01-07T09:15:00+01:00");

    let events = run_json(
        &[
            "events",
            "--from",
            "2030-01-01",
            "--to",
            "2030-04-01",
            "--calendar",
            "Work",
        ],
        &daemon,
        tz,
    );
    let standups: Vec<&Value> = events
        .as_array()
        .expect("array")
        .iter()
        .filter(|e| e["series_id"] == "evt-standup")
        .collect();
    assert_eq!(standups.len(), 1);
    assert_eq!(standups[0]["id"], "evt-standup");
    assert!(standups[0]["recurrence"].is_null());
}

#[test]
fn unsupported_rrule_exits_14() {
    let tz = "Europe/Rome";
    let daemon = Daemon::start_with_env(&[("TZ", tz)]);

    for bad_rule in [
        "FREQ=HOURLY",
        "FREQ=WEEKLY;BYSETPOS=1",
        "FREQ=WEEKLY;BYDAY=2TU",
        "FREQ=DAILY;COUNT=3;UNTIL=20300110",
    ] {
        let out_add = run_calctl_env(
            &[
                "add",
                "--calendar",
                "Home",
                "--title",
                "Bad rule",
                "--start",
                "2030-02-01T09:00",
                "--duration",
                "30m",
                "--repeat",
                bad_rule,
            ],
            daemon.socket_dir(),
            &[("TZ", tz)],
        );
        assert_eq!(
            out_add.status.code(),
            Some(14),
            "expected exit 14 for add --repeat {bad_rule}, stderr: {}",
            String::from_utf8_lossy(&out_add.stderr)
        );
        assert!(out_add.stdout.is_empty());
        assert_eq!(
            parse_stderr_error(&out_add)["error"]["code"],
            "invalid_input"
        );

        let out_upd = run_calctl_env(
            &[
                "update",
                "evt-dentist",
                "--span",
                "all",
                "--repeat",
                bad_rule,
            ],
            daemon.socket_dir(),
            &[("TZ", tz)],
        );
        assert_eq!(
            out_upd.status.code(),
            Some(14),
            "expected exit 14 for update --repeat {bad_rule}, stderr: {}",
            String::from_utf8_lossy(&out_upd.stderr)
        );
        assert!(out_upd.stdout.is_empty());
        assert_eq!(
            parse_stderr_error(&out_upd)["error"]["code"],
            "invalid_input"
        );
    }
}
