use serde_json::{Value, json};

use crate::protocol::{PROTOCOL_VERSION, Response};
use crate::store::CalendarStore;

pub fn handle(line: &[u8], store: &dyn CalendarStore) -> (&'static str, Response) {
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

    if let Some(params) = obj.get("params")
        && !params.is_object()
    {
        return (
            "invalid",
            Response::err(id, "invalid_input", "field `params` must be an object"),
        );
    }

    match op {
        "ping" => (
            "ping",
            Response::ok(
                id,
                json!({
                    "daemon": env!("CARGO_PKG_VERSION"),
                    "protocol": PROTOCOL_VERSION,
                    "calendar_access": store.calendar_access(),
                }),
            ),
        ),
        "calendars" => {
            let response = match store.calendars() {
                Ok(calendars) => Response::ok(
                    id,
                    serde_json::to_value(calendars).expect("Calendar serialization cannot fail"),
                ),
                Err(err) => Response::err(id, err.code, err.message),
            };
            ("calendars", response)
        }
        other => (
            "invalid",
            Response::err(id, "invalid_input", format!("unknown op: {other}")),
        ),
    }
}
