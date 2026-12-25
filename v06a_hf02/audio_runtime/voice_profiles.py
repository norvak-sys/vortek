"""Voice Profile System (first speech-neutral contract, V06P preparation).

Profiles reference a local reference id only. Audio files and personal
transcripts stay in ``~/.ferrum/v06a_hf01/reference`` (or another local
directory); they are never copied into the repository.
"""

from __future__ import annotations

import hashlib
import json
import os
from pathlib import Path
from typing import Any

from .contracts import ValidationError, VoiceProfile
from .model_catalog import runtime_root


def local_reference_dir() -> Path:
    env = os.environ.get("FERRUM_V06A_HF01_REFERENCE_DIR")
    if env:
        return Path(env)
    return Path.home() / ".ferrum" / "v06a_hf01" / "reference"


def profile_registry_path() -> Path:
    env = os.environ.get("FERRUM_V06A_HF02_PROFILES")
    if env:
        return Path(env)
    return runtime_root() / "voice_profiles.json"


def voice_library_path() -> Path:
    """Local VoiceStudio-imported voice library (outside Git)."""
    env = os.environ.get("FERRUM_V06B_VOICE_LIBRARY")
    if env:
        return Path(env)
    return Path.home() / ".ferrum" / "v06b" / "voice_library" / "voice_library.json"


def load_voice_library() -> dict[str, Any]:
    path = voice_library_path()
    if not path.is_file():
        return {}
    try:
        data = json.loads(path.read_text(encoding="utf-8"))
    except Exception:
        return {}
    return data if isinstance(data, dict) else {}


_LOCAL_REFS = {
    "own_voice_ref15": {
        "audio": "own_voice_ref15.wav",
        "transcript": "own_voice_ref15.txt",
        "description": "Authorized own voice reference, 15.4 s, 24 kHz mono PCM16, from V06A-HF01 (local only).",
        "sha256": "8f6fc0d8d0d9a6f5ada7e634a330e33a2f6b566bbe951a5584b559f54e4936bb",
        "provenance": "V06A-HF01 reference derivative from own recording profile01.webm (see REFERENZHERKUNFT.md).",
        "usage_clearance": "local-research-personal-tests",
    },
    "own_voice_25s": {
        "audio": "own_voice_25s.wav",
        "transcript": "own_voice_25s.txt",
        "description": "Full 25.98 s authorized own voice reference (local only).",
        "sha256": "4404b06dd3c3abfb01b2092489bcfde9c05b8b75fab8da3b3a8d86a23aa595dc",
        "provenance": "V06A-HF01 reference derivative (see REFERENZHERKUNFT.md).",
        "usage_clearance": "local-research-personal-tests",
    },
}


def resolve_reference(local_reference_id: str) -> dict[str, Any]:
    """Resolve a local reference id to a path and transcript.

    Refuses to return data when the audio file is missing. The transcript is
    read from the local sidecar text file, not from the repository.
    """
    # V06B: local voice library references are supplied by
    # ~/.ferrum/v06b/voice_library/voice_library.json (outside Git); no personal path lives
    # in this repository. The original V06A-HF01 references stay available.
    library = load_voice_library()
    local_refs = library.get("references") or {}
    if local_reference_id in _LOCAL_REFS:
        ref = _LOCAL_REFS[local_reference_id]
        base = local_reference_dir()
        audio = base / ref["audio"]
        transcript_path = base / ref["transcript"]
        if not audio.is_file():
            raise ValidationError(
                f"local reference audio not found: {audio}",
                details={"local_reference_id": local_reference_id},
            )
        transcript = transcript_path.read_text(encoding="utf-8").strip() if transcript_path.is_file() else ""
        return {
            "local_reference_id": local_reference_id,
            "audio_path": str(audio),
            "transcript": transcript,
            "sha256": ref["sha256"],
            "provenance": ref["provenance"],
            "usage_clearance": ref["usage_clearance"],
            "description": ref["description"],
        }
    ref = local_refs.get(local_reference_id) if isinstance(local_refs, dict) else None
    if not isinstance(ref, dict):
        known = sorted(set(_LOCAL_REFS) | (set(local_refs) if isinstance(local_refs, dict) else set()))
        raise ValidationError(
            f"unknown local reference id: {local_reference_id!r}",
            details={"known": known},
        )
    audio = Path(str(ref.get("audio_path") or ""))
    if not audio.is_file():
        raise ValidationError(
            f"local reference audio not found: {audio}",
            details={"local_reference_id": local_reference_id},
        )
    expected_sha = str(ref.get("sha256") or "").lower()
    if expected_sha:
        actual_sha = hashlib.sha256(audio.read_bytes()).hexdigest().lower()
        if actual_sha != expected_sha:
            raise ValidationError(
                f"local reference checksum mismatch: {local_reference_id}",
                details={"local_reference_id": local_reference_id, "expected": expected_sha, "actual": actual_sha},
            )
    transcript = str(ref.get("transcript") or "")
    if not transcript:
        transcript_path = Path(str(ref.get("transcript_path") or ""))
        transcript = transcript_path.read_text(encoding="utf-8").strip() if transcript_path.is_file() else ""
    return {
        "local_reference_id": local_reference_id,
        "audio_path": str(audio),
        "transcript": transcript,
        "sha256": str(ref.get("sha256") or ""),
        "provenance": str(ref.get("provenance") or ""),
        "usage_clearance": str(ref.get("usage_clearance") or "local-research-personal-tests"),
        "description": str(ref.get("description") or ""),
    }


