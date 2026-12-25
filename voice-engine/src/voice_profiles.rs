//! V04 voice profiles, engine routing and simple prosody planning.
//!
//! The registry is static metadata; availability is checked against the
//! local V04 model directory (`~/.ferrum/models/v04`) at runtime. Piper stays
//! the resource-saving fallback.

use crate::config::EngineConfig;
use crate::performance::PerformanceProfile;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TtsEngineKind {
    Kokoro,
    Pocket,
    Piper,
    Canora,
    Qwen3,
    AudioCpp,
}

impl TtsEngineKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            TtsEngineKind::Kokoro => "kokoro",
            TtsEngineKind::Pocket => "pocket",
            TtsEngineKind::Piper => "piper",
            TtsEngineKind::Canora => "canora",
            TtsEngineKind::Qwen3 => "qwen3",
            TtsEngineKind::AudioCpp => "audiocpp",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_lowercase().as_str() {
            "kokoro" | "kokoro-onnx" | "kokoro_onnx" => Some(TtsEngineKind::Kokoro),
            "pocket" | "pocket-tts" | "pocket6" => Some(TtsEngineKind::Pocket),
            "piper" => Some(TtsEngineKind::Piper),
            "canora" => Some(TtsEngineKind::Canora),
            "qwen3" | "qwen" => Some(TtsEngineKind::Qwen3),
            "audiocpp" | "audio.cpp" | "audio-cpp" => Some(TtsEngineKind::AudioCpp),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct VoiceProfile {
    pub id: &'static str,
    pub label: &'static str,
    pub engine: TtsEngineKind,
    /// Path relative to the V04 model directory.
    pub model_rel: &'static str,
    pub canora_voice: Option<&'static str>,
    /// Piper speaker id (only for multispeaker models).
    pub speaker_id: Option<i64>,
    pub qwen_speaker: Option<&'static str>,
    pub description: &'static str,
    pub license: &'static str,
    pub gender: &'static str,
}

/// All selectable, licence-reviewed profiles. None imitates a real person or
/// film character; the voices are either the voice donors' own CC0/CC-BY
/// datasets or designed/synthetic voices.
pub static PROFILES: &[VoiceProfile] = &[
    VoiceProfile {
        id: "kokoro_victoria",
        label: "Victoria (Kokoro) · Standard",
        engine: TtsEngineKind::Kokoro,
        model_rel: "kokoro-victoria",
        canora_voice: None,
        speaker_id: None,
        qwen_speaker: None,
        description: "Weiblich, natürlicher Klang; Kokoro-ONNX auf CPU mit direkter IPA für Problemwörter, vorläufige Standardstimme V05B.",
        license: "Kokoro-ONNX / Modell INT8; lokale Modellablage unter ~/.ferrum/models/v05/kokoro-victoria",
        gender: "w",
    },
    VoiceProfile {
        id: "thorsten",
        label: "Thorsten (Piper CC0)",
        engine: TtsEngineKind::Piper,
        model_rel: "piper/thorsten_cc0/de_DE-thorsten_cc0-medium.onnx",
        canora_voice: None,
        speaker_id: None,
        qwen_speaker: None,
        description: "Männlich, ruhig und klar; schnelle CPU-Synthese, sparsamer Fallback.",
        license: "CC0-1.0 (Stimme), Piper-Sidecar GPL-3.0-or-later (getrennter Prozess)",
        gender: "m",
    },
    VoiceProfile {
        id: "kerstin",
        label: "Kerstin (Piper CC0-Datensatz)",
        engine: TtsEngineKind::Piper,
        model_rel: "piper/kerstin/de_DE-kerstin-medium.onnx",
        canora_voice: None,
        speaker_id: None,
        qwen_speaker: None,
        description: "Weiblich, warm und freundlich; schnelle CPU-Synthese.",
        license: "CC0-Datensatz (Stimmbasis hifi_tts_92, CC-BY) / Piper GPL-3.0-or-later",
        gender: "w",
    },
    VoiceProfile {
        id: "thorsten_fun",
        label: "Thorsten Emotional (Piper CC0)",
        engine: TtsEngineKind::Piper,
        model_rel: "piper/thorsten_emotional/de_DE-thorsten_emotional-medium.onnx",
        canora_voice: None,
        speaker_id: Some(4),
        qwen_speaker: None,
        description: "Männlich, 8 CC0-Emotionen; neutral, bei Humor amüsiert, bei Ausrufen überrascht.",
        license: "CC0-1.0 (thorsten_emotional), Piper GPL-3.0-or-later",
        gender: "m",
    },
    VoiceProfile {
        id: "lena",
        label: "Lena (Canora German)",
        engine: TtsEngineKind::Canora,
        model_rel: "canora/model_quantized.onnx",
        canora_voice: Some("lena"),
        speaker_id: None,
        qwen_speaker: None,
        description: "Weiblich, natürlich und ebenmäßig; ONNX int8 auf CPU, 24 kHz.",
        license: "Apache-2.0 (Canora German, EmpirioLabs)",
        gender: "w",
    },
    VoiceProfile {
        id: "jonas",
        label: "Jonas (Canora German)",
        engine: TtsEngineKind::Canora,
        model_rel: "canora/model_quantized.onnx",
        canora_voice: Some("jonas"),
        speaker_id: None,
        qwen_speaker: None,
        description: "Männlich, natürlich und ruhig; ONNX int8 auf CPU, 24 kHz.",
        license: "Apache-2.0 (Canora German, EmpirioLabs)",
        gender: "m",
    },
    VoiceProfile {
        id: "qwen_ryan",
        label: "Ryan (Qwen3-TTS 0.6B, GPU)",
        engine: TtsEngineKind::Qwen3,
        model_rel: "qwen3-tts-0.6b",
        canora_voice: None,
        speaker_id: None,
        qwen_speaker: Some("Ryan"),
        description: "Sehr natürliche, kontextgesteuerte Stimme auf der RTX 3080; VRAM-Schutz aktiv.",
        license: "Apache-2.0 (Qwen3-TTS 0.6B CustomVoice)",
        gender: "m",
    },
    VoiceProfile {
        id: "qwen_aiden",
        label: "Aiden (Qwen3-TTS 0.6B, GPU)",
        engine: TtsEngineKind::Qwen3,
        model_rel: "qwen3-tts-0.6b",
        canora_voice: None,
        speaker_id: None,
        qwen_speaker: Some("Aiden"),
        description: "Sehr natürliche, sonnige Stimme auf der RTX 3080; VRAM-Schutz aktiv.",
        license: "Apache-2.0 (Qwen3-TTS 0.6B CustomVoice)",
        gender: "m",
    },
    VoiceProfile {
        id: "qwen17_jarvis",
        label: "Jarvis (Qwen3-TTS 1.7B Base Q8_0, eigene Referenz) · QUALITY",
        engine: TtsEngineKind::AudioCpp,
        model_rel: "qwen3-tts-1.7b-base",
        canora_voice: None,
        speaker_id: None,
        qwen_speaker: None,
        description: "Eigene autorisierte Referenz (own_voice_ref15), audio.cpp v0.9.8 CUDA, natives Codec-Frame-Streaming; persönliche Bewertung 5,00/5.",
        license: "Apache-2.0 (Qwen3-TTS 1.7B Base Q8_0 / audio.cpp); Referenz lokal außerhalb Git",
        gender: "m",
    },
    VoiceProfile {
        id: "qwen06_jarvis",
        label: "Jarvis (Qwen3-TTS 0.6B Base Q8_0, eigene Referenz) · BALANCED",
        engine: TtsEngineKind::AudioCpp,
        model_rel: "qwen3-tts-0.6b-base",
        canora_voice: None,
        speaker_id: None,
        qwen_speaker: None,
        description: "Eigene autorisierte Referenz (own_voice_ref15), audio.cpp v0.9.8 CUDA, natives Streaming, geringerer VRAM-Bedarf; persönliche Bewertung 4,33/5.",
        license: "Apache-2.0 (Qwen3-TTS 0.6B Base Q8_0 / audio.cpp); Referenz lokal außerhalb Git",
        gender: "m",
    },
    VoiceProfile {
        id: "pocket_juergen",
        label: "Jürgen (Pocket TTS 6L) · männliche Alternative",
        engine: TtsEngineKind::Pocket,
        model_rel: "pocket-tts-german-6l",
        canora_voice: None,
        speaker_id: None,
        qwen_speaker: None,
        description: "Männlich, natürlicher Klang; echtes Frame-Streaming auf CPU, männliche Alternative zu Kokoro Victoria.",
        license: "Pocket-TTS Code MIT; Modell CC-BY-4.0; Stimme Jürgen CC0-1.0",
        gender: "m",
    },
    VoiceProfile {
        id: "pocket_bill",
        label: "Bill (Pocket TTS 6L) · männliche Alternative",
        engine: TtsEngineKind::Pocket,
        model_rel: "pocket-tts-german-6l",
        canora_voice: None,
        speaker_id: None,
        qwen_speaker: None,
        description: "Männliche Alternative mit echter Frame-Streaming-Ausgabe auf CPU.",
        license: "Pocket-TTS Code MIT; Modell CC-BY-4.0; Stimme Bill Boerst CC0-1.0",
        gender: "m",
    },
    VoiceProfile {
        id: "pocket_anna",
        label: "Anna (Pocket TTS 6L) · weibliche Alternative",
        engine: TtsEngineKind::Pocket,
        model_rel: "pocket-tts-german-6l",
        canora_voice: None,
        speaker_id: None,
        qwen_speaker: None,
        description: "Weibliche Alternative mit echter Frame-Streaming-Ausgabe auf CPU.",
        license: "Pocket-TTS Code MIT; Modell CC-BY-4.0; Stimme Anna (VCTK) CC-BY-4.0",
        gender: "w",
    },
];

/// V05B: profiles that stay in the code base for legacy/experimental use but do
/// not appear in the regular selectable list anymore (personal decision).
pub fn is_experimental_profile(id: &str) -> bool {
    matches!(id, "kerstin" | "thorsten_fun")
}

pub fn pocket_voice_for_profile(id: &str) -> Option<&'static str> {
    match id {
        "pocket_juergen" => Some("juergen"),
        "pocket_bill" => Some("bill_boerst"),
        "pocket_anna" => Some("anna"),
        _ => None,
    }
}

