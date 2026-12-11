//! Seam-2 read integration tests (`events`, `get`, `free`, and harness cleanup).
//!
//! Each scenario runs against the in-memory daemon by default (`cargo test --locked --test seam2_reads`)
//! and against the installed, Calendar-granted macOS EventKit daemon when invoked with:
//!
//! ```text
//! cargo test --locked --test seam2_reads -- --ignored --test-threads=1
//! ```
//!
//! Every EventKit test creates its own temporary `calctl-test-*` calendar and deletes it on drop,
//! including when an assertion panics. The daemon puts it in a local ("On My Mac") source and
//! never falls back to a synced one: other devices on an iCloud account can miss the deletion
//! and keep the empty calendar. macOS hides the local source while iCloud calendars are on; then
//! the tests fail until `CALCTL_TEST_SOURCE=<source title>` (e.g. `iCloud`) names a source,
//! which opts in to syncing every test calendar. See the README, "EventKit integration tests".
//!
//! Seam-1 tests intentionally kept seam-1 only (not ported to seam 2):
//! - `invalid_dates`, `free_invalid_input`, `bad_span`, `unsupported_rrule`,
//!   `write_ops_rejected_on_read_socket`: rejected by CLI/core validation before the store.
//! - `free_availability`: EventKit has no setter for `availability = free` (verified manually).
//! - `writes_disabled`: toggling `writes` would mutate the user's real daemon config on the Mac.

mod common;

use std::collections::BTreeSet;
use std::panic::{AssertUnwindSafe, catch_unwind};

use jiff::{Span, Timestamp};
use serde_json::{Value, json};

use common::seam2::{Harness, sweep_leftover_test_calendars};
use common::{Daemon, parse_stderr_error, raw_request, run_calctl_env};

macro_rules! seam2_test {
    ($name:ident) => {
        paste_in_memory_and_eventkit!($name);
    };
}

