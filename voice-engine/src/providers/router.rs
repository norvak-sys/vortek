//! V05B TTS router: selects voice profile + engine per performance profile,
//! streams Pocket TTS 6L audio frames from a persistent CPU worker, enforces
//! the VRAM guard for the optional GPU engine, falls back to Piper, and
//! publishes routing diagnostics for the status API.

use crate::audio::read_wav_mono_f32;
use crate::config::EngineConfig;
use crate::diag;
use crate::error::{VoiceError, VoiceResult};
use crate::performance::{self, PerformanceProfile};
use crate::providers::audiocpp::{decode_pcm16_hex, AudioCppWorker, AudioCppWorkerOptions};
use crate::providers::kokoro_worker::{KokoroWorker, KokoroWorkerOptions};
use crate::providers::pocket_worker::{PocketEvent, PocketWorker, PocketWorkerOptions};
use crate::providers::qwen_worker::{QwenWorker, QwenWorkerOptions};
use crate::providers::worker::{temp_file, LocalWorker};
use crate::providers::{
    ProviderInfo, TtsAudio, TtsProvider, TtsRequest, TtsRuntime, TtsStreamItem,
};
use crate::voice_profiles::{self, ResolvedVoice};
use async_trait::async_trait;
use serde_json::{json, Value};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::{mpsc, Mutex as AsyncMutex};
use tokio_util::sync::CancellationToken;

struct RouterState {
    runtime: TtsRuntime,
    performance_profile: PerformanceProfile,
    plan: performance::PerformancePlan,
    resolved: ResolvedVoice,
    last_engine: Option<String>,
    last_fallback: bool,
    last_fallback_reason: Option<String>,
    last_vram_note: Option<String>,
    qwen_loaded: bool,
    qwen_last_error: Option<String>,
    pocket_loaded: bool,
    pocket_last_error: Option<String>,
    pocket_voice: Option<String>,
    kokoro_loaded: bool,
    kokoro_last_error: Option<String>,
    audiocpp_loaded: bool,
    audiocpp_last_error: Option<String>,
    audiocpp_actual_provider: Option<ProviderInfo>,
    audiocpp_actual_model_id: Option<String>,
    audiocpp_fallback_used: bool,
    audiocpp_fallback_reason: Option<String>,
    profile_switches: u64,
}

pub struct TtsRouter {
    worker: Arc<LocalWorker>,
    cfg: EngineConfig,
    state: RwLock<RouterState>,
    qwen: AsyncMutex<Option<Arc<QwenWorker>>>,
    pocket: AsyncMutex<Option<Arc<PocketWorker>>>,
    kokoro: AsyncMutex<Option<Arc<KokoroWorker>>>,
    audiocpp: AsyncMutex<Option<Arc<AudioCppWorker>>>,
    /// Serializes preview requests so temporary profile switches never race live synthesis.
    preview_lock: AsyncMutex<()>,
    /// Resource lifecycle of the TTS models: every synthesis holds it shared, the
    /// residency unload needs it exclusively and never queues for it.
    gpu_gate: tokio::sync::RwLock<()>,
}

fn initial_runtime(cfg: &EngineConfig) -> TtsRuntime {
    TtsRuntime {
        engine: cfg.tts.engine.clone(),
        voice_profile: cfg.tts.voice_profile.clone(),
        performance_profile: cfg.performance.profile.clone(),
        speed: cfg.tts.speed,
        voice_speeds: cfg.tts.voice_speeds.clone(),
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn build_state(cfg: &EngineConfig, runtime: TtsRuntime) -> RouterState {
    let perf = PerformanceProfile::parse(&runtime.performance_profile).unwrap_or_default();
    let plan = performance::plan(perf, cfg.performance.min_free_vram_mb, cfg.tts.max_chunk_chars);
    let resolved = voice_profiles::resolve_voice(cfg, &runtime.voice_profile, perf, &runtime.engine);
    RouterState {
        runtime: TtsRuntime {
            engine: runtime.engine,
            voice_profile: runtime.voice_profile,
            performance_profile: perf.as_str().to_string(),
            speed: runtime.speed,
            voice_speeds: runtime.voice_speeds,
        },
        performance_profile: perf,
        plan,
        resolved,
        last_engine: None,
        last_fallback: false,
        last_fallback_reason: None,
        last_vram_note: None,
        qwen_loaded: false,
        qwen_last_error: None,
        pocket_loaded: false,
        pocket_last_error: None,
        pocket_voice: None,
        kokoro_loaded: false,
        kokoro_last_error: None,
        audiocpp_loaded: false,
        audiocpp_last_error: None,
        audiocpp_actual_provider: None,
        audiocpp_actual_model_id: None,
        audiocpp_fallback_used: false,
        audiocpp_fallback_reason: None,
        profile_switches: 0,
    }
}

fn audiocpp_display_model(model_id: &str) -> String {
    match model_id {
        "qwen17-base" => "qwen3-tts-1.7b-base-q8_0".to_string(),
        "qwen06-base" => "qwen3-tts-0.6b-base-q8_0".to_string(),
        other => other.to_string(),
    }
}

fn audiocpp_fallback_reason_from_event(value: &Value) -> Option<String> {
    let from_model = value
        .get("fallback_from_model")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty());
    let from_profile = value
        .get("fallback_from_profile")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty());
    if from_model.is_none() && from_profile.is_none() {
        return None;
    }
    let effective_model = value
        .get("model")
        .and_then(|v| v.as_str())
        .or_else(|| value.get("model_id").and_then(|v| v.as_str()))
        .unwrap_or("?");
    let effective_profile = value
        .get("effective_voice_profile")
        .and_then(|v| v.as_str())
        .unwrap_or("?");
    let mut parts: Vec<String> = Vec::new();
    if let Some(p) = from_profile {
        parts.push(format!("Profil {p} -> {effective_profile}"));
    }
    if let Some(m) = from_model {
        parts.push(format!("Modell {m} -> {effective_model}"));
    }
    Some(format!("audio.cpp-Fallback: {}", parts.join(", ")))
}

fn explicit_local_voice(resolved: &ResolvedVoice) -> bool {
    // V06B-HF03: user-selected local voice-library profiles must never be
    // silently swapped for a different model/voice on resource errors.
    voice_profiles::is_known_local_profile(&resolved.requested_profile)
}

impl TtsRouter {
    pub fn new(worker: Arc<LocalWorker>, cfg: &EngineConfig) -> Arc<Self> {
        let runtime = initial_runtime(cfg);
        Arc::new(Self {
            worker,
            cfg: cfg.clone(),
            state: RwLock::new(build_state(cfg, runtime)),
            qwen: AsyncMutex::new(None),
            pocket: AsyncMutex::new(None),
            kokoro: AsyncMutex::new(None),
            audiocpp: AsyncMutex::new(None),
            gpu_gate: tokio::sync::RwLock::new(()),
            preview_lock: AsyncMutex::new(()),
        })
    }

    async fn ensure_audiocpp(&self) -> VoiceResult<Arc<AudioCppWorker>> {
        let mut guard = self.audiocpp.lock().await;
        if let Some(worker) = guard.as_ref() {
            if worker.alive_cached() {
                return Ok(worker.clone());
            }
            *guard = None;
            let mut st = self.state.write().unwrap();
            st.audiocpp_loaded = false;
        }
        let profile = {
            let st = self.state.read().unwrap();
            st.performance_profile.as_str().to_string()
        };
        let opts = AudioCppWorkerOptions {
            python: self.cfg.pocket_python(),
            script: self.cfg.audio_cpp_script(),
            operating_profile: profile,
            repo_root: self.cfg.audio_cpp_repo_root(),
        };
        match AudioCppWorker::spawn(opts).await {
            Ok(worker) => {
                {
                    let mut st = self.state.write().unwrap();
                    st.audiocpp_loaded = true;
                    st.audiocpp_last_error = None;
                }
                diag::info("audiocpp-tts", &format!("audio.cpp-Sidecar bereit ({} ms, Qwen3-TTS Base native streaming)", worker.startup_ms()));
                *guard = Some(worker.clone());
                Ok(worker)
            }
            Err(err) => {
                let mut st = self.state.write().unwrap();
                st.audiocpp_loaded = false;
                st.audiocpp_last_error = Some(err.message.clone());
                Err(err)
            }
        }
    }

    async fn unload_audiocpp(&self) {
        let worker = self.audiocpp.lock().await.take();
        if let Some(worker) = worker {
            worker.shutdown().await;
        }
        if let Ok(mut st) = self.state.write() {
            st.audiocpp_loaded = false;
        }
    }