pub fn kokoro_ready(cfg: &EngineConfig) -> bool {
    if cfg.tts.provider != "local-worker" {
        return false;
    }
    if !cfg.kokoro_script().is_file() {
        return false;
    }
    let py = cfg.kokoro_python();
    if !(std::path::Path::new(&py).is_file() || !(py.contains('/') || py.contains('\\'))) {
        return false;
    }
    let dir = cfg.kokoro_model_dir();
    let model = dir.join("model.int8.onnx");
    let voices = dir.join("voices-victoria.npz");
    (model.is_file() || dir.join("model.onnx").is_file()) && voices.is_file()
}

pub fn pocket_ready(cfg: &EngineConfig) -> bool {
    if cfg.tts.provider != "local-worker" {
        return false;
    }
    if !cfg.pocket_script().is_file() {
        return false;
    }
    let py = cfg.pocket_python();
    std::path::Path::new(&py).is_file() || !(py.contains('/') || py.contains('\\'))
}

/// V06B: audio.cpp sidecar and the V06A-HF02 Python runtime must be present.
pub fn audio_cpp_ready(cfg: &EngineConfig) -> bool {
    let script = cfg.audio_cpp_script();
    let py = cfg.pocket_python();
    let py_ok = std::path::Path::new(&py).is_file() || !(py.contains('/') || py.contains('\\'));
    let runtime_ok = cfg.audio_cpp_repo_root().join("v06a_hf02").join("audio_runtime").join("controller.py").is_file();
    script.is_file() && py_ok && runtime_ok
}

