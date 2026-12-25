//! V05B deterministic hardware answers.
//!
//! Simple hardware questions ("Wie ist der Systemstatus?", "Wie warm ist die
//! CPU?") are answered directly from the gateway telemetry snapshot
//! (`GET /v1/jarvis/telemetry`, which exposes J04SIG2-signed Ferrum Core
//! readings) without an LLM round trip. Only fresh values are used; if the
//! gateway or a sensor is unavailable the answer says so instead of inventing
//! numbers.

use crate::config::EngineConfig;
use serde_json::{json, Value};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HardwareTopic {
    Summary,
    CpuTemp,
    GpuTemp,
    CpuLoad,
    GpuLoad,
    Ram,
    Vram,
    Fan,
    GpuPower,
    GpuClock,
}

impl HardwareTopic {
    pub fn as_str(&self) -> &'static str {
        match self {
            HardwareTopic::Summary => "summary",
            HardwareTopic::CpuTemp => "cpu_temperature",
            HardwareTopic::GpuTemp => "gpu_temperature",
            HardwareTopic::CpuLoad => "cpu_load",
            HardwareTopic::GpuLoad => "gpu_load",
            HardwareTopic::Ram => "ram",
            HardwareTopic::Vram => "vram",
            HardwareTopic::Fan => "fan",
            HardwareTopic::GpuPower => "gpu_power",
            HardwareTopic::GpuClock => "gpu_clock",
        }
    }
}

fn has_any(text: &str, needles: &[&str]) -> bool {
    needles.iter().any(|n| text.contains(n))
}

/// Detects a deterministic hardware question. Returns `None` for smalltalk,
/// jokes, project questions and anything that should go to the LLM.
pub fn detect_hardware_query(input: &str) -> Option<HardwareTopic> {
    let text = input.trim().to_lowercase();
    if text.is_empty() {
        return None;
    }
    let cpu = has_any(&text, &["cpu", "prozessor"]);
    let gpu = has_any(&text, &["gpu", "grafikkarte", "graka", "rtx"]);
    let temp = has_any(&text, &["temperatur", "wie warm", "wie heiß", "wie heiss", "grad celsius", "grad"]);
    let load = has_any(&text, &["auslastung", "last", "wie viel prozent", "wieviel prozent"]);
    let status = has_any(
        &text,
        &[
            "systemstatus",
            "system status",
            "hardwarestatus",
            "hardware status",
            "status des systems",
            "status vom system",
            "wie ist der status",
            "wie geht es dem system",
            "wie geht's dem system",
            "wie gehts dem system",
            "aktuelle hardware",
            "hardware werte",
            "hardwarewerte",
            "hardware daten",
            "hardwaredaten",
            "systemwerte",
            "telemetrie",
            "gesamtzustand",
        ],
    );

    if has_any(&text, &["lüfter", "luefter", "fan", "drehzahl", "rpm"]) {
        return Some(HardwareTopic::Fan);
    }
    if has_any(&text, &["vram", "grafikspeicher"]) {
        return Some(HardwareTopic::Vram);
    }
    if gpu && has_any(&text, &["leistung", "leistungsaufnahme", "watt", "verbrauch"]) {
        return Some(HardwareTopic::GpuPower);
    }
    if gpu && has_any(&text, &["takt", "mhz", "ghz", "taktrate"]) {
        return Some(HardwareTopic::GpuClock);
    }
    if gpu && temp {
        return Some(HardwareTopic::GpuTemp);
    }
    if cpu && temp {
        return Some(HardwareTopic::CpuTemp);
    }
    if cpu && load {
        return Some(HardwareTopic::CpuLoad);
    }
    if gpu && load {
        return Some(HardwareTopic::GpuLoad);
    }
    if has_any(&text, &["ram", "arbeitsspeicher", "speicher"]) 
        && has_any(
            &text,
            &["frei", "belegt", "auslastung", "verbrauch", "wie viel", "wieviel", "status", "groß", "gross"],
        )
    {
        return Some(HardwareTopic::Ram);
    }
    if status {
        return Some(HardwareTopic::Summary);
    }
    if temp && !cpu && !gpu {
        return Some(HardwareTopic::Summary);
    }
    if has_any(&text, &["wie ausgelastet", "hardware abfragen"]) {
        return Some(HardwareTopic::Summary);
    }
    None
}