    fn provider_for(engine: &str, resolved: &ResolvedVoice, pocket_voice: Option<&str>) -> ProviderInfo {
        match engine {
            "kokoro" => ProviderInfo {
                id: "kokoro-tts".to_string(),
                provider: "kokoro-onnx".to_string(),
                model: Some("victoria".to_string()),
                mock: false,
                note: Some(
                    "V05B-HF04 Kokoro Victoria (CPU/ONNX int8, direkte IPA-Segmente, 2 Threads)"
                        .to_string(),
                ),
            },
            "audiocpp" => ProviderInfo {
                id: "audiocpp-tts".to_string(),
                provider: "audio.cpp".to_string(),
                model: Some(
                    match resolved.profile_id.as_str() {
                        id if id.contains("qwen06") || id.contains("0.6") => "qwen3-tts-0.6b-base-q8_0".to_string(),
                        _ => "qwen3-tts-1.7b-base-q8_0".to_string(),
                    },
                ),
                mock: false,
                note: Some("V06B audio.cpp v0.9.8 (Qwen3-TTS Base, natives Codec-Frame-Streaming, eigene Referenz, Apache-2.0)".to_string()),
            },
            "pocket" => ProviderInfo {
                id: "pocket-tts".to_string(),
                provider: "pocket-tts".to_string(),
                model: Some(
                    pocket_voice
                        .map(|v| v.to_string())
                        .unwrap_or_else(|| resolved.model.clone()),
                ),
                mock: false,
                note: Some(
                    "V05B Pocket TTS 6L (CPU, echtes Audio-Frame-Streaming, MIT/CC-BY-4.0)"
                        .to_string(),
                ),
            },
            "canora" => ProviderInfo {
                id: "canora-tts".to_string(),
                provider: "canora-german".to_string(),
                model: Some(
                    resolved
                        .canora_voice
                        .clone()
                        .unwrap_or_else(|| "canora".to_string()),
                ),
                mock: false,
                note: Some("V04 Canora German (Apache-2.0, ONNX int8, CPU)".to_string()),
            },
            "qwen3" => ProviderInfo {
                id: "qwen3-tts".to_string(),
                provider: "qwen3-tts".to_string(),
                model: Some(
                    resolved
                        .qwen_speaker
                        .clone()
                        .unwrap_or_else(|| "CustomVoice".to_string()),
                ),
                mock: false,
                note: Some("V04 Qwen3-TTS 0.6B (Apache-2.0, GPU, VRAM-Schutz)".to_string()),
            },
            _ => ProviderInfo {
                id: "piper-tts".to_string(),
                provider: "piper-tts".to_string(),
                model: Some(resolved.model.clone()),
                mock: false,
                note: Some(format!(
                    "V04 Piper-Stimme {} (GPL-3.0-or-later Sidecar, nicht gelinkt)",
                    resolved.profile_id
                )),
            },
        }
    }