macro_rules! paste_in_memory_and_eventkit {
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

fn seed_free_day(h: &Harness, primary_cal: &str, other_cal: &str) {
    // 09:00-10:00 (primary)
    h.run_json(&[
        "add",
        "--calendar",
        primary_cal,
        "--title",
        "Morning block",
        "--start",
        "2030-01-16T09:00",
        "--duration",
        "1h",
    ]);
    // 09:30-10:30 (other)
    h.run_json(&[
        "add",
        "--calendar",
        other_cal,
        "--title",
        "Personal overlap",
        "--start",
        "2030-01-16T09:30",
        "--duration",
        "1h",
    ]);
    // 10:30-11:00 (primary)
    h.run_json(&[
        "add",
        "--calendar",
        primary_cal,
        "--title",
        "Back-to-back sync",
        "--start",
        "2030-01-16T10:30",
        "--duration",
        "30m",
    ]);
    // 11:20-12:00 (primary)
    h.run_json(&[
        "add",
        "--calendar",
        primary_cal,
        "--title",
        "Late morning review",
        "--start",
        "2030-01-16T11:20",
        "--duration",
        "40m",
    ]);
    // All-day hold on 2030-01-16 (primary)
    h.run_json(&[
        "add",
        "--calendar",
        primary_cal,
        "--title",
        "All-day hold",
        "--start",
        "2030-01-16",
        "--all-day",
    ]);
}

fn test_calendars_use_local_source_unless_one_is_named(h: &Harness) {
    let (extra_id, _) = h.extra_calendar();
    let cals = h.run_json(&["calendars"]);
    let list = cals.as_array().expect("calendars must be a JSON array");
    for id in [h.calendar_id(), extra_id.as_str()] {
        let cal = list
            .iter()
            .find(|c| c["id"] == id)
            .unwrap_or_else(|| panic!("test calendar {id} missing from {cals}"));
        match h.source() {
            None => assert_eq!(cal["source_type"], "local", "{cal}"),
            Some(source) => assert_eq!(cal["source"], source, "{cal}"),
        }
    }
}

fn event_json_has_all_spec_fields(h: &Harness) {
    let dentist_created = add_dentist(h, h.calendar_id());
    let dentist_id = dentist_created["id"].as_str().expect("dentist id");

    let dentist = h.run_json(&["get", dentist_id]);
    let obj = dentist.as_object().expect("event must be a JSON object");
    let keys: BTreeSet<&str> = obj.keys().map(String::as_str).collect();
    assert_eq!(keys, expected_event_keys(), "unexpected keys: {dentist}");

    assert_eq!(obj["id"], dentist_id);
    assert_eq!(obj["series_id"], dentist_id);
    assert_eq!(obj["calendar_id"], h.calendar_id());
    assert_eq!(obj["calendar_title"], h.calendar_title());
    assert_eq!(obj["title"], "Dentist appointment");
    assert_eq!(obj["start"], h.fmt_local(2030, 1, 8, 14, 0, 0));
    assert_eq!(obj["end"], h.fmt_local(2030, 1, 8, 15, 0, 0));
    assert_eq!(obj["all_day"], false);
    assert_eq!(obj["timezone"], h.tz().iana_name().unwrap_or(""));
    assert_eq!(obj["location"], "Via Roma 1");
    assert_eq!(obj["notes"], "Bring X-rays");
    assert_eq!(obj["url"], "https://dentist.example.com");
    assert!(obj["recurrence"].is_null());
    assert_eq!(obj["alarms"], json!([]));
    assert_eq!(obj["attendees"], json!([]));
    assert!(obj["organizer"].is_null());
    assert_eq!(obj["availability"], "busy");

    // Verify all-day event shape and timezone == null.
    let offsite_created = add_offsite(h, h.calendar_id());
    let offsite_id = offsite_created["id"].as_str().expect("offsite id");
    let offsite = h.run_json(&["get", offsite_id]);
    let offsite_obj = offsite.as_object().expect("offsite must be JSON object");
    let offsite_keys: BTreeSet<&str> = offsite_obj.keys().map(String::as_str).collect();
    assert_eq!(offsite_keys, expected_event_keys());
    assert_eq!(offsite_obj["all_day"], true);
    assert!(offsite_obj["timezone"].is_null());
    assert_eq!(offsite_obj["start"], h.fmt_local(2030, 1, 10, 0, 0, 0));
    assert_eq!(offsite_obj["end"], h.fmt_local(2030, 1, 11, 0, 0, 0));

    // Verify recurring event fields: recurrence, alarms, attendees, organizer.
    let standup_created = add_standup(h, h.calendar_id());
    let standup_series = standup_created["series_id"]
        .as_str()
        .expect("standup series_id");
    let standup = h.run_json(&["get", standup_series]);
    let standup_obj = standup.as_object().expect("standup must be JSON object");
    let standup_keys: BTreeSet<&str> = standup_obj.keys().map(String::as_str).collect();
    assert_eq!(standup_keys, expected_event_keys());
    assert_eq!(standup_obj["recurrence"], "FREQ=WEEKLY;BYDAY=MO;COUNT=10");
    assert_eq!(standup_obj["alarms"], json!([10]));
    assert_eq!(standup_obj["attendees"], json!([]));
    assert!(standup_obj["organizer"].is_null());
}

fn weekly_recurring_event_expands_with_occurrence_ids(h: &Harness) {
    let created = add_standup(h, h.calendar_id());
    let series_id = created["series_id"].as_str().expect("series_id");

    let events = h.run_json(&[
        "events",
        "--from",
        "2030-01-06",
        "--to",
        "2030-01-22",
        "--calendar",
        h.calendar_id(),
    ]);
    let list = events.as_array().expect("events must be JSON array");
    let standups: Vec<&Value> = list
        .iter()
        .filter(|e| e["series_id"] == series_id)
        .collect();

    assert_eq!(standups.len(), 3, "expected 3 standups, got: {standups:?}");
    let expected_ids = vec![
        format!("{series_id}@{}", h.local_ts(2030, 1, 7, 9, 0, 0)),
        format!("{series_id}@{}", h.local_ts(2030, 1, 14, 9, 0, 0)),
        format!("{series_id}@{}", h.local_ts(2030, 1, 21, 9, 0, 0)),
    ];
    if h.tz().iana_name() == Some("Europe/Rome") {
        assert_eq!(
            expected_ids,
            vec![
                format!("{series_id}@2030-01-07T08:00:00Z"),
                format!("{series_id}@2030-01-14T08:00:00Z"),
                format!("{series_id}@2030-01-21T08:00:00Z"),
            ]
        );
    }
    let ids: Vec<String> = standups
        .iter()
        .map(|e| e["id"].as_str().expect("id string").to_string())
        .collect();
    assert_eq!(ids, expected_ids);

    for occ in standups {
        assert_eq!(occ["series_id"], series_id);
        assert_eq!(occ["title"], "Team standup");
        // AC2: every occurrence id from `events` round-trips identically through `get`.
        let id = occ["id"].as_str().expect("id");
        let fetched = h.run_json(&["get", id]);
        assert_eq!(&fetched, occ, "get {id} must match listed event");
    }
}

fn get_accepts_plain_and_occurrence_ids(h: &Harness) {
    let dentist_created = add_dentist(h, h.calendar_id());
    let dentist_id = dentist_created["id"].as_str().expect("dentist id");
    let standup_created = add_standup(h, h.calendar_id());
    let series_id = standup_created["series_id"]
        .as_str()
        .expect("standup series_id");

    let dentist = h.run_json(&["get", dentist_id]);
    assert_eq!(dentist["id"], dentist_id);
    assert_eq!(dentist["series_id"], dentist_id);

    let occ1_id = format!("{series_id}@{}", h.local_ts(2030, 1, 7, 9, 0, 0));
    let occ2_id = format!("{series_id}@{}", h.local_ts(2030, 1, 14, 9, 0, 0));

    let second = h.run_json(&["get", &occ2_id]);
    assert_eq!(second["id"], occ2_id);
    assert_eq!(second["series_id"], series_id);
    assert_eq!(second["start"], h.fmt_local(2030, 1, 14, 9, 0, 0));
    assert_eq!(second["end"], h.fmt_local(2030, 1, 14, 9, 15, 0));

    let first = h.run_json(&["get", series_id]);
    assert_eq!(first["id"], occ1_id);
    assert_eq!(first["series_id"], series_id);
    assert_eq!(first["start"], h.fmt_local(2030, 1, 7, 9, 0, 0));
}

fn get_unknown_id_exits_12(h: &Harness) {
    let dentist_created = add_dentist(h, h.calendar_id());
    let dentist_id = dentist_created["id"].as_str().expect("dentist id");
    let standup_created = add_standup(h, h.calendar_id());
    let series_id = standup_created["series_id"]
        .as_str()
        .expect("standup series_id");

    let wrong_time = format!("{series_id}@{}", h.local_ts(2030, 1, 14, 9, 30, 0));
    let non_recurring_occ = format!("{dentist_id}@{}", h.local_ts(2030, 1, 8, 14, 0, 0));

    for bad_id in ["nope", wrong_time.as_str(), non_recurring_occ.as_str()] {
        let out = h.run(&["get", bad_id]);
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

fn get_malformed_occurrence_id_exits_14(h: &Harness) {
    let standup_created = add_standup(h, h.calendar_id());
    let series_id = standup_created["series_id"]
        .as_str()
        .expect("standup series_id");

    let bad_non_ts = format!("{series_id}@not-a-timestamp");
    let bad_date_only = format!("{series_id}@2030-01-14");
    let bad_empty_suffix = format!("{series_id}@");

    for bad_id in [
        bad_non_ts.as_str(),
        bad_date_only.as_str(),
        bad_empty_suffix.as_str(),
        "@2030-01-14T08:00:00Z",
    ] {
        let out = h.run(&["get", bad_id]);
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

fn offsetless_and_explicit_offset_times(h: &Harness) {
    // Create dentist at 2030-01-08 13:00-14:00 UTC (== 14:00-15:00 +01:00 == 08:00-09:00 -05:00).
    let created = h.run_json(&[
        "add",
        "--calendar",
        h.calendar_id(),
        "--title",
        "Dentist appointment",
        "--start",
        "2030-01-08T13:00:00Z",
        "--end",
        "2030-01-08T14:00:00Z",
    ]);
    let dentist_id = created["id"].as_str().expect("dentist id");
    let start_ts: Timestamp = "2030-01-08T13:00:00Z".parse().unwrap();
    let end_ts: Timestamp = "2030-01-08T14:00:00Z".parse().unwrap();

    // Explicit -05:00 offset overrides process TZ on input, while output renders in daemon TZ.
    let explicit = h.run_json(&[
        "events",
        "--from",
        "2030-01-08T08:00-05:00",
        "--to",
        "2030-01-08T09:30-05:00",
        "--calendar",
        h.calendar_id(),
    ]);
    let explicit_list = explicit.as_array().expect("explicit offset array");
    assert_eq!(explicit_list.len(), 1);
    assert_eq!(explicit_list[0]["id"], dentist_id);
    assert_eq!(explicit_list[0]["start"], h.fmt(start_ts));
    assert_eq!(explicit_list[0]["end"], h.fmt(end_ts));

    // Offsetless input resolves in the daemon/process TZ.
    let local_start = h.tz().to_datetime(start_ts);
    let local_from = format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}",
        local_start.year(),
        local_start.month(),
        local_start.day(),
        local_start.hour(),
        local_start.minute()
    );
    let local_end = h.tz().to_datetime(
        end_ts
            .checked_add(jiff::SignedDuration::from_mins(30))
            .unwrap(),
    );
    let local_to = format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}",
        local_end.year(),
        local_end.month(),
        local_end.day(),
        local_end.hour(),
        local_end.minute()
    );
    let offsetless = h.run_json(&[
        "events",
        "--from",
        &local_from,
        "--to",
        &local_to,
        "--calendar",
        h.calendar_id(),
    ]);
    let offsetless_list = offsetless.as_array().expect("offsetless array");
    assert_eq!(offsetless_list.len(), 1);
    assert_eq!(offsetless_list[0]["id"], dentist_id);
    assert_eq!(offsetless_list[0]["start"], h.fmt(start_ts));

    // A disjoint offsetless window misses it.
    let miss_start = h.tz().to_datetime(
        start_ts
            .checked_sub(jiff::SignedDuration::from_hours(4))
            .unwrap(),
    );
    let miss_end = h.tz().to_datetime(
        start_ts
            .checked_sub(jiff::SignedDuration::from_hours(2))
            .unwrap(),
    );
    let miss_from = format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}",
        miss_start.year(),
        miss_start.month(),
        miss_start.day(),
        miss_start.hour(),
        miss_start.minute()
    );
    let miss_to = format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}",
        miss_end.year(),
        miss_end.month(),
        miss_end.day(),
        miss_end.hour(),
        miss_end.minute()
    );
    let missed = h.run_json(&[
        "events",
        "--from",
        &miss_from,
        "--to",
        &miss_to,
        "--calendar",
        h.calendar_id(),
    ]);
    assert_eq!(missed, json!([]));
}

