//! V06C-EARLY: data contract `vortek.voice.calibration.v1`.
//!
//! The profile is strictly validated on load and before save/apply. Unknown
//! fields, forbidden protection fields, out-of-corridor values and failed
//! quality gates are rejected with explicit error codes. Nothing in this
//! module touches audio, hardware, files or the network.

use crate::error::{VoiceError, VoiceResult};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeSet;

pub const SCHEMA_V1: &str = "vortek.voice.calibration.v1";
pub const CORRIDOR_DB: f32 = 3.0;
pub const SOURCE_GUIDED_WIZARD: &str = "guided_wizard";

pub const THRESHOLD_MIN_DB: f32 = -65.0;
pub const THRESHOLD_MAX_DB: f32 = -20.0;
pub const FLOOR_MIN_DB: f32 = -85.0;
pub const FLOOR_MAX_DB: f32 = -25.0;
pub const NOISE_MARGIN_MIN_DB: f32 = 6.0;
pub const NOISE_MARGIN_MAX_DB: f32 = 18.0;
pub const SPEECH_START_MIN_MS: u32 = 80;
pub const SPEECH_START_MAX_MS: u32 = 250;
pub const PAUSE_MIN_MS: u32 = 200;
pub const PAUSE_MAX_MS: u32 = 900;
pub const SPEECH_END_MIN_MS: u32 = 300;
pub const SPEECH_END_MAX_MS: u32 = 1_500;
pub const MAX_SPEECH_MIN_MS: u32 = 5_000;
pub const MAX_SPEECH_MAX_MS: u32 = 30_000;
pub const END_EXTENSION_MAX_MS: u32 = 1_000;
pub const MAX_END_MAX_MS: u32 = 3_000;
pub const PRE_ROLL_MIN_MS: u32 = 200;
pub const PRE_ROLL_MAX_MS: u32 = 500;
pub const ECHO_MARGIN_MIN_DB: f32 = 0.0;
pub const ECHO_MARGIN_MAX_DB: f32 = 12.0;
pub const POST_SPEECH_GUARD_MIN_MS: u32 = 150;
pub const POST_SPEECH_GUARD_MAX_MS: u32 = 400;

/// Standard phrases added to `wake::STOP_PHRASES` by ADR-04. `added` in a
/// profile may only name entries from this list.
pub const APPROVED_ADDED_PHRASES: &[&str] = &[
    "wait",
    "hold on",
    "hör mal kurz auf",
    "hoer mal kurz auf",
    "das reicht",
];