    fn apply_audiocpp_event_identity(&self, provider: &mut ProviderInfo, value: &Value, clear_error: bool) {
        let model_id = value
            .get("model_id")
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty())
            .map(str::to_string);
        if let Some(model) = value
            .get("model")
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty())
        {
            provider.model = Some(model.to_string());
        } else if let Some(id) = model_id.as_deref() {
            provider.model = Some(audiocpp_display_model(id));
        }
        let fallback_reason = audiocpp_fallback_reason_from_event(value);
        let fallback_flag = value
            .get("fallback_used")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
            || fallback_reason.is_some();
        if let Ok(mut st) = self.state.write() {
            st.audiocpp_actual_provider = Some(provider.clone());
            st.audiocpp_actual_model_id = model_id.or_else(|| provider.model.clone());
            st.audiocpp_fallback_used = fallback_flag;
            st.audiocpp_fallback_reason = if fallback_flag {
                fallback_reason.or_else(|| Some("audio.cpp meldet deklarierten Fallback".to_string()))
            } else {
                None
            };
            if clear_error {
                st.audiocpp_last_error = None;
            }
        }
    }

    fn current_pocket_voice(&self, resolved: &ResolvedVoice) -> String {
        voice_profiles::pocket_voice_for_profile(&resolved.profile_id)
            .map(|s| s.to_string())
            .unwrap_or_else(|| self.cfg.tts.pocket_voice.clone())
    }

    fn current_kokoro_voice(&self) -> String {
        if self.cfg.tts.kokoro_voice.trim().is_empty() {
            crate::pronunciation::KOKORO_DEFAULT_VOICE.to_string()
        } else {
            self.cfg.tts.kokoro_voice.trim().to_string()
        }
    }

    async fn ensure_kokoro(&self) -> VoiceResult<Arc<KokoroWorker>> {
        let mut guard = self.kokoro.lock().await;
        if let Some(worker) = guard.as_ref() {
            if worker.alive_cached() {
                return Ok(worker.clone());
            }
            *guard = None;
            let err = VoiceError::retryable(
                "kokoro_worker_exited",
                "Kokoro-TTS-Worker wurde beendet -> Fallback",
            );
            let mut st = self.state.write().unwrap();
            st.kokoro_loaded = false;
            st.kokoro_last_error = Some(err.message.clone());
            return Err(err);
        }
        let opts = KokoroWorkerOptions {
            python: std::path::PathBuf::from(self.cfg.kokoro_python()),
            script: self.cfg.kokoro_script(),
            model_dir: self.cfg.kokoro_model_dir(),
            threads: self.cfg.tts.kokoro_threads,
        };
        match KokoroWorker::spawn(opts).await {
            Ok(worker) => {
                // Warm the CPU model now so the first sentence has no model
                // load latency (CPU only, no GPU model).
                if let Err(err) = worker.load().await {
                    diag::error("kokoro-tts", &format!("Kokoro-Modell laden fehlgeschlagen: {}", err.message));
                    worker.shutdown().await;
                    let mut st = self.state.write().unwrap();
                    st.kokoro_loaded = false;
                    st.kokoro_last_error = Some(err.message.clone());
                    return Err(err);
                }
                *guard = Some(worker.clone());
                let mut st = self.state.write().unwrap();
                st.kokoro_loaded = true;
                st.kokoro_last_error = None;
                diag::info(
                    "kokoro-tts",
                    &format!(
                        "Kokoro-TTS-Worker bereit (Stimme {}, {} ms Start, CPU/2 Threads)",
                        self.current_kokoro_voice(),
                        worker.startup_ms()
                    ),
                );
                Ok(worker)
            }
            Err(err) => {
                let mut st = self.state.write().unwrap();
                st.kokoro_loaded = false;
                st.kokoro_last_error = Some(err.message.clone());
                Err(err)
            }
        }
    }

    async fn unload_kokoro(&self) {
        let worker = self.kokoro.lock().await.take();
        if let Some(worker) = worker {
            worker.shutdown().await;
        }
        let mut st = self.state.write().unwrap();
        st.kokoro_loaded = false;
    }

    async fn unload_qwen(&self) {
        let worker = self.qwen.lock().await.take();
        if let Some(worker) = worker {
            worker.shutdown().await;
        }
        self.state.write().unwrap().qwen_loaded = false;
    }

    async fn ensure_pocket(&self, voice: &str) -> VoiceResult<Arc<PocketWorker>> {
        let mut guard = self.pocket.lock().await;
        if let Some(worker) = guard.as_ref() {
            if worker.is_alive().await {
                return Ok(worker.clone());
            }
            // The worker died: drop the dead handle and let THIS request use
            // the safe Piper fallback. The next request respawns Pocket.
            *guard = None;
            let err = VoiceError::retryable(
                "pocket_worker_exited",
                "Pocket-TTS-Worker wurde beendet -> Piper-Fallback",
            );
            diag::warn(
                "pocket-tts",
                "Pocket-TTS-Worker beendet – Piper-Fallback, Neustart beim naechsten Bedarf",
            );
            {
                let mut st = self.state.write().unwrap();
                st.pocket_loaded = false;
                st.pocket_last_error = Some(err.message.clone());
            }
            return Err(err);
        }
        let opts = PocketWorkerOptions {
            python: self.cfg.pocket_python(),
            script: self.cfg.pocket_script(),
            protocol: self.cfg.tts.pocket_protocol.clone(),
            voice: voice.to_string(),
            language: "german".to_string(),
            prewarm: true,
        };
        match PocketWorker::spawn(opts).await {
            Ok(worker) => {
                *guard = Some(worker.clone());
                {
                    let mut st = self.state.write().unwrap();
                    st.pocket_loaded = true;
                    st.pocket_voice = Some(voice.to_string());
                    st.pocket_last_error = None;
                }
                diag::info("pocket-tts", &format!("Pocket-TTS-Worker bereit (Stimme {voice})"));
                Ok(worker)
            }
            Err(err) => {
                diag::error("pocket-tts", &format!("Pocket-TTS-Worker Start fehlgeschlagen: {}", err.message));
                let mut st = self.state.write().unwrap();
                st.pocket_loaded = false;
                st.pocket_last_error = Some(err.message.clone());
                Err(err)
            }
        }
    }

    async fn unload_pocket(&self) {
        let worker = self.pocket.lock().await.take();
        if let Some(worker) = worker {
            worker.shutdown().await;
        }
        let mut st = self.state.write().unwrap();
        st.pocket_loaded = false;
    }

    fn set_last_result(
        &self,
        engine: &str,
        fallback: bool,
        reason: Option<String>,
        vram_note: Option<String>,
        qwen_used: bool,
    ) {
        if let Ok(mut st) = self.state.write() {
            st.last_engine = Some(engine.to_string());
            st.last_fallback = fallback;
            st.last_fallback_reason = reason;
            if vram_note.is_some() {
                st.last_vram_note = vram_note;
            }
            if qwen_used {
                st.qwen_loaded = true;
            }
        }
    }

    async fn synthesize_with_worker(
        &self,
        req: &TtsRequest,
        engine: &str,
        resolved: &ResolvedVoice,
    ) -> VoiceResult<TtsAudio> {
        if resolved.engine != engine {
            return Err(VoiceError::provider(
                "tts_router",
                format!(
                    "Profil {} gehoert zu Engine {}, nicht zu {}",
                    resolved.profile_id, resolved.engine, engine
                ),
            ));
        }
        let t0 = Instant::now();
        let out_path = temp_file("tts-v04", "wav");
        let mut params = json!({
            "text": req.text,
            "out": out_path.to_string_lossy(),
            "speed": req.speed,
            "engine": engine,
            "voice_profile": resolved.profile_id,
            "style": req.style,
        });
        match engine {
            "canora" => {
                params["model_path"] = json!(resolved.model_path);
                params["voice"] = json!(resolved
                    .canora_voice
                    .clone()
                    .unwrap_or_else(|| "jonas".to_string()));
            }
            _ => {
                params["model_path"] = json!(resolved.model_path);
                let speaker = if resolved.piper_speaker_id.is_some() {
                    voice_profiles::piper_emotion_speaker(&req.style).or(resolved.piper_speaker_id)
                } else {
                    None
                };
                if let Some(sid) = speaker {
                    params["speaker_id"] = json!(sid);
                }
            }
        }
        let data = match self.worker.request("synthesize", params).await {
            Ok(d) => d,
            Err(e) => {
                let _ = std::fs::remove_file(&out_path);
                return Err(e);
            }
        };
        let wav = read_wav_mono_f32(&out_path);
        let _ = std::fs::remove_file(&out_path);
        let (samples, sr) = wav?;
        let duration_ms = data
            .get("duration_ms")
            .and_then(|v| v.as_f64())
            .unwrap_or(samples.len() as f64 * 1000.0 / sr.max(1) as f64);
        let provider = Self::provider_for(engine, resolved, None);
        Ok(TtsAudio {
            samples,
            sample_rate: sr,
            provider,
            latency_ms: t0.elapsed().as_secs_f64() * 1000.0,
            duration_ms,
        })
    }

    async fn synthesize_qwen(&self, req: &TtsRequest, resolved: &ResolvedVoice) -> VoiceResult<TtsAudio> {
        let t0 = Instant::now();
        let worker = {
            let mut guard = self.qwen.lock().await;
            if guard.is_none() {
                let opts = QwenWorkerOptions {
                    python: self.cfg.qwen_python_path(),
                    script: self.cfg.qwen_worker_script(),
                    model_dir: self.cfg.qwen_model_dir(),
                    vram_fraction: self.cfg.performance.vram_fraction,
                    idle_unload_ms: self.state.read().unwrap().plan.qwen_idle_unload_ms,
                    allow_cpu: false,
                };
                match QwenWorker::spawn(opts).await {
                    Ok(w) => *guard = Some(w),
                    Err(e) => {
                        self.state.write().unwrap().qwen_last_error = Some(e.message.clone());
                        return Err(e);
                    }
                }
            }
            guard.as_ref().unwrap().clone()
        };
        let out_path = temp_file("qwen-tts", "wav");
        let speaker = resolved.qwen_speaker.clone().unwrap_or_else(|| "Ryan".to_string());
        let instruct = voice_profiles::qwen_instruction(&req.style);
        let data = match worker
            .request(
                "synthesize",
                json!({
                    "text": req.text,
                    "out": out_path.to_string_lossy(),
                    "speaker": speaker,
                    "language": "German",
                    "instruct": instruct,
                    "style": req.style,
                }),
            )
            .await
        {
            Ok(d) => d,
            Err(e) => {
                let _ = std::fs::remove_file(&out_path);
                self.state.write().unwrap().qwen_last_error = Some(e.message.clone());
                return Err(e);
            }
        };
        let wav = read_wav_mono_f32(&out_path);
        let _ = std::fs::remove_file(&out_path);
        let (samples, sr) = wav?;
        let duration_ms = data
            .get("duration_ms")
            .and_then(|v| v.as_f64())
            .unwrap_or(samples.len() as f64 * 1000.0 / sr.max(1) as f64);
        Ok(TtsAudio {
            samples,
            sample_rate: sr,
            provider: Self::provider_for("qwen3", resolved, None),
            latency_ms: t0.elapsed().as_secs_f64() * 1000.0,
            duration_ms,
        })
    }

    fn fallback_resolved(&self, for_engine: &str) -> Option<ResolvedVoice> {
        let st = self.state.read().unwrap();
        let requested = st.resolved.requested_profile.clone();
        let perf = st.performance_profile;
        let chain: &[&str] = match for_engine {
            "kokoro" => &["kokoro_victoria"],
            "pocket" => &["pocket_juergen"],
            "qwen3" => &["qwen_ryan", "qwen_aiden"],
            "canora" => &["jonas", "lena"],
            "piper" => &["thorsten", "kerstin"],
            _ => &[],
        };
        for id in chain {
            if let Some(profile) = voice_profiles::profile_by_id(id) {
                if !self.plan_allows(perf, profile.engine) {
                    continue;
                }
                if voice_profiles::profile_available(&self.cfg, profile) {
                    let model_path = match profile.engine {
                        voice_profiles::TtsEngineKind::Kokoro => {
                            self.cfg.kokoro_model_dir().to_string_lossy().to_string()
                        }
                        voice_profiles::TtsEngineKind::Pocket => String::new(),
                        voice_profiles::TtsEngineKind::Canora => {
                            self.cfg.canora_dir().to_string_lossy().to_string()
                        }
                        _ => voice_profiles::piper_model_path(&self.cfg, profile)
                            .map(|p| p.to_string_lossy().to_string())
                            .unwrap_or_default(),
                    };
                    let mut resolved = ResolvedVoice {
                        requested_profile: requested.clone(),
                        profile_id: profile.id.to_string(),
                        label: profile.label.to_string(),
                        engine: profile.engine.as_str().to_string(),
                        model: self
                            .cfg
                            .v04_models_dir()
                            .join(profile.model_rel)
                            .file_name()
                            .map(|n| n.to_string_lossy().to_string())
                            .unwrap_or_else(|| profile.model_rel.to_string()),
                        model_path,
                        canora_voice: profile.canora_voice.map(|s| s.to_string()),
                        piper_speaker_id: profile.speaker_id,
                        qwen_speaker: profile.qwen_speaker.map(|s| s.to_string()),
                        license: profile.license.to_string(),
                        fallback_used: true,
                        fallback_reason: Some(format!("Fallback von {for_engine} -> {}", profile.id)),
                    };
                    resolved.requested_profile = requested.clone();
                    return Some(resolved);
                }
            }
        }
        if for_engine == "piper" {
            let legacy = voice_profiles::profile_by_id("thorsten").unwrap_or(&voice_profiles::PROFILES[0]);
            if let Some(found) = voice_profiles::piper_model_path(&self.cfg, legacy) {
                return Some(ResolvedVoice {
                    requested_profile: requested,
                    profile_id: "thorsten_v01".to_string(),
                    label: "Piper Legacy (V01)".to_string(),
                    engine: "piper".to_string(),
                    model: found
                        .file_name()
                        .map(|n| n.to_string_lossy().to_string())
                        .unwrap_or_else(|| "de_DE-thorsten-medium".to_string()),
                    model_path: found.to_string_lossy().to_string(),
                    canora_voice: None,
                    piper_speaker_id: None,
                    qwen_speaker: None,
                    license: "Piper Legacy (V01)".to_string(),
                    fallback_used: true,
                    fallback_reason: Some(format!("Fallback von {for_engine} -> Piper Legacy")),
                });
            }
        }
        None
    }

    fn plan_allows(&self, perf: PerformanceProfile, engine: voice_profiles::TtsEngineKind) -> bool {
        match perf {
            PerformanceProfile::Quality => true,
            PerformanceProfile::Balanced => matches!(
                engine,
                voice_profiles::TtsEngineKind::Kokoro
                    | voice_profiles::TtsEngineKind::Pocket
                    | voice_profiles::TtsEngineKind::Canora
                    | voice_profiles::TtsEngineKind::Piper
                    | voice_profiles::TtsEngineKind::AudioCpp
            ),
            PerformanceProfile::Gaming | PerformanceProfile::Eco => {
                matches!(engine, voice_profiles::TtsEngineKind::Piper | voice_profiles::TtsEngineKind::Pocket)
            }
        }
    }

    async fn synthesize_kokoro(
        &self,
        req: &TtsRequest,
        resolved: &ResolvedVoice,
    ) -> VoiceResult<TtsAudio> {
        let t0 = Instant::now();
        let worker = self.ensure_kokoro().await?;
        let out_path = temp_file("kokoro-tts", "wav");
        let voice = self.current_kokoro_voice();
        let segments: Vec<Value> = req
            .segments
            .iter()
            .map(|s| {
                let mut obj = serde_json::Map::new();
                obj.insert("type".to_string(), json!(s.kind));
                obj.insert("value".to_string(), json!(s.value));
                if let Some(t) = &s.text {
                    obj.insert("text".to_string(), json!(t));
                }
                Value::Object(obj)
            })
            .collect();
        let data = match worker
            .request(
                "synthesize",
                json!({
                    "out": out_path.to_string_lossy(),
                    "voice": voice,
                    "speed": req.speed,
                    "text": req.text,
                    "segments": segments,
                }),
            )
            .await
        {
            Ok(d) => d,
            Err(e) => {
                let _ = std::fs::remove_file(&out_path);
                self.state.write().unwrap().kokoro_last_error = Some(e.message.clone());
                return Err(e);
            }
        };
        let wav = read_wav_mono_f32(&out_path);
        let _ = std::fs::remove_file(&out_path);
        let (samples, sr) = wav?;
        let duration_ms = data
            .get("duration_ms")
            .and_then(|v| v.as_f64())
            .unwrap_or(samples.len() as f64 * 1000.0 / sr.max(1) as f64);
        { let mut st = self.state.write().unwrap(); st.kokoro_loaded = true; st.kokoro_last_error = None; }
        let provider = Self::provider_for("kokoro", resolved, None);
        Ok(TtsAudio {
            samples,
            sample_rate: sr,
            provider,
            latency_ms: t0.elapsed().as_secs_f64() * 1000.0,
            duration_ms,
        })
    }

    async fn synthesize_pocket_full(
        &self,
        req: &TtsRequest,
        resolved: &ResolvedVoice,
    ) -> VoiceResult<TtsAudio> {
        let t0 = Instant::now();
        let voice = self.current_pocket_voice(resolved);
        let worker = self.ensure_pocket(&voice).await?;
        let mut stream = worker.synthesize_stream(&req.text, &voice, req.speed).await?;
        let mut samples: Vec<f32> = Vec::new();
        let mut sample_rate = 24000u32;
        let mut provider = Self::provider_for("pocket", resolved, Some(&voice));
        let mut duration_ms = 0.0f64;
        loop {
            match stream.rx.recv().await {
                Some(PocketEvent::Start { sample_rate: sr, voice: v, .. }) => {
                    sample_rate = sr;
                    provider.model = Some(v);
                }
                Some(PocketEvent::Audio { samples: chunk, .. }) => samples.extend_from_slice(&chunk),
                Some(PocketEvent::Done { duration_ms: d, cancelled, .. }) => {
                    stream.mark_completed();
                    if cancelled {
                        return Err(VoiceError::cancelled());
                    }
                    if d > 0.0 {
                        duration_ms = d;
                    }
                    break;
                }
                Some(PocketEvent::Error { code, message, .. }) => {
                    self.state.write().unwrap().pocket_last_error =
                        Some(format!("{code}: {message}"));
                    return Err(VoiceError::provider("pocket_tts", format!("{code}: {message}")));
                }
                None => {
                    return Err(VoiceError::retryable(
                        "pocket_worker_exited",
                        "Pocket-TTS-Worker beendete sich",
                    ));
                }
                _ => {}
            }
        }
        if duration_ms <= 0.0 {
            duration_ms = samples.len() as f64 * 1000.0 / sample_rate.max(1) as f64;
        }
        self.set_last_result("pocket", false, None, None, false);
        Ok(TtsAudio {
            samples,
            sample_rate,
            provider,
            latency_ms: t0.elapsed().as_secs_f64() * 1000.0,
            duration_ms,
        })
    }

    async fn synthesize_audiocpp_stream(
        &self,
        req: &TtsRequest,
        resolved: &ResolvedVoice,
        tx: &mpsc::Sender<TtsStreamItem>,
        cancel: &CancellationToken,
    ) -> PocketStreamResult {
        let t0 = Instant::now();
        let worker = match self.ensure_audiocpp().await {
            Ok(w) => w,
            Err(err) => return PocketStreamResult::FailedBeforeAudio(err),
        };
        let mut provider = Self::provider_for("audiocpp", resolved, None);
        let voice_id = resolved.profile_id.clone();
        let (req_id, mut rx) = match worker.start_synthesize(&req.text, &voice_id, req.speed).await {
            Ok(v) => v,
            Err(err) => return PocketStreamResult::FailedBeforeAudio(err),
        };
        let mut chunks = 0u32;
        let mut first_audio_at: Option<Instant> = None;
        let mut started = false;
        let mut duration_ms = 0.0f64;
        loop {
            let ev = tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    worker.cancel(req_id).await;
                    // Drain briefly until the sidecar confirms cancellation so pending audio is discarded.
                    let deadline = tokio::time::sleep(Duration::from_millis(400));
                    tokio::pin!(deadline);
                    loop {
                        tokio::select! {
                            _ = &mut deadline => {
                                worker.finish(req_id).await;
                                return PocketStreamResult::Cancelled;
                            }
                            item = rx.recv() => match item {
                                Some(v) if matches!(v.get("type").and_then(|x| x.as_str()), Some("cancelled") | Some("done") | Some("error")) => {
                                    worker.finish(req_id).await;
                                    let _ = tx.send(TtsStreamItem::Done {
                                        provider: provider.clone(),
                                        first_frame_ms: first_audio_at.map(|t| t.duration_since(t0).as_secs_f64() * 1000.0).unwrap_or(0.0),
                                        total_ms: t0.elapsed().as_secs_f64() * 1000.0,
                                        duration_ms,
                                        chunks,
                                        cancelled: true,
                                    }).await;
                                    return PocketStreamResult::Cancelled;
                                }
                                Some(_) => continue,
                                None => {
                                    worker.finish(req_id).await;
                                    return PocketStreamResult::Cancelled;
                                }
                            }
                        }
                    }
                }
                _ = tokio::time::sleep(Duration::from_secs(45)) => {
                    worker.cancel(req_id).await;
                    worker.finish(req_id).await;
                    let err = VoiceError::retryable("tts_timeout", "audio.cpp-TTS antwortet nicht (Timeout)");
                    self.state.write().unwrap().audiocpp_last_error = Some(err.message.clone());
                    if chunks == 0 {
                        return PocketStreamResult::FailedBeforeAudio(err);
                    }
                    let _ = tx.send(TtsStreamItem::Error { code: err.code.clone(), message: err.message.clone() }).await;
                    return PocketStreamResult::FailedAfterAudio(err);
                }
                item = rx.recv() => item,
            };
            let Some(value) = ev else {
                worker.finish(req_id).await;
                let err = VoiceError::retryable("audiocpp_worker_exited", "audio.cpp-Sidecar lieferte keine Daten mehr");
                if chunks == 0 {
                    return PocketStreamResult::FailedBeforeAudio(err);
                }
                return PocketStreamResult::FailedAfterAudio(err);
            };
            let typ = value.get("type").and_then(|v| v.as_str()).unwrap_or("");
            match typ {
                "start" => {
                    let sample_rate = value.get("sample_rate").and_then(|v| v.as_u64()).unwrap_or(24000) as u32;
                    self.apply_audiocpp_event_identity(&mut provider, &value, true);
                    started = true;
                    if tx.send(TtsStreamItem::Start { sample_rate, provider: provider.clone(), voice: Some(voice_id.clone()) }).await.is_err() {
                        worker.cancel(req_id).await;
                        worker.finish(req_id).await;
                        return PocketStreamResult::Cancelled;
                    }
                }
                "audio" => {
                    let sample_rate = value.get("sample_rate").and_then(|v| v.as_u64()).unwrap_or(24000) as u32;
                    let hex = value.get("pcm_hex").and_then(|v| v.as_str()).unwrap_or("");
                    let samples = match decode_pcm16_hex(hex) {
                        Ok(s) => s,
                        Err(err) => {
                            worker.finish(req_id).await;
                            return if chunks == 0 { PocketStreamResult::FailedBeforeAudio(err) } else { PocketStreamResult::FailedAfterAudio(err) };
                        }
                    };
                    if samples.is_empty() {
                        continue;
                    }
                    if first_audio_at.is_none() {
                        first_audio_at = Some(Instant::now());
                    }
                    if !started {
                        started = true;
                        let _ = tx.send(TtsStreamItem::Start { sample_rate, provider: provider.clone(), voice: Some(voice_id.clone()) }).await;
                    }
                    chunks += 1;
                    duration_ms += samples.len() as f64 * 1000.0 / sample_rate.max(1) as f64;
                    if tx.send(TtsStreamItem::Audio { samples }).await.is_err() {
                        worker.cancel(req_id).await;
                        worker.finish(req_id).await;
                        return PocketStreamResult::Cancelled;
                    }
                }
                "done" => {
                    worker.finish(req_id).await;
                    self.apply_audiocpp_event_identity(&mut provider, &value, false);
                    let total_ms = value.get("total_ms").and_then(|v| v.as_f64()).unwrap_or_else(|| t0.elapsed().as_secs_f64() * 1000.0);
                    let dur = value.get("duration_ms").and_then(|v| v.as_f64()).unwrap_or(duration_ms);
                    let first_ms = value.get("first_audio_ms").and_then(|v| v.as_f64()).unwrap_or_else(|| first_audio_at.map(|t| t.duration_since(t0).as_secs_f64() * 1000.0).unwrap_or(total_ms));
                    let _ = tx.send(TtsStreamItem::Done {
                        provider: provider.clone(), first_frame_ms: first_ms, total_ms, duration_ms: dur,
                        chunks: value.get("chunks").and_then(|v| v.as_u64()).unwrap_or(chunks as u64) as u32,
                        cancelled: false,
                    }).await;
                    return PocketStreamResult::Completed;
                }
                "cancelled" => {
                    worker.finish(req_id).await;
                    let _ = tx.send(TtsStreamItem::Done {
                        provider: provider.clone(),
                        first_frame_ms: first_audio_at.map(|t| t.duration_since(t0).as_secs_f64() * 1000.0).unwrap_or(0.0),
                        total_ms: t0.elapsed().as_secs_f64() * 1000.0, duration_ms, chunks, cancelled: true,
                    }).await;
                    return PocketStreamResult::Cancelled;
                }
                "error" => {
                    worker.finish(req_id).await;
                    let code = value.get("code").and_then(|v| v.as_str()).unwrap_or("audiocpp_error").to_string();
                    let message = value.get("message").and_then(|v| v.as_str()).unwrap_or("audio.cpp TTS-Fehler").to_string();
                    eprintln!("[ferrum-voice] audio.cpp-TTS-Fehler ({}): {}", code, message);
                    self.state.write().unwrap().audiocpp_last_error = Some(message.clone());
                    let err = VoiceError::provider(&code, message);
                    if chunks == 0 {
                        return PocketStreamResult::FailedBeforeAudio(err);
                    }
                    let _ = tx.send(TtsStreamItem::Error { code: err.code.clone(), message: err.message.clone() }).await;
                    return PocketStreamResult::FailedAfterAudio(err);
                }
                _ => {}
            }
        }
    }

    async fn synthesize_audiocpp_full(&self, req: &TtsRequest, resolved: &ResolvedVoice) -> VoiceResult<TtsAudio> {
        let t0 = Instant::now();
        let (tx, mut rx) = mpsc::channel(1024);
        let cancel = CancellationToken::new();
        let res = self.synthesize_audiocpp_stream(req, resolved, &tx, &cancel).await;
        drop(tx);
        match res {
            PocketStreamResult::Completed | PocketStreamResult::Cancelled => {}
            PocketStreamResult::FailedBeforeAudio(e) | PocketStreamResult::FailedAfterAudio(e) => return Err(e),
        }
        let mut samples: Vec<f32> = Vec::new();
        let mut sample_rate = 24000u32;
        let mut provider = Self::provider_for("audiocpp", resolved, None);
        while let Ok(item) = rx.try_recv() {
            match item {
                TtsStreamItem::Start { sample_rate: sr, provider: p, .. } => { sample_rate = sr; provider = p; }
                TtsStreamItem::Audio { samples: chunk } => samples.extend(chunk),
                TtsStreamItem::Done { provider: p, .. } => { provider = p; }
                TtsStreamItem::Error { code, message } => return Err(VoiceError::provider(&code, message)),
            }
        }
        if samples.is_empty() {
            return Err(VoiceError::provider("audiocpp_worker", "audio.cpp lieferte kein Audio"));
        }
        let duration_ms = samples.len() as f64 * 1000.0 / sample_rate.max(1) as f64;
        Ok(TtsAudio {
            samples, sample_rate, provider,
            latency_ms: t0.elapsed().as_secs_f64() * 1000.0, duration_ms,
        })
    }

    async fn synthesize_pocket_stream(
        &self,
        req: &TtsRequest,
        resolved: &ResolvedVoice,
        tx: &mpsc::Sender<TtsStreamItem>,
        cancel: &CancellationToken,
    ) -> PocketStreamResult {
        let t0 = Instant::now();
        let voice = self.current_pocket_voice(resolved);
        let worker = match self.ensure_pocket(&voice).await {
            Ok(w) => w,
            Err(err) => return PocketStreamResult::FailedBeforeAudio(err),
        };
        let mut stream = match worker.synthesize_stream(&req.text, &voice, req.speed).await {
            Ok(s) => s,
            Err(err) => return PocketStreamResult::FailedBeforeAudio(err),
        };
        let mut provider = Self::provider_for("pocket", resolved, Some(&voice));
        let mut chunks = 0u32;
        let mut first_audio_at: Option<Instant> = None;
        let mut started = false;
        loop {
            let ev = tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    stream.cancel();
                    return PocketStreamResult::Cancelled;
                }
                _ = tokio::time::sleep(Duration::from_secs(20)) => {
                    stream.cancel();
                    let err = VoiceError::retryable(
                        "tts_timeout",
                        "Pocket-TTS-Worker antwortet nicht (Timeout)",
                    );
                    self.state.write().unwrap().pocket_last_error = Some(err.message.clone());
                    if chunks == 0 {
                        return PocketStreamResult::FailedBeforeAudio(err);
                    }
                    let _ = tx
                        .send(TtsStreamItem::Error {
                            code: err.code.clone(),
                            message: err.message.clone(),
                        })
                        .await;
                    return PocketStreamResult::FailedAfterAudio(err);
                }
                ev = stream.rx.recv() => ev,
            };
            match ev {
                Some(PocketEvent::Start { sample_rate, voice: v, .. }) => {
                    provider.model = Some(v);
                    started = true;
                    if tx
                        .send(TtsStreamItem::Start {
                            sample_rate,
                            provider: provider.clone(),
                            voice: Some(voice.clone()),
                        })
                        .await
                        .is_err()
                    {
                        stream.cancel();
                        return PocketStreamResult::Cancelled;
                    }
                }
                Some(PocketEvent::Audio { samples, .. }) => {
                    if first_audio_at.is_none() {
                        first_audio_at = Some(Instant::now());
                    }
                    if !started {
                        started = true;
                        let _ = tx
                            .send(TtsStreamItem::Start {
                                sample_rate: 24000,
                                provider: provider.clone(),
                                voice: Some(voice.clone()),
                            })
                            .await;
                    }
                    chunks += 1;
                    if tx
                        .send(TtsStreamItem::Audio { samples })
                        .await
                        .is_err()
                    {
                        stream.cancel();
                        return PocketStreamResult::Cancelled;
                    }
                }
                Some(PocketEvent::Done {
                    chunks: reported_chunks,
                    duration_ms,
                    cancelled,
                    ..
                }) => {
                    stream.mark_completed();
                    let total_ms = t0.elapsed().as_secs_f64() * 1000.0;
                    let first_frame_ms = first_audio_at
                        .map(|t| t.duration_since(t0).as_secs_f64() * 1000.0)
                        .unwrap_or(total_ms);
                    {
                        let mut st = self.state.write().unwrap();
                        st.pocket_loaded = true;
                        st.pocket_voice = Some(voice.clone());
                        st.pocket_last_error = None;
                    }
                    self.set_last_result("pocket", false, None, None, false);
                    let _ = tx
                        .send(TtsStreamItem::Done {
                            provider,
                            first_frame_ms,
                            total_ms,
                            duration_ms,
                            chunks: chunks.max(reported_chunks),
                            cancelled,
                        })
                        .await;
                    return if cancelled {
                        PocketStreamResult::Cancelled
                    } else {
                        PocketStreamResult::Completed
                    };
                }
                Some(PocketEvent::Error { code, message, .. }) => {
                    let err = VoiceError::provider("pocket_tts", format!("{code}: {message}"));
                    self.state.write().unwrap().pocket_last_error =
                        Some(format!("{code}: {message}"));
                    if chunks == 0 {
                        return PocketStreamResult::FailedBeforeAudio(err);
                    }
                    let _ = tx
                        .send(TtsStreamItem::Error {
                            code: err.code.clone(),
                            message: err.message.clone(),
                        })
                        .await;
                    return PocketStreamResult::FailedAfterAudio(err);
                }
                None => {
                    let err = VoiceError::retryable(
                        "pocket_worker_exited",
                        "Pocket-TTS-Worker beendete sich während der Synthese",
                    );
                    if chunks == 0 {
                        return PocketStreamResult::FailedBeforeAudio(err);
                    }
                    let _ = tx
                        .send(TtsStreamItem::Error {
                            code: err.code.clone(),
                            message: err.message.clone(),
                        })
                        .await;
                    return PocketStreamResult::FailedAfterAudio(err);
                }
                _ => {}
            }
        }
    }

    async fn emit_full_audio_stream(
        &self,
        audio: TtsAudio,
        tx: &mpsc::Sender<TtsStreamItem>,
        cancel: &CancellationToken,
    ) -> VoiceResult<()> {
        if cancel.is_cancelled() {
            return Ok(());
        }
        let provider = audio.provider.clone();
        let _ = tx
            .send(TtsStreamItem::Start {
                sample_rate: audio.sample_rate,
                provider: provider.clone(),
                voice: None,
            })
            .await;
        if tx
            .send(TtsStreamItem::Audio {
                samples: audio.samples,
            })
            .await
            .is_err()
        {
            return Ok(());
        }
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
}