fn check_default_range_once(h: &Harness, cal_id: &str) -> bool {
    let today = h.today();
    let soon = today.checked_add(Span::new().days(3)).unwrap();
    let later = today.checked_add(Span::new().days(10)).unwrap();

    let today_start = format!("{today}T12:00");
    let soon_start = format!("{soon}T12:00");
    let later_start = format!("{later}T12:00");

    let e_today = h.run_json(&[
        "add",
        "--calendar",
        cal_id,
        "--title",
        "Today check-in",
        "--start",
        &today_start,
        "--duration",
        "30m",
    ]);
    let e_soon = h.run_json(&[
        "add",
        "--calendar",
        cal_id,
        "--title",
        "Soon",
        "--start",
        &soon_start,
        "--duration",
        "30m",
    ]);
    let e_later = h.run_json(&[
        "add",
        "--calendar",
        cal_id,
        "--title",
        "Later",
        "--start",
        &later_start,
        "--duration",
        "30m",
    ]);
    let e_dentist = add_dentist(h, cal_id);
    let e_offsite = add_offsite(h, cal_id);
    let e_standup = add_standup(h, cal_id);

    let events = h.run_json(&["events", "--calendar", cal_id]);
    let ids: BTreeSet<&str> = events
        .as_array()
        .expect("events array")
        .iter()
        .map(|e| e["id"].as_str().expect("id"))
        .collect();

    let id_today = e_today["id"].as_str().unwrap();
    let id_soon = e_soon["id"].as_str().unwrap();
    let id_later = e_later["id"].as_str().unwrap();
    let id_dentist = e_dentist["id"].as_str().unwrap();
    let id_offsite = e_offsite["id"].as_str().unwrap();
    let standup_series = e_standup["series_id"].as_str().unwrap();

    ids.contains(id_today)
        && ids.contains(id_soon)
        && !ids.contains(id_later)
        && !ids.contains(id_dentist)
        && !ids.contains(id_offsite)
        && !ids.iter().any(|id| id.starts_with(standup_series))
}

