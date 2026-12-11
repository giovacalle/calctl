use jiff::tz::TimeZone;
use jiff::{SignedDuration, Timestamp};
use serde::Serialize;
use serde_json::{Map, Value, json};

use crate::config;
use crate::dates::{format_timestamp_in_tz, parse_iso_date, parse_rfc3339, process_timezone};
use crate::protocol::{ErrorBody, PROTOCOL_VERSION, Response};
use crate::rrule::RRule;
use crate::store::{
    Attendee, Availability, Calendar, CalendarStore, EventChanges, EventOccurrence, NewEvent,
    NewEventTiming, Organizer, StoreError, WriteSpan, pick_test_calendar_source,
};

pub(crate) const TEST_CALENDAR_PREFIX: &str = "calctl-test-";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SocketKind {
    Read,
    Write,
}

#[derive(Debug, Serialize)]
struct EventJson {
    id: String,
    series_id: String,
    calendar_id: String,
    calendar_title: String,
    title: String,
    start: String,
    end: String,
    all_day: bool,
    timezone: Option<String>,
    location: Option<String>,
    notes: Option<String>,
    url: Option<String>,
    recurrence: Option<String>,
    alarms: Vec<i64>,
    attendees: Vec<Attendee>,
    organizer: Option<Organizer>,
    availability: Availability,
}

fn render_event(occ: EventOccurrence, tz: &TimeZone) -> EventJson {
    let id = occ.encoded_id();
    let start = format_timestamp_in_tz(occ.start, tz);
    let end = format_timestamp_in_tz(occ.end, tz);
    EventJson {
        id,
        series_id: occ.series_id,
        calendar_id: occ.calendar_id,
        calendar_title: occ.calendar_title,
        title: occ.title,
        start,
        end,
        all_day: occ.all_day,
        timezone: occ.timezone,
        location: occ.location,
        notes: occ.notes,
        url: occ.url,
        recurrence: occ.recurrence,
        alarms: occ.alarms,
        attendees: occ.attendees,
        organizer: occ.organizer,
        availability: occ.availability,
    }
}

fn resolve_calendar_ids(
    requested: &[String],
    calendars: &[Calendar],
) -> Result<Vec<String>, String> {
    let mut resolved = Vec::new();
    for query in requested {
        if let Some(exact) = calendars.iter().find(|c| c.id == *query) {
            if !resolved.contains(&exact.id) {
                resolved.push(exact.id.clone());
            }
            continue;
        }
        let lower = query.to_lowercase();
        let matches: Vec<&Calendar> = calendars
            .iter()
            .filter(|c| c.title.to_lowercase() == lower)
            .collect();
        if matches.is_empty() {
            return Err(format!("calendar not found: {query}"));
        }
        for cal in matches {
            if !resolved.contains(&cal.id) {
                resolved.push(cal.id.clone());
            }
        }
    }
    Ok(resolved)
}

#[derive(Debug, Serialize)]
struct FreeSlotJson {
    start: String,
    end: String,
}

fn parse_range_params(params: &Map<String, Value>) -> Result<(Timestamp, Timestamp), String> {
    let from_str = params
        .get("from")
        .and_then(Value::as_str)
        .ok_or_else(|| "missing or non-string `from`".to_string())?;
    let to_str = params
        .get("to")
        .and_then(Value::as_str)
        .ok_or_else(|| "missing or non-string `to`".to_string())?;

    let from = parse_rfc3339(from_str).map_err(|e| format!("invalid `from`: {e}"))?;
    let to = parse_rfc3339(to_str).map_err(|e| format!("invalid `to`: {e}"))?;
    if from >= to {
        return Err("invalid range: `from` must be before `to`".to_string());
    }
    Ok((from, to))
}

fn parse_calendar_filter(
    params: &Map<String, Value>,
    store: &dyn CalendarStore,
) -> Result<Option<Vec<String>>, ErrorBody> {
    let requested: Vec<String> = match params.get("calendars") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(arr)) => {
            let mut out = Vec::with_capacity(arr.len());
            for item in arr {
                let Some(s) = item.as_str() else {
                    return Err(ErrorBody::new(
                        "invalid_input",
                        "`calendars` entries must be strings",
                    ));
                };
                out.push(s.to_string());
            }
            out
        }
        Some(_) => {
            return Err(ErrorBody::new(
                "invalid_input",
                "`calendars` must be an array",
            ));
        }
    };

    if requested.is_empty() {
        return Ok(None);
    }
    let all_calendars = store.calendars()?;
    resolve_calendar_ids(&requested, &all_calendars)
        .map(Some)
        .map_err(|msg| ErrorBody::new("not_found", msg))
}

fn compute_free_slots(
    from: Timestamp,
    to: Timestamp,
    min_duration: SignedDuration,
    all_day_blocks: bool,
    occs: &[EventOccurrence],
) -> Vec<(Timestamp, Timestamp)> {
    let mut busy: Vec<(Timestamp, Timestamp)> = occs
        .iter()
        .filter(|occ| occ.availability != Availability::Free)
        .filter(|occ| all_day_blocks || !occ.all_day)
        .filter_map(|occ| {
            let start = occ.start.max(from);
            let end = occ.end.min(to);
            (start < end).then_some((start, end))
        })
        .collect();

    busy.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));

    let mut merged: Vec<(Timestamp, Timestamp)> = Vec::with_capacity(busy.len());
    for (start, end) in busy {
        if let Some(last) = merged.last_mut()
            && start <= last.1
        {
            if end > last.1 {
                last.1 = end;
            }
        } else {
            merged.push((start, end));
        }
    }

    let mut slots = Vec::new();
    let mut cursor = from;
    for (busy_start, busy_end) in merged {
        if busy_start > cursor && busy_start.duration_since(cursor) >= min_duration {
            slots.push((cursor, busy_start));
        }
        if busy_end > cursor {
            cursor = busy_end;
        }
    }
    if to > cursor && to.duration_since(cursor) >= min_duration {
        slots.push((cursor, to));
    }
    slots
}