enum PocketStreamResult {
    Completed,
    Cancelled,
    FailedBeforeAudio(VoiceError),
    FailedAfterAudio(VoiceError),
}

#[async_trait]
impl TtsProvider for TtsRouter {
    fn info(&self) -> ProviderInfo {
        let st = self.state.read().unwrap();
        let engine = st
            .last_engine
            .clone()
            .unwrap_or_else(|| st.resolved.engine.clone());
        if engine == "audiocpp" {
            // V06B-HF03: report the model the sidecar actually loaded, not the
            // model implied by the requested profile name.
            if let Some(actual) = st.audiocpp_actual_provider.clone() {
                return actual;
            }
            let mut provider = Self::provider_for("audiocpp", &st.resolved, None);
            if let Some(model_id) = st.audiocpp_actual_model_id.as_deref() {
                provider.model = Some(audiocpp_display_model(model_id));
            }
            return provider;
        }
        let voice = st.pocket_voice.clone();
        Self::provider_for(&engine, &st.resolved, voice.as_deref())
    }

    fn health(&self) -> Value {
        let st = self.state.read().unwrap();
        let worker = self.worker.health_value();
        let worker_ok = worker.get("ok").and_then(|v| v.as_bool()).unwrap_or(true);
        // HF01: detect a dead Pocket worker immediately (do not wait for the
        // next synthesis request to notice the missing process).
        let (pocket_known, pocket_alive) = match self.pocket.try_lock() {
            Ok(guard) => match guard.as_ref() {
                Some(p) => (true, p.alive_cached()),
                None => (false, false),
            },
            Err(_) => (true, true),
        };
        let (kokoro_known, kokoro_alive) = match self.kokoro.try_lock() {
            Ok(guard) => match guard.as_ref() {
                Some(k) => (true, k.alive_cached()),
                None => (false, false),
            },
            Err(_) => (true, true),
        };
        let (audiocpp_known, audiocpp_alive) = match self.audiocpp.try_lock() {
            Ok(guard) => match guard.as_ref() {
                Some(a) => (true, a.alive_cached()),
                None => (false, false),
            },
            Err(_) => (true, true),
        };
        let audiocpp_expected = st.resolved.engine == "audiocpp";
        let audiocpp_fallback_used = st.audiocpp_fallback_used;
        let effective_fallback = st.last_fallback || audiocpp_fallback_used;
        let effective_fallback_reason = st
            .audiocpp_fallback_reason
            .clone()
            .or_else(|| st.last_fallback_reason.clone());
        let audiocpp_actual_model = st
            .audiocpp_actual_provider
            .as_ref()
            .and_then(|p| p.model.clone());
        let audiocpp_ok = if !audiocpp_expected {
            true
        } else {
            audiocpp_known && audiocpp_alive && st.audiocpp_loaded && st.audiocpp_last_error.is_none()
        };
        let kokoro_expected = st.resolved.engine == "kokoro";
        let kokoro_ok = if !kokoro_expected {
            true
        } else {
            kokoro_known && kokoro_alive && st.kokoro_loaded && st.kokoro_last_error.is_none()
        };
        let pocket_expected = st.resolved.engine == "pocket";
        let pocket_ok = if !pocket_expected {
            true
        } else {
            // Expected Pocket TTS is only healthy when the worker exists, is
            // alive, is loaded and has no recorded error (also after fallback).
            pocket_known && pocket_alive && st.pocket_loaded && st.pocket_last_error.is_none()
        };
        let effective_error = if pocket_expected && !pocket_ok {
            Some(if pocket_known && !pocket_alive {
                "Pocket-TTS-Worker wurde beendet".to_string()
            } else if !pocket_known {
                "Pocket-TTS-Worker nicht bereit".to_string()
            } else {
                st.pocket_last_error.clone().unwrap_or_else(|| "Pocket-TTS eingeschraenkt".to_string())
            })
        } else {
            st.pocket_last_error.clone()
        };
        json!({
            "ok": worker_ok && pocket_ok && kokoro_ok && audiocpp_ok,
            "worker": worker,
            "audiocpp": {
                "ok": audiocpp_ok,
                "loaded": st.audiocpp_loaded && audiocpp_alive,
                "alive": audiocpp_alive,
                "expected": audiocpp_expected,
                "model": audiocpp_actual_model,
                "modelId": st.audiocpp_actual_model_id,
                "fallback": audiocpp_fallback_used,
                "fallbackReason": st.audiocpp_fallback_reason,
                "lastError": if audiocpp_expected && !audiocpp_ok {
                    Some(if !audiocpp_known { "audio.cpp-TTS-Sidecar nicht bereit".to_string() } else { st.audiocpp_last_error.clone().unwrap_or_else(|| "audio.cpp-TTS eingeschraenkt".to_string()) })
                } else {
                    st.audiocpp_last_error.clone()
                },
            },
            "engine": st.last_engine,
            "fallback": effective_fallback,
            "fallbackReason": effective_fallback_reason,
            "kokoro": {
                "ok": kokoro_ok,
                "loaded": st.kokoro_loaded && kokoro_alive,
                "alive": kokoro_alive,
                "expected": kokoro_expected,
                "voice": "victoria",
                "lastError": if kokoro_expected && !kokoro_ok {
                    Some(if !kokoro_known { "Kokoro-TTS-Worker nicht bereit".to_string() } else { st.kokoro_last_error.clone().unwrap_or_else(|| "Kokoro-TTS eingeschraenkt".to_string()) })
                } else {
                    st.kokoro_last_error.clone()
                },
            },
            "pocket": {
                "ok": pocket_ok,
                "loaded": st.pocket_loaded && pocket_alive,
                "alive": pocket_alive,
                "expected": pocket_expected,
                "voice": st.pocket_voice,
                "lastError": effective_error,
            }
        })
    }