/// Protection fields that must never appear in a calibration profile.
pub const FORBIDDEN_FIELDS: &[&str] = &[
    "echo_mode",
    "echo_cancellation",
    "echo_half_duplex",
    "echo_guard_db",
    "echo_attenuation_db",
    "barge_in_min_ms",
    "barge_gap_ms",
    "barge_window_ms",
    "barge_endpoint_ms",
    "min_ptt_ms",
    "barge_guard_ms",
    "wake_phrases",
];

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct EngineInfo {
    pub name: String,
    pub version: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Measurements {
    pub noise_floor_dbfs: f32,
    pub speech_level_dbfs: f32,
    pub snr_db: f32,
    pub clipping_ratio: f32,
    pub speech_ratio: f32,
    pub syllables_per_second: f32,
    pub pause_p50_ms: u32,
    pub pause_p90_ms: u32,
}

impl Default for Measurements {
    fn default() -> Self {
        Self {
            noise_floor_dbfs: -60.0,
            speech_level_dbfs: -20.0,
            snr_db: 0.0,
            clipping_ratio: 0.0,
            speech_ratio: 0.0,
            syllables_per_second: 0.0,
            pause_p50_ms: 0,
            pause_p90_ms: 0,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct GateResult {
    pub id: String,
    pub passed: bool,
    pub value: f32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max: Option<f32>,
    /// V06C practical: second, higher statistical warning threshold. Exceeding
    /// it alone is still a warning (Limited) as long as no hard technical
    /// criterion fails. Never a hard exclusion limit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warn_max: Option<f32>,
}

impl GateResult {
    pub fn min(id: &str, value: f32, min: f32) -> Self {
        Self {
            id: id.to_string(),
            passed: value >= min,
            value,
            min: Some(min),
            max: None,
            warn_max: None,
        }
    }

    pub fn max(id: &str, value: f32, max: f32) -> Self {
        Self {
            id: id.to_string(),
            passed: value <= max,
            value,
            min: None,
            max: Some(max),
            warn_max: None,
        }
    }

    /// Statistical criterion: `max` is the Suitable target, `warn_max` is a
    /// further warning threshold. Values above `max` stay warnings only.
    pub fn max_stat(id: &str, value: f32, max: f32, warn_max: f32) -> Self {
        let mut gate = Self::max(id, value, max);
        gate.warn_max = Some(warn_max);
        gate
    }

    pub fn range(id: &str, value: f32, min: f32, max: f32) -> Self {
        Self {
            id: id.to_string(),
            passed: value >= min && value <= max,
            value,
            min: Some(min),
            max: Some(max),
            warn_max: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct QualityGate {
    pub passed: bool,
    pub gates: Vec<GateResult>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ProfileVad {
    pub threshold_db: f32,
    pub baseline_threshold_dbfs: f32,
    pub threshold_corridor_db: f32,
    pub noise_margin_db: f32,
    pub noise_floor_baseline_dbfs: f32,
    pub noise_floor_corridor_db: f32,
    pub speech_start_ms: u32,
    pub pause_ms: u32,
    pub speech_end_ms: u32,
    pub max_speech_ms: u32,
    pub end_extension_ms: u32,
    pub max_end_ms: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ProfileEcho {
    pub measured: bool,
    pub residual_margin_db: f32,
    pub post_speech_guard_ms: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ProfilePhrases {
    pub standard_version: u32,
    pub use_standard: bool,
    pub added: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct CalibrationProfile {
    pub schema: String,
    pub profile_id: String,
    pub created_utc_ms: u64,
    pub updated_utc_ms: u64,
    pub engine: EngineInfo,
    pub source: String,
    pub microphone_hint: Option<String>,
    pub measurements: Measurements,
    pub quality_gate: QualityGate,
    pub vad: ProfileVad,
    pub pre_roll_ms: u32,
    pub echo: ProfileEcho,
    pub phrases: ProfilePhrases,
}

fn invalid(code: &str, message: impl Into<String>) -> VoiceError {
    VoiceError::new(code, message)
}

fn finite(value: f32) -> bool {
    value.is_finite()
}

fn in_range(value: f32, min: f32, max: f32) -> bool {
    finite(value) && value >= min - 1e-4 && value <= max + 1e-4
}

fn scan_forbidden(value: &Value, path: &str) -> Option<String> {
    match value {
        Value::Object(map) => {
            for (key, child) in map {
                let next = if path.is_empty() { key.clone() } else { format!("{path}.{key}") };
                if FORBIDDEN_FIELDS.iter().any(|f| f.eq_ignore_ascii_case(key)) {
                    return Some(next);
                }
                if let Some(hit) = scan_forbidden(child, &next) {
                    return Some(hit);
                }
            }
            None
        }
        Value::Array(items) => {
            for (i, child) in items.iter().enumerate() {
                if let Some(hit) = scan_forbidden(child, &format!("{path}[{i}]")) {
                    return Some(hit);
                }
            }
            None
        }
        _ => None,
    }
}

fn valid_uuid_v4(id: &str) -> bool {
    let parts: Vec<&str> = id.split('-').collect();
    if parts.len() != 5 {
        return false;
    }
    let lens = [8usize, 4, 4, 4, 12];
    if parts.iter().zip(lens.iter()).any(|(p, l)| p.len() != *l) {
        return false;
    }
    let hex = |s: &str| s.chars().all(|c| c.is_ascii_hexdigit());
    if !parts.iter().all(|p| hex(p)) {
        return false;
    }
    let variant_ok = matches!(parts[3].chars().next(), Some('8' | '9' | 'a' | 'b' | 'A' | 'B'));
    parts[2].starts_with('4') && variant_ok
}

/// Tiny local identifier generator (UUID-v4-shaped, no external crate).
/// Not a security token; it only identifies a local non-biometric profile.
pub fn new_profile_id(now_ms: u64, counter: u64) -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let c = counter ^ COUNTER.fetch_add(1, Ordering::Relaxed);
    let mut state = now_ms ^ (c.wrapping_mul(0x9E37_79B9_7F4A_7C15)) ^ 0x5EED_1234_ABCD_5678;
    let mut next = || {
        // xorshift64*
        state ^= state >> 12;
        state ^= state << 25;
        state ^= state >> 27;
        let v = state.wrapping_mul(0x2545_F491_4F6C_DD1D);
        (v >> 32) as u32
    };
    let a = next();
    let b = next();
    let c1 = next();
    let d = next();
    let lo = next() as u64 | 0x0000_0001_0000_0000;
    format!(
        "{:08x}-{:04x}-4{:03x}-{:04x}-{:012x}",
        a,
        (b >> 16) & 0xffff,
        c1 & 0x0fff,
        0x8000 | ((d >> 16) & 0x3fff),
        lo & 0xffff_ffff_ffff
    )
}

impl CalibrationProfile {
    /// Parse and fully validate a profile from JSON text.
    pub fn from_json_str(text: &str) -> VoiceResult<Self> {
        let value: Value = serde_json::from_str(text)
            .map_err(|e| invalid("calib_invalid_json", format!("Kalibrierprofil ist kein gueltiges JSON: {e}")))?;
        if let Some(hit) = scan_forbidden(&value, "") {
            return Err(invalid(
                "calib_forbidden_field",
                format!("Kalibrierprofil enthaelt ein verbotenes Schutzfeld: {hit}"),
            ));
        }
        let profile: Self = serde_json::from_value(value).map_err(|e| {
            invalid(
                "calib_invalid_schema",
                format!("Kalibrierprofil passt nicht zu {SCHEMA_V1}: {e}"),
            )
        })?;
        profile.validate()?;
        Ok(profile)
    }

    pub fn to_json_string(&self) -> VoiceResult<String> {
        serde_json::to_string_pretty(self)
            .map_err(|e| invalid("calib_serialize_failed", format!("Kalibrierprofil nicht serialisierbar: {e}")))
    }

    /// Validate every contract rule. Returns explicit error codes, never clamps.
    pub fn validate(&self) -> VoiceResult<()> {
        if self.schema != SCHEMA_V1 {
            return Err(invalid(
                "calib_schema_unsupported",
                format!("nicht unterstuetzte Schema-ID '{}' (erwartet {SCHEMA_V1})", self.schema),
            ));
        }
        if !valid_uuid_v4(&self.profile_id) {
            return Err(invalid("calib_invalid_profile_id", "profile_id muss eine UUID v4 sein"));
        }
        if self.created_utc_ms == 0 || self.updated_utc_ms < self.created_utc_ms {
            return Err(invalid("calib_invalid_timestamp", "updated_utc_ms muss >= created_utc_ms sein"));
        }
        if self.engine.name != "ferrum-voice" || self.engine.version.trim().is_empty() {
            return Err(invalid("calib_invalid_engine", "engine.name/version ungueltig"));
        }
        if self.source != SOURCE_GUIDED_WIZARD {
            return Err(invalid("calib_invalid_source", "source muss guided_wizard sein"));
        }
        if let Some(hint) = &self.microphone_hint {
            if hint.chars().count() > 80 || hint.contains('/') || hint.contains('\\') {
                return Err(invalid(
                    "calib_invalid_microphone_hint",
                    "microphone_hint darf hoechstens 80 Zeichen und keine Pfade enthalten",
                ));
            }
        }
        self.validate_measurements()?;
        self.validate_gate()?;
        self.validate_vad()?;
        if !(PRE_ROLL_MIN_MS..=PRE_ROLL_MAX_MS).contains(&self.pre_roll_ms) {
            return Err(invalid(
                "calib_out_of_corridor",
                format!(
                    "pre_roll_ms {} liegt ausserhalb {PRE_ROLL_MIN_MS}..{PRE_ROLL_MAX_MS}",
                    self.pre_roll_ms
                ),
            ));
        }
        if !in_range(self.echo.residual_margin_db, ECHO_MARGIN_MIN_DB, ECHO_MARGIN_MAX_DB) {
            return Err(invalid(
                "calib_out_of_corridor",
                format!(
                    "echo.residual_margin_db {} liegt ausserhalb {ECHO_MARGIN_MIN_DB}..{ECHO_MARGIN_MAX_DB}",
                    self.echo.residual_margin_db
                ),
            ));
        }
        if !(POST_SPEECH_GUARD_MIN_MS..=POST_SPEECH_GUARD_MAX_MS).contains(&self.echo.post_speech_guard_ms) {
            return Err(invalid(
                "calib_out_of_corridor",
                format!(
                    "echo.post_speech_guard_ms {} liegt ausserhalb {POST_SPEECH_GUARD_MIN_MS}..{POST_SPEECH_GUARD_MAX_MS}",
                    self.echo.post_speech_guard_ms
                ),
            ));
        }
        if self.phrases.standard_version != 1 {
            return Err(invalid("calib_invalid_phrases", "phrases.standard_version muss 1 sein"));
        }
        if self.phrases.added.len() > 8 {
            return Err(invalid("calib_invalid_phrases", "phrases.added darf hoechstens 8 Eintraege haben"));
        }
        let mut seen = BTreeSet::new();
        for phrase in &self.phrases.added {
            let norm = phrase.trim().to_lowercase();
            if !APPROVED_ADDED_PHRASES.iter().any(|p| *p == norm) {
                return Err(invalid(
                    "calib_invalid_phrases",
                    format!("phrase '{}' ist nicht in der freigegebenen Liste", phrase),
                ));
            }
            let words = norm.split_whitespace().count();
            if words == 0 || words > 4 {
                return Err(invalid("calib_invalid_phrases", "jede Zusatzphrase braucht 1 bis 4 Woerter"));
            }
            if !seen.insert(norm) {
                return Err(invalid("calib_invalid_phrases", "doppelte Zusatzphrase"));
            }
        }
        Ok(())
    }

    fn validate_measurements(&self) -> VoiceResult<()> {
        let m = &self.measurements;
        let checks = [
            ("measurements.noise_floor_dbfs", m.noise_floor_dbfs, -100.0, 0.0),
            ("measurements.speech_level_dbfs", m.speech_level_dbfs, -100.0, 0.0),
            ("measurements.snr_db", m.snr_db, 0.0, 100.0),
            ("measurements.clipping_ratio", m.clipping_ratio, 0.0, 1.0),
            ("measurements.speech_ratio", m.speech_ratio, 0.0, 1.0),
            ("measurements.syllables_per_second", m.syllables_per_second, 0.0, 20.0),
        ];
        for (name, value, min, max) in checks {
            if !in_range(value, min, max) {
                return Err(invalid("calib_out_of_corridor", format!("{name} {value} liegt ausserhalb {min}..{max}")));
            }
        }
        if m.pause_p50_ms > m.pause_p90_ms || m.pause_p90_ms > 10_000 {
            return Err(invalid("calib_out_of_corridor", "pause_p50_ms/pause_p90_ms ungueltig"));
        }
        Ok(())
    }

    fn validate_gate(&self) -> VoiceResult<()> {
        if self.quality_gate.gates.is_empty() {
            return Err(invalid("calib_invalid_gate", "quality_gate.gates darf nicht leer sein"));
        }
        let mut ids = BTreeSet::new();
        for gate in &self.quality_gate.gates {
            if gate.id.trim().is_empty() || !finite(gate.value) {
                return Err(invalid("calib_invalid_gate", "Gate braucht id und endlichen Wert"));
            }
            if !ids.insert(gate.id.clone()) {
                return Err(invalid("calib_invalid_gate", format!("doppelte Gate-ID '{}'", gate.id)));
            }
            if gate.passed != gate_is_passed(gate) {
                return Err(invalid("calib_invalid_gate", format!("Gate '{}' hat inkonsistentes passed", gate.id)));
            }
        }
        if !self.quality_gate.passed {
            return Err(invalid("calib_gate_not_passed", "Qualitaetsgate nicht bestanden – Profil wird nicht uebernommen"));
        }
        if self.quality_gate.gates.iter().any(|g| !g.passed) {
            return Err(invalid("calib_gate_not_passed", "mindestens ein Gate ist nicht bestanden"));
        }
        Ok(())
    }

    fn validate_vad(&self) -> VoiceResult<()> {
        let v = &self.vad;
        for (name, value) in [
            ("vad.threshold_db", v.threshold_db),
            ("vad.baseline_threshold_dbfs", v.baseline_threshold_dbfs),
        ] {
            if !in_range(value, THRESHOLD_MIN_DB, THRESHOLD_MAX_DB) {
                return Err(invalid(
                    "calib_out_of_corridor",
                    format!("{name} {value} liegt ausserhalb {THRESHOLD_MIN_DB}..{THRESHOLD_MAX_DB}"),
                ));
            }
        }
        if !in_range(v.noise_floor_baseline_dbfs, FLOOR_MIN_DB, FLOOR_MAX_DB) {
            return Err(invalid(
                "calib_out_of_corridor",
                format!(
                    "vad.noise_floor_baseline_dbfs {} liegt ausserhalb {FLOOR_MIN_DB}..{FLOOR_MAX_DB}",
                    v.noise_floor_baseline_dbfs
                ),
            ));
        }
        if (v.threshold_corridor_db - CORRIDOR_DB).abs() > 1e-4 || (v.noise_floor_corridor_db - CORRIDOR_DB).abs() > 1e-4 {
            return Err(invalid("calib_out_of_corridor", "VAD-Korridore muessen in v1 exakt 3.0 dB sein"));
        }
        if (v.threshold_db - v.baseline_threshold_dbfs).abs() > CORRIDOR_DB + 1e-3 {
            return Err(invalid(
                "calib_out_of_corridor",
                format!(
                    "vad.threshold_db {} verlaesst den ±3-dB-Korridor um baseline {}",
                    v.threshold_db, v.baseline_threshold_dbfs
                ),
            ));
        }
        if !in_range(v.noise_margin_db, NOISE_MARGIN_MIN_DB, NOISE_MARGIN_MAX_DB) {
            return Err(invalid(
                "calib_out_of_corridor",
                format!("vad.noise_margin_db {} liegt ausserhalb {NOISE_MARGIN_MIN_DB}..{NOISE_MARGIN_MAX_DB}", v.noise_margin_db),
            ));
        }
        for (name, value, min, max) in [
            ("vad.speech_start_ms", v.speech_start_ms, SPEECH_START_MIN_MS, SPEECH_START_MAX_MS),
            ("vad.pause_ms", v.pause_ms, PAUSE_MIN_MS, PAUSE_MAX_MS),
            ("vad.speech_end_ms", v.speech_end_ms, SPEECH_END_MIN_MS, SPEECH_END_MAX_MS),
            ("vad.max_speech_ms", v.max_speech_ms, MAX_SPEECH_MIN_MS, MAX_SPEECH_MAX_MS),
            ("vad.end_extension_ms", v.end_extension_ms, 0, END_EXTENSION_MAX_MS),
            ("vad.max_end_ms", v.max_end_ms, v.speech_end_ms, MAX_END_MAX_MS),
        ] {
            if value < min || value > max {
                return Err(invalid(
                    "calib_out_of_corridor",
                    format!("{name} {value} liegt ausserhalb {min}..{max}"),
                ));
            }
        }
        if v.pause_ms > v.speech_end_ms {
            return Err(invalid("calib_out_of_corridor", "vad.pause_ms darf nicht groesser als vad.speech_end_ms sein"));
        }
        Ok(())
    }
}

fn gate_is_passed(gate: &GateResult) -> bool {
    let min_ok = gate.min.map(|m| gate.value >= m - 1e-4).unwrap_or(true);
    let max_ok = gate.max.map(|m| gate.value <= m + 1e-4).unwrap_or(true);
    min_ok && max_ok
}

/// Build the aggregated quality gate from individual gate results.
pub fn build_quality_gate(gates: &[GateResult]) -> QualityGate {
    QualityGate {
        passed: !gates.is_empty() && gates.iter().all(|g| g.passed),
        gates: gates.to_vec(),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::calibration::meter::NoiseSummary;
    use crate::calibration::runtime::SignalIntegrity;

    pub(crate) fn sample_profile() -> CalibrationProfile {
        valid_profile()
    }

    fn valid_profile() -> CalibrationProfile {
        CalibrationProfile {
            schema: SCHEMA_V1.to_string(),
            profile_id: new_profile_id(1_797_600_000_000, 1),
            created_utc_ms: 1_797_600_000_000,
            updated_utc_ms: 1_797_600_000_000,
            engine: EngineInfo { name: "ferrum-voice".to_string(), version: "0.1.0".to_string() },
            source: SOURCE_GUIDED_WIZARD.to_string(),
            microphone_hint: Some("Mikrofon (USB Webcam)".to_string()),
            measurements: Measurements {
                noise_floor_dbfs: -58.2,
                speech_level_dbfs: -22.4,
                snr_db: 35.8,
                clipping_ratio: 0.0,
                speech_ratio: 0.71,
                syllables_per_second: 4.3,
                pause_p50_ms: 380,
                pause_p90_ms: 720,
            },
            quality_gate: QualityGate {
                passed: true,
                gates: vec![
                    GateResult::min("snr_min", 35.8, 15.0),
                    GateResult::max("clipping_max", 0.0, 0.01),
                    GateResult::max("noise_stability_max", 2.1, 6.0),
                    GateResult::min("speech_ratio_min", 0.71, 0.5),
                    GateResult::range("tempo_plausible", 4.3, 2.5, 7.0),
                ],
            },
            vad: ProfileVad {
                threshold_db: -42.0,
                baseline_threshold_dbfs: -42.0,
                threshold_corridor_db: 3.0,
                noise_margin_db: 9.0,
                noise_floor_baseline_dbfs: -58.2,
                noise_floor_corridor_db: 3.0,
                speech_start_ms: 90,
                pause_ms: 400,
                speech_end_ms: 900,
                max_speech_ms: 15_000,
                end_extension_ms: 650,
                max_end_ms: 2_200,
            },
            pre_roll_ms: 240,
            echo: ProfileEcho { measured: true, residual_margin_db: 3.0, post_speech_guard_ms: 300 },
            phrases: ProfilePhrases {
                standard_version: 1,
                use_standard: true,
                added: APPROVED_ADDED_PHRASES.iter().map(|s| s.to_string()).collect(),
            },
        }
    }

    #[test]
    fn t_cal_01_valid_profile_roundtrip_is_stable() {
        let profile = valid_profile();
        profile.validate().expect("valid example must pass");
        let json = profile.to_json_string().unwrap();
        let parsed = CalibrationProfile::from_json_str(&json).unwrap();
        assert_eq!(profile, parsed);
        assert_eq!(json, parsed.to_json_string().unwrap());
        assert!(valid_uuid_v4(&profile.profile_id));
    }

    #[test]
    fn t_cal_02_unknown_schema_and_forbidden_fields_rejected() {
        let base = valid_profile();
        let mut wrong_schema = base.clone();
        wrong_schema.schema = "vortek.voice.calibration.v2".to_string();
        let err = CalibrationProfile::from_json_str(&wrong_schema.to_json_string().unwrap()).unwrap_err();
        assert_eq!(err.code, "calib_schema_unsupported");

        let mut value = serde_json::to_value(&base).unwrap();
        value["echo_mode"] = serde_json::json!("off");
        let err = CalibrationProfile::from_json_str(&value.to_string()).unwrap_err();
        assert_eq!(err.code, "calib_forbidden_field");

        let mut value = serde_json::to_value(&base).unwrap();
        value["vad"]["barge_window_ms"] = serde_json::json!(50);
        let err = CalibrationProfile::from_json_str(&value.to_string()).unwrap_err();
        assert_eq!(err.code, "calib_forbidden_field");

        let mut value = serde_json::to_value(&base).unwrap();
        value["unexpected"] = serde_json::json!(true);
        let err = CalibrationProfile::from_json_str(&value.to_string()).unwrap_err();
        assert_eq!(err.code, "calib_invalid_schema");

        let mut value = serde_json::to_value(&base).unwrap();
        value["echo"]["echo_cancellation"] = serde_json::json!(false);
        let err = CalibrationProfile::from_json_str(&value.to_string()).unwrap_err();
        assert_eq!(err.code, "calib_forbidden_field");
    }

    #[test]
    fn t_cal_03_corridor_bounds_inside_ok_outside_rejected_without_clamping() {
        let base = valid_profile();
        // exact bounds accepted
        let mut p = base.clone();
        p.vad.threshold_db = THRESHOLD_MIN_DB;
        p.vad.baseline_threshold_dbfs = THRESHOLD_MIN_DB;
        p.vad.noise_floor_baseline_dbfs = FLOOR_MIN_DB;
        p.vad.noise_margin_db = NOISE_MARGIN_MAX_DB;
        p.vad.speech_start_ms = SPEECH_START_MAX_MS;
        p.pre_roll_ms = PRE_ROLL_MAX_MS;
        p.echo.residual_margin_db = ECHO_MARGIN_MAX_DB;
        p.echo.post_speech_guard_ms = POST_SPEECH_GUARD_MIN_MS;
        p.validate().expect("exact corridor bounds must be accepted");
        // just outside
        let cases: Vec<(&str, Box<dyn Fn(&mut CalibrationProfile)>)> = vec![
            ("threshold", Box::new(|p| { p.vad.threshold_db = THRESHOLD_MAX_DB + 0.1; p.vad.baseline_threshold_dbfs = THRESHOLD_MAX_DB + 0.1; })),
            ("floor", Box::new(|p| p.vad.noise_floor_baseline_dbfs = FLOOR_MAX_DB + 0.1)),
            ("margin", Box::new(|p| p.vad.noise_margin_db = NOISE_MARGIN_MIN_DB - 0.1)),
            ("speech_start", Box::new(|p| p.vad.speech_start_ms = SPEECH_START_MIN_MS - 1)),
            ("pre_roll", Box::new(|p| p.pre_roll_ms = PRE_ROLL_MIN_MS - 1)),
            ("echo_margin", Box::new(|p| p.echo.residual_margin_db = ECHO_MARGIN_MIN_DB - 0.1)),
            ("guard", Box::new(|p| p.echo.post_speech_guard_ms = POST_SPEECH_GUARD_MAX_MS + 1)),
            ("corridor_drift", Box::new(|p| p.vad.threshold_db = p.vad.baseline_threshold_dbfs + 3.1)),
            ("corridor_const", Box::new(|p| p.vad.threshold_corridor_db = 4.0)),
            ("pause_gt_end", Box::new(|p| p.vad.pause_ms = p.vad.speech_end_ms + 1)),
            ("max_end_lt_end", Box::new(|p| p.vad.max_end_ms = p.vad.speech_end_ms - 1)),
        ];
        for (name, mutate) in cases {
            let mut p = base.clone();
            mutate(&mut p);
            let err = p.validate().expect_err(name);
            assert_eq!(err.code, "calib_out_of_corridor", "{name}: {err:?}");
            if let Ok(json) = p.to_json_string() {
                assert!(CalibrationProfile::from_json_str(&json).is_err(), "{name} must be rejected on load");
            }
        }
    }

    #[test]
    fn t_cal_04_gate_not_passed_rejected() {
        let mut p = valid_profile();
        p.quality_gate.passed = false;
        let err = CalibrationProfile::from_json_str(&p.to_json_string().unwrap()).unwrap_err();
        assert_eq!(err.code, "calib_gate_not_passed");
        let mut p = valid_profile();
        p.quality_gate.gates[0].passed = false;
        p.quality_gate.passed = true;
        let err = CalibrationProfile::from_json_str(&p.to_json_string().unwrap()).unwrap_err();
        assert_eq!(err.code, "calib_invalid_gate");
    }

    #[test]
    fn phrases_only_approved_entries() {
        let mut p = valid_profile();
        p.phrases.added = vec!["free text command".to_string()];
        assert_eq!(p.validate().unwrap_err().code, "calib_invalid_phrases");
        p.phrases.added = vec!["wait".to_string(), "hold on".to_string()];
        p.validate().unwrap();
    }

    #[test]
    fn v06c_contract_documents_every_signal_integrity_field_with_type_unit_range_validity() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../contracts/ferrum.voice.v1.json");
        let text = std::fs::read_to_string(&path).expect("contract JSON readable");
        let root: Value = serde_json::from_str(&text).expect("contract JSON valid");
        assert_eq!(root["release"], "1.8.0");
        assert_eq!(root["versioning"]["current"], "1.8.0");
        assert_eq!(root["versioning"]["previous"], "1.7.0");
        assert_eq!(root["versioning"]["backward_compatible"], true);
        assert_eq!(root["calibration_center"]["version"], "V06C-USABLE-CALIBRATION-CENTER");
        let auto = &root["calibration_center"]["adaptive_calibration"];
        for section in ["standard_path", "steps", "selective_apply", "reset", "summary_statuses", "ui"] {
            assert!(auto["usability"][section].is_string() || auto["usability"][section].is_object(), "usability.{section} missing");
        }
        let usability_text = auto["usability"].to_string();
        for needle in ["continue_standard", "skip_step", "reopen_", "adopt_steps", "Standardwert", "scope=session"] {
            assert!(usability_text.contains(needle), "usability misses {needle}");
        }
        assert!(root["status"]["fields"]["calibration"].to_string().contains("continue_standard_available"));
        assert!(root["status"]["fields"]["calibration"].to_string().contains("summary"));
        let detail = &root["calibration_center"]["adaptive_calibration"]["signal_integrity_detail"];
        let fields = detail["fields"].as_object().expect("documented fields");
        let sample = SignalIntegrity::from(&NoiseSummary::default());
        let sample_keys: Vec<String> = serde_json::to_value(&sample).unwrap().as_object().unwrap().keys().cloned().collect();
        assert_eq!(fields.len(), sample_keys.len(), "documented fields must match serialized SignalIntegrity");
        for key in &sample_keys {
            let entry = fields.get(key).unwrap_or_else(|| panic!("missing contract field {key}"));
            for part in ["type", "unit", "range", "validity", "description"] {
                assert!(entry.get(part).and_then(|v| v.as_str()).is_some_and(|s| !s.is_empty()), "{key}.{part} missing");
            }
        }
        assert_eq!(detail["numeric_floor_dbfs"]["value"], -140.0);
        let gates = root["calibration_center"]["adaptive_calibration"]["gates"].as_array().unwrap();
        let mut gate_ids: Vec<&str> = gates.iter().map(|g| g.as_str().unwrap()).collect();
        gate_ids.sort();
        let mut expected_gates = vec![
            "noise_stability_max", "noise_outliers_max", "noise_relative_dips_max", "clipping_max",
            "noise_speech_max", "noise_silence_max", "noise_missing_frames_max", "noise_audio_errors_max",
            "noise_zero_frames_max", "noise_active_reference_valid", "noise_interruptions_max",
            "noise_interruption_longest_max",
        ];
        expected_gates.sort();
        assert_eq!(gate_ids, expected_gates, "12 noise gates documented");
        // Backward compatibility: existing fields and schema stay unchanged.
        assert_eq!(root["calibration_center"]["schema"], "vortek.voice.calibration.v1");
        let detail_text = detail.to_string();
        for needle in [
            "-140", "-120", "active_reference_valid", "measure_run_id", "noise=finished", "measure=begin", "nicht bestaetigt",
            "keine technische", "Suitable", "Limited", "Unsuitable", "warn_max", "Zielwert", "weitere Warnschwelle",
            "Sprachkontamination", "einmalig", "6 s", "Mikrofon/USB", "Mit Hinweis fortgesetzt",
        ] {
            assert!(detail_text.contains(needle), "contract detail misses {needle}");
        }
        let gates_doc = &detail["gate_results"]["statistical_gates"];
        assert_eq!(gates_doc["noise_stability_max"]["max"], 6.0);
        assert_eq!(gates_doc["noise_stability_max"]["warn_max"], 9.0);
        assert_eq!(gates_doc["noise_outliers_max"]["max"], 0.05);
        assert_eq!(gates_doc["noise_outliers_max"]["warn_max"], 0.10);
        assert_eq!(gates_doc["noise_relative_dips_max"]["max"], 0.02);
        assert_eq!(gates_doc["noise_relative_dips_max"]["warn_max"], 0.10);
        let fb = &detail["feedback_texts"];
        for gate in &expected_gates {
            let entry = fb.get(*gate).unwrap_or_else(|| panic!("feedback text missing for {gate}"));
            assert!(entry.get("passed").is_some() && (entry.get("failed").is_some() || entry.get("warning").is_some()), "feedback text incomplete for {gate}");
        }
        for needle in ["Sprachkontamination, kein Warnpfad", "keine technische Signalunterbrechung", "nicht bestätigt", "nicht relative Pegelabfälle"] {
            assert!(fb.to_string().contains(needle), "feedback texts miss {needle}");
        }
    }

    #[test]
    fn v06c_status_serialization_and_ui_labels_are_consistent() {
        let mut summary = NoiseSummary::default();
        summary.run_id = "measure-noise_floor-123".to_string();
        summary.near_silent_frames = 83;
        summary.silent_frames = 83;
        summary.silent_ratio = 0.83;
        summary.active_reference_valid = false;
        summary.frames_at_floor = 0;
        let si = SignalIntegrity::from(&summary);
        let value = serde_json::to_value(&si).unwrap();
        assert_eq!(value["run_id"], "measure-noise_floor-123");
        assert_eq!(value["near_silent_frames"], 83);
        assert_eq!(value["active_reference_valid"], false);
        let status = crate::calibration::runtime::CalibrationStatus {
            measure_run_id: Some("measure-noise_floor-123".to_string()),
            signal_integrity: Some(si),
            ..Default::default()
        };
        let text = serde_json::to_string(&status).unwrap();
        let roundtrip: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(roundtrip["measure_run_id"], "measure-noise_floor-123");
        assert_eq!(roundtrip["signal_integrity"]["near_silent_frames"], 83);
        // UI consistency: new labels and fields are present, old misleading
        // labels are gone, and the silence gate has its own label.
        let html_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../v06b/web/calibration.html");
        let html = std::fs::read_to_string(&html_path).expect("calibration.html readable");
        for needle in [
            "Run-ID",
            "Aktiver Median (Referenz)",
            "Numerische Untergrenze (−140 dBFS)",
            "Echte digitale Nullwerte",
            "Nahezu stumm (< −120 dBFS)",
            "Absolut still (Null + nahezu stumm)",
            "Relative Pegelabfälle",
            "Relative Pegelabfälle (statistisch, keine Unterbrechung)",
            "Ausgefallene Frames (Null + nahezu stumm)",
            "Technische Signalunterbrechungen (fehlend + still)",
            "noise_silence_max",
            "noise_relative_dips_max",
            "noise_missing_frames_max",
            "noise_audio_errors_max",
            "noise_zero_frames_max",
            "noise_active_reference_valid",
            "STATISTICAL_GATES",
            "warn_max",
            "weitere Warnschwelle",
            "geeignet (Suitable)",
            "eingeschränkt geeignet (Limited)",
            "ungeeignet (Unsuitable)",
            "Stille-/Unterdrückungsanteil",
            "si.run_id",
            "si.active_reference_valid",
            "si.near_silent_frames",
            "si.silent_frames",
            "si.frames_at_floor",
        ] {
            assert!(html.contains(needle), "UI misses {needle}");
        }
        for needle in [
            "Mit Standardwerten fortfahren",
            "Schritt überspringen (Standardwert)",
            "Zusammenfassung der übernommenen und übersprungenen Einstellungen",
            "Persönliche Sitzungskalibrierung zurücksetzen",
            "reopen_",
            "Grundrauschen erneut",
            "continue_standard",
            "adopt_steps",
            "selectedSteps",
            "standard_path",
            "summaryBox",
        ] {
            assert!(html.contains(needle), "UI misses usability needle {needle}");
        }
        assert!(!html.contains("Nullwerte (künstlich)"));
        assert!(!html.contains("Leise empfangene Frames"));
    }
}