fn default_range_is_today_through_7_days(h: &Harness) {
    if check_default_range_once(h, h.calendar_id()) {
        return;
    }
    // Midnight rollover retry using a fresh calendar.
    let (retry_cal, _) = h.extra_calendar();
    assert!(
        check_default_range_once(h, &retry_cal),
        "default_range assertion failed even after midnight-rollover retry"
    );
}

fn check_relative_shortcuts_once(h: &Harness, cal_id: &str) -> bool {
    let today = h.today();
    let soon = today.checked_add(Span::new().days(3)).unwrap();
    let later = today.checked_add(Span::new().days(10)).unwrap();

    let today_start = format!("{today}T12:00");
    let soon_start = format!("{soon}T12:00");
    let later_start = format!("{later}T12:00");

    let e_today = h.run_json(&[
        "add",
        "--calendar",
        cal_id,
        "--title",
        "Today check-in",
        "--start",
        &today_start,
        "--duration",
        "30m",
    ]);
    let e_soon = h.run_json(&[
        "add",
        "--calendar",
        cal_id,
        "--title",
        "Soon",
        "--start",
        &soon_start,
        "--duration",
        "30m",
    ]);
    let e_later = h.run_json(&[
        "add",
        "--calendar",
        cal_id,
        "--title",
        "Later",
        "--start",
        &later_start,
        "--duration",
        "30m",
    ]);

    let from_tomorrow = h.run_json(&["events", "--from", "tomorrow", "--calendar", cal_id]);
    let tomorrow_ids: BTreeSet<&str> = from_tomorrow
        .as_array()
        .expect("tomorrow events array")
        .iter()
        .map(|e| e["id"].as_str().expect("id"))
        .collect();

    let later_window = h.run_json(&[
        "events",
        "--from",
        "+9d",
        "--to",
        "+10d",
        "--calendar",
        cal_id,
    ]);
    let later_ids: BTreeSet<&str> = later_window
        .as_array()
        .expect("later events array")
        .iter()
        .map(|e| e["id"].as_str().expect("id"))
        .collect();

    let id_today = e_today["id"].as_str().unwrap();
    let id_soon = e_soon["id"].as_str().unwrap();
    let id_later = e_later["id"].as_str().unwrap();

    !tomorrow_ids.contains(id_today)
        && tomorrow_ids.contains(id_soon)
        && !tomorrow_ids.contains(id_later)
        && later_ids.contains(id_later)
        && !later_ids.contains(id_today)
        && !later_ids.contains(id_soon)
}