fn handle_events(
    req_id: String,
    params: &Map<String, Value>,
    store: &dyn CalendarStore,
) -> Response {
    let (from, to) = match parse_range_params(params) {
        Ok(range) => range,
        Err(msg) => return Response::err(req_id, "invalid_input", msg),
    };

    let calendar_ids = match parse_calendar_filter(params, store) {
        Ok(ids) => ids,
        Err(err) => return Response::err(req_id, err.code, err.message),
    };

    let search_lower: Option<String> = match params.get("search") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.to_lowercase()),
        Some(_) => return Response::err(req_id, "invalid_input", "`search` must be a string"),
    };

    let limit: Option<usize> = match params.get("limit") {
        None | Some(Value::Null) => None,
        Some(v) => match v.as_u64() {
            Some(0) => {
                return Response::err(req_id, "invalid_input", "`limit` must be at least 1");
            }
            Some(n) => match usize::try_from(n) {
                Ok(u) => Some(u),
                Err(_) => return Response::err(req_id, "invalid_input", "`limit` out of range"),
            },
            None => {
                return Response::err(
                    req_id,
                    "invalid_input",
                    "`limit` must be a positive integer",
                );
            }
        },
    };

    let tz = process_timezone();
    let mut occs = match store.occurrences_in_range(from, to, calendar_ids.as_deref(), &tz) {
        Ok(occs) => occs,
        Err(err) => return store_error_response(req_id, err),
    };

    if let Some(needle) = &search_lower {
        occs.retain(|occ| {
            occ.title.to_lowercase().contains(needle)
                || occ
                    .location
                    .as_deref()
                    .is_some_and(|s| s.to_lowercase().contains(needle))
                || occ
                    .notes
                    .as_deref()
                    .is_some_and(|s| s.to_lowercase().contains(needle))
        });
    }

    occs.sort_by(|a, b| {
        a.start
            .cmp(&b.start)
            .then_with(|| a.encoded_id().cmp(&b.encoded_id()))
    });

    if let Some(limit) = limit {
        occs.truncate(limit);
    }

    let rendered: Vec<EventJson> = occs.into_iter().map(|occ| render_event(occ, &tz)).collect();
    Response::ok(
        req_id,
        serde_json::to_value(rendered).expect("EventJson serialization cannot fail"),
    )
}

fn parse_event_id(raw_id: &str) -> Result<(&str, Option<Timestamp>), String> {
    if raw_id.is_empty() {
        return Err("`id` must not be empty".to_string());
    }
    match raw_id.rsplit_once('@') {
        Some((prefix, suffix)) => {
            if prefix.is_empty() {
                return Err(format!(
                    "malformed occurrence id `{raw_id}`: missing series id"
                ));
            }
            let ts = parse_rfc3339(suffix)
                .map_err(|e| format!("malformed occurrence id `{raw_id}`: {e}"))?;
            Ok((prefix, Some(ts)))
        }
        None => Ok((raw_id, None)),
    }
}

/// Resolves an event id into `(series_id, occurrence_start)`, falling back to a
/// bare-id store lookup when `raw_id` contains `@` with a non-empty, non-RFC3339
/// suffix (such as an invitation UID ending `@example.com`) so real ids containing
/// `@` remain addressable while malformed occurrence ids still fail with `invalid_input`.
fn resolve_event_id_or_bare<'a>(
    raw_id: &'a str,
    store: &dyn CalendarStore,
    tz: &TimeZone,
) -> Result<(&'a str, Option<Timestamp>, Option<EventOccurrence>), StoreError> {
    match parse_event_id(raw_id) {
        Ok((series_id, occ_start)) => Ok((series_id, occ_start, None)),
        Err(parse_err) => {
            if let Some((prefix, suffix)) = raw_id.rsplit_once('@')
                && !prefix.is_empty()
                && !suffix.is_empty()
                && let Some(occ) = store.get_event(raw_id, None, tz)?
            {
                return Ok((raw_id, None, Some(occ)));
            }
            Err(StoreError::InvalidInput(parse_err))
        }
    }
}

fn parse_span_param(params: &Map<String, Value>) -> Result<(WriteSpan, &'static str), String> {
    match params.get("span") {
        None | Some(Value::Null) => Ok((WriteSpan::This, "this")),
        Some(Value::String(s)) => match s.as_str() {
            "this" => Ok((WriteSpan::This, "this")),
            "future" => Ok((WriteSpan::Future, "future")),
            "all" => Ok((WriteSpan::All, "all")),
            other => Err(format!(
                "invalid span `{other}` (expected `this`, `future`, or `all`)"
            )),
        },
        Some(_) => Err("`span` must be a string (`this`, `future`, or `all`)".to_string()),
    }
}

fn handle_get(req_id: String, params: &Map<String, Value>, store: &dyn CalendarStore) -> Response {
    let Some(raw_id) = params.get("id").and_then(Value::as_str) else {
        return Response::err(req_id, "invalid_input", "missing or non-string `id`");
    };

    let tz = process_timezone();
    let (series_id, occurrence_start, preloaded) =
        match resolve_event_id_or_bare(raw_id, store, &tz) {
            Ok(parsed) => parsed,
            Err(err) => return store_error_response(req_id, err),
        };

    if let Some(occ) = preloaded {
        let rendered = render_event(occ, &tz);
        return Response::ok(
            req_id,
            serde_json::to_value(rendered).expect("EventJson serialization cannot fail"),
        );
    }

    match store.get_event(series_id, occurrence_start, &tz) {
        Ok(Some(occ)) => {
            let rendered = render_event(occ, &tz);
            Response::ok(
                req_id,
                serde_json::to_value(rendered).expect("EventJson serialization cannot fail"),
            )
        }
        Ok(None) => Response::err(req_id, "not_found", format!("event not found: {raw_id}")),
        Err(err) => store_error_response(req_id, err),
    }
}

fn handle_free(req_id: String, params: &Map<String, Value>, store: &dyn CalendarStore) -> Response {
    let (from, to) = match parse_range_params(params) {
        Ok(range) => range,
        Err(msg) => return Response::err(req_id, "invalid_input", msg),
    };

    let min_duration = match params.get("duration_seconds") {
        Some(v) => match v.as_i64() {
            Some(secs) if secs > 0 => SignedDuration::from_secs(secs),
            _ => {
                return Response::err(
                    req_id,
                    "invalid_input",
                    "`duration_seconds` must be a positive integer",
                );
            }
        },
        None => {
            return Response::err(req_id, "invalid_input", "missing `duration_seconds`");
        }
    };

    let all_day_blocks = match params.get("all_day_blocks") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(_) => {
            return Response::err(
                req_id,
                "invalid_input",
                "`all_day_blocks` must be a boolean",
            );
        }
    };

    let calendar_ids = match parse_calendar_filter(params, store) {
        Ok(ids) => ids,
        Err(err) => return Response::err(req_id, err.code, err.message),
    };

    let tz = process_timezone();
    let occs = match store.occurrences_in_range(from, to, calendar_ids.as_deref(), &tz) {
        Ok(occs) => occs,
        Err(err) => return store_error_response(req_id, err),
    };
    let slots: Vec<FreeSlotJson> =
        compute_free_slots(from, to, min_duration, all_day_blocks, &occs)
            .into_iter()
            .map(|(start, end)| FreeSlotJson {
                start: format_timestamp_in_tz(start, &tz),
                end: format_timestamp_in_tz(end, &tz),
            })
            .collect();

    Response::ok(
        req_id,
        serde_json::to_value(slots).expect("FreeSlotJson serialization cannot fail"),
    )
}

