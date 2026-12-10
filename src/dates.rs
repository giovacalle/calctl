use std::str::FromStr;

use jiff::civil::{Date, DateTime};
use jiff::fmt::temporal::DateTimePrinter;
use jiff::tz::TimeZone;
use jiff::{SignedDuration, Span, Timestamp};

/// Returns the process timezone, honouring `TZ`.
pub fn process_timezone() -> TimeZone {
    TimeZone::system()
}

/// Returns today's civil date in `tz`.
pub fn today_in(tz: &TimeZone) -> Date {
    tz.to_datetime(Timestamp::now()).date()
}

/// Formats `ts` as ISO-8601 with the offset of `tz` at that instant (e.g. `2030-01-08T14:00:00+01:00`).
pub fn format_timestamp_in_tz(ts: Timestamp, tz: &TimeZone) -> String {
    let offset = tz.to_offset(ts);
    let mut buf = String::new();
    DateTimePrinter::new()
        .print_timestamp_with_offset(&ts, offset, &mut buf)
        .expect("writing into String cannot fail");
    buf
}

/// Converts a civil date's local midnight in `tz` to a `Timestamp`.
pub fn date_midnight_in_tz(date: Date, tz: &TimeZone) -> Result<Timestamp, String> {
    tz.to_timestamp(date.at(0, 0, 0, 0))
        .map_err(|e| format!("cannot resolve date {date} in timezone: {e}"))
}

fn date_to_bound(date: Date, tz: &TimeZone, is_end: bool) -> Result<Timestamp, String> {
    let bound_date = if is_end {
        date.tomorrow()
            .map_err(|e| format!("date overflow after {date}: {e}"))?
    } else {
        date
    };
    date_midnight_in_tz(bound_date, tz)
}

fn is_yyyy_mm_dd(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 10
        && b[0..4].iter().all(u8::is_ascii_digit)
        && b[4] == b'-'
        && b[5..7].iter().all(u8::is_ascii_digit)
        && b[7] == b'-'
        && b[8..10].iter().all(u8::is_ascii_digit)
}

fn has_time_offset(time_part: &str) -> bool {
    time_part.ends_with('Z')
        || time_part.ends_with('z')
        || time_part.contains('+')
        || time_part.contains('-')
}

/// Parses a strict RFC 3339 / ISO-8601 instant with explicit `Z` or numeric offset.
pub fn parse_rfc3339(input: &str) -> Result<Timestamp, String> {
    let Some((_, time_part)) = input.split_once(['T', 't']) else {
        return Err(format!("invalid RFC 3339 timestamp: `{input}`"));
    };
    if !has_time_offset(time_part) || input.contains('[') {
        return Err(format!("timestamp must include Z or offset: `{input}`"));
    }
    Timestamp::from_str(input).map_err(|e| format!("invalid timestamp `{input}`: {e}"))
}

/// Parses a strict `YYYY-MM-DD` civil date.
pub fn parse_iso_date(input: &str) -> Result<Date, String> {
    if !is_yyyy_mm_dd(input) {
        return Err(format!("invalid date `{input}` (expected YYYY-MM-DD)"));
    }
    Date::from_str(input).map_err(|e| format!("invalid date `{input}`: {e}"))
}

/// Parses a date-only CLI input (`today`, `tomorrow`, `+Nd`, or `YYYY-MM-DD`).
pub fn parse_civil_date(input: &str, today: Date) -> Result<Date, String> {
    if input.is_empty() {
        return Err("empty date value".to_string());
    }
    if input == "today" {
        return Ok(today);
    }
    if input == "tomorrow" {
        return today
            .tomorrow()
            .map_err(|e| format!("date overflow for tomorrow: {e}"));
    }
    if let Some(rest) = input.strip_prefix('+').and_then(|s| s.strip_suffix('d')) {
        if rest.is_empty() || !rest.bytes().all(|b| b.is_ascii_digit()) {
            return Err(format!("invalid relative date `{input}`"));
        }
        let days: i64 = rest
            .parse()
            .map_err(|e| format!("invalid day offset `{input}`: {e}"))?;
        return today
            .checked_add(Span::new().days(days))
            .map_err(|e| format!("date out of range for `{input}`: {e}"));
    }
    if is_yyyy_mm_dd(input) {
        return Date::from_str(input).map_err(|e| format!("invalid date `{input}`: {e}"));
    }
    Err(format!(
        "invalid date-only value `{input}` (expected YYYY-MM-DD, today, tomorrow, or +Nd)"
    ))
}