pub fn profile_by_id(id: &str) -> Option<&'static VoiceProfile> {
    PROFILES.iter().find(|p| p.id == id)
}

pub fn profile_ids() -> Vec<&'static str> {
    PROFILES.iter().map(|p| p.id).collect()
}

fn local_voice_library_path() -> Option<PathBuf> {
    if let Ok(path) = std::env::var("FERRUM_V06B_VOICE_LIBRARY") {
        if !path.trim().is_empty() {
            return Some(PathBuf::from(path));
        }
    }
    let home = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME"))?;
    Some(PathBuf::from(home).join(".ferrum").join("v06b").join("voice_library").join("voice_library.json"))
}

fn load_local_voice_library() -> Option<serde_json::Value> {
    let path = local_voice_library_path()?;
    let raw = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&raw).ok()
}

fn local_profile_value(id: &str) -> Option<serde_json::Value> {
    let library = load_local_voice_library()?;
    let profiles = library.get("profiles")?.as_object()?;
    profiles.get(id).cloned()
}

pub fn is_known_local_profile(id: &str) -> bool {
    local_profile_value(id).is_some()
}

pub fn is_known_profile_or_auto(id: &str) -> bool {
    id == "auto" || profile_by_id(id).is_some() || is_known_local_profile(id)
}

pub fn piper_model_path(cfg: &EngineConfig, profile: &VoiceProfile) -> Option<PathBuf> {
    let path = cfg.v04_models_dir().join(profile.model_rel);
    if path.is_file() {
        return Some(path);
    }
    // Legacy fallback: the V01 Piper voice remains usable as the last resort.
    if profile.id == "thorsten" {
        if let Some(found) = find_first_onnx(&cfg.tts_model_dir()) {
            return Some(found);
        }
    }
    None
}

fn find_first_onnx(root: &PathBuf) -> Option<PathBuf> {
    if !root.is_dir() {
        return None;
    }
    let mut stack = vec![root.clone()];
    let mut found: Vec<PathBuf> = Vec::new();
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path.extension().and_then(|e| e.to_str()) == Some("onnx")
                && !path
                    .file_name()
                    .map(|n| n.to_string_lossy().starts_with("encoder") || n.to_string_lossy().starts_with("decoder") || n.to_string_lossy().starts_with("joiner"))
                    .unwrap_or(false)
            {
                found.push(path);
            }
        }
    }
    found.sort();
    found.into_iter().next()
}

pub fn canora_dir_ready(cfg: &EngineConfig) -> bool {
    let dir = cfg.canora_dir();
    dir.join("model_quantized.onnx").is_file()
        && dir.join("config.json").is_file()
        && dir.join("g2p_de.py").is_file()
        && dir.join("voices").join("lena.bin").is_file()
        && dir.join("voices").join("jonas.bin").is_file()
}