    fn supports_streaming(&self) -> bool {
        let st = self.state.read().unwrap();
        (st.resolved.engine == "pocket" && st.plan.allowed_engines.iter().any(|e| e == "pocket"))
            || (st.resolved.engine == "audiocpp" && st.plan.allowed_engines.iter().any(|e| e == "audiocpp"))
    }

    fn speech_engine(&self) -> String {
        let st = self.state.read().unwrap();
        match st.resolved.engine.as_str() {
            "kokoro" => "kokoro".to_string(),
            "pocket" => "pocket".to_string(),
            "piper" => "piper".to_string(),
            _ => "general".to_string(),
        }
    }

    fn base_speed(&self) -> Option<f32> {
        let st = self.state.read().unwrap();
        let base = st
            .runtime
            .voice_speeds
            .get(&st.resolved.profile_id)
            .copied()
            .unwrap_or(st.runtime.speed);
        Some(base.clamp(0.5, 2.0))
    }

    async fn synthesize(&self, text: &str, speed: f32) -> VoiceResult<TtsAudio> {
        self.synthesize_request(TtsRequest {
            text: text.to_string(),
            speed,
            style: "neutral".to_string(),
            is_last: true,
            ..TtsRequest::default()
        })
        .await
    }

    async fn synthesize_request(&self, req: TtsRequest) -> VoiceResult<TtsAudio> {
        let _gpu = self.gpu_gate.read().await;
        let (engine, mut resolved, plan, vram_note, downgraded) = {
            let st = self.state.read().unwrap();
            let mut note: Option<String> = None;
            let mut engine = st.resolved.engine.clone();
            let mut downgraded = false;
            if engine == "qwen3" {
                if !plan_allows_public(st.performance_profile, &st.resolved.engine) {
                    note = Some("GPU-Engine im aktuellen Profil nicht erlaubt -> CPU-Fallback".to_string());
                    engine = "canora".to_string();
                    downgraded = true;
                } else if let Some(vram) = performance::query_vram_cached() {
                    if vram.free_mb < st.plan.min_free_vram_mb {
                        note = Some(format!(
                            "VRAM-Schutz: {} MB frei < {} MB reserviert -> CPU-Fallback (E05/Spiel schuetzen)",
                            vram.free_mb, st.plan.min_free_vram_mb
                        ));
                        engine = "canora".to_string();
                        downgraded = true;
                    }
                } else if self.cfg.performance.min_free_vram_mb > 0 {
                    note = Some("VRAM nicht pruefbar (nvidia-smi) -> sicherer CPU-Fallback".to_string());
                    engine = "canora".to_string();
                    downgraded = true;
                }
            }
            (engine, st.resolved.clone(), st.plan.clone(), note, downgraded)
        };

        let mut fallback_reason = vram_note.clone();
        let mut fallback_used = vram_note.is_some();
        let engine = if engine == "qwen3" {
            engine
        } else if plan.allowed_engines.contains(&engine) {
            engine
        } else {
            fallback_reason = Some(format!(
                "{} nicht erlaubt in Profil {} -> CPU-Fallback",
                engine,
                plan.profile.as_str()
            ));
            fallback_used = true;
            "canora".to_string()
        };
        if downgraded {
            if let Some(cpu_resolved) = self.fallback_resolved("canora") {
                resolved = cpu_resolved;
            }
        }

        if engine == "kokoro" {
            match self.synthesize_kokoro(&req, &resolved).await {
                Ok(audio) => {
                    self.set_last_result("kokoro", fallback_used, fallback_reason.clone(), None, false);
                    return Ok(audio);
                }
                Err(err) => {
                    fallback_reason = Some(format!(
                        "Kokoro-TTS fehlgeschlagen ({}) -> Fallback",
                        err.message
                    ));
                    if let Some(fb) = self.fallback_resolved("pocket") {
                        if let Ok(audio) = self.synthesize_pocket_full(&req, &fb).await {
                            self.set_last_result("pocket", true, fallback_reason.clone(), None, false);
                            return Ok(audio);
                        }
                    }
                    if let Some(fb) = self.fallback_resolved("piper") {
                        if let Ok(audio) = self.synthesize_with_worker(&req, "piper", &fb).await {
                            self.set_last_result("piper", true, fallback_reason.clone(), None, false);
                            return Ok(audio);
                        }
                    }
                    self.set_last_result("kokoro", true, fallback_reason, None, false);
                    return Err(err);
                }
            }
        }

        if engine == "audiocpp" {
            match self.synthesize_audiocpp_full(&req, &resolved).await {
                Ok(audio) => {
                    self.set_last_result("audiocpp", fallback_used, fallback_reason.clone(), vram_note, true);
                    return Ok(audio);
                }
                Err(err) => {
                    if explicit_local_voice(&resolved) {
                        eprintln!(
                            "[ferrum-voice] audio.cpp-TTS fuer explizites Stimmprofil {} fehlgeschlagen ({}): {} -> kein stiller Fallback",
                            resolved.requested_profile, err.code, err.message
                        );
                        self.set_last_result("audiocpp", false, None, vram_note, false);
                        return Err(err);
                    }
                    eprintln!("[ferrum-voice] audio.cpp-TTS fehlgeschlagen ({}): {} -> CPU-Fallback", err.code, err.message);
                    fallback_reason = Some(format!("audio.cpp-TTS fehlgeschlagen ({}) -> CPU-Fallback", err.message));
                    if let Some(fb) = self.fallback_resolved("pocket") {
                        if let Ok(audio) = self.synthesize_pocket_full(&req, &fb).await {
                            self.set_last_result("pocket", true, fallback_reason.clone(), vram_note, false);
                            return Ok(audio);
                        }
                    }
                    if let Some(fb) = self.fallback_resolved("piper") {
                        if let Ok(audio) = self.synthesize_with_worker(&req, "piper", &fb).await {
                            self.set_last_result("piper", true, fallback_reason.clone(), vram_note, false);
                            return Ok(audio);
                        }
                    }
                    self.set_last_result("audiocpp", true, fallback_reason, vram_note, false);
                    return Err(err);
                }
            }
        }

        if engine == "pocket" {
            match self.synthesize_pocket_full(&req, &resolved).await {
                Ok(audio) => return Ok(audio),
                Err(err) => {
                    fallback_reason = Some(format!(
                        "Pocket-TTS fehlgeschlagen ({}) -> Piper-Fallback",
                        err.message
                    ));
                    if let Some(fb) = self.fallback_resolved("piper") {
                        if let Ok(audio) = self.synthesize_with_worker(&req, "piper", &fb).await {
                            self.set_last_result("piper", true, fallback_reason.clone(), None, false);
                            return Ok(audio);
                        }
                    }
                    self.set_last_result("pocket", true, fallback_reason, None, false);
                    return Err(err);
                }
            }
        }

        let result: VoiceResult<TtsAudio> = match engine.as_str() {
            "qwen3" => match self.synthesize_qwen(&req, &resolved).await {
                Ok(audio) => {
                    self.set_last_result("qwen3", fallback_used, fallback_reason.clone(), vram_note, true);
                    return Ok(audio);
                }
                Err(err) => {
                    fallback_reason = Some(format!("Qwen3-TTS fehlgeschlagen ({}) -> CPU-Fallback", err.message));
                    Err(err)
                }
            },
            "canora" => match self.synthesize_with_worker(&req, "canora", &resolved).await {
                Ok(audio) => {
                    self.set_last_result("canora", fallback_used, fallback_reason.clone(), vram_note, false);
                    return Ok(audio);
                }
                Err(err) => {
                    fallback_reason = Some(format!("Canora fehlgeschlagen ({}) -> Piper-Fallback", err.message));
                    Err(err)
                }
            },
            _ => match self.synthesize_with_worker(&req, "piper", &resolved).await {
                Ok(audio) => {
                    self.set_last_result("piper", fallback_used, fallback_reason.clone(), vram_note, false);
                    return Ok(audio);
                }
                Err(err) => Err(err),
            },
        };

        let primary_error = result.err();
        let mut chain: Vec<&str> = match engine.as_str() {
            "qwen3" => vec!["canora", "piper"],
            "canora" => vec!["piper"],
            _ => vec![],
        };
        if fallback_used && engine == "qwen3" {
            chain = vec!["canora", "piper"];
        }
        for candidate in chain {
            let Some(fb) = self.fallback_resolved(candidate) else {
                continue;
            };
            let attempt = if fb.engine == "canora" {
                self.synthesize_with_worker(&req, "canora", &fb).await
            } else {
                self.synthesize_with_worker(&req, "piper", &fb).await
            };
            match attempt {
                Ok(audio) => {
                    let reason = Some(format!(
                        "{}; Fallback auf {}{}",
                        fallback_reason.clone().unwrap_or_else(|| "primaere Engine nicht verfuegbar".to_string()),
                        fb.profile_id,
                        primary_error
                            .as_ref()
                            .map(|e| format!(" ({})", e.message))
                            .unwrap_or_default()
                    ));
                    self.set_last_result(&fb.engine, true, reason.clone(), vram_note, false);
                    return Ok(audio);
                }
                Err(_) => continue,
            }
        }
        self.set_last_result(&engine, true, fallback_reason.clone(), vram_note, false);
        Err(primary_error.unwrap_or_else(|| VoiceError::provider("tts", "keine TTS-Engine verfuegbar")))
    }

