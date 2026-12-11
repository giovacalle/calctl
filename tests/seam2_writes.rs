//! Seam-2 write integration tests (`add`, `update`, `delete`, spans, RRULEs, and read-only checks).
//!
//! Each scenario runs against the in-memory daemon by default (`cargo test --locked --test seam2_writes`)
//! and against the installed, Calendar-granted macOS EventKit daemon when invoked with:
//!
//! ```text
//! cargo test --locked --test seam2_writes -- --ignored --test-threads=1
//! ```
//!
//! Every EventKit test creates its own temporary `calctl-test-*` calendar and deletes it on drop,
//! including when an assertion panics. The daemon puts it in a local ("On My Mac") source and
//! never falls back to a synced one: other devices on an iCloud account can miss the deletion
//! and keep the empty calendar. macOS hides the local source while iCloud calendars are on; then
//! the tests fail until `CALCTL_TEST_SOURCE=<source title>` (e.g. `iCloud`) names a source,
//! which opts in to syncing every test calendar. See the README, "EventKit integration tests".

mod common;

use std::collections::BTreeSet;

use jiff::tz::TimeZone;
use serde_json::{Value, json};

use common::parse_stderr_error;
use common::seam2::Harness;

macro_rules! seam2_test {
    ($name:ident) => {
        mod $name {
            use super::*;

            #[test]
            fn in_memory() {
                let h = Harness::in_memory();
                super::$name(&h);
            }

            #[cfg(target_os = "macos")]
            #[test]
            #[ignore = "needs the installed, Calendar-granted daemon"]
            fn eventkit() {
                let h = Harness::eventkit();
                super::$name(&h);
            }
        }
    };
}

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

/// Formats a timestamp as an RRULE UTC date-time (`YYYYMMDDTHHMMSSZ`).
fn utc_rrule_stamp(ts: jiff::Timestamp) -> String {
    TimeZone::UTC
        .to_datetime(ts)
        .strftime("%Y%m%dT%H%M%SZ")
        .to_string()
}

fn add_standup(h: &Harness, cal_id: &str) -> Value {
    h.run_json(&[
        "add",
        "--calendar",
        cal_id,
        "--title",
        "Team standup",
        "--start",
        "2030-01-07T09:00",
        "--duration",
        "15m",
        "--location",
        "Room 4",
        "--alarm",
        "10",
        "--repeat",
        "FREQ=WEEKLY;BYDAY=MO;COUNT=10",
    ])
}

fn add_dentist(h: &Harness, cal_id: &str) -> Value {
    h.run_json(&[
        "add",
        "--calendar",
        cal_id,
        "--title",
        "Dentist appointment",
        "--start",
        "2030-01-08T14:00",
        "--duration",
        "1h",
        "--location",
        "Via Roma 1",
        "--notes",
        "Bring X-rays",
        "--url",
        "https://dentist.example.com",
    ])
}

fn add_offsite(h: &Harness, cal_id: &str) -> Value {
    h.run_json(&[
        "add",
        "--calendar",
        cal_id,
        "--title",
        "Team offsite",
        "--start",
        "2030-01-10",
        "--all-day",
    ])
}

fn add_returns_created_event(h: &Harness) {
    let created = h.run_json(&[
        "add",
        "--calendar",
        h.calendar_title(),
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
    ]);

    let obj = created.as_object().expect("created event must be object");
    let keys: BTreeSet<&str> = obj.keys().map(String::as_str).collect();
    assert_eq!(keys, expected_event_keys(), "unexpected keys: {created}");

    let id = obj["id"].as_str().expect("id string");
    assert!(!id.is_empty());
    assert_eq!(obj["series_id"], id);
    assert_eq!(obj["calendar_id"], h.calendar_id());
    assert_eq!(obj["calendar_title"], h.calendar_title());
    assert_eq!(obj["title"], "Lunch");
    assert_eq!(obj["start"], h.fmt_local(2030, 2, 1, 12, 0, 0));
    assert_eq!(obj["end"], h.fmt_local(2030, 2, 1, 13, 0, 0));
    assert_eq!(obj["all_day"], false);
    assert_eq!(obj["timezone"], h.tz().iana_name().unwrap_or(""));
    assert_eq!(obj["location"], "X");
    assert_eq!(obj["notes"], "Y");
    assert_eq!(obj["url"], "https://example.com");
    assert!(obj["recurrence"].is_null());
    assert_eq!(obj["alarms"], json!([10, 30]));
    assert_eq!(obj["attendees"], json!([]));
    assert!(obj["organizer"].is_null());
    assert_eq!(obj["availability"], "busy");

    let fetched = h.run_json(&["get", id]);
    assert_eq!(fetched, created);

    // Timed add with explicit --end also succeeds on a second calendar.
    let (other_id, _) = h.extra_calendar();
    let with_end = h.run_json(&[
        "add",
        "--calendar",
        &other_id,
        "--title",
        "Design review",
        "--start",
        "2030-02-02T10:00",
        "--end",
        "2030-02-02T11:30",
    ]);
    assert_eq!(with_end["calendar_id"], other_id);
    assert_eq!(with_end["start"], h.fmt_local(2030, 2, 2, 10, 0, 0));
    assert_eq!(with_end["end"], h.fmt_local(2030, 2, 2, 11, 30, 0));

    // Passing both --end and --duration exits 2 via clap conflict.
    let conflict = h.run(&[
        "add",
        "--calendar",
        h.calendar_id(),
        "--title",
        "Bad",
        "--start",
        "2030-02-02T10:00",
        "--end",
        "2030-02-02T11:00",
        "--duration",
        "1h",
    ]);
    assert_eq!(conflict.status.code(), Some(2));
    assert_eq!(parse_stderr_error(&conflict)["error"]["code"], "usage");

    // Timed event with neither --end nor --duration exits 14.
    let missing_end = h.run(&[
        "add",
        "--calendar",
        h.calendar_id(),
        "--title",
        "Bad",
        "--start",
        "2030-02-02T10:00",
    ]);
    assert_eq!(missing_end.status.code(), Some(14));
    assert_eq!(
        parse_stderr_error(&missing_end)["error"]["code"],
        "invalid_input"
    );
}

