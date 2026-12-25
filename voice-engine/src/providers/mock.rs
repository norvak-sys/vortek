use std::f32::consts::PI;
use crate::error::{VoiceError, VoiceResult};
use crate::providers::{
    BrainAdapter, BrainChunk, BrainRequest, ProviderInfo, SttProvider, SttResult, TtsAudio, TtsProvider,
};
use async_trait::async_trait;
use std::collections::VecDeque;
use std::sync::Mutex;
use std::time::Instant;
use tokio::sync::mpsc;

/// Deterministic STT mock. Clearly marked as mock in every result.
pub struct MockStt {
    replies: Mutex<VecDeque<String>>,
    default_text: Mutex<String>,
    delay_ms: u64,
    info: ProviderInfo,
}

impl MockStt {
    pub fn new(default_text: impl Into<String>) -> Self {
        Self {
            replies: Mutex::new(VecDeque::new()),
            default_text: Mutex::new(default_text.into()),
            delay_ms: 0,
            info: ProviderInfo::mock("stt", "scripted-mock"),
        }
    }

    pub fn with_replies(replies: Vec<String>, default_text: impl Into<String>, delay_ms: u64) -> Self {
        Self {
            replies: Mutex::new(replies.into()),
            default_text: Mutex::new(default_text.into()),
            delay_ms,
            info: ProviderInfo::mock("stt", "scripted-mock"),
        }
    }

    pub fn push_reply(&self, text: impl Into<String>) {
        self.replies.lock().unwrap().push_back(text.into());
    }

    pub fn set_default(&self, text: impl Into<String>) {
        *self.default_text.lock().unwrap() = text.into();
    }
}

#[async_trait]
impl SttProvider for MockStt {
    fn info(&self) -> ProviderInfo {
        self.info.clone()
    }

    async fn transcribe(&self, audio: &[f32], sample_rate: u32, _language: &str) -> VoiceResult<SttResult> {
        let t0 = Instant::now();
        if self.delay_ms > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(self.delay_ms)).await;
        }
        let text = self
            .replies
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| self.default_text.lock().unwrap().clone());
        let audio_ms = if sample_rate > 0 { audio.len() as f64 * 1000.0 / sample_rate as f64 } else { 0.0 };
        Ok(SttResult {
            text,
            provider: self.info.clone(),
            latency_ms: t0.elapsed().as_secs_f64() * 1000.0,
            audio_ms,
        })
    }
}

/// Deterministic TTS mock that emits a speech-like harmonic tone.
/// Clearly marked as mock; never presented as a natural voice.
pub struct MockTts {
    sample_rate: u32,
    ms_per_char: f32,
    info: ProviderInfo,
}

impl MockTts {
    pub fn new(ms_per_char: f32) -> Self {
        Self {
            sample_rate: 22_050,
            ms_per_char: ms_per_char.max(1.0),
            info: ProviderInfo::mock("tts", "tone-mock"),
        }
    }
}

#[async_trait]
impl TtsProvider for MockTts {
    fn info(&self) -> ProviderInfo {
        self.info.clone()
    }

    async fn synthesize(&self, text: &str, _speed: f32) -> VoiceResult<TtsAudio> {
        let t0 = Instant::now();
        let chars = text.chars().count().max(1) as f32;
        let duration_ms = (chars * self.ms_per_char).clamp(120.0, 12_000.0) as f64;
        let n = ((self.sample_rate as f64) * duration_ms / 1000.0) as usize;
        let mut samples = Vec::with_capacity(n);
        let base = 210.0_f32;
        for i in 0..n {
            let t = i as f32 / self.sample_rate as f32;
            // Syllable-like envelope so analyzer and Tidal Lattice see changing bands.
            let syllable = 0.55 + 0.45 * (2.0 * PI * 3.7 * t).sin();
            let tone = (2.0 * PI * base * t).sin() * 0.55
                + (2.0 * PI * base * 2.0 * t).sin() * 0.22
                + (2.0 * PI * base * 3.0 * t).sin() * 0.10;
            let fade = (i as f32 / 220.0).min(1.0) * (((n - i) as f32 / 220.0).min(1.0));
            samples.push(tone * syllable * fade * 0.35);
        }
        Ok(TtsAudio {
            samples,
            sample_rate: self.sample_rate,
            provider: self.info.clone(),
            latency_ms: t0.elapsed().as_secs_f64() * 1000.0,
            duration_ms,
        })
    }
}