#[derive(Debug, Clone, Default)]
pub struct HardwareSnapshot {
    pub live: bool,
    pub trust: String,
    pub fresh: u32,
    pub values: BTreeMap<String, f64>,
    pub readings: Value,
}

pub fn parse_telemetry_snapshot(envelope: &Value) -> Option<HardwareSnapshot> {
    if let Some(kind) = envelope.get("type").and_then(|v| v.as_str()) {
        if !kind.is_empty() && kind != "telemetry.snapshot" {
            return None;
        }
    }
    let data = envelope.get("data").unwrap_or(envelope);
    let values_obj = data.get("values")?.as_object()?;
    let mut values = BTreeMap::new();
    for (k, v) in values_obj {
        if let Some(n) = v.as_f64() {
            values.insert(k.clone(), n);
        }
    }
    let fresh = data
        .pointer("/availability/fresh")
        .and_then(|v| v.as_u64())
        .unwrap_or(values.len() as u64) as u32;
    Some(HardwareSnapshot {
        live: data.get("live").and_then(|v| v.as_bool()).unwrap_or(false),
        trust: data
            .get("trust")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        fresh,
        values,
        readings: data.get("readings").cloned().unwrap_or(Value::Null),
    })
}

pub fn de_number(value: f64) -> String {
    let rounded = (value * 10.0).round() / 10.0;
    if (rounded - rounded.round()).abs() < 0.049 {
        format!("{}", rounded.round() as i64)
    } else {
        format!("{:.1}", rounded).replace('.', ",")
    }
}

fn val(values: &BTreeMap<String, f64>, key: &str) -> Option<f64> {
    values.get(key).copied()
}

fn fan_readings(readings: &Value) -> Vec<(String, f64)> {
    let labels = [
        ("fan1", "Lüfter eins"),
        ("fan2", "Lüfter zwei"),
        ("fan3", "Lüfter drei"),
        ("fan4", "Lüfter vier"),
    ];
    let mut out = Vec::new();
    for (key, label) in labels {
        if let Some(entry) = readings.get(key) {
            let fresh = entry.get("state").and_then(|v| v.as_str()) == Some("fresh");
            if fresh {
                if let Some(v) = entry.get("value").and_then(|v| v.as_f64()) {
                    out.push((label.to_string(), v));
                }
            }
        }
    }
    out
}

