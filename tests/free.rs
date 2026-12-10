mod common;

use serde_json::{Value, json};

use common::{Daemon, parse_stderr_error, raw_request, run_calctl_env};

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
fn overlapping_and_back_to_back_events_merge() {
    let tz = "Europe/Rome";
    let daemon = Daemon::start_with_env(&[("TZ", tz)]);

    let slots = run_json(
        &[
            "free",
            "--from",
            "2030-01-16T08:00",
            "--to",
            "2030-01-16T18:00",
            "--duration",
            "30m",
        ],
        &daemon,
        tz,
    );

    assert_eq!(
        slots,
        json!([
            {
                "start": "2030-01-16T08:00:00+01:00",
                "end": "2030-01-16T09:00:00+01:00"
            },
            {
                "start": "2030-01-16T12:00:00+01:00",
                "end": "2030-01-16T18:00:00+01:00"
            }
        ])
    );

    // Events crossing the query boundaries are clipped to [from, to].
    let clipped = run_json(
        &[
            "free",
            "--from",
            "2030-01-16T09:15",
            "--to",
            "2030-01-16T11:45",
            "--duration",
            "15m",
        ],
        &daemon,
        tz,
    );
    assert_eq!(
        clipped,
        json!([
            {
                "start": "2030-01-16T11:00:00+01:00",
                "end": "2030-01-16T11:20:00+01:00"
            }
        ])
    );
}

#[test]
fn short_slots_omitted() {
    let tz = "Europe/Rome";
    let daemon = Daemon::start_with_env(&[("TZ", tz)]);

    // 11:00-11:20 is a 20m gap: included at 15m and 20m, omitted at 21m and 30m.
    let slots_15m = run_json(
        &[
            "free",
            "--from",
            "2030-01-16T08:00",
            "--to",
            "2030-01-16T18:00",
            "--duration",
            "15m",
        ],
        &daemon,
        tz,
    );
    assert_eq!(
        slots_15m,
        json!([
            {
                "start": "2030-01-16T08:00:00+01:00",
                "end": "2030-01-16T09:00:00+01:00"
            },
            {
                "start": "2030-01-16T11:00:00+01:00",
                "end": "2030-01-16T11:20:00+01:00"
            },
            {
                "start": "2030-01-16T12:00:00+01:00",
                "end": "2030-01-16T18:00:00+01:00"
            }
        ])
    );

    // Exact boundary: 20m gap meets --duration 20m.
    let slots_20m = run_json(
        &[
            "free",
            "--from",
            "2030-01-16T08:00",
            "--to",
            "2030-01-16T18:00",
            "--duration",
            "20m",
        ],
        &daemon,
        tz,
    );
    assert_eq!(slots_20m, slots_15m);

    // ISO-8601 duration (PT1H) keeps 08:00-09:00 and 12:00-18:00.
    let slots_iso = run_json(
        &[
            "free",
            "--from",
            "2030-01-16T08:00",
            "--to",
            "2030-01-16T18:00",
            "--duration",
            "PT1H",
        ],
        &daemon,
        tz,
    );
    assert_eq!(
        slots_iso,
        json!([
            {
                "start": "2030-01-16T08:00:00+01:00",
                "end": "2030-01-16T09:00:00+01:00"
            },
            {
                "start": "2030-01-16T12:00:00+01:00",
                "end": "2030-01-16T18:00:00+01:00"
            }
        ])
    );

    // Friendly compound duration (1h30m) omits the 1h slot too.
    let slots_90m = run_json(
        &[
            "free",
            "--from",
            "2030-01-16T08:00",
            "--to",
            "2030-01-16T18:00",
            "--duration",
            "1h30m",
        ],
        &daemon,
        tz,
    );
    assert_eq!(
        slots_90m,
        json!([
            {
                "start": "2030-01-16T12:00:00+01:00",
                "end": "2030-01-16T18:00:00+01:00"
            }
        ])
    );
}

#[test]
fn free_availability_does_not_block() {
    let tz = "Europe/Rome";
    let daemon = Daemon::start_with_env(&[("TZ", tz)]);

    // evt-free-e is 13:00-14:00 with availability "free", so 12:00-18:00 stays uninterrupted.
    let slots = run_json(
        &[
            "free",
            "--from",
            "2030-01-16T12:00",
            "--to",
            "2030-01-16T18:00",
            "--duration",
            "30m",
        ],
        &daemon,
        tz,
    );
    assert_eq!(
        slots,
        json!([
            {
                "start": "2030-01-16T12:00:00+01:00",
                "end": "2030-01-16T18:00:00+01:00"
            }
        ])
    );
}

#[test]
fn all_day_blocks_only_with_flag() {
    let tz = "Europe/Rome";
    let daemon = Daemon::start_with_env(&[("TZ", tz)]);

    // Without --all-day-blocks, evt-free-f (all-day busy on 2030-01-16) does not block.
    let without_flag = run_json(
        &[
            "free",
            "--from",
            "2030-01-16T08:00",
            "--to",
            "2030-01-16T18:00",
            "--duration",
            "30m",
        ],
        &daemon,
        tz,
    );
    assert_eq!(without_flag.as_array().expect("array").len(), 2);

    // With --all-day-blocks, evt-free-f blocks the entire day.
    let with_flag = run_json(
        &[
            "free",
            "--from",
            "2030-01-16T08:00",
            "--to",
            "2030-01-16T18:00",
            "--duration",
            "30m",
            "--all-day-blocks",
        ],
        &daemon,
        tz,
    );
    assert_eq!(with_flag, json!([]));
}