    async fn synthesize_stream(
        &self,
        req: TtsRequest,
        tx: mpsc::Sender<TtsStreamItem>,
        cancel: &CancellationToken,
    ) -> VoiceResult<()> {
        let _gpu = self.gpu_gate.read().await;
        let (engine, resolved) = {
            let st = self.state.read().unwrap();
            (st.resolved.engine.clone(), st.resolved.clone())
        };
        if engine == "audiocpp" {
            match self.synthesize_audiocpp_stream(&req, &resolved, &tx, cancel).await {
                PocketStreamResult::Completed => {
                    let (fb, reason) = {
                        let st = self.state.read().unwrap();
                        (st.audiocpp_fallback_used, st.audiocpp_fallback_reason.clone())
                    };
                    self.set_last_result("audiocpp", fb, reason, None, false);
                    return Ok(());
                }
                PocketStreamResult::Cancelled => return Ok(()),
                PocketStreamResult::FailedAfterAudio(err) => return Err(err),
                PocketStreamResult::FailedBeforeAudio(err) => {
                    if explicit_local_voice(&resolved) {
                        eprintln!(
                            "[ferrum-voice] audio.cpp-TTS fuer explizites Stimmprofil {} fehlgeschlagen ({}): {} -> kein stiller Fallback",
                            resolved.requested_profile, err.code, err.message
                        );
                        self.set_last_result("audiocpp", false, None, None, false);
                        let _ = tx.send(TtsStreamItem::Error { code: err.code.clone(), message: err.message.clone() }).await;
                        return Err(err);
                    }
                    let reason = format!("audio.cpp-TTS fehlgeschlagen ({}) -> CPU-Fallback", err.message);
                    if let Some(fb) = self.fallback_resolved("pocket") {
                        if let Ok(audio) = self.synthesize_pocket_full(&req, &fb).await {
                            self.set_last_result("pocket", true, Some(reason), None, false);
                            return self.emit_full_audio_stream(audio, &tx, cancel).await;
                        }
                    }
                    if let Some(fb) = self.fallback_resolved("piper") {
                        if let Ok(audio) = self.synthesize_with_worker(&req, "piper", &fb).await {
                            self.set_last_result("piper", true, Some(reason), None, false);
                            return self.emit_full_audio_stream(audio, &tx, cancel).await;
                        }
                    }
                    let _ = tx.send(TtsStreamItem::Error { code: err.code.clone(), message: err.message.clone() }).await;
                    return Err(err);
                }
            }
        }
        if engine == "pocket" {
            match self.synthesize_pocket_stream(&req, &resolved, &tx, cancel).await {
                PocketStreamResult::Completed | PocketStreamResult::Cancelled => return Ok(()),
                PocketStreamResult::FailedAfterAudio(err) => return Err(err),
                PocketStreamResult::FailedBeforeAudio(err) => {
                    // Safe fallback before any audio was played.
                    let reason = format!(
                        "Pocket-TTS fehlgeschlagen ({}) -> Piper-Fallback",
                        err.message
                    );
                    if let Some(fb) = self.fallback_resolved("piper") {
                        match self.synthesize_with_worker(&req, "piper", &fb).await {
                            Ok(audio) => {
                                self.set_last_result("piper", true, Some(reason), None, false);
                                return self.emit_full_audio_stream(audio, &tx, cancel).await;
                            }
                            Err(fb_err) => {
                                let _ = tx
                                    .send(TtsStreamItem::Error {
                                        code: fb_err.code.clone(),
                                        message: fb_err.message.clone(),
                                    })
                                    .await;
                                return Err(fb_err);
                            }
                        }
                    }
                    let _ = tx
                        .send(TtsStreamItem::Error {
                            code: err.code.clone(),
                            message: err.message.clone(),
                        })
                        .await;
                    return Err(err);
                }
            }
        }
        // Non-streaming engines: synthesize the full audio and emit one frame.
        let audio = self.synthesize_request(req).await?;
        self.emit_full_audio_stream(audio, &tx, cancel).await
    }