/// Builds the German answer from a snapshot. Returns (text, used fields, answered).
pub fn build_reply(topic: HardwareTopic, snap: &HardwareSnapshot) -> (String, Vec<String>, bool) {
    let mut used: Vec<String> = Vec::new();
    let v = &snap.values;
    // V06B-HF01: never present stale or non-live J04SIG2 snapshot values as
    // current measurements. The gateway marks old snapshots with live=false.
    if !snap.live || snap.fresh == 0 {
        let what = topic_what(topic);
        return (
            format!(
                "Für die {} liegen gerade keine frischen Messwerte vom System vor (J04SIG2-Snapshot ist veraltet oder nicht live).",
                what
            ),
            used,
            false,
        );
    }
    let text = match topic {
        HardwareTopic::CpuTemp => match val(v, "cpuTempC") {
            Some(t) => {
                used.push("cpuTempC".to_string());
                format!("Die CPU ist bei {} Grad Celsius.", de_number(t))
            }
            None => return (unavailable_topic(topic), used, false),
        },
        HardwareTopic::GpuTemp => match val(v, "gpuTempC") {
            Some(t) => {
                used.push("gpuTempC".to_string());
                format!("Die GPU ist bei {} Grad Celsius.", de_number(t))
            }
            None => return (unavailable_topic(topic), used, false),
        },
        HardwareTopic::CpuLoad => match val(v, "cpuLoadPct") {
            Some(t) => {
                used.push("cpuLoadPct".to_string());
                format!("Die CPU-Auslastung liegt bei {} Prozent.", de_number(t))
            }
            None => return (unavailable_topic(topic), used, false),
        },
        HardwareTopic::GpuLoad => match val(v, "gpuLoadPct") {
            Some(t) => {
                used.push("gpuLoadPct".to_string());
                format!("Die GPU-Auslastung liegt bei {} Prozent.", de_number(t))
            }
            None => return (unavailable_topic(topic), used, false),
        },
        HardwareTopic::Ram => {
            let used_gb = val(v, "ramUsedGb");
            let total_gb = val(v, "ramTotalGb");
            match (used_gb, total_gb) {
                (Some(u), Some(t)) => {
                    used.push("ramUsedGb".to_string());
                    used.push("ramTotalGb".to_string());
                    format!(
                        "Der Arbeitsspeicher ist mit {} von {} Gigabyte belegt.",
                        de_number(u),
                        de_number(t)
                    )
                }
                (Some(u), None) => {
                    used.push("ramUsedGb".to_string());
                    format!("Der Arbeitsspeicher ist mit {} Gigabyte belegt.", de_number(u))
                }
                _ => return (unavailable_topic(topic), used, false),
            }
        }
        HardwareTopic::Vram => {
            let used_gb = val(v, "vramUsedGb");
            let total_gb = val(v, "vramTotalGb");
            match (used_gb, total_gb) {
                (Some(u), Some(t)) => {
                    used.push("vramUsedGb".to_string());
                    used.push("vramTotalGb".to_string());
                    format!(
                        "Der Grafikspeicher ist mit {} von {} Gigabyte belegt.",
                        de_number(u),
                        de_number(t)
                    )
                }
                (Some(u), None) => {
                    used.push("vramUsedGb".to_string());
                    format!("Der Grafikspeicher ist mit {} Gigabyte belegt.", de_number(u))
                }
                _ => return (unavailable_topic(topic), used, false),
            }
        }
        HardwareTopic::GpuPower => match val(v, "gpuPowerW") {
            Some(t) => {
                used.push("gpuPowerW".to_string());
                format!("Die Grafikkarte nimmt aktuell {} Watt auf.", de_number(t))
            }
            None => return (unavailable_topic(topic), used, false),
        },
        HardwareTopic::GpuClock => match val(v, "gpuClockMhz") {
            Some(t) => {
                used.push("gpuClockMhz".to_string());
                format!("Die Grafikkarte taktet aktuell mit {} Megahertz.", de_number(t))
            }
            None => return (unavailable_topic(topic), used, false),
        },
        HardwareTopic::Fan => {
            let fans = fan_readings(&snap.readings);
            if fans.is_empty() {
                return (unavailable_topic(topic), used, false);
            }
            let parts: Vec<String> = fans
                .iter()
                .map(|(label, value)| format!("{} bei {}", label, de_number(*value)))
                .collect();
            for (key, _) in [("fan1", ()), ("fan2", ()), ("fan3", ()), ("fan4", ())] {
                if snap.readings.get(key).map(|r| r.get("state").and_then(|s| s.as_str()) == Some("fresh")).unwrap_or(false) {
                    used.push(key.to_string());
                }
            }
            format!("Die Lüfterdrehzahlen sind: {} Umdrehungen pro Minute.", parts.join(", "))
        }
        HardwareTopic::Summary => {
            let mut parts: Vec<String> = Vec::new();
            if let Some(t) = val(v, "cpuTempC") {
                used.push("cpuTempC".to_string());
                parts.push(format!("CPU bei {} Grad Celsius", de_number(t)));
            }
            if let Some(l) = val(v, "cpuLoadPct") {
                used.push("cpuLoadPct".to_string());
                parts.push(format!("CPU-Auslastung {} Prozent", de_number(l)));
            }
            if let Some(t) = val(v, "gpuTempC") {
                used.push("gpuTempC".to_string());
                parts.push(format!("GPU bei {} Grad Celsius", de_number(t)));
            }
            if let Some(l) = val(v, "gpuLoadPct") {
                used.push("gpuLoadPct".to_string());
                parts.push(format!("GPU-Auslastung {} Prozent", de_number(l)));
            }
            if let (Some(u), Some(t)) = (val(v, "ramUsedGb"), val(v, "ramTotalGb")) {
                used.push("ramUsedGb".to_string());
                used.push("ramTotalGb".to_string());
                parts.push(format!("Arbeitsspeicher {} von {} Gigabyte", de_number(u), de_number(t)));
            }
            if let (Some(u), Some(t)) = (val(v, "vramUsedGb"), val(v, "vramTotalGb")) {
                used.push("vramUsedGb".to_string());
                used.push("vramTotalGb".to_string());
                parts.push(format!("Grafikspeicher {} von {} Gigabyte", de_number(u), de_number(t)));
            }
            if parts.is_empty() {
                return (unavailable_topic(topic), used, false);
            }
            format!("Aktueller Systemstatus: {}.", parts.join(", "))
        }
    };
    (text, used, true)
}

