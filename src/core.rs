use jiff::tz::TimeZone;
use serde::Serialize;
use serde_json::{Map, Value, json};

use crate::dates::{format_timestamp_in_tz, parse_rfc3339, process_timezone};
use crate::protocol::{PROTOCOL_VERSION, Response};
use crate::store::{Attendee, Availability, Calendar, CalendarStore, EventOccurrence, Organizer};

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

fn handle_events(
    req_id: String,
    params: &Map<String, Value>,
    store: &dyn CalendarStore,
) -> Response {
    let Some(from_str) = params.get("from").and_then(Value::as_str) else {
        return Response::err(req_id, "invalid_input", "missing or non-string `from`");
    };
    let Some(to_str) = params.get("to").and_then(Value::as_str) else {
        return Response::err(req_id, "invalid_input", "missing or non-string `to`");
    };

    let from = match parse_rfc3339(from_str) {
        Ok(ts) => ts,
        Err(e) => return Response::err(req_id, "invalid_input", format!("invalid `from`: {e}")),
    };
    let to = match parse_rfc3339(to_str) {
        Ok(ts) => ts,
        Err(e) => return Response::err(req_id, "invalid_input", format!("invalid `to`: {e}")),
    };
    if from >= to {
        return Response::err(
            req_id,
            "invalid_input",
            "invalid range: `from` must be before `to`",
        );
    }

    let requested_calendars: Vec<String> = match params.get("calendars") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(arr)) => {
            let mut out = Vec::with_capacity(arr.len());
            for item in arr {
                let Some(s) = item.as_str() else {
                    return Response::err(
                        req_id,
                        "invalid_input",
                        "`calendars` entries must be strings",
                    );
                };
                out.push(s.to_string());
            }
            out
        }
        Some(_) => {
            return Response::err(req_id, "invalid_input", "`calendars` must be an array");
        }
    };

    let calendar_ids = if requested_calendars.is_empty() {
        None
    } else {
        let all_calendars = store.calendars();
        match resolve_calendar_ids(&requested_calendars, &all_calendars) {
            Ok(ids) => Some(ids),
            Err(msg) => return Response::err(req_id, "not_found", msg),
        }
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
    let mut occs = store.occurrences_in_range(from, to, calendar_ids.as_deref(), &tz);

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

fn handle_get(req_id: String, params: &Map<String, Value>, store: &dyn CalendarStore) -> Response {
    let Some(raw_id) = params.get("id").and_then(Value::as_str) else {
        return Response::err(req_id, "invalid_input", "missing or non-string `id`");
    };
    if raw_id.is_empty() {
        return Response::err(req_id, "invalid_input", "`id` must not be empty");
    }

    let (series_id, occurrence_start) = match raw_id.rsplit_once('@') {
        Some((prefix, suffix)) => {
            if prefix.is_empty() {
                return Response::err(
                    req_id,
                    "invalid_input",
                    format!("malformed occurrence id `{raw_id}`: missing series id"),
                );
            }
            match parse_rfc3339(suffix) {
                Ok(ts) => (prefix, Some(ts)),
                Err(e) => {
                    return Response::err(
                        req_id,
                        "invalid_input",
                        format!("malformed occurrence id `{raw_id}`: {e}"),
                    );
                }
            }
        }
        None => (raw_id, None),
    };

    let tz = process_timezone();
    match store.get_event(series_id, occurrence_start, &tz) {
        Some(occ) => {
            let rendered = render_event(occ, &tz);
            Response::ok(
                req_id,
                serde_json::to_value(rendered).expect("EventJson serialization cannot fail"),
            )
        }
        None => Response::err(req_id, "not_found", format!("event not found: {raw_id}")),
    }
}

pub fn handle(line: &[u8], store: &dyn CalendarStore) -> Response {
    let val: Value = match serde_json::from_slice(line) {
        Ok(val) => val,
        Err(e) => return Response::err("", "invalid_input", format!("invalid JSON request: {e}")),
    };

    let Some(obj) = val.as_object() else {
        return Response::err("", "invalid_input", "request must be a JSON object");
    };

    let id = match obj.get("id") {
        Some(Value::String(s)) => s.clone(),
        _ => String::new(),
    };

    // Check protocol version `v` before decoding `op` or other fields.
    match obj.get("v") {
        Some(v) if v.as_u64() == Some(u64::from(PROTOCOL_VERSION)) => {}
        Some(v) if v.is_i64() || v.is_u64() => {
            return Response::err(
                id,
                "protocol_mismatch",
                format!("unsupported protocol version {v}, daemon expects v{PROTOCOL_VERSION}"),
            );
        }
        _ => {
            return Response::err(
                id,
                "invalid_input",
                "missing or non-integer protocol version `v`",
            );
        }
    }

    if let Some(id_val) = obj.get("id")
        && !id_val.is_string()
    {
        return Response::err("", "invalid_input", "field `id` must be a string");
    }

    let Some(op) = obj.get("op").and_then(Value::as_str) else {
        return Response::err(id, "invalid_input", "missing or non-string field `op`");
    };

    let empty_params = Map::new();
    let params = match obj.get("params") {
        None => &empty_params,
        Some(Value::Object(map)) => map,
        Some(_) => return Response::err(id, "invalid_input", "field `params` must be an object"),
    };

    match op {
        "ping" => Response::ok(
            id,
            json!({
                "daemon": env!("CARGO_PKG_VERSION"),
                "protocol": PROTOCOL_VERSION,
            }),
        ),
        "calendars" => Response::ok(
            id,
            serde_json::to_value(store.calendars()).expect("Calendar serialization cannot fail"),
        ),
        "events" => handle_events(id, params, store),
        "get" => handle_get(id, params, store),
        other => Response::err(id, "invalid_input", format!("unknown op: {other}")),
    }
}