    async fn release_gpu_models(&self) -> Option<bool> {
        // Synthesis, warmup or a preview in flight: refuse. Holding the gate also
        // keeps a new synthesis waiting until the models are gone; it then reloads.
        let _gpu = self.gpu_gate.try_write().ok()?;
        let loaded = {
            let st = self.state.read().unwrap();
            st.qwen_loaded || st.audiocpp_loaded
        };
        self.unload_qwen().await;
        self.unload_audiocpp().await;
        Some(loaded)
    }

    async fn synthesize_preview(
        &self,
        text: &str,
        voice_profile: &str,
        performance_profile: &str,
    ) -> VoiceResult<TtsAudio> {
        let _preview_guard = self.preview_lock.lock().await;
        let old = self.state.read().unwrap().runtime.clone();
        let preview = TtsRuntime {
            engine: old.engine.clone(),
            voice_profile: if voice_profile.trim().is_empty() {
                old.voice_profile.clone()
            } else {
                voice_profile.trim().to_string()
            },
            performance_profile: if performance_profile.trim().is_empty() {
                old.performance_profile.clone()
            } else {
                performance_profile.trim().to_string()
            },
            speed: old.speed,
            voice_speeds: old.voice_speeds.clone(),
        };
        self.configure(&preview).await?;
        let req = TtsRequest {
            text: text.to_string(),
            speed: self.cfg.tts.speed,
            ..Default::default()
        };
        let result = self.synthesize_request(req).await;
        let _ = self.configure(&old).await;
        result
    }

    async fn configure(&self, runtime: &TtsRuntime) -> VoiceResult<()> {
        let new_state = build_state(&self.cfg, runtime.clone());
        let unload_qwen_needed = !new_state.plan.allow_gpu || new_state.resolved.engine != "qwen3";
        let audiocpp_allowed = new_state
            .plan
            .allowed_engines
            .iter()
            .any(|e| e == "audiocpp")
            && new_state.resolved.engine == "audiocpp";
        let pocket_allowed = new_state
            .plan
            .allowed_engines
            .iter()
            .any(|e| e == "pocket")
            && new_state.resolved.engine == "pocket";
        let kokoro_allowed = new_state
            .plan
            .allowed_engines
            .iter()
            .any(|e| e == "kokoro")
            && new_state.resolved.engine == "kokoro";
        {
            let mut st = self.state.write().unwrap();
            let switches = st.profile_switches + 1;
            let mut new_state = new_state;
            new_state.profile_switches = switches;
            new_state.last_fallback = false;
            new_state.last_fallback_reason = None;
            new_state.qwen_last_error = st.qwen_last_error.clone();
            new_state.pocket_last_error = st.pocket_last_error.clone();
            new_state.pocket_loaded = st.pocket_loaded;
            new_state.pocket_voice = st.pocket_voice.clone();
            new_state.kokoro_last_error = st.kokoro_last_error.clone();
            new_state.kokoro_loaded = st.kokoro_loaded;
            new_state.audiocpp_last_error = st.audiocpp_last_error.clone();
            new_state.audiocpp_loaded = st.audiocpp_loaded;
            *st = new_state;
        }
        if unload_qwen_needed {
            self.unload_qwen().await;
        }
        if !audiocpp_allowed {
            // Gaming/ECO/non-audio.cpp voice: release audio.cpp workers and VRAM.
            self.unload_audiocpp().await;
        } else {
            // QUALITY <-> BALANCED keep audio.cpp, but the sidecar must apply
            // the new LRU/idle policy and unload disallowed GPU models.
            let profile = self.state.read().unwrap().performance_profile.as_str().to_string();
            let worker = self.audiocpp.lock().await.clone();
            if let Some(worker) = worker {
                if worker.alive_cached() {
                    worker.set_operating_profile(&profile).await;
                }
            }
        }
        if kokoro_allowed {
            let _ = self.ensure_kokoro().await;
        } else {
            self.unload_kokoro().await;
        }
        if !pocket_allowed {
            // Gaming/ECO or a non-Pocket voice: release the ~0.85 GB Pocket model.
            self.unload_pocket().await;
        } else {
            // Returning to the normal voice profile: warm the persistent worker.
            let resolved = self.state.read().unwrap().resolved.clone();
            let voice = self.current_pocket_voice(&resolved);
            if let Err(err) = self.ensure_pocket(&voice).await {
                eprintln!(
                    "[ferrum-voice] Pocket-TTS-Warmup nach Profilwechsel fehlgeschlagen: {}",
                    err.message
                );
            }
        }
        Ok(())
    }