#[test]
fn calendar_filter_limits_busy_sources() {
    let tz = "Europe/Rome";
    let daemon = Daemon::start_with_env(&[("TZ", tz)]);

    // Only evt-free-b (09:30-10:30) is on Home; evt-free-a/c/d/f are on Work.
    let home_slots = run_json(
        &[
            "free",
            "--from",
            "2030-01-16T08:00",
            "--to",
            "2030-01-16T18:00",
            "--duration",
            "30m",
            "--calendar",
            "Home",
        ],
        &daemon,
        tz,
    );
    assert_eq!(
        home_slots,
        json!([
            {
                "start": "2030-01-16T08:00:00+01:00",
                "end": "2030-01-16T09:30:00+01:00"
            },
            {
                "start": "2030-01-16T10:30:00+01:00",
                "end": "2030-01-16T18:00:00+01:00"
            }
        ])
    );

    // Unknown calendar exits 12 (not_found).
    let bad_cal = run_calctl_env(
        &[
            "free",
            "--from",
            "2030-01-16T08:00",
            "--to",
            "2030-01-16T18:00",
            "--duration",
            "30m",
            "--calendar",
            "NoSuchCalendar",
        ],
        daemon.socket_dir(),
        &[("TZ", tz)],
    );
    assert_eq!(bad_cal.status.code(), Some(12));
    assert!(bad_cal.stdout.is_empty());
    let err = parse_stderr_error(&bad_cal);
    assert_eq!(err["error"]["code"], "not_found");
}

#[test]
fn free_invalid_input_exits_14() {
    let tz = "Europe/Rome";
    let daemon = Daemon::start_with_env(&[("TZ", tz)]);

    let cases: &[&[&str]] = &[
        &[
            "free",
            "--from",
            "2030-01-16T08:00",
            "--to",
            "2030-01-16T18:00",
            "--duration",
            "abc",
        ],
        &[
            "free",
            "--from",
            "2030-01-16T08:00",
            "--to",
            "2030-01-16T18:00",
            "--duration",
            "0m",
        ],
        &[
            "free",
            "--from",
            "2030-01-16T08:00",
            "--to",
            "2030-01-16T18:00",
            "--duration",
            "-30m",
        ],
        &[
            "free",
            "--from",
            "2030-01-16T18:00",
            "--to",
            "2030-01-16T18:00",
            "--duration",
            "30m",
        ],
        &[
            "free",
            "--from",
            "2030-01-16T18:00",
            "--to",
            "2030-01-16T08:00",
            "--duration",
            "30m",
        ],
        &[
            "free",
            "--from",
            "not-a-date",
            "--to",
            "2030-01-16T18:00",
            "--duration",
            "30m",
        ],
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

    // Missing required flags exit 2 via clap.
    for args in [
        &["free", "--to", "2030-01-16T18:00", "--duration", "30m"][..],
        &["free", "--from", "2030-01-16T08:00", "--duration", "30m"][..],
        &[
            "free",
            "--from",
            "2030-01-16T08:00",
            "--to",
            "2030-01-16T18:00",
        ][..],
    ] {
        let out = run_calctl_env(args, daemon.socket_dir(), &[("TZ", tz)]);
        assert_eq!(
            out.status.code(),
            Some(2),
            "expected exit 2 for {args:?}, stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let err = parse_stderr_error(&out);
        assert_eq!(err["error"]["code"], "usage");
    }

    // Daemon validates duration_seconds and range directly on read.sock.
    let read_sock = daemon.socket_dir().join("read.sock");
    for raw in [
        r#"{"v":1,"id":"f1","op":"free","params":{"from":"2030-01-16T07:00:00Z","to":"2030-01-16T17:00:00Z","duration_seconds":0}}"#,
        r#"{"v":1,"id":"f2","op":"free","params":{"from":"2030-01-16T17:00:00Z","to":"2030-01-16T07:00:00Z","duration_seconds":1800}}"#,
    ] {
        let resp = raw_request(&read_sock, raw).expect("daemon validation response");
        assert_eq!(resp["ok"], false);
        assert_eq!(resp["error"]["code"], "invalid_input");
    }
}

#[test]
fn free_human_prints_start_end_table() {
    let tz = "Europe/Rome";
    let daemon = Daemon::start_with_env(&[("TZ", tz)]);

    let out = run_calctl_env(
        &[
            "free",
            "--human",
            "--from",
            "2030-01-16T08:00",
            "--to",
            "2030-01-16T18:00",
            "--duration",
            "30m",
        ],
        daemon.socket_dir(),
        &[("TZ", tz)],
    );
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
        text.contains("2030-01-16T08:00:00+01:00"),
        "missing first slot start: {text}"
    );
    assert!(
        text.contains("2030-01-16T18:00:00+01:00"),
        "missing second slot end: {text}"
    );
}
