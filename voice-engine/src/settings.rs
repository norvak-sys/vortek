//! Persistent voice settings (`voice-settings.json`).
//!
//! Runtime-adjustable settings are stored locally next to the voice-engine
//! config (default `~/.ferrum/voice-settings.json`) and re-applied at startup.
//! Device changes take effect after a restart; all other values are live.

use crate::config::{EngineConfig, VoiceSettings};
use crate::error::{VoiceError, VoiceResult};
use crate::pronunciation::{self, CustomPronunciationEntry};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct PersistedSettings {
    pub tts_speed: Option<f32>,
    pub volume: Option<f32>,
    pub wake_sensitivity: Option<f32>,
    pub followup_ms: Option<u64>,
    pub wake_phrases: Option<Vec<String>>,
    pub hands_free: Option<bool>,
    pub wake_word: Option<bool>,
    pub input_device: Option<String>,
    pub output_device: Option<String>,
    pub wake_engine: Option<String>,
    pub voice_id_enabled: Option<bool>,
    pub voice_id_threshold: Option<f32>,
    pub voice_profile: Option<String>,
    pub performance_profile: Option<String>,
    /// V05B-HF04: per-voice speed, sentence pause and user dictionary.
    #[serde(default)]
    pub voice_speeds: Option<BTreeMap<String, f32>>,
    pub sentence_pause_ms: Option<u32>,
    #[serde(default)]
    pub pronunciation_entries: Option<Vec<CustomPronunciationEntry>>,
    /// V05B-HF02 echo protection settings.
    pub echo_mode: Option<String>,
    pub echo_cancellation: Option<bool>,
    pub echo_half_duplex: Option<bool>,
    pub echo_residual_margin_db: Option<f32>,
}

impl PersistedSettings {
    pub fn load(path: &Path) -> Self {
        match std::fs::read_to_string(path) {
            Ok(text) => serde_json::from_str(&text).unwrap_or_default(),
            Err(_) => Self::default(),
        }
    }