pub fn qwen_dir_ready(cfg: &EngineConfig) -> bool {
    let dir = cfg.qwen_model_dir();
    dir.join("config.json").is_file()
        && dir.join("model.safetensors").is_file()
        && dir.join("speech_tokenizer").join("model.safetensors").is_file()
        && cfg.qwen_python_path().is_file()
        && cfg.qwen_worker_script().is_file()
}

pub fn profile_available(cfg: &EngineConfig, profile: &VoiceProfile) -> bool {
    match profile.engine {
        TtsEngineKind::Kokoro => kokoro_ready(cfg),
        TtsEngineKind::Pocket => pocket_ready(cfg),
        TtsEngineKind::Piper => piper_model_path(cfg, profile).is_some(),
        TtsEngineKind::Canora => canora_dir_ready(cfg),
        TtsEngineKind::Qwen3 => qwen_dir_ready(cfg),
        TtsEngineKind::AudioCpp => audio_cpp_ready(cfg),
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ResolvedVoice {
    pub requested_profile: String,
    pub profile_id: String,
    pub label: String,
    pub engine: String,
    pub model: String,
    pub model_path: String,
    pub canora_voice: Option<String>,
    pub piper_speaker_id: Option<i64>,
    pub qwen_speaker: Option<String>,
    pub license: String,
    pub fallback_used: bool,
    pub fallback_reason: Option<String>,
}

fn resolved_from(cfg: &EngineConfig, profile: &VoiceProfile, model_path: String) -> ResolvedVoice {
    ResolvedVoice {
        requested_profile: profile.id.to_string(),
        profile_id: profile.id.to_string(),
        label: profile.label.to_string(),
        engine: profile.engine.as_str().to_string(),
        model: cfg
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
        fallback_used: false,
        fallback_reason: None,
    }
}

fn engine_allowed(perf: PerformanceProfile, engine: TtsEngineKind) -> bool {
    match perf {
        PerformanceProfile::Quality => true,
        PerformanceProfile::Balanced => matches!(
            engine,
            TtsEngineKind::Kokoro
                | TtsEngineKind::Pocket
                | TtsEngineKind::Canora
                | TtsEngineKind::Piper
                | TtsEngineKind::AudioCpp
        ),
        PerformanceProfile::Gaming => matches!(engine, TtsEngineKind::Piper | TtsEngineKind::Pocket),
        PerformanceProfile::Eco => matches!(engine, TtsEngineKind::Piper | TtsEngineKind::Pocket),
    }
}

fn compact_equivalent(profile: &VoiceProfile, perf: PerformanceProfile) -> &'static str {
    match perf {
        PerformanceProfile::Gaming => {
            if profile.engine == TtsEngineKind::AudioCpp {
                "pocket_juergen"
            } else if profile.gender == "w" {
                "kerstin"
            } else {
                "thorsten"
            }
        }
        PerformanceProfile::Eco => {
            if profile.gender == "w" {
                "kerstin"
            } else {
                "thorsten"
            }
        }
        _ => {
            if profile.gender == "w" {
                "lena"
            } else {
                "jonas"
            }
        }
    }
}

fn default_profile_for(cfg: &EngineConfig, perf: PerformanceProfile, engine_cfg: &str) -> &'static str {
    let explicit_other = matches!(engine_cfg, "kokoro" | "piper" | "canora" | "qwen3" | "audiocpp");
    match perf {
        PerformanceProfile::Quality => {
            if audio_cpp_ready(cfg) && !explicit_other {
                "qwen17_jarvis"
            } else if kokoro_ready(cfg) && !explicit_other {
                "kokoro_victoria"
            } else if pocket_ready(cfg) && !explicit_other {
                "pocket_juergen"
            } else if qwen_dir_ready(cfg) && engine_cfg != "piper" && engine_cfg != "canora" {
                "qwen_ryan"
            } else if canora_dir_ready(cfg) && engine_cfg != "piper" {
                "jonas"
            } else {
                "thorsten"
            }
        }
        PerformanceProfile::Balanced => {
            if audio_cpp_ready(cfg) && !explicit_other {
                "qwen06_jarvis"
            } else if kokoro_ready(cfg) && !explicit_other {
                "kokoro_victoria"
            } else if pocket_ready(cfg) && !explicit_other {
                "pocket_juergen"
            } else if canora_dir_ready(cfg) && engine_cfg != "piper" {
                "jonas"
            } else {
                "thorsten"
            }
        }
        PerformanceProfile::Gaming => {
            if pocket_ready(cfg) && !explicit_other {
                "pocket_juergen"
            } else {
                "thorsten"
            }
        }
        PerformanceProfile::Eco => "thorsten",
    }
    .into()
}