/// Parses a CLI date/time input (`today`, `tomorrow`, `+Nd`, `YYYY-MM-DD`,
/// `YYYY-MM-DDTHH:MM[:SS]`, or ISO-8601 with `Z`/offset) in `tz`.
///
/// When `is_end` is true, date-only forms (`today`, `tomorrow`, `+Nd`, `YYYY-MM-DD`)
/// resolve to the start of the following day (inclusive end of that day).
pub fn parse_date_input(
    input: &str,
    tz: &TimeZone,
    today: Date,
    is_end: bool,
) -> Result<Timestamp, String> {
    if input.is_empty() {
        return Err("empty date value".to_string());
    }

    if input == "today" {
        return date_to_bound(today, tz, is_end);
    }

    if input == "tomorrow" {
        let tomorrow = today
            .tomorrow()
            .map_err(|e| format!("date overflow for tomorrow: {e}"))?;
        return date_to_bound(tomorrow, tz, is_end);
    }

    if let Some(rest) = input.strip_prefix('+').and_then(|s| s.strip_suffix('d')) {
        if rest.is_empty() || !rest.bytes().all(|b| b.is_ascii_digit()) {
            return Err(format!("invalid relative date `{input}`"));
        }
        let days: i64 = rest
            .parse()
            .map_err(|e| format!("invalid day offset `{input}`: {e}"))?;
        let target = today
            .checked_add(Span::new().days(days))
            .map_err(|e| format!("date out of range for `{input}`: {e}"))?;
        return date_to_bound(target, tz, is_end);
    }

    if is_yyyy_mm_dd(input) {
        let date = Date::from_str(input).map_err(|e| format!("invalid date `{input}`: {e}"))?;
        return date_to_bound(date, tz, is_end);
    }

    if let Some((_, time_part)) = input.split_once(['T', 't']) {
        if input.contains('[') {
            return Err(format!("invalid date/time `{input}`"));
        }
        if has_time_offset(time_part) {
            return Timestamp::from_str(input)
                .map_err(|e| format!("invalid ISO-8601 timestamp `{input}`: {e}"));
        }
        let dt = DateTime::from_str(input)
            .map_err(|e| format!("invalid ISO-8601 date/time `{input}`: {e}"))?;
        return tz
            .to_timestamp(dt)
            .map_err(|e| format!("cannot resolve `{input}` in timezone: {e}"));
    }

    Err(format!("invalid date `{input}`"))
}

