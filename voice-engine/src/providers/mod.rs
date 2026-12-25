pub mod audiocpp;
pub mod brain_http;
pub mod kokoro_worker;
pub mod mock;
pub mod pocket_worker;
pub mod qwen_worker;
pub mod router;
pub mod worker;

use crate::error::VoiceResult;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProviderInfo {
    pub id: String,
    pub provider: String,
    pub model: Option<String>,
    pub mock: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

impl ProviderInfo {
    pub fn mock(provider: &str, model: &str) -> Self {
        Self {
            id: format!("mock-{provider}"),
            provider: format!("mock-{provider}"),
            model: Some(model.to_string()),
            mock: true,
            note: Some("MOCK – klar gekennzeichnet, kein echtes Modell".to_string()),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct SttResult {
    pub text: String,
    pub provider: ProviderInfo,
    pub latency_ms: f64,
    pub audio_ms: f64,
}

#[async_trait]
pub trait SttProvider: Send + Sync {
    fn info(&self) -> ProviderInfo;
    async fn transcribe(&self, audio: &[f32], sample_rate: u32, language: &str) -> VoiceResult<SttResult>;
    /// V05B-HF01: live component health for status/health endpoints.
    fn health(&self) -> serde_json::Value {
        serde_json::json!({ "ok": true, "kind": "mock-or-static" })
    }
}

#[derive(Debug, Clone)]
pub struct TtsAudio {
    pub samples: Vec<f32>,
    pub sample_rate: u32,
    pub provider: ProviderInfo,
    pub latency_ms: f64,
    pub duration_ms: f64,
}

/// V04: extended TTS request (style/prosody hints). Existing providers can
/// ignore the extra fields through the default `synthesize_request` method.
#[derive(Debug, Clone, Default)]
pub struct TtsRequest {
    pub text: String,
    pub speed: f32,
    /// Prosody style: neutral | greeting | humorous | technical | hardware | long
    pub style: String,
    pub is_last: bool,
    /// V05B-HF04: Kokoro input segments (direct IPA + cleaned text). Empty for
    /// text-only engines; `text` always carries the clean text fallback.
    pub segments: Vec<crate::pronunciation::PronunciationSegment>,
}

/// Runtime selection pushed from the engine settings to the TTS router.
#[derive(Debug, Clone)]
pub struct TtsRuntime {
    pub engine: String,
    pub voice_profile: String,
    pub performance_profile: String,
    pub speed: f32,
    /// V05B-HF04: per-voice speed map keyed by profile id (0.5..=2.0).
    pub voice_speeds: std::collections::BTreeMap<String, f32>,
}

/// V05B: items emitted by a streaming TTS provider (Pocket TTS real-time
/// audio frames). Full-file engines use the default single-chunk fallback.
#[derive(Debug, Clone)]
pub enum TtsStreamItem {
    Start {
        sample_rate: u32,
        provider: ProviderInfo,
        voice: Option<String>,
    },
    Audio {
        samples: Vec<f32>,
    },
    Done {
        provider: ProviderInfo,
        first_frame_ms: f64,
        total_ms: f64,
        duration_ms: f64,
        chunks: u32,
        cancelled: bool,
    },
    Error {
        code: String,
        message: String,
    },
}

#[async_trait]
pub trait TtsProvider: Send + Sync {
    fn info(&self) -> ProviderInfo;
    /// V05B-HF01: live component health for status/health endpoints.
    fn health(&self) -> serde_json::Value {
        serde_json::json!({ "ok": true, "kind": "mock-or-static" })
    }
    async fn synthesize(&self, text: &str, speed: f32) -> VoiceResult<TtsAudio>;
    /// V04B: synthesize with prosody hints; falls back to `synthesize`.
    async fn synthesize_request(&self, req: TtsRequest) -> VoiceResult<TtsAudio> {
        self.synthesize(&req.text, req.speed).await
    }
    /// V04B/D: apply voice profile and performance profile at runtime.
    async fn configure(&self, _runtime: &TtsRuntime) -> VoiceResult<()> {
        Ok(())
    }
    /// V06B: synthesize a short preview for a voice profile without keeping
    /// the profile active. The router restores the previous runtime.
    async fn synthesize_preview(
        &self,
        _text: &str,
        _voice_profile: &str,
        _performance_profile: &str,
    ) -> VoiceResult<TtsAudio> {
        Err(crate::error::VoiceError::provider("preview", "Vorschau wird von dieser TTS-Engine nicht unterstuetzt"))
    }
    /// V04D: diagnostics for the status endpoint (voice/performance routing).
    fn performance(&self) -> Option<serde_json::Value> {
        None
    }
    /// V05B: true when the provider streams audio frames while synthesizing.
    /// Unloads this provider's own GPU models; they are loaded again on the next synthesis.
    /// `None` while a synthesis holds them, otherwise whether anything was loaded.
    async fn release_gpu_models(&self) -> Option<bool> {
        Some(false)
    }

    fn supports_streaming(&self) -> bool {
        false
    }
    /// V05B: speech-normalization engine flavour (pocket | piper | kokoro | general).
    fn speech_engine(&self) -> String {
        "general".to_string()
    }
    /// V05B-HF04: effective base speed for the resolved voice profile
    /// (per-voice map wins over the global legacy `tts_speed`).
    fn base_speed(&self) -> Option<f32> {
        None
    }
    /// V05B: stream audio frames for one text chunk. Cancellation must stop
    /// synthesis immediately and discard pending frames. The default collects
    /// the full audio and emits it as one frame (for non-streaming engines).
    async fn synthesize_stream(
        &self,
        req: TtsRequest,
        tx: mpsc::Sender<TtsStreamItem>,
        cancel: &CancellationToken,
    ) -> VoiceResult<()> {
        if cancel.is_cancelled() {
            return Ok(());
        }
        let audio = self.synthesize_request(req).await?;
        let provider = audio.provider.clone();
        let _ = tx
            .send(TtsStreamItem::Start {
                sample_rate: audio.sample_rate,
                provider: provider.clone(),
                voice: None,
            })
            .await;
        let _ = tx.send(TtsStreamItem::Audio { samples: audio.samples }).await;
        let _ = tx
            .send(TtsStreamItem::Done {
                provider,
                first_frame_ms: audio.latency_ms,
                total_ms: audio.latency_ms,
                duration_ms: audio.duration_ms,
                chunks: 1,
                cancelled: false,
            })
            .await;
        Ok(())
    }
    /// V05B: warm persistent workers (e.g. Pocket TTS model) without a turn.
    async fn warmup(&self) -> VoiceResult<()> {
        Ok(())
    }
    /// V05B: stop persistent workers and release memory/processes.
    async fn shutdown(&self) -> VoiceResult<()> {
        Ok(())
    }
}

/// V06B-HF01: dialogue history message passed to chat brains so follow-up
/// questions and short answers ("Warum?", "Ja") keep their context.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct BrainMessage {
    pub role: String,
    pub content: String,
}

#[derive(Debug, Clone)]
pub struct BrainRequest {
    pub text: String,
    pub turn_id: String,
    pub language: String,
    pub history: Vec<BrainMessage>,
}

#[derive(Debug, Clone)]
pub enum BrainChunk {
    Delta(String),
    Done { meta: Option<serde_json::Value> },
    Error(crate::error::VoiceError),
}

#[async_trait]
pub trait BrainAdapter: Send + Sync {
    fn info(&self) -> ProviderInfo;
    async fn respond(&self, request: BrainRequest, tx: mpsc::Sender<BrainChunk>) -> VoiceResult<()>;
    /// V05B-HF01: live component health for status/health endpoints.
    fn health(&self) -> serde_json::Value {
        serde_json::json!({ "ok": true })
    }
}

pub type SharedStt = Arc<dyn SttProvider>;
pub type SharedTts = Arc<dyn TtsProvider>;
pub type SharedBrain = Arc<dyn BrainAdapter>;
