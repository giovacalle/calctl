mod common;

use std::collections::BTreeSet;

use serde_json::Value;

use common::{Daemon, parse_stderr_error, raw_request, run_calctl_env};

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

/// Runs a closure that tests relative-date seeds (`evt-today`/`evt-soon`/`evt-later`).
/// If the local calendar date rolled over between daemon start and the query, retries once
/// with a fresh daemon so tests never flake at midnight.
fn with_fresh_relative_daemon<F>(tz: &str, mut f: F)
where
    F: FnMut(&Daemon) -> bool,
{
    let daemon = Daemon::start_with_env(&[("TZ", tz)]);
    if f(&daemon) {
        return;
    }
    let retry_daemon = Daemon::start_with_env(&[("TZ", tz)]);
    assert!(
        f(&retry_daemon),
        "relative-date assertion failed even after midnight-rollover retry"
    );
}

#[test]
fn event_json_has_all_spec_fields() {
    let tz = "Europe/Rome";
    let daemon = Daemon::start_with_env(&[("TZ", tz)]);

    let dentist = run_json(&["get", "evt-dentist"], &daemon, tz);
    let obj = dentist.as_object().expect("event must be a JSON object");
    let keys: BTreeSet<&str> = obj.keys().map(String::as_str).collect();
    assert_eq!(keys, expected_event_keys(), "unexpected keys: {dentist}");

    assert_eq!(obj["id"], "evt-dentist");
    assert_eq!(obj["series_id"], "evt-dentist");
    assert_eq!(obj["calendar_id"], "cal-home");
    assert_eq!(obj["calendar_title"], "Home");
    assert_eq!(obj["title"], "Dentist appointment");
    assert_eq!(obj["start"], "2030-01-08T14:00:00+01:00");
    assert_eq!(obj["end"], "2030-01-08T15:00:00+01:00");
    assert_eq!(obj["all_day"], false);
    assert_eq!(obj["timezone"], "Europe/Rome");
    assert_eq!(obj["location"], "Via Roma 1");
    assert_eq!(obj["notes"], "Bring X-rays");
    assert!(obj["url"].as_str().is_some_and(|s| !s.is_empty()));
    assert!(obj["recurrence"].is_null());
    assert!(obj["alarms"].is_array());
    assert!(obj["attendees"].is_array());
    assert!(obj["organizer"].is_null());
    assert_eq!(obj["availability"], "busy");

    // Verify all-day event shape and timezone == null.
    let offsite = run_json(&["get", "evt-offsite"], &daemon, tz);
    let offsite_obj = offsite.as_object().expect("offsite must be JSON object");
    let offsite_keys: BTreeSet<&str> = offsite_obj.keys().map(String::as_str).collect();
    assert_eq!(offsite_keys, expected_event_keys());
    assert_eq!(offsite_obj["all_day"], true);
    assert!(offsite_obj["timezone"].is_null());
    assert_eq!(offsite_obj["start"], "2030-01-10T00:00:00+01:00");
    assert_eq!(offsite_obj["end"], "2030-01-11T00:00:00+01:00");

    // Verify recurring event fields: recurrence, alarms, attendees, organizer.
    let standup = run_json(&["get", "evt-standup"], &daemon, tz);
    let standup_obj = standup.as_object().expect("standup must be JSON object");
    let standup_keys: BTreeSet<&str> = standup_obj.keys().map(String::as_str).collect();
    assert_eq!(standup_keys, expected_event_keys());
    assert_eq!(standup_obj["recurrence"], "FREQ=WEEKLY;BYDAY=MO;COUNT=10");
    assert_eq!(standup_obj["alarms"], serde_json::json!([10]));
    let attendees = standup_obj["attendees"]
        .as_array()
        .expect("attendees array");
    assert_eq!(attendees.len(), 2);
    let attendee_keys: BTreeSet<&str> = ["name", "email", "status"].into_iter().collect();
    for att in attendees {
        let aobj = att.as_object().expect("attendee object");
        let akeys: BTreeSet<&str> = aobj.keys().map(String::as_str).collect();
        assert_eq!(akeys, attendee_keys);
    }
    let organizer = standup_obj["organizer"]
        .as_object()
        .expect("organizer object");
    let org_keys: BTreeSet<&str> = organizer.keys().map(String::as_str).collect();
    assert_eq!(org_keys, ["name", "email"].into_iter().collect());
}