/// Deterministic streaming mock brain. It never claims to be JARVIS.
pub struct MockBrain {
    chunk_delay_ms: u64,
    override_text: Mutex<Option<String>>,
    info: ProviderInfo,
}

impl MockBrain {
    pub fn new(chunk_delay_ms: u64) -> Self {
        Self {
            chunk_delay_ms,
            override_text: Mutex::new(None),
            info: ProviderInfo::mock("brain", "deterministic-mock-brain"),
        }
    }

    pub fn set_response(&self, text: impl Into<String>) {
        *self.override_text.lock().unwrap() = Some(text.into());
    }

    fn response_for(&self, text: &str) -> String {
        if let Some(custom) = self.override_text.lock().unwrap().clone() {
            return custom;
        }
        let lower = text.to_lowercase();
        if lower.contains("status") || lower.contains("system") {
            "Der Mock-Brain ist aktiv. Das echte JARVIS-Gehirn ist in diesem Lauf nicht angebunden. Dies ist eine klar gekennzeichnete Testantwort für die Sprachpipeline.".to_string()
        } else {
            format!(
                "Dies ist eine Mock-Antwort auf: {}. Das echte JARVIS-Gehirn ist nicht angebunden. Der Text dient nur zum Testen der Sprachpipeline.",
                text.trim()
            )
        }
    }
}

#[async_trait]
impl BrainAdapter for MockBrain {
    fn info(&self) -> ProviderInfo {
        self.info.clone()
    }

    async fn respond(&self, request: BrainRequest, tx: mpsc::Sender<BrainChunk>) -> VoiceResult<()> {
        let text = self.response_for(&request.text);
        let words: Vec<&str> = text.split_whitespace().collect();
        for (i, word) in words.iter().enumerate() {
            if self.chunk_delay_ms > 0 {
                tokio::time::sleep(std::time::Duration::from_millis(self.chunk_delay_ms)).await;
            }
            let piece = if i + 1 == words.len() {
                format!("{word}.")
            } else {
                format!("{word} ")
            };
            if tx.send(BrainChunk::Delta(piece)).await.is_err() {
                return Ok(());
            }
        }
        let _ = tx
            .send(BrainChunk::Done {
                meta: Some(serde_json::json!({ "mock": true, "brain": "deterministic-mock-brain" })),
            })
            .await;
        Ok(())
    }
}

/// Failing providers for honest error-path tests.
pub struct FailingStt {
    info: ProviderInfo,
}

impl FailingStt {
    pub fn new() -> Self {
        Self {
            info: ProviderInfo::mock("stt", "failing-mock"),
        }
    }
}

#[async_trait]
impl SttProvider for FailingStt {
    fn info(&self) -> ProviderInfo {
        self.info.clone()
    }
    async fn transcribe(&self, _audio: &[f32], _sample_rate: u32, _language: &str) -> VoiceResult<SttResult> {
        Err(VoiceError::provider("stt", "absichtlich fehlgeschlagener STT-Test"))
    }
}

pub struct FailingTts {
    info: ProviderInfo,
}

impl FailingTts {
    pub fn new() -> Self {
        Self {
            info: ProviderInfo::mock("tts", "failing-mock"),
        }
    }
}

#[async_trait]
impl TtsProvider for FailingTts {
    fn info(&self) -> ProviderInfo {
        self.info.clone()
    }
    async fn synthesize(&self, _text: &str, _speed: f32) -> VoiceResult<TtsAudio> {
        Err(VoiceError::provider("tts", "absichtlich fehlgeschlagener TTS-Test"))
    }
}

pub struct FailingBrain {
    info: ProviderInfo,
}

impl FailingBrain {
    pub fn new() -> Self {
        Self {
            info: ProviderInfo::mock("brain", "failing-mock"),
        }
    }
}

#[async_trait]
impl BrainAdapter for FailingBrain {
    fn info(&self) -> ProviderInfo {
        self.info.clone()
    }
    async fn respond(&self, _request: BrainRequest, _tx: mpsc::Sender<BrainChunk>) -> VoiceResult<()> {
        Err(VoiceError::provider("brain", "absichtlich fehlgeschlagener Brain-Test"))
    }
}
