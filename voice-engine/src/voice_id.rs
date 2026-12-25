//! Optional prototype voice-ID module (speaker verification).
//!
//! Uses sherpa-onnx `SpeakerEmbeddingExtractor` with the 3D-Speaker
//! ERes2Net model (192-dim, Apache-2.0) inside the existing local sidecar.
//! Only the normalized embedding is stored in a local JSON profile; no audio
//! recordings are kept. Enrollment happens only when the user explicitly
//! starts it from the UI.

use crate::audio::{write_wav_i16, TARGET_SAMPLE_RATE};
use crate::error::{VoiceError, VoiceResult};
use crate::providers::worker::{temp_file, LocalWorker};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct VoiceIdStatus {
    pub enabled: bool,
    pub available: bool,
    pub enrolled: bool,
    pub threshold: f32,
    pub model: String,
    pub profile_path: String,
    pub detail: String,
    pub enroll_seconds: Option<f64>,
    pub created_at: Option<String>,
    pub updated_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VerifyOutcome {
    pub accepted: bool,
    pub score: f32,
    pub threshold: f32,
}

pub struct VoiceIdService {
    worker: Arc<LocalWorker>,
    model: PathBuf,
    profile: PathBuf,
    threshold: RwLock<f32>,
    enabled: AtomicBool,
    status: RwLock<VoiceIdStatus>,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

impl VoiceIdService {
    pub fn new(worker: Arc<LocalWorker>, model: PathBuf, profile: PathBuf, threshold: f32, enabled: bool) -> Arc<Self> {
        let status = VoiceIdStatus {
            enabled,
            available: model.is_file(),
            enrolled: false,
            threshold,
            model: model
                .file_name()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_else(|| "voiceid".to_string()),
            profile_path: profile.to_string_lossy().to_string(),
            detail: "Status wird geladen".to_string(),
            enroll_seconds: None,
            created_at: None,
            updated_ms: now_ms(),
        };
        Arc::new(Self {
            worker,
            model,
            profile,
            threshold: RwLock::new(threshold),
            enabled: AtomicBool::new(enabled),
            status: RwLock::new(status),
        })
    }

    pub fn status(&self) -> VoiceIdStatus {
        let mut st = self.status.read().unwrap().clone();
        st.enabled = self.enabled.load(Ordering::SeqCst);
        st.threshold = *self.threshold.read().unwrap();
        st
    }

    pub fn set_enabled(&self, enabled: bool) {
        self.enabled.store(enabled, Ordering::SeqCst);
        self.status.write().unwrap().enabled = enabled;
    }

    pub fn set_threshold(&self, threshold: f32) {
        let t = threshold.clamp(0.5, 1.0);
        *self.threshold.write().unwrap() = t;
        self.status.write().unwrap().threshold = t;
    }

    /// True only when the module is enabled, the model exists and a profile is enrolled.
    pub fn is_active(&self) -> bool {
        let st = self.status.read().unwrap();
        self.enabled.load(Ordering::SeqCst) && st.available && st.enrolled
    }

    fn params(&self) -> Value {
        json!({
            "model": self.model.to_string_lossy(),
            "profile": self.profile.to_string_lossy(),
        })
    }

    pub async fn refresh(&self) -> VoiceIdStatus {
        let result = self.worker.request("voiceid_status", self.params()).await;
        let mut st = self.status.write().unwrap();
        st.updated_ms = now_ms();
        match result {
            Ok(data) => {
                st.available = data.get("available").and_then(|v| v.as_bool()).unwrap_or(false);
                st.enrolled = data.get("enrolled").and_then(|v| v.as_bool()).unwrap_or(false);
                st.enroll_seconds = data.get("enroll_seconds").and_then(|v| v.as_f64());
                st.created_at = data.get("created_at").and_then(|v| v.as_str()).map(|s| s.to_string());
                st.detail = if !st.available {
                    "Voice-ID-Modell nicht gefunden (fetch-models.py --manifest models/manifest-v03.json)".to_string()
                } else if st.enrolled {
                    "Stimmprofil eingelernt (nur Embedding gespeichert)".to_string()
                } else {
                    "Kein Stimmprofil eingelernt".to_string()
                };
            }
            Err(err) => {
                st.detail = format!("Voice-ID nicht verfuegbar: {}", err.message);
            }
        }
        let mut out = st.clone();
        out.enabled = self.enabled.load(Ordering::SeqCst);
        out.threshold = *self.threshold.read().unwrap();
        out
    }

    pub async fn enroll(&self, pcm: &[f32]) -> VoiceResult<Value> {
        let wav = temp_file("voiceid-enroll", "wav");
        write_wav_i16(&wav, pcm, TARGET_SAMPLE_RATE)?;
        let mut params = self.params();
        params["wav"] = json!(wav.to_string_lossy());
        // Consent is enforced by the API path before reaching this method; the
        // sidecar additionally re-checks the flag and stores only the embedding.
        params["consent"] = json!(true);
        params["samples"] = json!(1);
        let result = self.worker.request("voiceid_enroll", params).await;
        let _ = std::fs::remove_file(&wav);
        let data = result?;
        self.refresh().await;
        Ok(data)
    }

    pub async fn verify(&self, pcm: &[f32]) -> VoiceResult<VerifyOutcome> {
        let wav = temp_file("voiceid-verify", "wav");
        write_wav_i16(&wav, pcm, TARGET_SAMPLE_RATE)?;
        let mut params = self.params();
        params["wav"] = json!(wav.to_string_lossy());
        params["threshold"] = json!(*self.threshold.read().unwrap());
        let result = self.worker.request("voiceid_verify", params).await;
        let _ = std::fs::remove_file(&wav);
        let data = result?;
        Ok(VerifyOutcome {
            accepted: data.get("accepted").and_then(|v| v.as_bool()).unwrap_or(true),
            score: data.get("score").and_then(|v| v.as_f64()).unwrap_or(0.0) as f32,
            threshold: data.get("threshold").and_then(|v| v.as_f64()).unwrap_or(0.5) as f32,
        })
    }

    pub async fn delete(&self) -> VoiceResult<Value> {
        let data = self.worker.request("voiceid_delete", self.params()).await?;
        self.refresh().await;
        Ok(data)
    }
}

#[allow(dead_code)]
pub fn unavailable_status(detail: &str) -> VoiceIdStatus {
    VoiceIdStatus {
        enabled: false,
        available: false,
        enrolled: false,
        threshold: 0.5,
        model: String::new(),
        profile_path: String::new(),
        detail: detail.to_string(),
        enroll_seconds: None,
        created_at: None,
        updated_ms: now_ms(),
    }
}

#[allow(dead_code)]
pub fn voiceid_error(code: &str, message: &str) -> VoiceError {
    VoiceError::new(code, message)
}