#[test]
fn weekly_recurring_event_expands_with_occurrence_ids() {
    let tz = "Europe/Rome";
    let daemon = Daemon::start_with_env(&[("TZ", tz)]);

    let events = run_json(
        &["events", "--from", "2030-01-06", "--to", "2030-01-22"],
        &daemon,
        tz,
    );
    let list = events.as_array().expect("events must be JSON array");
    let standups: Vec<&Value> = list
        .iter()
        .filter(|e| e["series_id"] == "evt-standup")
        .collect();

    assert_eq!(standups.len(), 3, "expected 3 standups, got: {standups:?}");
    let ids: Vec<&str> = standups
        .iter()
        .map(|e| e["id"].as_str().expect("id string"))
        .collect();
    assert_eq!(
        ids,
        vec![
            "evt-standup@2030-01-07T08:00:00Z",
            "evt-standup@2030-01-14T08:00:00Z",
            "evt-standup@2030-01-21T08:00:00Z",
        ]
    );
    for occ in standups {
        assert_eq!(occ["series_id"], "evt-standup");
        assert_eq!(occ["title"], "Team standup");
    }
}

#[test]
fn get_accepts_plain_and_occurrence_ids() {
    let tz = "Europe/Rome";
    let daemon = Daemon::start_with_env(&[("TZ", tz)]);

    let dentist = run_json(&["get", "evt-dentist"], &daemon, tz);
    assert_eq!(dentist["id"], "evt-dentist");
    assert_eq!(dentist["series_id"], "evt-dentist");

    let second = run_json(&["get", "evt-standup@2030-01-14T08:00:00Z"], &daemon, tz);
    assert_eq!(second["id"], "evt-standup@2030-01-14T08:00:00Z");
    assert_eq!(second["series_id"], "evt-standup");
    assert_eq!(second["start"], "2030-01-14T09:00:00+01:00");
    assert_eq!(second["end"], "2030-01-14T09:15:00+01:00");

    let first = run_json(&["get", "evt-standup"], &daemon, tz);
    assert_eq!(first["id"], "evt-standup@2030-01-07T08:00:00Z");
    assert_eq!(first["series_id"], "evt-standup");
    assert_eq!(first["start"], "2030-01-07T09:00:00+01:00");
}