def builtin_profiles() -> dict[str, VoiceProfile]:
    common = {
        "backend": "auto",
        "local_reference_id": "own_voice_ref15",
        "reference_transcript": "",
        "language": "de",
        "provenance": "Built-in V06A-HF02 runtime profile; local own-voice reference resolved at runtime.",
        "usage_clearance": "local-research-personal-tests",
    }
    profiles = [
        VoiceProfile(
            profile_id="jarvis-qwen17-base",
            display_name="Jarvis (Qwen3-TTS 1.7B Base, Referenzklon)",
            engine="qwen3_tts",
            model="qwen17-base",
            model_version="Qwen3-TTS-12Hz-1.7B-Base Q8_0",
            quantization="Q8_0",
            fallback_profile="jarvis-omni-q8",
            resource_need={"vram_mb": 3600, "ram_mb": 2200},
            **common,
        ),
        VoiceProfile(
            profile_id="jarvis-qwen06-base",
            display_name="Jarvis (Qwen3-TTS 0.6B Base, Referenzklon)",
            engine="qwen3_tts",
            model="qwen06-base",
            model_version="Qwen3-TTS-12Hz-0.6B-Base Q8_0",
            quantization="Q8_0",
            fallback_profile="jarvis-pocket-de",
            resource_need={"vram_mb": 2200, "ram_mb": 1500},
            **common,
        ),
        VoiceProfile(
            profile_id="jarvis-omni-q8",
            display_name="Jarvis (OmniVoice Q8_0, Referenzklon)",
            engine="omnivoice",
            model="omni-q8",
            model_version="OmniVoice Q8_0",
            quantization="Q8_0",
            fallback_profile="jarvis-pocket-de",
            resource_need={"vram_mb": 1200, "ram_mb": 1500},
            **common,
        ),
        VoiceProfile(
            profile_id="jarvis-omni-q4",
            display_name="Jarvis (OmniVoice Q4_K, Referenzklon)",
            engine="omnivoice",
            model="omni-q4",
            model_version="OmniVoice Q4_K GGUF (audio.cpp converter)",
            quantization="Q4_K",
            fallback_profile="jarvis-pocket-de",
            resource_need={"vram_mb": 1000, "ram_mb": 1500},
            **common,
        ),
        VoiceProfile(
            profile_id="jarvis-chatterbox-multi",
            display_name="Jarvis (Chatterbox Multilingual Q8_0, Referenzklon)",
            engine="chatterbox",
            model="chatterbox-multi",
            model_version="Chatterbox Multilingual T3 v2 (audio.cpp)",
            quantization="Q8_0",
            fallback_profile="jarvis-pocket-de",
            resource_need={"vram_mb": 2400, "ram_mb": 1800},
            **common,
        ),
        VoiceProfile(
            profile_id="jarvis-pocket-de",
            display_name="Jarvis (PocketTTS DE Q8_0, CPU-Fallback)",
            engine="pocket_tts",
            model="pocket-de",
            model_version="PocketTTS German Q8_0",
            quantization="Q8_0",
            local_reference_id="own_voice_ref15",
            reference_transcript="",
            language="de",
            backend="auto",
            provenance="Built-in V06A-HF02 fallback profile; local own-voice reference resolved at runtime.",
            usage_clearance="local-research-personal-tests",
            resource_need={"vram_mb": 0, "ram_mb": 700},
        ),
        VoiceProfile(
            profile_id="jarvis-kokoro",
            display_name="Jarvis (Kokoro 82M Q8_0, CPU-Fallback EN)",
            engine="kokoro_tts",
            model="kokoro",
            model_version="Kokoro-82M Q8_0",
            quantization="Q8_0",
            local_reference_id="",
            reference_transcript="",
            language="en",
            backend="auto",
            fallback_profile="",
            provenance="Built-in V06A-HF02 emergency fallback; no German in catalog.",
            usage_clearance="local-research-personal-tests",
            resource_need={"vram_mb": 0, "ram_mb": 600},
        ),
    ]
    return {p.profile_id: p for p in profiles}


class VoiceProfileStore:
    """Local store; keeps user profiles outside Git."""

    def __init__(self, path: Path | None = None):
        self.path = path or profile_registry_path()
        self._builtin = builtin_profiles()
        self._library: dict[str, VoiceProfile] = {}
        self._custom: dict[str, VoiceProfile] = {}
        self.load()

    def load(self) -> None:
        library = load_voice_library()
        self._library = {
            k: VoiceProfile.from_dict(v)
            for k, v in (library.get("profiles") or {}).items()
            if isinstance(v, dict)
        }
        if self.path.is_file():
            data = json.loads(self.path.read_text(encoding="utf-8"))
            self._custom = {
                k: VoiceProfile.from_dict(v) for k, v in (data.get("profiles") or {}).items()
            }
        else:
            self._custom = {}

    def save(self) -> None:
        self.path.parent.mkdir(parents=True, exist_ok=True)
        payload = {
            "contract": "ferrum.voice_profiles.v1",
            "note": "Local runtime profile registry, not for Git; references stay local.",
            "profiles": {k: v.to_dict() for k, v in self._custom.items()},
        }
        self.path.write_text(json.dumps(payload, ensure_ascii=False, indent=2), encoding="utf-8")

    def all(self) -> dict[str, VoiceProfile]:
        merged = dict(self._builtin)
        merged.update(self._library)
        merged.update(self._custom)
        return merged

    def get(self, profile_id: str) -> VoiceProfile:
        profiles = self.all()
        if profile_id not in profiles:
            raise ValidationError(f"unknown voice profile: {profile_id!r}")
        return profiles[profile_id]

    def put(self, profile: VoiceProfile) -> None:
        profile.assert_valid()
        self._custom[profile.profile_id] = profile
        self.save()

    def delete(self, profile_id: str) -> bool:
        if profile_id in self._custom:
            del self._custom[profile_id]
            self.save()
            return True
        return False
