//! FERRUM integration contract v1 (`ferrum.integration.v1`).
//! Machine-readable source: `contracts/ferrum.integration.v1.json` in the repo.

use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

pub const PROTO: &str = "ferrum.integration.v1";
pub const CONTRACT_VERSION: &str = "1.0.0";
pub const SOURCE_GATEWAY: &str = "evolution-gateway";

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// Wraps data in the versioned contract envelope.
pub fn envelope(kind: &str, id: &str, data: Value) -> Value {
    json!({
        "proto": PROTO,
        "type": kind,
        "id": id,
        "ts": now_ms(),
        "source": SOURCE_GATEWAY,
        "data": data
    })
}

/// Accepts a caller supplied request id when it is short and inert; otherwise
/// generates a fresh id so that no header/control characters leak into logs.
pub fn request_id(provided: Option<&str>) -> String {
    if let Some(candidate) = provided.map(str::trim) {
        if !candidate.is_empty()
            && candidate.len() <= 64
            && candidate
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ':'))
        {
            return candidate.to_string();
        }
    }
    format!("gw-{}", now_ms())
}

pub fn http_status(code: &str) -> u16 {
    match code {
        "invalid_api_key" => 401,
        "invalid_request" | "invalid_json" | "identity_required" => 400,
        "identity_mismatch" => 409,
        "not_found" => 404,
        "request_too_large" => 413,
        "daily_limit_exceeded" => 429,
        "all_providers_failed" => 502,
        "no_provider_available" => 503,
        "request_budget_exceeded" => 504,
        "jarvis_unavailable" => 503,
        "jarvis_busy" => 409,
        "jarvis_error" => 502,
        "jarvis_timeout" => 504,
        "jarvis_denied" | "privacy_denied" => 403,
        "mode_blocked" => 409,
        "telemetry_stale" | "telemetry_unavailable" => 503,
        "model_unavailable" => 503,
        "cancelled" => 499,
        "timeout" => 504,
        "contract_unsupported" => 426,
        "offline" => 503,
        _ => 500,
    }
}

pub fn retryable(code: &str) -> bool {
    matches!(
        code,
        "daily_limit_exceeded"
            | "all_providers_failed"
            | "no_provider_available"
            | "request_budget_exceeded"
            | "jarvis_unavailable"
            | "jarvis_busy"
            | "jarvis_error"
            | "jarvis_timeout"
            | "telemetry_stale"
            | "telemetry_unavailable"
            | "model_unavailable"
            | "timeout"
            | "offline"
    )
}

/// Maps the GW identity error codes added by CA07-G1-B; they are never retryable
/// and are not part of the legacy JARVIS mapping.
pub fn map_identity_error(code: &str) -> &'static str {
    match code {
        "identity_required" => "identity_required",
        "identity_mismatch" => "identity_mismatch",
        "id_space_exhausted" => "jarvis_unavailable",
        _ => "invalid_request",
    }
}

/// Maps error codes emitted by ferrum-jarvis (`e01b-stdio/1`) to contract codes.
pub fn map_jarvis_code(code: &str) -> &'static str {
    match code {
        "bridge_unavailable" => "jarvis_unavailable",
        "busy" => "jarvis_busy",
        "denied" => "jarvis_denied",
        "privacy_denied" => "privacy_denied",
        "mode_blocked" => "mode_blocked",
        "expired" | "stale_seq" => "telemetry_stale",
        "unavailable" | "export_disabled" | "bad_binding" | "untrusted_key"
        | "pairing_changed" | "invalid_signature" | "clock_fault" => "telemetry_unavailable",
        "model_unavailable" | "fcc_unavailable" => "model_unavailable",
        "cancelled" => "cancelled",
        "timeout" => "jarvis_timeout",
        "bad_request" | "bad_input" | "bad_id" | "bad_mode" | "not_active" => "invalid_request",
        _ => "jarvis_error",
    }
}

pub fn error_data(code: &str, message: impl Into<String>) -> Value {
    json!({
        "code": code,
        "message": message.into(),
        "retryable": retryable(code)
    })
}

pub fn assistant_error_envelope(id: &str, code: &str, message: impl Into<String>) -> Value {
    envelope("assistant.error", id, error_data(code, message))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn envelope_contains_contract_fields() {
        let value = envelope("assistant.delta", "turn-1", json!({"text": "Hallo"}));
        assert_eq!(value["proto"], PROTO);
        assert_eq!(value["type"], "assistant.delta");
        assert_eq!(value["id"], "turn-1");
        assert_eq!(value["source"], SOURCE_GATEWAY);
        assert!(value["ts"].as_u64().unwrap() > 0);
        assert_eq!(value["data"]["text"], "Hallo");
    }

    #[test]
    fn request_id_rejects_unsafe_values() {
        assert_eq!(request_id(Some("turn-7")), "turn-7");
        let unsafe_id = request_id(Some("bad\nid"));
        assert!(unsafe_id.starts_with("gw-"));
        assert!(request_id(Some(&"x".repeat(65))).starts_with("gw-"));
    }

    #[test]
    fn jarvis_codes_map_to_contract_codes() {
        assert_eq!(map_jarvis_code("privacy_denied"), "privacy_denied");
        assert_eq!(map_jarvis_code("busy"), "jarvis_busy");
        assert_eq!(map_jarvis_code("expired"), "telemetry_stale");
        assert_eq!(map_jarvis_code("stale_seq"), "telemetry_stale");
        assert_eq!(map_jarvis_code("invalid_signature"), "telemetry_unavailable");
        assert_eq!(map_jarvis_code("fcc_unavailable"), "model_unavailable");
        assert_eq!(map_jarvis_code("whatever"), "jarvis_error");
    }
}