fn relative_shortcuts_resolve(h: &Harness) {
    if check_relative_shortcuts_once(h, h.calendar_id()) {
        return;
    }
    let (retry_cal, _) = h.extra_calendar();
    assert!(
        check_relative_shortcuts_once(h, &retry_cal),
        "relative_shortcuts assertion failed even after midnight-rollover retry"
    );
}

fn calendar_filter_by_id_and_title(h: &Harness) {
    let (second_id, second_title) = h.extra_calendar();
    let dentist = add_dentist(h, h.calendar_id());
    let dentist_id = dentist["id"].as_str().expect("dentist id");
    let standup = add_standup(h, &second_id);
    let standup_series = standup["series_id"].as_str().expect("standup series_id");

    // Filter by second calendar's title and primary calendar's id.
    let both = h.run_json(&[
        "events",
        "--from",
        "2030-01-06",
        "--to",
        "2030-01-22",
        "--calendar",
        &second_title,
        "--calendar",
        h.calendar_id(),
    ]);
    let both_list = both.as_array().expect("both calendars array");
    assert!(both_list.iter().all(|e| {
        let cid = e["calendar_id"].as_str().unwrap_or("");
        cid == second_id || cid == h.calendar_id()
    }));
    assert!(both_list.iter().any(|e| e["series_id"] == standup_series));
    assert!(both_list.iter().any(|e| e["id"] == dentist_id));

    // Filter by primary calendar title in different case (case-insensitive title match).
    let primary_upper = h.calendar_title().to_uppercase();
    let primary_only = h.run_json(&[
        "events",
        "--from",
        "2030-01-06",
        "--to",
        "2030-01-22",
        "--calendar",
        &primary_upper,
    ]);
    let primary_list = primary_only.as_array().expect("primary calendar array");
    assert!(
        primary_list
            .iter()
            .all(|e| e["calendar_id"] == h.calendar_id())
    );
    assert!(primary_list.iter().any(|e| e["id"] == dentist_id));
    assert!(
        !primary_list
            .iter()
            .any(|e| e["series_id"] == standup_series)
    );

    // Unknown calendar title exits 12.
    let bad = h.run(&[
        "events",
        "--from",
        "2030-01-06",
        "--to",
        "2030-01-22",
        "--calendar",
        "NoSuchCalendar",
    ]);
    assert_eq!(bad.status.code(), Some(12));
    assert!(bad.stdout.is_empty());
    let err = parse_stderr_error(&bad);
    assert_eq!(err["error"]["code"], "not_found");
}

fn search_is_case_insensitive_over_title_location_notes(h: &Harness) {
    let dentist = add_dentist(h, h.calendar_id());
    let dentist_id = dentist["id"].as_str().expect("dentist id");
    add_standup(h, h.calendar_id());

    for query in ["DENTIST", "via roma", "x-rays"] {
        let res = h.run_json(&[
            "events",
            "--from",
            "2030-01-06",
            "--to",
            "2030-01-22",
            "--calendar",
            h.calendar_id(),
            "--search",
            query,
        ]);
        let list = res.as_array().expect("search result array");
        assert_eq!(list.len(), 1, "expected 1 hit for {query:?}, got: {list:?}");
        assert_eq!(list[0]["id"], dentist_id);
    }

    let standup_loc = h.run_json(&[
        "events",
        "--from",
        "2030-01-06",
        "--to",
        "2030-01-22",
        "--calendar",
        h.calendar_id(),
        "--search",
        "room 4",
    ]);
    assert_eq!(standup_loc.as_array().expect("array").len(), 3);

    let none = h.run_json(&[
        "events",
        "--from",
        "2030-01-06",
        "--to",
        "2030-01-22",
        "--calendar",
        h.calendar_id(),
        "--search",
        "does-not-exist-anywhere",
    ]);
    assert_eq!(none, json!([]));
}