fn topic_what(topic: HardwareTopic) -> &'static str {
    match topic {
        HardwareTopic::Summary => "Systemstatus",
        HardwareTopic::CpuTemp => "CPU-Temperatur",
        HardwareTopic::GpuTemp => "GPU-Temperatur",
        HardwareTopic::CpuLoad => "CPU-Auslastung",
        HardwareTopic::GpuLoad => "GPU-Auslastung",
        HardwareTopic::Ram => "Arbeitsspeicher",
        HardwareTopic::Vram => "Grafikspeicher",
        HardwareTopic::Fan => "Lüfterdrehzahl",
        HardwareTopic::GpuPower => "GPU-Leistungsaufnahme",
        HardwareTopic::GpuClock => "GPU-Taktrate",
    }
}

fn unavailable_topic(topic: HardwareTopic) -> String {
    let what = topic_what(topic);
    format!("Für die {} liegen gerade keine frischen Messwerte vom System vor.", what)
}

pub const NO_CONNECTION_TEXT: &str = "Ich habe gerade keine Verbindung zu den Systemdaten. Bitte prüfe, ob Ferrum Core und das Gateway laufen.";

#[derive(Debug, Clone)]
pub struct DeterministicReply {
    pub topic: HardwareTopic,
    pub text: String,
    pub source: String,
    pub available: bool,
    pub live: bool,
    pub trust: String,
    pub used_fields: Vec<String>,
}

impl DeterministicReply {
    pub fn meta(&self) -> Value {
        json!({
            "source": "deterministic",
            "topic": self.topic.as_str(),
            "available": self.available,
            "live": self.live,
            "trust": self.trust,
            "usedFields": self.used_fields,
        })
    }
}