fn resolve_single_calendar<'a>(
    query: &str,
    calendars: &'a [Calendar],
) -> Result<&'a Calendar, (&'static str, String)> {
    if let Some(exact) = calendars.iter().find(|c| c.id == query) {
        return Ok(exact);
    }
    let lower = query.to_lowercase();
    let matches: Vec<&Calendar> = calendars
        .iter()
        .filter(|c| c.title.to_lowercase() == lower)
        .collect();
    match matches.as_slice() {
        [] => Err(("not_found", format!("calendar not found: {query}"))),
        [cal] => Ok(*cal),
        _ => Err((
            "invalid_input",
            format!("ambiguous calendar title `{query}`; specify calendar id"),
        )),
    }
}

fn store_error_response(req_id: String, err: StoreError) -> Response {
    match err {
        StoreError::NotFound(msg) => Response::err(req_id, "not_found", msg),
        StoreError::InvalidInput(msg) => Response::err(req_id, "invalid_input", msg),
        #[cfg(any(target_os = "macos", test))]
        StoreError::PermissionDenied(msg) => Response::err(req_id, "permission_denied", msg),
        StoreError::Calendar(msg) => Response::err(req_id, "calendar_error", msg),
    }
}

fn parse_alarms_param(params: &Map<String, Value>) -> Result<Vec<i64>, String> {
    match params.get("alarms") {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(arr)) => {
            let mut out = Vec::with_capacity(arr.len());
            for item in arr {
                let Some(mins) = item.as_i64() else {
                    return Err("`alarms` entries must be integers".to_string());
                };
                if mins < 0 {
                    return Err(format!("alarm minutes must be >= 0, got {mins}"));
                }
                out.push(mins);
            }
            Ok(out)
        }
        Some(_) => Err("`alarms` must be an array of integers".to_string()),
    }
}

fn parse_optional_string(params: &Map<String, Value>, key: &str) -> Result<Option<String>, String> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(format!("`{key}` must be a string")),
    }
}

fn handle_add(req_id: String, params: &Map<String, Value>, store: &dyn CalendarStore) -> Response {
    let Some(calendar_query) = params.get("calendar").and_then(Value::as_str) else {
        return Response::err(req_id, "invalid_input", "missing or non-string `calendar`");
    };
    let calendars = match store.calendars() {
        Ok(cals) => cals,
        Err(err) => return Response::err(req_id, err.code, err.message),
    };
    let cal = match resolve_single_calendar(calendar_query, &calendars) {
        Ok(c) => c,
        Err((code, msg)) => return Response::err(req_id, code, msg),
    };
    if !cal.writable {
        return Response::err(
            req_id,
            "invalid_input",
            format!("calendar `{}` is read-only", cal.title),
        );
    }

    let Some(title) = params.get("title").and_then(Value::as_str) else {
        return Response::err(req_id, "invalid_input", "missing or non-string `title`");
    };

    let all_day = match params.get("all_day") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(_) => return Response::err(req_id, "invalid_input", "`all_day` must be a boolean"),
    };

    let timing = if all_day {
        let Some(start_raw) = params.get("start").and_then(Value::as_str) else {
            return Response::err(req_id, "invalid_input", "missing or non-string `start`");
        };
        let start_date = match parse_iso_date(start_raw) {
            Ok(d) => d,
            Err(e) => {
                return Response::err(req_id, "invalid_input", format!("invalid `start`: {e}"));
            }
        };
        let end_date = match params.get("end") {
            None | Some(Value::Null) => start_date,
            Some(Value::String(s)) => match parse_iso_date(s) {
                Ok(d) => d,
                Err(e) => {
                    return Response::err(req_id, "invalid_input", format!("invalid `end`: {e}"));
                }
            },
            Some(_) => return Response::err(req_id, "invalid_input", "`end` must be a string"),
        };
        if end_date < start_date {
            return Response::err(
                req_id,
                "invalid_input",
                "invalid range: `end` date must be on or after `start` date",
            );
        }
        let span = match start_date.until(end_date) {
            Ok(s) => s,
            Err(e) => {
                return Response::err(req_id, "invalid_input", format!("invalid date span: {e}"));
            }
        };
        let day_count = i64::from(span.get_days()) + 1;
        NewEventTiming::AllDay {
            start_date,
            day_count,
        }
    } else {
        let Some(start_raw) = params.get("start").and_then(Value::as_str) else {
            return Response::err(req_id, "invalid_input", "missing or non-string `start`");
        };
        let Some(end_raw) = params.get("end").and_then(Value::as_str) else {
            return Response::err(req_id, "invalid_input", "missing or non-string `end`");
        };
        let start = match parse_rfc3339(start_raw) {
            Ok(ts) => ts,
            Err(e) => {
                return Response::err(req_id, "invalid_input", format!("invalid `start`: {e}"));
            }
        };
        let end = match parse_rfc3339(end_raw) {
            Ok(ts) => ts,
            Err(e) => return Response::err(req_id, "invalid_input", format!("invalid `end`: {e}")),
        };
        if end <= start {
            return Response::err(req_id, "invalid_input", "`end` must be after `start`");
        }
        NewEventTiming::Timed { start, end }
    };

    let location = match parse_optional_string(params, "location") {
        Ok(v) => v,
        Err(msg) => return Response::err(req_id, "invalid_input", msg),
    };
    let notes = match parse_optional_string(params, "notes") {
        Ok(v) => v,
        Err(msg) => return Response::err(req_id, "invalid_input", msg),
    };
    let url = match parse_optional_string(params, "url") {
        Ok(v) => v,
        Err(msg) => return Response::err(req_id, "invalid_input", msg),
    };
    let recurrence = match parse_optional_string(params, "repeat") {
        Ok(Some(raw)) => {
            if let Err(e) = RRule::parse(&raw) {
                return Response::err(req_id, "invalid_input", e);
            }
            Some(raw)
        }
        Ok(None) => None,
        Err(msg) => return Response::err(req_id, "invalid_input", msg),
    };
    let alarms = match parse_alarms_param(params) {
        Ok(v) => v,
        Err(msg) => return Response::err(req_id, "invalid_input", msg),
    };

    let tz = process_timezone();
    let new_event = NewEvent {
        calendar_id: cal.id.clone(),
        title: title.to_string(),
        timing,
        location,
        notes,
        url,
        recurrence,
        alarms,
    };

    match store.create_event(new_event, &tz) {
        Ok(occ) => {
            let rendered = render_event(occ, &tz);
            Response::ok(
                req_id,
                serde_json::to_value(rendered).expect("EventJson serialization cannot fail"),
            )
        }
        Err(err) => store_error_response(req_id, err),
    }
}