    pub fn save(&self, path: &Path) -> VoiceResult<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| {
                VoiceError::config(format!("Einstellungsordner nicht anlegbar ({}): {e}", parent.display()))
            })?;
        }
        let text = serde_json::to_string_pretty(self)
            .map_err(|e| VoiceError::config(format!("Einstellungen nicht serialisierbar: {e}")))?;
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, format!("{text}\n"))
            .map_err(|e| VoiceError::config(format!("Einstellungen nicht schreibbar ({}): {e}", tmp.display())))?;
        std::fs::rename(&tmp, path)
            .map_err(|e| VoiceError::config(format!("Einstellungen nicht speicherbar ({}): {e}", path.display())))?;
        Ok(())
    }

    /// Apply persisted values to the loaded engine config at startup.
    pub fn apply_to_config(&self, cfg: &mut EngineConfig) {
        if let Some(v) = self.tts_speed {
            cfg.tts.speed = v.clamp(0.5, 2.0);
        }
        if let Some(v) = self.volume {
            cfg.voice.volume = v.clamp(0.0, 2.0);
        }
        if let Some(v) = self.wake_sensitivity {
            cfg.wake.sensitivity = v.clamp(0.0, 1.0);
        }
        if let Some(v) = self.followup_ms {
            cfg.voice.wake_followup_ms = v.min(120_000);
        }
        if let Some(v) = &self.wake_phrases {
            let cleaned: Vec<String> = v
                .iter()
                .map(|s| s.trim().to_lowercase())
                .filter(|s| !s.is_empty())
                .collect();
            if !cleaned.is_empty() {
                cfg.voice.wake_phrases = cleaned;
            }
        }
        if let Some(v) = self.hands_free {
            cfg.voice.hands_free = v;
        }
        if let Some(v) = self.wake_word {
            cfg.voice.wake_word = v;
        }
        if let Some(v) = &self.input_device {
            cfg.audio.input_device = v.clone();
        }
        if let Some(v) = &self.output_device {
            cfg.audio.output_device = v.clone();
        }
        if let Some(v) = &self.wake_engine {
            if matches!(v.as_str(), "hybrid" | "openwakeword" | "stt") {
                cfg.wake.engine = v.clone();
            }
        }
        if let Some(v) = self.voice_id_enabled {
            cfg.voice_id.enabled = v;
        }
        if let Some(v) = self.voice_id_threshold {
            cfg.voice_id.threshold = v.clamp(0.5, 1.0);
        }
        if let Some(v) = &self.voice_profile {
            if crate::voice_profiles::is_known_profile_or_auto(v) {
                cfg.tts.voice_profile = v.clone();
            }
        }
        if let Some(map) = &self.voice_speeds {
            cfg.tts.voice_speeds = map
                .iter()
                .filter(|(k, v)| {
                    crate::voice_profiles::is_known_profile_or_auto(k)
                        && k.as_str() != "auto"
                        && (0.5..=2.0).contains(*v)
                })
                .map(|(k, v)| (k.clone(), *v))
                .collect();
        }
        if let Some(v) = self.sentence_pause_ms {
            cfg.tts.base_sentence_pause_ms = v.min(600);
        }
        if let Some(entries) = &self.pronunciation_entries {
            if let Ok(valid) = pronunciation::validate_custom_entries(entries) {
                cfg.tts.pronunciation_entries = valid;
            }
        }
        if let Some(v) = &self.performance_profile {
            if let Some(p) = crate::performance::PerformanceProfile::parse(v) {
                cfg.performance.profile = p.as_str().to_string();
            }
        }
        if let Some(v) = &self.echo_mode {
            if matches!(v.as_str(), "auto" | "headset" | "speaker" | "off") {
                cfg.voice.echo_mode = v.clone();
            }
        }
        if let Some(v) = self.echo_cancellation {
            cfg.voice.echo_cancellation = v;
        }
        if let Some(v) = self.echo_half_duplex {
            cfg.voice.echo_half_duplex = v;
        }
        if let Some(v) = self.echo_residual_margin_db {
            cfg.voice.echo_residual_margin_db = v.clamp(-12.0, 12.0);
        }
    }

    pub fn update_from_patch(&mut self, patch: &SettingsPatch) {
        if let Some(v) = patch.tts_speed {
            self.tts_speed = Some(v);
        }
        if let Some(v) = patch.volume {
            self.volume = Some(v);
        }
        if let Some(v) = patch.wake_sensitivity {
            self.wake_sensitivity = Some(v);
        }
        if let Some(v) = patch.followup_ms {
            self.followup_ms = Some(v);
        }
        if let Some(v) = &patch.wake_phrases {
            self.wake_phrases = Some(v.clone());
        }
        if let Some(v) = patch.hands_free {
            self.hands_free = Some(v);
        }
        if let Some(v) = patch.wake_word {
            self.wake_word = Some(v);
        }
        if let Some(v) = &patch.input_device {
            self.input_device = Some(v.clone());
        }
        if let Some(v) = &patch.output_device {
            self.output_device = Some(v.clone());
        }
        if let Some(v) = &patch.wake_engine {
            self.wake_engine = Some(v.clone());
        }
        if let Some(v) = patch.voice_id_enabled {
            self.voice_id_enabled = Some(v);
        }
        if let Some(v) = patch.voice_id_threshold {
            self.voice_id_threshold = Some(v);
        }
        if let Some(v) = &patch.voice_profile {
            self.voice_profile = Some(v.clone());
        }
        if let Some(v) = &patch.voice_speeds {
            self.voice_speeds = Some(v.clone());
        }
        if let Some(v) = patch.sentence_pause_ms {
            self.sentence_pause_ms = Some(v);
        }
        if let Some(v) = &patch.pronunciation_entries {
            self.pronunciation_entries = Some(v.clone());
        }
        if let Some(v) = &patch.performance_profile {
            self.performance_profile = Some(v.clone());
        }
        if let Some(v) = &patch.echo_mode {
            self.echo_mode = Some(v.clone());
        }
        if let Some(v) = patch.echo_cancellation {
            self.echo_cancellation = Some(v);
        }
        if let Some(v) = patch.echo_half_duplex {
            self.echo_half_duplex = Some(v);
        }
        if let Some(v) = patch.echo_residual_margin_db {
            self.echo_residual_margin_db = Some(v);
        }
    }
}

/// Partial update accepted by `POST /v1/voice/settings`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SettingsPatch {
    pub tts_speed: Option<f32>,
    pub volume: Option<f32>,
    pub wake_sensitivity: Option<f32>,
    pub followup_ms: Option<u64>,
    pub wake_phrases: Option<Vec<String>>,
    pub hands_free: Option<bool>,
    pub wake_word: Option<bool>,
    pub muted: Option<bool>,
    pub input_device: Option<String>,
    pub output_device: Option<String>,
    pub wake_engine: Option<String>,
    pub voice_id_enabled: Option<bool>,
    pub voice_id_threshold: Option<f32>,
    pub voice_profile: Option<String>,
    pub performance_profile: Option<String>,
    /// V05B-HF04 voice control settings.
    pub voice_speeds: Option<BTreeMap<String, f32>>,
    pub sentence_pause_ms: Option<u32>,
    pub pronunciation_entries: Option<Vec<CustomPronunciationEntry>>,
    pub echo_mode: Option<String>,
    pub echo_cancellation: Option<bool>,
    pub echo_half_duplex: Option<bool>,
    pub echo_residual_margin_db: Option<f32>,
}

