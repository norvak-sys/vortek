//! V04D adaptive voice performance profiles and GPU/VRAM coordination.
//!
//! The voice engine must not compete uncontrolled with E05 local language
//! models or games for VRAM. Profiles map to allowed TTS engines, chunk sizes
//! and GPU usage. A NVIDIA VRAM guard checks free memory before the optional
//! GPU engine is used; otherwise the router falls back to CPU synthesis.

use crate::voice_profiles::TtsEngineKind;
use serde::{Deserialize, Serialize};
use std::sync::Mutex;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PerformanceProfile {
    Quality,
    Balanced,
    Gaming,
    Eco,
}

impl PerformanceProfile {
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_lowercase().as_str() {
            "quality" | "qualitaet" | "qualität" => Some(PerformanceProfile::Quality),
            "balanced" | "ausgeglichen" => Some(PerformanceProfile::Balanced),
            "gaming" => Some(PerformanceProfile::Gaming),
            "eco" => Some(PerformanceProfile::Eco),
            _ => None,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            PerformanceProfile::Quality => "quality",
            PerformanceProfile::Balanced => "balanced",
            PerformanceProfile::Gaming => "gaming",
            PerformanceProfile::Eco => "eco",
        }
    }

    pub fn label(&self) -> &'static str {
        match self {
            PerformanceProfile::Quality => "Qualität",
            PerformanceProfile::Balanced => "Ausgeglichen",
            PerformanceProfile::Gaming => "Gaming",
            PerformanceProfile::Eco => "Ressourcenschonend",
        }
    }
}

impl Default for PerformanceProfile {
    fn default() -> Self {
        PerformanceProfile::Balanced
    }
}

pub fn is_known_profile(value: &str) -> bool {
    PerformanceProfile::parse(value).is_some()
}

#[derive(Debug, Clone, Serialize)]
pub struct PerformancePlan {
    pub profile: PerformanceProfile,
    pub label: String,
    pub allowed_engines: Vec<String>,
    pub allow_gpu: bool,
    pub first_chunk_chars: usize,
    pub max_chunk_chars: usize,
    pub qwen_idle_unload_ms: u64,
    pub min_free_vram_mb: u64,
    pub description: String,
}

pub fn plan(profile: PerformanceProfile, configured_min_free_vram_mb: u64, max_chars: usize) -> PerformancePlan {
    let min_vram = configured_min_free_vram_mb.max(512);
    let (allowed, allow_gpu, first, max, idle, desc) = match profile {
        PerformanceProfile::Quality => (
            vec![TtsEngineKind::AudioCpp, TtsEngineKind::Kokoro, TtsEngineKind::Pocket, TtsEngineKind::Qwen3, TtsEngineKind::Canora, TtsEngineKind::Piper],
            true,
            110,
            max_chars.clamp(120, 260),
            60_000,
            "Maximale Sprachqualität: Qwen3-TTS 1.7B Base via audio.cpp (natives Streaming, eigene Referenz), sonst Pocket/Canora/Piper.",
        ),
        PerformanceProfile::Balanced => (
            vec![TtsEngineKind::AudioCpp, TtsEngineKind::Kokoro, TtsEngineKind::Pocket, TtsEngineKind::Canora, TtsEngineKind::Piper],
            true,
            64,
            max_chars.clamp(120, 200),
            60_000,
            "Ausgewogen: Qwen3-TTS 0.6B Base via audio.cpp (natives Streaming, eigene Referenz), sonst Kokoro/Pocket auf CPU, Canora/Piper als Fallback.",
        ),
        PerformanceProfile::Gaming => (
            vec![TtsEngineKind::Pocket, TtsEngineKind::Piper],
            false,
            56,
            max_chars.clamp(96, 160),
            0,
            "Gaming: PocketTTS auf CPU (kein zusätzlicher GPU-VRAM), audio.cpp/CUDA-Worker werden entladen, Piper als Fallback.",
        ),
        PerformanceProfile::Eco => (
            vec![TtsEngineKind::Pocket, TtsEngineKind::Piper],
            false,
            64,
            max_chars.clamp(120, 180),
            0,
            "Ressourcenschonend: CPU-Betrieb mit Lazy Loading und Idle Unload (Piper Standard, Pocket optional), audio.cpp/CUDA entladen.",
        ),
    };
    PerformancePlan {
        profile,
        label: profile.label().to_string(),
        allowed_engines: allowed.iter().map(|e| e.as_str().to_string()).collect(),
        allow_gpu,
        first_chunk_chars: first,
        max_chunk_chars: max,
        qwen_idle_unload_ms: idle,
        min_free_vram_mb: min_vram,
        description: desc.to_string(),
    }
}