fn parse_clearable_string(
    changes: &Map<String, Value>,
    key: &str,
) -> Result<Option<Option<String>>, String> {
    match changes.get(key) {
        None => Ok(None),
        Some(Value::Null) => Ok(Some(None)),
        Some(Value::String(s)) if s.is_empty() => Ok(Some(None)),
        Some(Value::String(s)) => Ok(Some(Some(s.clone()))),
        Some(_) => Err(format!("`changes.{key}` must be a string or null")),
    }
}

fn handle_update(
    req_id: String,
    params: &Map<String, Value>,
    store: &dyn CalendarStore,
) -> Response {
    let Some(raw_id) = params.get("id").and_then(Value::as_str) else {
        return Response::err(req_id, "invalid_input", "missing or non-string `id`");
    };
    let tz = process_timezone();
    let (series_id, occurrence_start, _) = match resolve_event_id_or_bare(raw_id, store, &tz) {
        Ok(parsed) => parsed,
        Err(err) => return store_error_response(req_id, err),
    };

    let (span, _) = match parse_span_param(params) {
        Ok(parsed) => parsed,
        Err(msg) => return Response::err(req_id, "invalid_input", msg),
    };

    let empty_changes = Map::new();
    let raw_changes = match params.get("changes") {
        None => &empty_changes,
        Some(Value::Object(map)) => map,
        Some(_) => {
            return Response::err(req_id, "invalid_input", "`changes` must be a JSON object");
        }
    };

    let mut changes = EventChanges::default();

    if let Some(cal_val) = raw_changes.get("calendar") {
        let Some(cal_query) = cal_val.as_str() else {
            return Response::err(
                req_id,
                "invalid_input",
                "`changes.calendar` must be a string",
            );
        };
        let calendars = match store.calendars() {
            Ok(cals) => cals,
            Err(err) => return Response::err(req_id, err.code, err.message),
        };
        let cal = match resolve_single_calendar(cal_query, &calendars) {
            Ok(c) => c,
            Err((code, msg)) => return Response::err(req_id, code, msg),
        };
        if !cal.writable {
            return Response::err(
                req_id,
                "invalid_input",
                format!("calendar `{}` is read-only", cal.title),
            );
        }
        changes.calendar_id = Some(cal.id.clone());
    }

    if let Some(title_val) = raw_changes.get("title") {
        let Some(title) = title_val.as_str() else {
            return Response::err(req_id, "invalid_input", "`changes.title` must be a string");
        };
        changes.title = Some(title.to_string());
    }

    if let Some(all_day_val) = raw_changes.get("all_day") {
        let Some(b) = all_day_val.as_bool() else {
            return Response::err(
                req_id,
                "invalid_input",
                "`changes.all_day` must be a boolean",
            );
        };
        changes.all_day = Some(b);
    }

    if let Some(start_val) = raw_changes.get("start") {
        let Some(s) = start_val.as_str() else {
            return Response::err(req_id, "invalid_input", "`changes.start` must be a string");
        };
        match parse_rfc3339(s) {
            Ok(ts) => changes.start = Some(ts),
            Err(e) => {
                return Response::err(req_id, "invalid_input", format!("invalid `start`: {e}"));
            }
        }
    }

    if let Some(end_val) = raw_changes.get("end") {
        let Some(s) = end_val.as_str() else {
            return Response::err(req_id, "invalid_input", "`changes.end` must be a string");
        };
        match parse_rfc3339(s) {
            Ok(ts) => changes.end = Some(ts),
            Err(e) => {
                return Response::err(req_id, "invalid_input", format!("invalid `end`: {e}"));
            }
        }
    }

    if let Some(dur_val) = raw_changes.get("duration_seconds") {
        match dur_val.as_i64() {
            Some(secs) if secs > 0 => changes.duration = Some(SignedDuration::from_secs(secs)),
            _ => {
                return Response::err(
                    req_id,
                    "invalid_input",
                    "`changes.duration_seconds` must be a positive integer",
                );
            }
        }
    }

    if changes.end.is_some() && changes.duration.is_some() {
        return Response::err(
            req_id,
            "invalid_input",
            "cannot specify both `end` and `duration_seconds`",
        );
    }

    if let Some(sd_val) = raw_changes.get("start_date") {
        let Some(s) = sd_val.as_str() else {
            return Response::err(
                req_id,
                "invalid_input",
                "`changes.start_date` must be a string",
            );
        };
        match parse_iso_date(s) {
            Ok(d) => changes.start_date = Some(d),
            Err(e) => {
                return Response::err(
                    req_id,
                    "invalid_input",
                    format!("invalid `start_date`: {e}"),
                );
            }
        }
    }

    if let Some(ed_val) = raw_changes.get("end_date") {
        let Some(s) = ed_val.as_str() else {
            return Response::err(
                req_id,
                "invalid_input",
                "`changes.end_date` must be a string",
            );
        };
        match parse_iso_date(s) {
            Ok(d) => changes.end_date = Some(d),
            Err(e) => {
                return Response::err(req_id, "invalid_input", format!("invalid `end_date`: {e}"));
            }
        }
    }

    match parse_clearable_string(raw_changes, "location") {
        Ok(v) => changes.location = v,
        Err(msg) => return Response::err(req_id, "invalid_input", msg),
    }
    match parse_clearable_string(raw_changes, "notes") {
        Ok(v) => changes.notes = v,
        Err(msg) => return Response::err(req_id, "invalid_input", msg),
    }
    match parse_clearable_string(raw_changes, "url") {
        Ok(v) => changes.url = v,
        Err(msg) => return Response::err(req_id, "invalid_input", msg),
    }

    if raw_changes.contains_key("alarms") {
        match parse_alarms_param(raw_changes) {
            Ok(v) => changes.alarms = Some(v),
            Err(msg) => return Response::err(req_id, "invalid_input", msg),
        }
    }

    if let Some(rep_val) = raw_changes.get("repeat") {
        match rep_val {
            Value::Null => {
                if span != WriteSpan::All {
                    return Response::err(
                        req_id,
                        "invalid_input",
                        "`--no-repeat` is valid only with `--span all`",
                    );
                }
                changes.recurrence = Some(None);
            }
            Value::String(raw) => {
                if let Err(e) = RRule::parse(raw) {
                    return Response::err(req_id, "invalid_input", e);
                }
                changes.recurrence = Some(Some(raw.clone()));
            }
            _ => {
                return Response::err(
                    req_id,
                    "invalid_input",
                    "`changes.repeat` must be a string or null",
                );
            }
        }
    }

    match store.update_event(series_id, occurrence_start, changes, span, &tz) {
        Ok(occ) => {
            let rendered = render_event(occ, &tz);
            Response::ok(
                req_id,
                serde_json::to_value(rendered).expect("EventJson serialization cannot fail"),
            )
        }
        Err(err) => store_error_response(req_id, err),
    }
}

