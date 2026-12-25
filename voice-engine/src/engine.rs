use crate::audio::{frame_ranges, AudioAnalysis, AudioAnalyzer, TARGET_SAMPLE_RATE};
use crate::audio_io::{
    build_platform_input, build_platform_output, list_audio_devices, AudioSink, InputControl, OutputInfo,
    PlaybackOutcome,
};
use crate::diag;
use crate::config::EngineConfig;
use crate::live_diag::{FrameDiag, LiveDiagnostics};
use crate::echo::{EchoFrame, EchoRuntime};
use crate::error::{VoiceError, VoiceResult};
use crate::providers::{
    BrainChunk, BrainMessage, BrainRequest, ProviderInfo, SharedBrain, SharedStt, SharedTts, SttResult, TtsAudio,
    TtsRequest, TtsRuntime, TtsStreamItem,
};
use crate::pronunciation;
use crate::speech_intel::PronDictionary;
use crate::settings::{PersistedSettings, SettingsPatch, SettingsView};
use crate::calibration::acoustic::{self as calib_acoustic, AcousticRun};
use crate::calibration::runtime::{load_fixture_wav, sanitize_device_hint};
use crate::calibration::{
    now_utc_ms, DeadlineEvent, Phase as CalibPhase, ProposalInput, ResetScope, StepCommand,
};
use crate::calibration::{
    ActiveSource, ApplyTarget, CalibrationRuntime, CalibrationStatus, CurrentValues, StatusContext,
};
use crate::vad::{EnergyVad, VadBaseline, VadEvent};
use crate::voice_id::{VoiceIdService, VoiceIdStatus};
use crate::voice_profiles;
use crate::wake::{
    clarification_for, is_conversation_end, is_stop_phrase_with_standard, match_wake_phrase,
};
use crate::wake_worker::{WakeScore, WakeWorker, WakeWorkerOptions};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::{broadcast, mpsc, oneshot, Mutex as AsyncMutex};
use tokio_util::sync::CancellationToken;

pub const VOICE_PROTO: &str = "ferrum.voice.v1";
pub const VOICE_VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VoiceState {
    Idle,
    Listening,
    Thinking,
    Speaking,
    FollowUp,
    Interrupted,
    Muted,
    Offline,
    Gaming,
}

impl VoiceState {
    pub fn as_str(&self) -> &'static str {
        match self {
            VoiceState::Idle => "idle",
            VoiceState::Listening => "listening",
            VoiceState::Thinking => "thinking",
            VoiceState::Speaking => "speaking",
            VoiceState::FollowUp => "follow_up",
            VoiceState::Interrupted => "interrupted",
            VoiceState::Muted => "muted",
            VoiceState::Offline => "offline",
            VoiceState::Gaming => "gaming",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VoiceMode {
    Normal,
    Gaming,
    Offline,
}

impl VoiceMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            VoiceMode::Normal => "normal",
            VoiceMode::Gaming => "gaming",
            VoiceMode::Offline => "offline",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_lowercase().as_str() {
            "normal" | "active" => Some(VoiceMode::Normal),
            "gaming" => Some(VoiceMode::Gaming),
            "offline" => Some(VoiceMode::Offline),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TurnMetrics {
    pub turn_id: String,
    pub mode: String,
    pub speech_ms: f64,
    pub stt_ms: Option<f64>,
    pub stt_audio_ms: Option<f64>,
    pub brain_first_delta_ms: Option<f64>,
    pub brain_total_ms: Option<f64>,
    pub tts_first_segment_ms: Option<f64>,
    pub tts_total_ms: Option<f64>,
    pub tts_segments: u32,
    pub tts_audio_ms: f64,
    pub playback_ms: f64,
    pub audio_frames: u32,
    /// Time from end of speech (finalize) to start of first audio playback.
    pub ttfa_ms: Option<f64>,
    /// V05B: finalize -> first speakable text chunk ready for TTS.
    #[serde(default)]
    pub first_text_chunk_ms: Option<f64>,
    /// V05B: text normalization duration for the first synthesised chunk.
    #[serde(default)]
    pub normalization_ms: Option<f64>,
    /// V05B: TTS request -> first audio frame (measured by the TTS provider).
    #[serde(default)]
    pub tts_first_frame_ms: Option<f64>,
    /// V05B: finalize -> first audio frame handed to the audio sink.
    #[serde(default)]
    pub first_audio_handover_ms: Option<f64>,
    /// V05B: estimated audible start (handover + output-queue estimate, NOT acoustically measured).
    #[serde(default)]
    pub audible_start_estimated_ms: Option<f64>,
    /// V05B: how the audible start was obtained, e.g. "approximated_output_queue".
    #[serde(default)]
    pub audible_measurement: String,
    pub total_ms: Option<f64>,
    pub interrupted: bool,
    pub stt_mock: bool,
    pub tts_mock: bool,
    pub brain_mock: bool,
    pub stt_provider: Option<String>,
    pub tts_provider: Option<String>,
    pub brain_provider: Option<String>,
    pub transcript_chars: usize,
    pub response_chars: usize,
    /// V06B-HF01: speaker verification latency (ms), measured around sidecar call.
    #[serde(default)]
    pub voice_id_ms: Option<f64>,
    pub error: Option<String>,
    pub outcome: String,
}

impl TurnMetrics {
    pub fn new(turn_id: &str, mode: VoiceMode, stt: &ProviderInfo, tts: &ProviderInfo, brain: &ProviderInfo) -> Self {
        Self {
            turn_id: turn_id.to_string(),
            mode: mode.as_str().to_string(),
            speech_ms: 0.0,
            stt_ms: None,
            stt_audio_ms: None,
            brain_first_delta_ms: None,
            brain_total_ms: None,
            tts_first_segment_ms: None,
            tts_total_ms: None,
            tts_segments: 0,
            tts_audio_ms: 0.0,
            playback_ms: 0.0,
            audio_frames: 0,
            ttfa_ms: None,
            first_text_chunk_ms: None,
            normalization_ms: None,
            tts_first_frame_ms: None,
            first_audio_handover_ms: None,
            audible_start_estimated_ms: None,
            audible_measurement: "not_measured".to_string(),
            total_ms: None,
            interrupted: false,
            stt_mock: stt.mock,
            tts_mock: tts.mock,
            brain_mock: brain.mock,
            stt_provider: Some(stt.provider.clone()),
            tts_provider: Some(tts.provider.clone()),
            brain_provider: Some(brain.provider.clone()),
            transcript_chars: 0,
            response_chars: 0,
            voice_id_ms: None,
            error: None,
            outcome: "running".to_string(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AudioFrameData {
    /// "microphone", "wav-file", "tts-output", "synthetic", "none"
    pub source: String,
    /// True only for live audio (real microphone or real speaker output).
    pub live: bool,
    pub mock: bool,
    pub provider: String,
    pub level: f32,
    pub rms_dbfs: f32,
    pub peak: f32,
    pub bass: f32,
    pub mid: f32,
    pub treble: f32,
    pub bands: Vec<f32>,
    pub speech: bool,
    pub vad_probability: f32,
    pub turn_id: Option<String>,
}

impl AudioFrameData {
    fn from_analysis(
        analysis: AudioAnalysis,
        source: &str,
        live: bool,
        mock: bool,
        provider: &str,
        speech: bool,
        vad_probability: f32,
        turn_id: Option<String>,
    ) -> Self {
        Self {
            source: source.to_string(),
            live,
            mock,
            provider: provider.to_string(),
            level: analysis.level,
            rms_dbfs: analysis.rms_dbfs,
            peak: analysis.peak,
            bass: analysis.bass,
            mid: analysis.mid,
            treble: analysis.treble,
            bands: analysis.bands,
            speech,
            vad_probability,
            turn_id,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VadInfo {
    pub provider: String,
    pub threshold_db: f32,
    pub noise_margin_db: f32,
    pub speech_start_ms: u32,
    pub speech_end_ms: u32,
    pub max_speech_ms: u32,
    pub barge_in_min_ms: u32,
    /// V06C-EARLY: HF04 barge-in protection values (documented in contract 1.2.0).
    #[serde(default)]
    pub barge_gap_ms: u32,
    #[serde(default)]
    pub barge_window_ms: u32,
    #[serde(default)]
    pub barge_endpoint_ms: u32,
    pub note: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WakeInfo {
    /// Configured engine: "hybrid" | "openwakeword" | "stt".
    pub engine: String,
    /// Actually active path: "openwakeword+stt" | "openwakeword" | "stt".
    pub active: String,
    pub available: bool,
    pub model: Option<String>,
    pub threshold: f32,
    pub sensitivity: f32,
    pub detail: String,
    /// V06B-HF01: controlled auto-restarts of the wake worker.
    #[serde(default)]
    pub restarts: u64,
    #[serde(default)]
    pub last_restart_ms: Option<u64>,
    #[serde(default)]
    pub recovery_pending: bool,
}

/// V05B-HF02: extended echo status lives in `crate::echo::EchoInfo`.
pub use crate::echo::EchoInfo;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EngineStatus {
    pub proto: String,
    pub version: String,
    pub state: VoiceState,
    pub mode: VoiceMode,
    pub detail: String,
    pub listen_mode: String,
    pub turn_id: Option<String>,
    /// Resource lifecycle of the TTS, independent of the conversation state.
    pub tts_busy: bool,
    pub playback_active: bool,
    pub capturing: bool,
    pub ptt_down: bool,
    pub hands_free: bool,
    pub wake_word: bool,
    pub muted: bool,
    pub barge_in: bool,
    pub followup_ms: u64,
    pub followup_remaining_ms: Option<u64>,
    pub volume: f32,
    pub tts_speed: f32,
    pub wake: WakeInfo,
    pub voice_id: VoiceIdStatus,
    pub echo: EchoInfo,
    pub settings: SettingsView,
    pub stt: ProviderInfo,
    pub tts: ProviderInfo,
    pub brain: ProviderInfo,
    pub vad: VadInfo,
    pub input: crate::audio_io::InputInfo,
    pub output: OutputInfo,
    pub audio: Option<AudioFrameData>,
    pub last_metrics: Option<TurnMetrics>,
    pub recent_metrics: Vec<TurnMetrics>,
    /// V04D routing/performance diagnostics of the TTS router.
    pub performance: Option<Value>,
    /// V04C total turns handled since start (conversation stability).
    pub turn_count: u64,
    pub updated_ms: u64,
    pub seq: u64,
    /// V05B-HF01: true only when all critical components are actually healthy.
    #[serde(default)]
    pub healthy: bool,
    /// V05B-HF01: live component diagnostics (worker alive, restarts, exit code, devices).
    #[serde(default)]
    pub components: Value,
    /// V05B-HF01: path of the rotating diagnostic log.
    #[serde(default)]
    pub diag_log_path: Option<String>,
    /// V06C-EARLY: Interactive Voice Calibration Center + acoustic test status.
    #[serde(default)]
    pub calibration: CalibrationStatus,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VoiceEvent {
    pub proto: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub seq: u64,
    pub ts_ms: u64,
    pub data: Value,
}

#[derive(Debug)]
pub enum EngineCommand {
    PttStart,
    PttStop,
    Interrupt,
    SetMode(VoiceMode),
    SetHandsFree(bool),
    SetWakeWord(bool),
    SetMuted(bool),
    EnrollVoiceId { duration_ms: u32 },
    EnrollVoiceIdConsent { duration_ms: u32, consent: bool },
    DeleteVoiceId,
    UpdateSettings(SettingsPatch),
    /// V05B-HF04: reset voice, speed, pause and pronunciation dictionary.
    ResetVoiceSettings,
    /// V05B: injected text turn (HTTP /v1/voice/ask, no microphone/STT).
    AskText { text: String },
    /// Free the TTS models' VRAM for the language model. Replies `None` while speech is active.
    ReleaseTts { reply: oneshot::Sender<Option<bool>> },
    /// V05B-HF01: compute fresh component health and return the status.
    RefreshStatus(Arc<std::sync::Mutex<Option<oneshot::Sender<EngineStatus>>>>),
    /// V06C-EARLY: calibration + LLM-independent acoustic test commands.
    CalibrationStart {
        consent: bool,
        save_opt_in: bool,
        use_standard_phrases: Option<bool>,
        reply: oneshot::Sender<VoiceResult<Value>>,
    },
    CalibrationStep {
        action: String,
        reply: oneshot::Sender<VoiceResult<Value>>,
    },
    CalibrationApply {
        target: String,
        adopt_steps: Option<Vec<String>>,
        reply: oneshot::Sender<VoiceResult<Value>>,
    },
    CalibrationDeleteSession {
        reply: oneshot::Sender<VoiceResult<Value>>,
    },
    CalibrationDeleteProfile {
        confirm: bool,
        reply: oneshot::Sender<VoiceResult<Value>>,
    },
    CalibrationReset {
        scope: String,
        confirm: bool,
        reply: oneshot::Sender<VoiceResult<Value>>,
    },
    AcousticStart {
        preset: String,
        source: String,
        reply: oneshot::Sender<VoiceResult<Value>>,
    },
    AcousticAbort {
        reply: oneshot::Sender<VoiceResult<Value>>,
    },
    Shutdown,
}

pub struct EngineDeps {
    pub stt: SharedStt,
    pub tts: SharedTts,
    pub brain: SharedBrain,
    pub sink: Arc<dyn AudioSink>,
    pub input: Arc<dyn InputControl>,
    /// Optional openWakeWord sidecar (V03).
    pub wake: Option<Arc<WakeWorker>>,
    /// Optional voice-ID service (V03 prototype).
    pub voice_id: Option<Arc<VoiceIdService>>,
}

/// CA07-D2: per-process discriminator inside the turn-ID instance prefix.
static TURN_INSTANCE_SEQ: AtomicU64 = AtomicU64::new(0);

struct ConversationTurn {
    at: Instant,
    user: String,
    assistant: String,
}

/// CA07-D2: per-turn playback event state. Guarantees at most one `started`
/// and one terminal `voice.playback` event per turn ID.
#[derive(Default)]
struct PlaybackEventState {
    turn_id: Option<String>,
    active: bool,
    started: bool,
    terminal: bool,
    /// CA07-D6-HF01: the producer finished playback before the async signal
    /// task processed `Started`. The deferred `ended` event is published right
    /// after `started`, so a delayed `Started` never loses the terminal event.
    ended_pending: bool,
}

impl PlaybackEventState {
    fn begin_turn(&mut self, turn_id: &str) {
        *self = PlaybackEventState {
            turn_id: Some(turn_id.to_string()),
            ..PlaybackEventState::default()
        };
    }

    fn arm(&mut self, turn_id: &str) -> bool {
        if self.turn_id.as_deref() == Some(turn_id) && !self.terminal {
            self.active = true;
            true
        } else {
            false
        }
    }

    /// Returns `(emit_started, emit_ended)`. A late `Started` after a terminal
    /// state is ignored and never reactivates the turn. A deferred `ended`
    /// claims the single terminal slot when it is published.
    fn on_started(&mut self, turn_id: &str) -> (bool, bool) {
        if self.turn_id.as_deref() == Some(turn_id)
            && self.active
            && !self.started
            && !self.terminal
        {
            self.started = true;
            let emit_ended = std::mem::take(&mut self.ended_pending);
            if emit_ended {
                self.terminal = true;
            }
            (true, emit_ended)
        } else {
            (false, false)
        }
    }

    /// Returns whether the terminal event must be emitted. `ended` before the
    /// async `Started` processing is deferred instead of dropped. Cancel and
    /// error claim the terminal slot immediately and clear a deferred `ended`.
    fn on_terminal(&mut self, turn_id: &str, phase: &str) -> bool {
        if self.turn_id.as_deref() == Some(turn_id) && self.active && !self.terminal {
            if phase == "ended" {
                if self.started {
                    self.terminal = true;
                    true
                } else {
                    self.ended_pending = true;
                    false
                }
            } else {
                self.terminal = true;
                self.ended_pending = false;
                true
            }
        } else {
            false
        }
    }
}

struct Shared {
    events: broadcast::Sender<VoiceEvent>,
    seq: AtomicU64,
    status: RwLock<EngineStatus>,
    /// Current TTS output level in dBFS (for the echo guard while speaking).
    playback_dbfs_bits: AtomicU64,
    /// Epoch milliseconds until which the echo tail guard ignores mic/wake input.
    post_speech_guard_until_ms: AtomicU64,
    /// V06B-HF01: recent completed dialogue turns for follow-up context.
    conversation: std::sync::Mutex<Vec<ConversationTurn>>,
    /// V06B-HF02: answer text of the active turn, committed to history on
    /// completion or barge-in cancellation (before TTS playback ends).
    pending_turn: std::sync::Mutex<Option<(String, String)>>,
    /// V06B-HF02: opt-in bounded live diagnostics (JSONL + optional PCM).
    diag: Arc<LiveDiagnostics>,
    /// CA07-D2: playback event state for the active turn.
    playback: std::sync::Mutex<PlaybackEventState>,
    /// CA07-D4B: serializes broadcast emission and subscription boundary
    /// capture so snapshot.seq is an exact broadcast boundary.
    events_lock: std::sync::Mutex<()>,
}

impl Shared {
    fn emit(&self, kind: &str, data: Value) -> VoiceEvent {
        let _guard = self.events_lock.lock().unwrap_or_else(|e| e.into_inner());
        self.emit_locked(kind, data)
    }

    /// CA07-D4B: emit while the caller already holds `events_lock`, so status
    /// changes for this event are published atomically with its broadcast seq.
    fn emit_locked(&self, kind: &str, data: Value) -> VoiceEvent {
        let seq = self.seq.fetch_add(1, Ordering::SeqCst) + 1;
        let event = VoiceEvent {
            proto: VOICE_PROTO.to_string(),
            kind: kind.to_string(),
            seq,
            ts_ms: now_ms(),
            data,
        };
        let _ = self.events.send(event.clone());
        // CA07-D4B: status.seq follows every broadcast event, not only
        // voice.state, so voice.snapshot carries the real broadcast seq.
        self.update_status(|s| s.seq = seq);
        event
    }

    /// CA07-D4B: subscribe and capture the exact broadcast boundary together
    /// with the serialized status snapshot under the same lock used by `emit`.
    /// The snapshot state includes every event with seq <= snapshot.seq and no
    /// state published by a later event.
    fn subscribe_with_snapshot(&self) -> (broadcast::Receiver<VoiceEvent>, EngineStatus) {
        let _guard = self.events_lock.lock().unwrap_or_else(|e| e.into_inner());
        let rx = self.events.subscribe();
        let snapshot = self.status.read().unwrap_or_else(|e| e.into_inner()).clone();
        (rx, snapshot)
    }

    fn update_status<F: FnOnce(&mut EngineStatus)>(&self, f: F) {
        if let Ok(mut status) = self.status.write() {
            f(&mut status);
        }
    }

    fn set_audio(&self, audio: AudioFrameData) {
        self.update_status(|s| {
            s.audio = Some(audio);
        });
    }

    fn set_playback_dbfs(&self, dbfs: f32) {
        self.playback_dbfs_bits.store((dbfs as f32).to_bits() as u64, Ordering::Relaxed);
    }

    fn playback_dbfs(&self) -> f32 {
        f32::from_bits(self.playback_dbfs_bits.load(Ordering::Relaxed) as u32)
    }

    /// CA07-D2: reset playback tracking for a new turn ID.
    fn begin_playback_turn(&self, turn_id: &str) {
        if let Ok(mut st) = self.playback.lock() {
            st.begin_turn(turn_id);
        }
    }

    /// CA07-D2: mark that the turn handed audio to the sink (playback attempted).
    fn playback_armed(&self, turn_id: &str) {
        if let Ok(mut st) = self.playback.lock() {
            st.arm(turn_id);
        }
    }

    fn playback_started(&self, turn_id: &str) {
        let (emit_started, emit_ended) = if let Ok(mut st) = self.playback.lock() {
            st.on_started(turn_id)
        } else {
            (false, false)
        };
        if emit_started {
            self.emit(
                "voice.playback",
                json!({ "phase": "started", "turnId": turn_id }),
            );
        }
        // CA07-D6-HF01: if the producer already finished playback before this
        // `Started` was processed, publish the deferred `ended` right after
        // `started` in the same turn (terminal state is already claimed).
        if emit_ended {
            self.emit(
                "voice.playback",
                json!({ "phase": "ended", "turnId": turn_id }),
            );
        }
    }

    fn playback_terminal(&self, turn_id: &str, phase: &str, code: Option<&str>) {
        let emit = if let Ok(mut st) = self.playback.lock() {
            st.on_terminal(turn_id, phase)
        } else {
            false
        };
        if emit {
            let mut data = json!({ "phase": phase, "turnId": turn_id });
            if phase == "error" {
                let short: String = code.unwrap_or("playback_error").chars().take(64).collect();
                data["code"] = json!(short);
            }
            self.emit("voice.playback", data);
        }
    }

    fn playback_ended(&self, turn_id: &str) {
        self.playback_terminal(turn_id, "ended", None);
    }

    fn playback_cancelled(&self, turn_id: &str) {
        self.playback_terminal(turn_id, "cancelled", None);
    }

    fn playback_error(&self, turn_id: &str, code: &str) {
        self.playback_terminal(turn_id, "error", Some(code));
    }

    fn arm_post_speech_guard(&self, ms: u64) {
        if ms > 0 {
            self.post_speech_guard_until_ms.store(now_ms().saturating_add(ms), Ordering::Relaxed);
        }
    }

    fn post_speech_guard_active(&self) -> bool {
        now_ms() < self.post_speech_guard_until_ms.load(Ordering::Relaxed)
    }

    /// V06B-HF04: a barge-in cancels the running output; a guard armed for the
    /// cancelled output's tail must not swallow the interrupting command.
    fn disarm_post_speech_guard(&self) {
        self.post_speech_guard_until_ms.store(0, Ordering::Relaxed);
    }

    /// V06B-HF01: bounded dialogue history (last 6 turns, 180 s TTL).
    fn brain_history(&self) -> Vec<BrainMessage> {
        let now = Instant::now();
        let Ok(guard) = self.conversation.lock() else {
            return Vec::new();
        };
        let mut turns: Vec<&ConversationTurn> = guard
            .iter()
            .filter(|t| now.duration_since(t.at) <= Duration::from_secs(180))
            .collect();
        let start = turns.len().saturating_sub(6);
        turns = turns[start..].to_vec();
        let mut out = Vec::with_capacity(turns.len() * 2);
        for turn in turns {
            let user: String = turn.user.chars().take(600).collect();
            let assistant: String = turn.assistant.chars().take(900).collect();
            if !user.trim().is_empty() && !assistant.trim().is_empty() {
                out.push(BrainMessage { role: "user".to_string(), content: user });
                out.push(BrainMessage { role: "assistant".to_string(), content: assistant });
            }
        }
        out
    }

    fn record_conversation_turn(&self, user: &str, assistant: &str) {
        if user.trim().is_empty() || assistant.trim().is_empty() {
            return;
        }
        if let Ok(mut guard) = self.conversation.lock() {
            guard.push(ConversationTurn {
                at: Instant::now(),
                user: user.trim().to_string(),
                assistant: assistant.trim().to_string(),
            });
            while guard.len() > 8 {
                guard.remove(0);
            }
        }
    }

    fn clear_conversation(&self) {
        if let Ok(mut guard) = self.conversation.lock() {
            guard.clear();
        }
    }

    /// V06B-HF02: track the active turn's user text and streamed answer so a
    /// barge-in can commit the already generated answer to conversation history.
    fn begin_pending_turn(&self, user: &str) {
        let user = user.trim();
        if user.is_empty() {
            return;
        }
        if let Ok(mut guard) = self.pending_turn.lock() {
            *guard = Some((user.to_string(), String::new()));
        }
    }

    fn append_pending_answer(&self, text: &str) {
        if text.is_empty() {
            return;
        }
        if let Ok(mut guard) = self.pending_turn.lock() {
            if let Some((_, assistant)) = guard.as_mut() {
                assistant.push_str(text);
            }
        }
    }

    fn commit_pending_turn(&self) {
        let pending = match self.pending_turn.lock() {
            Ok(mut guard) => guard.take(),
            Err(_) => None,
        };
        if let Some((user, assistant)) = pending {
            self.record_conversation_turn(&user, &assistant);
        }
    }
}

#[derive(Clone)]
pub struct EngineHandle {
    cmd_tx: mpsc::Sender<EngineCommand>,
    audio_tx: mpsc::Sender<Vec<f32>>,
    shared: Arc<Shared>,
    shutdown: Arc<AsyncMutex<Option<tokio::sync::oneshot::Receiver<()>>>>,
    preview_tts: SharedTts,
}

impl EngineHandle {
    pub async fn send(&self, cmd: EngineCommand) -> VoiceResult<()> {
        self.cmd_tx
            .send(cmd)
            .await
            .map_err(|_| VoiceError::retryable("engine_stopped", "Voice-Engine laeuft nicht mehr"))
    }

    pub async fn ptt(&self, pressed: bool) -> VoiceResult<()> {
        self.send(if pressed { EngineCommand::PttStart } else { EngineCommand::PttStop }).await
    }

    /// V06B: short voice preview for a profile, restoring the active runtime.
    pub async fn preview_tts(
        &self,
        text: &str,
        voice_profile: &str,
        performance_profile: &str,
    ) -> VoiceResult<crate::providers::TtsAudio> {
        self.preview_tts
            .synthesize_preview(text, voice_profile, performance_profile)
            .await
    }

    pub async fn release_tts(&self) -> VoiceResult<Option<bool>> {
        let (reply, answer) = oneshot::channel();
        self.send(EngineCommand::ReleaseTts { reply }).await?;
        answer
            .await
            .map_err(|_| VoiceError::retryable("engine_stopped", "Voice-Engine laeuft nicht mehr"))
    }

    pub async fn interrupt(&self) -> VoiceResult<()> {
        self.send(EngineCommand::Interrupt).await
    }

    pub async fn set_mode(&self, mode: VoiceMode) -> VoiceResult<()> {
        self.send(EngineCommand::SetMode(mode)).await
    }

    /// V05B: injected text turn (documented as API text input, not microphone).
    pub async fn ask_text(&self, text: impl Into<String>) -> VoiceResult<()> {
        self.send(EngineCommand::AskText { text: text.into() }).await
    }

    pub async fn set_hands_free(&self, enabled: bool) -> VoiceResult<()> {
        self.send(EngineCommand::SetHandsFree(enabled)).await
    }

    pub async fn set_wake_word(&self, enabled: bool) -> VoiceResult<()> {
        self.send(EngineCommand::SetWakeWord(enabled)).await
    }

    pub async fn set_muted(&self, muted: bool) -> VoiceResult<()> {
        self.send(EngineCommand::SetMuted(muted)).await
    }

    pub async fn enroll_voice_id(&self, duration_ms: u32) -> VoiceResult<()> {
        self.send(EngineCommand::EnrollVoiceId { duration_ms }).await
    }

    /// V04C: API path that requires an explicit consent flag from the caller.
    pub async fn enroll_voice_id_consent(&self, duration_ms: u32, consent: bool) -> VoiceResult<()> {
        self.send(EngineCommand::EnrollVoiceIdConsent { duration_ms, consent }).await
    }

    pub async fn delete_voice_id(&self) -> VoiceResult<()> {
        self.send(EngineCommand::DeleteVoiceId).await
    }

    pub async fn update_settings(&self, patch: SettingsPatch) -> VoiceResult<()> {
        self.send(EngineCommand::UpdateSettings(patch)).await
    }

    pub async fn reset_voice_settings(&self) -> VoiceResult<()> {
        self.send(EngineCommand::ResetVoiceSettings).await
    }

    async fn calibration_request(&self, cmd: EngineCommand) -> VoiceResult<Value> {
        let (tx, rx) = oneshot::channel();
        let cmd = match cmd {
            EngineCommand::CalibrationStart { consent, save_opt_in, use_standard_phrases, .. } => {
                EngineCommand::CalibrationStart { consent, save_opt_in, use_standard_phrases, reply: tx }
            }
            EngineCommand::CalibrationStep { action, .. } => EngineCommand::CalibrationStep { action, reply: tx },
            EngineCommand::CalibrationApply { target, adopt_steps, .. } => {
                EngineCommand::CalibrationApply { target, adopt_steps, reply: tx }
            }
            EngineCommand::CalibrationDeleteSession { .. } => EngineCommand::CalibrationDeleteSession { reply: tx },
            EngineCommand::CalibrationDeleteProfile { confirm, .. } => {
                EngineCommand::CalibrationDeleteProfile { confirm, reply: tx }
            }
            EngineCommand::CalibrationReset { scope, confirm, .. } => {
                EngineCommand::CalibrationReset { scope, confirm, reply: tx }
            }
            EngineCommand::AcousticStart { preset, source, .. } => {
                EngineCommand::AcousticStart { preset, source, reply: tx }
            }
            EngineCommand::AcousticAbort { .. } => EngineCommand::AcousticAbort { reply: tx },
            _ => return Err(VoiceError::new("calib_internal", "unerwarteter Kalibrierbefehl")),
        };
        self.cmd_tx
            .send(cmd)
            .await
            .map_err(|_| VoiceError::retryable("engine_stopped", "Voice-Engine laeuft nicht mehr"))?;
        match tokio::time::timeout(Duration::from_secs(30), rx).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(VoiceError::retryable("engine_stopped", "Voice-Engine hat nicht geantwortet")),
            Err(_) => Err(VoiceError::retryable("calib_timeout", "Kalibrierbefehl hat zu lange gedauert")),
        }
    }

    /// V06C-EARLY: current calibration status from the shared snapshot.
    pub fn calibration_snapshot(&self) -> CalibrationStatus {
        self.status().calibration
    }

    pub async fn calibration_start(
        &self,
        consent: bool,
        save_opt_in: bool,
        use_standard_phrases: Option<bool>,
    ) -> VoiceResult<Value> {
        self.calibration_request(EngineCommand::CalibrationStart {
            consent,
            save_opt_in,
            use_standard_phrases,
            reply: oneshot::channel().0,
        })
        .await
    }

    pub async fn calibration_step(&self, action: &str) -> VoiceResult<Value> {
        self.calibration_request(EngineCommand::CalibrationStep {
            action: action.to_string(),
            reply: oneshot::channel().0,
        })
        .await
    }

    pub async fn calibration_apply(&self, target: &str) -> VoiceResult<Value> {
        self.calibration_apply_selected(target, None).await
    }

    pub async fn calibration_apply_selected(
        &self,
        target: &str,
        adopt_steps: Option<Vec<String>>,
    ) -> VoiceResult<Value> {
        self.calibration_request(EngineCommand::CalibrationApply {
            target: target.to_string(),
            adopt_steps,
            reply: oneshot::channel().0,
        })
        .await
    }

    pub async fn calibration_delete_session(&self) -> VoiceResult<Value> {
        self.calibration_request(EngineCommand::CalibrationDeleteSession { reply: oneshot::channel().0 })
            .await
    }

    pub async fn calibration_delete_profile(&self, confirm: bool) -> VoiceResult<Value> {
        self.calibration_request(EngineCommand::CalibrationDeleteProfile { confirm, reply: oneshot::channel().0 })
            .await
    }

    pub async fn calibration_reset(&self, scope: &str, confirm: bool) -> VoiceResult<Value> {
        self.calibration_request(EngineCommand::CalibrationReset {
            scope: scope.to_string(),
            confirm,
            reply: oneshot::channel().0,
        })
        .await
    }

    pub async fn acoustic_start(&self, preset: &str, source: &str) -> VoiceResult<Value> {
        self.calibration_request(EngineCommand::AcousticStart {
            preset: preset.to_string(),
            source: source.to_string(),
            reply: oneshot::channel().0,
        })
        .await
    }

    pub async fn acoustic_abort(&self) -> VoiceResult<Value> {
        self.calibration_request(EngineCommand::AcousticAbort { reply: oneshot::channel().0 }).await
    }

    pub fn audio_tx(&self) -> mpsc::Sender<Vec<f32>> {
        self.audio_tx.clone()
    }

    pub fn subscribe(&self) -> broadcast::Receiver<VoiceEvent> {
        self.shared.events.subscribe()
    }

    /// CA07-D4B: subscribe plus the serialized status snapshot captured at the
    /// exact broadcast boundary. The voice.snapshot uses this state and seq.
    pub fn subscribe_with_snapshot(&self) -> (broadcast::Receiver<VoiceEvent>, EngineStatus) {
        self.shared.subscribe_with_snapshot()
    }

    pub fn status(&self) -> EngineStatus {
        self.shared.status.read().unwrap().clone()
    }

    /// V06B-HF02: opt-in live acoustic diagnostics handle.
    pub fn live_diagnostics(&self) -> Arc<LiveDiagnostics> {
        self.shared.diag.clone()
    }

    /// V05B-HF01: recompute component health synchronously in the engine task
    /// (never serves a stale healthy cache while a worker is dead).
    pub async fn refresh_status(&self) -> EngineStatus {
        let (tx, rx) = oneshot::channel();
        let slot = Arc::new(std::sync::Mutex::new(Some(tx)));
        if self.cmd_tx.send(EngineCommand::RefreshStatus(slot)).await.is_err() {
            return self.status();
        }
        match tokio::time::timeout(Duration::from_millis(1500), rx).await {
            Ok(Ok(status)) => status,
            _ => self.status(),
        }
    }

    pub async fn wait_for_state(&self, target: VoiceState, timeout: Duration) -> bool {
        if self.status().state == target {
            return true;
        }
        let mut rx = self.subscribe();
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return self.status().state == target;
            }
            match tokio::time::timeout(remaining, rx.recv()).await {
                Ok(Ok(ev)) => {
                    if ev.kind == "voice.state" && ev.data.get("state").and_then(|v| v.as_str()) == Some(target.as_str()) {
                        return true;
                    }
                }
                Ok(Err(broadcast::error::RecvError::Lagged(_))) => {
                    if self.status().state == target {
                        return true;
                    }
                }
                Ok(Err(broadcast::error::RecvError::Closed)) => return self.status().state == target,
                Err(_) => return self.status().state == target,
            }
        }
    }

    pub async fn shutdown(&self) {
        let _ = self.cmd_tx.send(EngineCommand::Shutdown).await;
        let mut guard = self.shutdown.lock().await;
        if let Some(rx) = guard.take() {
            let _ = tokio::time::timeout(Duration::from_secs(2), rx).await;
        }
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn round3(v: f64) -> f64 {
    (v * 1000.0).round() / 1000.0
}

fn elapsed_ms(since: Instant) -> f64 {
    since.elapsed().as_secs_f64() * 1000.0
}

/// V06B-HF04: capture RMS and peak level in dBFS for diagnostics and for the
/// empty-long-transcript noise-floor learning path.
fn pcm_levels_dbfs(pcm: &[f32]) -> (f32, f32) {
    if pcm.is_empty() {
        return (-100.0, -100.0);
    }
    let sum_sq: f64 = pcm.iter().map(|s| (*s as f64) * (*s as f64)).sum();
    let rms = (sum_sq / pcm.len() as f64).sqrt() as f32;
    let rms_dbfs = if rms > 1e-6 { 20.0 * rms.log10() } else { -100.0 };
    let peak = pcm.iter().fold(0.0_f32, |acc, s| acc.max(s.abs()));
    let peak_dbfs = if peak > 1e-6 { 20.0 * peak.log10() } else { -100.0 };
    (rms_dbfs, peak_dbfs)
}

fn resolve_echo_mode(configured: &str, output_device: &str) -> String {
    match configured {
        "headset" | "speaker" | "off" => configured.to_string(),
        _ => {
            let lower = output_device.to_lowercase();
            let headset_like = ["headset", "kopfhörer", "kopfhoerer", "headphone", "earphone", "inzоne", "inzone", "arctic", "hyperx", "steelseries"]
                .iter()
                .any(|k| lower.contains(k));
            if headset_like {
                "headset".to_string()
            } else {
                "speaker".to_string()
            }
        }
    }
}

/// V06C-EARLY: rendered summary of a calibration/test playback.
#[derive(Debug, Clone)]
struct CalibPlaybackResult {
    played_ms: u32,
    level_dbfs: f32,
    provider: Option<String>,
    model: Option<String>,
}

#[derive(Debug, Clone)]
enum CalibAudioJob {
    EchoProbe,
    Acoustic { preset_id: String },
}

/// Play calibration/test audio through the real output sink and feed the AEC
/// render reference exactly like the live playback path. No brain, no LLM.
async fn play_calib_audio(
    sink: &Arc<dyn AudioSink>,
    echo: &Arc<EchoRuntime>,
    shared: &Arc<Shared>,
    cancel: &CancellationToken,
    samples: &[f32],
    sample_rate: u32,
    gain: f32,
) -> VoiceResult<CalibPlaybackResult> {
    let sr = sample_rate.max(1) as usize;
    let step = ((sr as f64 * 0.030).round() as usize).max(1);
    let gained: Vec<f32> = if (gain - 1.0).abs() > 0.001 {
        samples.iter().map(|s| (s * gain).clamp(-1.0, 1.0)).collect()
    } else {
        samples.to_vec()
    };
    if gained.is_empty() {
        return Err(VoiceError::new("calib_audio_empty", "Testaudio ist leer"));
    }
    let feeds = sink.feeds_echo_reference();
    sink.begin_stream(sample_rate, cancel).await.map_err(|err| {
        VoiceError::new("calib_playback_failed", format!("Ausgabe konnte nicht gestartet werden ({})", err.code))
    })?;
    let mut energy = 0.0_f64;
    let mut frames = 0_u64;
    let mut played_samples = 0_usize;
    for chunk in gained.chunks(step) {
        if cancel.is_cancelled() {
            echo.stop_playback();
            sink.stop();
            shared.set_playback_dbfs(-100.0);
            return Err(VoiceError::cancelled());
        }
        if !feeds {
            echo.push_render(chunk, sample_rate);
        }
        let sum_sq: f64 = chunk.iter().map(|s| (*s as f64) * (*s as f64)).sum();
        let rms = (sum_sq / chunk.len().max(1) as f64).sqrt() as f32;
        let db = if rms > 1e-6 { 20.0 * rms.log10() } else { -100.0 };
        shared.set_playback_dbfs(db);
        energy += 10_f64.powf(db as f64 / 10.0);
        frames += 1;
        played_samples += chunk.len();
        match sink.push_stream(chunk.to_vec(), sample_rate, cancel).await {
            Ok(PlaybackOutcome::Played) => {}
            Ok(PlaybackOutcome::Cancelled) => {
                echo.stop_playback();
                sink.stop();
                shared.set_playback_dbfs(-100.0);
                return Err(VoiceError::cancelled());
            }
            Err(err) => {
                echo.stop_playback();
                sink.stop();
                shared.set_playback_dbfs(-100.0);
                return Err(VoiceError::new(
                    "calib_playback_failed",
                    format!("Ausgabe fehlgeschlagen ({})", err.code),
                ));
            }
        }
    }
    match sink.end_stream(sample_rate, cancel).await {
        Ok(PlaybackOutcome::Played) => {}
        Ok(PlaybackOutcome::Cancelled) => {
            echo.stop_playback();
            sink.stop();
            shared.set_playback_dbfs(-100.0);
            return Err(VoiceError::cancelled());
        }
        Err(err) => {
            echo.stop_playback();
            sink.stop();
            shared.set_playback_dbfs(-100.0);
            return Err(VoiceError::new(
                "calib_playback_failed",
                format!("Ausgabe fehlgeschlagen ({})", err.code),
            ));
        }
    }
    echo.stop_playback();
    shared.set_playback_dbfs(-100.0);
    let level = if frames > 0 {
        (10.0 * (energy / frames as f64).log10()) as f32
    } else {
        -100.0
    };
    Ok(CalibPlaybackResult {
        played_ms: (played_samples as f64 * 1000.0 / sr as f64).round() as u32,
        level_dbfs: level,
        provider: None,
        model: None,
    })
}

/// Synthesize (or load a fixture) and play a calibration/test phrase in the
/// background. The engine loop is never blocked; progress comes back as
/// `TurnUpdate` messages tagged with a job id so stale jobs are ignored.
async fn run_calib_audio_job(
    job: CalibAudioJob,
    job_id: u64,
    tts: SharedTts,
    sink: Arc<dyn AudioSink>,
    echo: Arc<EchoRuntime>,
    shared: Arc<Shared>,
    update_tx: mpsc::Sender<TurnUpdate>,
    cancel: CancellationToken,
    text: String,
    speed: f32,
    gain: f32,
    fixture: Option<Vec<f32>>,
) {
    let acoustic = matches!(job, CalibAudioJob::Acoustic { .. });
    let preset_id = match &job {
        CalibAudioJob::EchoProbe => None,
        CalibAudioJob::Acoustic { preset_id } => Some(preset_id.clone()),
    };
    // Phase 1: obtain audio (real TTS or precomputed fixture).
    let prepared: VoiceResult<(Vec<f32>, u32, Option<String>, Option<String>)> = if let Some(samples) = fixture {
        Ok((samples, TARGET_SAMPLE_RATE, Some("fixture".to_string()), Some("precomputed".to_string())))
    } else {
        let out = if cancel.is_cancelled() {
            Err(VoiceError::cancelled())
        } else {
            tts.synthesize(&text, speed).await
        };
        match out {
            Ok(audio) => {
                let provider = audio.provider.provider.clone();
                let model = audio.provider.model.clone();
                Ok((audio.samples, audio.sample_rate.max(1), Some(provider), model))
            }
            Err(err) if err.code == "cancelled" => Err(err),
            Err(err) => Err(VoiceError::new(
                "calib_tts_failed",
                format!("Testaudio konnte nicht erzeugt werden ({})", err.code),
            )),
        }
    };
    let (samples, sample_rate, provider, model) = match prepared {
        Ok(v) => v,
        Err(err) => {
            let _ = update_tx
                .send(TurnUpdate::CalibAudioDone {
                    job_id,
                    acoustic,
                    preset_id,
                    result: Err(err),
                })
                .await;
            return;
        }
    };
    if cancel.is_cancelled() {
        let _ = update_tx
            .send(TurnUpdate::CalibAudioDone { job_id, acoustic, preset_id, result: Err(VoiceError::cancelled()) })
            .await;
        return;
    }
    let _ = update_tx.send(TurnUpdate::CalibAudioStarted { job_id, acoustic, preset_id: preset_id.clone() }).await;
    let mut result = play_calib_audio(&sink, &echo, &shared, &cancel, &samples, sample_rate, gain).await;
    if let Ok(res) = result.as_mut() {
        res.provider = provider;
        res.model = model;
    }
    let _ = update_tx.send(TurnUpdate::CalibAudioDone { job_id, acoustic, preset_id, result }).await;
}

/// V06C-EARLY: snapshot of the calibration-controlled engine values.
fn calibration_values_from_config(cfg: &EngineConfig) -> CurrentValues {
    let margin = cfg.vad.noise_margin_db;
    CurrentValues {
        threshold_db: cfg.vad.threshold_db,
        noise_margin_db: margin,
        noise_floor_baseline_dbfs: (cfg.vad.threshold_db - margin).clamp(-85.0, -25.0),
        speech_start_ms: cfg.vad.speech_start_ms,
        pause_ms: cfg.vad.pause_ms,
        speech_end_ms: cfg.vad.speech_end_ms,
        max_speech_ms: cfg.vad.max_speech_ms,
        end_extension_ms: cfg.vad.end_extension_ms,
        max_end_ms: cfg.vad.max_end_ms,
        pre_roll_ms: cfg.voice.pre_roll_ms,
        echo_residual_margin_db: cfg.voice.echo_residual_margin_db,
        post_speech_guard_ms: cfg.voice.post_speech_guard_ms.clamp(150, 400) as u32,
        use_standard_phrases: true,
    }
}

/// Copy calibration-controlled values into the config. Echo values are only
/// written when `apply_echo` is true (echo not measured => keep old values).
/// Protection fields (echo mode, AEC switches, guard dB, barge windows, PTT
/// limits, HF04 ring fields) are never touched here.
fn apply_values_to_config(cfg: &mut EngineConfig, values: &CurrentValues, apply_echo: bool) {
    cfg.vad.threshold_db = values.threshold_db;
    cfg.vad.noise_margin_db = values.noise_margin_db;
    cfg.vad.speech_start_ms = values.speech_start_ms;
    cfg.vad.pause_ms = values.pause_ms;
    cfg.vad.speech_end_ms = values.speech_end_ms;
    cfg.vad.max_speech_ms = values.max_speech_ms;
    cfg.vad.end_extension_ms = values.end_extension_ms;
    cfg.vad.max_end_ms = values.max_end_ms;
    cfg.voice.pre_roll_ms = values.pre_roll_ms;
    if apply_echo {
        cfg.voice.echo_residual_margin_db = values.echo_residual_margin_db.clamp(0.0, 12.0);
        cfg.voice.post_speech_guard_ms = values.post_speech_guard_ms.clamp(150, 400) as u64;
    }
}

fn vad_info_for(cfg: &EngineConfig) -> VadInfo {
    VadInfo {
        provider: cfg.vad.provider.clone(),
        threshold_db: cfg.vad.threshold_db,
        noise_margin_db: cfg.vad.noise_margin_db,
        speech_start_ms: cfg.vad.speech_start_ms,
        speech_end_ms: cfg.vad.speech_end_ms,
        max_speech_ms: cfg.vad.max_speech_ms,
        barge_in_min_ms: cfg.vad.barge_in_min_ms,
        barge_gap_ms: cfg.vad.barge_gap_ms,
        barge_window_ms: cfg.vad.barge_window_ms,
        barge_endpoint_ms: cfg.vad.barge_endpoint_ms,
        note: "Energy-VAD im Rust-Kern mit Pause-Erkennung (Denkpausen). Silero-VAD ist optional als Datei-Referenz im Sidecar (vad_scan).".to_string(),
    }
}

pub fn spawn_engine(mut config: EngineConfig, deps: EngineDeps) -> EngineHandle {
    let preview_tts = deps.tts.clone();
    let frame_ms = config.audio.frame_ms;
    let stt_info = deps.stt.info();
    let tts_info = deps.tts.info();
    let brain_info = deps.brain.info();
    let input_info = deps.input.info();
    let output_info = deps.sink.info();
    let mode = VoiceMode::Normal;
    let state = VoiceState::Idle;
    let detail = "Bereit".to_string();
    let echo_mode = resolve_echo_mode(&config.voice.echo_mode, &output_info.device);
    // V06C-EARLY: load an opt-in calibration profile before capture rings and
    // the echo runtime are built, so a stored pre-roll takes effect on restart.
    let original_values = calibration_values_from_config(&config);
    let (mut calibration, startup_load) = CalibrationRuntime::load_startup(
        original_values.clone(),
        config.voice.pre_roll_ms,
        &echo_mode,
    );
    if let Some(profile) = startup_load.profile.as_ref() {
        let values = CurrentValues::from_profile(profile);
        apply_values_to_config(&mut config, &values, profile.echo.measured);
        calibration.note_rings_pre_roll(config.voice.pre_roll_ms);
    }
    if let Some(warning) = &calibration.stored_warning {
        diag::info("calibration", &format!("Kalibrierprofil-Hinweis: {warning}"));
    }
    let mut vad = EnergyVad::from_settings(&config.vad, frame_ms);
    if let Some(profile) = startup_load.profile.as_ref() {
        let values = CurrentValues::from_profile(profile);
        vad.apply_baseline(VadBaseline::new(values.threshold_db, values.noise_floor_baseline_dbfs, 3.0));
    }
    let vad_info = vad_info_for(&config);
    let echo_runtime = Arc::new(EchoRuntime::new(&config.voice, &echo_mode));
    deps.sink.attach_echo(echo_runtime.clone());
    let wake_info = WakeInfo {
        engine: config.wake.engine.clone(),
        active: "stt".to_string(),
        available: false,
        model: None,
        threshold: config.wake.effective_threshold(),
        sensitivity: config.wake.sensitivity,
        detail: String::new(),
        restarts: 0,
        last_restart_ms: None,
        recovery_pending: false,
    };
    let voice_id_fallback = match &deps.voice_id {
        Some(service) => service.status(),
        None => VoiceIdStatus {
            enabled: config.voice_id.enabled,
            available: false,
            enrolled: false,
            threshold: config.voice_id.threshold,
            model: config
                .voice_id_model_path()
                .file_name()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_default(),
            profile_path: config.voice_id_profile_path().to_string_lossy().to_string(),
            detail: "Voice-ID benoetigt den lokalen Sidecar (STT/TTS local-worker)".to_string(),
            enroll_seconds: None,
            created_at: None,
            updated_ms: 0,
        },
    };
    let persisted = config
        .settings_path()
        .map(|p| PersistedSettings::load(&p))
        .unwrap_or_default();
    let settings_stub = SettingsView {
        settings_path: config.settings_path().map(|p| p.to_string_lossy().to_string()),
        persisted: persisted.clone(),
        tts_speed: config.tts.speed,
        volume: config.voice.volume,
        wake_sensitivity: config.wake.sensitivity,
        wake_threshold: config.wake.effective_threshold(),
        followup_ms: config.voice.wake_followup_ms,
        wake_phrases: config.voice.wake_phrases.clone(),
        hands_free: config.voice.hands_free,
        wake_word: config.voice.wake_word,
        muted: false,
        voice_id_enabled: config.voice_id.enabled,
        voice_id_threshold: config.voice_id.threshold,
        wake_engine: config.wake.engine.clone(),
        voice_profile: config.tts.voice_profile.clone(),
        performance_profile: config.performance.profile.clone(),
        voice_speeds: config.tts.voice_speeds.clone(),
        sentence_pause_ms: config.tts.base_sentence_pause_ms,
        pronunciation_entries: config.tts.pronunciation_entries.clone(),
        default_voice_profile: pronunciation::default_voice_profile().to_string(),
        echo_mode: config.voice.echo_mode.clone(),
        echo_cancellation: config.voice.echo_cancellation,
        echo_half_duplex: config.voice.echo_half_duplex,
        echo_residual_margin_db: config.voice.echo_residual_margin_db,
    };
    let initial_ctx = StatusContext {
        engine_version: VOICE_VERSION.to_string(),
        current: calibration_values_from_config(&config),
        aec_active: config.voice.echo_cancellation && echo_mode != "off",
        can_start: true,
        start_blocked_reason: None,
        drift: false,
        drift_text: None,
        device_name: Some(sanitize_device_hint(&input_info.device)),
        now_ms: now_utc_ms(),
    };
    let initial_calibration = calibration.status(&initial_ctx);
    let status = EngineStatus {
        proto: VOICE_PROTO.to_string(),
        version: VOICE_VERSION.to_string(),
        state,
        mode,
        detail: detail.clone(),
        listen_mode: "idle".to_string(),
        turn_id: None,
        tts_busy: false,
        playback_active: false,
        capturing: false,
        ptt_down: false,
        hands_free: config.voice.hands_free,
        wake_word: config.voice.wake_word,
        muted: false,
        barge_in: config.voice.barge_in,
        followup_ms: config.voice.wake_followup_ms,
        followup_remaining_ms: None,
        volume: config.voice.volume,
        tts_speed: config.tts.speed,
        wake: wake_info.clone(),
        voice_id: voice_id_fallback.clone(),
        echo: echo_runtime.snapshot(),
        settings: settings_stub,
        stt: stt_info.clone(),
        tts: tts_info.clone(),
        brain: brain_info.clone(),
        vad: vad_info,
        input: input_info.clone(),
        output: output_info.clone(),
        audio: None,
        last_metrics: None,
        recent_metrics: Vec::new(),
        performance: None,
        turn_count: 0,
        updated_ms: now_ms(),
        seq: 0,
        healthy: true,
        components: json!({}),
        diag_log_path: diag::path(),
        calibration: initial_calibration,
    };
    let (events, _) = broadcast::channel(1024);
    let live_diag_dir = diag::path()
        .map(|p| crate::live_diag::default_dir(std::path::Path::new(&p)))
        .unwrap_or_else(|| std::env::temp_dir().join("ferrum-live-diagnostics"));
    let live_diag = Arc::new(LiveDiagnostics::new(live_diag_dir));
    let shared = Arc::new(Shared {
        events,
        seq: AtomicU64::new(0),
        status: RwLock::new(status),
        playback_dbfs_bits: AtomicU64::new((-100.0_f32).to_bits() as u64),
        post_speech_guard_until_ms: AtomicU64::new(0),
        conversation: std::sync::Mutex::new(Vec::new()),
        pending_turn: std::sync::Mutex::new(None),
        diag: live_diag,
        playback: std::sync::Mutex::new(PlaybackEventState::default()),
        events_lock: std::sync::Mutex::new(()),
    });
    let (cmd_tx, cmd_rx) = mpsc::channel(64);
    let (audio_tx, audio_rx) = mpsc::channel(256);
    let (update_tx, update_rx) = mpsc::channel(64);
    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();

    let hands_free = config.voice.hands_free;
    let wake_word = config.voice.wake_word;
    let pre_roll_ms = config.voice.pre_roll_ms;
    let frame_ms = frame_ms.max(1);
    let pre_roll_max_frames = ((pre_roll_ms as usize) / (frame_ms as usize)).max(1);
    // V06B-HF04: barge-in evidence needs a wider clean pre-roll ring so the
    // whole natural short phrase (with internal gaps) reaches STT. This only
    // widens STT capture retention; the 350-ms barge window is unchanged.
    let barge_pre_roll_max_frames = (((1_500 + config.vad.barge_window_ms + 120) as usize)
        / frame_ms as usize)
        .max(pre_roll_max_frames);
    let guard_pre_roll_max_frames = (((config.voice.post_speech_guard_ms as usize)
        + config.vad.speech_start_ms as usize
        + config.voice.pre_roll_ms as usize)
        / frame_ms as usize)
        .max(pre_roll_max_frames + 4);
    let pre_roll_boost_max_frames = guard_pre_roll_max_frames + pre_roll_max_frames + 4;
    let wake_rx = deps.wake.as_ref().map(|w| w.subscribe());
    let mut manager = Manager {
        cfg: config,
        deps,
        shared: shared.clone(),
        audio_tx: audio_tx.clone(),
        audio_rx,
        update_tx,
        update_rx,
        cmd_rx,
        mode,
        state,
        detail,
        ptt_down: false,
        hands_free,
        wake_word,
        muted: false,
        capture_active: false,
        analyzer_mic: AudioAnalyzer::new(),
        vad,
        buffer_active: false,
        buffer_origin: ListenOrigin::Direct,
        buffer: Vec::new(),
        pre_roll: VecDeque::new(),
        pre_roll_max_frames,
        barge_pre_roll_max_frames,
        guard_pre_roll: VecDeque::new(),
        guard_pre_roll_max_frames,
        pre_roll_boost_until: None,
        pre_roll_boost_max_frames,
        turn_counter: 0,
        turn_instance: format!(
            "v{}-{}-{}",
            now_ms(),
            std::process::id(),
            TURN_INSTANCE_SEQ.fetch_add(1, Ordering::SeqCst)
        ),
        active_turn: None,
        pending_interrupt_at: None,
        interrupt_epoch: 0,
        wake_followup_until: None,
        wake_gate_active: false,
        barge: BargeAccumulator::default(),
        barge_start: None,
        barge_phrase_frames: 0,
        barge_phrase_idle_frames: 0,
        barge_vad_was_candidate: false,
        barge_decision_logged: None,
        barge_turn: false,
        barge_guard_until: None,
        enrolling_until: None,
        wake_rx,
        voice_id_fallback,
        echo_mode,
        echo: echo_runtime,
        echo_suppressed_ms: 0,
        echo_reject_logged: false,
        echo_residual_baseline_db: None,
        echo_recent_ref_db: VecDeque::new(),
        echo_corr_raw: VecDeque::new(),
        echo_corr_ref: VecDeque::new(),
        echo_corr_clean: VecDeque::new(),
        last_raw_correlation: None,
        last_clean_correlation: None,
        last_capture_rms_dbfs: None,
        last_capture_peak_dbfs: None,
        echo_last_reference_active: false,
        echo_tail_guard_until: None,
        persisted,
        last_metrics: None,
        recent_metrics: Vec::new(),
        shutdown_tx: Some(shutdown_tx),
        last_audio_check: Instant::now(),
        audio_input_down_logged: false,
        audio_output_down_logged: false,
        last_worker_snapshot: None,
        wake_restarts: 0,
        wake_restart_pending: false,
        wake_next_restart_at: None,
        wake_restart_backoff_ms: 1_000,
        wake_last_restart_ms: None,
        calibration,
        calib_job_seq: 0,
        calib_audio_error_base: 0,
        echo_probe_job: None,
        echo_probe_cancel: None,
        echo_probe_res_energy: 0.0,
        last_logged_noise_run: None,
        echo_probe_ref_frames: 0,
        acoustic_job: None,
        acoustic_cancel: None,
        acoustic_verify_until: None,
        acoustic_tail_until: None,
        acoustic_stt_join: None,
    };
    tokio::spawn(async move {
        manager.run().await;
    });
    // Emit the initial state after the manager starts so subscribers and status are consistent.
    let _initial_event = shared.emit(
        "voice.state",
        json!({
            "state": "idle",
            "detail": "Bereit",
            "mode": "normal",
            "listenMode": "idle",
            "capturing": false,
        }),
    );

    EngineHandle {
        cmd_tx,
        audio_tx,
        shared,
        shutdown: Arc::new(AsyncMutex::new(Some(shutdown_rx))),
        preview_tts,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ListenOrigin {
    Ptt,
    Direct,
    WakeGate,
}

struct ActiveTurn {
    turn_id: String,
    cancel: CancellationToken,
    join: tokio::task::JoinHandle<()>,
    started: Instant,
    /// V06B-HF04: shared live metrics so a barge-in cancel keeps partial values.
    progress: Arc<std::sync::Mutex<TurnMetrics>>,
    /// Set with the first answer text: from then on speech is pending or running.
    tts_pending: Arc<std::sync::atomic::AtomicBool>,
}

enum TurnUpdate {
    Speaking { turn_id: String },
    Finished {
        turn_id: String,
        metrics: TurnMetrics,
        outcome: TurnOutcome,
    },
    WakeResult { result: VoiceResult<SttResult>, pcm: Vec<f32>, started: Instant },
    WakeRestarted { result: VoiceResult<Arc<WakeWorker>> },
    VoiceIdResult { action: String, result: VoiceResult<Value> },
    /// V06C-EARLY: calibration echo probe / acoustic test playback updates.
    CalibAudioStarted { job_id: u64, acoustic: bool, preset_id: Option<String> },
    CalibAudioDone {
        job_id: u64,
        acoustic: bool,
        preset_id: Option<String>,
        result: VoiceResult<CalibPlaybackResult>,
    },
    AcousticSttDone { job_id: u64, result: VoiceResult<SttResult> },
}

enum TurnOutcome {
    Completed,
    Clarify,
    Stopped,
    NoMatch,
    /// V05B-HF01: STT returned an empty transcript; not a system fault.
    EmptyTranscript,
    Rejected,
    /// V04C: spoken end phrase ("danke", "das war's") ended the conversation.
    Ended,
    Error(VoiceError),
}

/// V06B-HF04: rolling barge-in evidence accumulator. Short natural words such
/// as "Stopp" may flicker between accepted and suppressed frames; a small
/// gap tolerance keeps them as one phrase, a bounded rolling window prevents
/// stale evidence from accumulating, and `span_frames` tells the caller how
/// much pre-roll suffix contains the complete interrupting phrase.
#[derive(Debug, Default, Clone)]
struct BargeAccumulator {
    history: std::collections::VecDeque<bool>,
    run_ms: u32,
    gap_ms: u32,
}

impl BargeAccumulator {
    fn reset(&mut self) {
        self.history.clear();
        self.run_ms = 0;
        self.gap_ms = 0;
    }

    fn run_ms(&self) -> u32 {
        self.run_ms
    }

    fn span_frames(&self) -> usize {
        self.history.len()
    }

    /// Record one frame. Returns true when a new evidence run starts.
    fn observe(&mut self, candidate: bool, frame_ms: u32, gap_tolerance_ms: u32, window_ms: u32) -> bool {
        let frame_ms = frame_ms.max(1);
        let window_frames = ((window_ms.max(frame_ms) + frame_ms - 1) / frame_ms).max(1) as usize;
        if !candidate && self.run_ms == 0 {
            self.history.clear();
            self.gap_ms = 0;
            return false;
        }
        let started = candidate && self.run_ms == 0;
        self.history.push_back(candidate);
        while self.history.len() > window_frames {
            if self.history.pop_front() == Some(true) {
                self.run_ms = self.run_ms.saturating_sub(frame_ms);
            }
        }
        if candidate {
            self.run_ms = self.run_ms.saturating_add(frame_ms);
            self.gap_ms = 0;
        } else {
            self.gap_ms = self.gap_ms.saturating_add(frame_ms);
            if self.gap_ms > gap_tolerance_ms {
                self.reset();
            }
        }
        if self.run_ms == 0 {
            self.gap_ms = 0;
            if !candidate {
                self.history.clear();
            }
        }
        started
    }
}

struct Manager {
    cfg: EngineConfig,
    deps: EngineDeps,
    shared: Arc<Shared>,
    audio_tx: mpsc::Sender<Vec<f32>>,
    audio_rx: mpsc::Receiver<Vec<f32>>,
    update_tx: mpsc::Sender<TurnUpdate>,
    update_rx: mpsc::Receiver<TurnUpdate>,
    cmd_rx: mpsc::Receiver<EngineCommand>,
    mode: VoiceMode,
    state: VoiceState,
    detail: String,
    ptt_down: bool,
    hands_free: bool,
    wake_word: bool,
    muted: bool,
    capture_active: bool,
    analyzer_mic: AudioAnalyzer,
    vad: EnergyVad,
    buffer_active: bool,
    buffer_origin: ListenOrigin,
    buffer: Vec<f32>,
    pre_roll: VecDeque<Vec<f32>>,
    pre_roll_max_frames: usize,
    /// V06B-HF04: wider ring used while a turn is active for barge-in capture.
    barge_pre_roll_max_frames: usize,
    /// V06B-HF04: frames captured during the post-speech echo guard.
    guard_pre_roll: VecDeque<Vec<f32>>,
    guard_pre_roll_max_frames: usize,
    /// V06B-HF04: temporary widened pre-roll after the guard ends.
    pre_roll_boost_until: Option<Instant>,
    pre_roll_boost_max_frames: usize,
    turn_counter: u64,
    /// CA07-D2: start-time + PID prefix so turn IDs stay unique across restarts.
    turn_instance: String,
    active_turn: Option<ActiveTurn>,
    pending_interrupt_at: Option<(Instant, u64)>,
    interrupt_epoch: u64,
    wake_followup_until: Option<Instant>,
    wake_gate_active: bool,
    barge: BargeAccumulator,
    barge_start: Option<Instant>,
    /// V06B-HF04: active-turn frames since the first accepted candidate of
    /// the interrupting phrase (survives tolerated-gap resets, bounded idle).
    barge_phrase_frames: usize,
    barge_phrase_idle_frames: usize,
    barge_vad_was_candidate: bool,
    barge_decision_logged: Option<String>,
    barge_turn: bool,
    barge_guard_until: Option<Instant>,
    enrolling_until: Option<Instant>,
    wake_rx: Option<broadcast::Receiver<WakeScore>>,
    voice_id_fallback: VoiceIdStatus,
    echo_mode: String,
    echo: Arc<EchoRuntime>,
    echo_suppressed_ms: u32,
    echo_reject_logged: bool,
    /// V06B-HF01: learned residual-echo floor during own speech (dBFS).
    echo_residual_baseline_db: Option<f32>,
    /// V06B-HF02: recent reference levels (last ~360 ms) so a dip in the
    /// render reference does not hide the acoustic echo tail from the previous
    /// ~90 ms + reverb.
    echo_recent_ref_db: VecDeque<f32>,
    /// V06B-HF02: recent raw microphone and playback-reference PCM (16 kHz,
    /// 0.8 s) for the echo-correlation guard in barge-in decisions.
    echo_corr_raw: VecDeque<f32>,
    echo_corr_ref: VecDeque<f32>,
    /// V06B-HF04: AEC3-cleaned capture ring for the echo correlation guard.
    echo_corr_clean: VecDeque<f32>,
    last_raw_correlation: Option<f64>,
    last_clean_correlation: Option<f64>,
    last_capture_rms_dbfs: Option<f32>,
    last_capture_peak_dbfs: Option<f32>,
    echo_last_reference_active: bool,
    echo_tail_guard_until: Option<Instant>,
    persisted: PersistedSettings,
    last_metrics: Option<TurnMetrics>,
    recent_metrics: Vec<TurnMetrics>,
    shutdown_tx: Option<tokio::sync::oneshot::Sender<()>>,
    last_audio_check: Instant,
    audio_input_down_logged: bool,
    audio_output_down_logged: bool,
    last_worker_snapshot: Option<(bool, u64, bool, u64)>,
    /// V06B-HF01: controlled wake-worker recovery state.
    wake_restarts: u64,
    wake_restart_pending: bool,
    wake_next_restart_at: Option<Instant>,
    wake_restart_backoff_ms: u64,
    wake_last_restart_ms: Option<u64>,
    /// V06C-EARLY: calibration runtime (wizard, stored profile, acoustic test).
    calibration: CalibrationRuntime,
    calib_job_seq: u64,
    /// V06C signal integrity: input error counter snapshot at measurement start.
    calib_audio_error_base: u64,
    echo_probe_job: Option<u64>,
    echo_probe_cancel: Option<CancellationToken>,
    echo_probe_res_energy: f64,
    /// Last measurement run whose aggregated noise summary was logged.
    last_logged_noise_run: Option<String>,
    echo_probe_ref_frames: u64,
    acoustic_job: Option<u64>,
    acoustic_cancel: Option<CancellationToken>,
    acoustic_verify_until: Option<Instant>,
    acoustic_tail_until: Option<Instant>,
    acoustic_stt_join: Option<tokio::task::JoinHandle<()>>,
}

async fn recv_wake_score(rx: &mut Option<broadcast::Receiver<WakeScore>>) -> Option<WakeScore> {
    loop {
        let Some(receiver) = rx.as_mut() else {
            std::future::pending::<()>().await;
            return None;
        };
        match receiver.recv().await {
            Ok(score) => return Some(score),
            Err(broadcast::error::RecvError::Lagged(_)) => continue,
            Err(broadcast::error::RecvError::Closed) => {
                *rx = None;
                return None;
            }
        }
    }
}

impl Manager {
    async fn run(&mut self) {
        // V05B: publish routing/performance diagnostics immediately at startup
        // (even with hands-free/wake off and before the first event).
        self.refresh_status_meta();
        let initial_auto = self.auto_capture_allowed();
        if initial_auto {
            self.sync_capture();
        }
        let mut wake_rx = self.wake_rx.take();
        loop {
            let deadline = self.next_deadline();
            tokio::select! {
                biased;
                maybe_frame = self.audio_rx.recv() => {
                    match maybe_frame {
                        Some(frame) => self.handle_audio_frame(frame),
                        None => break,
                    }
                }
                Some(update) = self.update_rx.recv() => {
                    self.handle_turn_update(update).await;
                    if let Some(new_rx) = self.wake_rx.take() {
                        wake_rx = Some(new_rx);
                    }
                }
                cmd = self.cmd_rx.recv() => {
                    match cmd {
                        Some(EngineCommand::Shutdown) | None => {
                            self.shutdown().await;
                            break;
                        }
                        Some(cmd) => self.handle_command(cmd).await,
                    }
                }
                maybe_wake = recv_wake_score(&mut wake_rx) => {
                    if let Some(score) = maybe_wake {
                        self.on_wake_score(score);
                    }
                }
                _ = wait_until(deadline) => {
                    self.handle_timers();
                }
            }
        }
    }

    async fn shutdown(&mut self) {
        // V06C-EARLY: cancel calibration probe/acoustic jobs before stopping
        // audio so no TTS job can start playback after shutdown.
        let now = now_utc_ms();
        self.stop_echo_probe(true);
        if let Some(session) = self.calibration.session.as_mut() {
            if session.phase.is_active() {
                session.abort(now);
            }
        }
        if let Some(a) = self.calibration.acoustic.as_mut() {
            if a.status.active {
                a.abort(now);
            }
        }
        if let Some(c) = self.acoustic_cancel.take() {
            c.cancel();
        }
        if let Some(h) = self.acoustic_stt_join.take() {
            h.abort();
        }
        self.acoustic_job = None;
        self.acoustic_verify_until = None;
        self.acoustic_tail_until = None;
        self.abort_active_turn("shutdown");
        self.wake_worker_reset();
        self.deps.input.stop();
        self.deps.sink.stop();
        self.capture_active = false;
        // Publish the aborted calibration/acoustic state before the task ends.
        self.refresh_status_meta();
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
    }

    fn base_idle_state(&self) -> VoiceState {
        match self.mode {
            VoiceMode::Offline => VoiceState::Offline,
            VoiceMode::Gaming => VoiceState::Gaming,
            VoiceMode::Normal => VoiceState::Idle,
        }
    }

    fn auto_capture_allowed(&self) -> bool {
        self.mode == VoiceMode::Normal && !self.muted && (self.hands_free || self.wake_word)
    }

    fn wake_gate_mode(&self) -> bool {
        self.mode == VoiceMode::Normal && self.wake_word && !self.muted
    }

    fn capture_needed(&self) -> bool {
        self.mode != VoiceMode::Offline
            && (self.enrolling_until.is_some()
                || self.ptt_down
                || self.auto_capture_allowed()
                || self.calibration_capture_needed())
    }

    fn listen_mode(&self) -> String {
        if self.mode == VoiceMode::Offline {
            return "offline".to_string();
        }
        if self.calibration_exclusive() {
            return "calibrate".to_string();
        }
        if self.enrolling_until.is_some() {
            return "enroll".to_string();
        }
        if self.ptt_down || self.buffer_origin == ListenOrigin::Ptt && self.buffer_active {
            return "ptt".to_string();
        }
        if self.active_turn.is_some() {
            return "active".to_string();
        }
        if self.muted {
            return "muted".to_string();
        }
        if self.state == VoiceState::FollowUp {
            return "followup".to_string();
        }
        if self.buffer_origin == ListenOrigin::WakeGate && self.buffer_active {
            return "wake-gate".to_string();
        }
        if self.hands_free || self.wake_word {
            if self.wake_followup_until.is_some() {
                return "wake-followup".to_string();
            }
            return if self.wake_gate_mode() { "wake".to_string() } else { "hands-free".to_string() };
        }
        "idle".to_string()
    }

    fn current_turn_id(&self) -> Option<String> {
        self.active_turn.as_ref().map(|t| t.turn_id.clone())
    }

    fn sync_capture(&mut self) {
        let need = self.capture_needed();
        if need && !self.capture_active {
            match self.deps.input.start(self.audio_tx.clone()) {
                Ok(()) => {
                    self.capture_active = true;
                }
                Err(err) => {
                    self.capture_active = false;
                    self.deps.input.note_error(&err.message);
                    self.emit_error(&err, "input_start");
                    if self.ptt_down {
                        self.ptt_down = false;
                        self.buffer_active = false;
                        self.buffer.clear();
                        let base = self.base_idle_state();
                        self.set_state(base, format!("Mikrofon nicht verfuegbar: {}", err.message));
                    }
                }
            }
        } else if !need && self.capture_active {
            self.deps.input.stop();
            self.capture_active = false;
            self.clear_pre_roll();
            self.wake_worker_reset();
        }
        self.refresh_status_meta();
    }

    fn wake_worker_reset(&self) {
        if let Some(worker) = &self.deps.wake {
            worker.reset();
        }
    }

    fn wake_active_label(&self) -> String {
        if self.deps.wake.is_none() || self.cfg.wake.engine == "stt" {
            return "stt".to_string();
        }
        match self.cfg.wake.engine.as_str() {
            "openwakeword" => "openwakeword".to_string(),
            _ => "openwakeword+stt".to_string(),
        }
    }

    fn build_settings_view(&self) -> SettingsView {
        SettingsView {
            settings_path: self.cfg.settings_path().map(|p| p.to_string_lossy().to_string()),
            persisted: self.persisted.clone(),
            tts_speed: self.cfg.tts.speed,
            volume: self.cfg.voice.volume,
            wake_sensitivity: self.cfg.wake.sensitivity,
            wake_threshold: self.cfg.wake.effective_threshold(),
            followup_ms: self.cfg.voice.wake_followup_ms,
            wake_phrases: self.cfg.voice.wake_phrases.clone(),
            hands_free: self.hands_free,
            wake_word: self.wake_word,
            muted: self.muted,
            voice_id_enabled: self.cfg.voice_id.enabled,
            voice_id_threshold: self.cfg.voice_id.threshold,
            wake_engine: self.cfg.wake.engine.clone(),
            voice_profile: self.cfg.tts.voice_profile.clone(),
            performance_profile: self.cfg.performance.profile.clone(),
            voice_speeds: self.cfg.tts.voice_speeds.clone(),
            sentence_pause_ms: self.cfg.tts.base_sentence_pause_ms,
            pronunciation_entries: self.cfg.tts.pronunciation_entries.clone(),
            default_voice_profile: pronunciation::default_voice_profile().to_string(),
            echo_mode: self.cfg.voice.echo_mode.clone(),
            echo_cancellation: self.cfg.voice.echo_cancellation,
            echo_half_duplex: self.cfg.voice.echo_half_duplex,
            echo_residual_margin_db: self.cfg.voice.echo_residual_margin_db,
        }
    }

    fn refresh_status_meta(&self) {
        let state = self.state;
        let mode = self.mode;
        let detail = self.detail.clone();
        let listen_mode = self.listen_mode();
        let turn_id = self.current_turn_id();
        let tts_busy = self.tts_busy();
        let playback_active = self.playback_active();
        let capturing = self.capture_active;
        let ptt_down = self.ptt_down;
        let hands_free = self.hands_free;
        let wake_word = self.wake_word;
        let muted = self.muted;
        let barge_in = self.cfg.voice.barge_in;
        let followup_ms = self.cfg.voice.wake_followup_ms;
        let followup_remaining_ms = self
            .wake_followup_until
            .map(|t| t.saturating_duration_since(Instant::now()).as_millis() as u64);
        let volume = self.cfg.voice.volume;
        let tts_speed = self.cfg.tts.speed;
        let wake = WakeInfo {
            engine: self.cfg.wake.engine.clone(),
            active: self.wake_active_label(),
            available: self.deps.wake.is_some(),
            model: self.deps.wake.as_ref().map(|w| w.info().model.clone()),
            threshold: self.cfg.wake.effective_threshold(),
            sensitivity: self.cfg.wake.sensitivity,
            detail: match (self.deps.wake.is_some(), self.cfg.wake.engine.as_str()) {
                (true, "openwakeword") => "openWakeWord (hey_jarvis_v0.1), lokales STT-Gate aus".to_string(),
                (true, "hybrid") => format!("openWakeWord (hey_jarvis_v0.1) + lokales STT-Gate als Fallback; Neustarts {}", self.wake_restarts),
                (true, "stt") => "STT-Gate aktiv (openWakeWord geladen, aber deaktiviert)".to_string(),
                (true, _) => "openWakeWord + lokales STT-Gate aktiv".to_string(),
                (false, _) => "openWakeWord nicht geladen – lokales STT-Gate aktiv (kontrollierte Wiederherstellung)".to_string(),
            },
            restarts: self.wake_restarts,
            last_restart_ms: self.wake_last_restart_ms,
            recovery_pending: self.wake_restart_pending,
        };
        let voice_id = match &self.deps.voice_id {
            Some(service) => service.status(),
            None => self.voice_id_fallback.clone(),
        };
        let mut echo = self.echo.snapshot();
        echo.half_duplex_engaged = self.cfg.voice.echo_half_duplex
            && self.state == VoiceState::Speaking
            && self.active_turn.is_some();
        if echo.half_duplex_engaged {
            echo.state = "half_duplex".to_string();
        }
        self.echo.set_half_duplex_engaged(echo.half_duplex_engaged);
        let echo_mode_resolved = self.echo_mode.clone();
        let settings = self.build_settings_view();
        let calibration = self.calibration_status_snapshot();
        let vad_info = vad_info_for(&self.cfg);
        let performance = self.deps.tts.performance();
        let turn_count = self.turn_counter;
        let input_info = self.deps.input.info();
        let output_info = self.deps.sink.info();
        let stt_provider = self.deps.stt.info();
        let tts_provider = self.deps.tts.info();
        let brain_provider = self.deps.brain.info();
        let stt_health = if stt_provider.mock { json!({ "ok": true, "mock": true }) } else { self.deps.stt.health() };
        let tts_health = if tts_provider.mock { json!({ "ok": true, "mock": true }) } else { self.deps.tts.health() };
        let brain_health = if brain_provider.mock { json!({ "ok": true, "mock": true }) } else { self.deps.brain.health() };
        let input_status = self.deps.input.status();
        let output_status = self.deps.sink.status();
        let platform_input = input_info.backend == "cpal-wasapi";
        let platform_output = output_info.backend == "cpal-wasapi";
        let stt_ok = stt_health.get("ok").and_then(|v| v.as_bool()).unwrap_or(true);
        let tts_ok = tts_health.get("ok").and_then(|v| v.as_bool()).unwrap_or(true);
        let brain_ok = brain_health.get("ok").and_then(|v| v.as_bool()).unwrap_or(true);
        let wake_expected = self.cfg.wake.engine != "stt";
        let wake_alive = self.deps.wake.as_ref().map(|w| w.alive()).unwrap_or(!wake_expected);
        let wake_ok = wake_alive && !self.wake_restart_pending;
        let input_ok = input_status.get("ok").and_then(|v| v.as_bool()).unwrap_or(true)
            && (!platform_input || input_info.live);
        let output_ok = output_status.get("ok").and_then(|v| v.as_bool()).unwrap_or(true)
            && (!platform_output || output_info.live);
        let healthy = stt_ok && tts_ok && brain_ok && wake_ok && input_ok && output_ok;
        let stt_worker = stt_health.get("worker").cloned().unwrap_or_else(|| stt_health.clone());
        let tts_worker = tts_health.get("worker").cloned().unwrap_or(Value::Null);
        let stt_recovering = stt_worker.get("recovering").and_then(|v| v.as_bool()).unwrap_or(false);
        let tts_recovering = tts_worker.get("recovering").and_then(|v| v.as_bool()).unwrap_or(false);
        let components = json!({
            "stt": {
                "ok": stt_ok,
                "provider": stt_provider.provider,
                "model": stt_provider.model,
                "mock": stt_provider.mock,
                "recovering": stt_recovering,
                "worker": stt_worker,
            },
            "tts": {
                "ok": tts_ok,
                "provider": tts_provider.provider,
                "model": tts_provider.model,
                "mock": tts_provider.mock,
                "recovering": tts_recovering,
                "worker": tts_worker,
                "kokoro": tts_health.get("kokoro").cloned().unwrap_or(Value::Null),
                "pocket": tts_health.get("pocket").cloned().unwrap_or(Value::Null),
                "fallback": tts_health.get("fallback").cloned().unwrap_or(Value::Null),
                "fallbackReason": tts_health.get("fallbackReason").cloned().unwrap_or(Value::Null),
            },
            "brain": {
                "ok": brain_ok,
                "provider": brain_provider.provider,
                "model": brain_provider.model,
                "mock": brain_provider.mock,
                "health": brain_health,
            },
            "wake": {
                "ok": wake_ok,
                "alive": wake_alive,
                "available": self.deps.wake.is_some(),
                "engine": self.cfg.wake.engine,
                "detail": wake.detail,
            },
            "audio_input": {
                "ok": input_ok,
                "device": input_info.device,
                "backend": input_info.backend,
                "live": input_info.live,
                "status": input_status,
            },
            "audio_output": {
                "ok": output_ok,
                "device": output_info.device,
                "backend": output_info.backend,
                "live": output_info.live,
                "status": output_status,
            },
            "voice_engine": {
                "ok": true,
                "state": state.as_str(),
                "mode": mode.as_str(),
                "diagLogPath": diag::path(),
            },
            "echo": {
                "ok": true,
                "enabled": echo.enabled,
                "engine": echo.engine,
                "mode": echo_mode_resolved,
                "state": echo.state,
                "halfDuplex": echo.half_duplex,
                "halfDuplexEngaged": echo.half_duplex_engaged,
                "erleDb": echo.erle_db,
                "measuredSuppressionDb": echo.measured_suppression_db,
                "delayMs": echo.delay_ms,
                "referenceActive": echo.reference_active,
                "rejectedBargeIns": echo.rejected_barge_ins,
            },
        });
        self.shared.update_status(|s| {
            s.input = input_info;
            s.output = output_info;
            s.healthy = healthy;
            s.components = components;
            s.diag_log_path = diag::path();
            s.state = state;
            s.mode = mode;
            s.detail = detail;
            s.listen_mode = listen_mode;
            s.turn_id = turn_id;
            s.tts_busy = tts_busy;
            s.playback_active = playback_active;
            s.capturing = capturing;
            s.ptt_down = ptt_down;
            s.hands_free = hands_free;
            s.wake_word = wake_word;
            s.muted = muted;
            s.barge_in = barge_in;
            s.followup_ms = followup_ms;
            s.followup_remaining_ms = followup_remaining_ms;
            s.volume = volume;
            s.tts_speed = tts_speed;
            s.wake = wake;
            s.voice_id = voice_id;
            s.echo = echo;
            s.settings = settings;
            s.vad = vad_info;
            s.calibration = calibration;
            s.performance = performance;
            s.turn_count = turn_count;
            s.updated_ms = now_ms();
        });
    }

    fn set_state(&mut self, state: VoiceState, detail: impl Into<String>) {
        let previous = self.state;
        self.state = state;
        self.detail = detail.into();
        let turn_id = self.current_turn_id();
        diag::info(
            "state",
            &format!(
                "{} -> {} ({}): {}",
                previous.as_str(),
                state.as_str(),
                turn_id.clone().unwrap_or_else(|| "-".to_string()),
                self.detail
            ),
        );
        self.shared.diag.log_event(
            "state",
            json!({
                "from": previous.as_str(),
                "to": state.as_str(),
                "turnId": turn_id,
                "detail": self.detail,
            }),
        );
        // CA07-D4B: publish the state transition and its broadcast seq under
        // one lock, so a snapshot at the boundary cannot see this state before
        // its event seq nor include it without the seq.
        let _guard = self.shared.events_lock.lock().unwrap_or_else(|e| e.into_inner());
        self.refresh_status_meta();
        let detail = self.detail.clone();
        let event = self.shared.emit_locked(
            "voice.state",
            json!({
                "state": state.as_str(),
                "detail": detail,
                "mode": self.mode.as_str(),
                "listenMode": self.listen_mode(),
                "turnId": self.current_turn_id(),
                "capturing": self.capture_active,
                "muted": self.muted,
                "followupRemainingMs": self.wake_followup_until.map(|t| t.saturating_duration_since(Instant::now()).as_millis() as u64),
            }),
        );
        self.shared.update_status(|s| {
            s.updated_ms = event.ts_ms;
        });
    }

    fn emit_error(&self, err: &VoiceError, context: &str) {
        self.emit_error_with_turn(err, context, self.current_turn_id());
    }

    fn emit_error_with_turn(&self, err: &VoiceError, context: &str, turn_id: Option<String>) {
        let short: String = err.message.chars().take(200).collect();
        diag::error(
            "engine",
            &format!(
                "context={} code={} retryable={} turn={} message={}",
                context,
                err.code,
                err.retryable,
                turn_id.clone().unwrap_or_else(|| "-".to_string()),
                short
            ),
        );
        self.shared.emit(
            "voice.error",
            json!({
                "code": err.code,
                "message": err.message,
                "retryable": err.retryable,
                "context": context,
                "turnId": turn_id,
            }),
        );
    }

    fn next_deadline(&self) -> Option<Instant> {
        let mut deadline: Option<Instant> = None;
        let mut merge = |t: Option<Instant>| {
            if let Some(t) = t {
                deadline = Some(match deadline {
                    Some(cur) => cur.min(t),
                    None => t,
                });
            }
        };
        merge(self.pending_interrupt_at.map(|(t, _)| t));
        merge(self.wake_followup_until);
        merge(self.enrolling_until);
        merge(Some(self.last_audio_check + Duration::from_millis(1000)));
        if self.calibration_fast_tick() {
            merge(Some(Instant::now() + Duration::from_millis(100)));
        }
        deadline
    }

    fn handle_timers(&mut self) {
        let now = Instant::now();
        if now.duration_since(self.last_audio_check) >= Duration::from_millis(1000) {
            self.last_audio_check = now;
            self.platform_device_tick();
        }
        if let Some((at, epoch)) = self.pending_interrupt_at {
            if now >= at && epoch == self.interrupt_epoch {
                self.pending_interrupt_at = None;
                if self.state == VoiceState::Interrupted {
                    let base = self.base_idle_state();
                    self.buffer_active = false;
                    self.buffer.clear();
                    self.vad.reset_utterance();
                    self.set_state(base, "Bereit nach Unterbrechung");
                    self.sync_capture();
                }
            }
        }
        if let Some(at) = self.enrolling_until {
            if now >= at {
                self.finalize_enroll();
            }
        }
        if let Some(at) = self.wake_followup_until {
            if now >= at && self.active_turn.is_none() && !self.buffer_active {
                let was_state = self.state;
                if was_state == VoiceState::FollowUp || was_state == VoiceState::Listening {
                    self.wake_followup_until = None;
                    self.buffer_origin = if self.wake_gate_mode() {
                        ListenOrigin::WakeGate
                    } else {
                        ListenOrigin::Direct
                    };
                    self.vad.reset_utterance();
                    let base = self.base_idle_state();
                    let detail = if was_state == VoiceState::FollowUp {
                        "Gesprächsfenster abgelaufen"
                    } else {
                        "Wake-Word-Zeitfenster abgelaufen"
                    };
                    self.set_state(base, detail);
                    self.sync_capture();
                }
            }
        }
        // V06C-EARLY: wizard deadlines, 5-minute inactivity, device change,
        // echo probe / acoustic test timeouts and periodic live events.
        self.calibration_tick(now);
    }

    /// V05B-HF01: true when the selected device (or any device for an empty
    /// selection) is currently enumerable. Used to wait for USB re-plug.
    fn device_present(&self, output: bool, query: &str) -> bool {
        let devices = match list_audio_devices() {
            Ok(value) => value,
            Err(_) => return false,
        };
        let key = if output { "outputs" } else { "inputs" };
        let names: Vec<String> = devices
            .get(key)
            .and_then(|v| v.as_array())
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| item.as_str().map(|s| s.to_string()))
                    .collect()
            })
            .unwrap_or_default();
        let q = query.trim().to_lowercase();
        if q.is_empty() {
            !names.is_empty()
        } else {
            names.iter().any(|name| name.to_lowercase().contains(&q))
        }
    }

    /// V05B-HF01: detect sidecar exits/restarts and publish real recovery events.
    fn emit_worker_health_events(&mut self) {
        let stt_health = self.deps.stt.health();
        let tts_health = self.deps.tts.health();
        let stt_ok = stt_health.get("ok").and_then(|v| v.as_bool()).unwrap_or(true);
        let stt_restarts = stt_health
            .pointer("/worker/restarts")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        let tts_ok = tts_health.get("ok").and_then(|v| v.as_bool()).unwrap_or(true);
        let tts_restarts = tts_health
            .pointer("/worker/restarts")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        if let Some((prev_stt_ok, prev_stt_restarts, prev_tts_ok, prev_tts_restarts)) = self.last_worker_snapshot {
            if prev_stt_ok && !stt_ok {
                self.shared.emit(
                    "voice.worker",
                    json!({
                        "component": "stt-tts-sidecar",
                        "status": "restarting",
                        "restarts": stt_restarts,
                        "detail": stt_health.pointer("/worker/lastError").and_then(|v| v.as_str()).unwrap_or("Spracherkennungs-Sidecar faellt aus – Neustart laeuft"),
                    }),
                );
                diag::warn("worker", "STT/Piper-Sidecar nicht bereit – automatische Wiederherstellung");
            }
            if (!prev_stt_ok && stt_ok) || stt_restarts > prev_stt_restarts {
                self.shared.emit(
                    "voice.recovery",
                    json!({
                        "component": "stt-tts-sidecar",
                        "recovered": stt_ok,
                        "restarts": stt_restarts,
                        "detail": if stt_ok { "Sidecar neu gestartet und bereit" } else { "Sidecar-Neustart laeuft" },
                    }),
                );
                if stt_ok {
                    diag::info("worker", &format!("STT/Piper-Sidecar wiederhergestellt (Neustarts: {stt_restarts})"));
                }
            }
            if prev_tts_ok && !tts_ok {
                self.shared.emit(
                    "voice.worker",
                    json!({
                        "component": "tts-sidecar",
                        "status": "restarting",
                        "restarts": tts_restarts,
                        "detail": "TTS-Seite faellt aus – Fallback/Neustart laeuft",
                    }),
                );
            }
            if (!prev_tts_ok && tts_ok) || tts_restarts > prev_tts_restarts {
                self.shared.emit(
                    "voice.recovery",
                    json!({
                        "component": "tts-sidecar",
                        "recovered": tts_ok,
                        "restarts": tts_restarts,
                        "detail": if tts_ok { "TTS-Seite wieder bereit" } else { "TTS-Wiederherstellung laeuft" },
                    }),
                );
            }
        }
        self.last_worker_snapshot = Some((stt_ok, stt_restarts, tts_ok, tts_restarts));
    }

    /// V05B-HF01: periodic audio/device and worker health supervision.
    fn platform_device_tick(&mut self) {
        let mut changed = false;
        if self.deps.input.info().backend == "cpal-wasapi" {
            let status = self.deps.input.status();
            let ok = status.get("ok").and_then(|v| v.as_bool()).unwrap_or(true)
                && self.deps.input.info().live;
            if !ok {
                let requested = self.cfg.audio.input_device.clone();
                if self.device_present(false, &requested) {
                    match build_platform_input(&requested) {
                        Ok(new_input) => {
                            self.deps.input.stop();
                            self.capture_active = false;
                            self.deps.input = new_input;
                            self.audio_input_down_logged = false;
                            self.echo.reset_adaptive();
                            self.reset_echo_tracking();
                            let info = self.deps.input.info();
                            diag::info("audio-input", &format!("Mikrofon wiederhergestellt: {}", info.device));
                            self.shared.emit(
                                "voice.recovery",
                                json!({
                                    "component": "audio-input",
                                    "recovered": true,
                                    "device": info.device,
                                    "detail": format!("Mikrofon wieder verbunden: {}", info.device),
                                }),
                            );
                            let output = self.deps.sink.info();
                            self.shared.emit(
                                "voice.devices",
                                json!({
                                    "phase": "recovered",
                                    "input": info,
                                    "output": output,
                                    "detail": format!("Mikrofon wieder verbunden: {}", info.device),
                                }),
                            );
                            changed = true;
                        }
                        Err(err) => {
                            if !self.audio_input_down_logged {
                                self.audio_input_down_logged = true;
                                diag::error("audio-input", &format!("Mikrofon-Wiederherstellung fehlgeschlagen: {}", err.message));
                            }
                        }
                    }
                } else if !self.audio_input_down_logged {
                    self.audio_input_down_logged = true;
                    diag::warn(
                        "audio-input",
                        &format!(
                            "Mikrofon nicht verfuegbar ({}); warte auf erneutes Anschliessen",
                            if requested.is_empty() { "Standard/INZONE H3" } else { &requested }
                        ),
                    );
                    self.shared.emit(
                        "voice.worker",
                        json!({
                            "component": "audio-input",
                            "status": "exited",
                            "detail": "Mikrofon nicht gefunden (abgezogen?)",
                        }),
                    );
                }
            } else if self.audio_input_down_logged {
                self.audio_input_down_logged = false;
                changed = true;
            }
        }
        if self.deps.sink.info().backend == "cpal-wasapi" {
            let status = self.deps.sink.status();
            let ok = status.get("ok").and_then(|v| v.as_bool()).unwrap_or(true)
                && self.deps.sink.info().live;
            if !ok {
                let requested = self.cfg.audio.output_device.clone();
                if self.device_present(true, &requested) {
                    match build_platform_output(&requested) {
                        Ok(new_sink) => {
                            new_sink.attach_echo(self.echo.clone());
                            let old = std::mem::replace(&mut self.deps.sink, new_sink);
                            old.stop();
                            self.audio_output_down_logged = false;
                            let info = self.deps.sink.info();
                            self.echo_mode = resolve_echo_mode(&self.cfg.voice.echo_mode, &info.device);
                            self.echo.apply_settings(&self.cfg.voice, &self.echo_mode);
                            self.echo.reset_adaptive();
                            self.reset_echo_tracking();
                            diag::info("audio-output", &format!("Ausgabe wiederhergestellt: {}", info.device));
                            self.shared.emit(
                                "voice.recovery",
                                json!({
                                    "component": "audio-output",
                                    "recovered": true,
                                    "device": info.device,
                                    "detail": format!("Ausgabe wieder verbunden: {}", info.device),
                                }),
                            );
                            let input = self.deps.input.info();
                            self.shared.emit(
                                "voice.devices",
                                json!({
                                    "phase": "recovered",
                                    "input": input,
                                    "output": info,
                                    "detail": format!("Ausgabe wieder verbunden: {}", info.device),
                                }),
                            );
                        }
                        Err(err) => {
                            if !self.audio_output_down_logged {
                                self.audio_output_down_logged = true;
                                diag::error("audio-output", &format!("Ausgabe-Wiederherstellung fehlgeschlagen: {}", err.message));
                            }
                        }
                    }
                } else if !self.audio_output_down_logged {
                    self.audio_output_down_logged = true;
                    diag::warn(
                        "audio-output",
                        &format!(
                            "Ausgabegeraet nicht verfuegbar ({}); warte auf erneutes Anschliessen",
                            if requested.is_empty() { "Standard/INZONE H3" } else { &requested }
                        ),
                    );
                    self.shared.emit(
                        "voice.worker",
                        json!({
                            "component": "audio-output",
                            "status": "exited",
                            "detail": "Ausgabegeraet nicht gefunden (abgezogen?)",
                        }),
                    );
                }
            } else if self.audio_output_down_logged {
                self.audio_output_down_logged = false;
            }
        }
        if changed {
            self.sync_capture();
        }
        self.emit_worker_health_events();
        self.supervise_wake_worker();
        self.refresh_status_meta();
    }

    /// V06B-HF01: detect a dead wake worker and restart it with bounded
    /// exponential backoff. Success is reported as voice.recovery; failure
    /// keeps the local STT gate active and schedules another attempt.
    fn supervise_wake_worker(&mut self) {
        if self.cfg.wake.engine == "stt" || self.mode == VoiceMode::Offline {
            return;
        }
        if self.wake_restart_pending {
            return;
        }
        let alive = self.deps.wake.as_ref().map(|w| w.alive()).unwrap_or(false);
        if alive {
            self.wake_next_restart_at = None;
            return;
        }
        let now = Instant::now();
        if let Some(at) = self.wake_next_restart_at {
            if now < at {
                return;
            }
        }
        let opts = match self.deps.wake.as_ref() {
            Some(worker) => worker.options(),
            None => WakeWorkerOptions {
                python: self.cfg.wake_python(),
                script: self.cfg.wake_worker_script(),
                models_dir: self.cfg.wake_model_dir(),
                threshold: self.cfg.wake.effective_threshold(),
                warmup_frames: 5,
            },
        };
        self.wake_restart_pending = true;
        let next_restarts = self.wake_restarts + 1;
        diag::warn(
            "wake-worker",
            &format!("Wake-Worker nicht aktiv – kontrollierter Neustart Versuch {}", next_restarts),
        );
        self.shared.emit(
            "voice.worker",
            json!({
                "component": "wake-worker",
                "status": "restarting",
                "restarts": next_restarts,
                "detail": "Wake-Worker beendet – kontrollierter Neustart laeuft",
            }),
        );
        let tx = self.update_tx.clone();
        tokio::spawn(async move {
            let result = WakeWorker::spawn(opts).await;
            let _ = tx.send(TurnUpdate::WakeRestarted { result }).await;
        });
    }

    fn switch_input_device(&mut self, requested: &str) -> VoiceResult<Value> {
        let requested = requested.trim().to_string();
        if requested == self.cfg.audio.input_device {
            return Ok(json!({ "ok": true, "changed": false, "device": self.deps.input.info().device }));
        }
        if self.deps.input.info().backend != "cpal-wasapi" {
            self.cfg.audio.input_device = requested;
            return Ok(json!({
                "ok": true,
                "hotSwapped": false,
                "device": self.deps.input.info().device,
                "detail": "Test-/Dateieingabe bleibt aktiv; Einstellung gespeichert"
            }));
        }
        if !self.device_present(false, &requested) {
            return Err(VoiceError::new(
                "device_not_found",
                format!("Mikrofon nicht gefunden: '{}'", if requested.is_empty() { "Standard" } else { &requested }),
            ));
        }
        let new_input = build_platform_input(&requested)?;
        let was_capturing = self.capture_active;
        self.deps.input.stop();
        self.capture_active = false;
        self.deps.input = new_input;
        self.cfg.audio.input_device = requested.clone();
        self.audio_input_down_logged = false;
        self.echo.reset_adaptive();
        self.reset_echo_tracking();
        let info = self.deps.input.info();
        if was_capturing || self.auto_capture_allowed() {
            self.sync_capture();
        }
        diag::info("audio", &format!("Mikrofon live gewechselt: {} ({})", info.device, info.backend));
        let output = self.deps.sink.info();
        self.shared.emit(
            "voice.devices",
            json!({
                "phase": "switched",
                "input": info,
                "output": output,
                "detail": format!("Mikrofon: {}", info.device),
            }),
        );
        self.refresh_status_meta();
        Ok(json!({ "ok": true, "hotSwapped": true, "device": info.device }))
    }

    fn switch_output_device(&mut self, requested: &str) -> VoiceResult<Value> {
        let requested = requested.trim().to_string();
        if requested == self.cfg.audio.output_device {
            return Ok(json!({ "ok": true, "changed": false, "device": self.deps.sink.info().device }));
        }
        if self.deps.sink.info().backend != "cpal-wasapi" {
            self.cfg.audio.output_device = requested;
            return Ok(json!({
                "ok": true,
                "hotSwapped": false,
                "device": self.deps.sink.info().device,
                "detail": "Testausgabe bleibt aktiv; Einstellung gespeichert"
            }));
        }
        let new_sink = build_platform_output(&requested)?;
        new_sink.attach_echo(self.echo.clone());
        let old = std::mem::replace(&mut self.deps.sink, new_sink);
        old.stop();
        self.cfg.audio.output_device = requested.clone();
        self.audio_output_down_logged = false;
        let info = self.deps.sink.info();
        self.echo_mode = resolve_echo_mode(&self.cfg.voice.echo_mode, &info.device);
        self.echo.apply_settings(&self.cfg.voice, &self.echo_mode);
        self.echo.reset_adaptive();
        self.reset_echo_tracking();
        diag::info("audio", &format!("Ausgabegeraet live gewechselt: {} ({})", info.device, info.backend));
        let input = self.deps.input.info();
        self.shared.emit(
            "voice.devices",
            json!({
                "phase": "switched",
                "input": input,
                "output": info,
                "detail": format!("Ausgabe: {}", info.device),
            }),
        );
        self.refresh_status_meta();
        Ok(json!({ "ok": true, "hotSwapped": true, "device": info.device }))
    }

    async fn handle_command(&mut self, cmd: EngineCommand) {
        match cmd {
            EngineCommand::PttStart => self.on_ptt_start(),
            EngineCommand::PttStop => self.on_ptt_stop(),
            EngineCommand::Interrupt => self.on_interrupt(),
            EngineCommand::SetMode(mode) => {
                self.on_set_mode(mode);
                // V05B: Gaming/Offline release the Pocket worker and use the
                // resource-saving Piper profile; Normal restores the configured profile.
                let performance_profile = match mode {
                    VoiceMode::Gaming => "gaming".to_string(),
                    VoiceMode::Offline => "eco".to_string(),
                    VoiceMode::Normal => self.cfg.performance.profile.clone(),
                };
                let runtime = TtsRuntime {
                    engine: self.cfg.tts.engine.clone(),
                    voice_profile: self.cfg.tts.voice_profile.clone(),
                    performance_profile,
                    speed: self.cfg.tts.speed,
                    voice_speeds: self.cfg.tts.voice_speeds.clone(),
                };
                let _ = self.deps.tts.configure(&runtime).await;
                self.refresh_status_meta();
            }
            EngineCommand::SetHandsFree(enabled) => self.on_set_hands_free(enabled),
            EngineCommand::SetWakeWord(enabled) => self.on_set_wake_word(enabled),
            EngineCommand::SetMuted(muted) => self.on_set_muted(muted),
            EngineCommand::EnrollVoiceId { duration_ms } => self.on_enroll_voice_id(duration_ms, true),
            EngineCommand::EnrollVoiceIdConsent { duration_ms, consent } => {
                self.on_enroll_voice_id(duration_ms, consent)
            }
            EngineCommand::DeleteVoiceId => self.on_delete_voice_id(),
            EngineCommand::UpdateSettings(patch) => self.on_update_settings(patch).await,
            EngineCommand::ResetVoiceSettings => self.on_reset_voice_settings().await,
            EngineCommand::AskText { text } => self.on_ask_text(text),
            EngineCommand::ReleaseTts { reply } => {
                // Resource lifecycle only: a turn waiting for the LLM owns no TTS work.
                // The provider refuses atomically if a synthesis is in flight and makes a
                // later one wait, so the engine loop stays free during the unload.
                if self.tts_busy() || self.playback_active() {
                    let _ = reply.send(None);
                } else {
                    let tts = self.deps.tts.clone();
                    tokio::spawn(async move {
                        let _ = reply.send(tts.release_gpu_models().await);
                    });
                }
            }
            EngineCommand::RefreshStatus(slot) => {
                self.emit_worker_health_events();
                self.refresh_status_meta();
                let status = self.shared.status.read().unwrap().clone();
                if let Some(tx) = slot.lock().unwrap().take() {
                    let _ = tx.send(status);
                }
            }
            EngineCommand::CalibrationStart { consent, save_opt_in, use_standard_phrases, reply } => {
                let result = self.on_calibration_start(consent, save_opt_in, use_standard_phrases);
                let _ = reply.send(result);
            }
            EngineCommand::CalibrationStep { action, reply } => {
                let result = self.on_calibration_step(&action);
                let _ = reply.send(result);
            }
            EngineCommand::CalibrationApply { target, adopt_steps, reply } => {
                let result = self.on_calibration_apply(&target, adopt_steps.as_deref());
                let _ = reply.send(result);
            }
            EngineCommand::CalibrationDeleteSession { reply } => {
                let result = self.on_calibration_delete_session();
                let _ = reply.send(result);
            }
            EngineCommand::CalibrationDeleteProfile { confirm, reply } => {
                let result = self.on_calibration_delete_profile(confirm);
                let _ = reply.send(result);
            }
            EngineCommand::CalibrationReset { scope, confirm, reply } => {
                let result = self.on_calibration_reset(&scope, confirm);
                let _ = reply.send(result);
            }
            EngineCommand::AcousticStart { preset, source, reply } => {
                let result = self.on_acoustic_start(&preset, &source);
                let _ = reply.send(result);
            }
            EngineCommand::AcousticAbort { reply } => {
                let result = self.on_acoustic_abort();
                let _ = reply.send(result);
            }
            EngineCommand::Shutdown => {}
        }
    }

    fn on_ptt_start(&mut self) {
        if self.calibration_exclusive() {
            let err = VoiceError::new("calib_busy", "Kalibrierung oder Testmodus laeuft – Push-to-Talk ist pausiert");
            self.emit_error(&err, "ptt_start");
            return;
        }
        if self.mode == VoiceMode::Offline {
            let err = VoiceError::offline("Offline-Modus: Push-to-Talk ist deaktiviert");
            self.emit_error(&err, "ptt_start");
            return;
        }
        if self.muted {
            let err = VoiceError::new("muted", "Mikrofon ist stummgeschaltet – zuerst Stummschaltung aufheben");
            self.emit_error(&err, "ptt_start");
            return;
        }
        if self.ptt_down {
            return;
        }
        if self.enrolling_until.is_some() {
            self.enrolling_until = None;
            self.buffer.clear();
        }
        self.pending_interrupt_at = None;
        self.interrupt_epoch += 1;
        self.echo.stop_playback();
        self.echo_suppressed_ms = 0;
        self.echo_reject_logged = false;
        let had_active = self.abort_active_turn("ptt_barge_in");
        if had_active {
            self.set_state(VoiceState::Interrupted, "Unterbrochen durch Push-to-Talk");
        }
        self.wake_followup_until = None;
        self.barge_turn = false;
        self.ptt_down = true;
        self.buffer_active = true;
        self.buffer_origin = ListenOrigin::Ptt;
        self.buffer.clear();
        self.clear_pre_roll();
        self.reset_barge();
        self.barge_guard_until = None;
        self.vad.reset_utterance();
        self.wake_worker_reset();
        self.set_state(VoiceState::Listening, "Push-to-Talk aktiv");
        self.sync_capture();
    }

    fn on_ptt_stop(&mut self) {
        if !self.ptt_down {
            return;
        }
        self.ptt_down = false;
        if self.buffer_active && self.buffer_origin == ListenOrigin::Ptt && self.state == VoiceState::Listening {
            self.finalize_listening_buffer("ptt_stop");
        } else {
            self.sync_capture();
            self.refresh_status_meta();
        }
    }

    fn on_interrupt(&mut self) {
        if self.state == VoiceState::Offline {
            return;
        }
        if self.state == VoiceState::FollowUp && self.active_turn.is_none() {
            self.wake_followup_until = None;
            self.buffer_origin = if self.wake_gate_mode() { ListenOrigin::WakeGate } else { ListenOrigin::Direct };
            self.vad.reset_utterance();
            self.set_state(self.base_idle_state(), "Gesprächsfenster beendet");
            self.sync_capture();
            return;
        }
        let interrupt_start = Instant::now();
        self.echo.stop_playback();
        self.echo_suppressed_ms = 0;
        self.echo_reject_logged = false;
        let interrupt_turn_id = self.active_turn.as_ref().map(|t| t.turn_id.clone());
        let had_active = self.abort_active_turn("interrupt");
        let stop_latency_ms = interrupt_start.elapsed().as_secs_f64() * 1000.0;
        let was_listening = self.state == VoiceState::Listening;
        if !had_active && !was_listening {
            return;
        }
        self.shared.emit(
            "voice.interrupt",
            json!({
                "phase": "stopped",
                "turnId": interrupt_turn_id,
                "hadActiveTurn": had_active,
                "latencyMs": round3(stop_latency_ms),
            }),
        );
        self.ptt_down = false;
        self.barge_turn = false;
        self.wake_followup_until = None;
        self.buffer_active = false;
        self.buffer.clear();
        self.clear_pre_roll();
        self.reset_barge();
        self.vad.reset_utterance();
        self.sync_capture();
        self.interrupt_epoch += 1;
        let epoch = self.interrupt_epoch;
        self.set_state(VoiceState::Interrupted, "Unterbrochen");
        let hold = Duration::from_millis(self.cfg.voice.interrupted_hold_ms);
        self.pending_interrupt_at = Some((Instant::now() + hold, epoch));
    }

    fn on_set_mode(&mut self, mode: VoiceMode) {
        if self.calibration_exclusive() {
            self.abort_calibration_activity(now_utc_ms(), "Moduswechsel");
        }
        if self.mode == mode && self.state == self.base_idle_state() && self.active_turn.is_none() {
            self.refresh_status_meta();
            return;
        }
        self.mode = mode;
        self.shared.clear_conversation();
        self.pending_interrupt_at = None;
        self.interrupt_epoch += 1;
        self.wake_followup_until = None;
        self.enrolling_until = None;
        self.buffer_active = false;
        self.buffer.clear();
        self.clear_pre_roll();
        self.reset_barge();
        self.barge_turn = false;
        self.barge_guard_until = None;
        self.wake_worker_reset();
        match mode {
            VoiceMode::Offline => {
                self.abort_active_turn("mode_offline");
                self.ptt_down = false;
                self.vad.reset_utterance();
                self.sync_capture();
                self.set_state(VoiceState::Offline, "Offline-Modus: keine Aufnahme, keine Ausgabe");
            }
            VoiceMode::Gaming => {
                self.abort_active_turn("mode_gaming");
                self.ptt_down = false;
                self.vad.reset_utterance();
                self.sync_capture();
                self.set_state(VoiceState::Gaming, "Gaming-Modus: minimale Ressourcen, nur Push-to-Talk");
            }
            VoiceMode::Normal => {
                self.vad.reset_utterance();
                if self.muted {
                    self.set_state(VoiceState::Muted, "Mikrofon stummgeschaltet");
                } else {
                    self.buffer_origin = if self.wake_gate_mode() { ListenOrigin::WakeGate } else { ListenOrigin::Direct };
                    self.set_state(VoiceState::Idle, "Bereit");
                }
                self.sync_capture();
            }
        }
        self.shared.emit(
            "voice.mode",
            json!({ "mode": mode.as_str(), "state": self.state.as_str() }),
        );
    }

    fn on_set_hands_free(&mut self, enabled: bool) {
        self.cfg.voice.hands_free = enabled;
        if self.hands_free == enabled {
            return;
        }
        self.hands_free = enabled;
        self.wake_followup_until = None;
        self.wake_worker_reset();
        let listening_direct = self.state == VoiceState::Listening
            && self.buffer_origin != ListenOrigin::Ptt
            && self.active_turn.is_none();
        if !enabled && listening_direct {
            self.buffer_active = false;
            self.buffer.clear();
            self.clear_pre_roll();
            self.vad.reset_utterance();
            let base = self.base_idle_state();
            self.buffer_origin = if self.wake_gate_mode() { ListenOrigin::WakeGate } else { ListenOrigin::Direct };
            self.set_state(base, if self.wake_word { "Wake-Word aktiv (lokales STT-Gate)" } else { "Hands-free deaktiviert" });
        } else if self.state == VoiceState::FollowUp && !self.auto_capture_allowed() {
            let base = self.base_idle_state();
            self.set_state(base, "Hands-free deaktiviert");
        } else {
            if enabled {
                self.buffer_origin = if self.wake_gate_mode() { ListenOrigin::WakeGate } else { ListenOrigin::Direct };
            }
            let detail = if enabled {
                if self.wake_word { "Freihand aktiv: Wake-Word, danach Gesprächsfenster" } else { "Hands-free aktiv: VAD hoert zu" }
            } else if self.wake_word {
                "Wake-Word aktiv (lokales STT-Gate)"
            } else {
                "Hands-free deaktiviert"
            };
            let state = self.state;
            self.set_state(state, detail);
        }
        self.sync_capture();
    }

    fn on_set_wake_word(&mut self, enabled: bool) {
        self.cfg.voice.wake_word = enabled;
        if self.wake_word == enabled {
            return;
        }
        self.wake_word = enabled;
        self.wake_followup_until = None;
        self.wake_worker_reset();
        let listening_followup = self.state == VoiceState::Listening
            && self.buffer_origin != ListenOrigin::Ptt
            && self.active_turn.is_none();
        if !enabled && listening_followup {
            self.buffer_active = false;
            self.buffer.clear();
            self.clear_pre_roll();
            self.vad.reset_utterance();
            let base = self.base_idle_state();
            self.buffer_origin = if self.wake_gate_mode() { ListenOrigin::WakeGate } else { ListenOrigin::Direct };
            self.set_state(base, if self.hands_free { "Hands-free aktiv: VAD hoert zu" } else { "Wake-Word deaktiviert" });
        } else if self.state == VoiceState::FollowUp && !self.auto_capture_allowed() {
            let base = self.base_idle_state();
            self.set_state(base, "Wake-Word deaktiviert");
        } else {
            if enabled {
                self.buffer_origin = if self.wake_gate_mode() { ListenOrigin::WakeGate } else { ListenOrigin::Direct };
            }
            let detail = if enabled { "Wake-Word aktiv (openWakeWord + lokales STT-Gate)" } else { "Wake-Word deaktiviert" };
            let state = self.state;
            self.set_state(state, detail);
        }
        self.sync_capture();
    }

    fn on_set_muted(&mut self, muted: bool) {
        if self.muted == muted {
            return;
        }
        self.muted = muted;
        self.wake_followup_until = None;
        self.wake_worker_reset();
        if muted {
            if self.calibration_exclusive() {
                self.abort_calibration_activity(now_utc_ms(), "Mikrofon stummgeschaltet");
            }
            self.abort_active_turn("muted");
            self.ptt_down = false;
            self.buffer_active = false;
            self.buffer.clear();
            self.clear_pre_roll();
            self.enrolling_until = None;
            self.reset_barge();
            self.barge_turn = false;
            self.barge_guard_until = None;
            self.vad.reset_utterance();
            if self.mode != VoiceMode::Offline {
                self.buffer_origin = ListenOrigin::Direct;
                self.set_state(VoiceState::Muted, "Mikrofon stummgeschaltet");
            } else {
                self.refresh_status_meta();
            }
        } else if self.mode != VoiceMode::Offline && self.state == VoiceState::Muted {
            self.buffer_origin = if self.wake_gate_mode() { ListenOrigin::WakeGate } else { ListenOrigin::Direct };
            let base = self.base_idle_state();
            self.set_state(base, "Mikrofon wieder aktiv");
        }
        self.sync_capture();
        self.shared.emit(
            "voice.muted",
            json!({ "muted": muted, "state": self.state.as_str() }),
        );
    }

    fn on_wake_score(&mut self, wake: WakeScore) {
        if self.calibration_exclusive() || !self.should_feed_wake() {
            return;
        }
        let threshold = self.cfg.wake.effective_threshold();
        if wake.score < threshold {
            return;
        }
        self.wake_worker_reset();
        diag::info(
            "wake",
            &format!(
                "path=openwakeword score={:.3} threshold={:.3} infer_ms={:.1} frame={}",
                wake.score, threshold, wake.infer_ms, wake.frame
            ),
        );
        self.shared.diag.log_event(
            "wake",
            json!({
                "path": "openwakeword",
                "matched": true,
                "score": wake.score,
                "threshold": threshold,
                "inferMs": wake.infer_ms,
                "frame": wake.frame,
            }),
        );
        self.shared.emit(
            "voice.wake",
            json!({
                "matched": true,
                "engine": "openwakeword",
                "phrase": self.cfg.voice.wake_phrases.first().cloned().unwrap_or_else(|| "hey jarvis".to_string()),
                "score": wake.score,
                "threshold": threshold,
                "inferMs": wake.infer_ms,
                "hasCommand": false,
            }),
        );
        let window_ms = self.cfg.voice.wake_followup_ms.max(1_500);
        self.wake_followup_until = Some(Instant::now() + Duration::from_millis(window_ms));
        self.buffer_active = false;
        self.buffer.clear();
        self.clear_pre_roll();
        self.buffer_origin = ListenOrigin::Direct;
        self.vad.reset_utterance();
        self.set_state(VoiceState::Listening, "Wake-Word erkannt – hoere zu");
        self.sync_capture();
    }

    fn should_feed_wake(&self) -> bool {
        self.deps.wake.is_some()
            && self.mode == VoiceMode::Normal
            && self.wake_word
            && !self.muted
            && self.cfg.wake.engine != "stt"
            && self.state == VoiceState::Idle
            && self.wake_followup_until.is_none()
            && self.active_turn.is_none()
            && self.enrolling_until.is_none()
            && !self.calibration_exclusive()
    }

    async fn on_update_settings(&mut self, mut patch: SettingsPatch) {
        let restart_required = false;
        let mut device_switch = json!({});
        if let Some(v) = patch.tts_speed {
            self.cfg.tts.speed = v.clamp(0.5, 2.0);
        }
        if let Some(v) = patch.volume {
            self.cfg.voice.volume = v.clamp(0.0, 2.0);
        }
        if let Some(v) = patch.wake_sensitivity {
            self.cfg.wake.sensitivity = v.clamp(0.0, 1.0);
        }
        if let Some(v) = patch.followup_ms {
            self.cfg.voice.wake_followup_ms = v.min(120_000);
        }
        if let Some(v) = &patch.wake_phrases {
            let cleaned: Vec<String> = v
                .iter()
                .map(|s| s.trim().to_lowercase())
                .filter(|s| !s.is_empty())
                .collect();
            if !cleaned.is_empty() {
                self.cfg.voice.wake_phrases = cleaned;
            }
        }
        if let Some(v) = &patch.wake_engine {
            if matches!(v.as_str(), "hybrid" | "openwakeword" | "stt") {
                self.cfg.wake.engine = v.clone();
                self.wake_worker_reset();
                if self.cfg.wake.engine == "stt" && self.state == VoiceState::Listening && self.buffer_origin != ListenOrigin::Ptt {
                    // Keep listening window; the STT gate is handled on the next utterance.
                }
            }
        }
        if let Some(v) = patch.voice_id_enabled {
            self.cfg.voice_id.enabled = v;
            if let Some(service) = &self.deps.voice_id {
                service.set_enabled(v);
            } else {
                self.voice_id_fallback.enabled = v;
            }
        }
        if let Some(v) = patch.voice_id_threshold {
            let t = v.clamp(0.5, 1.0);
            self.cfg.voice_id.threshold = t;
            if let Some(service) = &self.deps.voice_id {
                service.set_threshold(t);
            } else {
                self.voice_id_fallback.threshold = t;
            }
        }
        if let Some(v) = &patch.input_device {
            match self.switch_input_device(v) {
                Ok(info) => device_switch["input"] = info,
                Err(err) => {
                    self.emit_error(&err, "device_switch_input");
                    device_switch["input"] = json!({ "ok": false, "code": err.code, "message": err.message });
                    patch.input_device = None;
                }
            }
        }
        if let Some(v) = &patch.output_device {
            match self.switch_output_device(v) {
                Ok(info) => device_switch["output"] = info,
                Err(err) => {
                    self.emit_error(&err, "device_switch_output");
                    device_switch["output"] = json!({ "ok": false, "code": err.code, "message": err.message });
                    patch.output_device = None;
                }
            }
        }
        if let Some(v) = patch.hands_free {
            self.on_set_hands_free(v);
        }
        if let Some(v) = patch.wake_word {
            self.on_set_wake_word(v);
        }
        if let Some(v) = patch.muted {
            self.on_set_muted(v);
        }
        if let Some(v) = &patch.voice_profile {
            if voice_profiles::is_known_profile_or_auto(v) {
                self.cfg.tts.voice_profile = v.clone();
            }
        }
        if let Some(v) = &patch.voice_speeds {
            self.cfg.tts.voice_speeds = v
                .iter()
                .filter(|(k, s)| {
                    voice_profiles::is_known_profile_or_auto(k)
                        && k.as_str() != "auto"
                        && (0.5..=2.0).contains(*s)
                })
                .map(|(k, s)| (k.clone(), *s))
                .collect();
        }
        if let Some(v) = patch.sentence_pause_ms {
            self.cfg.tts.base_sentence_pause_ms = v.min(600);
        }
        if let Some(entries) = &patch.pronunciation_entries {
            if let Ok(valid) = pronunciation::validate_custom_entries(entries) {
                self.cfg.tts.pronunciation_entries = valid;
            }
        }
        if let Some(v) = &patch.performance_profile {
            if let Some(profile) = crate::performance::PerformanceProfile::parse(v) {
                self.cfg.performance.profile = profile.as_str().to_string();
            }
        }
        // V05B-HF02: live echo protection settings.
        if let Some(v) = &patch.echo_mode {
            if matches!(v.as_str(), "auto" | "headset" | "speaker" | "off") {
                self.cfg.voice.echo_mode = v.clone();
                let output_device = self.deps.sink.info().device;
                self.echo_mode = resolve_echo_mode(v, &output_device);
                self.echo.reset_adaptive();
                self.reset_echo_tracking();
            }
        }
        if let Some(v) = patch.echo_cancellation {
            self.cfg.voice.echo_cancellation = v;
        }
        if let Some(v) = patch.echo_half_duplex {
            self.cfg.voice.echo_half_duplex = v;
        }
        if let Some(v) = patch.echo_residual_margin_db {
            self.cfg.voice.echo_residual_margin_db = v.clamp(-12.0, 12.0);
        }
        if patch.echo_mode.is_some() || patch.echo_cancellation.is_some() || patch.echo_half_duplex.is_some() || patch.echo_residual_margin_db.is_some() {
            self.echo.apply_settings(&self.cfg.voice, &self.echo_mode);
            self.reset_echo_tracking();
            self.echo.clear_decision_counters();
            let echo = self.echo.snapshot();
            diag::info(
                "echo",
                &format!(
                    "Echo-Einstellung aktiv: mode={} cancellation={} half_duplex={} margin={:.1}dB state={}",
                    echo.mode, echo.enabled, echo.half_duplex, echo.residual_margin_db, echo.state
                ),
            );
            self.shared.emit(
                "voice.echo",
                json!({
                    "phase": "settings",
                    "mode": echo.mode,
                    "enabled": echo.enabled,
                    "halfDuplex": echo.half_duplex,
                    "residualMarginDb": echo.residual_margin_db,
                    "state": echo.state,
                }),
            );
        }
        let mut persisted = self.persisted.clone();
        persisted.update_from_patch(&patch);
        if let Some(path) = self.cfg.settings_path() {
            if let Err(err) = persisted.save(&path) {
                self.emit_error(&err, "settings_save");
            } else {
                self.persisted = persisted;
            }
        } else {
            self.persisted = persisted;
        }
        let runtime = TtsRuntime {
            engine: self.cfg.tts.engine.clone(),
            voice_profile: self.cfg.tts.voice_profile.clone(),
            performance_profile: self.cfg.performance.profile.clone(),
            speed: self.cfg.tts.speed,
            voice_speeds: self.cfg.tts.voice_speeds.clone(),
        };
        // Apply the TTS runtime change before publishing the status, so
        // /v1/voice/performance and /v1/voice/status never show the previous
        // voice/performance profile.
        let _ = self.deps.tts.configure(&runtime).await;
        self.refresh_status_meta();
        self.shared.emit(
            "voice.settings",
            json!({
                "restartRequired": restart_required,
                "settings": self.build_settings_view(),
                "deviceSwitch": device_switch,
            }),
        );
    }

    async fn on_reset_voice_settings(&mut self) {
        let default_profile = pronunciation::default_voice_profile().to_string();
        self.cfg.tts.voice_profile = default_profile.clone();
        self.cfg.tts.speed = 1.0;
        self.cfg.tts.voice_speeds.clear();
        self.cfg.tts.base_sentence_pause_ms = pronunciation::DEFAULT_SENTENCE_PAUSE_MS;
        self.cfg.tts.pronunciation_entries.clear();
        let mut persisted = self.persisted.clone();
        persisted.voice_profile = Some(default_profile);
        persisted.tts_speed = Some(1.0);
        persisted.voice_speeds = Some(std::collections::BTreeMap::new());
        persisted.sentence_pause_ms = Some(pronunciation::DEFAULT_SENTENCE_PAUSE_MS);
        persisted.pronunciation_entries = Some(Vec::new());
        if let Some(path) = self.cfg.settings_path() {
            if let Err(err) = persisted.save(&path) {
                self.emit_error(&err, "settings_reset");
            } else {
                self.persisted = persisted;
            }
        } else {
            self.persisted = persisted;
        }
        let runtime = TtsRuntime {
            engine: self.cfg.tts.engine.clone(),
            voice_profile: self.cfg.tts.voice_profile.clone(),
            performance_profile: self.cfg.performance.profile.clone(),
            speed: self.cfg.tts.speed,
            voice_speeds: self.cfg.tts.voice_speeds.clone(),
        };
        let _ = self.deps.tts.configure(&runtime).await;
        self.refresh_status_meta();
        self.shared.emit(
            "voice.settings",
            json!({
                "restartRequired": false,
                "reset": true,
                "settings": self.build_settings_view(),
            }),
        );
    }

    fn on_enroll_voice_id(&mut self, duration_ms: u32, consent: bool) {
        if !consent {
            let err = VoiceError::new(
                "voiceid_consent_required",
                "Voice-ID verlangt ausdrueckliche Zustimmung (consent=true); nur lokales Komfortmerkmal, keine Sicherheitsauthentifizierung",
            );
            self.emit_error(&err, "voiceid_enroll");
            return;
        }
        if self.mode == VoiceMode::Offline {
            let err = VoiceError::offline("Offline-Modus: Stimme kann nicht eingelernt werden");
            self.emit_error(&err, "voiceid_enroll");
            return;
        }
        if self.muted {
            let err = VoiceError::new("muted", "Mikrofon ist stummgeschaltet – zum Einlernen zuerst Stummschaltung aufheben");
            self.emit_error(&err, "voiceid_enroll");
            return;
        }
        let Some(service) = self.deps.voice_id.clone() else {
            let err = VoiceError::new("voiceid_unavailable", "Voice-ID ist nur mit lokalem Sidecar verfuegbar");
            self.emit_error(&err, "voiceid_enroll");
            return;
        };
        if !service.status().available {
            let err = VoiceError::new(
                "voiceid_unavailable",
                "Voice-ID-Modell fehlt: python voice-engine/scripts/fetch-models.py --manifest voice-engine/models/manifest-v03.json",
            );
            self.emit_error(&err, "voiceid_enroll");
            return;
        }
        if self.enrolling_until.is_some() {
            return;
        }
        let dur = if duration_ms == 0 {
            self.cfg.voice_id.enroll_ms
        } else {
            duration_ms.clamp(2_000, 15_000)
        };
        self.abort_active_turn("enroll");
        self.ptt_down = false;
        self.wake_followup_until = None;
        self.buffer_active = false;
        self.buffer.clear();
        self.clear_pre_roll();
        self.pending_interrupt_at = None;
        self.interrupt_epoch += 1;
        self.wake_worker_reset();
        self.vad.reset_utterance();
        self.enrolling_until = Some(Instant::now() + Duration::from_millis(dur as u64));
        self.shared.emit(
            "voice.voiceid",
            json!({ "phase": "enroll_start", "durationMs": dur }),
        );
        self.set_state(VoiceState::Listening, "Stimmprofil: bitte einen Satz sprechen");
        self.sync_capture();
    }

    fn finalize_enroll(&mut self) {
        self.enrolling_until = None;
        let pcm = std::mem::take(&mut self.buffer);
        self.buffer_active = false;
        self.vad.reset_utterance();
        let Some(service) = self.deps.voice_id.clone() else {
            return;
        };
        let seconds = pcm.len() as f64 / TARGET_SAMPLE_RATE as f64;
        if seconds < 1.5 {
            self.shared.emit(
                "voice.voiceid",
                json!({ "phase": "enroll_error", "code": "too_short", "message": "Aufnahme zu kurz (mindestens 1,5 s)" }),
            );
            self.set_state(self.base_idle_state(), "Stimmprofil: Aufnahme zu kurz");
            self.sync_capture();
            return;
        }
        self.set_state(self.base_idle_state(), "Stimmprofil wird berechnet");
        let tx = self.update_tx.clone();
        tokio::spawn(async move {
            let result = service.enroll(&pcm).await;
            let _ = tx
                .send(TurnUpdate::VoiceIdResult { action: "enroll".to_string(), result })
                .await;
        });
        self.sync_capture();
    }

    fn on_delete_voice_id(&mut self) {
        let Some(service) = self.deps.voice_id.clone() else {
            let err = VoiceError::new("voiceid_unavailable", "Voice-ID ist nur mit lokalem Sidecar verfuegbar");
            self.emit_error(&err, "voiceid_delete");
            return;
        };
        let tx = self.update_tx.clone();
        tokio::spawn(async move {
            let result = service.delete().await;
            let _ = tx
                .send(TurnUpdate::VoiceIdResult { action: "delete".to_string(), result })
                .await;
        });
    }

    fn on_ask_text(&mut self, text: String) {
        if self.calibration_exclusive() {
            let err = VoiceError::new("calib_busy", "Kalibrierung oder Testmodus laeuft – Text-Eingabe ist pausiert");
            self.emit_error(&err, "ask_text");
            return;
        }
        if self.state == VoiceState::Offline {
            let err = VoiceError::offline("Offline-Modus: Text-Eingabe ist deaktiviert");
            self.emit_error(&err, "ask_text");
            return;
        }
        let trimmed = text.trim().to_string();
        if trimmed.is_empty() {
            let err = VoiceError::new("invalid_text", "Text-Eingabe ist leer");
            self.emit_error(&err, "ask_text");
            return;
        }
        let provider = ProviderInfo {
            id: "api-text".to_string(),
            provider: "api-text".to_string(),
            model: Some("injected-text-input".to_string()),
            mock: false,
            note: Some("Text-Eingabe ueber HTTP (/v1/voice/ask), kein Mikrofon/STT".to_string()),
        };
        let pre = SttResult {
            text: trimmed,
            provider,
            latency_ms: 0.0,
            audio_ms: 0.0,
        };
        let preempted_turn = self.active_turn.as_ref().map(|t| t.turn_id.clone());
        let preempt_start = Instant::now();
        if let Some(old_id) = &preempted_turn {
            self.shared.emit(
                "voice.turn",
                json!({ "phase": "preempted", "turnId": old_id, "reason": "new_text_input" }),
            );
        }
        let preempted_actual = self.start_turn(Vec::new(), 0.0, "api".to_string(), Some(pre));
        if let Some(old_id) = preempted_actual.or(preempted_turn) {
            self.shared.emit(
                "voice.barge_in",
                json!({
                    "phase": "preempted",
                    "turnId": old_id,
                    "stopLatencyMs": round3(preempt_start.elapsed().as_secs_f64() * 1000.0),
                }),
            );
        }
    }

    fn abort_active_turn(&mut self, reason: &str) -> bool {
        let Some(turn) = self.active_turn.take() else {
            return false;
        };
        // V06B-HF02: keep the generated answer available for follow-up questions
        // even when playback is interrupted before TTS finishes.
        self.shared.commit_pending_turn();
        turn.cancel.cancel();
        let cancel_t_ms = diag::now_ms();
        turn.join.abort();
        // V06B-HF04: clear both engine queue and AEC render queue before the
        // T5 event; T4 is the brain/TTS cancel timestamp just above.
        self.deps.sink.stop();
        self.echo.stop_playback();
        // CA07-D2: a stopped turn that had audio in flight ends playback explicitly.
        self.shared.playback_cancelled(&turn.turn_id);
        let echo_info = self.echo.snapshot();
        self.shared.diag.log_event(
            "cancel",
            json!({
                "turnId": turn.turn_id,
                "reason": reason,
                "tMs": cancel_t_ms,
                "state": self.state.as_str(),
                "bargeRunMs": self.barge.run_ms(),
                "decision": echo_info.last_decision,
                "residualDbfs": echo_info.residual_dbfs,
                "rawDbfs": echo_info.mic_dbfs,
                "referenceDbfs": echo_info.reference_dbfs,
                "baselineDbfs": self.echo_residual_baseline_db,
                "erleDb": echo_info.erle_db,
                "delayMs": echo_info.delay_ms,
            }),
        );
        self.shared.diag.log_event(
            "queue_cleared",
            json!({
                "turnId": turn.turn_id,
                "reason": reason,
                "tMs": diag::now_ms(),
                "engineQueueCleared": true,
                "echoRenderQueueCleared": true,
            }),
        );
        // V06B-HF04: keep the live STT/brain/TTS/audio progress of the line.
        let mut metrics = turn
            .progress
            .lock()
            .map(|m| m.clone())
            .unwrap_or_else(|_| self.new_partial_metrics(&turn.turn_id));
        metrics.interrupted = true;
        metrics.outcome = "cancelled".to_string();
        metrics.total_ms = Some(elapsed_ms(turn.started));
        metrics.error = Some(reason.to_string());
        let event = self.shared.emit(
            "voice.turn",
            json!({
                "phase": "cancelled",
                "turnId": turn.turn_id,
                "reason": reason,
            }),
        );
        let _ = event;
        self.record_metrics(metrics);
        self.echo_suppressed_ms = 0;
        self.echo_reject_logged = false;
        self.reset_barge();
        self.barge_guard_until = None;
        true
    }

    fn new_partial_metrics(&self, turn_id: &str) -> TurnMetrics {
        let stt = self.deps.stt.info();
        let tts = self.deps.tts.info();
        let brain = self.deps.brain.info();
        let mut m = TurnMetrics::new(turn_id, self.mode, &stt, &tts, &brain);
        m.mode = self.mode.as_str().to_string();
        m
    }

    fn record_metrics(&mut self, metrics: TurnMetrics) {
        diag::info(
            "turn",
            &format!(
                "ende turn={} outcome={} interrupted={} total_ms={:.1} stt_ms={} brain_first_delta_ms={} tts_first_frame_ms={} frames={} audio_ms={:.1} error={}",
                metrics.turn_id,
                metrics.outcome,
                metrics.interrupted,
                metrics.total_ms.unwrap_or(0.0),
                metrics.stt_ms.map(|v| format!("{v:.1}")).unwrap_or_else(|| "-".to_string()),
                metrics.brain_first_delta_ms.map(|v| format!("{v:.1}")).unwrap_or_else(|| "-".to_string()),
                metrics.tts_first_frame_ms.map(|v| format!("{v:.1}")).unwrap_or_else(|| "-".to_string()),
                metrics.audio_frames,
                metrics.tts_audio_ms,
                metrics.error.clone().unwrap_or_else(|| "-".to_string())
            ),
        );
        self.last_metrics = Some(metrics.clone());
        self.recent_metrics.push(metrics.clone());
        while self.recent_metrics.len() > 16 {
            self.recent_metrics.remove(0);
        }
        self.shared.diag.log_event(
            "turn_end",
            json!({
                "turnId": metrics.turn_id,
                "outcome": metrics.outcome,
                "interrupted": metrics.interrupted,
                "totalMs": metrics.total_ms,
                "sttMs": metrics.stt_ms,
                "ttsFirstFrameMs": metrics.tts_first_frame_ms,
                "audioMs": metrics.tts_audio_ms,
                "audioFrames": metrics.audio_frames,
                "error": metrics.error,
            }),
        );
        let _guard = self.shared.events_lock.lock().unwrap_or_else(|e| e.into_inner());
        let event = self.shared.emit_locked("voice.metrics", serde_json::to_value(&metrics).unwrap_or(Value::Null));
        let _ = event;
        let recent = self.recent_metrics.clone();
        self.shared.update_status(|s| {
            s.last_metrics = Some(metrics.clone());
            s.recent_metrics = recent;
        });
    }

    // ------------------------------------------------------------ audio path

    fn reset_barge(&mut self) {
        self.barge.reset();
        self.barge_start = None;
        self.barge_phrase_frames = 0;
        self.barge_phrase_idle_frames = 0;
        self.barge_vad_was_candidate = false;
        self.barge_decision_logged = None;
    }

    fn clear_pre_roll(&mut self) {
        self.pre_roll.clear();
        self.guard_pre_roll.clear();
        self.pre_roll_boost_until = None;
    }

    fn pre_roll_boosted(&self, now: Instant) -> bool {
        self.pre_roll_boost_until.map(|t| now < t).unwrap_or(false)
    }

    fn push_pre_roll_with_limit(&mut self, frame: &[f32], limit: usize) {
        self.pre_roll.push_back(frame.to_vec());
        let limit = limit.max(1);
        while self.pre_roll.len() > limit {
            self.pre_roll.pop_front();
        }
    }

    fn push_pre_roll(&mut self, frame: &[f32]) {
        let now = Instant::now();
        let limit = if self.pre_roll_boosted(now) {
            self.pre_roll_boost_max_frames.max(self.pre_roll_max_frames)
        } else {
            self.pre_roll_max_frames
        };
        self.push_pre_roll_with_limit(frame, limit);
    }

    fn push_guard_pre_roll(&mut self, frame: &[f32]) {
        self.guard_pre_roll.push_back(frame.to_vec());
        while self.guard_pre_roll.len() > self.guard_pre_roll_max_frames {
            self.guard_pre_roll.pop_front();
        }
    }

    /// V06B-HF04: speech that begins during the post-speech echo guard must not
    /// lose its onset. The guard stores frames in a separate ring; when the
    /// guard ends, these frames are prepended to the live pre-roll and the ring
    /// stays wide long enough for VAD SpeechStart to consume them.
    fn promote_guard_pre_roll(&mut self, now: Instant) {
        if self.guard_pre_roll.is_empty() {
            return;
        }
        for frame in self.guard_pre_roll.drain(..) {
            self.pre_roll.push_back(frame);
        }
        while self.pre_roll.len() > self.pre_roll_boost_max_frames {
            self.pre_roll.pop_front();
        }
        let hold_ms = self.cfg.vad.speech_start_ms as u64
            + 2 * self.cfg.audio.frame_ms as u64
            + 300;
        self.pre_roll_boost_until = Some(now + Duration::from_millis(hold_ms));
    }

    fn take_pre_roll_buffer(&mut self) -> Vec<f32> {
        self.pre_roll_boost_until = None;
        self.guard_pre_roll.clear();
        let mut out = Vec::new();
        for frame in self.pre_roll.drain(..) {
            out.extend_from_slice(&frame);
        }
        out
    }

    /// V06B-HF04: keep only the newest `keep_frames` of the barge-in pre-roll
    /// (whole phrase plus a short lead before its onset).
    fn take_pre_roll_suffix(&mut self, keep_frames: usize) -> Vec<f32> {
        let keep = keep_frames.max(1);
        let excess = self.pre_roll.len().saturating_sub(keep);
        for _ in 0..excess {
            self.pre_roll.pop_front();
        }
        self.take_pre_roll_buffer()
    }

    /// V05B-HF02: decide whether a VAD barge-in candidate is genuine near-end
    /// speech or own TTS echo. AEC3 cleans the capture path; here we require
    /// the residual to stand above the active playback reference plus margin.
    /// V06B-HF01: decide whether a VAD barge-in candidate is genuine near-end
    /// speech or own TTS echo. AEC3 cleans the capture path; with the render
    /// reference fed by the real output callback, the residual echo floor is
    /// learned during echo-only frames and near-end speech must exceed it by a
    /// double-talk margin. The classic reference comparison is still accepted.
    fn echo_barge_allowed(&mut self, echo: &EchoFrame, vad_candidate: bool, vad_probability: f32, raw_dbfs: f32, recent_ref_dbfs: f32) -> bool {
        let speaking = self.state == VoiceState::Speaking;
        if !speaking {
            self.echo.note_decision("allow");
            self.echo_suppressed_ms = 0;
            self.echo_reject_logged = false;
            return vad_candidate;
        }
        let frame_ms = self.cfg.audio.frame_ms;
        let aec_active = self.cfg.voice.echo_cancellation && self.echo_mode != "off";
        // Headset-only raw double-talk fallback (existing V04 regression test).
        let raw_fallback = aec_active
            && self.echo_mode == "headset"
            && echo.reference_active
            && raw_dbfs >= echo.reference_dbfs + 3.0
            && raw_dbfs >= -35.0;
        let near_candidate = vad_candidate || raw_fallback;
        if self.cfg.voice.echo_half_duplex {
            self.echo.note_decision("half_duplex");
            if !near_candidate {
                self.echo_suppressed_ms = 0;
                self.echo_reject_logged = false;
                return false;
            }
            self.echo_suppressed_ms = self.echo_suppressed_ms.saturating_add(frame_ms);
            if self.echo_suppressed_ms >= self.cfg.vad.barge_in_min_ms && !self.echo_reject_logged {
                self.echo_reject_logged = true;
                self.echo.note_rejected_barge_in();
                let info = self.echo.snapshot();
                let _ = self.shared.emit(
                    "voice.echo",
                    json!({
                        "phase": "barge_in_suppressed",
                        "reason": "half_duplex",
                        "halfDuplex": true,
                        "residualDbfs": echo.residual_dbfs,
                        "referenceDbfs": echo.reference_dbfs,
                        "rejectedBargeIns": info.rejected_barge_ins,
                    }),
                );
                diag::info("echo", "Halbduplex: Barge-in-Kandidat waehrend Sprachausgabe ignoriert");
            }
            return false;
        }
        let baseline_db = self.echo_residual_baseline_db;
        let measured_suppression_now = self.echo.snapshot().measured_suppression_db as f32;
        let floor_details = adaptive_floor_details(baseline_db, recent_ref_dbfs, measured_suppression_now as f64);
        let adaptive_floor_db = floor_details.floor_db;
        let tail_active = self
            .echo_tail_guard_until
            .map(|t| Instant::now() < t)
            .unwrap_or(false);
        let measured_suppression_db = self.echo.snapshot().measured_suppression_db;
        let (allowed, decision) = if aec_active {
            aec_barge_decision(
                self.echo_mode == "headset",
                echo.reference_active,
                echo.residual_dbfs,
                echo.reference_dbfs,
                recent_ref_dbfs,
                raw_dbfs,
                vad_candidate,
                baseline_db,
                measured_suppression_db,
                tail_active,
                self.cfg.voice.echo_residual_margin_db,
            )
        } else {
            // Legacy level guard when AEC is disabled.
            let attenuation_db = if self.cfg.voice.echo_attenuation_db >= 0.0 {
                self.cfg.voice.echo_attenuation_db
            } else {
                match self.echo_mode.as_str() {
                    "headset" => 35.0,
                    "speaker" => 12.0,
                    _ => 0.0,
                }
            };
            let playback_db = self.shared.playback_dbfs();
            let dynamic_floor = playback_db - attenuation_db;
            let base_floor = if self.echo_mode == "speaker" {
                self.cfg.voice.echo_guard_db
            } else {
                -100.0
            };
            let ok = raw_dbfs >= dynamic_floor.max(base_floor);
            (ok, if ok { "allow_no_reference" } else { "suppress_echo" })
        };
        let mut allowed = allowed;
        let mut decision = decision;
        if allowed && echo.reference_active {
            // V06B-HF02: reject AEC leak/glitch frames. If the microphone signal
            // in the last 300 ms is still strongly correlated with the delayed
            // playback reference, the energy is TTS echo even when AEC3
            // transiently fails to cancel it.
            // V06B-HF04: require BOTH the raw signal and the AEC3-cleaned signal
            // to correlate with the reference. If AEC3 removed the echo from the
            // cleaned residual (the signal actually used for STT/VAD), a high raw
            // correlation alone must not reject genuine near-end speech.
            let raw_ring: Vec<f32> = self.echo_corr_raw.iter().copied().collect();
            let ref_ring: Vec<f32> = self.echo_corr_ref.iter().copied().collect();
            let clean_ring: Vec<f32> = self.echo_corr_clean.iter().copied().collect();
            let raw_corr = raw_reference_correlation(&raw_ring, &ref_ring);
            let clean_corr = raw_reference_correlation(&clean_ring, &ref_ring);
            self.last_raw_correlation = raw_corr;
            self.last_clean_correlation = clean_corr;
            let raw_value = raw_corr.unwrap_or(0.0);
            let clean_value = clean_corr.unwrap_or(0.0);
            if raw_value >= 0.35 && clean_value >= 0.35 {
                let decision_before = decision;
                allowed = false;
                decision = "suppress_echo_correlated";
                diag::info(
                    "echo",
                    &format!(
                        "Barge-in-Kandidat als Echo verworfen: raw-ref-correlation={raw_value:.2} clean-ref-correlation={clean_value:.2} residual={:.1}dBFS raw={:.1}dBFS ref={:.1}dBFS decision_before={decision_before}",
                        echo.residual_dbfs, echo.raw_dbfs, echo.reference_dbfs,
                    ),
                );
            }
        }
        self.echo.note_decision(decision);
        // V06B-HF02: the classic AEC double-talk decision (residual above the
        // active reference + margin) is valid near-end evidence even when the
        // VAD probability dips inside a short word like "Stopp". Do not discard
        // such frames solely because vad_candidate flickers off.
        if allowed && (near_candidate || decision == "allow") {
            self.echo_suppressed_ms = 0;
            self.echo_reject_logged = false;
            return true;
        }
        if !near_candidate {
            self.echo_suppressed_ms = 0;
            self.echo_reject_logged = false;
            return false;
        }
        if allowed {
            self.echo_suppressed_ms = 0;
            self.echo_reject_logged = false;
            true
        } else {
            let first_in_streak = self.echo_suppressed_ms == 0;
            self.echo_suppressed_ms = self.echo_suppressed_ms.saturating_add(frame_ms);
            if first_in_streak {
                let info = self.echo.snapshot();
                let barge_run_ms = self.barge.run_ms();
                let barge_span_frames = self.barge.span_frames();
                let echo_state = info.state.clone();
                self.shared.diag.log_event(
                    "barge_rejected_onset",
                    json!({
                        "turnId": self.current_turn_id(),
                        "decision": decision,
                        "suppressedMs": self.echo_suppressed_ms,
                        "vadProbability": vad_probability,
                        "residualDbfs": echo.residual_dbfs,
                        "rawDbfs": echo.raw_dbfs,
                        "referenceDbfs": echo.reference_dbfs,
                        "referenceActive": echo.reference_active,
                        "recentRefDbfs": recent_ref_dbfs,
                        "baselineDbfs": baseline_db,
                        "adaptiveFloorDbfs": adaptive_floor_db,
                        "floorBaselineTermDb": floor_details.baseline_term_db,
                        "floorProjectedTermDb": floor_details.projected_term_db,
                        "measuredSuppressionDb": info.measured_suppression_db,
                        "echoState": echo_state,
                        "nearEndSuspected": echo.near_end_suspected,
                        "tailActive": tail_active,
                        "erleDb": info.erle_db,
                        "delayMs": info.delay_ms,
                        "rawCorrelation": self.last_raw_correlation,
                        "cleanCorrelation": self.last_clean_correlation,
                        "bargeRunMs": barge_run_ms,
                        "bargeSpanFrames": barge_span_frames,
                    }),
                );
                diag::info(
                    "echo",
                    &format!(
                        "Barge-in-Kandidat abgelehnt (Beginn): residual={:.1}dBFS raw={:.1}dBFS ref={:.1}dBFS recent_ref={:.1}dBFS baseline={:?} floor={:.1}dB floor_baseline={:?} floor_projected={:.1}dB measured_suppression={:.1}dB vad_prob={:.2} decision={} tail={} ref_active={} raw_corr={:?} clean_corr={:?} barge_run_ms={} barge_span_frames={}",
                        echo.residual_dbfs, echo.raw_dbfs, echo.reference_dbfs, recent_ref_dbfs, baseline_db, adaptive_floor_db, floor_details.baseline_term_db, floor_details.projected_term_db, info.measured_suppression_db, vad_probability, decision, tail_active, echo.reference_active, self.last_raw_correlation, self.last_clean_correlation, barge_run_ms, barge_span_frames
                    ),
                );
            }
            if self.echo_suppressed_ms >= self.cfg.vad.barge_in_min_ms && !self.echo_reject_logged {
                self.echo_reject_logged = true;
                self.echo.note_rejected_barge_in();
                let info = self.echo.snapshot();
                let barge_run_ms = self.barge.run_ms();
                let barge_span_frames = self.barge.span_frames();
                let echo_state = info.state.clone();
                let raw_corr = self.last_raw_correlation;
                let clean_corr = self.last_clean_correlation;
                let suppressed_ms = self.echo_suppressed_ms;
                let _ = self.shared.emit(
                    "voice.echo",
                    json!({
                        "phase": "barge_in_suppressed",
                        "reason": decision,
                        "halfDuplex": false,
                        "residualDbfs": echo.residual_dbfs,
                        "referenceDbfs": echo.reference_dbfs,
                        "referenceActive": echo.reference_active,
                        "recentRefDbfs": recent_ref_dbfs,
                        "adaptiveFloorDbfs": adaptive_floor_db,
                        "floorBaselineTermDb": floor_details.baseline_term_db,
                        "floorProjectedTermDb": floor_details.projected_term_db,
                        "baselineDbfs": baseline_db,
                        "micDbfs": echo.raw_dbfs,
                        "echoSuppressionDb": echo.echo_suppression_db,
                        "measuredSuppressionDb": info.measured_suppression_db,
                        "erleDb": info.erle_db,
                        "delayMs": info.delay_ms,
                        "suppressedMs": suppressed_ms,
                        "vadProbability": vad_probability,
                        "tailActive": tail_active,
                        "bargeRunMs": barge_run_ms,
                        "bargeSpanFrames": barge_span_frames,
                        "rejectedBargeIns": info.rejected_barge_ins,
                    }),
                );
                diag::info(
                    "echo",
                    &format!(
                        "Barge-in-Kandidat durch Echo-Schutz verworfen: residual={:.1}dBFS ref={:.1}dBFS baseline={:?} floor={:.1}dB decision={} erle={:.1}dB delay={}ms suppressed_ms={} vad_prob={:.2} raw={:.1}dBFS recent_ref={:.1}dBFS floor_baseline={:?} floor_projected={:.1}dB measured_suppression={:.1}dB tail={} ref_active={} raw_corr={:?} clean_corr={:?} barge_run_ms={} barge_span_frames={}",
                        echo.residual_dbfs, echo.reference_dbfs, baseline_db, adaptive_floor_db, decision, info.erle_db, info.delay_ms, suppressed_ms, vad_probability, echo.raw_dbfs, recent_ref_dbfs, floor_details.baseline_term_db, floor_details.projected_term_db, info.measured_suppression_db, tail_active, echo.reference_active, raw_corr, clean_corr, barge_run_ms, barge_span_frames
                    ),
                );
                self.shared.diag.log_event(
                    "barge_suppressed",
                    json!({
                        "turnId": self.current_turn_id(),
                        "decision": decision,
                        "suppressedMs": suppressed_ms,
                        "vadProbability": vad_probability,
                        "residualDbfs": echo.residual_dbfs,
                        "referenceDbfs": echo.reference_dbfs,
                        "referenceActive": echo.reference_active,
                        "rawDbfs": echo.raw_dbfs,
                        "baselineDbfs": baseline_db,
                        "adaptiveFloorDbfs": adaptive_floor_db,
                        "floorBaselineTermDb": floor_details.baseline_term_db,
                        "floorProjectedTermDb": floor_details.projected_term_db,
                        "recentRefDbfs": recent_ref_dbfs,
                        "measuredSuppressionDb": info.measured_suppression_db,
                        "echoState": echo_state,
                        "nearEndSuspected": echo.near_end_suspected,
                        "tailActive": tail_active,
                        "erleDb": info.erle_db,
                        "delayMs": info.delay_ms,
                        "rawCorrelation": raw_corr,
                        "cleanCorrelation": clean_corr,
                        "bargeRunMs": barge_run_ms,
                        "bargeSpanFrames": barge_span_frames,
                        "rejectedBargeIns": info.rejected_barge_ins,
                    }),
                );
            }
            false
        }
    }

    fn reset_echo_tracking(&mut self) {
        self.echo_residual_baseline_db = None;
        self.echo_recent_ref_db.clear();
        self.echo_corr_raw.clear();
        self.echo_corr_ref.clear();
        self.echo_corr_clean.clear();
        self.last_raw_correlation = None;
        self.last_clean_correlation = None;
        self.echo_last_reference_active = false;
        self.echo_tail_guard_until = None;
        // V06B-HF02: after any AEC reset (device recovery/settings change)
        // during an active turn the canceller must re-converge; do not accept
        // barge-in frames during the same short guard used after turn start.
        if self.active_turn.is_some() {
            let guard = Duration::from_millis(self.cfg.voice.barge_guard_ms.max(100));
            self.barge_guard_until = Some(Instant::now() + guard);
        }
    }

    /// V06B-HF02: write one diagnostics frame row (no-op when disabled).
    #[allow(clippy::too_many_arguments)]
    fn log_diag_frame(
        &self,
        raw: &[f32],
        echo: &EchoFrame,
        vad: Option<&crate::vad::VadFrame>,
        decision: &str,
        post_speech_guard: bool,
        state_override: Option<&str>,
        turn_override: Option<&str>,
    ) {
        if !self.shared.diag.is_active() {
            return;
        }
        let info = self.echo.snapshot();
        let turn_id = turn_override
            .map(|s| s.to_string())
            .or_else(|| self.current_turn_id());
        let state = state_override.unwrap_or_else(|| self.state.as_str());
        self.shared.diag.log_frame(&FrameDiag {
            raw,
            clean: &echo.clean,
            reference: &echo.reference,
            raw_dbfs: echo.raw_dbfs,
            residual_dbfs: echo.residual_dbfs,
            reference_dbfs: echo.reference_dbfs,
            recent_ref_dbfs: self.echo_recent_ref_db.iter().copied().fold(-100.0_f32, f32::max),
            echo_suppression_db: echo.echo_suppression_db,
            reference_active: echo.reference_active,
            near_end_suspected: echo.near_end_suspected,
            bypassed: echo.bypassed,
            vad_candidate: vad.map(|v| v.speech_candidate).unwrap_or(false),
            vad_in_speech: vad.map(|v| v.in_speech).unwrap_or(false),
            vad_probability: vad.map(|v| v.probability).unwrap_or(0.0),
            state,
            turn_id: turn_id.as_deref(),
            decision,
            baseline_db: self.echo_residual_baseline_db,
            barge_run_ms: self.barge.run_ms(),
            playback_dbfs: self.shared.playback_dbfs(),
            post_speech_guard,
            erle_db: info.erle_db,
            measured_suppression_db: info.measured_suppression_db,
            echo_state: &info.state,
            delay_ms: info.delay_ms,
        });
    }

    fn handle_audio_frame(&mut self, frame: Vec<f32>) {
        if !self.capture_active || self.mode == VoiceMode::Offline || self.muted {
            return;
        }
        if frame.is_empty() {
            return;
        }
        let frame_ms = self.cfg.audio.frame_ms;
        let now = Instant::now();

        // V05B-HF02: raw mic level for the UI, AEC3-cleaned signal for VAD,
        // wake, buffers and barge-in decisions. The playback reference is fed
        // by the CPAL output callback (actual played samples).
        let raw_frame = frame;
        let raw_analysis = self.analyzer_mic.analyze(&raw_frame, TARGET_SAMPLE_RATE);
        let echo_frame = self.echo.process_capture(&raw_frame);
        let frame = echo_frame.clean.clone();

        // V04C post-speech echo guard: only for live microphone input so
        // deterministic WAV-injection tests are not affected.
        let post_speech_guard = self.deps.input.info().live && self.shared.post_speech_guard_active();
        if !post_speech_guard && !self.guard_pre_roll.is_empty() {
            self.promote_guard_pre_roll(now);
        }
        // openWakeWord sidecar only hears audio while the engine waits for the
        // wake word in IDLE (not while listening, thinking, speaking, muted or
        // right after own speech output ended).
        if self.should_feed_wake() && !post_speech_guard {
            if let Some(worker) = &self.deps.wake {
                worker.feed(&frame);
            }
        }

        // Voice-ID enrollment: collect microphone audio for the fixed window.
        if self.enrolling_until.is_some() {
            self.buffer.extend_from_slice(&frame);
            let max_samples = TARGET_SAMPLE_RATE as usize * 15;
            if self.buffer.len() > max_samples {
                let excess = self.buffer.len() - max_samples;
                self.buffer.drain(..excess);
            }
            let vad_frame = crate::vad::VadFrame {
                speech_candidate: true,
                in_speech: true,
                event: VadEvent::SpeechContinue,
                probability: 1.0,
                rms_dbfs: raw_analysis.rms_dbfs,
                rms: 0.0,
            };
            self.log_diag_frame(&raw_frame, &echo_frame, Some(&vad_frame), "enroll", false, None, None);
            self.emit_mic_audio(&raw_analysis, &vad_frame);
            if self.enrolling_until.map(|t| now >= t).unwrap_or(false) {
                self.finalize_enroll();
            }
            return;
        }

        if post_speech_guard && self.active_turn.is_none() && !self.buffer_active && !self.calibration_exclusive() {
            // Echo tail of our own playback: keep pre-roll fresh but do not let
            // it open a speech segment or trigger wake/barge-in. V06B-HF04:
            // store these frames separately so a follow-up onset that starts
            // inside the guard is promoted to the pre-roll when the guard ends.
            self.log_diag_frame(&raw_frame, &echo_frame, None, "post_speech_guard", true, None, None);
            self.push_guard_pre_roll(&frame);
            return;
        }

        let vad_frame = self.vad.process(&frame);

        // V06B-HF01: track whether the real playback reference is active, the
        // learned echo residual floor, and the short acoustic tail after the
        // last audible render frame.
        let active_speaking = (self.active_turn.is_some() && self.state == VoiceState::Speaking)
            || self.acoustic_playing();
        // Keep 0.8 s of raw mic and reference PCM for the correlation guard.
        for (i, &sample) in raw_frame.iter().enumerate() {
            if self.echo_corr_raw.len() >= 12_800 { self.echo_corr_raw.pop_front(); }
            self.echo_corr_raw.push_back(sample);
            if self.echo_corr_clean.len() >= 12_800 { self.echo_corr_clean.pop_front(); }
            self.echo_corr_clean.push_back(echo_frame.clean.get(i).copied().unwrap_or(0.0));
            if self.echo_corr_ref.len() >= 12_800 { self.echo_corr_ref.pop_front(); }
            self.echo_corr_ref.push_back(echo_frame.reference.get(i).copied().unwrap_or(0.0));
        }
        self.echo_recent_ref_db
            .push_back(if echo_frame.reference_active { echo_frame.reference_dbfs } else { -100.0 });
        while self.echo_recent_ref_db.len() > 12 {
            self.echo_recent_ref_db.pop_front();
        }
        let recent_ref_dbfs = self
            .echo_recent_ref_db
            .iter()
            .copied()
            .fold(-100.0_f32, f32::max);
        if echo_frame.reference_active {
            self.echo_last_reference_active = true;
            self.echo_tail_guard_until = None;
            if active_speaking {
                let sample = echo_frame.residual_dbfs.clamp(-80.0, -10.0);
                match self.echo_residual_baseline_db.as_mut() {
                    None => {
                        self.echo_residual_baseline_db = Some(sample.clamp(-70.0, -15.0));
                    }
                    Some(baseline) => {
                        if sample < *baseline {
                            // AEC converges and echo gets quieter: follow down fast
                            // so genuine near-end speech can pass the learned floor.
                            *baseline += (sample - *baseline) * 0.35;
                        } else if !vad_frame.speech_candidate {
                            // Only raise the floor on echo-only frames, never on a
                            // potential double-talk candidate.
                            *baseline += (sample - *baseline) * 0.08;
                        }
                    }
                }
            }
        } else if self.echo_last_reference_active {
            self.echo_last_reference_active = false;
            let tail_ms = self.cfg.voice.post_speech_guard_ms.clamp(150, 400);
            self.echo_tail_guard_until = Some(now + Duration::from_millis(tail_ms));
        }

        // V06C-EARLY: calibration wizard, echo probe and acoustic test own the
        // capture path exclusively; normal turn/wake logic never runs here.
        if self.calibration_exclusive() {
            self.handle_calibration_audio(&frame, &raw_frame, &echo_frame, &vad_frame, &raw_analysis, now);
            return;
        }

        // Active turn: listen for barge-in; do not emit microphone frames while speaking/thinking.
        if self.active_turn.is_some() && matches!(self.state, VoiceState::Thinking | VoiceState::Speaking) {
            // V06B-HF01: keep the AEC-cleaned signal for the barge-in command's
            // STT audio. Raw pre-roll contained the previous TTS echo and
            // corrupted short follow-up commands; AEC3 preserves near-end speech.
            self.push_pre_roll_with_limit(&frame, self.barge_pre_roll_max_frames);
            let guard_ok = self.barge_guard_until.map(|t| now >= t).unwrap_or(true);
            let was_state = if self.state == VoiceState::Thinking { "thinking" } else { "speaking" };
            let diag_turn = self.current_turn_id();
            let mut logged = false;
            if self.auto_capture_allowed() && self.cfg.voice.barge_in && self.cfg.voice.barge_in_vad && guard_ok {
                let vad_detected = vad_frame.speech_candidate || vad_frame.event == VadEvent::SpeechStart;
                let vad_onset = vad_detected && !self.barge_vad_was_candidate;
                if vad_onset {
                    // T1: VAD onset inside an active turn (diagnostic timestamp).
                    self.shared.diag.log_event(
                        "barge_vad_onset",
                        json!({
                            "turnId": diag_turn.as_deref(),
                            "state": was_state,
                            "vadProbability": vad_frame.probability,
                            "rawDbfs": raw_analysis.rms_dbfs,
                        }),
                    );
                }
                self.barge_vad_was_candidate = vad_detected;
                let candidate = self.echo_barge_allowed(&echo_frame, vad_frame.speech_candidate, vad_frame.probability, raw_analysis.rms_dbfs, recent_ref_dbfs);
                // Phrase retention starts with the first accepted candidate and
                // stays bounded: a long echo-only prelude without accepted
                // candidates must not drag seconds of old echo audio into STT.
                if candidate {
                    if self.barge_phrase_frames == 0 {
                        self.barge_phrase_frames = 1;
                    } else {
                        self.barge_phrase_frames = self.barge_phrase_frames.saturating_add(1);
                    }
                    self.barge_phrase_idle_frames = 0;
                } else if self.barge_phrase_frames > 0 {
                    self.barge_phrase_frames = self.barge_phrase_frames.saturating_add(1);
                    if vad_detected {
                        self.barge_phrase_idle_frames = 0;
                    } else {
                        self.barge_phrase_idle_frames =
                            self.barge_phrase_idle_frames.saturating_add(1);
                    }
                    let idle_ms = self.barge_phrase_idle_frames.saturating_mul(frame_ms as usize);
                    if idle_ms > 600 || self.barge_phrase_frames >= self.barge_pre_roll_max_frames {
                        self.barge_phrase_frames = 0;
                        self.barge_phrase_idle_frames = 0;
                    }
                }
                // T2: log every allowed candidate and every VAD-onset decision
                // change, including raw-headset fallbacks without VAD candidate.
                let decision_now = self.echo.snapshot().last_decision;
                if candidate
                    || (vad_detected
                        && (vad_onset
                            || self.barge_decision_logged.as_deref() != Some(decision_now.as_str())))
                {
                    self.shared.diag.log_event(
                        "echo_guard_decision",
                        json!({
                            "turnId": diag_turn.as_deref(),
                            "state": was_state,
                            "decision": decision_now,
                            "allowed": candidate,
                            "referenceActive": echo_frame.reference_active,
                            "residualDbfs": echo_frame.residual_dbfs,
                            "rawDbfs": echo_frame.raw_dbfs,
                            "referenceDbfs": echo_frame.reference_dbfs,
                            "vadProbability": vad_frame.probability,
                            "rawCorrelation": self.last_raw_correlation,
                            "cleanCorrelation": self.last_clean_correlation,
                            "bargeRunMs": self.barge.run_ms(),
                        }),
                    );
                    self.barge_decision_logged = Some(decision_now);
                }
                let before_run = self.barge.run_ms();
                let before_span = self.barge.span_frames();
                let before_start = self.barge_start;
                let started = self.barge.observe(
                    candidate,
                    frame_ms,
                    self.cfg.vad.barge_gap_ms,
                    self.cfg.vad.barge_window_ms,
                );
                if started {
                    self.barge_start = Some(now);
                }
                if before_run > 0 && self.barge.run_ms() == 0 {
                    let elapsed = before_start.map(elapsed_ms).unwrap_or(0.0);
                    let decision = self.echo.snapshot().last_decision;
                    diag::info(
                        "barge",
                        &format!(
                            "Barge-in-Evidenz verworfen: reason=gap run_ms={} span_frames={} elapsed_ms={:.1} gap_ms={} window_ms={} decision={}",
                            before_run, before_span, elapsed, self.cfg.vad.barge_gap_ms, self.cfg.vad.barge_window_ms, decision
                        ),
                    );
                    self.shared.diag.log_event(
                        "barge_reset",
                        json!({
                            "turnId": diag_turn.as_deref(),
                            "reason": "gap",
                            "runMs": before_run,
                            "spanFrames": before_span,
                            "elapsedMs": elapsed,
                            "gapMs": self.cfg.vad.barge_gap_ms,
                            "windowMs": self.cfg.vad.barge_window_ms,
                            "decision": decision,
                        }),
                    );
                }
                if self.barge.run_ms() == 0 {
                    self.barge_start = None;
                } else if let Some(start) = self.barge_start {
                    // V06B-HF04: bound the measured latency. Evidence spread
                    // over more than barge_window_ms must not keep an old run
                    // alive and trigger late; start a fresh window.
                    if elapsed_ms(start) > self.cfg.vad.barge_window_ms as f64 {
                        let elapsed = elapsed_ms(start);
                        let run = self.barge.run_ms();
                        let span = self.barge.span_frames();
                        let decision = self.echo.snapshot().last_decision;
                        self.reset_barge();
                        diag::info(
                            "barge",
                            &format!(
                                "Barge-in-Evidenz verworfen: reason=window run_ms={} span_frames={} elapsed_ms={:.1} window_ms={} decision={}",
                                run, span, elapsed, self.cfg.vad.barge_window_ms, decision
                            ),
                        );
                        self.shared.diag.log_event(
                            "barge_reset",
                            json!({
                                "turnId": diag_turn.as_deref(),
                                "reason": "window",
                                "runMs": run,
                                "spanFrames": span,
                                "elapsedMs": elapsed,
                                "windowMs": self.cfg.vad.barge_window_ms,
                                "decision": decision,
                            }),
                        );
                    }
                }
                if self.barge.run_ms() >= self.cfg.vad.barge_in_min_ms {
                    let decision = self.echo.snapshot().last_decision;
                    let lead_frames = ((120 + frame_ms - 1) / frame_ms) as usize;
                    // V06B-HF04: keep the full phrase from the first VAD onset,
                    // including a tolerated-gap reset, plus a short lead.
                    let max_phrase = self
                        .barge_pre_roll_max_frames
                        .saturating_sub(lead_frames.max(1))
                        .max(1);
                    let phrase_frames = self
                        .barge_phrase_frames
                        .max(self.barge.span_frames())
                        .min(max_phrase);
                    let keep_frames = phrase_frames + lead_frames.max(1);
                    self.log_diag_frame(&raw_frame, &echo_frame, Some(&vad_frame), &decision, false, Some(was_state), diag_turn.as_deref());
                    logged = true;
                    self.trigger_barge_in(keep_frames);
                }
            }
            if !logged {
                let decision = if self.auto_capture_allowed() && self.cfg.voice.barge_in && self.cfg.voice.barge_in_vad && guard_ok {
                    self.echo.snapshot().last_decision
                } else {
                    "barge_not_evaluated".to_string()
                };
                self.log_diag_frame(&raw_frame, &echo_frame, Some(&vad_frame), &decision, false, Some(was_state), diag_turn.as_deref());
            }
            return;
        }

        self.log_diag_frame(&raw_frame, &echo_frame, Some(&vad_frame), "listen", false, None, None);
        if self.buffer_active {
            match self.buffer_origin {
                ListenOrigin::Ptt => {
                    self.buffer.extend_from_slice(&frame);
                    let max_samples = self.max_buffer_samples();
                    if self.buffer.len() > max_samples {
                        let excess = self.buffer.len() - max_samples;
                        self.buffer.drain(..excess);
                    }
                    self.emit_mic_audio(&raw_analysis, &vad_frame);
                }
                ListenOrigin::Direct | ListenOrigin::WakeGate => {
                    self.buffer.extend_from_slice(&frame);
                    // HF01: live mic level also while listening behind the wake gate.
                    self.emit_mic_audio(&raw_analysis, &vad_frame);
                    let max_samples = self.max_buffer_samples();
                    if self.buffer.len() >= max_samples {
                        self.finalize_listening_buffer("max_speech");
                    } else if vad_frame.event == VadEvent::SpeechEnd {
                        self.finalize_listening_buffer("vad_speech_end");
                    }
                }
            }
            return;
        }

        // No buffer active: track pre-roll and watch for speech start if automatic mode is on.
        self.push_pre_roll(&frame);
        if !self.auto_capture_allowed() {
            return;
        }
        // HF01: keep the real microphone level visible in idle/wake-gate mode.
        self.emit_mic_audio(&raw_analysis, &vad_frame);
        if vad_frame.event == VadEvent::SpeechStart {
            self.begin_vad_segment();
            if self.buffer_origin == ListenOrigin::Direct {
                // pre-roll already includes this frame
                self.emit_mic_audio(&raw_analysis, &vad_frame);
            }
        }
    }

    fn max_buffer_samples(&self) -> usize {
        (TARGET_SAMPLE_RATE as usize * self.cfg.voice.max_turn_audio_ms as usize) / 1000
    }

    fn begin_vad_segment(&mut self) {
        let gate = self.wake_gate_mode() && self.wake_followup_until.is_none();
        let pre = self.take_pre_roll_buffer();
        self.buffer = pre;
        self.buffer_active = true;
        if gate {
            self.buffer_origin = ListenOrigin::WakeGate;
        } else {
            self.buffer_origin = ListenOrigin::Direct;
            self.pending_interrupt_at = None;
            self.interrupt_epoch += 1;
            self.set_state(VoiceState::Listening, "VAD: Sprache erkannt");
        }
    }

    fn emit_mic_audio(&self, analysis: &AudioAnalysis, vad_frame: &crate::vad::VadFrame) {
        let input = self.deps.input.info();
        let data = AudioFrameData::from_analysis(
            analysis.clone(),
            &input.source,
            input.live,
            false,
            "input",
            vad_frame.in_speech || vad_frame.speech_candidate,
            vad_frame.probability,
            self.current_turn_id(),
        );
        self.shared.set_audio(data.clone());
        self.shared.emit("voice.audio", serde_json::to_value(&data).unwrap_or(Value::Null));
    }

    fn finalize_listening_buffer(&mut self, reason: &str) {
        let origin = self.buffer_origin;
        let pcm = std::mem::take(&mut self.buffer);
        self.buffer_active = false;
        let had_speech = self.vad.had_speech();
        self.vad.reset_utterance();
        let speech_ms = pcm.len() as f64 * 1000.0 / TARGET_SAMPLE_RATE as f64;
        let (seg_rms_dbfs, seg_peak_dbfs) = pcm_levels_dbfs(&pcm);
        diag::info(
            "turn",
            &format!(
                "segment end reason={} origin={:?} speech_ms={:.1} had_speech={} rms_dbfs={:.1} peak_dbfs={:.1}",
                reason, origin, speech_ms, had_speech, seg_rms_dbfs, seg_peak_dbfs
            ),
        );

        if origin == ListenOrigin::WakeGate {
            if pcm.is_empty() || speech_ms < self.cfg.voice.min_ptt_ms as f64 {
                diag::info(
                    "turn",
                    &format!(
                        "verworfen reason=wake_gate_short speech_ms={:.1} min_ms={} frames={}",
                        speech_ms,
                        self.cfg.voice.min_ptt_ms,
                        pcm.len() / (TARGET_SAMPLE_RATE as usize / 1000 * self.cfg.audio.frame_ms as usize).max(1)
                    ),
                );
                self.shared.emit(
                    "voice.turn",
                    json!({
                        "phase": "discarded",
                        "reason": "wake_gate_short",
                        "origin": "wake-gate",
                        "speechMs": speech_ms,
                        "minMs": self.cfg.voice.min_ptt_ms,
                    }),
                );
                self.refresh_status_meta();
                return;
            }
            self.spawn_wake_gate(pcm);
            self.refresh_status_meta();
            return;
        }

        if self.state == VoiceState::Listening {
            // PTT release may have stopped capture; direct hands-free keeps it if auto mode is on.
            self.sync_capture();
        }

        let peak = pcm.iter().fold(0.0_f32, |acc, s| acc.max(s.abs()));
        let min_ms = self.cfg.voice.min_ptt_ms as f64;
        let has_signal = had_speech || (speech_ms >= min_ms && peak > 0.01);
        if pcm.is_empty() || speech_ms < min_ms || !has_signal {
            let peak_dbfs = if peak > 1e-6 { 20.0 * peak.log10() } else { -100.0 };
            let reason = if pcm.is_empty() {
                "empty_buffer"
            } else if speech_ms < min_ms {
                "too_short"
            } else {
                "no_signal"
            };
            diag::info(
                "turn",
                &format!(
                    "verworfen reason={} origin={:?} speech_ms={:.1} min_ms={} had_speech={} peak_dbfs={:.1} state={} followup={}",
                    reason, origin, speech_ms, min_ms, had_speech, peak_dbfs, self.state.as_str(),
                    self.wake_followup_until.map(|t| Instant::now() < t).unwrap_or(false)
                ),
            );
            self.shared.emit(
                "voice.turn",
                json!({
                    "phase": "discarded",
                    "reason": reason,
                    "origin": match origin { ListenOrigin::Ptt => "ptt", ListenOrigin::Direct => "hands-free", ListenOrigin::WakeGate => "wake-gate" },
                    "speechMs": speech_ms,
                    "minMs": min_ms,
                    "hadSpeech": had_speech,
                    "peakDbfs": peak_dbfs,
                    "state": self.state.as_str(),
                }),
            );
            self.barge_turn = false;
            if self.state == VoiceState::Listening {
                let in_followup = self
                    .wake_followup_until
                    .map(|t| Instant::now() < t)
                    .unwrap_or(false);
                if in_followup && self.auto_capture_allowed() {
                    self.buffer_origin = if self.wake_gate_mode() { ListenOrigin::WakeGate } else { ListenOrigin::Direct };
                    self.set_state(VoiceState::FollowUp, "Folgefrage moeglich");
                } else {
                    self.wake_followup_until = None;
                    let base = self.base_idle_state();
                    self.buffer_origin = if self.wake_gate_mode() { ListenOrigin::WakeGate } else { ListenOrigin::Direct };
                    self.set_state(base, "Keine Sprache erkannt");
                }
            }
            self.shared.emit(
                "voice.turn",
                json!({
                    "phase": "empty",
                    "reason": reason,
                    "speechMs": speech_ms,
                    "hadSpeech": had_speech,
                }),
            );
            self.refresh_status_meta();
            return;
        }
        let source = match origin {
            ListenOrigin::Ptt => "ptt",
            ListenOrigin::Direct => {
                if self.barge_turn {
                    "barge-in"
                } else {
                    "hands-free"
                }
            }
            ListenOrigin::WakeGate => "wake-gate",
        };
        self.start_turn(pcm, speech_ms, source.to_string(), None);
    }

    fn spawn_wake_gate(&mut self, pcm: Vec<f32>) {
        if self.wake_gate_active {
            return;
        }
        self.wake_gate_active = true;
        let stt = self.deps.stt.clone();
        let tx = self.update_tx.clone();
        let language = self.cfg.voice.language.clone();
        let started = Instant::now();
        tokio::spawn(async move {
            let result = stt.transcribe(&pcm, TARGET_SAMPLE_RATE, &language).await;
            let _ = tx.send(TurnUpdate::WakeResult { result, pcm, started }).await;
        });
    }

    fn trigger_barge_in(&mut self, keep_frames: usize) {
        let latency_ms = self
            .barge_start
            .map(elapsed_ms)
            .unwrap_or(self.barge.run_ms() as f64);
        let barge_run_ms = self.barge.run_ms();
        let barge_span_frames = self.barge.span_frames();
        let turn_id = self.current_turn_id();
        let diag_echo = self.echo.snapshot();
        self.shared.diag.log_event(
            "barge_in",
            json!({
                "turnId": turn_id,
                "latencyMs": latency_ms,
                "bargeRunMs": barge_run_ms,
                "bargeSpanFrames": barge_span_frames,
                "keptPreRollFrames": keep_frames,
                "decision": diag_echo.last_decision,
                "rawCorrelation": self.last_raw_correlation,
                "cleanCorrelation": self.last_clean_correlation,
                "residualDbfs": diag_echo.residual_dbfs,
                "rawDbfs": diag_echo.mic_dbfs,
                "referenceDbfs": diag_echo.reference_dbfs,
                "baselineDbfs": self.echo_residual_baseline_db,
                "echoState": diag_echo.state,
                "erleDb": diag_echo.erle_db,
                "delayMs": diag_echo.delay_ms,
            }),
        );
        let had_active = self.abort_active_turn("barge_in");
        self.shared.set_playback_dbfs(-100.0);
        self.echo.stop_playback();
        self.echo.note_accepted_barge_in();
        let echo_info = self.echo.snapshot();
        diag::info(
            "echo",
            &format!(
                "Barge-in akzeptiert: latency={:.1}ms residual={:.1}dBFS raw={:.1}dBFS ref={:.1}dBFS erle={:.1}dB decision={} clean_corr={:?} raw_corr={:?} barge_run_ms={} span_frames={} measured_suppression={:.1}dB",
                latency_ms, echo_info.residual_dbfs, echo_info.mic_dbfs, echo_info.reference_dbfs, echo_info.erle_db, echo_info.last_decision, self.last_clean_correlation, self.last_raw_correlation, barge_run_ms, barge_span_frames, echo_info.measured_suppression_db
            ),
        );
        self.reset_barge();
        // V06B-HF04: never let the post-speech echo guard of the cancelled
        // output swallow the onset/continuation of the interrupting command.
        self.shared.disarm_post_speech_guard();
        // V06B-HF04: short interrupting commands end after barge_endpoint_ms
        // instead of the long adaptive sentence endpoint.
        self.vad.force_speech_active();
        self.vad.set_endpoint_override_ms(self.cfg.vad.barge_endpoint_ms);
        // Keep the VAD speech state: the user is mid-utterance, so the next
        // silence run ends the new command (SpeechEnd). Resetting here would
        // lose short commands like "Stopp.".
        self.buffer = self.take_pre_roll_suffix(keep_frames);
        self.buffer_active = true;
        self.buffer_origin = ListenOrigin::Direct;
        self.barge_turn = true;
        self.wake_followup_until = None;
        self.shared.emit(
            "voice.barge_in",
            json!({
                "phase": "detected",
                "turnId": turn_id,
                "latencyMs": latency_ms,
                "echoDecision": echo_info.last_decision,
                "echoErleDb": echo_info.erle_db,
                "echoDelayMs": echo_info.delay_ms,
            }),
        );
        if had_active {
            self.set_state(VoiceState::Interrupted, "Barge-in: Nutzer unterbricht");
        }
        self.set_state(VoiceState::Listening, "Barge-in: hoere neuen Befehl");
        self.sync_capture();
    }

    fn start_turn(
        &mut self,
        pcm: Vec<f32>,
        speech_ms: f64,
        source: String,
        pretranscript: Option<SttResult>,
    ) -> Option<String> {
        let preempted_turn = self.active_turn.take().map(|turn| {
            // CA07-D2: map preemption to the old turn before the new turn resets
            // playback tracking, then stop the old output path.
            self.shared.playback_cancelled(&turn.turn_id);
            turn.cancel.cancel();
            turn.join.abort();
            self.deps.sink.stop();
            turn.turn_id
        });
        self.echo.stop_playback();
        self.echo_suppressed_ms = 0;
        self.echo_reject_logged = false;
        self.pending_interrupt_at = None;
        self.interrupt_epoch += 1;
        self.wake_followup_until = None;
        self.barge_turn = false;
        self.wake_worker_reset();
        self.turn_counter += 1;
        let turn_id = format!("{}-{}", self.turn_instance, self.turn_counter);
        self.shared.begin_playback_turn(&turn_id);
        let stt_info = self.deps.stt.info();
        let tts_info = self.deps.tts.info();
        let brain_info = self.deps.brain.info();
        let mut metrics = TurnMetrics::new(&turn_id, self.mode, &stt_info, &tts_info, &brain_info);
        metrics.speech_ms = speech_ms;
        let progress = Arc::new(std::sync::Mutex::new(metrics.clone()));
        let cancel = CancellationToken::new();
        let finalized_at = Instant::now();
        let guard = Duration::from_millis(self.cfg.voice.barge_guard_ms);
        self.barge_guard_until = Some(finalized_at + guard);
        self.reset_barge();
        self.vad.reset_utterance();
        self.clear_pre_roll();
        let (capture_rms_dbfs, capture_peak_dbfs) = pcm_levels_dbfs(&pcm);
        self.last_capture_rms_dbfs = Some(capture_rms_dbfs);
        self.last_capture_peak_dbfs = Some(capture_peak_dbfs);
        self.shared.diag.log_event(
            "turn_start",
            json!({
                "turnId": turn_id,
                "source": source,
                "speechMs": speech_ms,
                "pcmMs": pcm.len() as f64 * 1000.0 / TARGET_SAMPLE_RATE as f64,
                "pretranscript": pretranscript.as_ref().map(|s| !s.text.trim().is_empty()),
                "mode": self.mode.as_str(),
                "echoMode": self.echo_mode,
            }),
        );

        let tts_pending = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let ctx = TurnContext {
            turn_id: turn_id.clone(),
            pcm,
            speech_ms,
            source,
            pretranscript,
            cfg: self.cfg.clone(),
            stt: self.deps.stt.clone(),
            tts: self.deps.tts.clone(),
            brain: self.deps.brain.clone(),
            sink: self.deps.sink.clone(),
            shared: self.shared.clone(),
            cancel: cancel.clone(),
            update_tx: self.update_tx.clone(),
            finalized_at,
            metrics,
            voice_id: self.deps.voice_id.clone(),
            echo: self.echo.clone(),
            progress: progress.clone(),
            stop_phrases_standard: self.calibration.use_standard_phrases,
            tts_pending: tts_pending.clone(),
        };
        let join = tokio::spawn(async move {
            run_turn(ctx).await;
        });
        self.active_turn = Some(ActiveTurn {
            turn_id: turn_id.clone(),
            cancel,
            join,
            started: finalized_at,
            progress,
            tts_pending,
        });
        self.set_state(VoiceState::Thinking, "Sprache wird verarbeitet");
        self.sync_capture();
        preempted_turn
    }

    fn enter_followup_or_idle(&mut self, detail: &str) {
        let window = self.cfg.voice.wake_followup_ms;
        self.buffer_active = false;
        self.buffer.clear();
        self.clear_pre_roll();
        self.vad.reset_utterance();
        self.buffer_origin = if self.wake_gate_mode() { ListenOrigin::WakeGate } else { ListenOrigin::Direct };
        if self.auto_capture_allowed() && window > 0 {
            self.wake_followup_until = Some(Instant::now() + Duration::from_millis(window));
            self.set_state(
                VoiceState::FollowUp,
                format!("Folgefrage moeglich ({:.0} s)", window as f64 / 1000.0),
            );
        } else {
            self.wake_followup_until = None;
            let base = self.base_idle_state();
            self.set_state(base, detail);
        }
    }

    // ------------------------------------------------------------ V06C-EARLY
    // Interactive Voice Calibration Center + LLM-independent acoustic test.
    // State lives in `self.calibration`; raw audio is never stored.

    fn calibration_aec_active(&self) -> bool {
        self.cfg.voice.echo_cancellation && self.echo_mode != "off"
    }

    fn calibration_exclusive(&self) -> bool {
        self.calibration
            .session
            .as_ref()
            .map(|s| s.phase.is_active())
            .unwrap_or(false)
            || self
                .calibration
                .acoustic
                .as_ref()
                .map(|a| a.status.active)
                .unwrap_or(false)
            || self.acoustic_verify_until.is_some()
    }

    fn playback_active(&self) -> bool {
        self.state == VoiceState::Speaking || self.acoustic_playing()
    }

    fn tts_busy(&self) -> bool {
        self.echo_probe_job.is_some()
            || self.acoustic_playing()
            || self
                .active_turn
                .as_ref()
                .is_some_and(|turn| turn.tts_pending.load(std::sync::atomic::Ordering::SeqCst))
    }

    fn acoustic_playing(&self) -> bool {
        self.calibration
            .acoustic
            .as_ref()
            .map(|a| a.status.active && matches!(a.status.phase.as_str(), "playing" | "listening"))
            .unwrap_or(false)
    }

    fn calibration_capture_needed(&self) -> bool {
        if self.calibration.session.as_ref().map(|s| s.measuring).unwrap_or(false) {
            return true;
        }
        self.acoustic_playing()
    }

    fn calibration_fast_tick(&self) -> bool {
        self.calibration.session.as_ref().map(|s| s.measuring).unwrap_or(false)
            || self.acoustic_playing()
    }

    fn calibration_device_fingerprint(&self) -> String {
        let info = self.deps.input.info();
        format!("{}|{}", info.backend, info.device)
    }

    fn calibration_can_start(&self) -> bool {
        self.calibration_start_blocked_reason().is_none()
    }

    fn calibration_start_blocked_reason(&self) -> Option<String> {
        if self.mode != VoiceMode::Normal {
            return Some("Kalibrierung ist nur im Normal-Modus möglich (nicht Offline oder Gaming).".to_string());
        }
        if self.muted {
            return Some("Mikrofon ist stummgeschaltet – bitte zuerst die Stummschaltung aufheben.".to_string());
        }
        if self.active_turn.is_some()
            || matches!(self.state, VoiceState::Thinking | VoiceState::Speaking | VoiceState::Interrupted)
        {
            return Some("Vortek denkt oder spricht gerade. Bitte warten, bis die Sprachsteuerung ruht.".to_string());
        }
        if self.enrolling_until.is_some() || self.ptt_down {
            return Some("Sprachsteuerung ist gerade belegt (Einlernen oder Push-to-Talk). Bitte warten.".to_string());
        }
        None
    }

    fn calibration_current_values(&self) -> CurrentValues {
        let margin = self.cfg.vad.noise_margin_db;
        let baseline_floor = self
            .vad
            .baseline()
            .map(|b| b.noise_floor_dbfs)
            .unwrap_or((self.cfg.vad.threshold_db - margin).clamp(-85.0, -25.0));
        CurrentValues {
            threshold_db: self.cfg.vad.threshold_db,
            noise_margin_db: margin,
            noise_floor_baseline_dbfs: baseline_floor,
            speech_start_ms: self.cfg.vad.speech_start_ms,
            pause_ms: self.cfg.vad.pause_ms,
            speech_end_ms: self.cfg.vad.speech_end_ms,
            max_speech_ms: self.cfg.vad.max_speech_ms,
            end_extension_ms: self.cfg.vad.end_extension_ms,
            max_end_ms: self.cfg.vad.max_end_ms,
            pre_roll_ms: self.cfg.voice.pre_roll_ms,
            echo_residual_margin_db: self.cfg.voice.echo_residual_margin_db,
            post_speech_guard_ms: self.cfg.voice.post_speech_guard_ms.clamp(150, 400) as u32,
            use_standard_phrases: self.calibration.use_standard_phrases,
        }
    }

    fn calibration_status_snapshot(&self) -> CalibrationStatus {
        let drift = self.vad.drifted() && self.vad.baseline().is_some();
        let ctx = StatusContext {
            engine_version: VOICE_VERSION.to_string(),
            current: self.calibration_current_values(),
            aec_active: self.calibration_aec_active(),
            can_start: self.calibration_can_start(),
            start_blocked_reason: self.calibration_start_blocked_reason(),
            drift,
            drift_text: drift.then(|| {
                "Der Mikrofonpegel hat den ±3-dB-Korridor verlassen. Bitte neu kalibrieren.".to_string()
            }),
            device_name: Some(sanitize_device_hint(&self.deps.input.info().device)),
            now_ms: now_utc_ms(),
        };
        let mut status = self.calibration.status(&ctx);
        if status.acoustic.active {
            // Event-time guard/live values are owned by the acoustic frame path;
            // only the clock fields are refreshed here.
            status.acoustic.elapsed_ms = ctx.now_ms.saturating_sub(status.acoustic.started_ms).min(u32::MAX as u64) as u32;
            if status.acoustic.playing_started_ms >= status.acoustic.started_ms && status.acoustic.playing_started_ms > 0 {
                status.acoustic.prepare_ms = (status.acoustic.playing_started_ms - status.acoustic.started_ms).min(u32::MAX as u64) as u32;
                status.acoustic.window_ms = ctx.now_ms.saturating_sub(status.acoustic.playing_started_ms).min(u32::MAX as u64) as u32;
            }
        }
        status
    }

    fn calibration_ok_value(&self) -> Value {
        json!({ "ok": true, "calibration": self.calibration_status_snapshot() })
    }

    fn emit_calibration(&mut self) {
        self.refresh_status_meta();
        let status = self.calibration_status_snapshot();
        self.shared.emit(
            "voice.calibration",
            serde_json::to_value(&status).unwrap_or(Value::Null),
        );
    }

    fn quiesce_voice_for_calibration(&mut self) {
        self.pending_interrupt_at = None;
        self.interrupt_epoch += 1;
        self.wake_followup_until = None;
        self.buffer_active = false;
        self.buffer.clear();
        self.clear_pre_roll();
        self.reset_barge();
        self.barge_phrase_frames = 0;
        self.barge_phrase_idle_frames = 0;
        self.barge_turn = false;
        self.barge_guard_until = None;
        self.vad.reset_utterance();
        self.wake_worker_reset();
    }

    fn abort_calibration_activity(&mut self, now_ms: u64, _reason: &str) {
        self.stop_echo_probe(true);
        if let Some(session) = self.calibration.session.as_mut() {
            if session.phase.is_active() {
                session.abort(now_ms);
            }
        }
        if self.calibration.acoustic.as_ref().map(|a| a.status.active).unwrap_or(false) {
            if let Some(a) = self.calibration.acoustic.as_mut() {
                a.abort(now_ms);
            }
        }
        if let Some(c) = self.acoustic_cancel.take() {
            c.cancel();
        }
        if let Some(h) = self.acoustic_stt_join.take() {
            h.abort();
        }
        self.acoustic_job = None;
        self.acoustic_verify_until = None;
        self.acoustic_tail_until = None;
        self.deps.sink.stop();
        self.echo.stop_playback();
        self.shared.set_playback_dbfs(-100.0);
        self.reset_barge();
    }

    fn on_calibration_start(
        &mut self,
        consent: bool,
        save_opt_in: bool,
        use_standard_phrases: Option<bool>,
    ) -> VoiceResult<Value> {
        if let Some(reason) = self.calibration_start_blocked_reason() {
            return Err(VoiceError::new("calib_busy", reason));
        }
        if let Some(run) = self.calibration.acoustic.as_ref() {
            if run.status.active {
                return Err(VoiceError::new(
                    "calib_busy",
                    "Akustik-Test läuft noch – bitte zuerst abbrechen.",
                ));
            }
        }
        let now = now_utc_ms();
        let aec = self.calibration_aec_active();
        let fp = self.calibration_device_fingerprint();
        let name = self.deps.input.info().device;
        self.calibration
            .start_session(consent, save_opt_in, use_standard_phrases, aec, &fp, Some(name), now)?;
        self.quiesce_voice_for_calibration();
        self.set_state(
            VoiceState::Idle,
            "Kalibrierung läuft – Assistent hört nicht auf Befehle",
        );
        self.sync_capture();
        self.emit_calibration();
        diag::info(
            "calibration",
            &format!("phase=start save_opt_in={save_opt_in} aec_active={aec}"),
        );
        Ok(self.calibration_ok_value())
    }

    fn on_calibration_step(&mut self, action: &str) -> VoiceResult<Value> {
        let now = now_utc_ms();
        if self.calibration.session.is_none() {
            return Err(VoiceError::new(
                "calib_no_session",
                "Keine Kalibrierungssitzung vorhanden",
            ));
        }
        let fp = self.calibration_device_fingerprint();
        let mut device_changed = false;
        if let Some(session) = self.calibration.session.as_mut() {
            if session.phase.is_active() && session.phase != CalibPhase::Failed && !session.check_device(&fp) {
                device_changed = true;
            }
        }
        if device_changed {
            self.stop_echo_probe(true);
            self.sync_capture();
            self.emit_calibration();
            return Err(VoiceError::new(
                "device_changed",
                "Mikrofon hat sich während der Kalibrierung geändert. Bitte neu starten.",
            ));
        }
        match action {
            "abort" => {
                self.stop_echo_probe(true);
                if let Some(session) = self.calibration.session.as_mut() {
                    session.abort(now);
                }
                self.sync_capture();
                self.emit_calibration();
                return Ok(self.calibration_ok_value());
            }
            "retry" => {
                self.stop_echo_probe(true);
                let next_phase = {
                    let session = self.calibration.session_mut()?;
                    session.retry(now)?
                };
                // A gate/validation failure at review re-evaluates immediately;
                // it must never land in an empty Review without proposal.
                if next_phase == CalibPhase::GateEvaluation {
                    self.calibration_evaluate_gates(now)?;
                }
                self.quiesce_voice_for_calibration();
                self.sync_capture();
                self.emit_calibration();
                return Ok(self.calibration_ok_value());
            }
            "skip_echo" | "skip_step" => {
                self.stop_echo_probe(true);
                let next = {
                    let session = self.calibration.session_mut()?;
                    session.skip_current(now)?
                };
                if next == CalibPhase::GateEvaluation {
                    self.calibration_evaluate_gates(now)?;
                }
                self.quiesce_voice_for_calibration();
                self.sync_capture();
                self.emit_calibration();
                return Ok(self.calibration_ok_value());
            }
            "continue_standard" => {
                self.stop_echo_probe(true);
                {
                    let session = self.calibration.session_mut()?;
                    session.continue_with_standard(now)?;
                }
                self.calibration_evaluate_gates(now)?;
                self.quiesce_voice_for_calibration();
                self.sync_capture();
                self.emit_calibration();
                diag::info("calibration", "phase=continue_standard");
                return Ok(self.calibration_ok_value());
            }
            "reopen_noise_floor" | "reopen_speech_level" | "reopen_tempo" | "reopen_phrase_review" | "reopen_echo_check" => {
                self.stop_echo_probe(true);
                let target = match action {
                    "reopen_noise_floor" => CalibPhase::NoiseFloor,
                    "reopen_speech_level" => CalibPhase::SpeechLevel,
                    "reopen_tempo" => CalibPhase::Tempo,
                    "reopen_phrase_review" => CalibPhase::PhraseReview,
                    _ => CalibPhase::EchoCheck,
                };
                {
                    let session = self.calibration.session_mut()?;
                    session.reopen_step(target, now)?;
                }
                self.quiesce_voice_for_calibration();
                self.sync_capture();
                self.emit_calibration();
                return Ok(self.calibration_ok_value());
            }
            "accept_noise_warning" => {
                {
                    let session = self.calibration.session_mut()?;
                    session.accept_noise_warning(now)?;
                }
                self.quiesce_voice_for_calibration();
                self.sync_capture();
                self.emit_calibration();
                return Ok(self.calibration_ok_value());
            }
            "begin" | "phrases_ok" => {}
            other => {
                return Err(VoiceError::new(
                    "calib_invalid_action",
                    format!("Unbekannte Aktion '{other}' (erlaubt: begin, phrases_ok, retry, skip_step, skip_echo, continue_standard, reopen_noise_floor, reopen_speech_level, reopen_tempo, reopen_phrase_review, reopen_echo_check, abort, accept_noise_warning)"),
                ));
            }
        }
        let aec = self.calibration_aec_active();
        let frame_ms = self.cfg.audio.frame_ms;
        let cmd = {
            let session = self.calibration.session_mut()?;
            session.begin(now, aec, frame_ms)?
        };
        match cmd {
            StepCommand::Measure { .. } => {
                self.calib_audio_error_base = self.input_transient_errors();
                if let Some(session) = self.calibration.session.as_ref() {
                    let run_id = session.measure_run_id.clone().unwrap_or_default();
                    diag::info(
                        "calibration",
                        &format!(
                            "measure=begin run_id={} phase={} duration_ms={}",
                            run_id,
                            session.phase.id(),
                            session.step_duration_target_ms
                        ),
                    );
                }
                self.stop_echo_probe(true);
                self.quiesce_voice_for_calibration();
                self.sync_capture();
                self.emit_calibration();
            }
            StepCommand::StartEchoProbe => {
                self.start_echo_probe()?;
                self.sync_capture();
                self.emit_calibration();
            }
            StepCommand::EvaluateGates => {
                self.calibration_evaluate_gates(now)?;
                self.sync_capture();
                self.emit_calibration();
            }
            StepCommand::None => {
                self.sync_capture();
                self.emit_calibration();
            }
        }
        Ok(self.calibration_ok_value())
    }

    fn calibration_evaluate_gates(&mut self, now: u64) -> VoiceResult<()> {
        let Some(session) = self.calibration.session.as_ref() else {
            return Err(VoiceError::new(
                "calib_no_session",
                "Keine Kalibrierungssitzung vorhanden",
            ));
        };
        let std = self.calibration.original.clone();
        let input = ProposalInput {
            engine_version: VOICE_VERSION.to_string(),
            profile_id: session.profile_id.clone(),
            created_ms: session.created_ms,
            now_ms: now,
            microphone_hint: Some(sanitize_device_hint(&self.deps.input.info().device)),
            threshold_db: std.threshold_db,
            noise_margin_db: std.noise_margin_db,
            max_speech_ms: std.max_speech_ms,
            pre_roll_ms: std.pre_roll_ms,
            echo_residual_margin_db: std.echo_residual_margin_db,
            post_speech_guard_ms: std.post_speech_guard_ms,
            use_standard: session.use_standard_phrases,
            standard_noise_floor_dbfs: std.noise_floor_baseline_dbfs,
            standard_speech_start_ms: std.speech_start_ms,
            standard_pause_ms: std.pause_ms,
            standard_speech_end_ms: std.speech_end_ms,
            standard_end_extension_ms: std.end_extension_ms,
            standard_max_end_ms: std.max_end_ms,
        };
        let result = self.calibration.session_mut()?.evaluate_gates(&input);
        if let Some(err) = self.calibration.session.as_ref().and_then(|s| s.error.clone()) {
            diag::info("calibration", &format!("gate_result=blocked code={}", err.code));
        }
        result
    }

    fn start_echo_probe(&mut self) -> VoiceResult<()> {
        if let Some(cancel) = self.echo_probe_cancel.take() {
            cancel.cancel();
        }
        self.calib_job_seq += 1;
        let job_id = self.calib_job_seq;
        let cancel = CancellationToken::new();
        self.echo_probe_cancel = Some(cancel.clone());
        self.echo_probe_job = Some(job_id);
        self.echo_probe_res_energy = 0.0;
        self.echo_probe_ref_frames = 0;
        let tts = self.deps.tts.clone();
        let sink = self.deps.sink.clone();
        let echo = self.echo.clone();
        let shared = self.shared.clone();
        let tx = self.update_tx.clone();
        let text = calib_acoustic::ACOUSTIC_ECHO_TEXT.to_string();
        let speed = self.cfg.tts.speed;
        let gain = self.cfg.voice.volume.clamp(0.0, 2.0);
        tokio::spawn(async move {
            run_calib_audio_job(
                CalibAudioJob::EchoProbe,
                job_id,
                tts,
                sink,
                echo,
                shared,
                tx,
                cancel,
                text,
                speed,
                gain,
                None,
            )
            .await;
        });
        self.quiesce_voice_for_calibration();
        Ok(())
    }

    fn stop_echo_probe(&mut self, reset: bool) {
        if let Some(cancel) = self.echo_probe_cancel.take() {
            cancel.cancel();
        }
        if self.echo_probe_job.take().is_some() {
            self.deps.sink.stop();
            self.echo.stop_playback();
            self.shared.set_playback_dbfs(-100.0);
        }
        if reset {
            self.echo_probe_res_energy = 0.0;
            self.echo_probe_ref_frames = 0;
        }
    }

    fn on_calibration_apply(&mut self, target: &str, adopt_steps: Option<&[String]>) -> VoiceResult<Value> {
        let target = match target {
            "session_only" => ApplyTarget::SessionOnly,
            "save_opt_in" => ApplyTarget::SaveOptIn,
            other => {
                return Err(VoiceError::new(
                    "calib_invalid_target",
                    format!("Unbekanntes Ziel '{other}' (session_only | save_opt_in)"),
                ));
            }
        };
        let now = now_utc_ms();
        if self.calibration.session.is_none() {
            return Err(VoiceError::new(
                "calib_no_session",
                "Keine Kalibrierungssitzung vorhanden",
            ));
        }
        let fp = self.calibration_device_fingerprint();
        let changed = self
            .calibration
            .session
            .as_mut()
            .map(|s| !s.check_device(&fp))
            .unwrap_or(false);
        if changed {
            self.stop_echo_probe(true);
            self.emit_calibration();
            return Err(VoiceError::new(
                "device_changed",
                "Mikrofon hat sich während der Kalibrierung geändert. Bitte neu starten.",
            ));
        }
        let (profile, values) = self.calibration.commit_apply(target, adopt_steps, now)?;
        let apply_echo = profile.echo.measured;
        apply_values_to_config(&mut self.cfg, &values, apply_echo);
        let baseline = VadBaseline::new(values.threshold_db, values.noise_floor_baseline_dbfs, 3.0);
        // Rebuild the live VAD so the applied threshold AND timings (speech
        // start/end, pause, max speech, end extension) take effect immediately.
        self.vad = EnergyVad::from_settings(&self.cfg.vad, self.cfg.audio.frame_ms);
        self.vad.apply_baseline(baseline);
        if apply_echo {
            self.echo.apply_settings(&self.cfg.voice, &self.echo_mode);
            self.reset_echo_tracking();
            self.echo.clear_decision_counters();
        }
        self.calibration.finish_apply(self.cfg.voice.pre_roll_ms);
        self.quiesce_voice_for_calibration();
        let detail = if self.calibration.pre_roll_needs_restart {
            "Kalibrierung übernommen – Pre-Roll wirkt nach Neustart"
        } else {
            "Kalibrierung übernommen"
        };
        self.set_state(self.base_idle_state(), detail);
        self.sync_capture();
        diag::info(
            "calibration",
            &format!(
                "phase=applied target={} echo_measured={} pre_roll_restart={}",
                if target == ApplyTarget::SaveOptIn { "save_opt_in" } else { "session_only" },
                apply_echo,
                self.calibration.pre_roll_needs_restart
            ),
        );
        self.emit_calibration();
        Ok(self.calibration_ok_value())
    }

    fn on_calibration_delete_session(&mut self) -> VoiceResult<Value> {
        let now = now_utc_ms();
        self.stop_echo_probe(true);
        self.calibration.discard_session(now);
        self.quiesce_voice_for_calibration();
        if self.mode == VoiceMode::Normal && !self.muted {
            self.set_state(self.base_idle_state(), "Kalibrierung verworfen – Einstellungen unverändert");
        } else {
            self.refresh_status_meta();
        }
        self.sync_capture();
        self.emit_calibration();
        Ok(self.calibration_ok_value())
    }

    fn on_calibration_delete_profile(&mut self, confirm: bool) -> VoiceResult<Value> {
        self.on_calibration_reset("profile", confirm)
    }

    fn on_calibration_reset(&mut self, scope: &str, confirm: bool) -> VoiceResult<Value> {
        let scope = match scope {
            "session" => ResetScope::Session,
            "profile" => ResetScope::Profile,
            "all" => ResetScope::All,
            other => {
                return Err(VoiceError::new(
                    "calib_invalid_scope",
                    format!("Unbekannter Bereich '{other}' (session | profile | all)"),
                ));
            }
        };
        let now = now_utc_ms();
        self.stop_echo_probe(true);
        let outcome = self.calibration.reset(scope, confirm, now)?;
        let stored_echo_measured = self.calibration.stored.as_ref().map(|p| p.echo.measured).unwrap_or(true);
        if let Some(values) = outcome.values.clone() {
            let restore_original = outcome.source == ActiveSource::Default;
            let apply_echo = if restore_original { true } else { stored_echo_measured };
            self.apply_values_to_config_reset(&values, restore_original, apply_echo);
        }
        if self.mode == VoiceMode::Normal && !self.muted && self.active_turn.is_none() {
            let detail = if outcome.message.is_empty() {
                "Kalibrierung zurückgesetzt".to_string()
            } else {
                outcome.message.clone()
            };
            self.set_state(self.base_idle_state(), detail);
        } else {
            self.refresh_status_meta();
        }
        self.sync_capture();
        let scope_id = match scope {
            ResetScope::Session => "session",
            ResetScope::Profile => "profile",
            ResetScope::All => "all",
        };
        diag::info(
            "calibration",
            &format!("phase=reset scope={scope_id} profile_deleted={}", outcome.profile_deleted),
        );
        self.emit_calibration();
        Ok(self.calibration_ok_value())
    }

    fn apply_values_to_config_reset(&mut self, values: &CurrentValues, restore_original: bool, apply_echo: bool) {
        apply_values_to_config(&mut self.cfg, values, apply_echo);
        self.vad = EnergyVad::from_settings(&self.cfg.vad, self.cfg.audio.frame_ms);
        if !restore_original {
            self.vad
                .apply_baseline(VadBaseline::new(values.threshold_db, values.noise_floor_baseline_dbfs, 3.0));
        }
        if apply_echo {
            self.echo.apply_settings(&self.cfg.voice, &self.echo_mode);
            self.reset_echo_tracking();
            self.echo.clear_decision_counters();
        }
        self.calibration.update_pre_roll_flag(self.cfg.voice.pre_roll_ms);
        if let Some(last) = self.calibration.last_apply.as_mut() {
            last.pre_roll_restart_required = self.calibration.pre_roll_needs_restart;
        }
    }

    fn on_acoustic_start(&mut self, preset_id: &str, source: &str) -> VoiceResult<Value> {
        if self.calibration.session.as_ref().map(|s| s.phase.is_active()).unwrap_or(false) {
            return Err(VoiceError::new(
                "calib_session_active",
                "Bitte zuerst die laufende Kalibrierung abbrechen.",
            ));
        }
        if self.calibration.acoustic.as_ref().map(|a| a.status.active).unwrap_or(false) {
            return Err(VoiceError::new(
                "calib_busy",
                "Es läuft bereits ein Akustik-Test. Bitte abbrechen oder warten.",
            ));
        }
        if let Some(reason) = self.calibration_start_blocked_reason() {
            return Err(VoiceError::new("calib_busy", reason));
        }
        let Some(preset) = calib_acoustic::preset(preset_id) else {
            return Err(VoiceError::new(
                "calib_invalid_preset",
                format!("Unbekannter Test '{preset_id}'"),
            ));
        };
        let source = match source {
            "" | "tts" => "tts",
            "fixture" => "fixture",
            other => {
                return Err(VoiceError::new(
                    "calib_invalid_source",
                    format!("Unbekannte Audioquelle '{other}' (tts | fixture)"),
                ));
            }
        };
        let fixture_path = self.calibration.fixture_path(&preset.id);
        let fixture_available = fixture_path.is_some();
        let fixture_samples = if source == "fixture" {
            let Some(path) = fixture_path else {
                return Err(VoiceError::new(
                    "calib_fixture_missing",
                    "Für diesen Test ist kein vorberechnetes Audio vorhanden.",
                ));
            };
            Some(load_fixture_wav(&path)?)
        } else {
            None
        };
        let now = now_utc_ms();
        if let Some(c) = self.acoustic_cancel.take() {
            c.cancel();
        }
        if let Some(h) = self.acoustic_stt_join.take() {
            h.abort();
        }
        self.calib_job_seq += 1;
        let job_id = self.calib_job_seq;
        let cancel = CancellationToken::new();
        self.acoustic_cancel = Some(cancel.clone());
        self.acoustic_job = Some(job_id);
        self.acoustic_verify_until = None;
        self.acoustic_tail_until = None;
        let run_id = format!("acoustic-{job_id}-{}", preset.id);
        let run = AcousticRun::start(now, preset.clone(), source, fixture_available, run_id.clone());
        self.calibration.acoustic = Some(run);
        self.quiesce_voice_for_calibration();
        self.reset_echo_tracking();
        self.set_state(
            VoiceState::Idle,
            format!("Akustik-Test „{}“ wird vorbereitet (ohne LLM)", preset.label),
        );
        let tts = self.deps.tts.clone();
        let sink = self.deps.sink.clone();
        let echo = self.echo.clone();
        let shared = self.shared.clone();
        let tx = self.update_tx.clone();
        let text = preset.tts_text.clone();
        let speed = self.cfg.tts.speed;
        let gain = self.cfg.voice.volume.clamp(0.0, 2.0);
        let preset_id_for_job = preset.id.clone();
        tokio::spawn(async move {
            run_calib_audio_job(
                CalibAudioJob::Acoustic { preset_id: preset_id_for_job },
                job_id,
                tts,
                sink,
                echo,
                shared,
                tx,
                cancel,
                text,
                speed,
                gain,
                fixture_samples,
            )
            .await;
        });
        diag::info(
            "calibration",
            &format!("acoustic=start run_id={run_id} preset={} source={source} fixture_available={fixture_available}", preset.id),
        );
        self.emit_calibration();
        Ok(self.calibration_ok_value())
    }

    fn on_acoustic_abort(&mut self) -> VoiceResult<Value> {
        let now = now_utc_ms();
        let active = self.calibration.acoustic.as_ref().map(|a| a.status.active).unwrap_or(false);
        if active {
            let decision = self.echo.snapshot().last_decision;
            if let Some(run) = self.calibration.acoustic.as_mut() {
                if run.status.active {
                    run.status.guard_decision = decision;
                    run.abort(now);
                }
            }
            self.finish_acoustic_test();
        }
        Ok(self.calibration_ok_value())
    }

    fn finish_acoustic_test(&mut self) {
        if let Some(c) = self.acoustic_cancel.take() {
            c.cancel();
        }
        if let Some(h) = self.acoustic_stt_join.take() {
            h.abort();
        }
        self.acoustic_job = None;
        self.acoustic_verify_until = None;
        self.acoustic_tail_until = None;
        self.deps.sink.stop();
        self.echo.stop_playback();
        self.shared.set_playback_dbfs(-100.0);
        self.shared.disarm_post_speech_guard();
        self.reset_barge();
        self.barge_phrase_frames = 0;
        self.barge_phrase_idle_frames = 0;
        self.clear_pre_roll();
        self.vad.reset_utterance();
        if let Some(run) = self.calibration.acoustic.as_ref() {
            let cand = run.status.last_candidate.as_ref();
            diag::info(
                "calibration",
                &format!(
                    "acoustic=finished run_id={} preset={} phase={} outcome={:?} passed={:?} ended_by={:?} elapsed_ms={} prepare_ms={} window_ms={} played_ms={:?} speech_detected={} candidate={} margin_db={:?}",
                    run.status.run_id,
                    run.status.test_id.clone().unwrap_or_default(),
                    run.status.phase,
                    run.status.outcome,
                    run.status.passed,
                    run.status.ended_by,
                    run.status.elapsed_ms,
                    run.status.prepare_ms,
                    run.status.window_ms,
                    run.status.played_ms,
                    run.status.speech_detected,
                    cand.map(|c| c.decision.as_str()).unwrap_or("-"),
                    cand.map(|c| c.margin_db),
                ),
            );
        }
        if self.mode == VoiceMode::Normal && !self.muted {
            self.buffer_origin = if self.wake_gate_mode() {
                ListenOrigin::WakeGate
            } else {
                ListenOrigin::Direct
            };
            self.set_state(VoiceState::Idle, "Bereit");
        } else {
            self.refresh_status_meta();
        }
        self.sync_capture();
        self.emit_calibration();
    }

    fn acoustic_trigger_barge(&mut self, keep_frames: usize, now: Instant) {
        if let Some(c) = self.acoustic_cancel.take() {
            c.cancel();
        }
        self.deps.sink.stop();
        self.shared.set_playback_dbfs(-100.0);
        self.echo.stop_playback();
        self.echo.note_accepted_barge_in();
        self.shared.disarm_post_speech_guard();
        let pcm = self.take_pre_roll_suffix(keep_frames);
        self.reset_barge();
        self.barge_phrase_frames = 0;
        self.barge_phrase_idle_frames = 0;
        self.acoustic_verify_until = Some(now + Duration::from_millis(3_000));
        self.acoustic_tail_until = None;
        let decision = self.echo.snapshot().last_decision;
        if let Some(run) = self.calibration.acoustic.as_mut() {
            run.status.guard_decision = decision;
            run.status.reason = "Unterbrechung erkannt – Erkennung des Gesagten läuft …".to_string();
        }
        let job_id = self.acoustic_job.unwrap_or(0);
        let tx = self.update_tx.clone();
        let stt = self.deps.stt.clone();
        let language = self.cfg.voice.language.clone();
        if let Some(h) = self.acoustic_stt_join.take() {
            h.abort();
        }
        let handle = tokio::spawn(async move {
            let result = stt.transcribe(&pcm, TARGET_SAMPLE_RATE, &language).await;
            let _ = tx.send(TurnUpdate::AcousticSttDone { job_id, result }).await;
        });
        self.acoustic_stt_join = Some(handle);
        self.emit_calibration();
    }

    /// Cumulative CPAL/audio input errors reported by the capture backend
    /// (health field `transientErrors`; 0 for manual/WAV inputs).
    fn input_transient_errors(&self) -> u64 {
        self.deps
            .input
            .status()
            .get("transientErrors")
            .and_then(|v| v.as_u64())
            .unwrap_or(0)
    }

    fn calibration_audio_errors(&self) -> u32 {
        self.input_transient_errors()
            .saturating_sub(self.calib_audio_error_base)
            .min(u32::MAX as u64) as u32
    }

    fn handle_calibration_audio(
        &mut self,
        frame: &[f32],
        raw_frame: &[f32],
        echo_frame: &EchoFrame,
        _vad_frame: &crate::vad::VadFrame,
        _raw_analysis: &AudioAnalysis,
        now: Instant,
    ) {
        if self.calibration.acoustic.as_ref().map(|a| a.status.active).unwrap_or(false) {
            self.handle_acoustic_frame(frame, echo_frame, _vad_frame, _raw_analysis, now);
            return;
        }
        let now_u = now_utc_ms();
        let mut finalized = false;
        let audio_errors = self.calibration_audio_errors();
        if let Some(session) = self.calibration.session.as_mut() {
            if session.measuring {
                session.set_audio_errors(audio_errors);
                match session.phase {
                    CalibPhase::EchoCheck => {
                        if echo_frame.reference_active {
                            let db = echo_frame.residual_dbfs.clamp(-100.0, 0.0) as f64;
                            self.echo_probe_res_energy += 10_f64.powf(db / 10.0);
                            self.echo_probe_ref_frames += 1;
                        }
                    }
                    CalibPhase::NoiseFloor | CalibPhase::SpeechLevel | CalibPhase::Tempo => {
                        let hint = self.cfg.vad.threshold_db;
                        if session.record_frame_with_raw(frame, raw_frame, now_u, hint) {
                            let _ = session.finalize_measure(now_u);
                            finalized = true;
                        }
                    }
                    _ => {}
                }
            }
        }
        if finalized {
            if self.calibration.session.as_ref().map(|s| s.phase) == Some(CalibPhase::GateEvaluation) {
                let _ = self.calibration_evaluate_gates(now_u);
            }
            self.sync_capture();
            self.emit_calibration();
        }
        if finalized {
            self.log_calibration_noise_result();
        }
    }

    /// Write one aggregated log line per completed noise-floor measurement
    /// run (unique run_id, no raw audio, no samples).
    fn log_calibration_noise_result(&mut self) {
        let Some(session) = self.calibration.session.as_ref() else {
            return;
        };
        let Some(sum) = session.last_noise_summary.as_ref() else {
            return;
        };
        if sum.run_id.is_empty() || self.last_logged_noise_run.as_deref() == Some(sum.run_id.as_str()) {
            return;
        }
        self.last_logged_noise_run = Some(sum.run_id.clone());
        let class = session.noise_class.map(|c| c.id()).unwrap_or("none");
        let gates_passed = session.noise_eval.as_ref().map(|e| e.passed).unwrap_or(false);
        diag::info(
            "calibration",
            &format!(
                "noise=finished run_id={} class={} extended={} gates_passed={} duration_ms={} frames={}/{} missing={} audio_errors={} p10={:.1} p50={:.1} p90={:.1} frames_at_floor={} active_median={:.1} active_valid={} active_frames={} zero_frames={} near_silent_frames={} silent_frames={} silent_ratio={:.3} quiet_frames={} quiet_ratio={:.3} quiet_ms={} dropout_frames={} interruption_ratio={:.3} longest_interruption_ms={} stability={:.1} outlier_ratio={:.3} speech_ratio={:.3} clipping_ratio={:.5} pre_aec_p50={:.1} post_aec_p50={:.1} delta_mean={:.1} delta_min={:.1} delta_max={:.1}",
                sum.run_id,
                class,
                session.noise_extended,
                gates_passed,
                sum.duration_ms,
                sum.received_frames,
                sum.expected_frames,
                sum.missing_frames,
                sum.audio_errors,
                sum.p10_dbfs,
                sum.p50_dbfs,
                sum.p90_dbfs,
                sum.frames_at_floor,
                sum.active_median_dbfs,
                sum.active_reference_valid,
                sum.active_frames,
                sum.zero_frames,
                sum.near_silent_frames,
                sum.silent_frames,
                sum.silent_ratio,
                sum.quiet_frames,
                sum.quiet_ratio,
                sum.quiet_ms,
                sum.dropout_frames,
                sum.interruption_ratio,
                sum.longest_interruption_ms,
                sum.stability_db,
                sum.outlier_ratio,
                sum.speech_ratio,
                sum.clipping_ratio,
                sum.pre_aec_p50_dbfs,
                sum.post_aec_p50_dbfs,
                sum.pre_post_delta_mean_db,
                sum.pre_post_delta_min_db,
                sum.pre_post_delta_max_db,
            ),
        );
    }

    fn handle_acoustic_frame(
        &mut self,
        frame: &[f32],
        echo_frame: &EchoFrame,
        vad_frame: &crate::vad::VadFrame,
        raw_analysis: &AudioAnalysis,
        now: Instant,
    ) {
        let phase = self
            .calibration
            .acoustic
            .as_ref()
            .map(|a| a.status.phase.clone())
            .unwrap_or_default();
        if phase != "playing" && phase != "listening" {
            return;
        }
        if self.acoustic_verify_until.is_some() {
            return;
        }
        if self.calibration.acoustic.as_ref().map(|a| !a.status.active).unwrap_or(true) {
            return;
        }
        let frame_ms = self.cfg.audio.frame_ms;
        self.push_pre_roll_with_limit(frame, self.barge_pre_roll_max_frames);
        let mut trigger_keep: Option<usize> = None;
        let mut allowed_candidate = false;
        let recent_ref_dbfs = self.echo_recent_ref_db.iter().copied().fold(-100.0_f32, f32::max);
        if self.cfg.voice.barge_in && self.cfg.voice.barge_in_vad {
            let candidate = self.echo_barge_allowed(
                echo_frame,
                vad_frame.speech_candidate,
                vad_frame.probability,
                raw_analysis.rms_dbfs,
                recent_ref_dbfs,
            );
            allowed_candidate = candidate;
            if candidate {
                if self.barge_phrase_frames == 0 {
                    self.barge_phrase_frames = 1;
                } else {
                    self.barge_phrase_frames = self.barge_phrase_frames.saturating_add(1);
                }
                self.barge_phrase_idle_frames = 0;
            } else if self.barge_phrase_frames > 0 {
                self.barge_phrase_frames = self.barge_phrase_frames.saturating_add(1);
                if vad_frame.speech_candidate || vad_frame.event == VadEvent::SpeechStart {
                    self.barge_phrase_idle_frames = 0;
                } else {
                    self.barge_phrase_idle_frames = self.barge_phrase_idle_frames.saturating_add(1);
                }
                let idle_ms = self.barge_phrase_idle_frames.saturating_mul(frame_ms as usize);
                if idle_ms > 600 || self.barge_phrase_frames >= self.barge_pre_roll_max_frames {
                    self.barge_phrase_frames = 0;
                    self.barge_phrase_idle_frames = 0;
                }
            }
            let before_run = self.barge.run_ms();
            let started = self.barge.observe(candidate, frame_ms, self.cfg.vad.barge_gap_ms, self.cfg.vad.barge_window_ms);
            if started {
                self.barge_start = Some(now);
            }
            if before_run > 0 && self.barge.run_ms() == 0 {
                self.barge_start = None;
            }
            if self.barge.run_ms() == 0 {
                self.barge_start = None;
            } else if let Some(start) = self.barge_start {
                if elapsed_ms(start) > self.cfg.vad.barge_window_ms as f64 {
                    self.reset_barge();
                }
            }
            if self.barge.run_ms() >= self.cfg.vad.barge_in_min_ms {
                let lead_frames = ((120 + frame_ms - 1) / frame_ms) as usize;
                let max_phrase = self.barge_pre_roll_max_frames.saturating_sub(lead_frames.max(1)).max(1);
                let phrase_frames = self.barge_phrase_frames.max(self.barge.span_frames()).min(max_phrase);
                trigger_keep = Some(phrase_frames + lead_frames.max(1));
            }
        }
        let decision = self.echo.snapshot().last_decision;
        let speech_now = vad_frame.speech_candidate || vad_frame.in_speech;
        let tail_guard_active = self.echo_tail_guard_until.map(|t| now < t).unwrap_or(false);
        let now_u = now_utc_ms();
        // Quiet tail frames must not overwrite the event-time evidence.
        let meaningful = phase == "playing" || echo_frame.reference_active || speech_now;
        let (threshold_dbfs, margin_db) = acoustic_acceptance_threshold(
            self.echo_mode == "headset",
            echo_frame.reference_active,
            echo_frame.residual_dbfs,
            raw_analysis.rms_dbfs,
            echo_frame.reference_dbfs,
            recent_ref_dbfs,
            vad_frame.speech_candidate,
            self.echo_residual_baseline_db,
            self.echo.snapshot().measured_suppression_db,
            tail_guard_active,
            self.cfg.voice.echo_residual_margin_db,
        );
        let accepted_now = trigger_keep.is_some();
        let mut log_candidate: Option<crate::calibration::acoustic::AcousticCandidate> = None;
        if let Some(run) = self.calibration.acoustic.as_mut() {
            // Closing values of the quiet tail are kept separately.
            run.status.final_raw_dbfs = Some(raw_analysis.rms_dbfs);
            run.status.final_residual_dbfs = Some(echo_frame.residual_dbfs);
            run.status.final_reference_dbfs = Some(echo_frame.reference_dbfs);
            run.status.final_reference_active = echo_frame.reference_active;
            run.status.final_vad_speech = speech_now;
            run.status.final_vad_probability = Some(vad_frame.probability);
            run.status.final_guard_decision = decision.clone();
            if meaningful {
                run.status.guard_decision = decision.clone();
            } else if run.status.guard_decision.is_empty() {
                // Fallback when an instant playback ends before any test-window frame.
                run.status.guard_decision = decision.clone();
            }
            if meaningful {
                run.status.live_raw_dbfs = Some(raw_analysis.rms_dbfs);
                run.status.live_residual_dbfs = Some(echo_frame.residual_dbfs);
                run.status.live_reference_dbfs = Some(echo_frame.reference_dbfs);
                run.status.live_reference_active = echo_frame.reference_active;
                run.status.live_vad_speech = speech_now;
                run.status.live_vad_probability = Some(vad_frame.probability);
            }
            if speech_now {
                run.status.speech_detected = true;
                run.status.speech_vad_max = Some(
                    run.status
                        .speech_vad_max
                        .map(|v| v.max(vad_frame.probability))
                        .unwrap_or(vad_frame.probability),
                );
                run.status.speech_peak_raw_dbfs = Some(
                    run.status
                        .speech_peak_raw_dbfs
                        .map(|v| v.max(raw_analysis.rms_dbfs))
                        .unwrap_or(raw_analysis.rms_dbfs),
                );
            }
            if speech_now || allowed_candidate {
                let cand = crate::calibration::acoustic::AcousticCandidate {
                    at_ms: now_u.saturating_sub(run.status.started_ms),
                    decision: decision.clone(),
                    accepted: accepted_now,
                    residual_dbfs: echo_frame.residual_dbfs,
                    raw_dbfs: raw_analysis.rms_dbfs,
                    reference_dbfs: echo_frame.reference_dbfs,
                    reference_active: echo_frame.reference_active,
                    recent_reference_dbfs: recent_ref_dbfs,
                    threshold_dbfs,
                    margin_db,
                    vad_probability: vad_frame.probability,
                    tail_guard: tail_guard_active,
                };
                let replace = match run.status.last_candidate.as_ref() {
                    None => true,
                    Some(prev) => {
                        (accepted_now && !prev.accepted)
                            || (prev.accepted == accepted_now && cand.margin_db > prev.margin_db + 0.05)
                    }
                };
                if replace {
                    run.status.last_candidate = Some(cand.clone());
                    if accepted_now {
                        run.status.guard_decision = decision.clone();
                    }
                    log_candidate = Some(cand);
                }
            }
        }
        if let Some(cand) = log_candidate {
            if let Some(run) = self.calibration.acoustic.as_ref() {
                diag::info(
                    "calibration",
                    &format!(
                        "acoustic=candidate run_id={} decision={} accepted={} residual={:.1}dBFS raw={:.1}dBFS ref={:.1}dBFS recent_ref={:.1}dBFS threshold={:.1}dBFS margin_db={:+.1} vad={:.2} tail_guard={} at_ms={}",
                        run.status.run_id,
                        cand.decision,
                        cand.accepted,
                        cand.residual_dbfs,
                        cand.raw_dbfs,
                        cand.reference_dbfs,
                        cand.recent_reference_dbfs,
                        cand.threshold_dbfs,
                        cand.margin_db,
                        cand.vad_probability,
                        cand.tail_guard,
                        cand.at_ms
                    ),
                );
            }
        }
        if let Some(keep) = trigger_keep {
            self.acoustic_trigger_barge(keep, now);
        }
    }

    fn calibration_tick(&mut self, now: Instant) {
        let now_u = now_utc_ms();
        let mut changed = false;
        // Device change while a session is active: fail safe, never auto-apply.
        let fp = self.calibration_device_fingerprint();
        let mut device_changed = false;
        if let Some(session) = self.calibration.session.as_mut() {
            if session.phase.is_active() && session.phase != CalibPhase::Failed && !session.check_device(&fp) {
                device_changed = true;
            }
        }
        if device_changed {
            self.stop_echo_probe(true);
            if let Some(session) = self.calibration.session.as_mut() {
                session.phase = CalibPhase::Failed;
                session.failed_step = Some(CalibPhase::Review);
                session.error = Some(crate::calibration::session::CalibError::new(
                    "device_changed",
                    "Mikrofon hat sich während der Kalibrierung geändert. Bitte Sitzung neu starten.",
                ));
                session.clear_meter();
            }
            diag::info("calibration", "phase=failed code=device_changed");
            changed = true;
        }
        let mut measure_due = false;
        let mut echo_due = false;
        let mut session_timeout = false;
        if let Some(session) = self.calibration.session.as_mut() {
            match session.check_deadlines(now_u) {
                DeadlineEvent::MeasureDue => {
                    if session.phase == CalibPhase::EchoCheck {
                        echo_due = true;
                    } else {
                        measure_due = true;
                    }
                }
                DeadlineEvent::SessionTimeout => session_timeout = true,
                DeadlineEvent::None => {}
            }
        }
        if echo_due || session_timeout {
            self.stop_echo_probe(true);
        }
        if let Some(session) = self.calibration.session.as_mut() {
            if echo_due {
                let _ = session.echo_timeout(now_u);
                changed = true;
            }
            if session_timeout {
                changed = true;
            }
        }
        if measure_due {
            let audio_errors = self.calibration_audio_errors();
            if let Some(session) = self.calibration.session.as_mut() {
                session.set_audio_errors(audio_errors);
                let _ = session.finalize_measure(now_u);
            }
            changed = true;
            if self.calibration.session.as_ref().map(|s| s.phase) == Some(CalibPhase::GateEvaluation) {
                let _ = self.calibration_evaluate_gates(now_u);
            }
            self.log_calibration_noise_result();
        }
        let acoustic_active = self.calibration.acoustic.as_ref().map(|a| a.status.active).unwrap_or(false);
        if acoustic_active {
            if let Some(until) = self.acoustic_verify_until {
                if now >= until {
                    self.acoustic_verify_until = None;
                    if let Some(run) = self.calibration.acoustic.as_mut() {
                        run.accept(now_u, None);
                    }
                    self.finish_acoustic_test();
                    return;
                }
            }
            if let Some(until) = self.acoustic_tail_until {
                if now >= until {
                    self.acoustic_tail_until = None;
                    if let Some(run) = self.calibration.acoustic.as_mut() {
                        run.finish_no_barge(now_u);
                    }
                    self.finish_acoustic_test();
                    return;
                }
            }
            let timed_out = self
                .calibration
                .acoustic
                .as_ref()
                .map(|a| a.timed_out(now_u))
                .unwrap_or(false);
            if timed_out {
                if let Some(c) = self.acoustic_cancel.take() {
                    c.cancel();
                }
                                    if let Some(run) = self.calibration.acoustic.as_mut() {
                        run.timeout(now_u);
                    }
                self.finish_acoustic_test();
                return;
            }
        }
        if changed {
            self.sync_capture();
        }
        if changed || acoustic_active || self.calibration.session.as_ref().map(|s| s.measuring).unwrap_or(false) {
            self.emit_calibration();
        }
    }

    async fn handle_turn_update(&mut self, update: TurnUpdate) {
        match update {
            TurnUpdate::Speaking { turn_id } => {
                if let Some(active) = &self.active_turn {
                    if active.turn_id == turn_id && !active.cancel.is_cancelled() && self.mode != VoiceMode::Offline {
                        self.set_state(VoiceState::Speaking, "Sprachausgabe laeuft");
                    }
                }
            }
            TurnUpdate::Finished { turn_id, metrics, outcome } => {
                let matches = self
                    .active_turn
                    .as_ref()
                    .map(|t| t.turn_id == turn_id)
                    .unwrap_or(false);
                if !matches {
                    return;
                }
                self.active_turn = None;
                if !self.deps.sink.feeds_echo_reference() {
                    self.echo.stop_playback();
                }
                self.echo.set_half_duplex_engaged(false);
                self.echo_suppressed_ms = 0;
                self.echo_reject_logged = false;
                // V05B: publish routing/performance state before the turn metrics,
                // so API clients never see a stale Pocket voice/fallback value.
                self.refresh_status_meta();
                self.barge_guard_until = None;
                self.reset_barge();
                self.barge_turn = false;
                self.vad.reset_utterance();
                self.clear_pre_roll();
                if matches!(&outcome, TurnOutcome::EmptyTranscript) && metrics.speech_ms >= 5000.0 {
                    if let Some(rms) = self.last_capture_rms_dbfs {
                        let peak = self.last_capture_peak_dbfs.unwrap_or(-100.0);
                        let before = self.vad.noise_floor_db();
                        let after = self.vad.learn_noise_from_empty(rms);
                        diag::info(
                            "vad",
                            &format!(
                                "Leeres Langtranskript: speech_ms={:.1} rms={:.1}dBFS peak={:.1}dBFS noise_floor {:.1}->{:.1}dBFS",
                                metrics.speech_ms, rms, peak, before, after
                            ),
                        );
                        self.shared.diag.log_event(
                            "vad_noise_learn",
                            json!({
                                "turnId": turn_id,
                                "speechMs": metrics.speech_ms,
                                "rmsDbfs": rms,
                                "peakDbfs": peak,
                                "noiseFloorBeforeDbfs": before,
                                "noiseFloorAfterDbfs": after,
                            }),
                        );
                    }
                }
                match &outcome {
                    TurnOutcome::Completed => {
                        self.shared.emit(
                            "voice.turn",
                            json!({ "phase": "final", "turnId": turn_id, "outcome": "completed" }),
                        );
                        self.record_metrics(metrics);
                        self.enter_followup_or_idle("Antwort abgeschlossen");
                    }
                    TurnOutcome::Clarify => {
                        self.shared.emit(
                            "voice.turn",
                            json!({ "phase": "final", "turnId": turn_id, "outcome": "clarify" }),
                        );
                        self.record_metrics(metrics);
                        self.enter_followup_or_idle("Rueckfrage gestellt");
                    }
                    TurnOutcome::Stopped => {
                        self.shared.emit(
                            "voice.turn",
                            json!({ "phase": "final", "turnId": turn_id, "outcome": "stopped" }),
                        );
                        self.record_metrics(metrics);
                        self.enter_followup_or_idle("Gestoppt");
                    }
                    TurnOutcome::NoMatch => {
                        self.shared.emit(
                            "voice.turn",
                            json!({ "phase": "final", "turnId": turn_id, "outcome": "wake_only" }),
                        );
                        self.record_metrics(metrics);
                        self.enter_followup_or_idle("Wake-Word erkannt");
                    }
                    TurnOutcome::EmptyTranscript => {
                        self.shared.emit(
                            "voice.turn",
                            json!({ "phase": "final", "turnId": turn_id, "outcome": "empty_transcript" }),
                        );
                        self.record_metrics(metrics);
                        self.enter_followup_or_idle("Keine Sprache erkannt");
                    }
                    TurnOutcome::Rejected => {
                        self.shared.emit(
                            "voice.turn",
                            json!({ "phase": "final", "turnId": turn_id, "outcome": "rejected" }),
                        );
                        self.record_metrics(metrics);
                        self.wake_followup_until = None;
                        self.buffer_origin = if self.wake_gate_mode() { ListenOrigin::WakeGate } else { ListenOrigin::Direct };
                        let base = self.base_idle_state();
                        self.set_state(base, "Stimme nicht erkannt – Anfrage ignoriert");
                    }
                    TurnOutcome::Ended => {
                        self.shared.emit(
                            "voice.turn",
                            json!({ "phase": "final", "turnId": turn_id, "outcome": "ended" }),
                        );
                        self.record_metrics(metrics);
                        self.wake_followup_until = None;
                        self.buffer_origin = if self.wake_gate_mode() { ListenOrigin::WakeGate } else { ListenOrigin::Direct };
                        self.wake_worker_reset();
                        let base = self.base_idle_state();
                        self.set_state(base, "Gespräch beendet");
                    }
                    TurnOutcome::Error(err) => {
                        self.shared.emit(
                            "voice.turn",
                            json!({
                                "phase": "final",
                                "turnId": turn_id,
                                "outcome": "error",
                                "code": err.code,
                            }),
                        );
                        self.emit_error_with_turn(err, "turn", Some(turn_id.clone()));
                        self.record_metrics(metrics);
                        self.wake_followup_until = None;
                        self.buffer_origin = if self.wake_gate_mode() { ListenOrigin::WakeGate } else { ListenOrigin::Direct };
                        let base = self.base_idle_state();
                        self.set_state(base, format!("Fehler: {} ({})", err.message, err.code));
                    }
                }
                self.last_capture_rms_dbfs = None;
                self.last_capture_peak_dbfs = None;
                self.sync_capture();
                // V05B: refresh routing/performance diagnostics after the turn
                // (pocket voice/fallback state changed during synthesis).
                self.refresh_status_meta();
            }
            TurnUpdate::WakeRestarted { result } => {
                self.wake_restart_pending = false;
                match result {
                    Ok(worker) => {
                        self.wake_restarts += 1;
                        self.wake_last_restart_ms = Some(now_ms());
                        self.wake_restart_backoff_ms = 1_000;
                        self.wake_next_restart_at = None;
                        self.deps.wake = Some(worker.clone());
                        self.wake_rx = Some(worker.subscribe());
                        diag::info(
                            "wake-worker",
                            &format!(
                                "Wake-Worker wiederhergestellt (Neustarts: {}, bereit in {:.0} ms)",
                                self.wake_restarts,
                                worker.info().ready_ms
                            ),
                        );
                        self.shared.emit(
                            "voice.recovery",
                            json!({
                                "component": "wake-worker",
                                "recovered": true,
                                "restarts": self.wake_restarts,
                                "detail": "Wake-Worker neu gestartet und bereit",
                            }),
                        );
                    }
                    Err(err) => {
                        let backoff = self.wake_restart_backoff_ms;
                        self.wake_restart_backoff_ms = (backoff * 2).min(30_000);
                        self.wake_next_restart_at =
                            Some(Instant::now() + Duration::from_millis(backoff));
                        self.deps.wake = None;
                        diag::error(
                            "wake-worker",
                            &format!(
                                "Wake-Worker-Neustart fehlgeschlagen ({}); erneuter Versuch in {} ms",
                                err.message, backoff
                            ),
                        );
                        self.shared.emit(
                            "voice.worker",
                            json!({
                                "component": "wake-worker",
                                "status": "restart_failed",
                                "retryInMs": backoff,
                                "detail": err.message,
                            }),
                        );
                    }
                }
                self.refresh_status_meta();
            }
            TurnUpdate::WakeResult { result, pcm, started } => {
                self.wake_gate_active = false;
                // A wake trigger (openWakeWord or another path) already moved
                // the engine out of IDLE while the STT gate was running.
                if self.state != VoiceState::Idle || self.wake_followup_until.is_some() || self.active_turn.is_some() {
                    return;
                }
                match result {
                    Err(err) => {
                        self.emit_error(&err, "wake_gate_stt");
                    }
                    Ok(stt) => {
                        let matched = match_wake_phrase(&stt.text, &self.cfg.voice.wake_phrases);
                        let total_ms = elapsed_ms(started);
                        diag::info(
                            "wake",
                            &format!(
                                "path=stt-gate matched={} stt_ms={:.1} total_ms={:.1} chars={}",
                                matched.matched, stt.latency_ms, total_ms, stt.text.chars().count()
                            ),
                        );
                        self.shared.diag.log_event(
                            "wake",
                            json!({
                                "path": "stt-gate",
                                "matched": matched.matched,
                                "hasCommand": matched.command.is_some(),
                                "sttMs": stt.latency_ms,
                                "totalMs": total_ms,
                                "chars": stt.text.chars().count(),
                                "mock": stt.provider.mock,
                            }),
                        );
                        if !matched.matched {
                            self.shared.emit(
                                "voice.wake",
                                json!({ "matched": false, "engine": "stt-gate", "detail": "kein Wake-Word erkannt", "sttMs": stt.latency_ms, "totalMs": total_ms }),
                            );
                            self.refresh_status_meta();
                            return;
                        }
                        self.shared.emit(
                            "voice.wake",
                            json!({
                                "matched": true,
                                "engine": "stt-gate",
                                "phrase": matched.phrase,
                                "hasCommand": matched.command.is_some(),
                                "sttMs": stt.latency_ms,
                                "totalMs": total_ms,
                                "mock": stt.provider.mock,
                            }),
                        );
                        if let Some(command) = matched.command {
                            let mut cmd_stt = stt.clone();
                            cmd_stt.text = command;
                            cmd_stt.latency_ms = stt.latency_ms;
                            let speech_ms = stt.audio_ms;
                            self.start_turn(pcm, speech_ms, "wake-word".to_string(), Some(cmd_stt));
                        } else {
                            let window_ms = self.cfg.voice.wake_followup_ms.max(1_500);
                            self.wake_followup_until = Some(Instant::now() + Duration::from_millis(window_ms));
                            self.buffer_origin = ListenOrigin::Direct;
                            self.buffer_active = false;
                            self.buffer.clear();
                            self.clear_pre_roll();
                            self.vad.reset_utterance();
                            self.wake_worker_reset();
                            self.set_state(VoiceState::Listening, "Wake-Word erkannt – warte auf Befehl");
                            self.sync_capture();
                        }
                    }
                }
            }
            TurnUpdate::VoiceIdResult { action, result } => {
                let detail = match &result {
                    Ok(_) if action == "enroll" => "Stimmprofil eingelernt (nur Embedding gespeichert)".to_string(),
                    Ok(_) => "Stimmprofil geloescht".to_string(),
                    Err(err) => format!("Voice-ID: {}", err.message),
                };
                match result {
                    Ok(data) => {
                        let status = match &self.deps.voice_id {
                            Some(service) => service.refresh().await,
                            None => self.voice_id_fallback.clone(),
                        };
                        self.voice_id_fallback = status.clone();
                        self.shared.emit(
                            "voice.voiceid",
                            json!({
                                "phase": format!("{action}_ok"),
                                "action": action,
                                "status": status,
                                "data": data,
                            }),
                        );
                    }
                    Err(err) => {
                        self.emit_error(&err, "voiceid");
                        self.shared.emit(
                            "voice.voiceid",
                            json!({
                                "phase": format!("{action}_error"),
                                "action": action,
                                "code": err.code,
                                "message": err.message,
                            }),
                        );
                    }
                }
                if self.state == VoiceState::Idle || self.state == VoiceState::FollowUp {
                    let base = self.base_idle_state();
                    self.wake_followup_until = None;
                    self.set_state(base, detail);
                    self.sync_capture();
                }
                self.refresh_status_meta();
            }
            // ---------------------------------------------------- V06C-EARLY
            TurnUpdate::CalibAudioStarted { job_id, acoustic, preset_id } => {
                if !acoustic || self.acoustic_job != Some(job_id) {
                    return;
                }
                let _ = preset_id;
                let now_u = now_utc_ms();
                let mut started = false;
                if let Some(run) = self.calibration.acoustic.as_mut() {
                    if run.status.active {
                        run.mark_playing(now_u, "Sprachausgabe läuft – Unterbrechung jetzt möglich.");
                        started = true;
                    }
                }
                if !started {
                    return;
                }
                self.set_state(VoiceState::Speaking, "Akustik-Test: Sprachausgabe läuft (ohne LLM)");
                self.sync_capture();
                if !self.capture_active {
                    if let Some(run) = self.calibration.acoustic.as_mut() {
                        run.fail(now_u, "Mikrofon nicht verfügbar – Test konnte nicht starten.");
                    }
                    self.finish_acoustic_test();
                    return;
                }
                self.emit_calibration();
            }
            TurnUpdate::CalibAudioDone { job_id, acoustic, preset_id, result } => {
                let _ = preset_id;
                let now = Instant::now();
                let now_u = now_utc_ms();
                if !acoustic {
                    if self.echo_probe_job != Some(job_id) {
                        return;
                    }
                    self.echo_probe_job = None;
                    self.echo_probe_cancel = None;
                    match result {
                        Ok(res) => {
                            let mic_db = if self.echo_probe_ref_frames > 0 {
                                (10.0
                                    * ((self.echo_probe_res_energy / self.echo_probe_ref_frames as f64).max(1e-12))
                                        .log10()) as f32
                            } else {
                                res.level_dbfs
                            };
                            let aec = self.calibration_aec_active();
                            let mut finished = false;
                            if let Some(session) = self.calibration.session.as_mut() {
                                if session.phase == CalibPhase::EchoCheck {
                                    let _ = session.finish_echo_probe(now_u, res.played_ms, res.level_dbfs, mic_db, aec);
                                    finished = true;
                                }
                            }
                            self.echo_probe_res_energy = 0.0;
                            self.echo_probe_ref_frames = 0;
                            if finished
                                && self.calibration.session.as_ref().map(|s| s.phase) == Some(CalibPhase::GateEvaluation)
                            {
                                let _ = self.calibration_evaluate_gates(now_u);
                            }
                            self.sync_capture();
                            self.emit_calibration();
                        }
                        Err(err) if err.code == "cancelled" => {}
                        Err(_) => {
                            if let Some(session) = self.calibration.session.as_mut() {
                                if session.phase == CalibPhase::EchoCheck {
                                    session.phase = CalibPhase::Failed;
                                    session.failed_step = Some(CalibPhase::EchoCheck);
                                    session.error = Some(crate::calibration::session::CalibError::new(
                                        "calib_playback_failed",
                                        "Echo-Testton konnte nicht wiedergegeben werden. Bitte Ausgabe prüfen und wiederholen.",
                                    ));
                                    session.clear_meter();
                                }
                            }
                            self.stop_echo_probe(true);
                            self.sync_capture();
                            self.emit_calibration();
                        }
                    }
                    return;
                }
                if self.acoustic_job != Some(job_id) {
                    return;
                }
                match result {
                    Ok(res) => {
                        let provider_label = match (res.provider.as_deref(), res.model.as_deref()) {
                            (Some(p), Some(m)) => Some(format!("{p} / {m}")),
                            (Some(p), None) => Some(p.to_string()),
                            _ => None,
                        };
                        self.shared.arm_post_speech_guard(self.cfg.voice.post_speech_guard_ms);
                        let played_ms = res.played_ms;
                        if let Some(run) = self.calibration.acoustic.as_mut() {
                            if run.status.active {
                                run.set_audio(provider_label, Some(played_ms));
                                run.mark_listening_tail(now_u);
                            }
                        }
                        self.acoustic_tail_until = Some(now + Duration::from_millis(calib_acoustic::ACOUSTIC_TAIL_MS as u64));
                        self.emit_calibration();
                    }
                    Err(err) if err.code == "cancelled" => {}
                    Err(_) => {
                        if let Some(run) = self.calibration.acoustic.as_mut() {
                            if run.status.active {
                                run.fail(now_u, "Testaudio konnte nicht erzeugt oder abgespielt werden. Bitte TTS/Ausgabe prüfen und wiederholen.");
                            }
                        }
                        self.finish_acoustic_test();
                    }
                }
            }
            TurnUpdate::AcousticSttDone { job_id, result } => {
                if self.acoustic_job != Some(job_id) || self.acoustic_verify_until.is_none() {
                    return;
                }
                self.acoustic_verify_until = None;
                let now_u = now_utc_ms();
                let recognized = match result {
                    Ok(stt) => {
                        let text = stt.text.trim().to_string();
                        if text.is_empty() { None } else { Some(text) }
                    }
                    Err(_) => None,
                };
                if let Some(run) = self.calibration.acoustic.as_mut() {
                    if run.status.active {
                        run.accept(now_u, recognized);
                    }
                }
                self.finish_acoustic_test();
            }
        }
    }
}

async fn wait_until(deadline: Option<Instant>) {
    match deadline {
        Some(t) => tokio::time::sleep_until(tokio::time::Instant::from_std(t)).await,
        None => std::future::pending::<()>().await,
    }
}

// ------------------------------------------------------------------- turn

struct TurnContext {
    turn_id: String,
    pcm: Vec<f32>,
    speech_ms: f64,
    source: String,
    pretranscript: Option<SttResult>,
    cfg: EngineConfig,
    stt: SharedStt,
    tts: SharedTts,
    brain: SharedBrain,
    sink: Arc<dyn AudioSink>,
    shared: Arc<Shared>,
    echo: Arc<EchoRuntime>,
    cancel: CancellationToken,
    update_tx: mpsc::Sender<TurnUpdate>,
    finalized_at: Instant,
    metrics: TurnMetrics,
    voice_id: Option<Arc<VoiceIdService>>,
    progress: Arc<std::sync::Mutex<TurnMetrics>>,
    /// V06C-EARLY: profile `phrases.use_standard` controls ADR-04 additions.
    stop_phrases_standard: bool,
    tts_pending: Arc<std::sync::atomic::AtomicBool>,
}

impl TurnContext {
    fn publish_progress(&self) {
        if let Ok(mut g) = self.progress.lock() {
            let mut next = self.metrics.clone();
            // Do not overwrite producer-side live values with None/0 defaults.
            if next.brain_first_delta_ms.is_none() {
                next.brain_first_delta_ms = g.brain_first_delta_ms;
            }
            if next.brain_total_ms.is_none() {
                next.brain_total_ms = g.brain_total_ms;
            }
            if next.tts_first_segment_ms.is_none() {
                next.tts_first_segment_ms = g.tts_first_segment_ms;
            }
            if next.tts_first_frame_ms.is_none() {
                next.tts_first_frame_ms = g.tts_first_frame_ms;
            }
            if next.tts_total_ms.is_none() {
                next.tts_total_ms = g.tts_total_ms;
            }
            if next.first_text_chunk_ms.is_none() {
                next.first_text_chunk_ms = g.first_text_chunk_ms;
            }
            if next.normalization_ms.is_none() {
                next.normalization_ms = g.normalization_ms;
            }
            next.tts_audio_ms = next.tts_audio_ms.max(g.tts_audio_ms);
            next.tts_segments = next.tts_segments.max(g.tts_segments);
            next.response_chars = next.response_chars.max(g.response_chars);
            next.audio_frames = next.audio_frames.max(g.audio_frames);
            *g = next;
        }
    }

    fn publish_audio_progress(&self, audio_frames: u32) {
        if let Ok(mut g) = self.progress.lock() {
            g.audio_frames = g.audio_frames.max(audio_frames);
        }
    }
}

struct AbortOnDrop<T>(tokio::task::JoinHandle<T>);
impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[derive(Default, Clone)]
struct ProducerSummary {
    brain_first_delta_ms: Option<f64>,
    brain_total_ms: Option<f64>,
    tts_first_segment_ms: Option<f64>,
    tts_total_ms: f64,
    tts_segments: u32,
    tts_audio_ms: f64,
    response_chars: usize,
    first_text_chunk_ms: Option<f64>,
    normalization_ms: Option<f64>,
    tts_first_frame_ms: Option<f64>,
    response_text: String,
}

enum AudioMsg {
    Segment(TtsSegment),
    StreamStart {
        index: u32,
        text: String,
        provider: ProviderInfo,
        sample_rate: u32,
        voice: Option<String>,
    },
    StreamChunk {
        index: u32,
        samples: Vec<f32>,
        sample_rate: u32,
    },
    StreamEnd {
        index: u32,
        audio_ms: f64,
        cancelled: bool,
    },
    Finished(ProducerSummary),
    Failed { error: VoiceError, summary: ProducerSummary },
}

#[allow(dead_code)]
struct TtsSegment {
    index: u32,
    text: String,
    audio: TtsAudio,
}

struct PlaybackArmGuard {
    sink: Arc<dyn crate::audio_io::AudioSink>,
    token: u64,
}

impl Drop for PlaybackArmGuard {
    fn drop(&mut self) {
        // CA07-D4B: token-scoped disarm. A guard dropped late by an aborted or
        // preempted turn must not clear a newer turn's armed playback bridge.
        self.sink.disarm_playback(self.token);
    }
}

async fn run_turn(mut ctx: TurnContext) {
    let turn_id = ctx.turn_id.clone();
    let (playback_tx, mut playback_rx) =
        mpsc::unbounded_channel::<crate::audio_io::PlaybackSignal>();
    let playback_token = ctx.sink.arm_playback(playback_tx);
    let _playback_guard = PlaybackArmGuard {
        sink: ctx.sink.clone(),
        token: playback_token,
    };
    // CA07-D2: drain playback signals concurrently so `started` is emitted
    // while realtime playback is still in flight. The callback only sends
    // non-blocking signals; JSON/SSE emission stays outside the callback.
    let _playback_task = {
        let shared = ctx.shared.clone();
        let turn_id = turn_id.clone();
        let sink_poll = ctx.sink.clone();
        tokio::spawn(async move {
            // CA07-D6 (F2): `Started`/`Drained`/`Error` still arrive on the
            // turn channel when the callback could take the sender lock. The
            // authoritative terminal error state is lock-free on the bridge
            // and is polled here every 2 ms, so an error can never be lost to
            // arm/disarm lock contention. `playback_terminal` deduplicates.
            let mut tick = tokio::time::interval(std::time::Duration::from_millis(2));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    biased;
                    sig = playback_rx.recv() => {
                        match sig {
                            Some(crate::audio_io::PlaybackSignal::Started) => {
                                shared.playback_started(&turn_id)
                            }
                            Some(crate::audio_io::PlaybackSignal::Drained) => {}
                            Some(crate::audio_io::PlaybackSignal::Error { code }) => {
                                shared.playback_error(&turn_id, code)
                            }
                            None => {
                                if let Some(code) = sink_poll.take_playback_error(playback_token) {
                                    shared.playback_error(&turn_id, code);
                                }
                                break;
                            }
                        }
                    }
                    _ = tick.tick() => {
                        if let Some(code) = sink_poll.take_playback_error(playback_token) {
                            shared.playback_error(&turn_id, code);
                        }
                    }
                }
            }
        })
    };
    diag::info(
        "turn",
        &format!("start turn={} source={} speech_ms={:.1}", turn_id, ctx.source, ctx.speech_ms),
    );
    ctx.shared.emit(
        "voice.turn",
        json!({
            "phase": "start",
            "turnId": turn_id,
            "source": ctx.source,
            "speechMs": ctx.speech_ms,
        }),
    );

    // ---------------- STT ----------------
    let language = ctx.cfg.voice.language.clone();
    let stt_result: SttResult = if let Some(pre) = ctx.pretranscript.clone() {
        ctx.shared.emit(
            "voice.stt",
            json!({
                "phase": "final",
                "turnId": turn_id,
                "text": pre.text,
                "provider": pre.provider.provider,
                "model": pre.provider.model,
                "mock": pre.provider.mock,
                "latencyMs": pre.latency_ms,
                "audioMs": pre.audio_ms,
                "language": language,
                "source": "wake-gate",
            }),
        );
        pre
    } else {
        let stt_info = ctx.stt.info();
        ctx.shared.emit(
            "voice.stt",
            json!({
                "phase": "start",
                "turnId": turn_id,
                "provider": stt_info.provider,
                "model": stt_info.model,
                "mock": stt_info.mock,
                "audioMs": ctx.speech_ms,
                "language": language,
            }),
        );
        let result = tokio::select! {
            biased;
            _ = ctx.cancel.cancelled() => { return; }
            r = ctx.stt.transcribe(&ctx.pcm, TARGET_SAMPLE_RATE, &language) => r,
        };
        match result {
            Ok(r) => r,
            Err(err) => {
                ctx.shared.emit(
                    "voice.stt",
                    json!({ "phase": "error", "turnId": turn_id, "code": err.code, "message": err.message }),
                );
                finish_with_error(&mut ctx, err).await;
                return;
            }
        }
    };
    let mut stt_text = stt_result.text.trim().to_string();
    ctx.metrics.stt_ms = Some(stt_result.latency_ms);
    ctx.metrics.stt_audio_ms = Some(stt_result.audio_ms);
    ctx.metrics.stt_mock = stt_result.provider.mock;
    ctx.metrics.stt_provider = Some(stt_result.provider.provider.clone());
    ctx.metrics.transcript_chars = stt_text.chars().count();
    ctx.publish_progress();
    ctx.shared.emit(
        "voice.stt",
        json!({
            "phase": "final",
            "turnId": turn_id,
            "text": stt_text,
            "provider": stt_result.provider.provider,
            "model": stt_result.provider.model,
            "mock": stt_result.provider.mock,
            "latencyMs": stt_result.latency_ms,
            "audioMs": stt_result.audio_ms,
            "language": language,
        }),
    );
    diag::info(
        "turn",
        &format!(
            "stt turn={} provider={} chars={} latency_ms={:.1} empty={}",
            turn_id,
            stt_result.provider.provider,
            stt_text.chars().count(),
            stt_result.latency_ms,
            stt_text.is_empty()
        ),
    );
    ctx.shared.diag.log_event(
        "stt",
        json!({
            "turnId": turn_id,
            "phase": "final",
            "provider": stt_result.provider.provider,
            "model": stt_result.provider.model,
            "mock": stt_result.provider.mock,
            "chars": stt_text.chars().count(),
            "text": stt_text,
            "empty": stt_text.is_empty(),
            "latencyMs": stt_result.latency_ms,
            "audioMs": stt_result.audio_ms,
            "source": ctx.source,
        }),
    );
    if stt_text.is_empty() {
        // HF01: an empty transcript is a normal no-speech result, not a
        // stuck error state. Return to listening/follow-up immediately.
        // Log audio statistics so discarded/noise segments stay diagnosable.
        let peak = ctx.pcm.iter().fold(0.0_f32, |a, s| a.max(s.abs()));
        diag::info(
            "turn",
            &format!(
                "verworfen reason=empty_transcript turn={} source={} speech_ms={:.1} pcm_ms={:.1} peak_dbfs={:.1} stt_ms={:.1}",
                turn_id,
                ctx.source,
                ctx.speech_ms,
                ctx.pcm.len() as f64 * 1000.0 / TARGET_SAMPLE_RATE as f64,
                if peak > 1e-6 { 20.0 * peak.log10() } else { -100.0 },
                stt_result.latency_ms
            ),
        );
        let samples = ctx.pcm.len().max(1) as f32;
        let rms = (ctx.pcm.iter().map(|s| s * s).sum::<f32>() / samples).sqrt();
        let to_db = |v: f32| if v > 1e-6 { 20.0 * v.log10() } else { -100.0 };
        let (rms_dbfs, peak_dbfs) = (to_db(rms), to_db(peak));
        ctx.shared.emit(
            "voice.stt",
            json!({
                "phase": "empty",
                "turnId": turn_id,
                "cause": empty_transcript_cause(rms_dbfs, peak_dbfs),
                "rmsDbfs": rms_dbfs,
                "peakDbfs": peak_dbfs,
                "speechMs": ctx.speech_ms,
                "source": ctx.source,
            }),
        );
        ctx.metrics.error = Some("empty_transcript".to_string());
        finish_with_outcome(&mut ctx, TurnOutcome::EmptyTranscript, "empty_transcript").await;
        return;
    }

    // A wake phrase can still be at the start of the transcript (hybrid STT
    // gate, or the user kept speaking right after the wake trigger).
    if ctx.cfg.voice.wake_word {
        let matched = match_wake_phrase(&stt_text, &ctx.cfg.voice.wake_phrases);
        if matched.matched {
            match matched.command {
                Some(command) => {
                    stt_text = command;
                    ctx.metrics.transcript_chars = stt_text.chars().count();
                }
                None => {
                    ctx.shared.emit(
                        "voice.turn",
                        json!({ "phase": "wake_only", "turnId": turn_id }),
                    );
                    finish_with_outcome(&mut ctx, TurnOutcome::NoMatch, "wake_only").await;
                    return;
                }
            }
        }
    }

    // Barge-in stop phrases ("Stopp.", "Warte mal.") end the turn without brain/TTS.
    if ctx.source == "barge-in" && is_stop_phrase_with_standard(&stt_text, ctx.stop_phrases_standard) {
        ctx.shared.emit(
            "voice.barge_in",
            json!({ "phase": "stop", "turnId": turn_id, "text": stt_text }),
        );
        finish_with_outcome(&mut ctx, TurnOutcome::Stopped, "stopped").await;
        return;
    }

    // V04C: short spoken end phrases close the conversation window naturally.
    if is_conversation_end(&stt_text, &ctx.cfg.voice.conversation_end_phrases) {
        ctx.shared.clear_conversation();
        ctx.shared.emit(
            "voice.conversation",
            json!({ "phase": "ended", "turnId": turn_id, "text": stt_text }),
        );
        finish_with_outcome(&mut ctx, TurnOutcome::Ended, "ended").await;
        return;
    }

    // Optional voice-ID verification (hands-free / wake only, never PTT).
    if ctx.source != "ptt" && ctx.cfg.voice_id.enabled && !ctx.pcm.is_empty() {
        if let Some(service) = ctx.voice_id.clone() {
            if service.is_active() {
                let vid_started = Instant::now();
                let verify_result = service.verify(&ctx.pcm).await;
                let vid_ms = vid_started.elapsed().as_secs_f64() * 1000.0;
                ctx.metrics.voice_id_ms = Some(vid_ms);
                match verify_result {
                    Ok(outcome) => {
                        diag::info(
                            "voiceid",
                            &format!(
                                "verify turn={} accepted={} score={:.3} threshold={:.2} latency_ms={:.1}",
                                turn_id, outcome.accepted, outcome.score, outcome.threshold, vid_ms
                            ),
                        );
                        ctx.shared.emit(
                            "voice.voiceid",
                            json!({
                                "phase": "verify",
                                "turnId": turn_id,
                                "accepted": outcome.accepted,
                                "score": outcome.score,
                                "threshold": outcome.threshold,
                                "latencyMs": vid_ms,
                            }),
                        );
                        if !outcome.accepted {
                            finish_with_outcome(&mut ctx, TurnOutcome::Rejected, "rejected").await;
                            return;
                        }
                    }
                    Err(err) => {
                        diag::info(
                            "voiceid",
                            &format!("verify_error turn={} code={} latency_ms={:.1}", turn_id, err.code, vid_ms),
                        );
                        ctx.shared.emit(
                            "voice.voiceid",
                            json!({
                                "phase": "verify_error",
                                "turnId": turn_id,
                                "code": err.code,
                                "message": err.message,
                                "latencyMs": vid_ms,
                            }),
                        );
                    }
                }
            }
        }
    }

    // Unambiguous corrections only; the recognized original stays visible in the monitor.
    if let Some(corrected) = crate::stt_normalize::normalize(&stt_text) {
        ctx.shared.emit(
            "voice.stt",
            json!({
                "phase": "normalized",
                "turnId": turn_id,
                "original": stt_text,
                "text": corrected,
            }),
        );
        stt_text = corrected;
        ctx.metrics.transcript_chars = stt_text.chars().count();
    }

    // Clarification instead of guessing on likely STT misrecognitions.
    let clarify = (ctx.source == "barge-in")
        .then(|| crate::stt_normalize::unclear_stop(&stt_text))
        .flatten()
        .or_else(|| clarification_for(&stt_text));
    if let Some(question) = &clarify {
        diag::info(
            "turn",
            &format!(
                "clarify turn={} chars={} question_chars={}",
                turn_id,
                stt_text.chars().count(),
                question.chars().count()
            ),
        );
        ctx.shared.emit(
            "voice.clarify",
            json!({
                "phase": "clarify",
                "turnId": turn_id,
                "transcript": stt_text,
                "question": question,
            }),
        );
    }

    // ---------------- Brain + sentence TTS + playback ----------------
    let brain_info = ctx.brain.info();
    let brain_start = Instant::now();
    let deterministic_reply = if clarify.is_none()
        && ctx.cfg.deterministic.enabled
        && ctx.cfg.brain.provider != "cognitive"
    {
        match crate::deterministic::detect_hardware_query(&stt_text) {
            Some(topic) => Some(crate::deterministic::answer_hardware_query(topic, &ctx.cfg).await),
            None => None,
        }
    } else {
        None
    };
    let deterministic_used = deterministic_reply.is_some();
            let (brain_tx, mut brain_rx) = mpsc::channel::<BrainChunk>(64);
    ctx.shared.begin_pending_turn(&stt_text);
    let _brain_handle;
    if let Some(reply) = clarify.clone() {
        ctx.shared.emit(
            "voice.brain",
            json!({
                "phase": "skipped",
                "turnId": turn_id,
                "reason": "clarify",
                "provider": brain_info.provider,
                "model": brain_info.model,
                "mock": brain_info.mock,
                "text": stt_text,
            }),
        );
        _brain_handle = AbortOnDrop(tokio::spawn(async move {
            let _ = brain_tx.send(BrainChunk::Delta(reply)).await;
            let _ = brain_tx
                .send(BrainChunk::Done {
                    meta: Some(json!({ "source": "clarify" })),
                })
                .await;
        }));
    } else if let Some(det) = deterministic_reply {
        let meta = det.meta();
        let reply = det.text.clone();
        ctx.shared.emit(
            "voice.router",
            json!({
                "phase": "deterministic",
                "turnId": turn_id,
                "topic": det.topic.as_str(),
                "available": det.available,
                "live": det.live,
                "trust": det.trust,
                "usedFields": det.used_fields,
                "text": reply.clone(),
                "meta": meta.clone(),
            }),
        );
        ctx.shared.emit(
            "voice.brain",
            json!({
                "phase": "deterministic",
                "turnId": turn_id,
                "provider": "deterministic",
                "model": det.topic.as_str(),
                "mock": false,
                "text": reply.clone(),
                "meta": meta.clone(),
            }),
        );
        _brain_handle = AbortOnDrop(tokio::spawn(async move {
            let _ = brain_tx.send(BrainChunk::Delta(reply)).await;
            let _ = brain_tx
                .send(BrainChunk::Done { meta: Some(meta) })
                .await;
        }));
    } else {
        ctx.shared.emit(
            "voice.brain",
            json!({
                "phase": "start",
                "turnId": turn_id,
                "provider": brain_info.provider,
                "model": brain_info.model,
                "mock": brain_info.mock,
                "text": stt_text,
            }),
        );
        let brain_adapter = ctx.brain.clone();
        let history = ctx.shared.brain_history();
        let brain_req = BrainRequest {
            text: stt_text.clone(),
            turn_id: turn_id.clone(),
            language: language.clone(),
            history,
        };
        _brain_handle = AbortOnDrop(tokio::spawn(async move {
            let result = brain_adapter.respond(brain_req, brain_tx.clone()).await;
            if let Err(err) = result {
                let _ = brain_tx.send(BrainChunk::Error(err)).await;
            }
        }));
    }

    let (audio_tx, mut audio_rx) = mpsc::channel::<AudioMsg>(8);
    let producer_ctx = ProducerContext {
        turn_id: turn_id.clone(),
        brain_start,
        finalized_at: ctx.finalized_at,
        cfg: ctx.cfg.clone(),
        tts: ctx.tts.clone(),
        shared: ctx.shared.clone(),
        cancel: ctx.cancel.clone(),
        progress: ctx.progress.clone(),
        tts_pending: ctx.tts_pending.clone(),
    };
    let _producer_handle = AbortOnDrop(tokio::spawn(async move {
        run_producer(producer_ctx, &mut brain_rx, audio_tx).await;
    }));

    let mut summary: Option<ProducerSummary> = None;
    let mut failure: Option<VoiceError> = None;
    let mut analyzer = AudioAnalyzer::new();
    let mut audio_frames: u32 = 0;
    let mut playback_ms = 0.0_f64;
    let mut tts_segments = 0_u32;
    let mut response_started = false;
    let mut stream_active = false;
    let mut stream_sr: u32 = 24_000;
    // V06B-HF03: report the actual streaming TTS provider in playback frame metadata.
    let mut stream_provider = "pocket-stream".to_string();

    loop {
        let msg = tokio::select! {
            biased;
            _ = ctx.cancel.cancelled() => {
                ctx.echo.stop_playback();
                ctx.sink.stop();
                ctx.shared.playback_cancelled(&turn_id);
                return;
            }
            msg = audio_rx.recv() => msg,
        };
        match msg {
            None => break,
            Some(AudioMsg::Segment(segment)) => {
                ctx.shared.playback_armed(&turn_id);
                ctx.shared.diag.log_event(
                    "playback_segment",
                    json!({
                        "turnId": turn_id,
                        "provider": segment.audio.provider.provider,
                        "model": segment.audio.provider.model,
                        "mock": segment.audio.provider.mock,
                        "sampleRate": segment.audio.sample_rate,
                        "audioMs": segment.audio.samples.len() as f64 * 1000.0 / segment.audio.sample_rate.max(1) as f64,
                    }),
                );
                if !response_started {
                    response_started = true;
                    ctx.metrics.ttfa_ms = Some(elapsed_ms(ctx.finalized_at));
                    let _ = ctx.update_tx.send(TurnUpdate::Speaking { turn_id: turn_id.clone() }).await;
                }
                if ctx.metrics.first_audio_handover_ms.is_none() {
                    let handover = elapsed_ms(ctx.finalized_at);
                    ctx.metrics.first_audio_handover_ms = Some(handover);
                    ctx.metrics.audible_start_estimated_ms = Some(handover + 20.0);
                    ctx.metrics.audible_measurement = "approximated_output_queue".to_string();
                }
                ctx.publish_progress();
                let seg_duration_ms = segment.audio.samples.len() as f64 * 1000.0
                    / segment.audio.sample_rate.max(1) as f64;
                let outcome = play_segment_with_analysis(&ctx, &segment, &mut analyzer, &mut audio_frames).await;
                match outcome {
                    Ok(PlaybackOutcome::Played) => {
                        playback_ms += seg_duration_ms;
                        tts_segments += 1;
                    }
                    Ok(PlaybackOutcome::Cancelled) => {
                        ctx.echo.stop_playback();
                        ctx.sink.stop();
                        ctx.shared.playback_cancelled(&turn_id);
                        return;
                    }
                    Err(err) => {
                        ctx.echo.stop_playback();
                        ctx.sink.stop();
                        ctx.shared.playback_error(&turn_id, &err.code);
                        failure = Some(err);
                    }
                }
            }
            Some(AudioMsg::StreamStart { index, text, provider, sample_rate, voice }) => {
                ctx.shared.playback_armed(&turn_id);
                stream_active = true;
                stream_sr = sample_rate;
                stream_provider = provider.provider.clone();
                let _ = ctx.shared.emit(
                    "voice.stream",
                    json!({
                        "phase": "start",
                        "turnId": turn_id,
                        "index": index,
                        "text": text,
                        "provider": provider.provider,
                        "model": provider.model,
                        "mock": provider.mock,
                        "voice": voice,
                        "sampleRate": sample_rate,
                    }),
                );
                ctx.shared.diag.log_event(
                    "playback_start",
                    json!({
                        "turnId": turn_id,
                        "provider": provider.provider,
                        "model": provider.model,
                        "mock": provider.mock,
                        "voice": voice,
                        "sampleRate": sample_rate,
                    }),
                );
                if let Err(err) = ctx.sink.begin_stream(sample_rate, &ctx.cancel).await {
                    ctx.sink.stop();
                    ctx.shared.playback_error(&turn_id, &err.code);
                    failure = Some(err);
                }
            }
            Some(AudioMsg::StreamChunk { index: _index, samples, sample_rate }) => {
                if samples.is_empty() {
                    continue;
                }
                ctx.shared.playback_armed(&turn_id);
                if !response_started {
                    response_started = true;
                    ctx.metrics.ttfa_ms = Some(elapsed_ms(ctx.finalized_at));
                    let _ = ctx.update_tx.send(TurnUpdate::Speaking { turn_id: turn_id.clone() }).await;
                }
                if ctx.metrics.first_audio_handover_ms.is_none() {
                    let handover = elapsed_ms(ctx.finalized_at);
                    ctx.metrics.first_audio_handover_ms = Some(handover);
                    ctx.metrics.audible_start_estimated_ms = Some(handover + 20.0);
                    ctx.metrics.audible_measurement = "approximated_output_queue".to_string();
                }
                ctx.publish_progress();
                let sr = sample_rate.max(1);
                let step = ((sr as f64 * 0.030).round() as usize).max(1);
                let sink_feeds_echo = ctx.sink.feeds_echo_reference();
                for range in samples.chunks(step) {
                    // V06B-HF01: real CpalOutput feeds the AEC reference from
                    // the device callback at playout time. Only file/null
                    // sinks receive the reference here.
                    if !sink_feeds_echo {
                        ctx.echo.push_render(range, sample_rate);
                    }
                    let analysis = analyzer.analyze(range, sr);
                    ctx.shared.set_playback_dbfs(analysis.rms_dbfs);
                    audio_frames += 1;
                    ctx.publish_audio_progress(audio_frames);
                    let sink_info = ctx.sink.info();
                    let live = sink_info.live;
                    let data = AudioFrameData::from_analysis(
                        analysis,
                        "tts-output",
                        live,
                        false,
                        &stream_provider,
                        true,
                        if live { 1.0 } else { 0.0 },
                        Some(turn_id.clone()),
                    );
                    ctx.shared.set_audio(data.clone());
                    ctx.shared.emit("voice.audio", serde_json::to_value(&data).unwrap_or(Value::Null));
                }
                match ctx.sink.push_stream(samples, sample_rate, &ctx.cancel).await {
                    Ok(PlaybackOutcome::Played) => {}
                    Ok(PlaybackOutcome::Cancelled) => {
                        ctx.echo.stop_playback();
                        ctx.sink.stop();
                        ctx.shared.playback_cancelled(&turn_id);
                        return;
                    }
                    Err(err) => {
                        ctx.echo.stop_playback();
                        ctx.sink.stop();
                        ctx.shared.playback_error(&turn_id, &err.code);
                        failure = Some(err);
                    }
                }
            }
            Some(AudioMsg::StreamEnd { index, audio_ms, cancelled }) => {
                if cancelled || ctx.cancel.is_cancelled() {
                    ctx.echo.stop_playback();
                    ctx.sink.stop();
                    ctx.shared.playback_cancelled(&turn_id);
                    return;
                }
                match ctx.sink.end_stream(stream_sr, &ctx.cancel).await {
                    Ok(PlaybackOutcome::Played) => {
                        playback_ms += audio_ms;
                        tts_segments += 1;
                        if !ctx.sink.feeds_echo_reference() {
                            ctx.echo.stop_playback();
                        }
                        ctx.shared.set_playback_dbfs(-100.0);
                        ctx.shared.arm_post_speech_guard(ctx.cfg.voice.post_speech_guard_ms);
                    }
                    Ok(PlaybackOutcome::Cancelled) => {
                        ctx.echo.stop_playback();
                        ctx.sink.stop();
                        ctx.shared.playback_cancelled(&turn_id);
                        return;
                    }
                    Err(err) => {
                        ctx.echo.stop_playback();
                        ctx.sink.stop();
                        ctx.shared.playback_error(&turn_id, &err.code);
                        failure = Some(err);
                    }
                }
                stream_active = false;
                let _ = ctx.shared.emit(
                    "voice.stream",
                    json!({
                        "phase": "end",
                        "turnId": turn_id,
                        "index": index,
                        "audioMs": audio_ms,
                    }),
                );
            }
            Some(AudioMsg::Finished(s)) => {
                summary = Some(s);
            }
            Some(AudioMsg::Failed { error, summary: s }) => {
                failure = Some(error);
                summary = Some(s);
            }
        }
    }
    let _ = stream_active;
    if ctx.cancel.is_cancelled() {
        ctx.echo.stop_playback();
        ctx.sink.stop();
        ctx.shared.playback_cancelled(&turn_id);
        return;
    }
    // CA07-D2: the producer finished and every play_chunk/end_stream drained
    // its queue. A temporary empty queue earlier did not emit `ended`.
    if failure.is_none() {
        ctx.shared.playback_ended(&turn_id);
    }

    let summary = summary.unwrap_or_default();
    ctx.metrics.brain_first_delta_ms = summary.brain_first_delta_ms;
    ctx.metrics.brain_total_ms = summary.brain_total_ms;
    ctx.metrics.tts_first_segment_ms = summary.tts_first_segment_ms;
    ctx.metrics.tts_first_frame_ms = summary.tts_first_frame_ms.or(summary.tts_first_segment_ms);
    ctx.metrics.first_text_chunk_ms = summary.first_text_chunk_ms;
    if ctx.metrics.normalization_ms.is_none() {
        ctx.metrics.normalization_ms = summary.normalization_ms;
    }
    ctx.metrics.tts_total_ms = Some(summary.tts_total_ms);
    ctx.metrics.tts_segments = tts_segments.max(summary.tts_segments);
    ctx.metrics.tts_audio_ms = summary.tts_audio_ms;
    ctx.metrics.playback_ms = playback_ms;
    ctx.metrics.audio_frames = audio_frames;
    ctx.metrics.total_ms = Some(elapsed_ms(ctx.finalized_at));
    ctx.metrics.response_chars = summary.response_chars;
    let tts_info = ctx.tts.info();
    ctx.metrics.tts_mock = tts_info.mock;
    ctx.metrics.tts_provider = Some(tts_info.provider.clone());
    let brain_info = ctx.brain.info();
    ctx.metrics.brain_mock = brain_info.mock && !deterministic_used;
    ctx.metrics.brain_provider = Some(if deterministic_used {
        "deterministic".to_string()
    } else {
        brain_info.provider.clone()
    });
    ctx.metrics.speech_ms = ctx.speech_ms;

    if let Some(err) = failure {
        finish_with_error(&mut ctx, err).await;
        return;
    }
    if summary.response_chars == 0 {
        let err = VoiceError::retryable("empty_response", "Brain lieferte keine Antwort");
        finish_with_error(&mut ctx, err).await;
        return;
    }
    let (outcome, label) = if clarify.is_some() {
        (TurnOutcome::Clarify, "clarify")
    } else {
        (TurnOutcome::Completed, "completed")
    };
    ctx.metrics.outcome = label.to_string();
    let finished_metrics = ctx.metrics.clone();
    let _ = ctx
        .update_tx
        .send(TurnUpdate::Finished {
            turn_id,
            metrics: finished_metrics,
            outcome,
        })
        .await;
}

async fn finish_with_outcome(ctx: &mut TurnContext, outcome: TurnOutcome, label: &str) {
    ctx.metrics.outcome = label.to_string();
    ctx.metrics.total_ms = Some(elapsed_ms(ctx.finalized_at));
    let tts_info = ctx.tts.info();
    ctx.metrics.tts_mock = tts_info.mock;
    ctx.metrics.tts_provider = Some(tts_info.provider.clone());
    let brain_info = ctx.brain.info();
    ctx.metrics.brain_mock = brain_info.mock;
    ctx.metrics.brain_provider = Some(brain_info.provider.clone());
    let finished_metrics = ctx.metrics.clone();
    let _ = ctx
        .update_tx
        .send(TurnUpdate::Finished {
            turn_id: ctx.turn_id.clone(),
            metrics: finished_metrics,
            outcome,
        })
        .await;
}

async fn finish_with_error(ctx: &mut TurnContext, err: VoiceError) {
    let metrics = &mut ctx.metrics;
    metrics.outcome = "error".to_string();
    metrics.error = Some(format!("{}: {}", err.code, err.message));
    metrics.total_ms = Some(elapsed_ms(ctx.finalized_at));
    let tts_info = ctx.tts.info();
    metrics.tts_mock = tts_info.mock;
    metrics.tts_provider = Some(tts_info.provider.clone());
    let brain_info = ctx.brain.info();
    metrics.brain_mock = brain_info.mock;
    metrics.brain_provider = Some(brain_info.provider.clone());
    let finished_metrics = ctx.metrics.clone();
    let _ = ctx
        .update_tx
        .send(TurnUpdate::Finished {
            turn_id: ctx.turn_id.clone(),
            metrics: finished_metrics,
            outcome: TurnOutcome::Error(err),
        })
        .await;
}

struct ProducerContext {
    turn_id: String,
    brain_start: Instant,
    finalized_at: Instant,
    cfg: EngineConfig,
    tts: SharedTts,
    shared: Arc<Shared>,
    cancel: CancellationToken,
    progress: Arc<std::sync::Mutex<TurnMetrics>>,
    tts_pending: Arc<std::sync::atomic::AtomicBool>,
}

impl ProducerContext {
    fn update_progress<F: FnOnce(&mut TurnMetrics)>(&self, f: F) {
        if let Ok(mut g) = self.progress.lock() {
            f(&mut g);
        }
    }
}

fn sync_producer_progress(ctx: &ProducerContext, summary: &ProducerSummary) {
    ctx.update_progress(|m| {
        if m.brain_first_delta_ms.is_none() {
            m.brain_first_delta_ms = summary.brain_first_delta_ms;
        }
        if m.brain_total_ms.is_none() {
            m.brain_total_ms = summary.brain_total_ms;
        }
        if m.tts_first_segment_ms.is_none() {
            m.tts_first_segment_ms = summary.tts_first_segment_ms;
        }
        if m.tts_first_frame_ms.is_none() {
            m.tts_first_frame_ms = summary.tts_first_frame_ms.or(summary.tts_first_segment_ms);
        }
        if m.first_text_chunk_ms.is_none() {
            m.first_text_chunk_ms = summary.first_text_chunk_ms;
        }
        if m.normalization_ms.is_none() {
            m.normalization_ms = summary.normalization_ms;
        }
        if summary.tts_total_ms > 0.0 {
            m.tts_total_ms = Some(summary.tts_total_ms);
        }
        if summary.tts_audio_ms > 0.0 {
            m.tts_audio_ms = summary.tts_audio_ms;
        }
        m.tts_segments = m.tts_segments.max(summary.tts_segments);
        m.response_chars = m.response_chars.max(summary.response_chars);
    });
}


/// Explains an empty transcript to the user; it never changes what is accepted as speech.
/// Clicks and key strokes have a far higher peak-to-average ratio than a voice.
fn empty_transcript_cause(rms_dbfs: f32, peak_dbfs: f32) -> &'static str {
    if peak_dbfs - rms_dbfs > 28.0 {
        "impulsive_noise"
    } else if rms_dbfs < -42.0 {
        "too_quiet"
    } else {
        "unrecognized"
    }
}

/// Prepares an answer sentence for Piper speech: removes markdown emphasis
/// and bracketed citation metadata (for example "[Ferrum Core · J04SIG2 ·
/// normal]"), keeps markdown link labels, expands raw memory keys
/// ("profil.name" -> "Name"), turns middle dots into commas and applies the
/// German speech normalizer (units, temperatures, versions, times, acronyms).
pub fn tts_speakable(text: &str) -> String {
    tts_speakable_for(text, "general", &PronDictionary::builtin())
}

/// V05B-HF04: engine-aware preparation of a screen sentence for speech output
/// through the central pronunciation engine. Screen text stays untouched.
pub fn tts_speakable_for(text: &str, speech_engine: &str, dict: &PronDictionary) -> String {
    pronunciation::plan(text, speech_engine, dict, &[]).engine_text
}

#[allow(clippy::too_many_arguments)]
async fn synthesize_sentence(
    ctx: &ProducerContext,
    sentence: String,
    summary: &mut ProducerSummary,
    segment_index: &mut u32,
    audio_tx: &mpsc::Sender<AudioMsg>,
    tts_provider: &str,
    tts_mock: bool,
    speech_engine: &str,
    dict: &PronDictionary,
) -> VoiceResult<()> {
    let norm_start = Instant::now();
    let plan = pronunciation::plan(
        &sentence,
        speech_engine,
        dict,
        &ctx.cfg.tts.pronunciation_entries,
    );
    let text = plan.engine_text.clone();
    if summary.normalization_ms.is_none() {
        summary.normalization_ms = Some(norm_start.elapsed().as_secs_f64() * 1000.0);
    }
    if text.is_empty() {
        return Ok(());
    }
    let prosody = voice_profiles::plan_prosody(
        &sentence,
        &sentence,
        ctx.cfg.tts.prosody_enabled,
        ctx.cfg.tts.base_sentence_pause_ms,
    );
    let base_speed = ctx.tts.base_speed().unwrap_or(ctx.cfg.tts.speed);
    let speed = (base_speed * prosody.speed_scale).clamp(0.5, 2.0);
    let t0 = Instant::now();
    let request = TtsRequest {
        text: plan.fallback_text.clone(),
        speed,
        style: prosody.style.as_str().to_string(),
        is_last: false,
        segments: plan.segments.clone(),
    };
    let result = tokio::select! {
        biased;
        _ = ctx.cancel.cancelled() => return Err(VoiceError::cancelled()),
        r = ctx.tts.synthesize_request(request) => r,
    };
    let mut audio = match result {
        Ok(a) => a,
        Err(e) => {
            let _ = ctx.shared.emit(
                "voice.tts",
                json!({
                    "phase": "error",
                    "turnId": ctx.turn_id,
                    "provider": tts_provider,
                    "mock": tts_mock,
                    "text": text,
                    "code": e.code,
                    "message": e.message,
                }),
            );
            return Err(e);
        }
    };
    let synth_ms = t0.elapsed().as_secs_f64() * 1000.0;
    if summary.tts_first_segment_ms.is_none() {
        summary.tts_first_segment_ms = Some(audio.latency_ms);
    }
    // V04B: append a style-dependent inter-sentence pause as silence so
    // segment boundaries sound natural and never click.
    let pause_ms = if ctx.cfg.tts.prosody_enabled { prosody.pause_ms } else { 0 };
    if pause_ms > 0 {
        let pause_samples = (audio.sample_rate as u64 * pause_ms as u64 / 1000) as usize;
        if pause_samples > 0 && pause_samples <= audio.sample_rate as usize * 2 {
            audio.samples.extend(std::iter::repeat(0.0).take(pause_samples));
            audio.duration_ms += pause_ms as f64;
        }
    }
    summary.tts_total_ms += audio.latency_ms;
    summary.tts_audio_ms += audio.duration_ms;
    summary.tts_segments += 1;
    sync_producer_progress(ctx, summary);
    let index = *segment_index;
    *segment_index += 1;
    let _ = ctx.shared.emit(
        "voice.tts",
        json!({
            "phase": "segment",
            "turnId": ctx.turn_id,
            "index": index,
            "text": text,
            "chars": text.chars().count(),
            "provider": audio.provider.provider,
            "model": audio.provider.model,
            "mock": audio.provider.mock,
            "sampleRate": audio.sample_rate,
            "durationMs": audio.duration_ms,
            "synthMs": synth_ms,
            "providerLatencyMs": audio.latency_ms,
            "style": prosody.style.as_str(),
            "speed": speed,
            "pauseMs": pause_ms,
        }),
    );
    let segment = TtsSegment {
        index,
        text,
        audio,
    };
    audio_tx
        .send(AudioMsg::Segment(segment))
        .await
        .map_err(|_| VoiceError::cancelled())
}

/// V05B: streaming synthesis for true frame-streaming engines (Pocket TTS).
#[allow(clippy::too_many_arguments)]
async fn synthesize_sentence_streaming(
    ctx: &ProducerContext,
    sentence: String,
    summary: &mut ProducerSummary,
    segment_index: &mut u32,
    audio_tx: &mpsc::Sender<AudioMsg>,
    tts_provider: &str,
    tts_mock: bool,
    speech_engine: &str,
    dict: &PronDictionary,
) -> VoiceResult<()> {
    let norm_start = Instant::now();
    let plan = pronunciation::plan(
        &sentence,
        speech_engine,
        dict,
        &ctx.cfg.tts.pronunciation_entries,
    );
    let text = plan.engine_text.clone();
    if summary.normalization_ms.is_none() {
        summary.normalization_ms = Some(norm_start.elapsed().as_secs_f64() * 1000.0);
    }
    if text.is_empty() {
        return Ok(());
    }
    let prosody = voice_profiles::plan_prosody(
        &sentence,
        &sentence,
        ctx.cfg.tts.prosody_enabled,
        ctx.cfg.tts.base_sentence_pause_ms,
    );
    let base_speed = ctx.tts.base_speed().unwrap_or(ctx.cfg.tts.speed);
    let speed = (base_speed * prosody.speed_scale).clamp(0.5, 2.0);
    let index = *segment_index;
    *segment_index += 1;
    let synth_start = Instant::now();
    let request = TtsRequest {
        text: plan.fallback_text.clone(),
        speed,
        style: prosody.style.as_str().to_string(),
        is_last: false,
        segments: plan.segments.clone(),
    };
    let (tx, mut rx) = mpsc::channel::<TtsStreamItem>(8);
    let tts = ctx.tts.clone();
    let cancel = ctx.cancel.clone();
    let handle = tokio::spawn(async move {
        if let Err(err) = tts.synthesize_stream(request, tx.clone(), &cancel).await {
            if err.code != "cancelled" {
                let _ = tx
                    .send(TtsStreamItem::Error {
                        code: err.code,
                        message: err.message,
                    })
                    .await;
            }
        }
    });
    let _guard = AbortOnDrop(handle);
    let mut sample_rate = 24000u32;
    let mut stream_provider = tts_provider.to_string();
    let mut stream_mock = tts_mock;
    // V06B-HF04: progress for cancels before the provider's Done item arrives.
    let mut streamed_audio_ms = 0.0_f64;
    let mut first_stream_audio_ms: Option<f64> = None;
    loop {
        let item = tokio::select! {
            biased;
            _ = ctx.cancel.cancelled() => return Err(VoiceError::cancelled()),
            item = rx.recv() => item,
        };
        match item {
            Some(TtsStreamItem::Start {
                sample_rate: sr,
                provider,
                voice,
            }) => {
                sample_rate = sr;
                stream_provider = provider.provider.clone();
                stream_mock = provider.mock;
                let _ = ctx.shared.emit(
                    "voice.tts.stream",
                    json!({
                        "phase": "start",
                        "turnId": ctx.turn_id,
                        "index": index,
                        "text": text,
                        "chars": text.chars().count(),
                        "provider": provider.provider,
                        "model": provider.model,
                        "mock": provider.mock,
                        "sampleRate": sr,
                        "voice": voice,
                        "style": prosody.style.as_str(),
                        "speed": speed,
                    }),
                );
                if audio_tx
                    .send(AudioMsg::StreamStart {
                        index,
                        text: text.clone(),
                        provider,
                        sample_rate: sr,
                        voice,
                    })
                    .await
                    .is_err()
                {
                    return Err(VoiceError::cancelled());
                }
            }
            Some(TtsStreamItem::Audio { samples }) => {
                if samples.is_empty() {
                    continue;
                }
                let chunk_ms = samples.len() as f64 * 1000.0 / sample_rate.max(1) as f64;
                streamed_audio_ms += chunk_ms;
                if first_stream_audio_ms.is_none() {
                    first_stream_audio_ms = Some(synth_start.elapsed().as_secs_f64() * 1000.0);
                }
                let first_audio = first_stream_audio_ms;
                let streamed_total = streamed_audio_ms;
                let base_audio = summary.tts_audio_ms;
                let next_segments = summary.tts_segments + 1;
                ctx.update_progress(|m| {
                    if m.tts_first_frame_ms.is_none() {
                        m.tts_first_frame_ms = first_audio;
                    }
                    if m.tts_first_segment_ms.is_none() {
                        m.tts_first_segment_ms = first_audio;
                    }
                    m.tts_audio_ms = base_audio + streamed_total;
                    m.tts_segments = m.tts_segments.max(next_segments);
                });
                if audio_tx
                    .send(AudioMsg::StreamChunk {
                        index,
                        samples,
                        sample_rate,
                    })
                    .await
                    .is_err()
                {
                    return Err(VoiceError::cancelled());
                }
            }
            Some(TtsStreamItem::Done {
                provider,
                first_frame_ms,
                total_ms,
                duration_ms,
                chunks,
                cancelled,
            }) => {
                let synth_ms = synth_start.elapsed().as_secs_f64() * 1000.0;
                if summary.tts_first_segment_ms.is_none() {
                    summary.tts_first_segment_ms = Some(first_frame_ms);
                }
                if summary.tts_first_frame_ms.is_none() {
                    summary.tts_first_frame_ms = Some(first_frame_ms);
                }
                summary.tts_total_ms += total_ms;
                summary.tts_audio_ms += duration_ms;
                summary.tts_segments += 1;
                sync_producer_progress(ctx, summary);
                let _ = ctx.shared.emit(
                    "voice.tts",
                    json!({
                        "phase": "segment",
                        "turnId": ctx.turn_id,
                        "index": index,
                        "text": text,
                        "chars": text.chars().count(),
                        "provider": stream_provider,
                        "model": provider.model,
                        "mock": stream_mock,
                        "sampleRate": sample_rate,
                        "durationMs": duration_ms,
                        "synthMs": synth_ms,
                        "providerLatencyMs": first_frame_ms,
                        "providerTotalMs": total_ms,
                        "chunks": chunks,
                        "streaming": true,
                        "voice": provider.model,
                        "style": prosody.style.as_str(),
                        "speed": speed,
                        "pauseMs": 0,
                    }),
                );
                let _ = ctx.shared.emit(
                    "voice.tts.stream",
                    json!({
                        "phase": "end",
                        "turnId": ctx.turn_id,
                        "index": index,
                        "chunks": chunks,
                        "durationMs": duration_ms,
                        "firstFrameMs": first_frame_ms,
                    }),
                );
                let _ = audio_tx
                    .send(AudioMsg::StreamEnd {
                        index,
                        audio_ms: duration_ms,
                        cancelled,
                    })
                    .await;
                return Ok(());
            }
            Some(TtsStreamItem::Error { code, message }) => {
                let _ = ctx.shared.emit(
                    "voice.tts",
                    json!({
                        "phase": "error",
                        "turnId": ctx.turn_id,
                        "provider": tts_provider,
                        "mock": tts_mock,
                        "text": text,
                        "code": code,
                        "message": message,
                    }),
                );
                return Err(VoiceError::provider("tts", format!("{code}: {message}")));
            }
            None => {
                if ctx.cancel.is_cancelled() {
                    return Err(VoiceError::cancelled());
                }
                return Ok(());
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn synthesize_sentence_auto(
    ctx: &ProducerContext,
    sentence: String,
    summary: &mut ProducerSummary,
    segment_index: &mut u32,
    audio_tx: &mpsc::Sender<AudioMsg>,
    tts_provider: &str,
    tts_mock: bool,
    speech_engine: &str,
    dict: &PronDictionary,
    streaming: bool,
) -> VoiceResult<()> {
    if streaming {
        synthesize_sentence_streaming(
            ctx,
            sentence,
            summary,
            segment_index,
            audio_tx,
            tts_provider,
            tts_mock,
            speech_engine,
            dict,
        )
        .await
    } else {
        synthesize_sentence(
            ctx,
            sentence,
            summary,
            segment_index,
            audio_tx,
            tts_provider,
            tts_mock,
            speech_engine,
            dict,
        )
        .await
    }
}

async fn run_producer(
    ctx: ProducerContext,
    brain_rx: &mut mpsc::Receiver<BrainChunk>,
    audio_tx: mpsc::Sender<AudioMsg>,
) {
    let mut summary = ProducerSummary::default();
    let streaming = ctx.tts.supports_streaming();
    let speech_engine = ctx.tts.speech_engine();
    let dict = PronDictionary::load(&ctx.cfg.speech_dictionary_path());
    let perf_profile = crate::performance::PerformanceProfile::parse(&ctx.cfg.performance.profile)
        .unwrap_or_default();
    let perf_plan = crate::performance::plan(
        perf_profile,
        ctx.cfg.performance.min_free_vram_mb,
        ctx.cfg.tts.max_chunk_chars,
    );
    let _ = (&perf_profile, &perf_plan);
    // V05B-HF03: Pocket splits internally at 50 tokens and warns/skips words
    // above that limit. German text averages ~2.7–3 chars per token, so keep
    // a single Pocket sentence chunk at <=135 characters. Shorter sentences
    // stay whole (no artificial mid-sentence cuts); longer ones are split at
    // the last natural clause boundary before the limit.
    const POCKET_SAFE_CHUNK_CHARS: usize = 135;
    let chunk_max_chars = if speech_engine == "pocket" {
        ctx.cfg.tts.max_chunk_chars.min(POCKET_SAFE_CHUNK_CHARS)
    } else {
        ctx.cfg.tts.max_chunk_chars
    };
    let mut chunker = SentenceChunker::new(ctx.cfg.tts.min_chunk_chars, chunk_max_chars);
    let mut any_text = false;
    let mut answer_so_far = String::new();
    let mut segment_index: u32 = 0;
    let tts_info = ctx.tts.info();
    let tts_mock = tts_info.mock;
    let tts_provider = tts_info.provider.clone();

    loop {
        let chunk = tokio::select! {
            biased;
            _ = ctx.cancel.cancelled() => {
                return;
            }
            chunk = brain_rx.recv() => chunk,
        };
        match chunk {
            Some(BrainChunk::Delta(text)) => {
                if !any_text && !text.trim().is_empty() {
                    let _ = ctx.shared.emit(
                        "voice.brain",
                        json!({
                            "phase": "first_delta",
                            "turnId": ctx.turn_id,
                            "provider": ctx.cfg.brain.provider,
                            "latencyMs": elapsed_ms(ctx.brain_start),
                        }),
                    );
                }
                if summary.brain_first_delta_ms.is_none() && !text.trim().is_empty() {
                    summary.brain_first_delta_ms = Some(elapsed_ms(ctx.brain_start));
                }
                if !text.is_empty() {
                    ctx.tts_pending.store(true, std::sync::atomic::Ordering::SeqCst);
                    any_text = true;
                    summary.response_chars += text.chars().count();
                    summary.response_text.push_str(&text);
                    sync_producer_progress(&ctx, &summary);
                    ctx.shared.append_pending_answer(&text);
                    answer_so_far.push_str(&text);
                    // HF01: live dashboard shows the streamed AI answer as it arrives.
                    let _ = ctx.shared.emit(
                        "voice.answer_delta",
                        json!({
                            "turnId": ctx.turn_id,
                            "delta": text,
                            "text": answer_so_far,
                            "chars": answer_so_far.chars().count(),
                        }),
                    );
                }
                for sentence in chunker.push(&text) {
                    if summary.first_text_chunk_ms.is_none() {
                        summary.first_text_chunk_ms = Some(elapsed_ms(ctx.finalized_at));
                    }
                    sync_producer_progress(&ctx, &summary);
                    if let Err(err) = synthesize_sentence_auto(
                        &ctx,
                        sentence,
                        &mut summary,
                        &mut segment_index,
                        &audio_tx,
                        &tts_provider,
                        tts_mock,
                        &speech_engine,
                        &dict,
                        streaming,
                    )
                    .await
                    {
                        if err.code != "cancelled" {
                            let _ = audio_tx.send(AudioMsg::Failed { error: err, summary }).await;
                        }
                        return;
                    }
                }
            }
            Some(BrainChunk::Done { meta }) => {
                summary.brain_total_ms = Some(elapsed_ms(ctx.brain_start));
                sync_producer_progress(&ctx, &summary);
                // V06B-HF02: store the completed answer before playback ends so a
                // barge-in during TTS does not lose the context for follow-ups.
                ctx.shared.commit_pending_turn();
                if let Some(sentence) = chunker.flush() {
                    if summary.first_text_chunk_ms.is_none() {
                        summary.first_text_chunk_ms = Some(elapsed_ms(ctx.finalized_at));
                    }
                    if let Err(err) = synthesize_sentence_auto(
                        &ctx,
                        sentence,
                        &mut summary,
                        &mut segment_index,
                        &audio_tx,
                        &tts_provider,
                        tts_mock,
                        &speech_engine,
                        &dict,
                        streaming,
                    )
                    .await
                    {
                        if err.code != "cancelled" {
                            let _ = audio_tx.send(AudioMsg::Failed { error: err, summary }).await;
                        }
                        return;
                    }
                }
                let _ = ctx.shared.emit(
                    "voice.brain",
                    json!({
                        "phase": "done",
                        "turnId": ctx.turn_id,
                        "provider": ctx.cfg.brain.provider,
                        "latencyMs": summary.brain_total_ms,
                        "firstDeltaMs": summary.brain_first_delta_ms,
                        "chars": summary.response_chars,
                        "meta": meta,
                    }),
                );
                let _ = audio_tx.send(AudioMsg::Finished(summary)).await;
                return;
            }
            Some(BrainChunk::Error(err)) => {
                summary.brain_total_ms = Some(elapsed_ms(ctx.brain_start));
                sync_producer_progress(&ctx, &summary);
                let _ = ctx.shared.emit(
                    "voice.brain",
                    json!({
                        "phase": "error",
                        "turnId": ctx.turn_id,
                        "provider": ctx.cfg.brain.provider,
                        "code": err.code,
                        "message": err.message,
                        "retryable": err.retryable,
                    }),
                );
                let _ = audio_tx.send(AudioMsg::Failed { error: err, summary }).await;
                return;
            }
            None => {
                // Brain channel closed. If text arrived, flush; otherwise report an error.
                summary.brain_total_ms = Some(elapsed_ms(ctx.brain_start));
                if let Some(sentence) = chunker.flush() {
                    if summary.first_text_chunk_ms.is_none() {
                        summary.first_text_chunk_ms = Some(elapsed_ms(ctx.finalized_at));
                    }
                    if let Err(err) = synthesize_sentence_auto(
                        &ctx,
                        sentence,
                        &mut summary,
                        &mut segment_index,
                        &audio_tx,
                        &tts_provider,
                        tts_mock,
                        &speech_engine,
                        &dict,
                        streaming,
                    )
                    .await
                    {
                        if err.code != "cancelled" {
                            let _ = audio_tx.send(AudioMsg::Failed { error: err, summary }).await;
                        }
                        return;
                    }
                }
                ctx.shared.commit_pending_turn();
                if !any_text {
                    let err = VoiceError::retryable("brain_stream_ended", "Brain-Stream endete ohne Antwort");
                    let _ = ctx.shared.emit(
                        "voice.brain",
                        json!({
                            "phase": "error",
                            "turnId": ctx.turn_id,
                            "provider": ctx.cfg.brain.provider,
                            "code": err.code,
                            "message": err.message,
                            "retryable": err.retryable,
                        }),
                    );
                    let _ = audio_tx.send(AudioMsg::Failed { error: err, summary }).await;
                    return;
                }
                let _ = ctx.shared.emit(
                    "voice.brain",
                    json!({
                        "phase": "done",
                        "turnId": ctx.turn_id,
                        "provider": ctx.cfg.brain.provider,
                        "latencyMs": summary.brain_total_ms,
                        "firstDeltaMs": summary.brain_first_delta_ms,
                        "chars": summary.response_chars,
                        "meta": null,
                    }),
                );
                let _ = audio_tx.send(AudioMsg::Finished(summary)).await;
                return;
            }
        }
    }
}

async fn play_segment_with_analysis(
    ctx: &TurnContext,
    segment: &TtsSegment,
    analyzer: &mut AudioAnalyzer,
    audio_frames: &mut u32,
) -> VoiceResult<PlaybackOutcome> {
    let sink_feeds_echo = ctx.sink.feeds_echo_reference();
    let audio = &segment.audio;
    let sample_rate = audio.sample_rate.max(1);
    let ranges = frame_ranges(audio.samples.len(), sample_rate, 30);
    let sink_info = ctx.sink.info();
    let source = "tts-output";
    let live = sink_info.live;
    let mock = audio.provider.mock || sink_info.mock;
    let provider = audio.provider.provider.clone();

    let emit_frame = |ctx: &TurnContext, analyzer: &mut AudioAnalyzer, audio_frames: &mut u32, range: (usize, usize)| {
        let analysis = analyzer.analyze(&audio.samples[range.0..range.1], sample_rate);
        ctx.shared.set_playback_dbfs(analysis.rms_dbfs);
        *audio_frames += 1;
        ctx.publish_audio_progress(*audio_frames);
        let data = AudioFrameData::from_analysis(
            analysis,
            source,
            live,
            mock,
            &provider,
            true,
            if live { 1.0 } else { 0.0 },
            Some(ctx.turn_id.clone()),
        );
        ctx.shared.set_audio(data.clone());
        ctx.shared.emit("voice.audio", serde_json::to_value(&data).unwrap_or(Value::Null));
    };

    let gain = ctx.cfg.voice.volume.clamp(0.0, 2.0);
    let playback_samples: Vec<f32> = if (gain - 1.0).abs() > 0.001 {
        audio.samples.iter().map(|s| (s * gain).clamp(-1.0, 1.0)).collect()
    } else {
        audio.samples.clone()
    };

    if !ctx.sink.realtime() {
        let outcome = tokio::select! {
            biased;
            _ = ctx.cancel.cancelled() => return Ok(PlaybackOutcome::Cancelled),
            r = ctx.sink.play_chunk(playback_samples.clone(), sample_rate, &ctx.cancel) => r?,
        };
        if outcome == PlaybackOutcome::Cancelled || ctx.cancel.is_cancelled() {
            ctx.sink.stop();
            return Ok(PlaybackOutcome::Cancelled);
        }
        for range in ranges {
            emit_frame(ctx, analyzer, audio_frames, range);
        }
        if !sink_feeds_echo {
            ctx.echo.stop_playback();
        }
        ctx.shared.set_playback_dbfs(-100.0);
        ctx.shared.arm_post_speech_guard(ctx.cfg.voice.post_speech_guard_ms);
        return Ok(PlaybackOutcome::Played);
    }

    let play_future = ctx.sink.play_chunk(playback_samples.clone(), sample_rate, &ctx.cancel);
    let analysis_future = async {
        let start = tokio::time::Instant::now();
        for (i, range) in ranges.into_iter().enumerate() {
            let due = start + Duration::from_millis(30 * i as u64);
            tokio::select! {
                biased;
                _ = ctx.cancel.cancelled() => return PlaybackOutcome::Cancelled,
                _ = tokio::time::sleep_until(due) => {}
            }
            // V05B-HF02: file/null sinks have no output callback, so the
            // pipeline feeds the exact render slice itself. A real CpalOutput
            // feeds the callback-consumed samples instead (V06B-HF01).
            if !sink_feeds_echo {
                ctx.echo.push_render(&playback_samples[range.0..range.1], sample_rate);
            }
            emit_frame(ctx, analyzer, audio_frames, range);
        }
        ctx.shared.set_playback_dbfs(-100.0);
        ctx.shared.arm_post_speech_guard(ctx.cfg.voice.post_speech_guard_ms);
        PlaybackOutcome::Played
    };
    let (play_result, analysis_outcome) = tokio::join!(play_future, analysis_future);
    if ctx.cancel.is_cancelled() || analysis_outcome == PlaybackOutcome::Cancelled {
        ctx.echo.stop_playback();
        ctx.sink.stop();
        ctx.shared.set_playback_dbfs(-100.0);
        return Ok(PlaybackOutcome::Cancelled);
    }
    match play_result {
        Ok(PlaybackOutcome::Played) => {
            if !sink_feeds_echo {
                ctx.echo.stop_playback();
            }
            Ok(PlaybackOutcome::Played)
        }
        Ok(PlaybackOutcome::Cancelled) => {
            ctx.echo.stop_playback();
            Ok(PlaybackOutcome::Cancelled)
        }
        Err(err) => {
            ctx.echo.stop_playback();
            Err(err)
        }
    }
}

// ------------------------------------------------------- sentence chunker

fn is_token_joiner(left: char, right: char) -> bool {
    let numeric_punct = |c: char| matches!(c, '.' | ',' | ':' | '-' | '/' | '%' | '°' | '+' | '€' | '$' | '×' | '^');
    if left.is_alphanumeric() && right.is_alphanumeric() {
        return true;
    }
    if left.is_alphanumeric() && numeric_punct(right) {
        return true;
    }
    if numeric_punct(left) && right.is_alphanumeric() {
        return true;
    }
    if numeric_punct(left) && numeric_punct(right) {
        return true;
    }
    left == '_' || right == '_'
}

pub struct SentenceChunker {
    buffer: String,
    min_chars: usize,
    max_chars: usize,
}

impl SentenceChunker {
    /// V05B-HF03: sentences are no longer cut at an arbitrary comma or
    /// whitespace in the first ~88 characters. Cutting a sentence into
    /// fragments forced Pocket TTS to end each fragment with sentence prosody
    /// and trailing silence, then restart the melody for the rest of the same
    /// sentence (fragments such as "Möchtest du" or "stabil." were stretched
    /// or mispronounced). Whole sentences keep one melody; only sentence-ending
    /// punctuation or a real length overrun at `max_chars` ends a chunk.
    pub fn new(min_chars: usize, max_chars: usize) -> Self {
        Self {
            buffer: String::new(),
            min_chars: min_chars.max(1),
            max_chars: max_chars.max(16),
        }
    }

    pub fn push(&mut self, text: &str) -> Vec<String> {
        self.buffer.push_str(text);
        let mut out = Vec::new();
        loop {
            if let Some(split_at) = self.find_sentence_boundary() {
                // Only take the sentence boundary when the sentence fits the
                // configured limit; otherwise split the oversized sentence at
                // a natural clause or word boundary first.
                if self.buffer[..split_at].chars().count() <= self.max_chars {
                    let rest = self.buffer.split_off(split_at);
                    let chunk = std::mem::replace(&mut self.buffer, rest);
                    let trimmed = chunk.trim();
                    if !trimmed.is_empty() {
                        out.push(trimmed.to_string());
                    }
                    continue;
                }
            }
            if self.buffer.chars().count() >= self.max_chars {
                if let Some(split_at) = self.find_soft_split() {
                    let rest = self.buffer.split_off(split_at);
                    let chunk = std::mem::replace(&mut self.buffer, rest);
                    let trimmed = chunk.trim();
                    if !trimmed.is_empty() {
                        out.push(trimmed.to_string());
                    }
                    continue;
                }
            }
            break;
        }
        out
    }

    pub fn flush(&mut self) -> Option<String> {
        let trimmed = self.buffer.trim();
        let out = if trimmed.is_empty() { None } else { Some(trimmed.to_string()) };
        self.buffer.clear();
        out
    }

    fn find_sentence_boundary(&self) -> Option<usize> {
        let mut count = 0usize;
        let chars: Vec<(usize, char)> = self.buffer.char_indices().collect();
        for (i, &(byte_idx, ch)) in chars.iter().enumerate() {
            count += 1;
            if count < self.min_chars {
                continue;
            }
            if ch == '\n' {
                return Some(byte_idx + ch.len_utf8());
            }
            // V05B: never split at '.' inside numbers, times, versions or URLs
            // – a boundary requires a following whitespace character. Semicolon
            // and colon are clause separators, not sentence ends; keeping them
            // in the sentence preserves the natural pause instead of producing
            // a one-word fragment.
            if matches!(ch, '.' | '!' | '?') {
                let next = chars.get(i + 1).map(|(_, c)| *c);
                if next.map(|c| c.is_whitespace()).unwrap_or(false) {
                    return Some(byte_idx + ch.len_utf8());
                }
            }
        }
        None
    }

    fn find_soft_split(&self) -> Option<usize> {
        let chars: Vec<(usize, char)> = self.buffer.char_indices().collect();
        let max_idx = self.max_chars.min(chars.len());
        // Prefer a clause boundary in the second half of the window so a long
        // sentence breaks at a natural pause instead of in the middle of a
        // phrase.
        let lower = (self.max_chars / 2).max(self.min_chars);
        let mut best_clause: Option<usize> = None;
        for i in lower.saturating_sub(1)..max_idx {
            let (byte, ch) = chars[i];
            let next = chars.get(i + 1).map(|(_, c)| *c);
            if matches!(ch, ',' | ';' | ':' | '–' | '—')
                && next
                    .map(|c| c.is_whitespace() || matches!(c, '–' | '—'))
                    .unwrap_or(true)
            {
                best_clause = Some(byte + ch.len_utf8());
            }
        }
        if best_clause.is_some() {
            return best_clause;
        }
        // Otherwise prefer the last whitespace before the limit.
        for i in (1..=max_idx).rev() {
            if chars[i - 1].1.is_whitespace() {
                return Some(chars[i - 1].0 + chars[i - 1].1.len_utf8());
            }
        }
        // No whitespace: move left to a safe token boundary so numbers, clock
        // times, units and versions are not cut in the middle. Guard `i <
        // chars.len()` so a buffer that is exactly `max_chars` long does not
        // index past its last character. A single long token without
        // whitespace stays intact; only the emergency valve at 4x the limit
        // hard-splits it.
        let mut i = max_idx;
        while i > 1 && i < chars.len() && is_token_joiner(chars[i - 1].1, chars[i].1) {
            i -= 1;
        }
        if i > 1 && i < chars.len() {
            return Some(chars[i].0);
        }
        if chars.len() > self.max_chars * 4 {
            return Some(chars[self.max_chars].0);
        }
        None
    }
}


/// V06B-HF01: pure echo/double-talk decision for the active AEC path. Kept
/// separate so signal-level scenarios (echo-only, double-talk, tail guard,
/// no-reference quiet) are unit-testable without hardware audio devices.
#[allow(clippy::too_many_arguments)]
/// V06B-HF02: normalized cross-correlation between the recent raw microphone
/// window (300 ms) and the playback reference shifted by 0..250 ms. Echo path
/// delay measured on the real USB device is ~84-90 ms; echo-only windows
/// reach 0.4-0.7 at that lag, while uncorrelated near-end speech stays lower.
fn raw_reference_correlation(raw: &[f32], reference: &[f32]) -> Option<f64> {
    const DEC: usize = 4; // 4 kHz
    const W: usize = 1_200; // 300 ms
    const MAX_LAG: usize = 1_000; // 250 ms
    let r: Vec<f32> = raw.iter().step_by(DEC).copied().collect();
    let x: Vec<f32> = reference.iter().step_by(DEC).copied().collect();
    let n = r.len().min(x.len());
    if n < W + MAX_LAG + 8 {
        return None;
    }
    let b = &r[n - W..n];
    let eb: f64 = b.iter().map(|v| (*v as f64) * (*v as f64)).sum();
    if eb < 1e-8 {
        return None;
    }
    let mut best = f64::NEG_INFINITY;
    for lag in 0..=MAX_LAG {
        let a = &x[n - W - lag..n - lag];
        let ea: f64 = a.iter().map(|v| (*v as f64) * (*v as f64)).sum();
        if ea < 1e-8 {
            continue;
        }
        let mut dot = 0.0_f64;
        for i in 0..W {
            dot += (a[i] as f64) * (b[i] as f64);
        }
        let corr = dot / (ea * eb).sqrt();
        if corr > best {
            best = corr;
        }
    }
    if best.is_finite() { Some(best) } else { None }
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct AdaptiveFloorDetails {
    floor_db: f32,
    baseline_term_db: Option<f32>,
    projected_term_db: f32,
}

/// V06B-HF04 diagnostic: expose the two additive terms of the adaptive echo
/// floor without changing the threshold or its clamp.
fn adaptive_floor_details(baseline_db: Option<f32>, recent_ref_dbfs: f32, measured_suppression_db: f64) -> AdaptiveFloorDetails {
    let projected_term_db = recent_ref_dbfs - measured_suppression_db as f32 + 6.0;
    let baseline_term_db = baseline_db.map(|b| b + 6.0);
    let floor_db = baseline_term_db
        .map(|b| b.max(projected_term_db).max(-55.0))
        .unwrap_or(projected_term_db.max(-55.0));
    AdaptiveFloorDetails {
        floor_db,
        baseline_term_db,
        projected_term_db,
    }
}

fn aec_barge_decision(
    headset: bool,
    reference_active: bool,
    residual_dbfs: f32,
    reference_dbfs: f32,
    recent_ref_dbfs: f32,
    raw_dbfs: f32,
    vad_candidate: bool,
    baseline_db: Option<f32>,
    measured_suppression_db: f64,
    tail_active: bool,
    margin_db: f32,
) -> (bool, &'static str) {
    let raw_fallback = headset
        && reference_active
        && raw_dbfs >= reference_dbfs + 3.0
        && raw_dbfs >= -35.0;
    if reference_active {
        // V06B-HF02: the acoustic echo arrives ~80-90 ms after the render
        // sample, followed by room decay. Compare against the loudest recent
        // reference (last 12 frames = 360 ms), not only the current frame: a
        // short dip in TTS output must not hide the echo tail.
        let effective_ref = recent_ref_dbfs.max(reference_dbfs);
        let adaptive_floor_db = adaptive_floor_details(baseline_db, effective_ref, measured_suppression_db).floor_db;
        let classic = residual_dbfs >= effective_ref + margin_db;
        let adaptive = baseline_db.is_some() && vad_candidate && residual_dbfs >= adaptive_floor_db;
        if classic {
            (true, "allow")
        } else if adaptive {
            (true, "allow_adaptive_double_talk")
        } else if raw_fallback {
            (true, "allow_raw_headset_double_talk")
        } else {
            (false, "suppress_echo")
        }
    } else if tail_active {
        // V06B-HF02: a loud near-end command (residual and raw well above the
        // echo floor, with VAD speech) must not be swallowed by the short tail
        // guard between TTS sentences when the render reference is silent.
        if vad_candidate && residual_dbfs >= -35.0 && raw_dbfs >= -35.0 {
            (true, "allow_echo_tail_speech")
        } else {
            (false, "suppress_echo_tail")
        }
    } else {
        ((vad_candidate || raw_fallback) && raw_dbfs >= -55.0, "allow_no_reference_quiet")
    }
}

/// V06C-EARLY: diagnostic view of the acceptance threshold. Returns the lowest
/// residual threshold that would have accepted the frame and the distance
/// `residual - threshold` (negative = below the acceptance threshold).
/// Pure helper; it never changes the guard decision itself.
#[allow(clippy::too_many_arguments)]
fn acoustic_acceptance_threshold(
    headset: bool,
    reference_active: bool,
    residual_dbfs: f32,
    raw_dbfs: f32,
    reference_dbfs: f32,
    recent_ref_dbfs: f32,
    vad_candidate: bool,
    baseline_db: Option<f32>,
    measured_suppression_db: f64,
    tail_active: bool,
    margin_db: f32,
) -> (f32, f32) {
    if reference_active {
        let effective_ref = recent_ref_dbfs.max(reference_dbfs);
        let floor_db = adaptive_floor_details(baseline_db, effective_ref, measured_suppression_db).floor_db;
        let classic = effective_ref + margin_db;
        let adaptive_applies = baseline_db.is_some() && vad_candidate;
        let threshold = if adaptive_applies { classic.min(floor_db) } else { classic };
        let mut best_threshold = threshold;
        let mut best_margin = residual_dbfs - threshold;
        if headset && raw_dbfs >= reference_dbfs + 3.0 && raw_dbfs >= -35.0 {
            let raw_margin = raw_dbfs + 35.0;
            if raw_margin > best_margin {
                best_threshold = -35.0;
                best_margin = raw_margin;
            }
        }
        (best_threshold, best_margin)
    } else if tail_active {
        // Tail guard: both residual and raw must reach -35 dBFS.
        (-35.0, residual_dbfs.min(raw_dbfs) + 35.0)
    } else {
        // Quiet reference: raw must reach -55 dBFS.
        (-55.0, raw_dbfs + 55.0)
    }
}

#[cfg(test)]
mod hf01_barge_tests {
    use super::aec_barge_decision;

    #[test]
    fn thirty_synthetic_echo_and_double_talk_scenarios() {
        let mut checked = 0usize;
        // 1-10: echo-only frames while the render reference is active must not
        // trigger a barge-in (classic and adaptive thresholds both unmet).
        for (i, (residual, baseline, reference)) in [
            (-30.0f32, -25.0f32, -8.0f32), (-20.0, -18.0, -6.0), (-45.0, -40.0, -15.0),
            (-35.0, -30.0, -10.0), (-25.0, -22.0, -8.0), (-15.0, -15.0, -4.0),
            (-50.0, -45.0, -18.0), (-28.0, -24.0, -9.0), (-38.0, -32.0, -12.0),
            (-22.0, -20.0, -7.0),
        ].iter().enumerate() {
            let (allow, decision) = aec_barge_decision(false, true, *residual, *reference, *reference, *residual + 5.0, false, Some(*baseline), 0.0, false, 0.0);
            assert!(!allow, "echo-only scenario {} allowed ({decision})", i + 1);
            assert_eq!(decision, "suppress_echo", "scenario {}", i + 1);
            checked += 1;
        }
        // 11-20: genuine near-end speech (VAD candidate) above learned echo floor
        // + 6 dB is accepted even when the classic reference comparison fails.
        for (i, (residual, baseline, reference)) in [
            (-23.0f32, -30.0f32, 0.0f32), (-20.0, -28.0, 0.0), (-18.0, -26.0, 2.0),
            (-12.0, -22.0, 5.0), (-8.0, -20.0, 5.0), (-23.5, -30.0, 10.0),
            (-10.0, -18.0, 4.0), (-5.0, -16.0, 6.0), (-14.0, -24.0, 3.0),
            (-2.0, -12.0, 8.0),
        ].iter().enumerate() {
            let (allow, decision) = aec_barge_decision(false, true, *residual, *reference, *reference, *residual + 12.0, true, Some(*baseline), 40.0, false, 0.0);
            assert!(allow, "double-talk scenario {} suppressed ({decision})", i + 11);
            assert_eq!(decision, "allow_adaptive_double_talk", "scenario {}", i + 11);
            // The same frame without a VAD candidate must stay suppressed.
            let (allow_no_vad, _) = aec_barge_decision(false, true, *residual, *reference, *reference, *residual + 12.0, false, Some(*baseline), 40.0, false, 0.0);
            assert!(!allow_no_vad, "adaptive allow without VAD candidate at scenario {}", i + 11);
            checked += 1;
        }
        // 21-25: short acoustic/pipeline tail after reference stops is guarded.
        for i in 0..5 {
            let (allow, decision) = aec_barge_decision(false, false, -60.0, -100.0, -100.0, -20.0, true, Some(-30.0), 0.0, true, 0.0);
            assert!(!allow && decision == "suppress_echo_tail", "tail scenario {}", i + 21);
            // V06B-HF02: a loud near-end Stopp with high residual is not tail echo.
            let (allow_speech, decision_speech) = aec_barge_decision(false, false, -18.0, -100.0, -100.0, -16.0, true, Some(-30.0), 0.0, true, 0.0);
            assert!(allow_speech && decision_speech == "allow_echo_tail_speech", "tail speech scenario {}", i + 21);
            checked += 1;
        }
        // V06B-HF02: classic double-talk allow without VAD candidate stays allowed;
        // the caller now counts it instead of discarding it on VAD flicker.
        {
            let (allow, decision) = aec_barge_decision(false, true, -20.0, -26.0, -26.0, -20.0, false, None, 0.0, false, 6.0);
            assert!(allow && decision == "allow", "classic double-talk without VAD must allow");
        }
        // 26-30: after the tail with no render reference, genuine speech can
        // interrupt; silence below -55 dBFS cannot.
        for i in 0..5 {
            let (allow, decision) = aec_barge_decision(false, false, -60.0, -100.0, -100.0, -20.0, true, Some(-30.0), 0.0, false, 0.0);
            assert!(allow && decision == "allow_no_reference_quiet", "quiet scenario {}", i + 26);
            let (allow_silence, _) = aec_barge_decision(false, false, -100.0, -100.0, -100.0, -70.0, true, None, 0.0, false, 0.0);
            assert!(!allow_silence, "silence scenario {}", i + 26);
            checked += 1;
        }
        assert_eq!(checked, 30);
    }

    /// V06B-HF02: frames captured during a real isolated TTS playback without
    /// any user speech (diagnostics diag-20261218-194822) that the old logic
    /// accepted as double talk. All must now be rejected as echo.
    #[test]
    fn hf02_raw_reference_correlation_separates_echo_from_near_end() {
        use super::raw_reference_correlation;
        let mut state = 0x1234_5678_u32;
        let mut rnd = || {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            (state as f32 / u32::MAX as f32) * 2.0 - 1.0
        };
        let n = 13_000usize; // > 0.8 s at 16 kHz
        let reference: Vec<f32> = (0..n).map(|i| ((i as f32) * 0.07).sin() * 0.4 * (0.5 + 0.5 * rnd())).collect();
        let lag = 1_440usize; // 90 ms
        let mut raw_echo = vec![0.0f32; n];
        for i in lag..n {
            raw_echo[i] = reference[i - lag] * 0.3 + rnd() * 0.01;
        }
        let echo_corr = raw_reference_correlation(&raw_echo, &reference).unwrap();
        assert!(echo_corr >= 0.35, "echo correlation too low: {echo_corr}");
        // Uncorrelated near-end speech-like noise over a quiet reference.
        let quiet_ref: Vec<f32> = reference.iter().map(|v| v * 0.02).collect();
        let near_end: Vec<f32> = (0..n).map(|_| rnd() * 0.2).collect();
        let near_corr = raw_reference_correlation(&near_end, &quiet_ref).unwrap_or(0.0);
        assert!(near_corr < 0.35, "near-end correlation too high: {near_corr}");
    }

    #[test]
    fn hf02_echo_only_leak_frames_are_blocked() {
        // (residual, ref, recent_ref, raw, vad, baseline, measured_supp, decision)
        let echo_only = [
            (-29.57f32, -16.86f32, -13.0f32, -25.63f32, true, -60.21f32, 6.48f64, "allow_adaptive_double_talk"),
            (-35.79, -12.62, -11.5, -20.68, true, -61.42, 18.97, "allow_adaptive_double_talk"),
            (-36.50, -11.76, -11.5, -26.08, true, -61.42, 21.14, "allow_adaptive_double_talk"),
            (-23.97, -37.90, -9.5, -22.93, false, -23.97, 0.0, "allow"),
            (-24.11, -27.74, -13.9, -22.75, false, -24.11, 0.0, "allow"),
            (-27.77, -41.03, -12.8, -25.48, false, -27.77, 0.0, "allow"),
            // Live incident 2026-12-18 19:15:49Z (allow_adaptive_double_talk).
            (-31.2, -25.2, -18.0, -29.1, true, -50.0, 13.67, "allow_adaptive_double_talk"),
        ];
        for (i, (res, reference, recent, raw, vad, baseline, supp, old)) in echo_only.iter().enumerate() {
            let (allow, decision) = aec_barge_decision(false, true, *res, *reference, *recent, *raw, *vad, Some(*baseline), *supp, false, 0.0);
            assert!(!allow, "HF02 echo-only frame {} still allowed as {} (old {}: {})", i + 1, decision, old, decision);
        }
        // Genuine near-end speech while AEC suppresses the echo well must pass.
        let (allow, decision) = aec_barge_decision(false, true, -20.0, -12.0, -12.0, -14.0, true, Some(-55.0), 25.0, false, 0.0);
        assert!(allow, "genuine near-end speech blocked ({decision})");
        assert_eq!(decision, "allow_adaptive_double_talk");
    }

    /// V06C-EARLY: the incident of 2026-12-20 11:42:29Z (user "Stopp!"),
    /// residual -30.3 dBFS vs adaptive floor -30.0 dBFS. The guard is NOT
    /// relaxed here: the test documents the exact boundary behaviour.
    #[test]
    fn acoustic_incident_20261220_boundary_is_reproduced_without_relaxation() {
        let baseline = Some(-80.0f32);
        let measured_suppression = 16.1f64;
        let recent_ref = -19.9f32;
        let reference = -27.9f32;
        let (threshold, margin) = super::acoustic_acceptance_threshold(
            false, true, -30.3, -28.2, reference, recent_ref, true, baseline, measured_suppression, false, 0.0,
        );
        // adaptive floor = recent_ref - suppression + 6 = -19.9 - 16.1 + 6 = -30.0
        assert!((threshold + 30.0).abs() < 0.05, "threshold={threshold}");
        assert!((margin + 0.3).abs() < 0.05, "margin={margin}");
        let (allow, decision) = aec_barge_decision(
            false, true, -30.3, reference, recent_ref, -28.2, true, baseline, measured_suppression, false, 0.0,
        );
        assert!(!allow, "incident frame must stay rejected");
        assert_eq!(decision, "suppress_echo");
        // Exactly at the threshold the adaptive double-talk rule accepts.
        let (allow, decision) = aec_barge_decision(
            false, true, -30.0, reference, recent_ref, -28.2, true, baseline, measured_suppression, false, 0.0,
        );
        assert!(allow, "at threshold the rule must allow");
        assert_eq!(decision, "allow_adaptive_double_talk");
    }

    /// Boundary sweep with speech, echo and different signal levels. The
    /// classic rule needs residual >= effective_ref + margin; the adaptive rule
    /// needs VAD speech and residual >= max(baseline+6, recent_ref-suppression+6, -55).
    #[test]
    fn acoustic_guard_boundary_sweep_speech_echo_levels() {
        // Classic boundary: effective_ref = -24.0, margin = 0.0.
        let (allow, decision) = aec_barge_decision(false, true, -24.1, -24.0, -24.0, -16.0, false, None, 0.0, false, 0.0);
        assert!(!allow && decision == "suppress_echo", "{allow} {decision}");
        let (allow, decision) = aec_barge_decision(false, true, -24.0, -24.0, -24.0, -16.0, false, None, 0.0, false, 0.0);
        assert!(allow && decision == "allow", "{allow} {decision}");
        // Classic uses the loudest recent reference (360 ms), not only the current frame.
        let (allow, _) = aec_barge_decision(false, true, -23.0, -30.0, -22.0, -20.0, false, None, 0.0, false, 0.0);
        assert!(!allow, "recent reference -22.0 must dominate the current -30.0");
        // Adaptive boundary at three suppression levels: threshold = ref - supp + 6.
        for supp in [12.0f64, 16.1, 22.0] {
            let ref_db = -20.0f32;
            let floor = ref_db - supp as f32 + 6.0;
            let (allow_below, dec_below) = aec_barge_decision(
                false, true, floor - 0.1, ref_db, ref_db, floor - 0.1, true, Some(-80.0), supp, false, 0.0,
            );
            assert!(!allow_below && dec_below == "suppress_echo", "supp={supp} floor={floor}: {allow_below} {dec_below}");
            let (allow_at, dec_at) = aec_barge_decision(
                false, true, floor, ref_db, ref_db, floor, true, Some(-80.0), supp, false, 0.0,
            );
            assert!(allow_at && dec_at == "allow_adaptive_double_talk", "supp={supp} floor={floor}: {allow_at} {dec_at}");
            // Without VAD speech the adaptive rule must not accept.
            let (allow_novad, dec_novad) = aec_barge_decision(
                false, true, floor + 1.0, ref_db, ref_db, floor + 1.0, false, Some(-80.0), supp, false, 0.0,
            );
            assert!(!allow_novad && dec_novad == "suppress_echo", "supp={supp}: {allow_novad} {dec_novad}");
        }
        // Echo-only (no speech) at different levels is always suppressed while reference is active.
        for (residual, raw) in [(-55.0f32, -45.0f32), (-35.0, -30.0), (-20.0, -18.0)] {
            let (allow, decision) = aec_barge_decision(
                false, true, residual, -12.0, -12.0, raw, false, Some(-60.0), 18.0, false, 0.0,
            );
            assert!(!allow && decision == "suppress_echo", "echo level residual={residual} raw={raw}: {decision}");
        }
        // Tail guard: needs speech AND residual AND raw >= -35 dBFS.
        let (allow, decision) = aec_barge_decision(false, false, -35.1, -100.0, -100.0, -35.1, true, None, 0.0, true, 0.0);
        assert!(!allow && decision == "suppress_echo_tail", "{allow} {decision}");
        let (allow, decision) = aec_barge_decision(false, false, -35.0, -100.0, -100.0, -35.0, true, None, 0.0, true, 0.0);
        assert!(allow && decision == "allow_echo_tail_speech", "{allow} {decision}");
        // Quiet reference after tail: speech accepted at -55 dBFS raw, below rejected.
        let (allow, decision) = aec_barge_decision(false, false, -70.0, -100.0, -100.0, -55.0, true, None, 0.0, false, 0.0);
        assert!(allow && decision == "allow_no_reference_quiet", "{allow} {decision}");
        let (allow, decision) = aec_barge_decision(false, false, -70.0, -100.0, -100.0, -55.1, true, None, 0.0, false, 0.0);
        assert!(!allow && decision == "allow_no_reference_quiet", "{allow} {decision}");
        // Diagnostic threshold distance matches the guard decisions.
        let (th, margin) = super::acoustic_acceptance_threshold(false, false, -70.0, -55.0, -100.0, -100.0, true, None, 0.0, false, 0.0);
        assert_eq!(th, -55.0);
        assert!((margin - 0.0).abs() < 0.01);
        let (th, margin) = super::acoustic_acceptance_threshold(false, false, -37.5, -39.3, -100.0, -23.6, true, Some(-65.6), 15.5, true, 0.0);
        assert_eq!(th, -35.0);
        assert!((margin + 4.3).abs() < 0.05, "margin={margin}");
    }
}

/// V06B-HF04: pure offline tests for the rolling barge-in accumulator and the
/// dual (raw + AEC-cleaned) echo correlation guard. No audio devices involved.
#[cfg(test)]
mod hf04_barge_tests {
    use super::{adaptive_floor_details, raw_reference_correlation, BargeAccumulator};

    fn pseudo_random(state: &mut u32) -> f32 {
        *state ^= *state << 13;
        *state ^= *state >> 17;
        *state ^= *state << 5;
        (*state as f32 / u32::MAX as f32) * 2.0 - 1.0
    }

    #[test]
    fn hf04_twenty_natural_short_interruptions_trigger_within_350ms() {
        let frame_ms = 30u32;
        let gap_tolerance_ms = 150u32;
        let window_ms = 350u32;
        let min_ms = 180u32;
        let mut succeeded = 0usize;
        for trial in 0..20usize {
            let mut acc = BargeAccumulator::default();
            // Short spoken word ("Stopp", "Warte mal", ...) with an internal
            // closure/plosive gap of 0..120 ms. Total speech >= 180 ms.
            let first = 2 + (trial % 3);
            let gap = 1 + (trial % 4);
            let second = (6usize.saturating_sub(first)).max(2);
            let mut triggered_at_ms = None;
            for frame_idx in 0..30usize {
                let candidate = frame_idx < first
                    || (frame_idx >= first + gap && frame_idx < first + gap + second);
                let started = acc.observe(candidate, frame_ms, gap_tolerance_ms, window_ms);
                if frame_idx == 0 {
                    assert!(started, "trial {trial}: erster Kandidat muss Lauf starten");
                }
                if acc.run_ms() >= min_ms {
                    triggered_at_ms = Some((frame_idx as u32 + 1) * frame_ms);
                    break;
                }
            }
            let at = triggered_at_ms.unwrap_or_else(|| panic!("trial {trial}: kein Trigger"));
            assert!(at <= 350, "trial {trial}: Trigger erst nach {at} ms");
            assert_eq!(acc.run_ms(), min_ms, "trial {trial}: Evidenzsumme");
            succeeded += 1;
        }
        assert_eq!(succeeded, 20, "mindestens 19/20 kurze Unterbrechungen erwartet");
    }

    #[test]
    fn hf04_gap_over_tolerance_resets_evidence() {
        let mut acc = BargeAccumulator::default();
        for _ in 0..3 {
            acc.observe(true, 30, 150, 1_000);
        }
        assert_eq!(acc.run_ms(), 90);
        for _ in 0..5 {
            acc.observe(false, 30, 150, 1_000);
        }
        assert_eq!(acc.run_ms(), 90, "150 ms Lücke muss toleriert werden");
        acc.observe(false, 30, 150, 1_000);
        assert_eq!(acc.run_ms(), 0, "180 ms Lücke muss die Evidenz zurücksetzen");
        assert_eq!(acc.span_frames(), 0);
    }

    #[test]
    fn hf04_rolling_window_prevents_stale_evidence_buildup() {
        let mut acc = BargeAccumulator::default();
        let mut max_run = 0u32;
        // One candidate frame every 180 ms: never enough density for 180 ms
        // within a 400 ms window, even though each gap is within tolerance.
        for frame in 0..90usize {
            let candidate = frame % 6 == 0;
            acc.observe(candidate, 30, 150, 400);
            max_run = max_run.max(acc.run_ms());
        }
        assert!(max_run < 180, "rollierendes Fenster muss alte Evidenz verwerfen (max {max_run} ms)");
    }

    #[test]
    fn hf04_multiple_long_gaps_do_not_trigger_late() {
        // Two candidate frames followed by a 150-ms gap, repeated. Within a
        // 350-ms latency window this never accumulates 180 ms of evidence;
        // a longer window must not turn this into a late trigger.
        let mut acc = BargeAccumulator::default();
        let mut max_run = 0u32;
        for frame in 0..90usize {
            let phase = frame % 7;
            let candidate = phase == 0 || phase == 1;
            acc.observe(candidate, 30, 150, 350);
            max_run = max_run.max(acc.run_ms());
        }
        assert!(
            max_run < 180,
            "verstreute Evidenz darf nicht spaet triggern (max {max_run} ms)"
        );
    }

    #[test]
    fn hf04_adaptive_floor_details_expose_terms_without_changing_values() {
        let projected = adaptive_floor_details(Some(-72.0), -20.4, 9.0);
        assert!((projected.projected_term_db - (-23.4)).abs() < 0.02);
        assert!((projected.floor_db - (-23.4)).abs() < 0.02);
        assert_eq!(projected.baseline_term_db, Some(-66.0));
        let baseline = adaptive_floor_details(Some(-40.0), -80.0, 20.0);
        assert_eq!(baseline.baseline_term_db, Some(-34.0));
        assert_eq!(baseline.floor_db, -34.0);
        let clamped = adaptive_floor_details(None, -100.0, 0.0);
        assert_eq!(clamped.baseline_term_db, None);
        assert_eq!(clamped.floor_db, -55.0);
    }

    #[test]
    fn hf04_echo_suppressed_gap_resets_barge_evidence() {
        let mut acc = BargeAccumulator::default();
        for _ in 0..3 {
            acc.observe(true, 30, 150, 350);
        }
        assert_eq!(acc.run_ms(), 90);
        // Sechs vom Echo-Guard unterdrueckte Kandidatenframes (180 ms) sind
        // fuer den Akkumulator eine Luecke ueber 150 ms und loeschen die Evidenz.
        for _ in 0..6 {
            acc.observe(false, 30, 150, 350);
        }
        assert_eq!(acc.run_ms(), 0);
        assert_eq!(acc.span_frames(), 0);
    }

    #[test]
    fn hf04_thirty_echo_only_scenarios_never_trigger() {
        for trial in 0..30usize {
            let mut acc = BargeAccumulator::default();
            for _ in 0..120 {
                acc.observe(false, 30, 150, 1_000);
            }
            assert_eq!(acc.run_ms(), 0, "Echo-only-Szenario {trial} hat Evidenz akkumuliert");
            assert_eq!(acc.span_frames(), 0);
        }
    }

    #[test]
    fn hf04_dual_correlation_accepts_clean_near_end_and_blocks_echo_only() {
        let n = 13_000usize;
        let mut state = 0x1234_5678u32;
        let reference: Vec<f32> = (0..n)
            .map(|i| ((i as f32) * 0.07).sin() * 0.4 * (0.5 + 0.5 * pseudo_random(&mut state)))
            .collect();
        let lag = 1_440usize;
        let mut echo = vec![0.0f32; n];
        for i in lag..n {
            echo[i] = reference[i - lag] * 0.3;
        }
        let speech: Vec<f32> = (0..n).map(|_| pseudo_random(&mut state) * 0.08).collect();
        // Near-end speech over echo: raw still correlates, but AEC3 removes most
        // echo from the cleaned residual used for VAD/STT.
        let raw_mix: Vec<f32> = echo.iter().zip(speech.iter()).map(|(e, s)| e + s).collect();
        let clean_mix: Vec<f32> = speech.iter().zip(echo.iter()).map(|(s, e)| s + e * 0.05).collect();
        let raw_corr = raw_reference_correlation(&raw_mix, &reference).unwrap();
        let clean_corr = raw_reference_correlation(&clean_mix, &reference).unwrap();
        assert!(raw_corr >= 0.35, "Rohmikrofon-Korrelation zu niedrig: {raw_corr}");
        assert!(clean_corr < 0.35, "Clean-Korrelation zu hoch: {clean_corr}");
        assert!(!(raw_corr >= 0.35 && clean_corr >= 0.35), "Dual-Guard darf Near-End nicht verwerfen");
        // Echo-only (AEC leak): both raw and cleaned signal correlate strongly.
        let leak_clean: Vec<f32> = echo
            .iter()
            .map(|e| e + pseudo_random(&mut state) * 0.02)
            .collect();
        let raw_echo_corr = raw_reference_correlation(&echo, &reference).unwrap();
        let clean_echo_corr = raw_reference_correlation(&leak_clean, &reference).unwrap();
        assert!(raw_echo_corr >= 0.35 && clean_echo_corr >= 0.35, "Echo-only muss vom Dual-Guard blockiert werden");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tts_speakable_cleans_markup_citations_and_memory_keys() {
        assert_eq!(
            tts_speakable("**FERRUM JARVIS** ist aktiv."),
            "FERRUM JARVIS ist aktiv."
        );
        assert_eq!(
            tts_speakable("GPU-Temperatur: 64 °C (1076 ms) [Ferrum Core · J04SIG2 · normal]"),
            "G P U-Temperatur: vierundsechzig Grad Celsius (eintausendsechsundsiebzig Millisekunden)"
        );
        assert_eq!(
            tts_speakable("profil.name: Robin · profil.interessen: Gaming, Hardware"),
            "Name: Robin, Interessen: Gaming, Hardware"
        );
        assert_eq!(tts_speakable("[Ferrum Core · J04SIG2 · normal]."), "");
        assert_eq!(tts_speakable("Erster Satz ist fertig."), "Erster Satz ist fertig.");
        assert_eq!(empty_transcript_cause(-36.7, -3.0), "impulsive_noise");
        assert_eq!(empty_transcript_cause(-45.0, -30.0), "too_quiet");
        assert_eq!(empty_transcript_cause(-30.0, -11.0), "unrecognized");
    }

    #[test]
    fn tts_speakable_normalizes_technical_values_for_speech() {
        assert_eq!(
            tts_speakable("Die RTX 3080 läuft mit 53 °C, 14,7 % Last, 4,67 GHz und 1850 RPM."),
            "Die R T X dreißig achtzig läuft mit dreiundfünfzig Grad Celsius, vierzehn Komma sieben Prozent Last, vier Komma sechs sieben Gigahertz und achtzehnhundertfünfzig Umdrehungen pro Minute."
        );
        assert_eq!(
            tts_speakable("Version 0.0.1.3, Uhrzeit 17:05."),
            "Version null Punkt null Punkt eins Punkt drei, Uhrzeit siebzehn Uhr fünf."
        );
        assert_eq!(
            tts_speakable("Siehe [Handbuch](https://example.com/docs) für die CPU."),
            "Siehe Handbuch für die C P U."
        );
    }

    #[test]
    fn sentence_chunker_streams_sentences() {
        let mut c = SentenceChunker::new(8, 80);
        assert!(c.push("Hallo").is_empty());
        let out = c.push(" Welt. Das ist der zweite Satz! Und ");
        assert_eq!(out, vec!["Hallo Welt.".to_string(), "Das ist der zweite Satz!".to_string()]);
        assert_eq!(c.flush().as_deref(), Some("Und"));
        assert_eq!(c.flush(), None);
    }

    #[test]
    fn engine_specific_speech_normalization_pocket_variant() {
        let dict = PronDictionary::builtin();
        assert_eq!(
            tts_speakable_for(
                "Die Grafikkarte hat 32 GB VRAM bei 2,75 GHz und 54 °C.",
                "pocket",
                &dict
            ),
            "Die Grafikkarte hat zweiunddreißig Gigabait Vau Ramm bei zwei Komma sieben fünf Gigahertz und vierundfünfzig Grad Celsius."
        );
        assert_eq!(
            tts_speakable_for("Es ist 14:30 Uhr und der Preis ist 149,99 €.", "piper", &dict),
            "Es ist vierzehn Uhr dreißig und der Preis ist einhundertneunundvierzig Euro und neunundneunzig Cent."
        );
    }

    #[test]
    fn sentence_chunker_does_not_split_time_or_version() {
        let mut c = SentenceChunker::new(8, 80);
        assert!(c.push("Es ist 14:").is_empty());
        let out = c.push("30 Uhr. Danach");
        assert_eq!(out, vec!["Es ist 14:30 Uhr.".to_string()]);
        assert_eq!(c.flush().as_deref(), Some("Danach"));

        let mut v = SentenceChunker::new(8, 80);
        assert!(v.push("Aktuell ist v1.").is_empty());
        let out = v.push("2.3 aktiv. " );
        assert_eq!(out, vec!["Aktuell ist v1.2.3 aktiv.".to_string()]);
    }

    #[test]
    fn sentence_chunker_does_not_split_number_or_unit() {
        let mut c = SentenceChunker::new(8, 80);
        assert!(c.push("Die Temperatur beträgt 54").is_empty());
        assert!(c.push(" °").is_empty());
        let out = c.push("C. " );
        assert_eq!(out, vec!["Die Temperatur beträgt 54 °C.".to_string()]);
    }

    #[test]
    fn sentence_chunker_soft_split_avoids_token_middle() {
        let mut c = SentenceChunker::new(8, 16);
        let out = c.push("Ein sehr langer unbekanntertoken1234567890 Ende. ");
        let joined = out.join(" ");
        assert!(!joined.contains("unbekannter") || !joined.ends_with("unbekannter"));
        let all: Vec<String> = out.into_iter().chain(c.flush()).collect();
        assert_eq!(all.join(" ").replace("  ", " "), "Ein sehr langer unbekanntertoken1234567890 Ende.");
    }

    #[test]
    fn sentence_chunker_keeps_comma_sentences_whole() {
        let mut c = SentenceChunker::new(12, 135);
        let s = "Möchtest du, dass ich dir die Temperatur nur kurz nenne oder gleich den ganzen Bericht vorlese?";
        let out = c.push(&format!("{s} "));
        assert_eq!(out, vec![s.to_string()]);
        assert_eq!(c.flush(), None);

        let mut g = SentenceChunker::new(12, 135);
        let s2 = "Die Grafikkarte bleibt mit achtundfünfzig Grad Celsius im angenehmen Bereich, und die Lüfter drehen gleichmäßig.";
        let out2 = g.push(&format!("{s2} "));
        assert_eq!(out2, vec![s2.to_string()]);
    }

    #[test]
    fn sentence_chunker_colon_is_not_sentence_end() {
        let mut c = SentenceChunker::new(12, 135);
        let s = "Status: Die Temperaturen bleiben stabil und die Lüfter drehen gleichmäßig.";
        assert_eq!(c.push(&format!("{s} ")), vec![s.to_string()]);
    }

    #[test]
    fn sentence_chunker_long_sentence_soft_splits_at_clause() {
        let mut c = SentenceChunker::new(12, 50);
        let s = "Die Temperaturen bleiben heute sehr stabil, und die Lüfter drehen ruhig weiter.";
        let out = c.push(s);
        assert!(!out.is_empty());
        assert!(out[0].chars().count() <= 50);
        let rest = c.flush().unwrap_or_default();
        let joined = format!("{} {}", out.join(" "), rest);
        assert_eq!(joined.replace("  ", " "), s);
    }

    #[test]
    fn sentence_chunker_exact_limit_and_safety_valve() {
        let mut exact = SentenceChunker::new(8, 16);
        assert!(exact.push("aaaaaaaaaaaaaaaa").is_empty());
        assert_eq!(exact.flush().as_deref(), Some("aaaaaaaaaaaaaaaa"));

        // A single overlong token is not cut in the middle before the 4x
        // emergency threshold; above it, the token is hard-split without loss.
        let mut token = SentenceChunker::new(8, 16);
        let long = "x".repeat(70);
        let mut chunks = token.push(&long);
        chunks.extend(token.flush());
        assert!(!chunks.is_empty());
        assert!(chunks[0].chars().count() <= 16);
        assert_eq!(chunks.concat(), long);
    }

    #[test]
    fn sentence_chunker_long_sentence_with_short_tail_keeps_length_cap() {
        let mut c = SentenceChunker::new(12, 50);
        let text = "Die Temperaturen bleiben heute sehr stabil, und die Lüfter drehen ruhig weiter. Kurz. Danach kommt noch ein Satz.";
        let mut chunks = c.push(text);
        chunks.extend(c.flush());
        assert!(chunks.iter().all(|s| s.chars().count() <= 50));
        assert_eq!(chunks.join(" ").replace("  ", " "), text);
    }

    #[test]
    fn sentence_chunker_hard_splits_long_text() {
        let mut c = SentenceChunker::new(8, 30);
        let long = "eins zwei drei vier fuenf sechs sieben acht neun zehn elf zwoelf";
        let out = c.push(long);
        assert!(!out.is_empty());
        assert!(out.iter().all(|s| s.chars().count() <= 31));
        let rest = c.flush().unwrap_or_default();
        assert!(rest.chars().count() <= 31);
    }

    #[test]
    fn voice_state_serialization_matches_ui() {
        for (state, expected) in [
            (VoiceState::Idle, "idle"),
            (VoiceState::Listening, "listening"),
            (VoiceState::Thinking, "thinking"),
            (VoiceState::Speaking, "speaking"),
            (VoiceState::FollowUp, "follow_up"),
            (VoiceState::Interrupted, "interrupted"),
            (VoiceState::Muted, "muted"),
            (VoiceState::Offline, "offline"),
            (VoiceState::Gaming, "gaming"),
        ] {
            assert_eq!(serde_json::to_value(state).unwrap(), expected);
        }
    }
}


#[cfg(test)]
mod hf01_playback_ordering_tests {
    use super::PlaybackEventState;

    fn armed(turn: &str) -> PlaybackEventState {
        let mut st = PlaybackEventState::default();
        st.begin_turn(turn);
        assert!(st.arm(turn));
        st
    }

    #[test]
    fn hf01_started_before_ended_emits_in_order() {
        let mut st = armed("t1");
        assert_eq!(st.on_started("t1"), (true, false));
        assert!(st.on_terminal("t1", "ended"));
        assert_eq!(st.on_started("t1"), (false, false));
        assert!(!st.on_terminal("t1", "ended"));
    }

    #[test]
    fn hf01_ended_before_started_processed_is_deferred_and_flushed_once() {
        let mut st = armed("t1");
        assert!(!st.on_terminal("t1", "ended"));
        assert_eq!(st.on_started("t1"), (true, true));
        assert!(!st.on_terminal("t1", "ended"));
        assert_eq!(st.on_started("t1"), (false, false));
        assert!(st.terminal);
    }

    #[test]
    fn hf01_cancel_before_started_claims_terminal_and_ignores_late_started() {
        let mut st = armed("t1");
        assert!(st.on_terminal("t1", "cancelled"));
        assert_eq!(st.on_started("t1"), (false, false));
        assert!(!st.on_terminal("t1", "ended"));
        assert!(!st.on_terminal("t1", "error"));
        assert!(st.terminal);
        assert!(!st.started);
    }

    #[test]
    fn hf01_error_before_started_claims_terminal_and_ignores_late_started() {
        let mut st = armed("t1");
        assert!(st.on_terminal("t1", "error"));
        assert_eq!(st.on_started("t1"), (false, false));
        assert!(!st.on_terminal("t1", "ended"));
        assert!(!st.on_terminal("t1", "cancelled"));
        assert!(st.terminal);
        assert!(!st.started);
    }

    #[test]
    fn hf01_late_started_after_ended_does_not_reactivate() {
        let mut st = armed("t1");
        assert_eq!(st.on_started("t1"), (true, false));
        assert!(st.on_terminal("t1", "ended"));
        assert_eq!(st.on_started("t1"), (false, false));
        assert!(!st.on_terminal("t1", "error"));
        assert!(!st.on_terminal("t1", "cancelled"));
        assert!(st.terminal);
    }

    #[test]
    fn hf01_old_events_after_turn_switch_are_ignored() {
        let mut st = armed("t1");
        assert!(!st.on_terminal("t1", "ended"));
        // New turn resets every field, including a pending ended of t1.
        st.begin_turn("t2");
        assert!(!st.on_terminal("t1", "ended"));
        assert_eq!(st.on_started("t1"), (false, false));
        assert!(st.on_terminal("t1", "error") == false);
        assert!(!st.on_terminal("t1", "cancelled"));
        assert!(st.arm("t2"));
        assert_eq!(st.on_started("t2"), (true, false));
        assert!(st.on_terminal("t2", "ended"));
        assert!(!st.on_terminal("t1", "ended"));
        assert_eq!(st.on_started("t1"), (false, false));
    }

    #[test]
    fn hf01_concurrent_terminal_events_first_claims_slot() {
        // started -> cancel vs ended: first terminal wins.
        let mut st = armed("t1");
        assert_eq!(st.on_started("t1"), (true, false));
        assert!(st.on_terminal("t1", "cancelled"));
        assert!(!st.on_terminal("t1", "ended"));
        assert!(!st.on_terminal("t1", "error"));

        // ended pending, then error arrives before Started: error wins and
        // the deferred ended is discarded, late Started is ignored.
        let mut st = armed("t2");
        assert!(!st.on_terminal("t2", "ended"));
        assert!(st.on_terminal("t2", "error"));
        assert_eq!(st.on_started("t2"), (false, false));
        assert!(!st.on_terminal("t2", "ended"));
    }

    #[test]
    fn hf01_exactly_once_publication_flags() {
        let mut st = armed("t1");
        let mut started = 0;
        let mut terminal = 0;
        let (s, e) = st.on_started("t1");
        if s { started += 1; }
        if e { terminal += 1; }
        for _ in 0..5 {
            let (s, e) = st.on_started("t1");
            if s { started += 1; }
            if e { terminal += 1; }
            if st.on_terminal("t1", "ended") { terminal += 1; }
            if st.on_terminal("t1", "error") { terminal += 1; }
            if st.on_terminal("t1", "cancelled") { terminal += 1; }
        }
        assert_eq!(started, 1);
        assert_eq!(terminal, 1);
    }
}