fn limit_truncates_sorted_results(h: &Harness) {
    add_standup(h, h.calendar_id());
    add_dentist(h, h.calendar_id());
    add_offsite(h, h.calendar_id());

    let full = h.run_json(&[
        "events",
        "--from",
        "2030-01-06",
        "--to",
        "2030-01-22",
        "--calendar",
        h.calendar_id(),
    ]);
    let full_list = full.as_array().expect("full events array");
    assert!(
        full_list.len() >= 3,
        "expected at least 3 events in range, got {}",
        full_list.len()
    );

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

    let limited = h.run_json(&[
        "events",
        "--from",
        "2030-01-06",
        "--to",
        "2030-01-22",
        "--calendar",
        h.calendar_id(),
        "--limit",
        "2",
    ]);
    let limited_list = limited.as_array().expect("limited events array");
    assert_eq!(limited_list.len(), 2);
    assert_eq!(limited_list[0], full_list[0]);
    assert_eq!(limited_list[1], full_list[1]);
}

fn events_human_prints_table(h: &Harness) {
    add_standup(h, h.calendar_id());
    add_dentist(h, h.calendar_id());

    // calendars --human (and global position --human calendars).
    for args in [vec!["calendars", "--human"], vec!["--human", "calendars"]] {
        let out = h.run(&args);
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
        assert!(
            text.contains(h.calendar_title()),
            "missing harness calendar row {}: {text}",
            h.calendar_title()
        );
    }

    // events --human.
    let out = h.run(&[
        "events",
        "--human",
        "--from",
        "2030-01-06",
        "--to",
        "2030-01-22",
        "--calendar",
        h.calendar_id(),
    ]);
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
    let err_out = h.run(&["get", "nope", "--human"]);
    assert_eq!(err_out.status.code(), Some(12));
    assert!(err_out.stdout.is_empty());
    let err = parse_stderr_error(&err_out);
    assert_eq!(err["error"]["code"], "not_found");
}

fn free_overlapping_and_back_to_back_events_merge(h: &Harness) {
    let (other_id, _) = h.extra_calendar();
    seed_free_day(h, h.calendar_id(), &other_id);

    let slots = h.run_json(&[
        "free",
        "--from",
        "2030-01-16T08:00",
        "--to",
        "2030-01-16T18:00",
        "--duration",
        "30m",
        "--calendar",
        h.calendar_id(),
        "--calendar",
        &other_id,
    ]);
    assert_eq!(
        slots,
        json!([
            {
                "start": h.fmt_local(2030, 1, 16, 8, 0, 0),
                "end": h.fmt_local(2030, 1, 16, 9, 0, 0),
            },
            {
                "start": h.fmt_local(2030, 1, 16, 12, 0, 0),
                "end": h.fmt_local(2030, 1, 16, 18, 0, 0),
            }
        ])
    );

    // Events crossing the query boundaries are clipped to [from, to].
    let clipped = h.run_json(&[
        "free",
        "--from",
        "2030-01-16T09:15",
        "--to",
        "2030-01-16T11:45",
        "--duration",
        "15m",
        "--calendar",
        h.calendar_id(),
        "--calendar",
        &other_id,
    ]);
    assert_eq!(
        clipped,
        json!([
            {
                "start": h.fmt_local(2030, 1, 16, 11, 0, 0),
                "end": h.fmt_local(2030, 1, 16, 11, 20, 0),
            }
        ])
    );
}

fn free_short_slots_omitted(h: &Harness) {
    let (other_id, _) = h.extra_calendar();
    seed_free_day(h, h.calendar_id(), &other_id);

    let slots_15m = h.run_json(&[
        "free",
        "--from",
        "2030-01-16T08:00",
        "--to",
        "2030-01-16T18:00",
        "--duration",
        "15m",
        "--calendar",
        h.calendar_id(),
        "--calendar",
        &other_id,
    ]);
    assert_eq!(
        slots_15m,
        json!([
            {
                "start": h.fmt_local(2030, 1, 16, 8, 0, 0),
                "end": h.fmt_local(2030, 1, 16, 9, 0, 0),
            },
            {
                "start": h.fmt_local(2030, 1, 16, 11, 0, 0),
                "end": h.fmt_local(2030, 1, 16, 11, 20, 0),
            },
            {
                "start": h.fmt_local(2030, 1, 16, 12, 0, 0),
                "end": h.fmt_local(2030, 1, 16, 18, 0, 0),
            }
        ])
    );

    let slots_20m = h.run_json(&[
        "free",
        "--from",
        "2030-01-16T08:00",
        "--to",
        "2030-01-16T18:00",
        "--duration",
        "20m",
        "--calendar",
        h.calendar_id(),
        "--calendar",
        &other_id,
    ]);
    assert_eq!(slots_20m, slots_15m);

    let slots_iso = h.run_json(&[
        "free",
        "--from",
        "2030-01-16T08:00",
        "--to",
        "2030-01-16T18:00",
        "--duration",
        "PT1H",
        "--calendar",
        h.calendar_id(),
        "--calendar",
        &other_id,
    ]);
    assert_eq!(
        slots_iso,
        json!([
            {
                "start": h.fmt_local(2030, 1, 16, 8, 0, 0),
                "end": h.fmt_local(2030, 1, 16, 9, 0, 0),
            },
            {
                "start": h.fmt_local(2030, 1, 16, 12, 0, 0),
                "end": h.fmt_local(2030, 1, 16, 18, 0, 0),
            }
        ])
    );

    let slots_90m = h.run_json(&[
        "free",
        "--from",
        "2030-01-16T08:00",
        "--to",
        "2030-01-16T18:00",
        "--duration",
        "1h30m",
        "--calendar",
        h.calendar_id(),
        "--calendar",
        &other_id,
    ]);
    assert_eq!(
        slots_90m,
        json!([
            {
                "start": h.fmt_local(2030, 1, 16, 12, 0, 0),
                "end": h.fmt_local(2030, 1, 16, 18, 0, 0),
            }
        ])
    );
}