fn handle_delete(
    req_id: String,
    params: &Map<String, Value>,
    store: &dyn CalendarStore,
) -> Response {
    let Some(raw_id) = params.get("id").and_then(Value::as_str) else {
        return Response::err(req_id, "invalid_input", "missing or non-string `id`");
    };
    let tz = process_timezone();
    let (series_id, occurrence_start, preloaded) =
        match resolve_event_id_or_bare(raw_id, store, &tz) {
            Ok(parsed) => parsed,
            Err(err) => return store_error_response(req_id, err),
        };

    let (span, span_str) = match parse_span_param(params) {
        Ok(parsed) => parsed,
        Err(msg) => return Response::err(req_id, "invalid_input", msg),
    };

    // A bare series id with `--span this` deletes one occurrence of a recurring
    // series: report that occurrence's id rather than echoing the series id.
    let deleted_id = if occurrence_start.is_none() && span == WriteSpan::This {
        let target = match preloaded {
            Some(occ) => Some(occ),
            None => match store.get_event(series_id, None, &tz) {
                Ok(found) => found,
                Err(err) => return store_error_response(req_id, err),
            },
        };
        target.map_or_else(|| raw_id.to_string(), |occ| occ.encoded_id())
    } else {
        raw_id.to_string()
    };

    match store.delete_event(series_id, occurrence_start, span, &tz) {
        Ok(()) => Response::ok(
            req_id,
            json!({
                "deleted": deleted_id,
                "span": span_str,
            }),
        ),
        Err(err) => store_error_response(req_id, err),
    }
}

/// Hidden write-socket op that resolves the source a seam-2 test calendar would go to,
/// without creating anything (the optional `source` param works as in `test_calendar_create`).
/// Seam-2 tests call it first, so a daemon that predates the source guard fails with
/// `unknown op` before any calendar exists.
fn handle_test_calendar_source(
    req_id: String,
    params: &Map<String, Value>,
    store: &dyn CalendarStore,
) -> Response {
    let source = match test_calendar_source_param(params) {
        Ok(source) => source,
        Err(msg) => return Response::err(req_id, "invalid_input", msg),
    };
    let result = store.calendar_sources().and_then(|mut sources| {
        let idx = pick_test_calendar_source(&sources, source)?;
        Ok(sources.swap_remove(idx))
    });
    match result {
        Ok(picked) => Response::ok(
            req_id,
            serde_json::to_value(picked).expect("SourceInfo serialization cannot fail"),
        ),
        Err(err) => store_error_response(req_id, err),
    }
}

fn test_calendar_source_param(params: &Map<String, Value>) -> Result<Option<&str>, &'static str> {
    match params.get("source") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.as_str())),
        Some(_) => Err("`source` must be a string"),
    }
}

/// Hidden write-socket op for creating a temporary `calctl-test-*` calendar in seam-2 tests.
/// The calendar goes to a local source unless the optional `source` param names one.
fn handle_test_calendar_create(
    req_id: String,
    params: &Map<String, Value>,
    store: &dyn CalendarStore,
) -> Response {
    let Some(title) = params.get("title").and_then(Value::as_str) else {
        return Response::err(req_id, "invalid_input", "missing or non-string `title`");
    };
    let Some(suffix) = title.strip_prefix(TEST_CALENDAR_PREFIX) else {
        return Response::err(
            req_id,
            "invalid_input",
            format!("test calendar title must start with `{TEST_CALENDAR_PREFIX}`"),
        );
    };
    if suffix.is_empty() {
        return Response::err(
            req_id,
            "invalid_input",
            format!("test calendar title must include a suffix after `{TEST_CALENDAR_PREFIX}`"),
        );
    }

    let source = match test_calendar_source_param(params) {
        Ok(source) => source,
        Err(msg) => return Response::err(req_id, "invalid_input", msg),
    };

    match store.create_calendar(title, source) {
        Ok(cal) => Response::ok(
            req_id,
            serde_json::to_value(cal).expect("Calendar serialization cannot fail"),
        ),
        Err(err) => store_error_response(req_id, err),
    }
}

/// Hidden write-socket op for deleting a temporary `calctl-test-*` calendar in seam-2 tests.
fn handle_test_calendar_delete(
    req_id: String,
    params: &Map<String, Value>,
    store: &dyn CalendarStore,
) -> Response {
    let Some(id) = params.get("id").and_then(Value::as_str) else {
        return Response::err(req_id, "invalid_input", "missing or non-string `id`");
    };
    if id.is_empty() {
        return Response::err(req_id, "invalid_input", "`id` must not be empty");
    }

    let calendars = match store.calendars() {
        Ok(cals) => cals,
        Err(err) => return Response::err(req_id, err.code, err.message),
    };
    let Some(cal) = calendars.iter().find(|c| c.id == id) else {
        return Response::err(req_id, "not_found", format!("calendar not found: {id}"));
    };
    if !cal.title.starts_with(TEST_CALENDAR_PREFIX) {
        return Response::err(
            req_id,
            "invalid_input",
            format!("refusing to delete non-test calendar `{}`", cal.title),
        );
    }

    match store.delete_calendar(id) {
        Ok(()) => Response::ok(req_id, json!({ "deleted": id })),
        Err(err) => store_error_response(req_id, err),
    }
}

