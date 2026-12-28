//! What a refused or failed request is answered with.

use serde_json::{Value, json};

pub fn failure(reason: &str) -> Value {
    json!({ "ok": false, "error": reason })
}

pub fn errno_failure(error: &std::io::Error) -> Value {
    json!({ "ok": false, "errno": error.raw_os_error().unwrap_or(0) })
}
