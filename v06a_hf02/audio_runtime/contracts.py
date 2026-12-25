"""Language-neutral data contracts for the Unified Audio Runtime."""

from __future__ import annotations

import base64
import time
import uuid
from dataclasses import dataclass, field, asdict
from typing import Any, Optional

PCM_FORMAT = "pcm_s16le"
STREAM_CONTRACT_VERSION = "ferrum.audio.stream.v1"
VOICE_PROFILE_CONTRACT_VERSION = "ferrum.voice_profile.v1"


class RuntimeErrorBase(Exception):
    """Base error with a stable machine-readable code."""

    code = "runtime_error"

    def __init__(self, message: str, *, details: dict[str, Any] | None = None):
        super().__init__(message)
        self.message = message
        self.details = details or {}

    def to_dict(self) -> dict[str, Any]:
        return {"code": self.code, "message": self.message, "details": self.details}


class AudioRuntimeError(RuntimeErrorBase):
    code = "audio_runtime_error"


class ResourceError(AudioRuntimeError):
    code = "resource_error"


class WorkerError(AudioRuntimeError):
    code = "worker_error"


class CancelledError(AudioRuntimeError):
    code = "cancelled"


class ValidationError(AudioRuntimeError):
    code = "validation_error"


@dataclass(frozen=True)
class AudioFormat:
    sample_rate: int = 24000
    channels: int = 1
    sample_format: str = PCM_FORMAT

    @property
    def bytes_per_frame(self) -> int:
        return 2 * self.channels

    def frames_to_ms(self, samples: int) -> float:
        if self.sample_rate <= 0:
            return 0.0
        return samples * 1000.0 / self.sample_rate

    def pcm_bytes_to_ms(self, nbytes: int) -> float:
        frames = nbytes / max(1, self.bytes_per_frame)
        return frames * 1000.0 / self.sample_rate

    def to_dict(self) -> dict[str, Any]:
        return asdict(self)


@dataclass
class ModelDescriptor:
    """A locally available model known to the runtime."""

    model_id: str
    family: str
    task: str
    mode: str
    path: str
    backend_support: list[str]
    sample_rate: int
    quantization: str
    license: str
    commercial_use: str
    source: str
    streaming_kind: str = "offline"
    languages: list[str] = field(default_factory=list)
    session_options: dict[str, Any] = field(default_factory=dict)
    request_defaults: dict[str, Any] = field(default_factory=dict)
    default_voice_preset: dict[str, Any] = field(default_factory=dict)
    estimate_vram_mb: int = 0
    estimate_ram_mb: int = 0
    notes: str = ""

    def to_dict(self) -> dict[str, Any]:
        return asdict(self)


@dataclass
class StreamEvent:
    """One event of the unified streaming contract.

    Fields cover the required contract: session and utterance ids, sequence,
    PCM format/sample rate, timestamps, audio, cancellation/final markers and
    error state. ``pcm`` is bytes in-process; ``to_public_dict`` base64-encodes
    it for HTTP/SSE transport.
    """

    type: str  # start | delta | done | cancelled | error
    session_id: str
    utterance_id: str
    seq: int
    timestamp_ms: float
    audio_format: AudioFormat
    pcm: bytes = b""
    audio_ms: float = 0.0
    is_final: bool = False
    error: Optional[dict[str, Any]] = None
    meta: dict[str, Any] = field(default_factory=dict)
    contract: str = STREAM_CONTRACT_VERSION

    def to_public_dict(self) -> dict[str, Any]:
        out: dict[str, Any] = {
            "contract": self.contract,
            "type": self.type,
            "session_id": self.session_id,
            "utterance_id": self.utterance_id,
            "seq": self.seq,
            "timestamp_ms": round(self.timestamp_ms, 3),
            "audio_format": self.audio_format.to_dict(),
            "audio_ms": round(self.audio_ms, 3),
            "is_final": self.is_final,
            "meta": self.meta,
        }
        if self.pcm:
            out["audio_b64"] = base64.b64encode(self.pcm).decode("ascii")
            out["bytes"] = len(self.pcm)
        if self.error is not None:
            out["error"] = self.error
        return out


@dataclass
class VoiceProfile:
    """Speech-neutral voice profile contract (V06P preparation)."""

    profile_id: str
    display_name: str
    engine: str
    model: str
    model_version: str = ""
    quantization: str = ""
    backend: str = "auto"
    local_reference_id: str = ""
    reference_transcript: str = ""
    language: str = "de"
    design_params: dict[str, Any] = field(default_factory=dict)
    seed: Optional[int] = None
    speed: float = 1.0
    style_params: dict[str, Any] = field(default_factory=dict)
    resource_need: dict[str, Any] = field(default_factory=dict)
    fallback_profile: str = ""
    provenance: str = ""
    usage_clearance: str = ""
    contract: str = VOICE_PROFILE_CONTRACT_VERSION

    def to_dict(self) -> dict[str, Any]:
        return asdict(self)

    @classmethod
    def from_dict(cls, data: dict[str, Any]) -> "VoiceProfile":
        allowed = {f.name for f in cls.__dataclass_fields__.values()}  # type: ignore[attr-defined]
        filtered = {k: v for k, v in data.items() if k in allowed}
        return cls(**filtered)

    def validate(self) -> list[str]:
        errors: list[str] = []
        if not self.profile_id or not self.profile_id.replace("_", "").replace("-", "").isalnum():
            errors.append("profile_id must be a non-empty identifier")
        if not self.display_name:
            errors.append("display_name is required")
        if not self.engine:
            errors.append("engine is required")
        if not self.model:
            errors.append("model is required")
        if not self.local_reference_id and self.engine not in ("pocket_tts", "kokoro_tts", "qwen3_tts_design"):
            errors.append("local_reference_id is required for cloning profiles")
        if self.speed <= 0 or self.speed > 3:
            errors.append("speed must be in (0, 3]")
        if not self.usage_clearance:
            errors.append("usage_clearance is required (local-test / commercial / restricted)")
        if not self.provenance:
            errors.append("provenance is required")
        return errors

    def assert_valid(self) -> None:
        errors = self.validate()
        if errors:
            raise ValidationError("invalid voice profile: " + "; ".join(errors))


def new_id(prefix: str) -> str:
    return f"{prefix}_{uuid.uuid4().hex[:12]}"


def now_ms(start: float | None = None) -> float:
    if start is None:
        return time.perf_counter() * 1000.0
    return (time.perf_counter() - start) * 1000.0