pub fn handle(
    line: &[u8],
    store: &dyn CalendarStore,
    socket: SocketKind,
) -> (&'static str, Response) {
    let val: Value = match serde_json::from_slice(line) {
        Ok(val) => val,
        Err(e) => {
            return (
                "invalid",
                Response::err("", "invalid_input", format!("invalid JSON request: {e}")),
            );
        }
    };

    let Some(obj) = val.as_object() else {
        return (
            "invalid",
            Response::err("", "invalid_input", "request must be a JSON object"),
        );
    };

    let id = match obj.get("id") {
        Some(Value::String(s)) => s.clone(),
        _ => String::new(),
    };

    // Check protocol version `v` before decoding `op` or other fields.
    match obj.get("v") {
        Some(v) if v.as_u64() == Some(u64::from(PROTOCOL_VERSION)) => {}
        Some(v) if v.is_i64() || v.is_u64() => {
            return (
                "invalid",
                Response::err(
                    id,
                    "protocol_mismatch",
                    format!("unsupported protocol version {v}, daemon expects v{PROTOCOL_VERSION}"),
                ),
            );
        }
        _ => {
            return (
                "invalid",
                Response::err(
                    id,
                    "invalid_input",
                    "missing or non-integer protocol version `v`",
                ),
            );
        }
    }

    if let Some(id_val) = obj.get("id")
        && !id_val.is_string()
    {
        return (
            "invalid",
            Response::err("", "invalid_input", "field `id` must be a string"),
        );
    }

    let Some(op) = obj.get("op").and_then(Value::as_str) else {
        return (
            "invalid",
            Response::err(id, "invalid_input", "missing or non-string field `op`"),
        );
    };

    let empty_params = Map::new();
    let params = match obj.get("params") {
        None => &empty_params,
        Some(Value::Object(map)) => map,
        Some(_) => {
            return (
                "invalid",
                Response::err(id, "invalid_input", "field `params` must be an object"),
            );
        }
    };

    let op_label = match op {
        "ping" => "ping",
        "calendars" => "calendars",
        "events" => "events",
        "get" => "get",
        "free" => "free",
        "add" => "add",
        "update" => "update",
        "delete" => "delete",
        "test_calendar_source" => "test_calendar_source",
        "test_calendar_create" => "test_calendar_create",
        "test_calendar_delete" => "test_calendar_delete",
        _ => "invalid",
    };

    if matches!(
        op,
        "add"
            | "update"
            | "delete"
            | "test_calendar_source"
            | "test_calendar_create"
            | "test_calendar_delete"
    ) {
        if socket == SocketKind::Read {
            return (
                op_label,
                Response::err(id, "invalid_input", "write op on read socket"),
            );
        }
        match config::writes_enabled() {
            Ok(true) => {}
            Ok(false) => {
                return (
                    op_label,
                    Response::err(id, "writes_disabled", "writes are disabled in config"),
                );
            }
            Err(err) => return (op_label, Response::err(id, err.code, err.message)),
        }
    }

    let response = match op {
        "ping" => Response::ok(
            id,
            json!({
                "daemon": env!("CARGO_PKG_VERSION"),
                "protocol": PROTOCOL_VERSION,
                "calendar_access": store.calendar_access(),
                "writes_enabled": config::writes_enabled().unwrap_or(false),
            }),
        ),
        "calendars" => match store.calendars() {
            Ok(calendars) => Response::ok(
                id,
                serde_json::to_value(calendars).expect("Calendar serialization cannot fail"),
            ),
            Err(err) => Response::err(id, err.code, err.message),
        },
        "events" => handle_events(id, params, store),
        "get" => handle_get(id, params, store),
        "free" => handle_free(id, params, store),
        "add" => handle_add(id, params, store),
        "update" => handle_update(id, params, store),
        "delete" => handle_delete(id, params, store),
        "test_calendar_source" => handle_test_calendar_source(id, params, store),
        "test_calendar_create" => handle_test_calendar_create(id, params, store),
        "test_calendar_delete" => handle_test_calendar_delete(id, params, store),
        other => Response::err(id, "invalid_input", format!("unknown op: {other}")),
    };

    (op_label, response)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::exit_code;
    use crate::store::{InMemoryStore, SourceInfo};

    /// Test double whose event operations all fail with `StoreError::Calendar`, to pin
    /// the `calendar_error` mapping that the real stores cannot produce on demand. It
    /// is not a copy of `EventKitStore`: `core::handle` with the real `EventKitStore`
    /// is exercised on macOS by the seam-2 suites (`tests/seam2_*.rs`, `eventkit` cases).
    struct FailingStore;

    impl CalendarStore for FailingStore {
        fn calendars(&self) -> Result<Vec<Calendar>, ErrorBody> {
            Ok(vec![Calendar {
                id: "cal-1".to_string(),
                title: "Home".to_string(),
                source: "Local".to_string(),
                source_type: "local".to_string(),
                color: "#007AFF".to_string(),
                writable: true,
                default: true,
            }])
        }

        fn calendar_access(&self) -> &'static str {
            "granted"
        }

        fn occurrences_in_range(
            &self,
            _from: Timestamp,
            _to: Timestamp,
            _calendar_ids: Option<&[String]>,
            _display_tz: &TimeZone,
        ) -> Result<Vec<EventOccurrence>, StoreError> {
            Err(StoreError::Calendar("simulated events failure".into()))
        }

        fn get_event(
            &self,
            _series_id: &str,
            _occurrence_start: Option<Timestamp>,
            _display_tz: &TimeZone,
        ) -> Result<Option<EventOccurrence>, StoreError> {
            Err(StoreError::Calendar("simulated get failure".into()))
        }

        fn create_event(
            &self,
            _event: NewEvent,
            _display_tz: &TimeZone,
        ) -> Result<EventOccurrence, StoreError> {
            Err(StoreError::Calendar("simulated create failure".into()))
        }

        fn update_event(
            &self,
            _series_id: &str,
            _occurrence_start: Option<Timestamp>,
            _changes: EventChanges,
            _span: WriteSpan,
            _display_tz: &TimeZone,
        ) -> Result<EventOccurrence, StoreError> {
            Err(StoreError::Calendar("simulated update failure".into()))
        }

        fn delete_event(
            &self,
            _series_id: &str,
            _occurrence_start: Option<Timestamp>,
            _span: WriteSpan,
            _display_tz: &TimeZone,
        ) -> Result<(), StoreError> {
            Err(StoreError::Calendar("simulated delete failure".into()))
        }

        fn calendar_sources(&self) -> Result<Vec<SourceInfo>, StoreError> {
            Err(StoreError::Calendar(
                "simulated calendar_sources failure".into(),
            ))
        }

        fn create_calendar(
            &self,
            _title: &str,
            _source: Option<&str>,
        ) -> Result<Calendar, StoreError> {
            Err(StoreError::Calendar(
                "simulated create_calendar failure".into(),
            ))
        }

        fn delete_calendar(&self, _id: &str) -> Result<(), StoreError> {
            Err(StoreError::Calendar(
                "simulated delete_calendar failure".into(),
            ))
        }
    }

    struct AtIdStore;

    impl CalendarStore for AtIdStore {
        fn calendars(&self) -> Result<Vec<Calendar>, ErrorBody> {
            Ok(vec![])
        }

        fn calendar_access(&self) -> &'static str {
            "granted"
        }

        fn occurrences_in_range(
            &self,
            _from: Timestamp,
            _to: Timestamp,
            _calendar_ids: Option<&[String]>,
            _display_tz: &TimeZone,
        ) -> Result<Vec<EventOccurrence>, StoreError> {
            Ok(vec![])
        }

        fn get_event(
            &self,
            series_id: &str,
            occurrence_start: Option<Timestamp>,
            _display_tz: &TimeZone,
        ) -> Result<Option<EventOccurrence>, StoreError> {
            let expected_start: Timestamp = "2030-01-14T08:00:00Z".parse().unwrap();
            let expected_end: Timestamp = "2030-01-14T09:00:00Z".parse().unwrap();
            if series_id == "invite-42@google.com"
                && (occurrence_start.is_none() || occurrence_start == Some(expected_start))
            {
                return Ok(Some(EventOccurrence {
                    series_id: series_id.to_string(),
                    occurrence_start,
                    calendar_id: "cal-1".to_string(),
                    calendar_title: "Home".to_string(),
                    title: "Invited meeting".to_string(),
                    start: expected_start,
                    end: expected_end,
                    all_day: false,
                    timezone: Some("UTC".to_string()),
                    location: None,
                    notes: None,
                    url: None,
                    recurrence: occurrence_start.map(|_| "FREQ=WEEKLY;COUNT=2".to_string()),
                    alarms: vec![],
                    attendees: vec![],
                    organizer: None,
                    availability: Availability::Busy,
                }));
            }
            Ok(None)
        }

        fn create_event(
            &self,
            _event: NewEvent,
            _display_tz: &TimeZone,
        ) -> Result<EventOccurrence, StoreError> {
            unreachable!()
        }

        fn update_event(
            &self,
            _series_id: &str,
            _occurrence_start: Option<Timestamp>,
            _changes: EventChanges,
            _span: WriteSpan,
            _display_tz: &TimeZone,
        ) -> Result<EventOccurrence, StoreError> {
            unreachable!()
        }

        fn delete_event(
            &self,
            series_id: &str,
            occurrence_start: Option<Timestamp>,
            _span: WriteSpan,
            _display_tz: &TimeZone,
        ) -> Result<(), StoreError> {
            if series_id == "invite-42@google.com" && occurrence_start.is_none() {
                Ok(())
            } else {
                Err(StoreError::NotFound(series_id.to_string()))
            }
        }

        fn calendar_sources(&self) -> Result<Vec<SourceInfo>, StoreError> {
            unreachable!()
        }

        fn create_calendar(
            &self,
            _title: &str,
            _source: Option<&str>,
        ) -> Result<Calendar, StoreError> {
            unreachable!()
        }

        fn delete_calendar(&self, _id: &str) -> Result<(), StoreError> {
            unreachable!()
        }
    }

    #[test]
    fn calendar_store_errors_map_to_calendar_error_and_op_labels() {
        let store = FailingStore;
        let cases = [
            (
                "events",
                r#"{"v":1,"id":"1","op":"events","params":{"from":"2030-01-01T00:00:00Z","to":"2030-01-02T00:00:00Z"}}"#,
            ),
            (
                "get",
                r#"{"v":1,"id":"2","op":"get","params":{"id":"evt-1"}}"#,
            ),
            (
                "free",
                r#"{"v":1,"id":"3","op":"free","params":{"from":"2030-01-01T00:00:00Z","to":"2030-01-02T00:00:00Z","duration_seconds":1800}}"#,
            ),
        ];

        for (expected_op, req) in cases {
            let (op, resp) = handle(req.as_bytes(), &store, SocketKind::Read);
            assert_eq!(op, expected_op);
            assert!(!resp.ok);
            let err = resp.error.expect("error body");
            assert_eq!(err.code, "calendar_error");
            assert_eq!(exit_code(&err.code), 16);
        }

        let delete_params = json!({"id": "evt-1"});
        let resp = handle_delete(
            "4".to_string(),
            delete_params.as_object().expect("object"),
            &store,
        );
        assert!(!resp.ok);
        let err = resp.error.expect("error body");
        assert_eq!(err.code, "calendar_error");
        assert_eq!(exit_code(&err.code), 16);

        let (op, resp) = handle(
            br#"{"v":1,"id":"5","op":"delete","params":{"id":"evt-1"}}"#,
            &store,
            SocketKind::Read,
        );
        assert_eq!(op, "delete");
        assert!(!resp.ok);
        assert_eq!(resp.error.expect("error body").code, "invalid_input");

        let perm_resp = store_error_response(
            "6".to_string(),
            StoreError::PermissionDenied("no access".into()),
        );
        assert!(!perm_resp.ok);
        let perm_err = perm_resp.error.expect("permission error");
        assert_eq!(perm_err.code, "permission_denied");
        assert_eq!(exit_code(&perm_err.code), 11);
    }

    #[test]
    fn test_calendar_ops_enforce_prefix_and_write_socket() {
        let store = InMemoryStore::seeded();

        // Read socket rejects both hidden ops with invalid_input.
        for (expected_op, req) in [
            (
                "test_calendar_create",
                r#"{"v":1,"id":"1","op":"test_calendar_create","params":{"title":"calctl-test-abc"}}"#,
            ),
            (
                "test_calendar_delete",
                r#"{"v":1,"id":"2","op":"test_calendar_delete","params":{"id":"cal-home"}}"#,
            ),
        ] {
            let (op, resp) = handle(req.as_bytes(), &store, SocketKind::Read);
            assert_eq!(op, expected_op);
            assert!(!resp.ok);
            assert_eq!(resp.error.expect("error").code, "invalid_input");
        }

        // Non-prefixed or bare prefix title rejected.
        for bad_title in ["Personal", "calctl-test-", ""] {
            let params = json!({ "title": bad_title });
            let resp =
                handle_test_calendar_create("3".to_string(), params.as_object().unwrap(), &store);
            assert!(!resp.ok, "expected rejection for {bad_title:?}");
            assert_eq!(resp.error.expect("error").code, "invalid_input");
        }

        // Deleting a real calendar (cal-home) is rejected and leaves it intact.
        let del_home = json!({ "id": "cal-home" });
        let resp =
            handle_test_calendar_delete("4".to_string(), del_home.as_object().unwrap(), &store);
        assert!(!resp.ok);
        assert_eq!(resp.error.expect("error").code, "invalid_input");
        assert!(
            store
                .calendars()
                .unwrap()
                .iter()
                .any(|c| c.id == "cal-home")
        );

        // Deleting an unknown id returns not_found.
        let del_unknown = json!({ "id": "no-such-cal" });
        let resp =
            handle_test_calendar_delete("5".to_string(), del_unknown.as_object().unwrap(), &store);
        assert!(!resp.ok);
        assert_eq!(resp.error.expect("error").code, "not_found");

        // Creating and deleting a valid calctl-test-* calendar succeeds.
        let create_params = json!({ "title": "calctl-test-unit1" });
        let created = handle_test_calendar_create(
            "6".to_string(),
            create_params.as_object().unwrap(),
            &store,
        );
        assert!(created.ok, "create failed: {created:?}");
        let cal_id = created.result.unwrap()["id"].as_str().unwrap().to_string();
        assert!(store.calendars().unwrap().iter().any(|c| c.id == cal_id));

        let del_params = json!({ "id": cal_id });
        let deleted =
            handle_test_calendar_delete("7".to_string(), del_params.as_object().unwrap(), &store);
        assert!(deleted.ok, "delete failed: {deleted:?}");
        assert!(!store.calendars().unwrap().iter().any(|c| c.id == cal_id));
    }

    #[test]
    fn test_calendar_source_resolves_without_creating_a_calendar() {
        let store = InMemoryStore::seeded();
        let before = store.calendars().unwrap().len();
        let resolve = |id: &str, params: &str| {
            let req =
                format!(r#"{{"v":1,"id":"{id}","op":"test_calendar_source","params":{params}}}"#);
            handle(req.as_bytes(), &store, SocketKind::Write)
        };

        let (op, local) = resolve("1", "{}");
        assert_eq!(op, "test_calendar_source");
        assert!(local.ok, "resolve failed: {local:?}");
        assert_eq!(
            local.result.unwrap(),
            json!({ "title": "Local", "source_type": "local" })
        );

        let (_, named) = resolve("2", r#"{"source":"iCloud"}"#);
        assert!(named.ok, "resolve failed: {named:?}");
        assert_eq!(named.result.unwrap()["source_type"], "caldav");

        for params in [r#"{"source":"Nope"}"#, r#"{"source":7}"#] {
            let (_, resp) = resolve("3", params);
            assert!(!resp.ok, "expected rejection for {params}");
            assert_eq!(resp.error.expect("error").code, "invalid_input");
        }

        let (_, on_read) = handle(
            br#"{"v":1,"id":"4","op":"test_calendar_source","params":{}}"#,
            &store,
            SocketKind::Read,
        );
        assert!(!on_read.ok);
        assert_eq!(store.calendars().unwrap().len(), before);
    }

    #[test]
    fn test_calendar_create_uses_local_source_unless_one_is_named() {
        let store = InMemoryStore::seeded();
        let create = |id: &str, params: Value| {
            handle_test_calendar_create(id.to_string(), params.as_object().unwrap(), &store)
        };

        let local = create("1", json!({ "title": "calctl-test-local" }));
        assert!(local.ok, "create failed: {local:?}");
        assert_eq!(local.result.unwrap()["source_type"], "local");

        let named = create(
            "2",
            json!({ "title": "calctl-test-named", "source": "iCloud" }),
        );
        assert!(named.ok, "create failed: {named:?}");
        let named = named.result.unwrap();
        assert_eq!(named["source"], "iCloud");
        assert_eq!(named["source_type"], "caldav");

        for (id, source) in [
            ("3", json!("Subscribed Calendars")),
            ("4", json!("Nope")),
            ("5", json!(7)),
        ] {
            let resp = create(id, json!({ "title": "calctl-test-bad", "source": source }));
            assert!(!resp.ok, "expected rejection for source {source}");
            assert_eq!(resp.error.expect("error").code, "invalid_input");
        }
        assert!(
            !store
                .calendars()
                .unwrap()
                .iter()
                .any(|c| c.title == "calctl-test-bad")
        );
    }

    #[test]
    fn event_id_containing_at_sign_works_bare_and_with_occurrence_suffix() {
        let store = AtIdStore;

        // With occurrence suffix: splits on last `@`.
        let (_, resp_occ) = handle(
            br#"{"v":1,"id":"1","op":"get","params":{"id":"invite-42@google.com@2030-01-14T08:00:00Z"}}"#,
            &store,
            SocketKind::Read,
        );
        assert!(resp_occ.ok, "expected ok, got: {resp_occ:?}");
        let res_occ = resp_occ.result.unwrap();
        assert_eq!(res_occ["series_id"], "invite-42@google.com");
        assert_eq!(res_occ["id"], "invite-42@google.com@2030-01-14T08:00:00Z");

        // Bare id containing `@`: falls back to bare lookup when event exists.
        let (_, resp_bare) = handle(
            br#"{"v":1,"id":"2","op":"get","params":{"id":"invite-42@google.com"}}"#,
            &store,
            SocketKind::Read,
        );
        assert!(resp_bare.ok, "expected ok, got: {resp_bare:?}");
        let res_bare = resp_bare.result.unwrap();
        assert_eq!(res_bare["series_id"], "invite-42@google.com");
        assert_eq!(res_bare["id"], "invite-42@google.com");

        // Bare id containing `@` also works for delete.
        let del_params = json!({ "id": "invite-42@google.com" });
        let resp_del = handle_delete("3".to_string(), del_params.as_object().unwrap(), &store);
        assert!(resp_del.ok, "expected ok delete, got: {resp_del:?}");

        // Malformed occurrence ids that do not exist remain invalid_input.
        for bad in [
            "evt-standup@not-a-timestamp",
            "evt-standup@2030-01-14",
            "evt-standup@",
            "@2030-01-14T08:00:00Z",
        ] {
            let req = json!({"v": 1, "id": "4", "op": "get", "params": {"id": bad}});
            let (_, resp) = handle(req.to_string().as_bytes(), &store, SocketKind::Read);
            assert!(!resp.ok, "expected error for {bad}");
            assert_eq!(
                resp.error.expect("error").code,
                "invalid_input",
                "expected invalid_input for {bad}"
            );
        }
    }
}