fn add_all_day_event(h: &Harness) {
    let single = h.run_json(&[
        "add",
        "--calendar",
        h.calendar_id(),
        "--title",
        "Birthday",
        "--start",
        "2030-02-05",
        "--all-day",
    ]);
    assert_eq!(single["all_day"], true);
    assert!(single["timezone"].is_null());
    assert_eq!(single["start"], h.fmt_local(2030, 2, 5, 0, 0, 0));
    assert_eq!(single["end"], h.fmt_local(2030, 2, 6, 0, 0, 0));

    let (other_id, _) = h.extra_calendar();
    let multi = h.run_json(&[
        "add",
        "--calendar",
        &other_id,
        "--title",
        "Conference",
        "--start",
        "2030-02-10",
        "--end",
        "2030-02-12",
        "--all-day",
    ]);
    assert_eq!(multi["all_day"], true);
    assert!(multi["timezone"].is_null());
    assert_eq!(multi["start"], h.fmt_local(2030, 2, 10, 0, 0, 0));
    assert_eq!(multi["end"], h.fmt_local(2030, 2, 13, 0, 0, 0));

    // Date-time passed to --all-day or --end before --start exits 14.
    for args in [
        vec![
            "add",
            "--calendar",
            h.calendar_id(),
            "--title",
            "Bad",
            "--start",
            "2030-02-05T10:00",
            "--all-day",
        ],
        vec![
            "add",
            "--calendar",
            h.calendar_id(),
            "--title",
            "Bad",
            "--start",
            "2030-02-12",
            "--end",
            "2030-02-10",
            "--all-day",
        ],
    ] {
        let out = h.run(&args);
        assert_eq!(out.status.code(), Some(14));
        assert_eq!(parse_stderr_error(&out)["error"]["code"], "invalid_input");
    }
}