/// Parses a positive duration in jiff friendly form (`30m`, `1h30m`) or
/// ISO-8601 form (`PT1H`). Rejects zero, negative, sub-second, or malformed values.
pub fn parse_duration(input: &str) -> Result<SignedDuration, String> {
    if input.is_empty() {
        return Err("empty duration value".to_string());
    }
    let dur =
        SignedDuration::from_str(input).map_err(|e| format!("invalid duration `{input}`: {e}"))?;
    if dur <= SignedDuration::ZERO {
        return Err(format!("duration must be positive: `{input}`"));
    }
    if dur.subsec_nanos() != 0 {
        return Err(format!(
            "duration must be a whole number of seconds: `{input}`"
        ));
    }
    Ok(dur)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tz(name: &str) -> TimeZone {
        TimeZone::get(name).expect("valid IANA timezone")
    }

    #[test]
    fn parses_date_only_start_and_end_bounds() {
        let rome = tz("Europe/Rome");
        let today = Date::constant(2030, 1, 8);

        let from = parse_date_input("2030-01-08", &rome, today, false).unwrap();
        let to = parse_date_input("2030-01-08", &rome, today, true).unwrap();
        assert_eq!(
            format_timestamp_in_tz(from, &rome),
            "2030-01-08T00:00:00+01:00"
        );
        assert_eq!(
            format_timestamp_in_tz(to, &rome),
            "2030-01-09T00:00:00+01:00"
        );

        let default_from = parse_date_input("today", &rome, today, false).unwrap();
        let default_to = parse_date_input("+7d", &rome, today, true).unwrap();
        assert_eq!(
            format_timestamp_in_tz(default_from, &rome),
            "2030-01-08T00:00:00+01:00"
        );
        assert_eq!(
            format_timestamp_in_tz(default_to, &rome),
            "2030-01-16T00:00:00+01:00"
        );

        let tmr = parse_date_input("tomorrow", &rome, today, false).unwrap();
        assert_eq!(
            format_timestamp_in_tz(tmr, &rome),
            "2030-01-09T00:00:00+01:00"
        );
    }

    #[test]
    fn parses_offsetless_and_offset_datetimes() {
        let ny = tz("America/New_York");
        let rome = tz("Europe/Rome");
        let today = Date::constant(2030, 1, 8);

        let ts_ny = parse_date_input("2030-01-08T08:00", &ny, today, false).unwrap();
        assert_eq!(
            format_timestamp_in_tz(ts_ny, &rome),
            "2030-01-08T14:00:00+01:00"
        );
        assert_eq!(
            format_timestamp_in_tz(ts_ny, &ny),
            "2030-01-08T08:00:00-05:00"
        );

        let ts_explicit = parse_date_input("2030-01-08T08:00-05:00", &rome, today, false).unwrap();
        assert_eq!(ts_explicit, ts_ny);

        let ts_z = parse_date_input("2030-01-08T13:00:00Z", &rome, today, false).unwrap();
        assert_eq!(ts_z, ts_ny);
    }

    #[test]
    fn rejects_invalid_dates() {
        let rome = tz("Europe/Rome");
        let today = Date::constant(2030, 1, 8);

        for bad in [
            "",
            "2030-13-01",
            "2030-02-29",
            "yesterdayish",
            "+xd",
            "+d",
            "+-1d",
            "2030-1-8",
            "2030-01-08T25:00",
        ] {
            assert!(
                parse_date_input(bad, &rome, today, false).is_err(),
                "expected error for `{bad}`"
            );
        }
    }

    #[test]
    fn rfc3339_requires_offset() {
        assert!(parse_rfc3339("2030-01-14T08:00:00Z").is_ok());
        assert!(parse_rfc3339("2030-01-14T09:00:00+01:00").is_ok());
        assert!(parse_rfc3339("2030-01-14").is_err());
        assert!(parse_rfc3339("2030-01-14T08:00:00").is_err());
        assert!(parse_rfc3339("not-a-timestamp").is_err());
    }

    #[test]
    fn parse_duration_accepts_friendly_and_iso_and_rejects_invalid() {
        assert_eq!(
            parse_duration("30m").unwrap(),
            SignedDuration::from_mins(30)
        );
        assert_eq!(
            parse_duration("1h30m").unwrap(),
            SignedDuration::from_mins(90)
        );
        assert_eq!(
            parse_duration("PT1H").unwrap(),
            SignedDuration::from_hours(1)
        );
        assert_eq!(
            parse_duration("1.5h").unwrap(),
            SignedDuration::from_mins(90)
        );

        for bad in ["", "abc", "0m", "0s", "-30m", "-PT1H", "500ms"] {
            assert!(
                parse_duration(bad).is_err(),
                "expected error for duration `{bad}`"
            );
        }
    }

    #[test]
    fn parse_civil_date_accepts_date_only_and_rejects_datetimes() {
        let today = Date::constant(2030, 1, 8);
        assert_eq!(parse_civil_date("today", today).unwrap(), today);
        assert_eq!(
            parse_civil_date("tomorrow", today).unwrap(),
            Date::constant(2030, 1, 9)
        );
        assert_eq!(
            parse_civil_date("+3d", today).unwrap(),
            Date::constant(2030, 1, 11)
        );
        assert_eq!(
            parse_civil_date("2030-02-01", today).unwrap(),
            Date::constant(2030, 2, 1)
        );
        assert!(parse_civil_date("2030-02-01T12:00", today).is_err());
        assert!(parse_civil_date("2030-13-01", today).is_err());
    }
}