/// Resolve the effective voice for the current configuration and performance
/// profile, including safe fallbacks when models are missing or an engine is
/// not allowed in the current profile.
pub fn resolve_voice(
    cfg: &EngineConfig,
    requested_profile: &str,
    performance_profile: PerformanceProfile,
    engine_cfg: &str,
) -> ResolvedVoice {
    let requested = requested_profile.trim();
    // V06B local voice library: profiles imported from VoiceStudio live outside
    // Git (default ~/.ferrum/v06b/voice_library.json) and use the audio.cpp
    // runtime with their own local reference id. No reference path is stored
    // in the repository.
    if !requested.is_empty() && requested != "auto" {
        if let Some(lp) = local_profile_value(requested) {
            if engine_allowed(performance_profile, TtsEngineKind::AudioCpp) && audio_cpp_ready(cfg) {
                // V06B-HF01: keep the chosen voice identity and restore the
                // preferred quality profile on return. In BALANCED a 1.7B
                // profile uses the linked 0.6B variant of the same reference.
                let mut effective_id = requested.to_string();
                let mut effective_lp = lp.clone();
                let mut fallback_reason: Option<String> = None;
                if performance_profile == PerformanceProfile::Balanced {
                    let model_rel = lp
                        .get("model_rel")
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    let fallback = lp.get("fallback_profile").and_then(|v| v.as_str());
                    if let Some(vid) = choose_balanced_local_variant(requested, model_rel, fallback) {
                            if let Some(vlp) = local_profile_value(&vid) {
                                let is_small = vlp
                                    .get("model_rel")
                                    .and_then(|v| v.as_str())
                                    .map(|m| m.contains("0.6"))
                                    .unwrap_or(false);
                                if is_small {
                                    effective_id = vid.clone();
                                    effective_lp = vlp;
                                    fallback_reason = Some(format!(
                                        "BALANCED: schnelleres Modell derselben Stimme ({requested} -> {vid})"
                                    ));
                                }
                            }
                    }
                }
                let label = effective_lp
                    .get("label")
                    .and_then(|v| v.as_str())
                    .unwrap_or(&effective_id)
                    .to_string();
                let model_rel = effective_lp
                    .get("model_rel")
                    .and_then(|v| v.as_str())
                    .unwrap_or("qwen3-tts-1.7b-base")
                    .to_string();
                let license = effective_lp
                    .get("license")
                    .and_then(|v| v.as_str())
                    .unwrap_or("Local voice library profile; reference audio stays outside Git")
                    .to_string();
                let changed = effective_id != requested;
                return ResolvedVoice {
                    requested_profile: requested.to_string(),
                    profile_id: effective_id,
                    label,
                    engine: TtsEngineKind::AudioCpp.as_str().to_string(),
                    model: model_rel,
                    model_path: cfg.audio_cpp_repo_root().to_string_lossy().to_string(),
                    canora_voice: None,
                    piper_speaker_id: None,
                    qwen_speaker: None,
                    license,
                    fallback_used: changed,
                    fallback_reason,
                };
            }
            // Resource mode (ECO/GAMING) or audio.cpp not ready: explicit
            // resource-saving alternative; the requested voice stays saved.
            let gender = lp.get("gender").and_then(|v| v.as_str()).unwrap_or("m");
            let alt_id = match performance_profile {
                PerformanceProfile::Gaming => {
                    if profile_available(cfg, profile_by_id("pocket_juergen").unwrap()) {
                        "pocket_juergen"
                    } else if gender == "w" {
                        "kerstin"
                    } else {
                        "thorsten"
                    }
                }
                _ => {
                    if gender == "w" {
                        "kerstin"
                    } else {
                        "thorsten"
                    }
                }
            };
            if let Some(alt) = profile_by_id(alt_id) {
                let model_path = match alt.engine {
                    TtsEngineKind::Pocket => String::new(),
                    TtsEngineKind::Piper => piper_model_path(cfg, alt)
                        .map(|p| p.to_string_lossy().to_string())
                        .unwrap_or_default(),
                    TtsEngineKind::Kokoro => cfg.kokoro_model_dir().to_string_lossy().to_string(),
                    TtsEngineKind::Canora => cfg.canora_dir().to_string_lossy().to_string(),
                    TtsEngineKind::Qwen3 => cfg.qwen_model_dir().to_string_lossy().to_string(),
                    TtsEngineKind::AudioCpp => cfg.audio_cpp_repo_root().to_string_lossy().to_string(),
                };
                let mut resolved = resolved_from(cfg, alt, model_path);
                resolved.requested_profile = requested.to_string();
                resolved.fallback_used = true;
                resolved.fallback_reason = Some(format!(
                    "Stimmprofil {requested} braucht Audio.cpp/CUDA; im Modus {} nicht verfuegbar -> ressourcenschonende Alternative {} (Stimme wechselt unvermeidbar). Bei QUALITY/BALANCED wird {requested} wiederhergestellt.",
                    performance_profile.as_str(),
                    alt.id
                ));
                return resolved;
            }
        }
    }
    let (id, auto_reason) = if requested.is_empty() || requested == "auto" {
        let id = default_profile_for(cfg, performance_profile, engine_cfg);
        (id, Some(format!("auto -> {id} ({})", performance_profile.as_str())))
    } else if let Some(profile) = profile_by_id(requested) {
        if engine_allowed(performance_profile, profile.engine) {
            // V06B-HF01: BALANCED uses the compatible faster model of the same
            // voice (Qwen 1.7B -> 0.6B reference pair) without changing identity.
            if performance_profile == PerformanceProfile::Balanced
                && profile.id == "qwen17_jarvis"
                && profile_by_id("qwen06_jarvis")
                    .map(|p| profile_available(cfg, p))
                    .unwrap_or(false)
            {
                (
                    "qwen06_jarvis",
                    Some("BALANCED: schnelleres Modell derselben Stimme (qwen17_jarvis -> qwen06_jarvis)".to_string()),
                )
            } else {
                (profile.id, None)
            }
        } else {
            let eq = compact_equivalent(profile, performance_profile);
            (eq, Some(format!("{requested} in Profil {} nicht erlaubt -> {eq} (ressourcenschonende Alternative)", performance_profile.as_str())))
        }
    } else {
        ("thorsten", Some(format!("unbekanntes Profil {requested} -> thorsten")))
    };

    // Explicit engine override from `tts.engine` (piper | canora | qwen3 | auto).
    let default_profile = profile_by_id("thorsten").unwrap_or(&PROFILES[0]);
    let mut profile = profile_by_id(id).unwrap_or(default_profile);
    let mut reason = auto_reason;
    if let Some(engine) = TtsEngineKind::parse(engine_cfg) {
        if engine_allowed(performance_profile, engine) && profile.engine != engine {
            let replacement = match (engine, profile.gender == "w") {
                (TtsEngineKind::Kokoro, _) => "kokoro_victoria",
                (TtsEngineKind::Pocket, true) => "pocket_anna",
                (TtsEngineKind::Pocket, false) => "pocket_juergen",
                (TtsEngineKind::Piper, true) => "kerstin",
                (TtsEngineKind::Piper, false) => "thorsten",
                (TtsEngineKind::Canora, true) => "lena",
                (TtsEngineKind::Canora, false) => "jonas",
                (TtsEngineKind::Qwen3, _) => "qwen_ryan",
                (TtsEngineKind::AudioCpp, _) => "qwen17_jarvis",
            };
            reason = Some(format!("engine={} -> {}", engine.as_str(), replacement));
            profile = profile_by_id(replacement).unwrap_or(profile);
        } else if !engine_allowed(performance_profile, engine) {
            reason = Some(format!(
                "engine={} in Profil {} nicht erlaubt -> {}",
                engine.as_str(),
                performance_profile.as_str(),
                profile.id
            ));
        }
    }

    if profile_available(cfg, profile) {
        let model_path = match profile.engine {
            TtsEngineKind::Kokoro => cfg.kokoro_model_dir().to_string_lossy().to_string(),
            TtsEngineKind::Pocket => String::new(),
            TtsEngineKind::Piper => piper_model_path(cfg, profile)
                .map(|p| p.to_string_lossy().to_string())
                .unwrap_or_default(),
            TtsEngineKind::Canora => cfg.canora_dir().to_string_lossy().to_string(),
            TtsEngineKind::Qwen3 => cfg.qwen_model_dir().to_string_lossy().to_string(),
            TtsEngineKind::AudioCpp => cfg.audio_cpp_repo_root().to_string_lossy().to_string(),
        };
        let mut resolved = resolved_from(cfg, profile, model_path);
        resolved.requested_profile = if requested.is_empty() { "auto".to_string() } else { requested.to_string() };
        resolved.fallback_used = reason.is_some();
        resolved.fallback_reason = reason;
        return resolved;
    }

    // Fallback chain: Qwen3 -> Canora -> Piper, then V01 Piper.
    let chain: &[&str] = match profile.engine {
        TtsEngineKind::Kokoro => &["pocket_juergen", "thorsten"],
        TtsEngineKind::Pocket => &["thorsten"],
        TtsEngineKind::Qwen3 => &["jonas", "thorsten"],
        TtsEngineKind::AudioCpp => &["pocket_juergen", "thorsten"],
        TtsEngineKind::Canora => &["thorsten"],
        TtsEngineKind::Piper => &["thorsten"],
    };
    let mut last_reason = reason.or_else(|| Some(format!("Profil {} nicht verfuegbar", profile.id)));
    for candidate_id in chain {
        if let Some(candidate) = profile_by_id(candidate_id) {
            if engine_allowed(performance_profile, candidate.engine) && profile_available(cfg, candidate) {
                let model_path = match candidate.engine {
                    TtsEngineKind::Kokoro => cfg.kokoro_model_dir().to_string_lossy().to_string(),
                    TtsEngineKind::Pocket => String::new(),
                    TtsEngineKind::Piper => piper_model_path(cfg, candidate)
                        .map(|p| p.to_string_lossy().to_string())
                        .unwrap_or_default(),
                    TtsEngineKind::Canora => cfg.canora_dir().to_string_lossy().to_string(),
                    TtsEngineKind::Qwen3 => cfg.qwen_model_dir().to_string_lossy().to_string(),
                    TtsEngineKind::AudioCpp => cfg.audio_cpp_repo_root().to_string_lossy().to_string(),
                };
                let mut resolved = resolved_from(cfg, candidate, model_path);
                resolved.requested_profile = if requested.is_empty() { "auto".to_string() } else { requested.to_string() };
                resolved.fallback_used = true;
                resolved.fallback_reason = last_reason.map(|r| format!("{r}; Fallback -> {}", candidate.id));
                return resolved;
            }
        }
    }
    // Even if files are missing, report the profile honestly (synthesis will fail
    // and the worker returns the concrete error).
    let mut resolved = resolved_from(cfg, profile, String::new());
    resolved.requested_profile = if requested.is_empty() { "auto".to_string() } else { requested.to_string() };
    resolved.fallback_used = true;
    resolved.fallback_reason = Some(format!(
        "{}; kein Piper-Fallback gefunden (V04/V01-Modelle pruefen)",
        last_reason.take().unwrap_or_default()
    ));
    resolved
}