fn write_to_read_only_calendar_exits_14(h: &Harness) {
    let Some((ro_id, ro_title)) = h.read_only_calendar() else {
        return;
    };

    let out = h.run(&[
        "add",
        "--calendar",
        &ro_id,
        "--title",
        "Custom holiday",
        "--start",
        "2030-02-01",
        "--all-day",
    ]);
    // Safety cleanup if a write to a read-only calendar ever succeeded unexpectedly.
    if out.status.code() == Some(0) {
        if let Ok(created) = serde_json::from_slice::<Value>(&out.stdout)
            && let Some(id) = created["id"].as_str()
        {
            let _ = h.run(&["delete", id, "--span", "all"]);
        }
        panic!("add to read-only calendar `{ro_title}` unexpectedly succeeded");
    }

    assert_eq!(
        out.status.code(),
        Some(14),
        "expected exit 14 adding to read-only calendar `{ro_title}`, stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.stdout.is_empty());
    let err = parse_stderr_error(&out);
    assert_eq!(err["error"]["code"], "invalid_input");
    assert!(
        err["error"]["message"]
            .as_str()
            .is_some_and(|m| m.contains(&format!("calendar `{ro_title}` is read-only"))),
        "unexpected error message: {err}"
    );

    let dentist = add_dentist(h, h.calendar_id());
    let dentist_id = dentist["id"].as_str().expect("dentist id");

    let move_ro = h.run(&["update", dentist_id, "--calendar", &ro_id]);
    assert_eq!(
        move_ro.status.code(),
        Some(14),
        "expected exit 14 moving event to read-only calendar `{ro_title}`, stderr: {}",
        String::from_utf8_lossy(&move_ro.stderr)
    );
    assert!(move_ro.stdout.is_empty());
    let move_err = parse_stderr_error(&move_ro);
    assert_eq!(move_err["error"]["code"], "invalid_input");
    assert!(
        move_err["error"]["message"]
            .as_str()
            .is_some_and(|m| m.contains(&format!("calendar `{ro_title}` is read-only"))),
        "unexpected move error message: {move_err}"
    );
}

fn delete_returns_id_and_span(h: &Harness) {
    let dentist = add_dentist(h, h.calendar_id());
    let dentist_id = dentist["id"].as_str().expect("dentist id");

    let res = h.run_json(&["delete", dentist_id]);
    assert_eq!(
        res,
        json!({
            "deleted": dentist_id,
            "span": "this"
        })
    );

    let after = h.run(&["get", dentist_id]);
    assert_eq!(after.status.code(), Some(12));
    assert_eq!(parse_stderr_error(&after)["error"]["code"], "not_found");

    // Non-recurring delete with explicit --span all accepts and echoes the span.
    let offsite = add_offsite(h, h.calendar_id());
    let offsite_id = offsite["id"].as_str().expect("offsite id");
    let res_all = h.run_json(&["delete", offsite_id, "--span", "all"]);
    assert_eq!(
        res_all,
        json!({
            "deleted": offsite_id,
            "span": "all"
        })
    );

    let after_offsite = h.run(&["get", offsite_id]);
    assert_eq!(after_offsite.status.code(), Some(12));
    assert_eq!(
        parse_stderr_error(&after_offsite)["error"]["code"],
        "not_found"
    );

    // A bare series id with the default `--span this` deletes the first occurrence and
    // reports that occurrence's id, not the series id it was given.
    let standup = add_standup(h, h.calendar_id());
    let series_id = standup["series_id"].as_str().expect("series_id");
    let first_id = format!("{series_id}@{}", h.local_ts(2030, 1, 7, 9, 0, 0));
    let res_bare = h.run_json(&["delete", series_id]);
    assert_eq!(
        res_bare,
        json!({
            "deleted": first_id,
            "span": "this"
        })
    );
    let after_first = h.run(&["get", &first_id]);
    assert_eq!(after_first.status.code(), Some(12));

    // `--span all` on a bare series id still reports the series id.
    let res_all_series = h.run_json(&["delete", series_id, "--span", "all"]);
    assert_eq!(
        res_all_series,
        json!({
            "deleted": series_id,
            "span": "all"
        })
    );
}

fn update_changes_only_passed_fields(h: &Harness) {
    let dentist = add_dentist(h, h.calendar_id());
    let dentist_id = dentist["id"].as_str().expect("dentist id");

    let updated = h.run_json(&["update", dentist_id, "--title", "Dentist checkup"]);
    assert_eq!(updated["id"], dentist_id);
    assert_eq!(updated["title"], "Dentist checkup");
    assert_eq!(updated["start"], h.fmt_local(2030, 1, 8, 14, 0, 0));
    assert_eq!(updated["end"], h.fmt_local(2030, 1, 8, 15, 0, 0));
    assert_eq!(updated["location"], "Via Roma 1");
    assert_eq!(updated["notes"], "Bring X-rays");
    assert_eq!(updated["url"], "https://dentist.example.com");

    // Empty string clears location/notes/url; --alarm replaces the alarm list.
    let cleared = h.run_json(&[
        "update",
        dentist_id,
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
    ]);
    assert_eq!(cleared["title"], "Dentist checkup");
    assert!(cleared["location"].is_null());
    assert!(cleared["notes"].is_null());
    assert!(cleared["url"].is_null());
    assert_eq!(cleared["alarms"], json!([5, 15]));

    let fetched = h.run_json(&["get", dentist_id]);
    assert_eq!(fetched, cleared);
}

fn update_span_this_changes_one_occurrence(h: &Harness) {
    let standup = add_standup(h, h.calendar_id());
    let series_id = standup["series_id"].as_str().expect("series_id");

    let first_id = format!("{series_id}@{}", h.local_ts(2030, 1, 7, 9, 0, 0));
    let target_id = format!("{series_id}@{}", h.local_ts(2030, 1, 14, 9, 0, 0));
    let third_id = format!("{series_id}@{}", h.local_ts(2030, 1, 21, 9, 0, 0));

    let updated = h.run_json(&[
        "update",
        &target_id,
        "--title",
        "Special standup",
        "--start",
        "2030-01-14T11:00",
        "--duration",
        "30m",
        "--location",
        "Room 9",
    ]);

    // Occurrence id keeps the original occurrence start suffix even after moving start.
    assert_eq!(updated["id"], target_id);
    assert_eq!(updated["series_id"], series_id);
    assert_eq!(updated["title"], "Special standup");
    assert_eq!(updated["start"], h.fmt_local(2030, 1, 14, 11, 0, 0));
    assert_eq!(updated["end"], h.fmt_local(2030, 1, 14, 11, 30, 0));
    assert_eq!(updated["location"], "Room 9");

    // `get <old id>` still works and returns the moved start and updated fields.
    let fetched = h.run_json(&["get", &target_id]);
    assert_eq!(fetched, updated);

    // Neighboring occurrences remain untouched.
    let first = h.run_json(&["get", &first_id]);
    assert_eq!(first["title"], "Team standup");
    assert_eq!(first["start"], h.fmt_local(2030, 1, 7, 9, 0, 0));
    assert_eq!(first["location"], "Room 4");

    let third = h.run_json(&["get", &third_id]);
    assert_eq!(third["title"], "Team standup");
    assert_eq!(third["start"], h.fmt_local(2030, 1, 21, 9, 0, 0));
    assert_eq!(third["location"], "Room 4");

    // Listing across the range includes the moved occurrence at its new time.
    let list = h.run_json(&[
        "events",
        "--from",
        "2030-01-06",
        "--to",
        "2030-01-22",
        "--calendar",
        h.calendar_id(),
    ]);
    let standups: Vec<&Value> = list
        .as_array()
        .expect("array")
        .iter()
        .filter(|e| e["series_id"] == series_id)
        .collect();
    assert_eq!(standups.len(), 3);
    assert_eq!(standups[1]["id"], target_id);
    assert_eq!(standups[1]["start"], h.fmt_local(2030, 1, 14, 11, 0, 0));
}

fn update_span_future_changes_tail(h: &Harness) {
    let standup = add_standup(h, h.calendar_id());
    let series_id = standup["series_id"].as_str().expect("series_id");
    let third_id = format!("{series_id}@{}", h.local_ts(2030, 1, 21, 9, 0, 0));

    let updated = h.run_json(&[
        "update",
        &third_id,
        "--span",
        "future",
        "--title",
        "New standup",
        "--start",
        "2030-01-21T10:00",
        "--duration",
        "30m",
    ]);

    let new_series_id = updated["series_id"].as_str().expect("new series_id");
    assert_ne!(new_series_id, series_id);
    assert_eq!(updated["title"], "New standup");
    assert_eq!(updated["start"], h.fmt_local(2030, 1, 21, 10, 0, 0));
    assert_eq!(updated["end"], h.fmt_local(2030, 1, 21, 10, 30, 0));

    let all_events = h.run_json(&[
        "events",
        "--from",
        "2030-01-01",
        "--to",
        "2030-04-01",
        "--calendar",
        h.calendar_id(),
    ]);
    let arr = all_events.as_array().expect("events array");
    let old_tail: Vec<&Value> = arr.iter().filter(|e| e["series_id"] == series_id).collect();
    let new_tail: Vec<&Value> = arr
        .iter()
        .filter(|e| e["series_id"] == new_series_id)
        .collect();

    assert_eq!(old_tail.len(), 2, "expected 2 old standups: {old_tail:?}");
    assert_eq!(old_tail[0]["start"], h.fmt_local(2030, 1, 7, 9, 0, 0));
    assert_eq!(old_tail[1]["start"], h.fmt_local(2030, 1, 14, 9, 0, 0));
    assert!(old_tail.iter().all(|e| e["title"] == "Team standup"));

    assert_eq!(new_tail.len(), 8, "expected 8 new standups: {new_tail:?}");
    assert_eq!(new_tail[0]["start"], h.fmt_local(2030, 1, 21, 10, 0, 0));
    assert_eq!(new_tail[0]["end"], h.fmt_local(2030, 1, 21, 10, 30, 0));
    assert_eq!(new_tail[7]["start"], h.fmt_local(2030, 3, 11, 10, 0, 0));
    assert!(new_tail.iter().all(|e| e["title"] == "New standup"));
}

fn update_span_future_on_open_ended_weekly_keeps_byday(h: &Harness) {
    let weekly = h.run_json(&[
        "add",
        "--calendar",
        h.calendar_id(),
        "--title",
        "Open weekly",
        "--start",
        "2030-01-07T09:00",
        "--duration",
        "15m",
        "--repeat",
        "FREQ=WEEKLY;BYDAY=MO",
    ]);
    let series_id = weekly["series_id"].as_str().expect("series_id");
    let third_id = format!("{series_id}@{}", h.local_ts(2030, 1, 21, 9, 0, 0));

    let updated = h.run_json(&["update", &third_id, "--span", "future", "--title", "X"]);
    let new_series_id = updated["series_id"].as_str().expect("new series_id");
    assert_ne!(new_series_id, series_id);
    assert_eq!(updated["title"], "X");
    assert_eq!(updated["recurrence"], "FREQ=WEEKLY;BYDAY=MO");

    let all_events = h.run_json(&[
        "events",
        "--from",
        "2030-01-01",
        "--to",
        "2030-03-01",
        "--calendar",
        h.calendar_id(),
    ]);
    let arr = all_events.as_array().expect("events array");
    let starts = |id: &str| -> Vec<Value> {
        arr.iter()
            .filter(|e| e["series_id"] == id)
            .map(|e| e["start"].clone())
            .collect()
    };
    assert_eq!(
        starts(series_id),
        vec![
            json!(h.fmt_local(2030, 1, 7, 9, 0, 0)),
            json!(h.fmt_local(2030, 1, 14, 9, 0, 0)),
        ],
        "old series keeps the two occurrences before the split"
    );
    let new_starts = starts(new_series_id);
    assert_eq!(
        new_starts.len(),
        6,
        "Mondays from 21 Jan to 25 Feb: {new_starts:?}"
    );
    assert_eq!(new_starts[0], json!(h.fmt_local(2030, 1, 21, 9, 0, 0)));
    assert_eq!(new_starts[5], json!(h.fmt_local(2030, 2, 25, 9, 0, 0)));
    assert!(
        arr.iter()
            .filter(|e| e["series_id"] == new_series_id)
            .all(|e| e["title"] == "X" && e["recurrence"] == "FREQ=WEEKLY;BYDAY=MO")
    );
}

fn switching_all_day_keeps_until_rendering_in_step(h: &Harness) {
    let starts = |series_id: &str| -> Vec<Value> {
        let events = h.run_json(&[
            "events",
            "--from",
            "2030-03-30",
            "--to",
            "2030-04-10",
            "--calendar",
            h.calendar_id(),
        ]);
        events
            .as_array()
            .expect("events array")
            .iter()
            .filter(|e| e["series_id"] == series_id)
            .map(|e| e["start"].clone())
            .collect()
    };
    let timed_until = format!(
        "FREQ=DAILY;UNTIL={}",
        utc_rrule_stamp(h.local_ts(2030, 4, 5, 23, 59, 59))
    );

    let daily = h.run_json(&[
        "add",
        "--calendar",
        h.calendar_id(),
        "--title",
        "Daily until",
        "--all-day",
        "--start",
        "2030-04-01",
        "--repeat",
        "FREQ=DAILY;UNTIL=20300405",
    ]);
    assert_eq!(daily["recurrence"], "FREQ=DAILY;UNTIL=20300405");
    let series_id = daily["series_id"].as_str().expect("series_id");

    // All-day to timed: the date-only UNTIL becomes the end of that day, in UTC, and
    // the series still ends on that day (an early start must not spill past it).
    let timed = h.run_json(&[
        "update",
        series_id,
        "--span",
        "all",
        "--all-day",
        "false",
        "--start",
        "2030-04-01T01:00",
        "--duration",
        "30m",
    ]);
    assert_eq!(timed["recurrence"], timed_until);
    assert_eq!(
        starts(series_id),
        (1..=5)
            .map(|d| json!(h.fmt_local(2030, 4, d, 1, 0, 0)))
            .collect::<Vec<_>>()
    );

    // Timed back to all-day: UNTIL is a date again.
    let all_day = h.run_json(&[
        "update",
        series_id,
        "--span",
        "all",
        "--all-day",
        "--start",
        "2030-04-01",
    ]);
    assert_eq!(all_day["recurrence"], "FREQ=DAILY;UNTIL=20300405");
    assert_eq!(
        starts(series_id),
        (1..=5)
            .map(|d| json!(h.fmt_local(2030, 4, d, 0, 0, 0)))
            .collect::<Vec<_>>()
    );

    // A future split that turns the tail timed fits the tail's UNTIL the same way.
    let third_id = format!("{series_id}@{}", h.local_ts(2030, 4, 3, 0, 0, 0));
    let tail = h.run_json(&[
        "update",
        &third_id,
        "--span",
        "future",
        "--all-day",
        "false",
        "--start",
        "2030-04-03T01:00",
        "--duration",
        "30m",
    ]);
    assert_eq!(tail["recurrence"], timed_until);
    let tail_id = tail["series_id"].as_str().expect("tail series_id");
    assert_ne!(tail_id, series_id);
    assert_eq!(
        starts(tail_id),
        (3..=5)
            .map(|d| json!(h.fmt_local(2030, 4, d, 1, 0, 0)))
            .collect::<Vec<_>>()
    );
    // The original keeps the days before the split.
    assert_all_day_april_days(h, series_id, 1..=2, "FREQ=DAILY;UNTIL=20300402");
}

/// Lists the occurrences of `series_id` between 2030-03-30 and 2030-04-12 in the
/// harness calendar.
fn april_2030_occurrences(h: &Harness, series_id: &str) -> Vec<Value> {
    let events = h.run_json(&[
        "events",
        "--from",
        "2030-03-30",
        "--to",
        "2030-04-12",
        "--calendar",
        h.calendar_id(),
    ]);
    events
        .as_array()
        .expect("events array")
        .iter()
        .filter(|e| e["series_id"] == series_id)
        .cloned()
        .collect()
}

/// Asserts that `series_id` has exactly the all-day occurrences on April `days` of 2030,
/// each rendering `recurrence`.
fn assert_all_day_april_days(
    h: &Harness,
    series_id: &str,
    days: std::ops::RangeInclusive<i8>,
    recurrence: &str,
) {
    let occs = april_2030_occurrences(h, series_id);
    let starts: Vec<Value> = occs.iter().map(|e| e["start"].clone()).collect();
    let expected: Vec<Value> = days
        .map(|d| json!(h.fmt_local(2030, 4, d, 0, 0, 0)))
        .collect();
    assert_eq!(starts, expected, "all-day occurrences of {series_id}");
    for occ in &occs {
        assert_eq!(occ["all_day"], true, "{occ}");
        assert_eq!(occ["recurrence"], recurrence, "{occ}");
    }
}

/// Asserts that `series_id` has exactly the timed occurrences at `hour`:00 local on
/// April `days` of 2030, each rendering `recurrence`.
fn assert_timed_april_days(
    h: &Harness,
    series_id: &str,
    days: std::ops::RangeInclusive<i8>,
    hour: i8,
    recurrence: &str,
) {
    let occs = april_2030_occurrences(h, series_id);
    let starts: Vec<Value> = occs.iter().map(|e| e["start"].clone()).collect();
    let expected: Vec<Value> = days
        .map(|d| json!(h.fmt_local(2030, 4, d, hour, 0, 0)))
        .collect();
    assert_eq!(starts, expected, "timed occurrences of {series_id}");
    for occ in &occs {
        assert_eq!(occ["all_day"], false, "{occ}");
        assert_eq!(occ["recurrence"], recurrence, "{occ}");
    }
}

fn add_all_day_daily_until_april_5(h: &Harness) -> String {
    let daily = h.run_json(&[
        "add",
        "--calendar",
        h.calendar_id(),
        "--title",
        "Daily until",
        "--all-day",
        "--start",
        "2030-04-01",
        "--repeat",
        "FREQ=DAILY;UNTIL=20300405",
    ]);
    assert_eq!(daily["recurrence"], "FREQ=DAILY;UNTIL=20300405");
    daily["series_id"].as_str().expect("series_id").to_string()
}

/// Issue #21, bug 1: a future split of a date-bounded all-day series keeps the last day
/// on the tail.
fn future_split_of_all_day_series_keeps_last_day(h: &Harness) {
    let series_id = add_all_day_daily_until_april_5(h);
    let third_id = format!("{series_id}@{}", h.local_ts(2030, 4, 3, 0, 0, 0));

    let tail = h.run_json(&["update", &third_id, "--span", "future", "--title", "T"]);
    assert_eq!(tail["recurrence"], "FREQ=DAILY;UNTIL=20300405");
    let tail_id = tail["series_id"].as_str().expect("tail series_id");
    assert_ne!(tail_id, series_id);

    assert_all_day_april_days(h, &series_id, 1..=2, "FREQ=DAILY;UNTIL=20300402");
    assert_all_day_april_days(h, tail_id, 3..=5, "FREQ=DAILY;UNTIL=20300405");
    assert_titles(h, &series_id, "Daily until");
    assert_titles(h, tail_id, "T");
}

/// Asserts that every occurrence of `series_id` in April 2030 is titled `title`.
fn assert_titles(h: &Harness, series_id: &str, title: &str) {
    for occ in april_2030_occurrences(h, series_id) {
        assert_eq!(occ["title"], title, "{occ}");
    }
}

/// Issue #21, bug 2: a future split that makes the tail of an all-day series timed
/// keeps every day before the split on the original series.
fn future_split_to_timed_keeps_original_days(h: &Harness) {
    let series_id = add_all_day_daily_until_april_5(h);
    let third_id = format!("{series_id}@{}", h.local_ts(2030, 4, 3, 0, 0, 0));

    let tail = h.run_json(&[
        "update",
        &third_id,
        "--span",
        "future",
        "--title",
        "T",
        "--all-day",
        "false",
        "--start",
        "2030-04-03T09:00",
        "--duration",
        "30m",
    ]);
    let timed_until = format!(
        "FREQ=DAILY;UNTIL={}",
        utc_rrule_stamp(h.local_ts(2030, 4, 5, 23, 59, 59))
    );
    assert_eq!(tail["recurrence"], timed_until);
    let tail_id = tail["series_id"].as_str().expect("tail series_id");
    assert_ne!(tail_id, series_id);

    assert_all_day_april_days(h, &series_id, 1..=2, "FREQ=DAILY;UNTIL=20300402");
    assert_timed_april_days(h, tail_id, 3..=5, 9, &timed_until);
    assert_titles(h, &series_id, "Daily until");
    assert_titles(h, tail_id, "T");

    // The same split of an open-ended series.
    let open = h.run_json(&[
        "add",
        "--calendar",
        h.calendar_id(),
        "--title",
        "Daily open",
        "--all-day",
        "--start",
        "2030-04-01",
        "--repeat",
        "FREQ=DAILY",
    ]);
    let open_id = open["series_id"].as_str().expect("series_id");
    let open_third = format!("{open_id}@{}", h.local_ts(2030, 4, 3, 0, 0, 0));
    let open_tail = h.run_json(&[
        "update",
        &open_third,
        "--span",
        "future",
        "--all-day",
        "false",
        "--start",
        "2030-04-03T09:00",
        "--duration",
        "30m",
    ]);
    assert_eq!(open_tail["recurrence"], "FREQ=DAILY");
    assert_all_day_april_days(h, open_id, 1..=2, "FREQ=DAILY;UNTIL=20300402");
    let open_tail_id = open_tail["series_id"].as_str().expect("tail series_id");
    let open_tail_starts: Vec<Value> = april_2030_occurrences(h, open_tail_id)
        .iter()
        .map(|e| e["start"].clone())
        .collect();
    assert_eq!(
        open_tail_starts.first(),
        Some(&json!(h.fmt_local(2030, 4, 3, 9, 0, 0)))
    );
}

/// Adds a timed daily series at 09:00 from 1 to 10 April 2030 and splits it at
/// 6 April with `--span future`, returning the first part's series id. The first part
/// ends 1 s before the split occurrence, earlier in the day than its start time.
fn add_timed_daily_split_at_april_6(h: &Harness, title: &str) -> String {
    let daily = h.run_json(&[
        "add",
        "--calendar",
        h.calendar_id(),
        "--title",
        title,
        "--start",
        "2030-04-01T09:00",
        "--duration",
        "30m",
        "--repeat",
        "FREQ=DAILY;UNTIL=20300410",
    ]);
    let series_id = daily["series_id"].as_str().expect("series_id").to_string();
    let sixth_id = format!("{series_id}@{}", h.local_ts(2030, 4, 6, 9, 0, 0));
    let tail = h.run_json(&["update", &sixth_id, "--span", "future", "--title", "Tail"]);
    let tail_id = tail["series_id"].as_str().expect("tail series_id");
    assert_ne!(tail_id, series_id);
    let first_part_until = format!(
        "FREQ=DAILY;UNTIL={}",
        utc_rrule_stamp(h.local_ts(2030, 4, 6, 8, 59, 59))
    );
    assert_timed_april_days(h, &series_id, 1..=5, 9, &first_part_until);
    let tail_until = format!(
        "FREQ=DAILY;UNTIL={}",
        utc_rrule_stamp(h.local_ts(2030, 4, 10, 23, 59, 59))
    );
    assert_timed_april_days(h, tail_id, 6..=10, 9, &tail_until);
    series_id
}

/// Issue #21, bug 3: switching a timed series to all-day keeps its last day when
/// `UNTIL`'s time of day is earlier than the occurrences' start time, as after a
/// future split.
fn timed_to_all_day_switch_keeps_last_day_after_split(h: &Harness) {
    let series_id = add_timed_daily_split_at_april_6(h, "Switch all");
    let all_day = h.run_json(&["update", &series_id, "--span", "all", "--all-day"]);
    assert_eq!(all_day["recurrence"], "FREQ=DAILY;UNTIL=20300405");
    assert_all_day_april_days(h, &series_id, 1..=5, "FREQ=DAILY;UNTIL=20300405");

    // A future split that makes the tail all-day fits the tail's UNTIL the same way.
    let series_id = add_timed_daily_split_at_april_6(h, "Switch future");
    let fourth_id = format!("{series_id}@{}", h.local_ts(2030, 4, 4, 9, 0, 0));
    let all_day_tail = h.run_json(&[
        "update",
        &fourth_id,
        "--span",
        "future",
        "--all-day",
        "--start",
        "2030-04-04",
    ]);
    assert_eq!(all_day_tail["recurrence"], "FREQ=DAILY;UNTIL=20300405");
    let all_day_tail_id = all_day_tail["series_id"]
        .as_str()
        .expect("all-day tail series_id");
    assert_all_day_april_days(h, all_day_tail_id, 4..=5, "FREQ=DAILY;UNTIL=20300405");
    let first_part_until = format!(
        "FREQ=DAILY;UNTIL={}",
        utc_rrule_stamp(h.local_ts(2030, 4, 4, 8, 59, 59))
    );
    assert_timed_april_days(h, &series_id, 1..=3, 9, &first_part_until);

    // In a DST gap the split occurrence starts later than the series' start time, and
    // so does the first part's UNTIL: the last day is still the day before the split.
    if h.tz().iana_name() == Some("Europe/Rome") {
        let night = h.run_json(&[
            "add",
            "--calendar",
            h.calendar_id(),
            "--title",
            "Night",
            "--start",
            "2030-03-28T02:30",
            "--duration",
            "15m",
            "--repeat",
            "FREQ=DAILY;UNTIL=20300403",
        ]);
        let night_id = night["series_id"].as_str().expect("series_id");
        let march_occurrences = || -> Vec<Value> {
            h.run_json(&[
                "events",
                "--from",
                "2030-03-27",
                "--to",
                "2030-04-05",
                "--calendar",
                h.calendar_id(),
            ])
            .as_array()
            .expect("events array")
            .iter()
            .filter(|e| e["series_id"] == night_id)
            .cloned()
            .collect()
        };
        let gap_day = march_occurrences()
            .into_iter()
            .find(|e| {
                e["start"]
                    .as_str()
                    .is_some_and(|s| s.starts_with("2030-03-31"))
            })
            .expect("occurrence on the DST day");
        assert_eq!(gap_day["start"], h.fmt_local(2030, 3, 31, 3, 30, 0));
        let gap_id = gap_day["id"].as_str().expect("occurrence id");
        h.run_json(&["update", gap_id, "--span", "future", "--title", "Tail"]);
        let all_day = h.run_json(&["update", night_id, "--span", "all", "--all-day"]);
        assert_eq!(all_day["recurrence"], "FREQ=DAILY;UNTIL=20300330");
        let starts: Vec<Value> = march_occurrences()
            .iter()
            .map(|e| e["start"].clone())
            .collect();
        assert_eq!(
            starts,
            (28..=30)
                .map(|d| json!(h.fmt_local(2030, 3, d, 0, 0, 0)))
                .collect::<Vec<_>>()
        );
    }
}

fn update_span_all_changes_series(h: &Harness) {
    let standup = add_standup(h, h.calendar_id());
    let series_id = standup["series_id"].as_str().expect("series_id");
    let second_id = format!("{series_id}@{}", h.local_ts(2030, 1, 14, 9, 0, 0));

    let updated = h.run_json(&[
        "update",
        &second_id,
        "--span",
        "all",
        "--title",
        "All standup",
        "--start",
        "2030-01-14T10:00",
        "--duration",
        "30m",
    ]);
    assert_eq!(updated["series_id"], series_id);
    assert_eq!(updated["title"], "All standup");
    assert_eq!(updated["start"], h.fmt_local(2030, 1, 14, 10, 0, 0));
    assert_eq!(updated["end"], h.fmt_local(2030, 1, 14, 10, 30, 0));

    let all_events = h.run_json(&[
        "events",
        "--from",
        "2030-01-01",
        "--to",
        "2030-04-01",
        "--calendar",
        h.calendar_id(),
    ]);
    let standups: Vec<&Value> = all_events
        .as_array()
        .expect("events array")
        .iter()
        .filter(|e| e["series_id"] == series_id)
        .collect();
    assert_eq!(standups.len(), 10);
    assert_eq!(standups[0]["start"], h.fmt_local(2030, 1, 7, 10, 0, 0));
    assert_eq!(standups[0]["end"], h.fmt_local(2030, 1, 7, 10, 30, 0));
    assert_eq!(standups[1]["start"], h.fmt_local(2030, 1, 14, 10, 0, 0));
    assert!(standups.iter().all(|e| e["title"] == "All standup"));
}

fn delete_span_this_future_all(h: &Harness) {
    let standup = add_standup(h, h.calendar_id());
    let series_id = standup["series_id"].as_str().expect("series_id");

    let count_standups = || -> usize {
        let evts = h.run_json(&[
            "events",
            "--from",
            "2030-01-01",
            "--to",
            "2030-04-01",
            "--calendar",
            h.calendar_id(),
        ]);
        evts.as_array()
            .expect("array")
            .iter()
            .filter(|e| e["series_id"] == series_id)
            .count()
    };

    assert_eq!(count_standups(), 10);

    // Delete 5th occurrence with --span this -> 9 left.
    let fifth_id = format!("{series_id}@{}", h.local_ts(2030, 2, 4, 9, 0, 0));
    let del_one = h.run_json(&["delete", &fifth_id, "--span", "this"]);
    assert_eq!(
        del_one,
        json!({
            "deleted": fifth_id,
            "span": "this"
        })
    );
    assert_eq!(count_standups(), 9);

    // Delete future from the 3rd occurrence -> leaves 2 (Jan 7 and Jan 14).
    let third_id = format!("{series_id}@{}", h.local_ts(2030, 1, 21, 9, 0, 0));
    let del_future = h.run_json(&["delete", &third_id, "--span", "future"]);
    assert_eq!(
        del_future,
        json!({
            "deleted": third_id,
            "span": "future"
        })
    );
    assert_eq!(count_standups(), 2);

    // Delete 1st occurrence with --span this -> leaves 1 (Jan 14);
    // `get <bare series_id>` returns that first remaining occurrence.
    let first_id = format!("{series_id}@{}", h.local_ts(2030, 1, 7, 9, 0, 0));
    let second_id = format!("{series_id}@{}", h.local_ts(2030, 1, 14, 9, 0, 0));
    let del_first = h.run_json(&["delete", &first_id, "--span", "this"]);
    assert_eq!(
        del_first,
        json!({
            "deleted": first_id,
            "span": "this"
        })
    );
    assert_eq!(count_standups(), 1);

    let first_remaining = h.run_json(&["get", series_id]);
    assert_eq!(first_remaining["id"], second_id);
    assert_eq!(first_remaining["series_id"], series_id);
    assert_eq!(first_remaining["start"], h.fmt_local(2030, 1, 14, 9, 0, 0));

    // Delete all -> leaves 0, and `get <bare series_id>` exits 12.
    let del_all = h.run_json(&["delete", series_id, "--span", "all"]);
    assert_eq!(
        del_all,
        json!({
            "deleted": series_id,
            "span": "all"
        })
    );
    assert_eq!(count_standups(), 0);

    let after = h.run(&["get", series_id]);
    assert_eq!(after.status.code(), Some(12));
    assert_eq!(parse_stderr_error(&after)["error"]["code"], "not_found");
}

fn ambiguous_bare_series_id_exits_14(h: &Harness) {
    // Case 1: first occurrence deleted -> bare series id with --span this or --span future is
    // ambiguous (14), while --span all still works.
    let standup1 = add_standup(h, h.calendar_id());
    let series1 = standup1["series_id"].as_str().expect("series1");
    let first1 = format!("{series1}@{}", h.local_ts(2030, 1, 7, 9, 0, 0));
    let _ = h.run_json(&["delete", &first1, "--span", "this"]);

    for args in [
        vec!["update", series1, "--span", "this", "--title", "X"],
        vec!["delete", series1, "--span", "this"],
        vec!["update", series1, "--span", "future", "--title", "X"],
        vec!["delete", series1, "--span", "future"],
    ] {
        let out = h.run(&args);
        assert_eq!(
            out.status.code(),
            Some(14),
            "expected exit 14 for {args:?}, stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(parse_stderr_error(&out)["error"]["code"], "invalid_input");
    }

    let ok_all = h.run_json(&["update", series1, "--span", "all", "--title", "Renamed all"]);
    assert_eq!(ok_all["title"], "Renamed all");

    // Case 2: first occurrence detached via --span this -> bare series id with --span this exits 14.
    let standup2 = add_standup(h, h.calendar_id());
    let series2 = standup2["series_id"].as_str().expect("series2");
    let first2 = format!("{series2}@{}", h.local_ts(2030, 1, 7, 9, 0, 0));
    let _ = h.run_json(&[
        "update",
        &first2,
        "--span",
        "this",
        "--title",
        "Detached first",
    ]);

    let out_detached = h.run(&["update", series2, "--span", "this", "--title", "Y"]);
    assert_eq!(
        out_detached.status.code(),
        Some(14),
        "expected exit 14 for detached first occurrence, stderr: {}",
        String::from_utf8_lossy(&out_detached.stderr)
    );
    assert_eq!(
        parse_stderr_error(&out_detached)["error"]["code"],
        "invalid_input"
    );
}

fn unknown_id_write_exits_12(h: &Harness) {
    let standup = add_standup(h, h.calendar_id());
    let series_id = standup["series_id"].as_str().expect("series_id");
    let wrong_occ = format!("{series_id}@{}", h.local_ts(2030, 1, 14, 9, 30, 0));

    for args in [
        vec!["update", "nope", "--title", "X"],
        vec!["delete", "nope"],
        vec!["update", &wrong_occ, "--title", "X"],
        vec!["delete", &wrong_occ],
        vec![
            "add",
            "--calendar",
            "NoSuchCalendar",
            "--title",
            "X",
            "--start",
            "2030-02-01T12:00",
            "--duration",
            "1h",
        ],
    ] {
        let out = h.run(&args);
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

fn add_recurring_event_expands(h: &Harness) {
    let created = h.run_json(&[
        "add",
        "--calendar",
        h.calendar_id(),
        "--title",
        "Tuesday sync",
        "--start",
        "2030-02-05T09:00",
        "--duration",
        "30m",
        "--repeat",
        "FREQ=WEEKLY;BYDAY=TU;COUNT=3",
    ]);
    let series_id = created["series_id"].as_str().expect("series_id");
    assert_eq!(
        created["id"],
        format!("{series_id}@{}", h.local_ts(2030, 2, 5, 9, 0, 0))
    );
    assert_eq!(created["recurrence"], "FREQ=WEEKLY;BYDAY=TU;COUNT=3");

    let events = h.run_json(&[
        "events",
        "--from",
        "2030-02-01",
        "--to",
        "2030-03-01",
        "--calendar",
        h.calendar_id(),
    ]);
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
            h.fmt_local(2030, 2, 5, 9, 0, 0),
            h.fmt_local(2030, 2, 12, 9, 0, 0),
            h.fmt_local(2030, 2, 19, 9, 0, 0),
        ]
    );
}

fn add_repeat_expands_full_rrule_subset_and_dst(h: &Harness) {
    let list_series = |series_id: &str, from: &str, to: &str| -> Vec<Value> {
        let evts = h.run_json(&[
            "events",
            "--from",
            from,
            "--to",
            to,
            "--calendar",
            h.calendar_id(),
        ]);
        evts.as_array()
            .expect("array")
            .iter()
            .filter(|e| e["series_id"] == series_id)
            .cloned()
            .collect()
    };

    // 1. FREQ=DAILY;INTERVAL=2;COUNT=3
    let daily = h.run_json(&[
        "add",
        "--calendar",
        h.calendar_id(),
        "--title",
        "Every other day",
        "--start",
        "2030-03-01T10:00",
        "--duration",
        "1h",
        "--repeat",
        "FREQ=DAILY;INTERVAL=2;COUNT=3",
    ]);
    let daily_occs = list_series(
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
            h.fmt_local(2030, 3, 1, 10, 0, 0),
            h.fmt_local(2030, 3, 3, 10, 0, 0),
            h.fmt_local(2030, 3, 5, 10, 0, 0),
        ]
    );

    // 2a. FREQ=WEEKLY;BYDAY=TU;UNTIL=<YYYYMMDD> (inclusive boundary)
    let until_date = h.run_json(&[
        "add",
        "--calendar",
        h.calendar_id(),
        "--title",
        "Tuesday until date",
        "--start",
        "2030-04-02T09:00",
        "--duration",
        "30m",
        "--repeat",
        "FREQ=WEEKLY;BYDAY=TU;UNTIL=20300416",
    ]);
    // A date-only UNTIL on a timed event is stored as the end of that day in the
    // event's time zone and rendered as a UTC date-time, as RFC 5545 requires.
    assert_eq!(
        until_date["recurrence"],
        format!(
            "FREQ=WEEKLY;BYDAY=TU;UNTIL={}",
            utc_rrule_stamp(h.local_ts(2030, 4, 16, 23, 59, 59))
        )
    );
    let until_date_occs = list_series(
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
            h.fmt_local(2030, 4, 2, 9, 0, 0),
            h.fmt_local(2030, 4, 9, 9, 0, 0),
            h.fmt_local(2030, 4, 16, 9, 0, 0),
        ]
    );

    // 2b. FREQ=WEEKLY;BYDAY=TU;UNTIL=<YYYYMMDDTHHMMSSZ> (inclusive boundary)
    let until_utc_ts = h.local_ts(2030, 5, 21, 9, 0, 0);
    let until_utc_dt = TimeZone::UTC.to_datetime(until_utc_ts);
    let until_utc_rrule = format!(
        "FREQ=WEEKLY;BYDAY=TU;UNTIL={:04}{:02}{:02}T{:02}{:02}{:02}Z",
        until_utc_dt.year(),
        until_utc_dt.month(),
        until_utc_dt.day(),
        until_utc_dt.hour(),
        until_utc_dt.minute(),
        until_utc_dt.second(),
    );
    let until_utc = h.run_json(&[
        "add",
        "--calendar",
        h.calendar_id(),
        "--title",
        "Tuesday until utc",
        "--start",
        "2030-05-07T09:00",
        "--duration",
        "30m",
        "--repeat",
        &until_utc_rrule,
    ]);
    let until_utc_occs = list_series(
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
            h.fmt_local(2030, 5, 7, 9, 0, 0),
            h.fmt_local(2030, 5, 14, 9, 0, 0),
            h.fmt_local(2030, 5, 21, 9, 0, 0),
        ]
    );

    // 3. FREQ=MONTHLY;BYMONTHDAY=31 (RFC 5545 skips short months: Feb, Apr)
    let monthly = h.run_json(&[
        "add",
        "--calendar",
        h.calendar_id(),
        "--title",
        "Month-end 31st",
        "--start",
        "2030-01-31T10:00",
        "--duration",
        "1h",
        "--repeat",
        "FREQ=MONTHLY;BYMONTHDAY=31;COUNT=3",
    ]);
    let monthly_occs = list_series(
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
            h.fmt_local(2030, 1, 31, 10, 0, 0),
            h.fmt_local(2030, 3, 31, 10, 0, 0),
            h.fmt_local(2030, 5, 31, 10, 0, 0),
        ]
    );

    // 4. FREQ=MONTHLY;BYMONTHDAY=-1 (negative monthday: last day of each month)
    let neg_monthly = h.run_json(&[
        "add",
        "--calendar",
        h.calendar_id(),
        "--title",
        "Last day of month",
        "--start",
        "2030-01-31T11:00",
        "--duration",
        "30m",
        "--repeat",
        "FREQ=MONTHLY;BYMONTHDAY=-1;COUNT=2",
    ]);
    let neg_monthly_occs = list_series(
        neg_monthly["series_id"].as_str().expect("series_id"),
        "2030-01-01",
        "2030-04-01",
    );
    assert_eq!(
        neg_monthly_occs
            .iter()
            .map(|e| e["start"].as_str().expect("start"))
            .collect::<Vec<_>>(),
        vec![
            h.fmt_local(2030, 1, 31, 11, 0, 0),
            h.fmt_local(2030, 2, 28, 11, 0, 0),
        ]
    );

    // 5. FREQ=YEARLY
    let yearly = h.run_json(&[
        "add",
        "--calendar",
        h.calendar_id(),
        "--title",
        "Anniversary",
        "--start",
        "2030-06-15T18:00",
        "--duration",
        "2h",
        "--repeat",
        "FREQ=YEARLY;COUNT=3",
    ]);
    let yearly_occs = list_series(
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
            h.fmt_local(2030, 6, 15, 18, 0, 0),
            h.fmt_local(2031, 6, 15, 18, 0, 0),
            h.fmt_local(2032, 6, 15, 18, 0, 0),
        ]
    );

    // 6. Weekly series crossing Europe/Rome DST transition (Sunday 2030-03-31):
    // local time stays 09:00 while offset shifts +01:00 -> +02:00 and UTC id suffix shifts 08:00Z -> 07:00Z.
    let dst = h.run_json(&[
        "add",
        "--calendar",
        h.calendar_id(),
        "--title",
        "DST weekly",
        "--start",
        "2030-03-25T09:00",
        "--duration",
        "15m",
        "--repeat",
        "FREQ=WEEKLY;BYDAY=MO;COUNT=3",
    ]);
    let dst_series = dst["series_id"].as_str().expect("series_id");
    let dst_occs = list_series(dst_series, "2030-03-20", "2030-04-15");
    assert_eq!(
        dst_occs
            .iter()
            .map(|e| e["start"].as_str().expect("start"))
            .collect::<Vec<_>>(),
        vec![
            h.fmt_local(2030, 3, 25, 9, 0, 0),
            h.fmt_local(2030, 4, 1, 9, 0, 0),
            h.fmt_local(2030, 4, 8, 9, 0, 0),
        ]
    );
    assert_eq!(
        dst_occs
            .iter()
            .map(|e| e["id"].as_str().expect("id"))
            .collect::<Vec<_>>(),
        vec![
            format!("{dst_series}@{}", h.local_ts(2030, 3, 25, 9, 0, 0)),
            format!("{dst_series}@{}", h.local_ts(2030, 4, 1, 9, 0, 0)),
            format!("{dst_series}@{}", h.local_ts(2030, 4, 8, 9, 0, 0)),
        ]
    );
    if h.tz().iana_name() == Some("Europe/Rome") {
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
}

