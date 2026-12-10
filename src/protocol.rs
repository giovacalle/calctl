use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const PROTOCOL_VERSION: u32 = 1;

#[derive(Debug, Serialize)]
pub struct Request {
    pub v: u32,
    pub id: String,
    pub op: String,
    pub params: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ErrorBody {
    pub code: String,
    pub message: String,
}

impl ErrorBody {
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
        }
    }
}

#[derive(Debug, Serialize)]
pub struct ErrorEnvelope {
    pub error: ErrorBody,
}

pub fn exit_code(code: &str) -> u8 {
    match code {
        "usage" => 2,
        "daemon_unavailable" => 10,
        "permission_denied" => 11,
        "not_found" => 12,
        "writes_disabled" => 13,
        "invalid_input" => 14,
        "protocol_mismatch" => 15,
        "calendar_error" => 16,
        "host_unreachable" => 20,
        _ => 1,
    }
}