pub fn first_chunk_limit(profile: PerformanceProfile, configured: usize) -> usize {
    let plan_first = match profile {
        PerformanceProfile::Quality => 110,
        PerformanceProfile::Balanced => 64,
        PerformanceProfile::Gaming => 56,
        PerformanceProfile::Eco => 64,
    };
    if configured == 0 {
        plan_first
    } else {
        configured.min(plan_first)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VramInfo {
    pub free_mb: u64,
    pub total_mb: u64,
    pub used_mb: u64,
}

/// Parse one `nvidia-smi --query-gpu=memory.free,memory.total --format=csv,noheader,nounits`
/// line (e.g. `5740, 10240`).
pub fn parse_vram_csv(text: &str) -> Option<VramInfo> {
    let line = text.lines().find(|l| !l.trim().is_empty())?;
    let mut parts = line.split(',').map(|p| p.trim().parse::<u64>().ok());
    let free = parts.next()??;
    let total = parts.next()??;
    Some(VramInfo {
        free_mb: free,
        total_mb: total,
        used_mb: total.saturating_sub(free),
    })
}

static VRAM_CACHE: Mutex<Option<(Instant, Option<VramInfo>)>> = Mutex::new(None);

pub fn query_vram_cached() -> Option<VramInfo> {
    if let Ok(guard) = VRAM_CACHE.lock() {
        if let Some((at, info)) = guard.as_ref() {
            if at.elapsed() < Duration::from_secs(3) {
                return info.clone();
            }
        }
    }
    let fresh = query_vram_uncached();
    if let Ok(mut guard) = VRAM_CACHE.lock() {
        *guard = Some((Instant::now(), fresh.clone()));
    }
    fresh
}

pub fn query_vram_uncached() -> Option<VramInfo> {
    let mut cmd = std::process::Command::new("nvidia-smi");
    cmd.args([
        "--query-gpu=memory.free,memory.total",
        "--format=csv,noheader,nounits",
    ]);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW
    }
    let output = cmd.output().ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    parse_vram_csv(&text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profiles_parse_and_map_engines() {
        assert_eq!(PerformanceProfile::parse("QUALITY"), Some(PerformanceProfile::Quality));
        assert_eq!(PerformanceProfile::parse("balanced"), Some(PerformanceProfile::Balanced));
        assert_eq!(PerformanceProfile::parse("Gaming"), Some(PerformanceProfile::Gaming));
        assert_eq!(PerformanceProfile::parse("eco"), Some(PerformanceProfile::Eco));
        assert_eq!(PerformanceProfile::parse("turbo"), None);
        assert!(is_known_profile("quality"));
        let q = plan(PerformanceProfile::Quality, 2000, 220);
        assert!(q.allow_gpu);
        assert!(q.allowed_engines.contains(&"qwen3".to_string()));
        assert!(q.allowed_engines.contains(&"audiocpp".to_string()));
        assert_eq!(q.qwen_idle_unload_ms, 60_000);
        // V06B: BALANCED uses Qwen3-TTS 0.6B Base via audio.cpp on CUDA.
        let b = plan(PerformanceProfile::Balanced, 2000, 220);
        assert!(b.allow_gpu);
        assert!(b.allowed_engines.contains(&"canora".to_string()));
        assert!(b.allowed_engines.contains(&"audiocpp".to_string()));
        assert!(b.allowed_engines.contains(&"pocket".to_string()));
        assert!(!b.allowed_engines.contains(&"qwen3".to_string()));
        let g = plan(PerformanceProfile::Gaming, 2000, 220);
        assert!(!g.allow_gpu);
        assert!(g.allowed_engines.contains(&"pocket".to_string()));
        assert!(g.allowed_engines.contains(&"piper".to_string()));
        assert!(!g.allowed_engines.contains(&"audiocpp".to_string()));
        assert!(g.max_chunk_chars <= 160);
        let e = plan(PerformanceProfile::Eco, 2000, 220);
        assert!(e.allowed_engines.contains(&"pocket".to_string()));
        assert!(e.allowed_engines.contains(&"piper".to_string()));
        assert!(!e.allowed_engines.contains(&"audiocpp".to_string()));
        assert_eq!(first_chunk_limit(PerformanceProfile::Balanced, 220), 64);
        assert_eq!(first_chunk_limit(PerformanceProfile::Balanced, 0), 64);
        assert_eq!(first_chunk_limit(PerformanceProfile::Balanced, 40), 40);
    }

    #[test]
    fn vram_csv_parsing_is_tolerant() {
        let info = parse_vram_csv("5740, 10240\n").unwrap();
        assert_eq!(info.free_mb, 5740);
        assert_eq!(info.total_mb, 10240);
        assert_eq!(info.used_mb, 4500);
        assert!(parse_vram_csv("").is_none());
        assert!(parse_vram_csv("N/A, 10240").is_none());
    }
}