fn update_no_repeat_clears_recurrence(h: &Harness) {
    let standup = add_standup(h, h.calendar_id());
    let series_id = standup["series_id"].as_str().expect("series_id");

    // --no-repeat requires --span all; with this or future it exits 14.
    for span in ["this", "future"] {
        let bad = h.run(&["update", series_id, "--no-repeat", "--span", span]);
        assert_eq!(
            bad.status.code(),
            Some(14),
            "expected exit 14 for --no-repeat --span {span}, stderr: {}",
            String::from_utf8_lossy(&bad.stderr)
        );
        assert_eq!(parse_stderr_error(&bad)["error"]["code"], "invalid_input");
    }

    // --no-repeat + --repeat is a clap conflict (exit 2).
    let conflict = h.run(&[
        "update",
        series_id,
        "--no-repeat",
        "--repeat",
        "FREQ=DAILY;COUNT=2",
        "--span",
        "all",
    ]);
    assert_eq!(conflict.status.code(), Some(2));
    assert_eq!(parse_stderr_error(&conflict)["error"]["code"], "usage");

    // --no-repeat with --span all turns the series into a single event at the first occurrence.
    let single = h.run_json(&["update", series_id, "--no-repeat", "--span", "all"]);
    assert_eq!(single["id"], series_id);
    assert_eq!(single["series_id"], series_id);
    assert!(single["recurrence"].is_null());
    assert_eq!(single["start"], h.fmt_local(2030, 1, 7, 9, 0, 0));
    assert_eq!(single["end"], h.fmt_local(2030, 1, 7, 9, 15, 0));

    let events = h.run_json(&[
        "events",
        "--from",
        "2030-01-01",
        "--to",
        "2030-04-01",
        "--calendar",
        h.calendar_id(),
    ]);
    let standups: Vec<&Value> = events
        .as_array()
        .expect("array")
        .iter()
        .filter(|e| e["series_id"] == series_id)
        .collect();
    assert_eq!(standups.len(), 1);
    assert_eq!(standups[0]["id"], series_id);
    assert!(standups[0]["recurrence"].is_null());
}

seam2_test!(add_returns_created_event);
seam2_test!(add_all_day_event);
seam2_test!(write_to_read_only_calendar_exits_14);
seam2_test!(delete_returns_id_and_span);
seam2_test!(update_changes_only_passed_fields);
seam2_test!(update_span_this_changes_one_occurrence);
seam2_test!(update_span_future_changes_tail);
seam2_test!(update_span_future_on_open_ended_weekly_keeps_byday);
seam2_test!(update_span_all_changes_series);
seam2_test!(switching_all_day_keeps_until_rendering_in_step);
seam2_test!(future_split_of_all_day_series_keeps_last_day);
seam2_test!(future_split_to_timed_keeps_original_days);
seam2_test!(timed_to_all_day_switch_keeps_last_day_after_split);
seam2_test!(delete_span_this_future_all);
seam2_test!(ambiguous_bare_series_id_exits_14);
seam2_test!(unknown_id_write_exits_12);
seam2_test!(add_recurring_event_expands);
seam2_test!(add_repeat_expands_full_rrule_subset_and_dst);
seam2_test!(update_no_repeat_clears_recurrence);