/// Fetch the J04SIG2 telemetry snapshot through the gateway and build a
/// deterministic answer. Never invents values.
pub async fn answer_hardware_query(topic: HardwareTopic, cfg: &EngineConfig) -> DeterministicReply {
    let unavailable = |text: String| DeterministicReply {
        topic,
        text,
        source: "deterministic".to_string(),
        available: false,
        live: false,
        trust: String::new(),
        used_fields: Vec::new(),
    };
    if !cfg.deterministic.enabled {
        return unavailable(NO_CONNECTION_TEXT.to_string());
    }
    let token = std::env::var(&cfg.brain.token_env)
        .unwrap_or_default()
        .trim()
        .to_string();
    if token.is_empty() {
        return unavailable(NO_CONNECTION_TEXT.to_string());
    }
    let url = if !cfg.deterministic.telemetry_url.trim().is_empty() {
        cfg.deterministic.telemetry_url.trim().to_string()
    } else {
        format!(
            "{}/v1/jarvis/telemetry",
            cfg.brain.gateway_url.trim_end_matches('/')
        )
    };
    let client = match reqwest::Client::builder()
        .timeout(std::time::Duration::from_millis(cfg.deterministic.timeout_ms.max(200)))
        .build()
    {
        Ok(c) => c,
        Err(_) => return unavailable(NO_CONNECTION_TEXT.to_string()),
    };
    let response = match client
        .get(&url)
        .bearer_auth(token)
        .header("Accept", "application/json")
        .send()
        .await
    {
        Ok(r) => r,
        Err(_) => return unavailable(NO_CONNECTION_TEXT.to_string()),
    };
    if !response.status().is_success() {
        return unavailable(NO_CONNECTION_TEXT.to_string());
    }
    let envelope: Value = match response.json().await {
        Ok(v) => v,
        Err(_) => return unavailable(NO_CONNECTION_TEXT.to_string()),
    };
    let Some(snap) = parse_telemetry_snapshot(&envelope) else {
        return unavailable(NO_CONNECTION_TEXT.to_string());
    };
    let (text, used, answered) = build_reply(topic, &snap);
    DeterministicReply {
        topic,
        text,
        source: "deterministic".to_string(),
        available: answered,
        live: snap.live,
        trust: snap.trust,
        used_fields: used,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_envelope() -> Value {
        json!({
            "proto": "ferrum.integration.v1",
            "type": "telemetry.snapshot",
            "id": "x",
            "ts": 1,
            "source": "ferrum-gateway",
            "data": {
                "schema": "ferrum.telemetry.snapshot.v1",
                "source": "ferrum-core",
                "trust": "j04sig2-signed",
                "live": true,
                "seq": 42,
                "observedAt": 1000,
                "staleAfterMs": 5000,
                "values": {
                    "cpuLoadPct": 14.7,
                    "gpuLoadPct": 3.2,
                    "cpuTempC": 53.0,
                    "gpuTempC": 41.5,
                    "vramUsedGb": 1.23,
                    "vramTotalGb": 10.0,
                    "ramUsedGb": 12.4,
                    "ramTotalGb": 31.8,
                    "gpuPowerW": 38.0,
                    "gpuClockMhz": 210
                },
                "availability": {"fresh": 12, "stale": 0, "missing": 0, "invalid": 0, "total": 16},
                "readings": {
                    "fan1": {"state": "fresh", "value": 1100.0},
                    "fan2": {"state": "fresh", "value": 1050.0},
                    "fan3": {"state": "stale", "value": 900.0}
                }
            }
        })
    }

    #[test]
    fn detects_summary_questions() {
        assert_eq!(detect_hardware_query("Wie ist der Systemstatus?"), Some(HardwareTopic::Summary));
        assert_eq!(detect_hardware_query("Wie geht es dem System?"), Some(HardwareTopic::Summary));
        assert_eq!(detect_hardware_query("Gib mir die Hardwaredaten."), Some(HardwareTopic::Summary));
    }

    #[test]
    fn detects_temperature_questions() {
        assert_eq!(detect_hardware_query("Wie warm ist die CPU?"), Some(HardwareTopic::CpuTemp));
        assert_eq!(detect_hardware_query("Wie heiß ist die Grafikkarte?"), Some(HardwareTopic::GpuTemp));
        assert_eq!(detect_hardware_query("Temperatur der GPU?"), Some(HardwareTopic::GpuTemp));
    }

    #[test]
    fn detects_load_questions() {
        assert_eq!(detect_hardware_query("Wie ist die CPU-Auslastung?"), Some(HardwareTopic::CpuLoad));
        assert_eq!(detect_hardware_query("GPU Last bitte"), Some(HardwareTopic::GpuLoad));
    }

    #[test]
    fn detects_memory_questions() {
        assert_eq!(detect_hardware_query("Wie viel RAM ist belegt?"), Some(HardwareTopic::Ram));
        assert_eq!(detect_hardware_query("Wie viel VRAM nutzt die Grafikkarte?"), Some(HardwareTopic::Vram));
    }

    #[test]
    fn detects_gpu_power_clock_and_fans() {
        assert_eq!(detect_hardware_query("Wie hoch ist die GPU-Leistungsaufnahme?"), Some(HardwareTopic::GpuPower));
        assert_eq!(detect_hardware_query("Welche Taktrate hat die GPU?"), Some(HardwareTopic::GpuClock));
        assert_eq!(detect_hardware_query("Wie schnell drehen sich die Lüfter?"), Some(HardwareTopic::Fan));
    }

    #[test]
    fn ignores_non_hardware_questions() {
        assert_eq!(detect_hardware_query("Erzähl mir einen Witz über Computer."), None);
        assert_eq!(detect_hardware_query("Hallo, wie geht es dir heute?"), None);
        assert_eq!(detect_hardware_query("Was ist Ferrum Labs?"), None);
        assert_eq!(detect_hardware_query("Rechne 14 plus 38."), None);
    }

    #[test]
    fn parses_telemetry_snapshot() {
        let snap = parse_telemetry_snapshot(&sample_envelope()).unwrap();
        assert!(snap.live);
        assert_eq!(snap.trust, "j04sig2-signed");
        assert_eq!(snap.fresh, 12);
        assert_eq!(snap.values.get("cpuTempC"), Some(&53.0));
        assert_eq!(snap.values.len(), 10);
    }

    #[test]
    fn rejects_wrong_message_type() {
        let mut env = sample_envelope();
        env["type"] = json!("assistant.delta");
        assert!(parse_telemetry_snapshot(&env).is_none());
    }

    #[test]
    fn formats_german_numbers() {
        assert_eq!(de_number(53.0), "53");
        assert_eq!(de_number(14.7), "14,7");
        assert_eq!(de_number(19.49), "19,5");
        assert_eq!(de_number(31.8), "31,8");
        assert_eq!(de_number(0.03), "0");
    }

    #[test]
    fn builds_summary_answer() {
        let snap = parse_telemetry_snapshot(&sample_envelope()).unwrap();
        let (text, used, ok) = build_reply(HardwareTopic::Summary, &snap);
        assert!(ok);
        assert!(text.contains("CPU bei 53 Grad Celsius"));
        assert!(text.contains("CPU-Auslastung 14,7 Prozent"));
        assert!(text.contains("Arbeitsspeicher 12,4 von 31,8 Gigabyte"));
        assert!(text.contains("Grafikspeicher 1,2 von 10 Gigabyte"));
        assert!(used.contains(&"cpuTempC".to_string()));
    }

    #[test]
    fn builds_cpu_temperature_answer() {
        let snap = parse_telemetry_snapshot(&sample_envelope()).unwrap();
        let (text, _, ok) = build_reply(HardwareTopic::CpuTemp, &snap);
        assert!(ok);
        assert_eq!(text, "Die CPU ist bei 53 Grad Celsius.");
    }

    #[test]
    fn builds_gpu_temperature_answer() {
        let snap = parse_telemetry_snapshot(&sample_envelope()).unwrap();
        let (text, _, ok) = build_reply(HardwareTopic::GpuTemp, &snap);
        assert!(ok);
        assert_eq!(text, "Die GPU ist bei 41,5 Grad Celsius.");
    }

    #[test]
    fn builds_ram_and_vram_answers() {
        let snap = parse_telemetry_snapshot(&sample_envelope()).unwrap();
        let (ram, _, ok) = build_reply(HardwareTopic::Ram, &snap);
        assert!(ok);
        assert_eq!(ram, "Der Arbeitsspeicher ist mit 12,4 von 31,8 Gigabyte belegt.");
        let (vram, _, ok) = build_reply(HardwareTopic::Vram, &snap);
        assert!(ok);
        assert!(vram.contains("1,2 von 10 Gigabyte"));
    }

    #[test]
    fn builds_fan_answer_from_fresh_readings_only() {
        let snap = parse_telemetry_snapshot(&sample_envelope()).unwrap();
        let (text, used, ok) = build_reply(HardwareTopic::Fan, &snap);
        assert!(ok);
        assert!(text.contains("Lüfter eins bei 1100"));
        assert!(text.contains("Lüfter zwei bei 1050"));
        assert!(!text.contains("Lüfter drei"));
        assert!(used.contains(&"fan1".to_string()));
        assert!(!used.contains(&"fan3".to_string()));
    }

    #[test]
    fn stale_snapshot_reports_no_fresh_values() {
        let mut env = sample_envelope();
        env["data"]["live"] = json!(false);
        let snap = parse_telemetry_snapshot(&env).unwrap();
        let (text, used, ok) = build_reply(HardwareTopic::GpuTemp, &snap);
        assert!(!ok);
        assert!(used.is_empty());
        assert!(text.contains("keine frischen Messwerte"));
        assert!(!text.contains("41,5"));
    }

    #[test]
    fn reports_missing_sensor_honestly() {
        let mut env = sample_envelope();
        env["data"]["values"] = json!({"cpuLoadPct": 5.0});
        let snap = parse_telemetry_snapshot(&env).unwrap();
        let (text, _, ok) = build_reply(HardwareTopic::CpuTemp, &snap);
        assert!(!ok);
        assert!(text.contains("keine frischen Messwerte"));
    }

    #[test]
    fn summary_reports_missing_when_no_values() {
        let mut env = sample_envelope();
        env["data"]["values"] = json!({});
        let snap = parse_telemetry_snapshot(&env).unwrap();
        let (_, _, ok) = build_reply(HardwareTopic::Summary, &snap);
        assert!(!ok);
    }

    #[test]
    fn builds_gpu_power_and_clock_answers() {
        let snap = parse_telemetry_snapshot(&sample_envelope()).unwrap();
        let (power, _, ok) = build_reply(HardwareTopic::GpuPower, &snap);
        assert!(ok);
        assert_eq!(power, "Die Grafikkarte nimmt aktuell 38 Watt auf.");
        let (clock, _, ok) = build_reply(HardwareTopic::GpuClock, &snap);
        assert!(ok);
        assert_eq!(clock, "Die Grafikkarte taktet aktuell mit 210 Megahertz.");
    }
}