fn free_all_day_blocks_only_with_flag(h: &Harness) {
    let (other_id, _) = h.extra_calendar();
    seed_free_day(h, h.calendar_id(), &other_id);

    let without_flag = h.run_json(&[
        "free",
        "--from",
        "2030-01-16T08:00",
        "--to",
        "2030-01-16T18:00",
        "--duration",
        "30m",
        "--calendar",
        h.calendar_id(),
        "--calendar",
        &other_id,
    ]);
    assert_eq!(without_flag.as_array().expect("array").len(), 2);

    let with_flag = h.run_json(&[
        "free",
        "--from",
        "2030-01-16T08:00",
        "--to",
        "2030-01-16T18:00",
        "--duration",
        "30m",
        "--calendar",
        h.calendar_id(),
        "--calendar",
        &other_id,
        "--all-day-blocks",
    ]);
    assert_eq!(with_flag, json!([]));
}

fn free_calendar_filter_limits_busy_sources(h: &Harness) {
    let (other_id, other_title) = h.extra_calendar();
    seed_free_day(h, h.calendar_id(), &other_id);

    // Only Personal overlap (09:30-10:30) is on other_cal.
    let other_slots = h.run_json(&[
        "free",
        "--from",
        "2030-01-16T08:00",
        "--to",
        "2030-01-16T18:00",
        "--duration",
        "30m",
        "--calendar",
        &other_title,
    ]);
    assert_eq!(
        other_slots,
        json!([
            {
                "start": h.fmt_local(2030, 1, 16, 8, 0, 0),
                "end": h.fmt_local(2030, 1, 16, 9, 30, 0),
            },
            {
                "start": h.fmt_local(2030, 1, 16, 10, 30, 0),
                "end": h.fmt_local(2030, 1, 16, 18, 0, 0),
            }
        ])
    );

    let bad_cal = h.run(&[
        "free",
        "--from",
        "2030-01-16T08:00",
        "--to",
        "2030-01-16T18:00",
        "--duration",
        "30m",
        "--calendar",
        "NoSuchCalendar",
    ]);
    assert_eq!(bad_cal.status.code(), Some(12));
    assert!(bad_cal.stdout.is_empty());
    let err = parse_stderr_error(&bad_cal);
    assert_eq!(err["error"]["code"], "not_found");
}

fn free_human_prints_start_end_table(h: &Harness) {
    let (other_id, _) = h.extra_calendar();
    seed_free_day(h, h.calendar_id(), &other_id);

    let out = h.run(&[
        "free",
        "--human",
        "--from",
        "2030-01-16T08:00",
        "--to",
        "2030-01-16T18:00",
        "--duration",
        "30m",
        "--calendar",
        h.calendar_id(),
        "--calendar",
        &other_id,
    ]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.stderr.is_empty());
    assert!(
        serde_json::from_slice::<Value>(&out.stdout).is_err(),
        "human output must not be JSON"
    );
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("START"), "missing START header: {text}");
    assert!(text.contains("END"), "missing END header: {text}");
    assert!(
        text.contains(&h.fmt_local(2030, 1, 16, 8, 0, 0)),
        "missing first slot start: {text}"
    );
    assert!(
        text.contains(&h.fmt_local(2030, 1, 16, 18, 0, 0)),
        "missing second slot end: {text}"
    );
}

