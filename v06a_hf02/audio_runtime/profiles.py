"""Operating profiles for resource coordination."""

from __future__ import annotations

from dataclasses import dataclass, asdict
from typing import Any


@dataclass(frozen=True)
class OperatingProfile:
    name: str
    description: str
    allow_gpu: bool
    backends: tuple[str, ...]
    max_loaded_models: int
    idle_unload_ms: int
    max_audio_vram_mb: int
    reserve_ram_mb: int
    allowed_tts_models: tuple[str, ...]
    preferred_tts_models: tuple[str, ...]
    pause_background: bool = False
    priority: int = 0

    def to_dict(self) -> dict[str, Any]:
        d = asdict(self)
        d["backends"] = list(self.backends)
        d["allowed_tts_models"] = list(self.allowed_tts_models)
        d["preferred_tts_models"] = list(self.preferred_tts_models)
        return d


# Model ids used below are defined in model_catalog.py.
OPERATING_PROFILES: dict[str, OperatingProfile] = {
    "eco": OperatingProfile(
        name="eco",
        description="Low resource use; CPU only, small fallback models, no resident GPU models.",
        allow_gpu=False,
        backends=("cpu",),
        max_loaded_models=1,
        idle_unload_ms=15000,
        max_audio_vram_mb=0,
        reserve_ram_mb=1024,
        allowed_tts_models=("pocket-de", "kokoro"),
        preferred_tts_models=("pocket-de", "kokoro"),
        pause_background=True,
        priority=1,
    ),
    "balanced": OperatingProfile(
        name="balanced",
        description="Good quality, CUDA with CPU fallback, parallel with local brain, adaptive admission.",
        allow_gpu=True,
        backends=("cuda", "cpu"),
        max_loaded_models=1,
        idle_unload_ms=45000,
        max_audio_vram_mb=4500,
        reserve_ram_mb=2048,
        allowed_tts_models=("qwen17-base", "qwen06-base", "omni-q8", "omni-q4", "chatterbox-multi", "pocket-de", "kokoro"),
        preferred_tts_models=("qwen17-base", "omni-q8", "omni-q4", "qwen06-base"),
        pause_background=False,
        priority=2,
    ),
    "quality": OperatingProfile(
        name="quality",
        description="Highest available quality; larger models and longer answers are allowed.",
        allow_gpu=True,
        backends=("cuda", "cpu"),
        max_loaded_models=1,
        idle_unload_ms=60000,
        max_audio_vram_mb=8500,
        reserve_ram_mb=2048,
        allowed_tts_models=("qwen17-base", "qwen06-base", "omni-q8", "omni-q4", "chatterbox-multi", "pocket-de", "kokoro"),
        preferred_tts_models=("qwen17-base", "omni-q8", "omni-q4", "chatterbox-multi"),
        pause_background=False,
        priority=3,
    ),
    "gaming": OperatingProfile(
        name="gaming",
        description="No additional GPU-resident audio models; background work paused; CPU fallbacks only.",
        allow_gpu=False,
        backends=("cpu",),
        max_loaded_models=1,
        idle_unload_ms=1000,
        max_audio_vram_mb=0,
        reserve_ram_mb=1024,
        allowed_tts_models=("pocket-de", "kokoro"),
        preferred_tts_models=("pocket-de", "kokoro"),
        pause_background=True,
        priority=0,
    ),
}


def get_profile(name: str) -> OperatingProfile:
    key = (name or "").strip().lower()
    if key not in OPERATING_PROFILES:
        raise ValueError(f"unknown operating profile: {name!r}")
    return OPERATING_PROFILES[key]


def profile_names() -> list[str]:
    return list(OPERATING_PROFILES)