impl SettingsPatch {
    pub fn validate(&self) -> VoiceResult<()> {
        if let Some(v) = self.tts_speed {
            if !(0.5..=2.0).contains(&v) {
                return Err(VoiceError::config("tts_speed muss zwischen 0.5 und 2.0 liegen"));
            }
        }
        if let Some(v) = self.volume {
            if !(0.0..=2.0).contains(&v) {
                return Err(VoiceError::config("volume muss zwischen 0.0 und 2.0 liegen"));
            }
        }
        if let Some(v) = self.wake_sensitivity {
            if !(0.0..=1.0).contains(&v) {
                return Err(VoiceError::config("wake_sensitivity muss zwischen 0.0 und 1.0 liegen"));
            }
        }
        if let Some(v) = self.followup_ms {
            if v > 120_000 {
                return Err(VoiceError::config("followup_ms darf hoechstens 120000 sein"));
            }
        }
        if let Some(phrases) = &self.wake_phrases {
            let cleaned: Vec<&String> = phrases.iter().filter(|p| !p.trim().is_empty()).collect();
            if cleaned.is_empty() {
                return Err(VoiceError::config("wake_phrases darf nicht leer sein"));
            }
            if cleaned.iter().any(|p| p.chars().count() > 48) {
                return Err(VoiceError::config("wake_phrases: einzelne Phrase zu lang (max 48 Zeichen)"));
            }
        }
        if let Some(engine) = &self.wake_engine {
            if !matches!(engine.as_str(), "hybrid" | "openwakeword" | "stt") {
                return Err(VoiceError::config("wake_engine muss hybrid, openwakeword oder stt sein"));
            }
        }
        if let Some(v) = self.voice_id_threshold {
            if !(0.5..=1.0).contains(&v) {
                return Err(VoiceError::config("voice_id_threshold muss zwischen 0.5 und 1.0 liegen"));
            }
        }
        if let Some(v) = &self.input_device {
            if v.chars().count() > 200 {
                return Err(VoiceError::config("input_device zu lang"));
            }
        }
        if let Some(v) = &self.output_device {
            if v.chars().count() > 200 {
                return Err(VoiceError::config("output_device zu lang"));
            }
        }
        if let Some(v) = &self.voice_profile {
            if !crate::voice_profiles::is_known_profile_or_auto(v) {
                return Err(VoiceError::config(format!("unbekanntes Stimmprofil: {v}")));
            }
        }
        if let Some(map) = &self.voice_speeds {
            if map.len() > 20 {
                return Err(VoiceError::config("voice_speeds: zu viele Eintraege (max 20)"));
            }
            for (profile, speed) in map {
                if !crate::voice_profiles::is_known_profile_or_auto(profile) || profile == "auto" {
                    return Err(VoiceError::config(format!(
                        "voice_speeds: unbekanntes Stimmprofil '{profile}'"
                    )));
                }
                if !(0.5..=2.0).contains(speed) {
                    return Err(VoiceError::config(format!(
                        "Sprechtempo fuer '{profile}' muss zwischen 0.5 und 2.0 liegen"
                    )));
                }
            }
        }
        if let Some(v) = self.sentence_pause_ms {
            if v > 600 {
                return Err(VoiceError::config("sentence_pause_ms darf hoechstens 600 sein"));
            }
        }
        if let Some(entries) = &self.pronunciation_entries {
            pronunciation::validate_custom_entries(entries).map_err(VoiceError::config)?;
        }
        if let Some(v) = &self.performance_profile {
            if !crate::performance::is_known_profile(v) {
                return Err(VoiceError::config("performance_profile muss quality, balanced, gaming oder eco sein"));
            }
        }
        if let Some(v) = &self.echo_mode {
            if !matches!(v.as_str(), "auto" | "headset" | "speaker" | "off") {
                return Err(VoiceError::config("echo_mode muss auto, headset, speaker oder off sein"));
            }
        }
        if let Some(v) = self.echo_residual_margin_db {
            if !(-12.0..=12.0).contains(&v) {
                return Err(VoiceError::config("echo_residual_margin_db muss zwischen -12 und 12 liegen"));
            }
        }
        Ok(())
    }

    pub fn touches_devices(&self) -> bool {
        self.input_device.is_some() || self.output_device.is_some()
    }
}

/// Runtime-only view returned by `GET /v1/voice/settings`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SettingsView {
    pub settings_path: Option<String>,
    pub persisted: PersistedSettings,
    pub tts_speed: f32,
    pub volume: f32,
    pub wake_sensitivity: f32,
    pub wake_threshold: f32,
    pub followup_ms: u64,
    pub wake_phrases: Vec<String>,
    pub hands_free: bool,
    pub wake_word: bool,
    pub muted: bool,
    pub voice_id_enabled: bool,
    pub voice_id_threshold: f32,
    pub wake_engine: String,
    pub voice_profile: String,
    pub performance_profile: String,
    /// V05B-HF04 voice control view.
    pub voice_speeds: BTreeMap<String, f32>,
    pub sentence_pause_ms: u32,
    pub pronunciation_entries: Vec<CustomPronunciationEntry>,
    pub default_voice_profile: String,
    pub echo_mode: String,
    pub echo_cancellation: bool,
    pub echo_half_duplex: bool,
    pub echo_residual_margin_db: f32,
}

pub fn voice_effective(cfg: &EngineConfig) -> VoiceSettings {
    cfg.voice.clone()
}
