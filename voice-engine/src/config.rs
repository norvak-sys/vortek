use crate::error::{VoiceError, VoiceResult};
use crate::pronunciation::CustomPronunciationEntry;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct EngineConfig {
    pub server: ServerConfig,
    pub audio: AudioConfig,
    pub vad: VadSettings,
    pub stt: SttConfig,
    pub tts: TtsConfig,
    pub brain: BrainConfig,
    pub voice: VoiceSettings,
    pub wake: WakeSettings,
    pub voice_id: VoiceIdSettings,
    /// V04D: adaptive voice performance profiles (quality | balanced | gaming | eco).
    pub performance: PerformanceConfig,
    /// V05B: deterministic hardware answers from J04SIG2 telemetry (no LLM).
    pub deterministic: DeterministicConfig,
    #[serde(skip)]
    pub config_dir: Option<PathBuf>,
    #[serde(skip)]
    pub mock_override: bool,
    #[serde(skip)]
    pub models_dir: Option<PathBuf>,
}

impl Default for EngineConfig {
    fn default() -> Self {
        Self {
            server: ServerConfig::default(),
            audio: AudioConfig::default(),
            vad: VadSettings::default(),
            stt: SttConfig::default(),
            tts: TtsConfig::default(),
            brain: BrainConfig::default(),
            voice: VoiceSettings::default(),
            wake: WakeSettings::default(),
            voice_id: VoiceIdSettings::default(),
            performance: PerformanceConfig::default(),
            deterministic: DeterministicConfig::default(),
            config_dir: None,
            mock_override: false,
            models_dir: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ServerConfig {
    pub bind: String,
    pub token_env: String,
    pub allowed_origins: Vec<String>,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            bind: "127.0.0.1:8788".to_string(),
            token_env: "FERRUM_VOICE_TOKEN".to_string(),
            allowed_origins: vec![
                "http://127.0.0.1:3000".to_string(),
                "http://localhost:3000".to_string(),
            ],
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AudioConfig {
    pub input_device: String,
    pub output_device: String,
    pub sample_rate: u32,
    pub frame_ms: u32,
}

impl Default for AudioConfig {
    fn default() -> Self {
        Self {
            input_device: String::new(),
            output_device: String::new(),
            sample_rate: 16_000,
            frame_ms: 30,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct VadSettings {
    pub provider: String,
    pub threshold_db: f32,
    pub noise_margin_db: f32,
    pub speech_start_ms: u32,
    pub speech_end_ms: u32,
    /// Short thinking pause inside an utterance before a `Pause` event is
    /// emitted (utterance stays open). Must be below `speech_end_ms`.
    pub pause_ms: u32,
    pub max_speech_ms: u32,
    pub barge_in_min_ms: u32,
    /// V06B-HF04: max silence gap inside one spoken barge-in phrase.
    pub barge_gap_ms: u32,
    /// V06B-HF04: rolling evidence window for barge-in; older evidence expires.
    pub barge_window_ms: u32,
    /// V06B-HF04: silence endpoint after a barge-in trigger.
    pub barge_endpoint_ms: u32,
    /// V04C: spectral speech-likeness gate against steady background noise.
    pub noise_gate: bool,
    /// V04C: extend the final silence after a thinking pause so sentences are
    /// not cut off prematurely.
    pub adaptive_endpoint: bool,
    pub end_extension_ms: u32,
    pub max_end_ms: u32,
}

impl Default for VadSettings {
    fn default() -> Self {
        Self {
            provider: "energy".to_string(),
            threshold_db: -42.0,
            noise_margin_db: 9.0,
            speech_start_ms: 90,
            speech_end_ms: 450,
            pause_ms: 350,
            max_speech_ms: 15_000,
            barge_in_min_ms: 180,
            barge_gap_ms: 150,
            barge_window_ms: 350,
            barge_endpoint_ms: 600,
            noise_gate: true,
            adaptive_endpoint: false,
            end_extension_ms: 500,
            max_end_ms: 2_000,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct SttConfig {
    pub provider: String,
    pub python: String,
    pub worker_script: String,
    pub model_dir: String,
    pub threads: u32,
}

impl Default for SttConfig {
    fn default() -> Self {
        Self {
            provider: "mock".to_string(),
            python: "python".to_string(),
            worker_script: "../sidecars/local_voice.py".to_string(),
            model_dir: String::new(),
            threads: 4,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct TtsConfig {
    pub provider: String,
    pub python: String,
    pub worker_script: String,
    pub model_dir: String,
    pub threads: u32,
    pub speed: f32,
    pub speaker_id: Option<i64>,
    pub min_chunk_chars: usize,
    pub max_chunk_chars: usize,
    /// V04B: "auto" | "piper" | "canora" | "qwen3". Piper stays the fallback.
    pub engine: String,
    /// V04B: voice profile id or "auto".
    pub voice_profile: String,
    /// V04B: deterministic prosody planning (speed/pause/style).
    pub prosody_enabled: bool,
    pub base_sentence_pause_ms: u32,
    /// V04B: first chunk size cap for a faster speech start; 0 = profile default.
    pub first_chunk_max_chars: usize,
    /// V05B: Pocket TTS 6L sidecar interpreter (empty = ~/.ferrum/voice-venv-v05).
    pub pocket_python: String,
    /// V05B: path to sidecars/pocket_tts_worker.py.
    pub pocket_script: String,
    /// V05B: "binary" (default) or "json" for the IPC comparison.
    pub pocket_protocol: String,
    /// V05B: default Pocket voice when the profile is "auto".
    pub pocket_voice: String,
    /// V05B: configurable pronunciation dictionary (JSON).
    pub dictionary_path: String,
    /// V05B-HF04: Kokoro-ONNX sidecar interpreter (empty = V05 venv).
    pub kokoro_python: String,
    /// V05B-HF04: path to sidecars/kokoro_tts_worker.py.
    pub kokoro_script: String,
    /// V05B-HF04: Kokoro model directory (empty = <models>/v05/kokoro-victoria).
    pub kokoro_model_dir: String,
    pub kokoro_voice: String,
    pub kokoro_threads: u32,
    /// V06B: sidecar script for the audio.cpp Unified Audio Runtime (Qwen3-TTS native streaming).
    #[serde(default = "default_audio_cpp_script")]
    pub audio_cpp_script: String,
    /// V05B-HF04: per-voice speed keyed by profile id.
    #[serde(default)]
    pub voice_speeds: BTreeMap<String, f32>,
    /// V05B-HF04: user pronunciation dictionary persisted in voice-settings.json.
    #[serde(default)]
    pub pronunciation_entries: Vec<CustomPronunciationEntry>,
}

impl Default for TtsConfig {
    fn default() -> Self {
        Self {
            provider: "mock".to_string(),
            python: "python".to_string(),
            worker_script: "../sidecars/local_voice.py".to_string(),
            model_dir: String::new(),
            threads: 4,
            speed: 1.0,
            speaker_id: None,
            min_chunk_chars: 12,
            max_chunk_chars: 220,
            engine: "auto".to_string(),
            // V05B-HF04: Kokoro Victoria ist die vorlaeufige Standardstimme.
            voice_profile: "kokoro_victoria".to_string(),
            prosody_enabled: true,
            base_sentence_pause_ms: 130,
            first_chunk_max_chars: 0,
            pocket_python: String::new(),
            pocket_script: "../sidecars/pocket_tts_worker.py".to_string(),
            pocket_protocol: "binary".to_string(),
            pocket_voice: "juergen".to_string(),
            dictionary_path: "../config/speech-dictionary.json".to_string(),
            kokoro_python: String::new(),
            kokoro_script: "../sidecars/kokoro_tts_worker.py".to_string(),
            kokoro_model_dir: String::new(),
            kokoro_voice: "victoria".to_string(),
            kokoro_threads: 2,
            audio_cpp_script: default_audio_cpp_script(),
            voice_speeds: BTreeMap::new(),
            pronunciation_entries: Vec::new(),
        }
    }
}

/// V05B deterministic hardware answers (uses the E05 gateway telemetry endpoint).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct DeterministicConfig {
    pub enabled: bool,
    /// Empty = <brain.gateway_url>/v1/jarvis/telemetry
    pub telemetry_url: String,
    pub timeout_ms: u64,
}

impl Default for DeterministicConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            telemetry_url: String::new(),
            timeout_ms: 1500,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct BrainConfig {
    pub provider: String,
    pub gateway_url: String,
    pub token_env: String,
    pub model: String,
    pub timeout_ms: u64,
    pub system_prompt: String,
}

impl Default for BrainConfig {
    fn default() -> Self {
        Self {
            provider: "mock".to_string(),
            gateway_url: "http://127.0.0.1:8787".to_string(),
            token_env: "FERRUM_GATEWAY_TOKEN".to_string(),
            model: "ferrum-mock-1".to_string(),
            timeout_ms: 60_000,
            system_prompt: "Du bist FERRUM, ein lokaler Sprachassistent und fuehrst die Wuensche des Nutzers aus. Antworte knapp, klar und auf Deutsch in kurzen Saetzen, die gut vorgelesen werden koennen. Wenn der Nutzer dich bittet, etwas zu tun oder zu erzaehlen, tue das selbst und frage nicht den Nutzer. Beantworte Folgefragen mit dem Gespraechskontext; kurze Antworten wie Ja, Nein oder Warum beziehen sich auf den letzten Gespraechsschritt. Behaupte keine Aktionen ausgefuehrt zu haben, die du nicht ausgefuehrt hast.".to_string(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct VoiceSettings {
    pub language: String,
    pub hands_free: bool,
    pub wake_word: bool,
    pub wake_phrases: Vec<String>,
    pub barge_in: bool,
    pub barge_in_vad: bool,
    pub interrupted_hold_ms: u64,
    pub min_ptt_ms: u32,
    pub max_turn_audio_ms: u32,
    /// Conversation window: after a wake word or after an answer JARVIS waits
    /// this long for a follow-up without a new wake word. 0 disables follow-up.
    pub wake_followup_ms: u64,
    pub pre_roll_ms: u32,
    pub barge_guard_ms: u64,
    /// "auto" | "headset" | "speaker" | "off" – echo protection mode.
    pub echo_mode: String,
    /// Minimum microphone level (dBFS) during SPEAKING that counts as a
    /// barge-in candidate. Rejects quiet TTS bleed on loudspeakers.
    pub echo_guard_db: f32,
    /// Output gain 0.0..=2.0 applied to TTS playback.
    pub volume: f32,
    /// V04C: ignore capture/wake right after own speech ends (echo tail guard).
    pub post_speech_guard_ms: u64,
    /// V04C: echo attenuation headroom in dB; < 0 derives from echo mode
    /// (headset 35 dB, speaker 12 dB, off 0 dB). Used only as legacy fallback
    /// when AEC is disabled or no playback reference is active.
    pub echo_attenuation_db: f32,
    /// V05B-HF02: reference-based echo cancellation (WebRTC AEC3, pure Rust).
    pub echo_cancellation: bool,
    /// V05B-HF02: optional half-duplex fallback; blocks barge-in while JARVIS
    /// speaks, explicit interrupt/PTT stays available.
    pub echo_half_duplex: bool,
    /// V05B-HF02: residual must be at least `reference_dbfs + margin` to count
    /// as near-end speech while playback reference is active.
    pub echo_residual_margin_db: f32,
    /// V04C: short spoken phrases that end the conversation and return to idle.
    pub conversation_end_phrases: Vec<String>,
}

impl Default for VoiceSettings {
    fn default() -> Self {
        Self {
            language: "de".to_string(),
            hands_free: false,
            wake_word: false,
            wake_phrases: vec![
                "hey jarvis".to_string(),
                "jarvis".to_string(),
                "hey ferrum".to_string(),
                "ferrum".to_string(),
            ],
            barge_in: true,
            barge_in_vad: true,
            interrupted_hold_ms: 600,
            min_ptt_ms: 120,
            max_turn_audio_ms: 30_000,
            wake_followup_ms: 10_000,
            pre_roll_ms: 240,
            barge_guard_ms: 350,
            echo_mode: "auto".to_string(),
            echo_guard_db: -30.0,
            volume: 1.0,
            // 0 in library defaults keeps deterministic tests/wav pipelines
            // unaffected; the production example config enables 400 ms.
            post_speech_guard_ms: 0,
            echo_attenuation_db: -1.0,
            echo_cancellation: true,
            echo_half_duplex: false,
            echo_residual_margin_db: 0.0,
            conversation_end_phrases: vec![
                "danke".to_string(),
                "danke schön".to_string(),
                "danke schoen".to_string(),
                "das war's".to_string(),
                "das wars".to_string(),
                "das war alles".to_string(),
                "das reicht".to_string(),
                "ende".to_string(),
            ],
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct WakeSettings {
    /// "hybrid" = openWakeWord primary + local STT text gate fallback,
    /// "openwakeword" = openWakeWord only, "stt" = STT text gate only.
    pub engine: String,
    /// 0.0..=1.0; higher = more sensitive (lower model threshold).
    pub sensitivity: f32,
    /// Explicit threshold > 0 overrides the sensitivity mapping.
    pub threshold: f32,
    pub python: String,
    pub worker_script: String,
    pub model_dir: String,
}

/// V04D performance and GPU coordination settings.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct PerformanceConfig {
    /// "quality" | "balanced" | "gaming" | "eco"
    pub profile: String,
    /// Free VRAM (MB) required before the optional Qwen3 GPU engine is used.
    pub min_free_vram_mb: u64,
    /// Per-process GPU memory fraction cap for Qwen3-TTS (0.1..=0.9).
    pub vram_fraction: f32,
    /// Optional Qwen3-TTS sidecar interpreter (empty = ~/.ferrum/voice-venv-v04).
    pub qwen_python: String,
    pub qwen_script: String,
    /// Empty = <models>/v04/qwen3-tts-0.6b
    pub qwen_model_dir: String,
}

impl Default for PerformanceConfig {
    fn default() -> Self {
        Self {
            profile: "balanced".to_string(),
            min_free_vram_mb: 2_200,
            vram_fraction: 0.45,
            qwen_python: String::new(),
            qwen_script: "../sidecars/qwen_tts_worker.py".to_string(),
            qwen_model_dir: String::new(),
        }
    }
}

impl Default for WakeSettings {
    fn default() -> Self {
        Self {
            engine: "hybrid".to_string(),
            sensitivity: 0.55,
            threshold: 0.0,
            python: String::new(),
            worker_script: "../sidecars/wake_worker.py".to_string(),
            model_dir: String::new(),
        }
    }
}

impl WakeSettings {
    pub fn effective_threshold(&self) -> f32 {
        if self.threshold > 0.0 {
            self.threshold.clamp(0.05, 0.95)
        } else {
            (0.65 - 0.45 * self.sensitivity.clamp(0.0, 1.0)).clamp(0.10, 0.90)
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct VoiceIdSettings {
    /// Optional prototype module; requires an enrolled profile.
    pub enabled: bool,
    /// Empty = <models>/v03/voiceid/3dspeaker_speech_eres2net_sv_en_voxceleb_16k.onnx
    pub model_path: String,
    /// Empty = <runtime>/voice-profile.json
    pub profile_path: String,
    pub threshold: f32,
    pub enroll_ms: u32,
    pub threads: u32,
}

impl Default for VoiceIdSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            model_path: String::new(),
            profile_path: String::new(),
            threshold: 0.5,
            enroll_ms: 6_000,
            threads: 1,
        }
    }
}

impl EngineConfig {
    pub fn load(path: &Path) -> VoiceResult<Self> {
        let text = std::fs::read_to_string(path).map_err(|e| {
            VoiceError::config(format!("Konfiguration {} nicht lesbar: {e}", path.display()))
        })?;
        let mut cfg: EngineConfig = toml::from_str(&text).map_err(|e| {
            VoiceError::config(format!("Konfiguration {} ungueltig: {e}", path.display()))
        })?;
        cfg.config_dir = path.parent().map(|p| p.to_path_buf());
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn validate(&self) -> VoiceResult<()> {
        let addr: SocketAddr = self
            .server
            .bind
            .parse()
            .map_err(|_| VoiceError::config(format!("ungueltige Server-Adresse: {}", self.server.bind)))?;
        if !addr.ip().is_loopback() {
            return Err(VoiceError::config(
                "Voice-Engine bindet ausschliesslich an Loopback (127.0.0.1 oder ::1)",
            ));
        }
        if self.audio.sample_rate != 16_000 {
            return Err(VoiceError::config(
                "audio.sample_rate muss 16000 sein (STT/VAD sind darauf ausgelegt; CPAL resampelt)",
            ));
        }
        if !(10..=100).contains(&self.audio.frame_ms) {
            return Err(VoiceError::config("audio.frame_ms muss zwischen 10 und 100 liegen"));
        }
        if self.vad.provider != "energy" {
            return Err(VoiceError::config(format!(
                "vad.provider '{}' wird nicht unterstuetzt (verfuegbar: energy; Silero siehe Sidecar-Referenz)",
                self.vad.provider
            )));
        }
        if self.vad.speech_end_ms < 150 || self.vad.speech_end_ms > 5_000 {
            return Err(VoiceError::config("vad.speech_end_ms muss zwischen 150 und 5000 liegen"));
        }
        // V06C-EARLY: config validation for the two calibrated timing fields
        // (the calibration profile itself validates the narrower 80-250 ms and
        // 200-500 ms corridors).
        if !(50..=500).contains(&self.vad.speech_start_ms) {
            return Err(VoiceError::config("vad.speech_start_ms muss zwischen 50 und 500 liegen"));
        }
        if !(50..=1_000).contains(&self.voice.pre_roll_ms) {
            return Err(VoiceError::config("voice.pre_roll_ms muss zwischen 50 und 1000 liegen"));
        }
        if self.vad.pause_ms > self.vad.speech_end_ms {
            return Err(VoiceError::config("vad.pause_ms darf nicht groesser als vad.speech_end_ms sein"));
        }
        for (name, provider) in [
            ("stt.provider", self.stt.provider.as_str()),
            ("tts.provider", self.tts.provider.as_str()),
        ] {
            if !matches!(provider, "mock" | "local-worker") {
                return Err(VoiceError::config(format!(
                    "{name} '{}' wird nicht unterstuetzt (mock | local-worker)",
                    provider
                )));
            }
        }
        if !matches!(self.brain.provider.as_str(), "mock" | "jarvis" | "gateway" | "ollama" | "cognitive") {
            return Err(VoiceError::config(format!(
                "brain.provider '{}' wird nicht unterstuetzt (mock | jarvis | gateway | ollama | cognitive)",
                self.brain.provider
            )));
        }
        if self.brain.provider == "cognitive" {
            // CA07-D2: cognitive mode talks only to the local platform
            // (JarvisBrainAdapter, POST /v1/jarvis/ask) with a dedicated token.
            let url = self.brain.gateway_url.trim().to_lowercase();
            let loopback = url.starts_with("http://127.0.0.1:")
                || url.starts_with("http://localhost:")
                || url.starts_with("http://[::1]:");
            if !loopback {
                return Err(VoiceError::config(
                    "brain.gateway_url muss im Cognitive-Modus eine Loopback-HTTP-URL sein (Standard http://127.0.0.1:19890)",
                ));
            }
            if self.brain.token_env.trim().is_empty() {
                return Err(VoiceError::config(
                    "brain.token_env muss im Cognitive-Modus gesetzt sein (NORVAK_VOICE_CHANNEL_TOKEN)",
                ));
            }
            if self.brain.token_env == self.server.token_env || self.brain.token_env == "FERRUM_GATEWAY_TOKEN" {
                return Err(VoiceError::config(
                    "brain.token_env muss im Cognitive-Modus ein dediziertes Voice-Channel-Token sein (NORVAK_VOICE_CHANNEL_TOKEN), kein Gateway- oder Engine-Token",
                ));
            }
        }
        if self.tts.speed < 0.5 || self.tts.speed > 2.0 {
            return Err(VoiceError::config("tts.speed muss zwischen 0.5 und 2.0 liegen"));
        }
        if self.tts.max_chunk_chars < 24 {
            return Err(VoiceError::config("tts.max_chunk_chars muss mindestens 24 sein"));
        }
        if !matches!(self.tts.engine.as_str(), "auto" | "pocket" | "piper" | "canora" | "qwen3") {
            return Err(VoiceError::config("tts.engine muss auto, pocket, piper, canora oder qwen3 sein"));
        }
        if !matches!(self.tts.pocket_protocol.as_str(), "binary" | "json") {
            return Err(VoiceError::config("tts.pocket_protocol muss binary oder json sein"));
        }
        if !crate::voice_profiles::is_known_profile_or_auto(&self.tts.voice_profile) {
            return Err(VoiceError::config(format!(
                "tts.voice_profile '{}' ist unbekannt",
                self.tts.voice_profile
            )));
        }
        if self.tts.base_sentence_pause_ms > 600 {
            return Err(VoiceError::config("tts.base_sentence_pause_ms darf hoechstens 600 sein"));
        }
        if !(1..=4).contains(&self.tts.kokoro_threads) {
            return Err(VoiceError::config("tts.kokoro_threads muss zwischen 1 und 4 liegen"));
        }
        for (profile, speed) in &self.tts.voice_speeds {
            if !crate::voice_profiles::is_known_profile_or_auto(profile) || profile == "auto" {
                return Err(VoiceError::config(format!(
                    "tts.voice_speeds: unbekanntes Stimmprofil '{profile}'"
                )));
            }
            if !(0.5..=2.0).contains(speed) {
                return Err(VoiceError::config(format!(
                    "tts.voice_speeds['{profile}'] muss zwischen 0.5 und 2.0 liegen"
                )));
            }
        }
        crate::pronunciation::validate_custom_entries(&self.tts.pronunciation_entries)
            .map_err(VoiceError::config)?;
        if !crate::performance::is_known_profile(&self.performance.profile) {
            return Err(VoiceError::config("performance.profile muss quality, balanced, gaming oder eco sein"));
        }
        if self.performance.min_free_vram_mb > 20_000 {
            return Err(VoiceError::config("performance.min_free_vram_mb ist zu gross"));
        }
        if !(0.1..=0.9).contains(&self.performance.vram_fraction) {
            return Err(VoiceError::config("performance.vram_fraction muss zwischen 0.1 und 0.9 liegen"));
        }
        if !(60..=2_000).contains(&self.vad.barge_in_min_ms) {
            return Err(VoiceError::config("vad.barge_in_min_ms muss zwischen 60 und 2000 liegen"));
        }
        if self.vad.barge_window_ms < self.vad.barge_in_min_ms || self.vad.barge_window_ms > 3_000 {
            return Err(VoiceError::config(
                "vad.barge_window_ms muss zwischen barge_in_min_ms und 3000 liegen",
            ));
        }
        if self.vad.barge_gap_ms > 500 || self.vad.barge_gap_ms > self.vad.barge_window_ms {
            return Err(VoiceError::config("vad.barge_gap_ms darf hoechstens 500 und nicht groesser als barge_window_ms sein"));
        }
        if !(150..=2_000).contains(&self.vad.barge_endpoint_ms) {
            return Err(VoiceError::config("vad.barge_endpoint_ms muss zwischen 150 und 2000 liegen"));
        }
        if self.vad.end_extension_ms > 3_000 {
            return Err(VoiceError::config("vad.end_extension_ms darf hoechstens 3000 sein"));
        }
        if self.vad.max_end_ms < self.vad.speech_end_ms || self.vad.max_end_ms > 8_000 {
            return Err(VoiceError::config("vad.max_end_ms muss zwischen speech_end_ms und 8000 liegen"));
        }
        if self.voice.post_speech_guard_ms > 5_000 {
            return Err(VoiceError::config("voice.post_speech_guard_ms darf hoechstens 5000 sein"));
        }
        if self.voice.wake_phrases.is_empty() {
            return Err(VoiceError::config("voice.wake_phrases darf nicht leer sein"));
        }
        if !(0.0..=2.0).contains(&self.voice.volume) {
            return Err(VoiceError::config("voice.volume muss zwischen 0.0 und 2.0 liegen"));
        }
        if !matches!(self.voice.echo_mode.as_str(), "auto" | "headset" | "speaker" | "off") {
            return Err(VoiceError::config("voice.echo_mode muss auto, headset, speaker oder off sein"));
        }
        if !(-12.0..=12.0).contains(&self.voice.echo_residual_margin_db) {
            return Err(VoiceError::config("voice.echo_residual_margin_db muss zwischen -12 und 12 liegen"));
        }
        if self.voice.wake_followup_ms > 120_000 {
            return Err(VoiceError::config("voice.wake_followup_ms darf hoechstens 120000 sein"));
        }
        if !matches!(self.wake.engine.as_str(), "hybrid" | "openwakeword" | "stt") {
            return Err(VoiceError::config("wake.engine muss hybrid, openwakeword oder stt sein"));
        }
        if !(0.0..=1.0).contains(&self.wake.sensitivity) {
            return Err(VoiceError::config("wake.sensitivity muss zwischen 0.0 und 1.0 liegen"));
        }
        if !(0.5..=1.0).contains(&self.voice_id.threshold) {
            return Err(VoiceError::config("voice_id.threshold muss zwischen 0.5 und 1.0 liegen"));
        }
        if self.voice_id.enroll_ms < 2_000 || self.voice_id.enroll_ms > 15_000 {
            return Err(VoiceError::config("voice_id.enroll_ms muss zwischen 2000 und 15000 liegen"));
        }
        for origin in &self.server.allowed_origins {
            let ok = origin.starts_with("http://127.0.0.1") || origin.starts_with("http://localhost");
            if !ok {
                return Err(VoiceError::config(format!(
                    "server.allowed_origins darf nur lokale http-Origins enthalten: '{origin}'"
                )));
            }
        }
        Ok(())
    }

    /// Resolve a configured path relative to the config file (or cwd).
    pub fn resolve_path(&self, value: &str) -> PathBuf {
        let expanded = expand_tilde(value);
        if expanded.is_absolute() {
            return expanded;
        }
        match &self.config_dir {
            Some(dir) => dir.join(expanded),
            None => expanded,
        }
    }

    pub fn runtime_dir(&self) -> PathBuf {
        if let Some(dir) = &self.config_dir {
            return dir.clone();
        }
        default_runtime_dir()
    }

    pub fn models_root(&self) -> PathBuf {
        if let Some(dir) = &self.models_dir {
            return dir.clone();
        }
        if let Ok(env) = std::env::var("FERRUM_MODELS_DIR") {
            if !env.trim().is_empty() {
                return expand_tilde(env.trim());
            }
        }
        default_models_dir()
    }

    /// V03 models live next to the V01 model root: <models>/v03/{wake,voiceid}.
    pub fn v03_models_dir(&self) -> PathBuf {
        let root = self.models_root();
        let parent = root.parent().map(|p| p.to_path_buf()).unwrap_or_else(|| root.clone());
        parent.join("v03")
    }

    /// V04 models live next to the V01 model root: <models>/v04/{piper,canora,qwen3-tts-0.6b}.
    pub fn v04_models_dir(&self) -> PathBuf {
        let root = self.models_root();
        let parent = root.parent().map(|p| p.to_path_buf()).unwrap_or_else(|| root.clone());
        parent.join("v04")
    }

    pub fn canora_dir(&self) -> PathBuf {
        self.v04_models_dir().join("canora")
    }

    pub fn qwen_model_dir(&self) -> PathBuf {
        if !self.performance.qwen_model_dir.trim().is_empty() {
            return self.resolve_path(self.performance.qwen_model_dir.trim());
        }
        self.v04_models_dir().join("qwen3-tts-0.6b")
    }

    pub fn qwen_worker_script(&self) -> PathBuf {
        if self.performance.qwen_script.trim().is_empty() {
            return self.resolve_path("../sidecars/qwen_tts_worker.py");
        }
        self.resolve_path(self.performance.qwen_script.trim())
    }

    pub fn qwen_python_path(&self) -> PathBuf {
        if !self.performance.qwen_python.trim().is_empty() {
            return expand_tilde(self.performance.qwen_python.trim());
        }
        if let Ok(env) = std::env::var("FERRUM_QWEN_PYTHON") {
            if !env.trim().is_empty() {
                return expand_tilde(env.trim());
            }
        }
        if cfg!(windows) {
            home_dir().join(".ferrum").join("voice-venv-v04").join("Scripts").join("python.exe")
        } else {
            home_dir().join(".ferrum").join("voice-venv-v04").join("bin").join("python")
        }
    }

    pub fn wake_model_dir(&self) -> PathBuf {
        if !self.wake.model_dir.trim().is_empty() {
            return self.resolve_path(self.wake.model_dir.trim());
        }
        self.v03_models_dir().join("wake")
    }

    pub fn wake_worker_script(&self) -> PathBuf {
        self.resolve_path(self.wake.worker_script.trim())
    }

    pub fn wake_python(&self) -> String {
        if self.wake.python.trim().is_empty() {
            self.stt_python()
        } else {
            self.wake.python.trim().to_string()
        }
    }

    pub fn voice_id_model_path(&self) -> PathBuf {
        if !self.voice_id.model_path.trim().is_empty() {
            return self.resolve_path(self.voice_id.model_path.trim());
        }
        self.v03_models_dir()
            .join("voiceid")
            .join("3dspeaker_speech_eres2net_sv_en_voxceleb_16k.onnx")
    }

    pub fn voice_id_profile_path(&self) -> PathBuf {
        if !self.voice_id.profile_path.trim().is_empty() {
            return self.resolve_path(self.voice_id.profile_path.trim());
        }
        self.runtime_dir().join("voice-profile.json")
    }

    /// Persistent user settings; None in ad-hoc tests without config file or
    /// FERRUM_RUNTIME_DIR so unit tests never write into the real home dir.
    pub fn settings_path(&self) -> Option<PathBuf> {
        if self.config_dir.is_some() {
            return Some(self.runtime_dir().join("voice-settings.json"));
        }
        if let Ok(env) = std::env::var("FERRUM_RUNTIME_DIR") {
            if !env.trim().is_empty() {
                return Some(expand_tilde(env.trim()).join("voice-settings.json"));
            }
        }
        None
    }

    pub fn stt_model_dir(&self) -> PathBuf {
        if !self.stt.model_dir.trim().is_empty() {
            return self.resolve_path(self.stt.model_dir.trim());
        }
        self.models_root().join("stt-de")
    }

    pub fn tts_model_dir(&self) -> PathBuf {
        if !self.tts.model_dir.trim().is_empty() {
            return self.resolve_path(self.tts.model_dir.trim());
        }
        self.models_root().join("tts-de")
    }

    pub fn stt_worker_script(&self) -> PathBuf {
        self.resolve_path(self.stt.worker_script.trim())
    }

    pub fn tts_worker_script(&self) -> PathBuf {
        if self.tts.worker_script.trim().is_empty() {
            self.stt_worker_script()
        } else {
            self.resolve_path(self.tts.worker_script.trim())
        }
    }

    pub fn stt_python(&self) -> String {
        if self.stt.python.trim().is_empty() {
            "python".to_string()
        } else {
            self.stt.python.trim().to_string()
        }
    }

    pub fn tts_python(&self) -> String {
        if self.tts.python.trim().is_empty() {
            self.stt_python()
        } else {
            self.tts.python.trim().to_string()
        }
    }

    /// V05B: Pocket TTS interpreter. Explicit value wins; else
    /// ~/.ferrum/voice-venv-v05/Scripts/python.exe; else the TTS interpreter.
    pub fn pocket_python(&self) -> String {
        if !self.tts.pocket_python.trim().is_empty() {
            return self
                .resolve_path(self.tts.pocket_python.trim())
                .to_string_lossy()
                .to_string();
        }
        let candidate = default_runtime_dir()
            .join("voice-venv-v05")
            .join("Scripts")
            .join("python.exe");
        if candidate.is_file() {
            return candidate.to_string_lossy().to_string();
        }
        self.tts_python()
    }

    pub fn pocket_script(&self) -> PathBuf {
        if self.tts.pocket_script.trim().is_empty() {
            self.resolve_path("../sidecars/pocket_tts_worker.py")
        } else {
            self.resolve_path(self.tts.pocket_script.trim())
        }
    }

    pub fn speech_dictionary_path(&self) -> PathBuf {
        if self.tts.dictionary_path.trim().is_empty() {
            self.resolve_path("../config/speech-dictionary.json")
        } else {
            self.resolve_path(self.tts.dictionary_path.trim())
        }
    }

    /// V05 models live next to the V01 model root: <models>/v05/...
    pub fn v05_models_dir(&self) -> PathBuf {
        let root = self.models_root();
        let parent = root.parent().map(|p| p.to_path_buf()).unwrap_or_else(|| root.clone());
        parent.join("v05")
    }

    /// V05B-HF04: Kokoro sidecar interpreter (empty = V05 venv / Pocket venv).
    pub fn kokoro_python(&self) -> String {
        if !self.tts.kokoro_python.trim().is_empty() {
            return self
                .resolve_path(self.tts.kokoro_python.trim())
                .to_string_lossy()
                .to_string();
        }
        self.pocket_python()
    }

    pub fn kokoro_script(&self) -> PathBuf {
        if self.tts.kokoro_script.trim().is_empty() {
            self.resolve_path("../sidecars/kokoro_tts_worker.py")
        } else {
            self.resolve_path(self.tts.kokoro_script.trim())
        }
    }

    pub fn kokoro_model_dir(&self) -> PathBuf {
        if !self.tts.kokoro_model_dir.trim().is_empty() {
            return self.resolve_path(self.tts.kokoro_model_dir.trim());
        }
        self.v05_models_dir().join("kokoro-victoria")
    }

    /// V06B: audio.cpp TTS sidecar script (default sidecars/audio_cpp_worker.py).
    pub fn audio_cpp_script(&self) -> PathBuf {
        if self.tts.audio_cpp_script.trim().is_empty() {
            self.resolve_path("../sidecars/audio_cpp_worker.py")
        } else {
            self.resolve_path(self.tts.audio_cpp_script.trim())
        }
    }

    /// Repository root containing v06a_hf02/audio_runtime (for PYTHONPATH).
    pub fn audio_cpp_repo_root(&self) -> PathBuf {
        self.audio_cpp_script()
            .parent()
            .and_then(|p| p.parent())
            .and_then(|p| p.parent())
            .map(|p| p.to_path_buf())
            .unwrap_or_else(|| PathBuf::from("."))
    }
}

fn default_audio_cpp_script() -> String {
    "../sidecars/audio_cpp_worker.py".to_string()
}

pub fn expand_tilde(value: &str) -> PathBuf {
    if value == "~" {
        return home_dir();
    }
    for prefix in ["~/", "~\\"] {
        if let Some(rest) = value.strip_prefix(prefix) {
            return home_dir().join(rest);
        }
    }
    PathBuf::from(value)
}

pub fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

pub fn default_models_dir() -> PathBuf {
    home_dir().join(".ferrum").join("models").join("v01")
}

/// Root that replaces the user profile in automated runs, so tests never read or
/// write it. A cargo test binary is recognised by the `-<16 hex>` suffix of its
/// file name (no environment needed, debug and release, any target layout);
/// the product binary never has one. Other harnesses set the variable.
pub fn test_profile_root() -> Option<PathBuf> {
    if let Some(root) = std::env::var_os("FERRUM_TEST_PROFILE_ROOT").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(root));
    }
    let exe = std::env::current_exe().ok()?;
    let (_, hash) = exe.file_stem()?.to_str()?.rsplit_once('-')?;
    (hash.len() == 16 && hash.bytes().all(|b| b.is_ascii_hexdigit()))
        .then(|| std::env::temp_dir().join(format!("ferrum-test-profile-{}", std::process::id())))
}

pub fn default_runtime_dir() -> PathBuf {
    match std::env::var("FERRUM_RUNTIME_DIR") {
        Ok(v) if !v.trim().is_empty() => expand_tilde(v.trim()),
        _ => match test_profile_root() {
            Some(root) => root.join("ferrum"),
            None => home_dir().join(".ferrum"),
        },
    }
}