// ------------------------------------------------------------------ prosody

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProsodyStyle {
    Neutral,
    Greeting,
    Humorous,
    Technical,
    Hardware,
    Long,
}

impl ProsodyStyle {
    pub fn as_str(&self) -> &'static str {
        match self {
            ProsodyStyle::Neutral => "neutral",
            ProsodyStyle::Greeting => "greeting",
            ProsodyStyle::Humorous => "humorous",
            ProsodyStyle::Technical => "technical",
            ProsodyStyle::Hardware => "hardware",
            ProsodyStyle::Long => "long",
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ProsodyPlan {
    pub style: ProsodyStyle,
    pub speed_scale: f32,
    pub pause_ms: u32,
}

fn contains_any(haystack: &str, needles: &[&str]) -> bool {
    needles.iter().any(|n| haystack.contains(n))
}

/// Deterministic, local prosody heuristic for a spoken sentence. It only
/// changes speed slightly and adds a short inter-sentence pause; it never
/// alters the wording. The router maps the style to Piper emotions and Qwen
/// instructions.
pub fn plan_prosody(sentence: &str, speech_text: &str, enabled: bool, base_pause_ms: u32) -> ProsodyPlan {
    if !enabled {
        return ProsodyPlan {
            style: ProsodyStyle::Neutral,
            speed_scale: 1.0,
            pause_ms: base_pause_ms,
        };
    }
    let lower = speech_text.to_lowercase();
    let trimmed = lower.trim_start();
    let hardware_terms = [
        "gpu", "cpu", "grafikkarte", "temperatur", "grad celsius", " °c", "watt", "mhz", "ghz",
        "vram", "arbeitsspeicher", "ram", "lüfter", "luefter", "auslastung", "prozent", "rpm",
        "millisekunden", "bilder pro sekunde", "system", "sensor",
    ];
    let greeting_terms = ["guten morgen", "guten tag", "guten abend", "hallo", "willkommen", "schön, dass", "schoen, dass"];
    let humor_terms = [
        "witz", "scherz", "lächel", "laechel", "humor", "ironisch", "urlaub gebucht", "haha",
        "😄", "😉", ";)",
    ];
    let technical_terms = [
        "architektur", "schnittstelle", "algorithmus", "protokoll", "berechnet", "vergleich",
        "millisekunden", "gigabyte", "megahertz", "funktioniert so", "erklärt", "erklaert",
    ];
    let style = if contains_any(&lower, &humor_terms) {
        ProsodyStyle::Humorous
    } else if contains_any(&lower, &greeting_terms) && trimmed.len() < 160 {
        ProsodyStyle::Greeting
    } else if contains_any(&lower, &hardware_terms) {
        ProsodyStyle::Hardware
    } else if contains_any(&lower, &technical_terms) || sentence.chars().count() > 180 {
        if sentence.chars().count() > 180 {
            ProsodyStyle::Long
        } else {
            ProsodyStyle::Technical
        }
    } else {
        ProsodyStyle::Neutral
    };
    let (speed_scale, pause_delta) = match style {
        ProsodyStyle::Greeting => (0.98, 50),
        ProsodyStyle::Humorous => (1.02, -25),
        ProsodyStyle::Technical => (0.96, 35),
        ProsodyStyle::Hardware => (0.98, 25),
        ProsodyStyle::Long => (0.97, 35),
        ProsodyStyle::Neutral => (1.0, 0),
    };
    let end = speech_text.trim_end().chars().last();
    let punct_delta = match end {
        Some('?') => 45,
        Some('!') => 20,
        Some(',') | Some(';') | Some(':') => 25,
        _ => 0,
    };
    let base = base_pause_ms as i32;
    let pause = (base + pause_delta + punct_delta).clamp(40, 600) as u32;
    ProsodyPlan {
        style,
        speed_scale,
        pause_ms: pause,
    }
}

/// Map a prosody style to a Piper speaker override for the emotional voice.
pub fn piper_emotion_speaker(style: &str) -> Option<i64> {
    match style {
        "humorous" => Some(0),  // amused
        "greeting" => Some(4),  // neutral
        "technical" | "hardware" | "long" | "neutral" => Some(4),
        _ => None,
    }
}

/// Map a prosody style to a German Qwen3-TTS instruction.
pub fn qwen_instruction(style: &str) -> &'static str {
    match style {
        "greeting" => "Sprich freundlich, warm und ruhig auf Deutsch.",
        "humorous" => "Sprich auf Deutsch mit einem leichten amüsierten, humorvollen Unterton.",
        "technical" => "Sprich auf Deutsch sachlich, klar und deutlich, mit ruhigem Tempo.",
        "hardware" => "Sprich auf Deutsch präzise und ruhig, Zahlen und Einheiten klar betont.",
        "long" => "Sprich auf Deutsch ruhig und gleichmäßig mit natürlichen Pausen.",
        _ => "Sprich auf Deutsch natürlich und freundlich.",
    }
}

/// V06B-HF01: pick the compatible faster 0.6B variant of the same local
/// voice reference for BALANCED. Returns None for profiles that already use
/// the smaller model or have no compatible pair.
fn choose_balanced_local_variant(requested: &str, model_rel: &str, fallback_profile: Option<&str>) -> Option<String> {
    let is_large = model_rel.contains("1.7") || model_rel == "qwen3-tts-1.7b-base";
    if !is_large {
        return None;
    }
    let explicit = fallback_profile
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string());
    let variant = explicit.or_else(|| {
        if requested.contains("qwen17") {
            Some(requested.replace("qwen17", "qwen06"))
        } else {
            None
        }
    })?;
    if variant == requested { None } else { Some(variant) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_profiles_are_licence_reviewed_and_unique() {
        let mut ids: Vec<&str> = PROFILES.iter().map(|p| p.id).collect();
        ids.sort();
        ids.dedup();
        assert_eq!(ids.len(), PROFILES.len());
        assert!(PROFILES.len() >= 5);
        for p in PROFILES {
            assert!(!p.license.is_empty());
            assert!(!p.description.is_empty());
            assert!(p.qwen_speaker.is_none() || p.engine == TtsEngineKind::Qwen3);
        }
        assert_eq!(profile_by_id("thorsten").unwrap().engine, TtsEngineKind::Piper);
        assert_eq!(profile_by_id("jonas").unwrap().engine, TtsEngineKind::Canora);
        assert_eq!(profile_by_id("qwen_ryan").unwrap().engine, TtsEngineKind::Qwen3);
        assert!(is_known_profile_or_auto("auto"));
        assert!(!is_known_profile_or_auto("unbekannt"));
    }

    #[test]
    fn prosody_classifies_situations_and_pauses() {
        let greet = plan_prosody("Guten Abend, Owner.", "Guten Abend, Owner.", true, 130);
        assert_eq!(greet.style, ProsodyStyle::Greeting);
        assert!(greet.pause_ms > 130);
        let humor = plan_prosody("Sie hätte Urlaub gebucht.", "Sie hätte Urlaub gebucht.", true, 130);
        assert_eq!(humor.style, ProsodyStyle::Humorous);
        assert!(humor.speed_scale > 1.0);
        let hw = plan_prosody("Die GPU läuft bei 51 °C.", "Die G P U läuft bei 51 °C.", true, 130);
        assert_eq!(hw.style, ProsodyStyle::Hardware);
        let tech = plan_prosody("Die Architektur berechnet Werte.", "Die Architektur berechnet Werte.", true, 130);
        assert_eq!(tech.style, ProsodyStyle::Technical);
        assert!(tech.speed_scale < 1.0);
        let neutral = plan_prosody("Alles klar.", "Alles klar.", true, 130);
        assert_eq!(neutral.style, ProsodyStyle::Neutral);
        let off = plan_prosody("Guten Abend.", "Guten Abend.", false, 0);
        assert_eq!(off.pause_ms, 0);
        assert_eq!(piper_emotion_speaker("humorous"), Some(0));
        assert!(qwen_instruction("greeting").contains("Deutsch"));
    }

    #[test]
    fn balanced_local_profile_uses_paired_smaller_model_of_same_voice() {
        assert_eq!(
            choose_balanced_local_variant("vs_assistent_qwen17", "qwen3-tts-1.7b-base", Some("vs_assistent_qwen06")),
            Some("vs_assistent_qwen06".to_string())
        );
        assert_eq!(
            choose_balanced_local_variant("vs_assistent_qwen17", "qwen3-tts-1.7b-base", Some("  ")),
            Some("vs_assistent_qwen06".to_string())
        );
        assert_eq!(choose_balanced_local_variant("vs_assistent_qwen06", "qwen3-tts-0.6b-base", Some("x")), None);
        assert_eq!(choose_balanced_local_variant("custom_voice", "qwen3-tts-1.7b-base", None), None);
        assert_eq!(choose_balanced_local_variant("qwen17_jarvis", "qwen3-tts-1.7b-base", None), Some("qwen06_jarvis".to_string()));
    }
}