#[test]
fn get_unknown_id_exits_12() {
    let tz = "Europe/Rome";
    let daemon = Daemon::start_with_env(&[("TZ", tz)]);

    for bad_id in [
        "nope",
        "evt-standup@2030-01-14T08:30:00Z",
        "evt-dentist@2030-01-08T13:00:00Z",
    ] {
        let out = run_calctl_env(&["get", bad_id], daemon.socket_dir(), &[("TZ", tz)]);
        assert_eq!(
            out.status.code(),
            Some(12),
            "expected exit 12 for {bad_id}, stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(out.stdout.is_empty());
        let err = parse_stderr_error(&out);
        assert_eq!(err["error"]["code"], "not_found");
    }
}

#[test]
fn get_malformed_occurrence_id_exits_14() {
    let tz = "Europe/Rome";
    let daemon = Daemon::start_with_env(&[("TZ", tz)]);

    for bad_id in [
        "evt-standup@not-a-timestamp",
        "evt-standup@2030-01-14",
        "evt-standup@",
        "@2030-01-14T08:00:00Z",
    ] {
        let out = run_calctl_env(&["get", bad_id], daemon.socket_dir(), &[("TZ", tz)]);
        assert_eq!(
            out.status.code(),
            Some(14),
            "expected exit 14 for {bad_id}, stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(out.stdout.is_empty());
        let err = parse_stderr_error(&out);
        assert_eq!(err["error"]["code"], "invalid_input");
    }
}

#[test]
fn invalid_dates_exit_14() {
    let tz = "Europe/Rome";
    let daemon = Daemon::start_with_env(&[("TZ", tz)]);

    let cases: &[&[&str]] = &[
        &["events", "--from", "2030-13-01", "--to", "2030-13-02"],
        &["events", "--from", "yesterdayish"],
        &["events", "--from", "+xd"],
        &["events", "--from", "2030-01-10", "--to", "2030-01-09"],
        &[
            "events",
            "--from",
            "2030-01-10T12:00",
            "--to",
            "2030-01-10T12:00",
        ],
        &[
            "events",
            "--from",
            "2030-01-10T14:00",
            "--to",
            "2030-01-10T12:00",
        ],
        &["events", "--limit", "0"],
    ];

    for args in cases {
        let out = run_calctl_env(args, daemon.socket_dir(), &[("TZ", tz)]);
        assert_eq!(
            out.status.code(),
            Some(14),
            "expected exit 14 for {args:?}, stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(out.stdout.is_empty());
        let err = parse_stderr_error(&out);
        assert_eq!(err["error"]["code"], "invalid_input");
    }

    // Non-numeric --limit exits 2 via clap.
    let out = run_calctl_env(
        &["events", "--limit", "abc"],
        daemon.socket_dir(),
        &[("TZ", tz)],
    );
    assert_eq!(out.status.code(), Some(2));
    let err = parse_stderr_error(&out);
    assert_eq!(err["error"]["code"], "usage");

    // Daemon itself validates RFC 3339 timestamps and range order.
    let read_sock = daemon.socket_dir().join("read.sock");
    for raw in [
        r#"{"v":1,"id":"d1","op":"events","params":{"from":"2030-01-08","to":"2030-01-09T00:00:00Z"}}"#,
        r#"{"v":1,"id":"d2","op":"events","params":{"from":"2030-01-10T00:00:00Z","to":"2030-01-09T00:00:00Z"}}"#,
    ] {
        let resp = raw_request(&read_sock, raw).expect("daemon validation response");
        assert_eq!(resp["ok"], false);
        assert_eq!(resp["error"]["code"], "invalid_input");
    }
}

#[test]
fn offsetless_times_use_process_tz() {
    // Dentist is 2030-01-08 14:00-15:00 Europe/Rome == 08:00-09:00 America/New_York.
    let ny = "America/New_York";
    let daemon_ny = Daemon::start_with_env(&[("TZ", ny)]);
    let events_ny = run_json(
        &[
            "events",
            "--from",
            "2030-01-08T08:00",
            "--to",
            "2030-01-08T09:30",
        ],
        &daemon_ny,
        ny,
    );
    let list_ny = events_ny.as_array().expect("NY events array");
    assert_eq!(list_ny.len(), 1, "expected dentist in NY, got: {list_ny:?}");
    assert_eq!(list_ny[0]["id"], "evt-dentist");
    assert_eq!(list_ny[0]["start"], "2030-01-08T08:00:00-05:00");
    assert_eq!(list_ny[0]["end"], "2030-01-08T09:00:00-05:00");
    assert_eq!(list_ny[0]["timezone"], "Europe/Rome");

    let rome = "Europe/Rome";
    let daemon_rome = Daemon::start_with_env(&[("TZ", rome)]);
    let events_rome = run_json(
        &[
            "events",
            "--from",
            "2030-01-08T08:00",
            "--to",
            "2030-01-08T09:30",
        ],
        &daemon_rome,
        rome,
    );
    assert_eq!(events_rome, serde_json::json!([]));

    // Explicit offset overrides process TZ on input, while output stays in daemon TZ.
    let events_explicit = run_json(
        &[
            "events",
            "--from",
            "2030-01-08T08:00-05:00",
            "--to",
            "2030-01-08T09:30-05:00",
        ],
        &daemon_rome,
        rome,
    );
    let list_explicit = events_explicit.as_array().expect("explicit offset array");
    assert_eq!(list_explicit.len(), 1);
    assert_eq!(list_explicit[0]["id"], "evt-dentist");
    assert_eq!(list_explicit[0]["start"], "2030-01-08T14:00:00+01:00");
}

#[test]
fn default_range_is_today_through_7_days() {
    let tz = "Europe/Rome";
    with_fresh_relative_daemon(tz, |daemon| {
        let events = run_json(&["events"], daemon, tz);
        let ids: BTreeSet<&str> = events
            .as_array()
            .expect("events array")
            .iter()
            .map(|e| e["id"].as_str().expect("id"))
            .collect();
        ids.contains("evt-today")
            && ids.contains("evt-soon")
            && !ids.contains("evt-later")
            && !ids.contains("evt-dentist")
            && !ids.contains("evt-offsite")
            && !ids.iter().any(|id| id.starts_with("evt-standup"))
    });
}

#[test]
fn relative_shortcuts_resolve() {
    let tz = "Europe/Rome";
    with_fresh_relative_daemon(tz, |daemon| {
        let from_tomorrow = run_json(&["events", "--from", "tomorrow"], daemon, tz);
        let tomorrow_ids: BTreeSet<&str> = from_tomorrow
            .as_array()
            .expect("tomorrow events array")
            .iter()
            .map(|e| e["id"].as_str().expect("id"))
            .collect();

        let later_window = run_json(&["events", "--from", "+9d", "--to", "+10d"], daemon, tz);
        let later_ids: BTreeSet<&str> = later_window
            .as_array()
            .expect("later events array")
            .iter()
            .map(|e| e["id"].as_str().expect("id"))
            .collect();

        !tomorrow_ids.contains("evt-today")
            && tomorrow_ids.contains("evt-soon")
            && !tomorrow_ids.contains("evt-later")
            && later_ids.contains("evt-later")
            && !later_ids.contains("evt-today")
            && !later_ids.contains("evt-soon")
    });
}

#[test]
fn calendar_filter_by_id_and_title() {
    let tz = "Europe/Rome";
    let daemon = Daemon::start_with_env(&[("TZ", tz)]);

    let both = run_json(
        &[
            "events",
            "--from",
            "2030-01-06",
            "--to",
            "2030-01-22",
            "--calendar",
            "Work",
            "--calendar",
            "cal-home",
        ],
        &daemon,
        tz,
    );
    let both_list = both.as_array().expect("both calendars array");
    assert!(both_list.iter().all(|e| {
        let cid = e["calendar_id"].as_str().unwrap_or("");
        cid == "cal-work" || cid == "cal-home"
    }));
    assert!(both_list.iter().any(|e| e["series_id"] == "evt-standup"));
    assert!(both_list.iter().any(|e| e["id"] == "evt-dentist"));

    let home_only = run_json(
        &[
            "events",
            "--from",
            "2030-01-06",
            "--to",
            "2030-01-22",
            "--calendar",
            "home",
        ],
        &daemon,
        tz,
    );
    let home_list = home_only.as_array().expect("home calendar array");
    assert!(home_list.iter().all(|e| e["calendar_id"] == "cal-home"));
    assert!(home_list.iter().any(|e| e["id"] == "evt-dentist"));
    assert!(!home_list.iter().any(|e| e["series_id"] == "evt-standup"));

    let bad = run_calctl_env(
        &[
            "events",
            "--from",
            "2030-01-06",
            "--to",
            "2030-01-22",
            "--calendar",
            "NoSuchCalendar",
        ],
        daemon.socket_dir(),
        &[("TZ", tz)],
    );
    assert_eq!(bad.status.code(), Some(12));
    assert!(bad.stdout.is_empty());
    let err = parse_stderr_error(&bad);
    assert_eq!(err["error"]["code"], "not_found");
}

#[test]
fn search_is_case_insensitive_over_title_location_notes() {
    let tz = "Europe/Rome";
    let daemon = Daemon::start_with_env(&[("TZ", tz)]);

    for query in ["DENTIST", "via roma", "x-rays"] {
        let res = run_json(
            &[
                "events",
                "--from",
                "2030-01-06",
                "--to",
                "2030-01-22",
                "--search",
                query,
            ],
            &daemon,
            tz,
        );
        let list = res.as_array().expect("search result array");
        assert_eq!(list.len(), 1, "expected 1 hit for {query:?}, got: {list:?}");
        assert_eq!(list[0]["id"], "evt-dentist");
    }

    let standup_loc = run_json(
        &[
            "events",
            "--from",
            "2030-01-06",
            "--to",
            "2030-01-22",
            "--search",
            "room 4",
        ],
        &daemon,
        tz,
    );
    assert_eq!(standup_loc.as_array().expect("array").len(), 3);

    let none = run_json(
        &[
            "events",
            "--from",
            "2030-01-06",
            "--to",
            "2030-01-22",
            "--search",
            "does-not-exist-anywhere",
        ],
        &daemon,
        tz,
    );
    assert_eq!(none, serde_json::json!([]));
}

#[test]
fn limit_truncates_sorted_results() {
    let tz = "Europe/Rome";
    let daemon = Daemon::start_with_env(&[("TZ", tz)]);

    let full = run_json(
        &["events", "--from", "2030-01-06", "--to", "2030-01-22"],
        &daemon,
        tz,
    );
    let full_list = full.as_array().expect("full events array");
    assert!(
        full_list.len() >= 3,
        "expected at least 3 events in range, got {}",
        full_list.len()
    );

    // Verify full list is sorted by (start, id).
    for pair in full_list.windows(2) {
        let a = (
            pair[0]["start"].as_str().expect("start"),
            pair[0]["id"].as_str().expect("id"),
        );
        let b = (
            pair[1]["start"].as_str().expect("start"),
            pair[1]["id"].as_str().expect("id"),
        );
        assert!(a <= b, "events not sorted by (start, id): {a:?} > {b:?}");
    }

    let limited = run_json(
        &[
            "events",
            "--from",
            "2030-01-06",
            "--to",
            "2030-01-22",
            "--limit",
            "2",
        ],
        &daemon,
        tz,
    );
    let limited_list = limited.as_array().expect("limited events array");
    assert_eq!(limited_list.len(), 2);
    assert_eq!(limited_list[0], full_list[0]);
    assert_eq!(limited_list[1], full_list[1]);
}

#[test]
fn human_flag_prints_table() {
    let tz = "Europe/Rome";
    let daemon = Daemon::start_with_env(&[("TZ", tz)]);

    // Default without --human remains JSON.
    let cals_json = run_json(&["calendars"], &daemon, tz);
    assert!(cals_json.is_array());
    let evts_json = run_json(
        &["events", "--from", "2030-01-06", "--to", "2030-01-22"],
        &daemon,
        tz,
    );
    assert!(evts_json.is_array());

    // calendars --human (and global position --human calendars).
    for args in [vec!["calendars", "--human"], vec!["--human", "calendars"]] {
        let out = run_calctl_env(&args, daemon.socket_dir(), &[("TZ", tz)]);
        assert_eq!(
            out.status.code(),
            Some(0),
            "expected exit 0 for {args:?}, stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(out.stderr.is_empty());
        assert!(
            serde_json::from_slice::<Value>(&out.stdout).is_err(),
            "human output must not be JSON"
        );
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(text.contains("TITLE"), "missing TITLE header: {text}");
        assert!(text.contains("Home"), "missing Home row: {text}");
        assert!(text.contains("Work"), "missing Work row: {text}");
    }

    // events --human.
    let out = run_calctl_env(
        &[
            "events",
            "--human",
            "--from",
            "2030-01-06",
            "--to",
            "2030-01-22",
        ],
        daemon.socket_dir(),
        &[("TZ", tz)],
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "expected exit 0 for events --human, stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.stderr.is_empty());
    assert!(
        serde_json::from_slice::<Value>(&out.stdout).is_err(),
        "human events output must not be JSON"
    );
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("TITLE"), "missing TITLE header: {text}");
    assert!(
        text.contains("Team standup"),
        "missing Team standup row: {text}"
    );
    assert!(
        text.contains("Dentist appointment"),
        "missing Dentist appointment row: {text}"
    );

    // Errors stay JSON on stderr even with --human.
    let err_out = run_calctl_env(
        &["get", "nope", "--human"],
        daemon.socket_dir(),
        &[("TZ", tz)],
    );
    assert_eq!(err_out.status.code(), Some(12));
    assert!(err_out.stdout.is_empty());
    let err = parse_stderr_error(&err_out);
    assert_eq!(err["error"]["code"], "not_found");
}