    async fn warmup(&self) -> VoiceResult<()> {
        let _gpu = self.gpu_gate.read().await;
        let (enable_kokoro, enable_pocket, enable_audiocpp, resolved) = {
            let st = self.state.read().unwrap();
            let kokoro = st.plan.allowed_engines.iter().any(|e| e == "kokoro")
                && st.resolved.engine == "kokoro";
            let pocket = st.plan.allowed_engines.iter().any(|e| e == "pocket")
                && st.resolved.engine == "pocket";
            let audiocpp = st.plan.allowed_engines.iter().any(|e| e == "audiocpp")
                && st.resolved.engine == "audiocpp";
            (kokoro, pocket, audiocpp, st.resolved.clone())
        };
        if enable_audiocpp {
            if let Err(err) = self.ensure_audiocpp().await {
                eprintln!(
                    "[ferrum-voice] audio.cpp-TTS-Warmup fehlgeschlagen ({}): {} – CPU-Fallback bleibt aktiv",
                    err.code, err.message
                );
            }
        }
        if enable_kokoro {
            if let Err(err) = self.ensure_kokoro().await {
                eprintln!(
                    "[ferrum-voice] Kokoro-TTS-Warmup fehlgeschlagen ({}): {} – Fallback bleibt aktiv",
                    err.code, err.message
                );
            }
        }
        if enable_pocket {
            let voice = self.current_pocket_voice(&resolved);
            if let Err(err) = self.ensure_pocket(&voice).await {
                eprintln!(
                    "[ferrum-voice] Pocket-TTS-Warmup fehlgeschlagen ({}): {} – Piper-Fallback bleibt aktiv",
                    err.code, err.message
                );
            }
        }
        Ok(())
    }

    async fn shutdown(&self) -> VoiceResult<()> {
        self.unload_qwen().await;
        self.unload_pocket().await;
        self.unload_kokoro().await;
        self.unload_audiocpp().await;
        Ok(())
    }

    fn performance(&self) -> Option<Value> {
        let st = self.state.read().unwrap();
        let vram = performance::query_vram_cached();
        let profiles: Vec<Value> = voice_profiles::PROFILES
            .iter()
            .filter(|p| !voice_profiles::is_experimental_profile(p.id))
            .map(|p| {
                json!({
                    "id": p.id,
                    "label": p.label,
                    "engine": p.engine.as_str(),
                    "description": p.description,
                    "license": p.license,
                    "gender": p.gender,
                    "available": voice_profiles::profile_available(&self.cfg, p),
                })
            })
            .collect();
        let tts_fallback = st.last_fallback || st.audiocpp_fallback_used;
        let tts_fallback_reason = st
            .audiocpp_fallback_reason
            .clone()
            .or_else(|| st.last_fallback_reason.clone());
        let tts_actual_model = st
            .audiocpp_actual_provider
            .as_ref()
            .and_then(|p| p.model.clone());
        let tts_actual_model_id = st.audiocpp_actual_model_id.clone();
        let requested_voice = st.runtime.voice_profile.clone();
        let explicit_voice = !requested_voice.trim().is_empty() && requested_voice != "auto";
        let voice_changed = explicit_voice && st.resolved.profile_id != requested_voice;
        let resource_mode = matches!(st.performance_profile, PerformanceProfile::Gaming | PerformanceProfile::Eco);
        let change_reason = st.resolved.fallback_reason.clone().unwrap_or_default();
        let balanced_same_voice = change_reason.starts_with("BALANCED:");
        let voice_change_unavoidable = voice_changed && !balanced_same_voice;
        let voice_switch_note = if !voice_changed {
            None
        } else if balanced_same_voice {
            Some("BALANCED nutzt das schnellere Modell derselben Stimme; das gewaehlte Profil bleibt gespeichert.".to_string())
        } else if resource_mode {
            Some("Unvermeidbarer Stimmwechsel im Ressourcenmodus; das gewaehlte Profil bleibt gespeichert und wird beim Rueckwechsel wiederhergestellt.".to_string())
        } else {
            Some("Stimmwechsel aktiv; Grund siehe voiceChangeReason. Das gewaehlte Profil bleibt gespeichert.".to_string())
        };
        let mut perf = json!({
            "profile": st.performance_profile.as_str(),
            "label": st.plan.label,
            "description": st.plan.description,
            "allowedEngines": st.plan.allowed_engines,
            "allowGpu": st.plan.allow_gpu,
            "minFreeVramMb": st.plan.min_free_vram_mb,
            "vramFraction": self.cfg.performance.vram_fraction,
            "qwenIdleUnloadMs": st.plan.qwen_idle_unload_ms,
            "firstChunkChars": st.plan.first_chunk_chars,
            "maxChunkChars": st.plan.max_chunk_chars,
            "voiceProfile": st.resolved.profile_id,
            "requestedProfile": st.runtime.voice_profile,
            "requestedEngine": st.runtime.engine,
            "voiceChanged": voice_changed,
            "voiceChangeReason": st.resolved.fallback_reason,
            "voiceChangeUnavoidable": voice_change_unavoidable,
            "voicePreferencePreserved": explicit_voice,
            "voiceIdentityRestoredOnReturn": explicit_voice && !resource_mode && !voice_changed,
            "voiceSwitchNote": voice_switch_note,
            "resolvedVoice": st.resolved,
            "engine": st.last_engine.clone().unwrap_or_else(|| st.resolved.engine.clone()),
            "lastFallback": tts_fallback,
            "lastFallbackReason": tts_fallback_reason,
            "vramGuardNote": st.last_vram_note,
            "vram": vram.map(|v| json!({
                "freeMb": v.free_mb,
                "usedMb": v.used_mb,
                "totalMb": v.total_mb,
            })),
            "qwenLoaded": st.qwen_loaded,
            "qwenLastError": st.qwen_last_error,
            "pocketLoaded": st.pocket_loaded,
            "pocketVoice": st.pocket_voice,
            "pocketLastError": st.pocket_last_error,
            "kokoroLoaded": st.kokoro_loaded,
            "kokoroVoice": "victoria",
            "kokoroLastError": st.kokoro_last_error,
            "kokoroModelDir": self.cfg.kokoro_model_dir().to_string_lossy(),
            "pocketProtocol": self.cfg.tts.pocket_protocol,
            "pocketPython": self.cfg.pocket_python(),
            "speechDictionary": self.cfg.speech_dictionary_path().to_string_lossy(),
            "experimentalProfilesHidden": true,
            "profileSwitches": st.profile_switches,
            "profiles": profiles,
            "updatedMs": now_ms(),
        });
        if let Some(obj) = perf.as_object_mut() {
            obj.insert("ttsActualModel".to_string(), json!(tts_actual_model));
            obj.insert("ttsActualModelId".to_string(), json!(tts_actual_model_id));
        }
        Some(perf)
    }
}

fn plan_allows_public(perf: PerformanceProfile, engine: &str) -> bool {
    match perf {
        PerformanceProfile::Quality => true,
        PerformanceProfile::Balanced => matches!(engine, "kokoro" | "pocket" | "canora" | "piper" | "audiocpp"),
        PerformanceProfile::Gaming | PerformanceProfile::Eco => matches!(engine, "piper" | "pocket"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn gpu_release_is_refused_during_synthesis_and_blocks_new_synthesis() {
        let cfg = EngineConfig::default();
        let worker = LocalWorker::detached(crate::providers::worker::LocalWorkerOptions {
            python: String::new(),
            script: std::path::PathBuf::new(),
            stt_dir: None,
            tts_dir: None,
            vad_model: None,
            voiceid_model: None,
            voice_profile: None,
            canora_dir: None,
            threads: 1,
            preload: false,
        });
        let router = TtsRouter::new(worker, &cfg);
        let speaking = router.gpu_gate.read().await;
        assert_eq!(router.release_gpu_models().await, None);
        drop(speaking);
        assert_eq!(router.release_gpu_models().await, Some(false));
        let unloading = router.gpu_gate.try_write().unwrap();
        let waiting = tokio::time::timeout(std::time::Duration::from_millis(50), router.warmup()).await;
        assert!(waiting.is_err(), "warmup must wait while the models are being unloaded");
        drop(unloading);
    }

    #[test]
    fn audiocpp_model_display_names_are_stable() {
        assert_eq!(audiocpp_display_model("qwen17-base"), "qwen3-tts-1.7b-base-q8_0");
        assert_eq!(audiocpp_display_model("qwen06-base"), "qwen3-tts-0.6b-base-q8_0");
        assert_eq!(audiocpp_display_model("other"), "other");
    }

    #[test]
    fn audiocpp_fallback_metadata_is_extracted() {
        let none = json!({
            "model_id": "qwen17-base",
            "fallback_used": false,
            "fallback_from_model": null,
            "fallback_from_profile": null
        });
        assert!(audiocpp_fallback_reason_from_event(&none).is_none());
        let declared = json!({
            "model_id": "qwen06-base",
            "model": "qwen3-tts-0.6b-base-q8_0",
            "effective_voice_profile": "vs_jarvis_qwen06",
            "fallback_used": true,
            "fallback_from_model": "qwen17-base",
            "fallback_from_profile": "vs_jarvis_qwen17"
        });
        let reason = audiocpp_fallback_reason_from_event(&declared).expect("Fallback-Grund fehlt");
        assert!(reason.contains("vs_jarvis_qwen17"));
        assert!(reason.contains("qwen17-base"));
        assert!(reason.contains("qwen3-tts-0.6b-base-q8_0"));
    }
}