seam2_test!(test_calendars_use_local_source_unless_one_is_named);
seam2_test!(event_json_has_all_spec_fields);
seam2_test!(weekly_recurring_event_expands_with_occurrence_ids);
seam2_test!(get_accepts_plain_and_occurrence_ids);
seam2_test!(get_unknown_id_exits_12);
seam2_test!(get_malformed_occurrence_id_exits_14);
seam2_test!(offsetless_and_explicit_offset_times);
seam2_test!(default_range_is_today_through_7_days);
seam2_test!(relative_shortcuts_resolve);
seam2_test!(calendar_filter_by_id_and_title);
seam2_test!(search_is_case_insensitive_over_title_location_notes);
seam2_test!(limit_truncates_sorted_results);
seam2_test!(events_human_prints_table);
seam2_test!(free_overlapping_and_back_to_back_events_merge);
seam2_test!(free_short_slots_omitted);
seam2_test!(free_all_day_blocks_only_with_flag);
seam2_test!(free_calendar_filter_limits_busy_sources);
seam2_test!(free_human_prints_start_end_table);

#[test]
fn harness_deletes_calendar_on_panic() {
    let daemon = Daemon::start_with_env(&[("TZ", "Europe/Rome")]);
    let mut created_title = String::new();
    let mut extra_title = String::new();

    let result = catch_unwind(AssertUnwindSafe(|| {
        let h = Harness::in_memory_at(daemon.socket_dir());
        created_title = h.calendar_title().to_string();
        let (_, extra) = h.extra_calendar();
        extra_title = extra;
        panic!("intentional test failure to verify Drop cleanup");
    }));
    assert!(result.is_err(), "closure must panic");
    assert!(created_title.starts_with("calctl-test-"));
    assert!(extra_title.starts_with("calctl-test-"));

    let out = run_calctl_env(
        &["calendars"],
        daemon.socket_dir(),
        &[("TZ", "Europe/Rome")],
    );
    assert_eq!(out.status.code(), Some(0));
    let cals: Value = serde_json::from_slice(&out.stdout).expect("calendars JSON");
    let titles: Vec<&str> = cals
        .as_array()
        .expect("calendars array")
        .iter()
        .filter_map(|c| c["title"].as_str())
        .collect();
    assert!(
        !titles.contains(&created_title.as_str()),
        "primary test calendar {created_title} leaked after panic: {titles:?}"
    );
    assert!(
        !titles.contains(&extra_title.as_str()),
        "extra test calendar {extra_title} leaked after panic: {titles:?}"
    );
}

#[cfg(target_os = "macos")]
#[test]
#[ignore = "needs the installed, Calendar-granted daemon"]
fn harness_deletes_calendar_on_panic_eventkit() {
    let mut created_title = String::new();
    let mut extra_title = String::new();

    let result = catch_unwind(AssertUnwindSafe(|| {
        let h = Harness::eventkit();
        created_title = h.calendar_title().to_string();
        let (_, extra) = h.extra_calendar();
        extra_title = extra;
        panic!("intentional test failure to verify Drop cleanup");
    }));
    assert!(result.is_err(), "closure must panic");
    assert!(created_title.starts_with("calctl-test-"));
    assert!(extra_title.starts_with("calctl-test-"));

    // Verify with a fresh check that neither leaked calendar remains.
    let checker = Harness::eventkit();
    let cals = checker.run_json(&["calendars"]);
    let titles: Vec<&str> = cals
        .as_array()
        .expect("calendars array")
        .iter()
        .filter_map(|c| c["title"].as_str())
        .collect();
    assert!(
        !titles.contains(&created_title.as_str()),
        "primary test calendar {created_title} leaked after panic: {titles:?}"
    );
    assert!(
        !titles.contains(&extra_title.as_str()),
        "extra test calendar {extra_title} leaked after panic: {titles:?}"
    );
}

#[test]
fn harness_sweep_deletes_only_test_calendars() {
    let daemon = Daemon::start_with_env(&[("TZ", "Europe/Rome")]);
    let write_sock = daemon.socket_dir().join("write.sock");
    let created = raw_request(
        &write_sock,
        r#"{"v":1,"id":"s1","op":"test_calendar_create","params":{"title":"calctl-test-stale-leftover"}}"#,
    )
    .expect("create stale calendar");
    assert_eq!(created["ok"], true);

    sweep_leftover_test_calendars(daemon.socket_dir());

    let out = run_calctl_env(
        &["calendars"],
        daemon.socket_dir(),
        &[("TZ", "Europe/Rome")],
    );
    assert_eq!(out.status.code(), Some(0));
    let cals: Value = serde_json::from_slice(&out.stdout).expect("calendars JSON");
    let titles: Vec<&str> = cals
        .as_array()
        .expect("calendars array")
        .iter()
        .filter_map(|c| c["title"].as_str())
        .collect();
    assert!(
        !titles.iter().any(|t| t.starts_with("calctl-test-")),
        "expected leftover test calendar to be swept: {titles:?}"
    );
    assert!(
        titles.contains(&"Home") && titles.contains(&"Work"),
        "non-test calendars must remain intact: {titles:?}"
    );
}
