//! CA07-G1-B identity primitives for the Gateway/JARVIS Ask path.
//!
//! Identity values are equality tokens, not credentials.

use serde_json::{json, Value};

pub const CAPABILITY_IDENTITY_V1: &str = "identity.v1";
pub const CAPABILITY_PROBE_NOSPAWN: &str = "probe.nospawn";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum IdentityMode {
    #[default]
    Legacy,
    Strict,
}

impl IdentityMode {
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "legacy" => Some(Self::Legacy),
            "strict" => Some(Self::Strict),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Legacy => "legacy",
            Self::Strict => "strict",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DispatchEvidence {
    NotSent,
    // Kept in the type for contract completeness. G1-B never emits it because
    // `rejected_by_child` stays disabled until the JARVIS binary provenance
    // conditions are satisfied.
    RejectedByChild,
    Unknown,
}

impl DispatchEvidence {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NotSent => "not_sent",
            Self::RejectedByChild => "rejected_by_child",
            Self::Unknown => "unknown",
        }
    }
}

/// Generates a fresh 128-bit instance identifier as 32 lowercase hex digits.
pub fn new_instance_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

/// Validates the canonical text form: 32 lowercase hexadecimal digits.
pub fn is_valid_instance_id(value: &str) -> bool {
    value.len() == 32
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// Kanonische Turn-Referenz. `jarvisInstanceId` ist null, solange kein Kind
/// fuer diesen Turn gebunden wurde (z. B. Fehler vor dem Kind-Spawn).
pub fn turn_ref(
    gateway_instance_id: &str,
    jarvis_instance_id: Option<&str>,
    turn: u32,
    ask_seq: u64,
) -> Value {
    json!({
        "gatewayInstanceId": gateway_instance_id,
        "jarvisInstanceId": jarvis_instance_id,
        "turn": turn,
        "askSeq": ask_seq
    })
}

/// Adds the dispatch attestation fields to an error payload.
pub fn with_dispatch_attestation(
    mut data: Value,
    turn_ref: Option<Value>,
    dispatched: bool,
    evidence: DispatchEvidence,
) -> Value {
    if let Some(object) = data.as_object_mut() {
        object.insert(
            "turnRef".to_string(),
            turn_ref.unwrap_or(Value::Null),
        );
        object.insert("dispatched".to_string(), json!(dispatched));
        object.insert(
            "dispatchEvidence".to_string(),
            json!(evidence.as_str()),
        );
    }
    data
}
