"""VORTEK GPU resource coordination and adaptive model residency.

This module extends the existing ``ResourceCoordinator`` and ``OllamaClient``
instead of starting a second runtime.  It adds:

- a dynamic VRAM budget with a configurable safety reserve,
- coordinated residency for LLM, STT and TTS workloads (reusing the existing
  ResourceLease mechanism),
- demand-driven Ollama unload only after a confirmed inference end and only for
  models owned/managed by VORTEK,
- explicit opt-in strategies for smaller local LLMs and partial CPU offload,
- TTS lifecycle tracking from the existing ``ferrum.voice.v1`` events,
- a read-only VRAM criterion for the future HYBRID routing decision.

No cloud provider is called or selected here.  Foreign processes and models
that are not managed/owned by VORTEK are never stopped or unloaded.
"""

from __future__ import annotations

import sys
import json
import math
import os
import threading
import time
import urllib.error
import urllib.request
from collections import deque
from dataclasses import dataclass, field
from typing import Any, Mapping
from urllib.parse import urlsplit

# Measured on the target RTX 3080 (10,240 MiB total):
#   desktop baseline after Ollama unload: 1,671 MiB
#   qwen3:8b loaded: 7,198 MiB  -> difference 5,527 MiB
#   Qwen3-TTS 1.7B: about 3,600 MiB
# These are defaults only and can be overridden explicitly by configuration.
DEFAULT_MODEL_VRAM_MB: dict[str, int] = {
    "qwen3:8b": 5527,
    "gemma2:9b": 6800,
    "ferrum-qwen:4b": 3500,
    "qwen3-tts-1.7b": 3600,
    "qwen3-tts-0.6b": 2200,
    "stt-de": 0,
}

DEFAULT_SAFETY_RESERVE_MB = 1024
# The catalog holds what a TTS model occupies while resident. Speaking needs more: in the CA08 live series
# (24.12.2026, 24 turns) used VRAM swung between 8360 and 9339 MiB with a fixed LLM loaded. Attributed to
# TTS by exclusion - per-process VRAM is not readable under Windows - so this is an estimate, not a bound.
DEFAULT_TTS_INFERENCE_HEADROOM_MB = 1000
DEFAULT_TTS_MODEL = "qwen3-tts-1.7b"
DEFAULT_STT_MODEL = "stt-de"
# RD03 admission profile (measured RTX 3080, 10240 MiB total, reserve 1024 MiB):
#   cuda_perf:          24-turn peak TTS increment 3822 MiB (T20, 9179-5357),
#                       cold-start peak 3830 MiB, growth 450-666 MiB over one
#                       sidecar lifetime.  Safety uplift 178 MiB (~4.7%) covers
#                       cold start + measurement spread -> 4000 MiB.
#   cuda_perf+windowed: 24-turn TTS increment 2410-2455 MiB steady/peak
#                       (5-turn peak 2456 MiB), lifetime growth <=47 MiB.
#                       145 MiB uplift (~5.9%) covers spread + cold start ->
#                       2600 MiB.  The measured 2455 MiB is deliberately not
#                       used as a guaranteed upper bound.
# Unknown/unrecognized decoder profiles are conservative (highest budget).
DEFAULT_TTS_DECODER_PROFILE = "cuda_perf"
TTS_DECODER_PROFILE_VRAM_MB: dict[str, int] = {
    "cuda_perf": 4000,
    "windowed": 2600,
}
_TTS_DECODER_PROFILE_ALIASES: dict[str, str] = {
    "cuda_perf": "cuda_perf",
    "windowed": "windowed",
    "cuda_perf+windowed": "windowed",
    "cuda_perf_windowed": "windowed",
}
TTS_UNKNOWN_DECODER_PROFILE = "unknown"
DEFAULT_TTS_IDLE_UNLOAD_MS = 60_000
DEFAULT_TTS_RESERVATION_TTL_SEC = 180
DEFAULT_TTS_STATUS_RECOVERY_SEC = 5
DEFAULT_MODEL_LAYERS = 32
_LOOPBACK_HOSTS = ("127.0.0.1", "localhost", "::1")
_BOOL_TRUE = ("1", "true", "yes", "on")
_BOOL_FALSE = ("0", "false", "no", "off")
_MAX_DECISIONS = 100

DEFAULT_MODEL_VRAM_MB_LAYERS: dict[str, int] = {
    "qwen3:8b": 32,
    "gemma2:9b": 42,
    "ferrum-qwen:4b": 32,
}

_SENSITIVE_LOG_KEYS = frozenset(
    {"token", "authorization", "prompt", "text", "api_key", "lease_id", "fencing_token", "detail"}
)


def _sanitize_for_log(value: Any, depth: int = 0) -> Any:
    """Redacts lease/fencing/credential-like fields before diagnostics logging."""
    if depth > 4:
        return "[truncated]"
    if isinstance(value, Mapping):
        out: dict[str, Any] = {}
        for raw_key, item in value.items():
            key = str(raw_key)
            low = key.lower()
            if (
                low in _SENSITIVE_LOG_KEYS
                or "fencing_token" in low
                or low.endswith("_token")
                or low.endswith("_lease_id")
            ):
                continue
            out[key] = _sanitize_for_log(item, depth + 1)
        return out
    if isinstance(value, (list, tuple)):
        return [_sanitize_for_log(item, depth + 1) for item in list(value)[:50]]
    if isinstance(value, (str, int, float, bool)) or value is None:
        return value
    return type(value).__name__


def _safe_port_result(res: Any) -> dict[str, Any]:
    if not isinstance(res, Mapping):
        return {"ok": False, "supported": False, "error": "tts_port_invalid_response"}
    return {
        key: res.get(key)
        for key in ("ok", "supported", "error", "reason", "unloaded")
        if key in res
    }


def _is_cancelled(event: Any | None) -> bool:
    if event is None:
        return False
    try:
        return bool(event.is_set())
    except Exception:  # noqa: BLE001
        return False


def _is_cpu_model(model: Any) -> bool:
    return isinstance(model, str) and model.strip().lower() == "cpu"


def _voice_turn_id(data: Mapping[str, Any]) -> str | None:
    tid = data.get("turnId")
    if not isinstance(tid, str):
        return None
    tid = tid.strip()
    if not (1 <= len(tid) <= 64):
        return None
    if not all(ch.isalnum() or ch in "._-:" for ch in tid):
        return None
    return tid


def _env_bool(environ: Mapping[str, str], name: str, default: bool) -> bool:
    raw = environ.get(name)
    if raw is None or not str(raw).strip():
        return default
    value = str(raw).strip().lower()
    if value in _BOOL_TRUE:
        return True
    if value in _BOOL_FALSE:
        return False
    raise ValueError(f"residency_env_invalid:{name}")


def _env_int(
    environ: Mapping[str, str],
    name: str,
    default: int,
    *,
    lo: int,
    hi: int,
) -> int:
    raw = environ.get(name)
    if raw is None or not str(raw).strip():
        return default
    try:
        value = int(str(raw).strip())
    except ValueError as exc:
        raise ValueError(f"residency_env_invalid:{name}") from exc
    if not (lo <= value <= hi):
        raise ValueError(f"residency_env_invalid:{name}")
    return value


def _parse_catalog(environ: Mapping[str, str]) -> dict[str, int]:
    catalog = dict(DEFAULT_MODEL_VRAM_MB)
    raw = environ.get("VORTEK_VRAM_MODEL_CATALOG")
    if raw and str(raw).strip():
        try:
            parsed = json.loads(raw)
        except Exception as exc:
            raise ValueError("residency_env_invalid:VORTEK_VRAM_MODEL_CATALOG") from exc
        if not isinstance(parsed, dict):
            raise ValueError("residency_env_invalid:VORTEK_VRAM_MODEL_CATALOG")
        for name, value in parsed.items():
            if (
                not isinstance(name, str)
                or not name.strip()
                or isinstance(value, bool)
                or not isinstance(value, int)
                or not (0 <= value <= 100_000)
            ):
                raise ValueError("residency_env_invalid:VORTEK_VRAM_MODEL_CATALOG")
            catalog[name.strip()] = value
    return catalog


@dataclass(frozen=True)
class ResidencyPolicy:
    """Configurable, validated policy for VRAM budget and residency."""

    safety_reserve_mb: int = DEFAULT_SAFETY_RESERVE_MB
    tts_inference_headroom_mb: int = DEFAULT_TTS_INFERENCE_HEADROOM_MB
    # Off: admit as accepted so far and only report the risk. On: count the TTS peak in admission; with a
    # large desktop baseline this swaps LLM and TTS on every voice turn.
    enforce_peak_reserve: bool = False
    tts_model: str = DEFAULT_TTS_MODEL
    stt_model: str = DEFAULT_STT_MODEL
    model_vram_mb: Mapping[str, int] = field(default_factory=lambda: dict(DEFAULT_MODEL_VRAM_MB))
    model_layers: Mapping[str, int] = field(default_factory=lambda: dict(DEFAULT_MODEL_VRAM_MB_LAYERS))
    managed_ollama_models: tuple[str, ...] = ("qwen3:8b", "gemma2:9b", "ferrum-qwen:4b")
    demand_unload_ollama: bool = True
    allow_smaller_llm: bool = False
    smaller_llm_model: str | None = None
    allow_cpu_offload: bool = False
    cpu_offload_gpu_layers: int | None = None
    tts_idle_unload_ms: int = DEFAULT_TTS_IDLE_UNLOAD_MS
    tts_reservation_ttl_sec: int = DEFAULT_TTS_RESERVATION_TTL_SEC
    tts_status_recovery_sec: int = DEFAULT_TTS_STATUS_RECOVERY_SEC
    unload_settle_ms: int = 1000
    tts_decoder_profile: str = DEFAULT_TTS_DECODER_PROFILE
    tts_decoder_profile_raw: str = DEFAULT_TTS_DECODER_PROFILE

    def __post_init__(self) -> None:
        if isinstance(self.safety_reserve_mb, bool) or not isinstance(self.safety_reserve_mb, int):
            raise ValueError("residency_safety_reserve_invalid")
        if not (0 <= self.safety_reserve_mb <= 8192):
            raise ValueError("residency_safety_reserve_invalid")
        if not isinstance(self.tts_decoder_profile, str) or not self.tts_decoder_profile:
            raise ValueError("residency_tts_decoder_profile_invalid")
        catalog = dict(self.model_vram_mb)
        if not catalog:
            raise ValueError("residency_model_catalog_invalid")
        for name, size in catalog.items():
            if not isinstance(name, str) or not name.strip():
                raise ValueError("residency_model_catalog_invalid")
            if isinstance(size, bool) or not isinstance(size, int) or not (0 <= size <= 100_000):
                raise ValueError("residency_model_catalog_invalid")
        layers = dict(self.model_layers)
        for name, count in layers.items():
            if not isinstance(name, str) or not name.strip():
                raise ValueError("residency_model_layers_invalid")
            if isinstance(count, bool) or not isinstance(count, int) or not (1 <= count <= 256):
                raise ValueError("residency_model_layers_invalid")
        if self.tts_model not in catalog:
            raise ValueError("residency_tts_model_unknown")
        if self.stt_model not in catalog:
            raise ValueError("residency_stt_model_unknown")
        if self.allow_smaller_llm:
            if not self.smaller_llm_model or self.smaller_llm_model not in catalog:
                raise ValueError("residency_smaller_llm_invalid")
        elif self.smaller_llm_model and self.smaller_llm_model not in catalog:
            raise ValueError("residency_smaller_llm_invalid")
        if self.allow_cpu_offload:
            if self.cpu_offload_gpu_layers is None:
                raise ValueError("residency_cpu_offload_layers_invalid")
        if self.cpu_offload_gpu_layers is not None:
            if (
                isinstance(self.cpu_offload_gpu_layers, bool)
                or not isinstance(self.cpu_offload_gpu_layers, int)
                or not (0 <= self.cpu_offload_gpu_layers <= 999)
            ):
                raise ValueError("residency_cpu_offload_layers_invalid")
        if not (0 <= self.tts_idle_unload_ms <= 3_600_000):
            raise ValueError("residency_tts_idle_unload_invalid")
        if not (10 <= self.tts_reservation_ttl_sec <= 3600):
            raise ValueError("residency_tts_reservation_ttl_invalid")
        if not (1 <= self.tts_status_recovery_sec <= 300):
            raise ValueError("residency_tts_status_recovery_invalid")
        if not (0 <= self.unload_settle_ms <= 10_000):
            raise ValueError("residency_unload_settle_invalid")

    @classmethod
    def from_env(cls, environ: Mapping[str, str] | None = None) -> "ResidencyPolicy":
        env = os.environ if environ is None else environ
        catalog = _parse_catalog(env)
        safety = _env_int(
            env,
            "VORTEK_VRAM_SAFETY_RESERVE_MB",
            DEFAULT_SAFETY_RESERVE_MB,
            lo=0,
            hi=8192,
        )
        tts_model = str(env.get("VORTEK_VRAM_TTS_MODEL") or DEFAULT_TTS_MODEL).strip()
        stt_model = str(env.get("VORTEK_VRAM_STT_MODEL") or DEFAULT_STT_MODEL).strip()
        profile_raw = str(
            env.get("VORTEK_VRAM_TTS_DECODER_PROFILE") or DEFAULT_TTS_DECODER_PROFILE
        ).strip()
        profile_key = profile_raw.lower().replace(" ", "")
        decoder_profile = _TTS_DECODER_PROFILE_ALIASES.get(profile_key, TTS_UNKNOWN_DECODER_PROFILE)
        if tts_model not in catalog:
            raise ValueError("residency_tts_model_unknown")
        if stt_model not in catalog:
            raise ValueError("residency_stt_model_unknown")
        managed_raw = env.get("VORTEK_VRAM_MANAGED_OLLAMA_MODELS")
        if managed_raw is None:
            managed = ("qwen3:8b", "gemma2:9b", "ferrum-qwen:4b")
        else:
            managed = tuple(x.strip() for x in str(managed_raw).split(",") if x.strip())
        allow_smaller = _env_bool(env, "VORTEK_VRAM_ALLOW_SMALLER_LLM", False)
        smaller = str(env.get("VORTEK_VRAM_SMALLER_LLM") or "").strip() or None
        if allow_smaller and not smaller:
            raise ValueError("residency_smaller_llm_invalid")
        if smaller and smaller not in catalog:
            raise ValueError("residency_smaller_llm_invalid")
        allow_cpu = _env_bool(env, "VORTEK_VRAM_ALLOW_CPU_OFFLOAD", False)
        cpu_layers_raw = env.get("VORTEK_VRAM_CPU_GPU_LAYERS")
        cpu_layers: int | None
        if cpu_layers_raw is None or not str(cpu_layers_raw).strip():
            cpu_layers = None
        else:
            try:
                cpu_layers = int(str(cpu_layers_raw).strip())
            except ValueError as exc:
                raise ValueError("residency_cpu_offload_layers_invalid") from exc
        return cls(
            safety_reserve_mb=safety,
            tts_inference_headroom_mb=_env_int(
                env, "VORTEK_VRAM_TTS_HEADROOM_MB", DEFAULT_TTS_INFERENCE_HEADROOM_MB, lo=0, hi=8192
            ),
            enforce_peak_reserve=_env_bool(env, "VORTEK_VRAM_ENFORCE_PEAK_RESERVE", False),
            tts_model=tts_model,
            stt_model=stt_model,
            model_vram_mb=catalog,
            managed_ollama_models=managed,
            demand_unload_ollama=_env_bool(env, "VORTEK_VRAM_OLLAMA_UNLOAD", True),
            allow_smaller_llm=allow_smaller,
            smaller_llm_model=smaller,
            allow_cpu_offload=allow_cpu,
            cpu_offload_gpu_layers=cpu_layers,
            tts_idle_unload_ms=_env_int(
                env,
                "VORTEK_VRAM_TTS_IDLE_UNLOAD_MS",
                DEFAULT_TTS_IDLE_UNLOAD_MS,
                lo=0,
                hi=3_600_000,
            ),
            tts_reservation_ttl_sec=_env_int(
                env,
                "VORTEK_VRAM_TTS_RESERVATION_TTL_SEC",
                DEFAULT_TTS_RESERVATION_TTL_SEC,
                lo=10,
                hi=3600,
            ),
            tts_status_recovery_sec=_env_int(
                env,
                "VORTEK_VRAM_TTS_STATUS_RECOVERY_SEC",
                DEFAULT_TTS_STATUS_RECOVERY_SEC,
                lo=1,
                hi=300,
            ),
            unload_settle_ms=_env_int(
                env,
                "VORTEK_VRAM_UNLOAD_SETTLE_MS",
                1000,
                lo=0,
                hi=10_000,
            ),
            tts_decoder_profile=decoder_profile,
            tts_decoder_profile_raw=profile_raw,
        )

    def tts_speaking_mb(self) -> int:
        """Estimated TTS memory while speaking. The windowed decoder budget is a measured peak (RD03)
        and already contains speaking; every other profile keeps "resident size plus headroom"."""
        if self.tts_decoder_profile == "windowed" and self.tts_model == "qwen3-tts-1.7b":
            return int(self.tts_admission_budget_mb(self.tts_model) or 0)
        return int(self.model_vram_mb.get(self.tts_model, 0)) + self.tts_inference_headroom_mb

    def tts_admission_budget_mb(self, tts_model: str) -> int | None:
        """Profile-aware admission budget for the TTS model.

        Only the measured 1.7B model has profile-specific budgets.  Other TTS
        models keep their catalog value.  An unknown decoder profile uses the
        most conservative (highest) budget and never the smaller windowed one.
        """
        base = self.model_vram_mb.get(tts_model)
        if base is None:
            return None
        if tts_model != DEFAULT_TTS_MODEL:
            return base
        if self.tts_decoder_profile in TTS_DECODER_PROFILE_VRAM_MB:
            return TTS_DECODER_PROFILE_VRAM_MB[self.tts_decoder_profile]
        return max(int(base), *TTS_DECODER_PROFILE_VRAM_MB.values())

    def as_dict(self) -> dict[str, Any]:
        return {
            "safety_reserve_mb": self.safety_reserve_mb,
            "tts_inference_headroom_mb": self.tts_inference_headroom_mb,
            "enforce_peak_reserve": self.enforce_peak_reserve,
            "tts_model": self.tts_model,
            "stt_model": self.stt_model,
            "model_vram_mb": dict(self.model_vram_mb),
            "managed_ollama_models": list(self.managed_ollama_models),
            "demand_unload_ollama": self.demand_unload_ollama,
            "allow_smaller_llm": self.allow_smaller_llm,
            "smaller_llm_model": self.smaller_llm_model,
            "allow_cpu_offload": self.allow_cpu_offload,
            "cpu_offload_gpu_layers": self.cpu_offload_gpu_layers,
            "tts_idle_unload_ms": self.tts_idle_unload_ms,
            "tts_reservation_ttl_sec": self.tts_reservation_ttl_sec,
            "tts_status_recovery_sec": self.tts_status_recovery_sec,
            "unload_settle_ms": self.unload_settle_ms,
            "tts_decoder_profile": self.tts_decoder_profile,
            "tts_decoder_profile_raw": self.tts_decoder_profile_raw,
            "tts_admission_budget_mb": self.tts_admission_budget_mb(self.tts_model),
        }


class TtsResidencyPort:
    """Minimal lifecycle interface to the voice/TTS owner.

    The default implementation is a no-op port.  ``HttpVoiceTtsPort`` can talk
    to a V06B voice engine that implements the additive residency endpoint
    ``POST /v1/voice/residency/unload``.  If the endpoint is missing, the
    coordinator reports ``unload_supported=false`` and never pretends that the
    TTS model was unloaded.
    """

    def status(self) -> dict[str, Any]:
        return {"available": False, "unload_supported": False}

    def playback_status(self) -> dict[str, Any]:
        """Optional read-only voice playback/turn state for lifecycle recovery.

        Default is unavailable: callers must fail closed and keep the TTS
        reservation until an event or the TTL releases it.
        """
        return {"available": False}

    def unload(self, reason: str) -> dict[str, Any]:
        return {"ok": False, "supported": False, "error": "tts_unload_not_supported", "reason": reason}


class HttpVoiceTtsPort(TtsResidencyPort):
    """Loopback HTTP adapter for the additive voice-engine residency endpoint."""

    def __init__(self, base_url: str, token: str | None = None, *, timeout: float = 1.5) -> None:
        base = str(base_url or "").rstrip("/")
        parsed = urlsplit(base)
        host = (parsed.hostname or "").lower()
        if parsed.scheme != "http" or host not in _LOOPBACK_HOSTS or parsed.username or parsed.password:
            raise ValueError("tts_residency_url_not_loopback")
        if parsed.path not in ("", "/") or parsed.query or parsed.fragment:
            raise ValueError("tts_residency_url_invalid")
        if token is not None and (not isinstance(token, str) or "\r" in token or "\n" in token):
            raise ValueError("tts_residency_token_invalid")
        self.base_url = base
        self._token = token
        self.timeout = max(0.1, min(10.0, float(timeout)))

    def _headers(self) -> dict[str, str]:
        headers = {"Accept": "application/json"}
        if self._token:
            headers["Authorization"] = f"Bearer {self._token}"
        return headers

    def status(self) -> dict[str, Any]:
        req = urllib.request.Request(f"{self.base_url}/v1/voice/performance", headers=self._headers(), method="GET")
        try:
            with urllib.request.urlopen(req, timeout=self.timeout) as resp:
                raw = resp.read(262_144).decode("utf-8", errors="replace")
                data = json.loads(raw) if raw.strip() else {}
                if not isinstance(data, dict):
                    data = {}
                return {
                    "available": True,
                    "unload_supported": bool(data.get("ttsUnloadSupported", data.get("tts_unload_supported", False))),
                    "status": data,
                }
        except Exception as exc:  # noqa: BLE001 - diagnostics only, fail closed
            return {"available": False, "unload_supported": False, "error": type(exc).__name__}

    def playback_status(self) -> dict[str, Any]:
        """Use the existing voice status endpoint; never invents an idle state."""
        req = urllib.request.Request(f"{self.base_url}/v1/voice/status", headers=self._headers(), method="GET")
        try:
            with urllib.request.urlopen(req, timeout=self.timeout) as resp:
                raw = resp.read(262_144).decode("utf-8", errors="replace")
                data = json.loads(raw) if raw.strip() else {}
        except Exception as exc:  # noqa: BLE001 - fail closed
            return {"available": False, "error": type(exc).__name__}
        if not isinstance(data, dict):
            return {"available": False, "error": "status_invalid"}
        state = data.get("state") if isinstance(data.get("state"), str) else None
        turn_id = data.get("turn_id") if isinstance(data.get("turn_id"), str) and data.get("turn_id").strip() else None

        def _bool_field(camel: str, snake: str) -> tuple[bool | None, str | None]:
            values: list[bool] = []
            for name in (camel, snake):
                if name not in data:
                    continue
                value = data[name]
                if not isinstance(value, bool):
                    return None, f"{snake}_invalid"
                values.append(value)
            if not values:
                return None, f"{snake}_missing"
            if len(values) == 2 and values[0] != values[1]:
                return None, f"{snake}_conflict"
            return values[-1], None

        explicit_active, active_error = _bool_field("playbackActive", "playback_active")
        explicit_busy, busy_error = _bool_field("ttsBusy", "tts_busy")
        if active_error or busy_error:
            # The implemented voice status (EngineStatus) always returns both
            # snake_case booleans. Missing, unknown or conflicting fields are
            # not a confirmed idle status; fail closed.
            return {"available": False, "error": active_error or busy_error}
        if state == "speaking" and explicit_active is not True:
            return {"available": False, "error": "status_contradiction_speaking_playback_inactive"}
        active = explicit_active is True or explicit_busy is True
        if state in ("thinking", "speaking") or turn_id:
            active = True
        return {
            "available": True,
            "active": active,
            "state": state,
            "turn_id": turn_id,
            "tts_busy": explicit_busy,
            "playback_active": explicit_active,
        }

    def unload(self, reason: str) -> dict[str, Any]:
        body = json.dumps({"reason": str(reason)[:80]}).encode("utf-8")
        headers = self._headers()
        headers["Content-Type"] = "application/json; charset=utf-8"
        req = urllib.request.Request(
            f"{self.base_url}/v1/voice/residency/unload",
            data=body,
            headers=headers,
            method="POST",
        )
        try:
            with urllib.request.urlopen(req, timeout=self.timeout) as resp:
                raw = resp.read(262_144).decode("utf-8", errors="replace")
                data = json.loads(raw) if raw.strip() else {}
                if not isinstance(data, dict):
                    data = {}
                return {
                    "ok": bool(data.get("ok", data.get("unloaded", False))),
                    "supported": True,
                    "reason": reason,
                    "detail": data,
                }
        except urllib.error.HTTPError as exc:
            return {
                "ok": False,
                "supported": exc.code != 404,
                "error": f"http_{exc.code}",
                "reason": reason,
            }
        except Exception as exc:  # noqa: BLE001
            return {"ok": False, "supported": False, "error": type(exc).__name__, "reason": reason}


def compute_vram_budget(
    gpu: Mapping[str, Any] | None,
    policy: ResidencyPolicy,
    *,
    owned_ollama_vram_mb: int = 0,
    reclaimable_ollama_mb: int = 0,
    tts_resident_mb: int = 0,
    stt_resident_mb: int = 0,
) -> dict[str, Any]:
    """Pure dynamic budget calculation from real telemetry.

    The free value from ``nvidia-smi`` already includes all foreign processes,
    desktop VRAM and VORTEK models.  The safety reserve is always subtracted.
    ``reclaimable_ollama_mb`` is shown separately and is never counted as free
    until the coordinator actually unloaded the owned model and re-read the
    telemetry.
    """
    gpu = gpu if isinstance(gpu, Mapping) else {}
    total = gpu.get("vram_total_mb")
    free = gpu.get("vram_free_mb")
    used = gpu.get("vram_used_mb")
    available = (
        bool(gpu.get("available"))
        and isinstance(total, (int, float))
        and isinstance(free, (int, float))
        and total >= 0
        and free >= 0
    )
    total_i = int(total) if available else None
    free_i = int(free) if available else None
    used_i = int(used) if isinstance(used, (int, float)) else None
    reserve = int(policy.safety_reserve_mb)
    owned = max(0, int(owned_ollama_vram_mb))
    reclaimable = max(0, int(reclaimable_ollama_mb))
    tts_res = max(0, int(tts_resident_mb))
    stt_res = max(0, int(stt_resident_mb))
    if available and free_i is not None and total_i is not None:
        usable_free = max(0, free_i - reserve)
        usable_after_reclaim = max(0, free_i + reclaimable - reserve)
        # Dynamic budget against current desktop/foreign usage (without pending unload).
        dynamic_capacity = max(0, total_i - max(0, (used_i if used_i is not None else total_i - free_i) - owned) - reserve)
        non_ollama_used = max(0, (used_i if used_i is not None else total_i - free_i) - owned)
    else:
        usable_free = 0
        usable_after_reclaim = 0
        dynamic_capacity = 0
        non_ollama_used = 0
    return {
        "available": available,
        "total_mb": total_i,
        "used_mb": used_i,
        "free_mb": free_i,
        "safety_reserve_mb": reserve,
        "usable_free_mb": usable_free,
        "owned_ollama_vram_mb": owned,
        "reclaimable_ollama_mb": reclaimable,
        "usable_after_ollama_unload_mb": usable_after_reclaim,
        "dynamic_capacity_mb": dynamic_capacity,
        "tts_resident_mb": tts_res,
        "stt_resident_mb": stt_res,
        "non_ollama_used_mb": non_ollama_used,
        "note": "non_ollama_used_mb includes desktop, TTS/STT and foreign processes; it is never freed by VORTEK.",
    }


class GpuResidencyCoordinator:
    """Coordinates LLM, STT and TTS residency on top of ResourceCoordinator."""

    def __init__(
        self,
        resource_coordinator: Any,
        policy: ResidencyPolicy | None = None,
        *,
        tts_port: TtsResidencyPort | None = None,
        clock: Any | None = None,
        sleep: Any | None = None,
    ) -> None:
        self._rc = resource_coordinator
        self.policy = policy or ResidencyPolicy()
        self.tts_port = tts_port or TtsResidencyPort()
        self._clock = clock or time.monotonic
        self._sleep = sleep or time.sleep
        self._lock = threading.RLock()
        self._active: dict[str, dict[str, Any]] = {}
        self._owned_ollama: set[str] = set()
        self._tts: dict[str, Any] = {
            "state": "unloaded",
            "resident": False,
            "model": None,
            "required_mb": 0,
            "lease_id": None,
            "fencing_token": None,
            "voice_turn_id": None,
            "reserved_at": None,
            "playback_started_at": None,
            "last_used": None,
            "unload_supported": None,
            "last_event": None,
        }
        # Recently completed voice turn IDs: stale/late events are ignored.
        self._finished_voice_turns: deque[str] = deque(maxlen=32)
        self._stt = {
            "state": "idle",
            "model": self.policy.stt_model,
            "required_mb": int(self.policy.model_vram_mb.get(self.policy.stt_model, 0)),
        }
        self._decisions: deque[dict[str, Any]] = deque(maxlen=_MAX_DECISIONS)
        self._log_decisions = os.environ.get("VORTEK_RESIDENCY_LOG") == "1"
        self._counters: dict[str, int] = {
            "llm_granted": 0,
            "llm_denied": 0,
            "ollama_unloads": 0,
            "ollama_models_unloaded": 0,
            "tts_reservations": 0,
            "tts_unloads": 0,
            "tts_events": 0,
            "smaller_llm_selected": 0,
            "cpu_offload_selected": 0,
        }
        self.last_error: str | None = None
        # Free VRAM as read at TTS playback events. Samples at those moments, not a measured peak.
        self._observed: dict[str, Any] = {"samples": 0, "min_free_mb": None, "below_reserve": 0}

    # -------------------------------------------------------------- helpers
    def _now(self) -> float:
        try:
            return float(self._clock())
        except Exception:
            return 0.0

    def _record(self, decision: str, **fields: Any) -> dict[str, Any]:
        doc: dict[str, Any] = {
            "at": round(self._now(), 3),
            "decision": decision,
        }
        for key, value in fields.items():
            skey = str(key)
            low = skey.lower()
            if (
                low in _SENSITIVE_LOG_KEYS
                or "fencing_token" in low
                or low.endswith("_token")
                or low.endswith("_lease_id")
            ):
                continue
            doc[skey] = _sanitize_for_log(value)
        self._decisions.append(doc)
        if self._log_decisions:   # set by the launcher; the lines end up in platform.log
            print(f"[residency] {json.dumps(doc, default=str)}", file=sys.stderr, flush=True)
        return doc

    def _is_finished_voice_turn(self, turn_id: str | None) -> bool:
        return bool(turn_id and turn_id in self._finished_voice_turns)

    def _mark_finished_voice_turn(self, turn_id: str | None) -> None:
        if turn_id and turn_id not in self._finished_voice_turns:
            self._finished_voice_turns.append(turn_id)

    def _loaded_ollama(self) -> tuple[bool, list[dict[str, Any]], str | None]:
        try:
            ok, loaded, err = self._rc.ollama.list_loaded()
        except Exception as exc:  # noqa: BLE001
            return False, [], type(exc).__name__
        if not ok or not isinstance(loaded, list):
            return False, [], err or "ollama_unreachable"
        out: list[dict[str, Any]] = []
        for item in loaded:
            if isinstance(item, dict) and isinstance(item.get("name"), str):
                try:
                    vram = float(item.get("vram_mb", 0) or 0)
                except (TypeError, ValueError):
                    vram = 0.0
                out.append({**item, "name": item["name"], "vram_mb": max(0.0, vram)})
        return True, out, None

    def _tts_resident_mb(self) -> int:
        # Catalog/profile bookkeeping only (never subtracted from free VRAM; the
        # real resident TTS footprint is already inside used/free telemetry).
        # Only idle-resident state counts, and the current profile budget is
        # reported instead of a possibly stale value stored at load time.
        if self._tts.get("state") != "idle_resident" or not self._tts.get("resident"):
            return 0
        model = str(self._tts.get("model") or self.policy.tts_model)
        return int(self.policy.tts_admission_budget_mb(model) or 0)

    def _pending_tts_growth_mb(self) -> int:
        """VRAM a resident TTS model will still ask for when it speaks, if admission is to count it."""
        if not (self.policy.enforce_peak_reserve and self._tts.get("resident")):
            return 0
        return self.policy.tts_inference_headroom_mb

    def _observe_free_vram_locked(self) -> None:
        try:
            gpu = self._rc._gpu_probe()
            free = int(gpu["vram_free_mb"]) if gpu.get("available") else None
        except Exception:  # noqa: BLE001 - diagnostics only
            free = None
        if free is None:
            return
        seen = self._observed
        seen["samples"] += 1
        seen["min_free_mb"] = free if seen["min_free_mb"] is None else min(free, seen["min_free_mb"])
        if free < self.policy.safety_reserve_mb:
            seen["below_reserve"] += 1

    def _reserve_report(
        self, budget: Mapping[str, Any], llm_mb: int | None, loaded: list[dict[str, Any]]
    ) -> dict[str, Any]:
        """Estimated budget, observed values and what can be promised at all, kept apart."""
        policy = self.policy
        report: dict[str, Any] = {
            "reserve_mb": policy.safety_reserve_mb,
            "enforced_in_admission": policy.enforce_peak_reserve,
            "tts_inference_headroom_mb": policy.tts_inference_headroom_mb,
            "observed": dict(self._observed),
            "guaranteed": False,   # foreign processes allocate at any time; TTS is not gated by admission
            "estimate_available": False,
        }
        if budget.get("available") and llm_mb is not None:
            # A configured model counts as ours even before this process has admitted it.
            ours = sum(float(m.get("vram_mb", 0)) for m in loaded
                       if m.get("name") in self.policy.managed_ollama_models)
            others = max(0, int(budget.get("used_mb") or 0) - int(round(ours))
                         - int(budget.get("tts_resident_mb") or 0))
            limit = int(budget["total_mb"]) - policy.safety_reserve_mb - llm_mb - policy.tts_speaking_mb()
            report.update(estimate_available=True, other_used_mb=others, max_other_used_mb=limit,
                          fits_by_estimate=others <= limit)
        return report

    def _reservation_active_mb(self) -> int:
        if self._tts.get("state") in ("reserved", "active"):
            return int(self._tts.get("required_mb") or 0)
        return 0

    def _budget_locked(
        self,
        *,
        target_model: str | None = None,
        loaded: list[dict[str, Any]] | None = None,
    ) -> dict[str, Any]:
        try:
            gpu = self._rc._gpu_probe()
        except Exception as exc:  # noqa: BLE001
            gpu = {"available": False, "error": type(exc).__name__}
        if not isinstance(gpu, dict):
            gpu = {"available": False}
        if loaded is None:
            _ok, loaded, _err = self._loaded_ollama()
        owned_loaded = [
            m
            for m in loaded
            if m.get("name") in self._owned_ollama
            and m.get("name") in self.policy.managed_ollama_models
        ]
        owned = int(round(sum(float(m.get("vram_mb", 0)) for m in owned_loaded)))
        reclaimable = owned if self.policy.demand_unload_ollama else 0
        budget = compute_vram_budget(
            gpu,
            self.policy,
            owned_ollama_vram_mb=owned,
            reclaimable_ollama_mb=reclaimable,
            tts_resident_mb=self._tts_resident_mb(),
            stt_resident_mb=0,
        )
        if target_model:
            target_loaded = int(
                round(sum(float(m.get("vram_mb", 0)) for m in loaded if m.get("name") == target_model))
            )
            budget["target_model"] = target_model
            budget["target_loaded_mb"] = target_loaded
            # A model already resident is reused; admission must not require its
            # VRAM twice.  It is not treated as free for another workload.
            if target_loaded:
                # Same arithmetic as the lease check: not clamped at zero, or a free
                # value below the reserve would pass here and be denied there.
                free = int(budget.get("free_mb") or 0)
                budget["usable_for_target_mb"] = free - self.policy.safety_reserve_mb + target_loaded
            else:
                budget["usable_for_target_mb"] = int(budget["usable_free_mb"])
        return budget

    def _model_vram_mb(self, model: str) -> int | None:
        if not isinstance(model, str) or not model.strip():
            return None
        return self.policy.model_vram_mb.get(model)

    def _catalog_matches(self, requested: str, loaded_name: str) -> bool:
        return requested == loaded_name or (":" not in requested and loaded_name.split(":", 1)[0] == requested)

    def _unload_ollama_models_locked(self, names: list[str], *, decision: str, reason: str) -> dict[str, Any]:
        candidates: list[str] = []
        for name in names:
            if name in candidates:
                continue
            if name not in self._owned_ollama or name not in self.policy.managed_ollama_models:
                continue
            candidates.append(name)
        unloaded: list[str] = []
        failed: dict[str, str] = {}
        for name in candidates:
            try:
                ok = bool(self._rc.ollama.unload_model(name))
            except Exception as exc:  # noqa: BLE001
                ok = False
                failed[name] = type(exc).__name__
            if ok:
                unloaded.append(name)
                self._owned_ollama.discard(name)
            else:
                failed.setdefault(name, "unload_failed")
        if unloaded:
            self._counters["ollama_unloads"] += 1
            self._counters["ollama_models_unloaded"] += len(unloaded)
        return self._record(
            decision,
            reason=reason,
            candidate_models=candidates,
            unloaded_models=unloaded,
            failed=failed,
        )

    def _lease_release_locked(self, lease_id: str | None, fencing_token: int | None) -> str:
        """Return a release code: released, lease_not_found or a real error."""
        if not lease_id:
            return "lease_not_found"
        try:
            res = self._rc.release_lease(lease_id, fencing_token=fencing_token)
        except Exception as exc:  # noqa: BLE001
            return f"release_exception:{type(exc).__name__}"
        if not isinstance(res, Mapping):
            return "release_invalid_response"
        if res.get("ok"):
            return "released"
        error = res.get("error")
        return str(error) if isinstance(error, str) and error else "release_failed"

    def _release_tts_lease_locked(self) -> str:
        lease_id = self._tts.get("lease_id")
        if not lease_id:
            return "lease_not_found"
        token = self._tts.get("fencing_token")
        code = self._lease_release_locked(str(lease_id), token if isinstance(token, int) else None)
        if code in ("released", "lease_not_found"):
            # lease_not_found means the RC lease is already gone; clear stale
            # local bookkeeping so the lifecycle can continue cleanly.
            self._tts["lease_id"] = None
            self._tts["fencing_token"] = None
        return code

    def _tts_unload_locked(self, reason: str, cancel_event: Any | None = None) -> dict[str, Any]:
        if self._tts.get("state") in ("active", "reserved"):
            return self._record(
                "tts_unload_skipped_active",
                reason=reason,
                state=self._tts.get("state"),
            )
        if _is_cancelled(cancel_event):
            return self._record("tts_unload_cancelled", reason=reason, when="before_call")
        try:
            res = self.tts_port.unload(reason)
        except Exception as exc:  # noqa: BLE001
            res = {"ok": False, "supported": False, "error": type(exc).__name__}
        if _is_cancelled(cancel_event):
            return self._record("tts_unload_cancelled", reason=reason, when="after_call")
        safe_res = _safe_port_result(res)
        supported = bool(res.get("supported")) if isinstance(res, dict) else False
        if supported:
            self._tts["unload_supported"] = True
        elif isinstance(res, dict) and "supported" in res:
            self._tts["unload_supported"] = False
        if isinstance(res, dict) and not res.get("ok") and res.get("error") == "http_409":
            # Voice server says synthesis/playback is still active: lifecycle
            # state, not a failed unload interface and not VRAM shortage.
            return self._record(
                "tts_unload_skipped_active",
                reason=reason,
                state="busy_at_voice",
                tts_port=safe_res,
            )
        if isinstance(res, dict) and res.get("ok"):
            old_mb = int(self._tts.get("required_mb") or 0)
            old_model = self._tts.get("model")
            self._release_tts_lease_locked()
            self._tts.update(
                {
                    "state": "unloaded",
                    "resident": False,
                    "model": None,
                    "required_mb": 0,
                    "voice_turn_id": None,
                    "last_used": self._now(),
                    "last_event": "tts_unloaded",
                }
            )
            self._counters["tts_unloads"] += 1
            return self._record(
                "tts_unloaded",
                reason=reason,
                model=old_model,
                freed_estimated_mb=old_mb,
                tts_port=safe_res,
            )
        return self._record(
            "tts_unload_unavailable",
            reason=reason,
            tts_port=safe_res,
        )

    def _maybe_unload_idle_tts_locked(self, cancel_event: Any | None = None) -> None:
        if self._tts.get("state") == "reserved":
            reserved_at = self._tts.get("reserved_at")
            if reserved_at is not None and (self._now() - float(reserved_at)) > float(
                self.policy.tts_reservation_ttl_sec
            ):
                self.cancel_tts_reservation("reservation_ttl_expired")
            return
        if self._tts.get("state") != "idle_resident" or not self._tts.get("resident"):
            return
        last_used = self._tts.get("last_used")
        if last_used is None:
            last_used = self._now()
            self._tts["last_used"] = last_used
        idle_ms = float(self.policy.tts_idle_unload_ms)
        if idle_ms <= 0 or (self._now() - float(last_used)) * 1000.0 < idle_ms:
            return
        self._tts_unload_locked("idle_timeout", cancel_event=cancel_event)

    def _reserve_tts_locked(
        self,
        tts_model: str,
        required_mb: int,
        *,
        reason: str,
        extra: dict[str, Any] | None = None,
        voice_turn_id: str | None = None,
    ) -> dict[str, Any]:
        if self._tts.get("state") in ("reserved", "active") and self._tts.get("model") == tts_model:
            return {
                "ok": True,
                "already_reserved": True,
                "state": self._tts.get("state"),
                "lease": None,
                "decision": self._record("tts_reservation_reused", reason=reason, model=tts_model),
            }
        # A voice profile/model change while idle is explicit; release old bookkeeping.
        self._release_tts_lease_locked()
        lease_res = self._rc.request_lease(
            holder_component="ferrum-voice",
            workload_kind="voice_tts",
            priority=1,
            vram_mb=required_mb,
            ram_mb=512,
            cpu_threads=2,
            network_class="local",
            ttl_sec=self.policy.tts_reservation_ttl_sec,
            preemptible=False,
        )
        if not lease_res.get("granted"):
            lease = lease_res.get("lease") or {}
            deny_reason = str(lease.get("deny_reason") or "tts_lease_denied")
            self._record(
                "tts_reservation_denied",
                reason=reason,
                model=tts_model,
                required_mb=required_mb,
                deny_reason=deny_reason,
            )
            return {
                "ok": False,
                "state": self._tts.get("state"),
                "error": deny_reason,
                "lease": lease,
                "decision": self._decisions[-1] if self._decisions else None,
            }
        lease = lease_res.get("lease") or {}
        self._tts.update(
            {
                "state": "reserved",
                "resident": False,
                "model": tts_model,
                "required_mb": required_mb,
                "lease_id": lease.get("lease_id"),
                "fencing_token": lease.get("fencing_token"),
                "voice_turn_id": voice_turn_id,
                "reserved_at": self._now(),
                "playback_started_at": None,
                "last_event": "tts_reserved",
            }
        )
        self._counters["tts_reservations"] += 1
        detail: dict[str, Any] = {
            "reason": reason,
            "model": tts_model,
            "required_mb": required_mb,
            "reservation_lease_present": bool(lease.get("lease_id")),
        }
        if extra:
            detail.update(extra)
        decision = self._record("tts_reservation_granted", **detail)
        return {
            "ok": True,
            "already_reserved": False,
            "state": "reserved",
            "lease": lease,
            "decision": decision,
            "budget": extra.get("budget") if extra else None,
        }

    def _probe_tts_status_for_recovery(
        self, *, ignore_active: bool = False, caller_voice_turn_id: str | None = None
    ) -> dict[str, Any] | None:
        """Read-only voice status probe; runs OUTSIDE the residency lock."""
        with self._lock:
            if not ignore_active and self._active:
                return None
            state = str(self._tts.get("state") or "")
            if state not in ("reserved", "active"):
                return None
            since = self._tts.get("playback_started_at") if state == "active" else self._tts.get("reserved_at")
            if since is None:
                return None
            if (self._now() - float(since)) < float(self.policy.tts_status_recovery_sec):
                return None
            probe = getattr(self.tts_port, "playback_status", None)
            if not callable(probe):
                return None
            expected = {
                "state": state,
                "since": float(since),
                "lease_id": self._tts.get("lease_id"),
                "voice_turn_id": self._tts.get("voice_turn_id"),
            }
        try:
            status = probe()
        except Exception as exc:  # noqa: BLE001 - fail closed
            status = {"available": False, "error": type(exc).__name__}
        observed_state = status.get("state") if isinstance(status, Mapping) else None
        observed_turn_id = status.get("turn_id") if isinstance(status, Mapping) else None
        derived_state = observed_state
        derived_turn_id = observed_turn_id
        derived_applied = False
        # The engine runs one turn at a time. If it is thinking about the very turn that asks
        # here, the playback of an earlier turn is over; only its end event got lost.
        # Require explicit booleans: missing or unknown busy/playback fields never count as idle.
        previous = expected.get("voice_turn_id")
        if (
            caller_voice_turn_id
            and previous
            and caller_voice_turn_id != previous
            and isinstance(status, Mapping)
            and status.get("available")
            and status.get("state") == "thinking"
            and status.get("turn_id") == caller_voice_turn_id
            and status.get("active") is True
            and status.get("tts_busy") is False
            and status.get("playback_active") is False
        ):
            derived_state = "follow_up"
            derived_turn_id = None
            derived_applied = True
            status = {**status, "active": False, "state": derived_state, "turn_id": None}
        return {
            "status": status,
            "expected": expected,
            "observed_voice_state": observed_state,
            "observed_voice_turn_id": observed_turn_id,
            "derived_voice_state": derived_state,
            "derived_voice_turn_id": derived_turn_id,
            "derived_voice_state_applied": derived_applied,
        }

    def _recover_stale_tts_locked(
        self, reason: str, *, probe_result: Mapping[str, Any] | None = None
    ) -> bool:
        """Release a stuck TTS reservation only when the voice server is idle.

        Fail closed on missing status, active synthesis/playback or a running
        LLM inference.  Recovery releases only the reservation lease; it never
        unloads TTS or Ollama models.  Public callers fetch ``probe_result``
        outside the lock; state and timestamps are re-checked under the lock.
        """
        if self._active:
            return False
        state = str(self._tts.get("state") or "")
        if state not in ("reserved", "active"):
            return False
        since = self._tts.get("playback_started_at") if state == "active" else self._tts.get("reserved_at")
        if since is None:
            return False
        if (self._now() - float(since)) < float(self.policy.tts_status_recovery_sec):
            return False
        if probe_result is None:
            probe = getattr(self.tts_port, "playback_status", None)
            if not callable(probe):
                return False
            try:
                status = probe()
            except Exception as exc:  # noqa: BLE001 - fail closed
                status = {"available": False, "error": type(exc).__name__}
        else:
            if not isinstance(probe_result, Mapping):
                return False
            expected = probe_result.get("expected")
            if not isinstance(expected, Mapping):
                return False
            if (
                expected.get("state") != state
                or expected.get("since") != float(since)
                or expected.get("lease_id") != self._tts.get("lease_id")
                or expected.get("voice_turn_id") != self._tts.get("voice_turn_id")
            ):
                self._record(
                    "tts_lifecycle_recovery_probe_stale",
                    reason=reason,
                    previous_state=state,
                )
                return False
            status = probe_result.get("status")
        if not isinstance(status, Mapping) or not status.get("available"):
            self._record(
                "tts_lifecycle_recovery_unavailable",
                reason=reason,
                previous_state=state,
                error=(status or {}).get("error") if isinstance(status, Mapping) else None,
            )
            return False
        observed_voice_state = status.get("state")
        observed_voice_turn_id = status.get("turn_id")
        derived_voice_state = observed_voice_state
        derived_voice_turn_id = observed_voice_turn_id
        derived_voice_state_applied = False
        if isinstance(probe_result, Mapping):
            observed_voice_state = probe_result.get("observed_voice_state", observed_voice_state)
            observed_voice_turn_id = probe_result.get("observed_voice_turn_id", observed_voice_turn_id)
            derived_voice_state = probe_result.get("derived_voice_state", derived_voice_state)
            derived_voice_turn_id = probe_result.get("derived_voice_turn_id", derived_voice_turn_id)
            derived_voice_state_applied = bool(probe_result.get("derived_voice_state_applied"))
        active = status.get("active")
        tts_busy = status.get("tts_busy")
        playback_active = status.get("playback_active")
        voice_state = status.get("state")
        status_turn_id = status.get("turn_id")
        status_error = None
        if not isinstance(active, bool):
            status_error = "active_missing_or_invalid"
        elif not isinstance(tts_busy, bool):
            status_error = "tts_busy_missing_or_invalid"
        elif not isinstance(playback_active, bool):
            status_error = "playback_active_missing_or_invalid"
        elif active is False and (tts_busy or playback_active):
            status_error = "active_false_with_busy_or_playback"
        elif active is False and (voice_state in ("thinking", "speaking") or status_turn_id):
            status_error = "active_false_with_non_idle_voice_state"
        elif voice_state == "speaking" and playback_active is not True:
            status_error = "speaking_with_playback_inactive"
        if status_error:
            self._record(
                "tts_lifecycle_recovery_status_invalid",
                reason=reason,
                previous_state=state,
                voice_state=voice_state,
                active=active,
                tts_busy=tts_busy,
                playback_active=playback_active,
                error=status_error,
            )
            return False
        if active is True or tts_busy is True:
            self._record(
                "tts_lifecycle_still_active",
                reason=reason,
                previous_state=state,
                voice_state=observed_voice_state,
                observed_voice_turn_id=observed_voice_turn_id,
            )
            return False
        if not isinstance(voice_state, str) or voice_state not in (
            "idle", "listening", "follow_up", "interrupted", "muted", "offline", "gaming"
        ):
            self._record(
                "tts_lifecycle_recovery_skipped",
                reason=reason,
                previous_state=state,
                voice_state=observed_voice_state,
            )
            return False
        if status.get("turn_id"):
            return False
        current_id = self._tts.get("voice_turn_id")
        lease_id = self._tts.get("lease_id")
        token = self._tts.get("fencing_token")
        lease_release_code = (
            self._lease_release_locked(
                str(lease_id),
                token if isinstance(token, int) else None,
            )
            if lease_id
            else "lease_not_found"
        )
        if lease_release_code not in ("released", "lease_not_found"):
            # Real release error: keep the reservation and its lease fields so
            # the TTL/RC lease stays traceable instead of becoming orphaned.
            self._record(
                "tts_lifecycle_recovery_release_failed",
                reason=reason,
                previous_state=state,
                voice_state=observed_voice_state,
                observed_voice_state=observed_voice_state,
                observed_voice_turn_id=observed_voice_turn_id,
                derived_voice_state=derived_voice_state,
                derived_voice_turn_id=derived_voice_turn_id,
                voice_turn_id=current_id,
                lease_present=bool(lease_id),
                error=lease_release_code,
            )
            return False
        if lease_release_code == "lease_not_found":
            # TTL expiry, RC archive or lost RC state: the lease is already gone.
            # Voice status is confirmed idle and no LLM inference is active.
            self._record(
                "tts_lifecycle_recovery_lease_already_gone",
                reason=reason,
                previous_state=state,
                voice_state=observed_voice_state,
                observed_voice_state=observed_voice_state,
                observed_voice_turn_id=observed_voice_turn_id,
                derived_voice_state=derived_voice_state,
                derived_voice_turn_id=derived_voice_turn_id,
                voice_turn_id=current_id,
            )
        self._mark_finished_voice_turn(current_id)
        previous_model = self._tts.get("model")
        if state == "reserved":
            # Synthesis may never have started: never claim the TTS model is
            # resident.  The next preparation must run the full budget check.
            new_state = "unloaded"
            self._tts.update(
                {
                    "state": "unloaded",
                    "resident": False,
                    "model": None,
                    "required_mb": 0,
                    "lease_id": None,
                    "fencing_token": None,
                    "voice_turn_id": None,
                    "last_used": self._now(),
                    "last_event": "voice_status_idle_recovery",
                }
            )
        else:
            new_state = "idle_resident"
            self._tts.update(
                {
                    "state": "idle_resident",
                    "resident": True,
                    "lease_id": None,
                    "fencing_token": None,
                    "voice_turn_id": None,
                    "last_used": self._now(),
                    "last_event": "voice_status_idle_recovery",
                }
            )
        self._record(
            "tts_lifecycle_recovered_idle",
            reason=reason,
            previous_state=state,
            new_state=new_state,
            residency_state=new_state,
            voice_state=observed_voice_state,
            observed_voice_state=observed_voice_state,
            observed_voice_turn_id=observed_voice_turn_id,
            derived_voice_state=derived_voice_state,
            derived_voice_turn_id=derived_voice_turn_id,
            derived_voice_state_applied=derived_voice_state_applied,
            voice_turn_id=current_id,
            lease_released=lease_release_code == "released",
            lease_release_code=lease_release_code,
            lease_already_gone=lease_release_code == "lease_not_found",
            model=previous_model,
        )
        return True

    def _ensure_tts_vram_locked(
        self,
        tts_model: str,
        *,
        reason: str,
        just_used_ollama: str | None = None,
        cancel_event: Any | None = None,
        voice_turn_id: str | None = None,
        recovery_probe: Mapping[str, Any] | None = None,
    ) -> dict[str, Any]:
        if _is_cancelled(cancel_event):
            self._record("tts_reservation_cancelled", reason=reason, when="before_prepare")
            return {"ok": False, "error": "cancelled", "decision": self._decisions[-1]}
        if self._active:
            # Invariant: TTS preparation must never unload a model while another
            # LLM inference is active.  The caller can prepare after that turn ends.
            self._record(
                "tts_prepare_denied_inference_active",
                reason=reason,
                active_turns=sorted(self._active),
            )
            return {
                "ok": False,
                "error": "inference_active",
                "state": self._tts.get("state"),
                "decision": self._decisions[-1],
            }
        if self._tts.get("state") in ("reserved", "active"):
            self._recover_stale_tts_locked(f"tts_prepare:{reason}", probe_result=recovery_probe)
        required = self.policy.tts_admission_budget_mb(tts_model)
        if required is None:
            self._record("tts_reservation_denied", reason=reason, model=tts_model, deny_reason="tts_model_unknown")
            return {"ok": False, "error": "tts_model_unknown", "decision": self._decisions[-1]}
        if self._tts.get("state") in ("reserved", "active") and self._tts.get("model") == tts_model:
            if voice_turn_id and self._tts.get("state") == "reserved":
                self._tts["voice_turn_id"] = voice_turn_id
            return {
                "ok": True,
                "already_reserved": True,
                "state": self._tts.get("state"),
                "decision": self._record("tts_reservation_reused", reason=reason, model=tts_model),
            }
        ok_loaded, loaded, _err = self._loaded_ollama()
        budget = self._budget_locked(target_model=None, loaded=loaded)
        decision_base: dict[str, Any] = {
            "reason": reason,
            "model": tts_model,
            "required_mb": required,
            "budget": budget,
        }
        if not budget.get("available"):
            # Fail-safe for LOCAL availability: without nvidia-smi telemetry
            # the existing lease path remains authoritative (no invented VRAM
            # numbers and no silent quality reduction). Diagnostics mark it.
            res = self._reserve_tts_locked(
                tts_model,
                required,
                reason=reason,
                extra={"budget": budget, "unloaded_models": [], "degraded": True},
                voice_turn_id=voice_turn_id,
            )
            if res.get("ok"):
                self._record(
                    "tts_admitted_without_gpu_telemetry",
                    reason=reason,
                    model=tts_model,
                    required_mb=required,
                )
            return res
        resident = (
            self._tts.get("state") == "idle_resident"
            and self._tts.get("resident") is True
            and self._tts.get("model") in (None, tts_model)
        )
        if resident and int(self._tts.get("required_mb") or 0) != required:
            # Reconcile the stored bookkeeping with the current profile budget
            # (profile switch or catalog correction) without forcing a reload;
            # a different model never takes this shortcut.
            self._tts["required_mb"] = required
            self._tts["model"] = tts_model
        headroom = self.policy.tts_inference_headroom_mb if self.policy.enforce_peak_reserve else 0
        needed = headroom if resident else required + headroom
        if resident and (not headroom or int(budget.get("usable_free_mb") or 0) >= needed):
            # TTS model already resident; no additional reservation needed.
            return {
                "ok": True,
                "already_resident": True,
                "state": self._tts.get("state"),
                "required_mb": required,
                "decision": self._record(
                    "tts_already_resident",
                    reason=reason,
                    model=tts_model,
                    required_mb=required,
                    profile=self.policy.tts_decoder_profile,
                ),
                "budget": budget,
            }
        if not resident and int(budget["usable_free_mb"]) >= needed:
            # Enough VRAM already free: keep Ollama resident (no load cycles).
            decision_base["unloaded_models"] = []
            res = self._reserve_tts_locked(
                tts_model,
                required,
                reason=reason,
                extra={"budget": budget, "unloaded_models": []},
                voice_turn_id=voice_turn_id,
            )
            if res.get("ok"):
                self._record(
                    "tts_no_unload_needed",
                    reason=reason,
                    model=tts_model,
                    usable_free_mb=budget["usable_free_mb"],
                    required_mb=required,
                )
            return res

        unloaded: list[str] = []
        if self.policy.demand_unload_ollama and ok_loaded:
            if _is_cancelled(cancel_event):
                self._record("tts_reservation_cancelled", reason=reason, when="before_ollama_unload")
                return {"ok": False, "error": "cancelled", "decision": self._decisions[-1]}
            # Preferred: unload the model that just finished its inference.
            targets: list[str] = []
            if just_used_ollama:
                targets.append(just_used_ollama)
            for item in sorted(loaded, key=lambda m: float(m.get("vram_mb", 0)), reverse=True):
                name = str(item.get("name"))
                if name not in targets:
                    targets.append(name)
            unload_dec = self._unload_ollama_models_locked(
                targets,
                decision="ollama_unload_for_tts",
                reason=reason,
            )
            unloaded = list(unload_dec.get("unloaded_models") or [])
            if unloaded:
                # Give the driver/Ollama a short bounded settle window, then
                # re-read real telemetry.  Tests update the fake probe instantly.
                waited_ms = 0
                step_ms = 50
                while True:
                    if _is_cancelled(cancel_event):
                        self._record("tts_reservation_cancelled", reason=reason, when="after_ollama_unload")
                        return {"ok": False, "error": "cancelled", "decision": self._decisions[-1]}
                    _ok2, loaded2, _err2 = self._loaded_ollama()
                    budget2 = self._budget_locked(target_model=None, loaded=loaded2)
                    if int(budget2.get("usable_free_mb") or 0) >= needed:
                        budget = budget2
                        break
                    if waited_ms >= self.policy.unload_settle_ms:
                        budget = budget2
                        break
                    self._sleep(step_ms / 1000.0)
                    waited_ms += step_ms
            else:
                budget = self._budget_locked(target_model=None)
        if _is_cancelled(cancel_event):
            self._record("tts_reservation_cancelled", reason=reason, when="before_reserve")
            return {"ok": False, "error": "cancelled", "decision": self._decisions[-1]}
        if int(budget.get("usable_free_mb") or 0) < needed:
            self._record(
                "tts_reservation_denied",
                **decision_base,
                unloaded_models=unloaded,
                deny_reason="tts_vram_insufficient_no_silent_voice_fallback",
            )
            self.last_error = "tts_vram_insufficient"
            return {
                "ok": False,
                "error": "tts_vram_insufficient_no_silent_voice_fallback",
                "required_mb": required,
                "usable_free_mb": budget.get("usable_free_mb"),
                "unloaded_models": unloaded,
                "decision": self._decisions[-1],
                "budget": budget,
            }
        if resident:
            return {
                "ok": True,
                "already_resident": True,
                "state": self._tts.get("state"),
                "required_mb": required,
                "unloaded_models": unloaded,
                "decision": self._record("tts_already_resident", reason=reason, model=tts_model,
                                         required_mb=required, profile=self.policy.tts_decoder_profile,
                                         unloaded_models=unloaded),
                "budget": budget,
            }
        res = self._reserve_tts_locked(
            tts_model,
            required,
            reason=reason,
            extra={"budget": budget, "unloaded_models": unloaded},
            voice_turn_id=voice_turn_id,
        )
        if res.get("ok"):
            self._record(
                "tts_admitted_after_ollama_unload",
                reason=reason,
                model=tts_model,
                required_mb=required,
                unloaded_models=unloaded,
                usable_free_mb=budget.get("usable_free_mb"),
            )
        return res

    # ------------------------------------------------------------- public API
    def vram_budget(self, target_model: str | None = None) -> dict[str, Any]:
        with self._lock:
            return self._budget_locked(target_model=target_model)

    def begin_inference(
        self,
        turn_id: str,
        model: str | None = None,
        *,
        voice_output: bool = False,
        lease_ttl_sec: int = 120,
        cancel_event: Any | None = None,
        voice_turn_id: str | None = None,
    ) -> dict[str, Any]:
        """Admit one local LLM inference; parallel inference is rejected."""
        if not isinstance(turn_id, str) or not turn_id.strip():
            raise ValueError("residency_turn_id_invalid")
        requested_model = model or getattr(self._rc, "default_gpu_model", "qwen3:8b")
        recovery_probe = self._probe_tts_status_for_recovery(caller_voice_turn_id=voice_turn_id)
        with self._lock:
            if _is_cancelled(cancel_event):
                self._record("llm_inference_cancelled", turn_id=turn_id, model=requested_model)
                return {
                    "granted": False,
                    "error": "user_cancel",
                    "model": requested_model,
                    "turn_id": turn_id,
                    "decision": self._decisions[-1],
                }
            self._maybe_unload_idle_tts_locked(cancel_event=cancel_event)
            if _is_cancelled(cancel_event):
                self._record("llm_inference_cancelled", turn_id=turn_id, model=requested_model, when="after_idle_tts_check")
                return {
                    "granted": False,
                    "error": "user_cancel",
                    "model": requested_model,
                    "turn_id": turn_id,
                    "decision": self._decisions[-1],
                }
            if turn_id in self._active:
                self._record("llm_inference_duplicate_denied", turn_id=turn_id, model=requested_model)
                self._counters["llm_denied"] += 1
                return {
                    "granted": False,
                    "error": "turn_already_active",
                    "model": requested_model,
                    "turn_id": turn_id,
                    "decision": self._decisions[-1],
                }
            if self._active:
                active_ids = sorted(self._active)
                self._record(
                    "llm_inference_parallel_denied",
                    turn_id=turn_id,
                    model=requested_model,
                    active_turns=active_ids,
                )
                self._counters["llm_denied"] += 1
                return {
                    "granted": False,
                    "error": "inference_already_active",
                    "model": requested_model,
                    "turn_id": turn_id,
                    "active_turns": active_ids,
                    "decision": self._decisions[-1],
                }
            if _is_cpu_model(requested_model):
                # Explicit CPU inference: local and functional without GPU
                # budget or Ollama unload.  Single-inference tracking still applies.
                self._active[turn_id] = {
                    "lease_id": None,
                    "fencing_token": None,
                    "model": "cpu",
                    "requested_model": "cpu",
                    "required_mb": 0,
                    "voice_output": bool(voice_output),
                    "started_at": self._now(),
                    "strategy": "cpu",
                }
                self._counters["llm_granted"] += 1
                decision = self._record(
                    "llm_inference_admitted_cpu",
                    turn_id=turn_id,
                    model="cpu",
                    requested_model=requested_model,
                    required_mb=0,
                    voice_output=bool(voice_output),
                    strategy="cpu",
                )
                return {
                    "granted": True,
                    "turn_id": turn_id,
                    "model": "cpu",
                    "requested_model": requested_model,
                    "model_override": None,
                    "required_mb": 0,
                    "strategy": "cpu",
                    "ollama_options": None,
                    "already_resident": False,
                    "lease": None,
                    "decision": decision,
                    "budget": self._budget_locked(target_model=None),
                }
            required = self._model_vram_mb(requested_model)
            if required is None:
                self._record("llm_inference_denied", turn_id=turn_id, model=requested_model, reason="vram_model_unknown")
                self._counters["llm_denied"] += 1
                return {
                    "granted": False,
                    "error": "vram_model_unknown",
                    "model": requested_model,
                    "turn_id": turn_id,
                    "decision": self._decisions[-1],
                }
            ok_loaded, loaded, _err = self._loaded_ollama()
            if self._tts.get("state") in ("reserved", "active"):
                self._recover_stale_tts_locked(
                    "inference_waiting_for_tts_end", probe_result=recovery_probe
                )
            tts_state = self._tts.get("state")
            if tts_state in ("reserved", "active"):
                # Never interrupt an active or pending TTS playback/load.  Barge-in
                # must first deliver its playback cancelled/ended event.
                self._record(
                    "llm_inference_denied_tts_active",
                    turn_id=turn_id,
                    model=requested_model,
                    tts_state=tts_state,
                    tts_model=self._tts.get("model"),
                )
                self._counters["llm_denied"] += 1
                self.last_error = "tts_playback_active"
                return {
                    "granted": False,
                    "error": "tts_playback_active",
                    "model": requested_model,
                    "turn_id": turn_id,
                    "tts_state": tts_state,
                    "decision": self._decisions[-1],
                    "budget": self._budget_locked(target_model=requested_model, loaded=loaded),
                }
            budget = self._budget_locked(target_model=requested_model, loaded=loaded)
            # The catalog estimates what loading costs; a loaded model costs what it measurably occupies.
            if budget.get("target_loaded_mb"):
                required = min(required, int(budget["target_loaded_mb"]))
            telemetry_available = bool(budget.get("available"))
            if not telemetry_available:
                # LOCAL must stay usable when telemetry is unavailable.  The
                # existing ResourceCoordinator lease checks (gaming, fencing)
                # remain mandatory; no VRAM value is fabricated.
                self._record(
                    "llm_telemetry_unavailable_degraded",
                    turn_id=turn_id,
                    model=requested_model,
                    required_mb=required,
                )
            if telemetry_available and tts_state == "idle_resident" and self._tts.get("resident"):
                # usable_for_target includes an already loaded target model, which must not be paid twice.
                if int(budget.get("usable_for_target_mb") or 0) < required + self._pending_tts_growth_mb():
                    unload_dec = self._tts_unload_locked("llm_needs_vram", cancel_event=cancel_event)
                    if _is_cancelled(cancel_event):
                        self._record("llm_inference_cancelled", turn_id=turn_id, model=requested_model, when="after_tts_unload")
                        return {
                            "granted": False,
                            "error": "user_cancel",
                            "model": requested_model,
                            "turn_id": turn_id,
                            "decision": self._decisions[-1],
                        }
                    if unload_dec.get("decision") == "tts_unload_skipped_active":
                        self._record(
                            "llm_inference_denied_tts_active",
                            turn_id=turn_id,
                            model=requested_model,
                            tts_state="busy_at_voice",
                            tts_model=self._tts.get("model"),
                        )
                        self._counters["llm_denied"] += 1
                        self.last_error = "tts_playback_active"
                        return {
                            "granted": False,
                            "error": "tts_playback_active",
                            "model": requested_model,
                            "turn_id": turn_id,
                            "tts_state": "busy_at_voice",
                            "decision": self._decisions[-1],
                            "budget": self._budget_locked(target_model=requested_model, loaded=loaded),
                        }
                    if unload_dec.get("decision") == "tts_unloaded":
                        _ok2, loaded, _err2 = self._loaded_ollama()
                        budget = self._budget_locked(target_model=requested_model, loaded=loaded)
                if self._tts.get("resident"):
                    # TTS resident and no unload interface/confirmation: fail
                    # honestly instead of interrupting the voice engine.
                    needed = required + self._pending_tts_growth_mb()
                    if int(budget.get("usable_free_mb") or 0) < needed and int(budget.get("usable_for_target_mb") or 0) < needed:
                        self._record(
                            "llm_inference_denied_tts_resident",
                            turn_id=turn_id,
                            model=requested_model,
                            reason="tts_resident_no_unload_interface",
                            required_mb=required,
                            usable_free_mb=budget.get("usable_free_mb"),
                            tts_model=self._tts.get("model"),
                        )
                        self._counters["llm_denied"] += 1
                        self.last_error = "tts_resident_no_unload_interface"
                        return {
                            "granted": False,
                            "error": "tts_resident_no_unload_interface",
                            "model": requested_model,
                            "turn_id": turn_id,
                            "decision": self._decisions[-1],
                            "budget": budget,
                        }

            effective_model = requested_model
            effective_required = required
            strategy = "unchanged"
            model_override: str | None = None
            ollama_options: dict[str, Any] | None = None
            target_loaded = int(budget.get("target_loaded_mb") or 0)
            usable_for_target = int(budget.get("usable_for_target_mb") or 0) - self._pending_tts_growth_mb()
            if not telemetry_available:
                usable_for_target = effective_required

            if usable_for_target < effective_required:
                # Explicit strategy 1: smaller local model, only when configured.
                if (
                    self.policy.allow_smaller_llm
                    and self.policy.smaller_llm_model
                    and self.policy.smaller_llm_model != requested_model
                ):
                    smaller = self.policy.smaller_llm_model
                    smaller_mb = self._model_vram_mb(smaller)
                    if smaller_mb is not None and smaller_mb < effective_required:
                        smaller_loaded = int(
                            round(sum(float(m.get("vram_mb", 0)) for m in loaded if m.get("name") == smaller))
                        )
                        # Same unclamped arithmetic as for the target model above.
                        smaller_usable = (
                            int(budget.get("free_mb") or 0) - self.policy.safety_reserve_mb + smaller_loaded
                            if smaller_loaded
                            else int(budget["usable_free_mb"])
                        )
                        if smaller_usable >= smaller_mb:
                            strategy = "smaller_llm"
                            model_override = smaller
                            effective_model = smaller
                            effective_required = smaller_mb
                            self._counters["smaller_llm_selected"] += 1
                            self._record(
                                "llm_strategy_smaller_model",
                                turn_id=turn_id,
                                requested_model=requested_model,
                                selected_model=smaller,
                                requested_mb=required,
                                selected_mb=smaller_mb,
                                usable_mb=smaller_usable,
                            )
                # Explicit strategy 2: partial/full CPU offload (num_gpu layers).
                if usable_for_target < effective_required and self.policy.allow_cpu_offload:
                    layers_cfg = self.policy.cpu_offload_gpu_layers
                    if layers_cfg is not None:
                        total_layers = int(
                            self.policy.model_layers.get(effective_model, DEFAULT_MODEL_LAYERS)
                        )
                        layers = max(0, min(int(layers_cfg), total_layers))
                        gpu_mb = int(math.ceil(effective_required * (layers / total_layers)))
                        if usable_for_target >= gpu_mb:
                            strategy = "cpu_offload"
                            effective_required = gpu_mb
                            ollama_options = {"num_gpu": layers}
                            self._counters["cpu_offload_selected"] += 1
                            self._record(
                                "llm_strategy_cpu_offload",
                                turn_id=turn_id,
                                model=effective_model,
                                num_gpu=layers,
                                requested_mb=required,
                                gpu_mb=gpu_mb,
                                total_layers=total_layers,
                            )

            if usable_for_target < effective_required:
                self._record(
                    "llm_inference_denied",
                    turn_id=turn_id,
                    model=requested_model,
                    reason="vram_insufficient",
                    required_mb=effective_required,
                    usable_mb=usable_for_target,
                    budget=budget,
                    strategy=strategy,
                )
                self._counters["llm_denied"] += 1
                self.last_error = "vram_insufficient"
                return {
                    "granted": False,
                    "error": "vram_insufficient",
                    "model": requested_model,
                    "effective_model": effective_model,
                    "required_mb": effective_required,
                    "usable_mb": usable_for_target,
                    "turn_id": turn_id,
                    "strategy": strategy,
                    "model_override": None,
                    "ollama_options": None,
                    "decision": self._decisions[-1],
                    "budget": budget,
                }

            # Avoid an unnecessary model switch if the requested model is already loaded.
            if not target_loaded and effective_model == requested_model:
                pass
            lease_res = self._rc.request_lease(
                holder_component="vortek-residency",
                workload_kind="interactive_llm",
                priority=1,
                vram_mb=effective_required,
                ram_mb=450,
                cpu_threads=2,
                network_class="local",
                ttl_sec=max(10, min(int(lease_ttl_sec), 3600)),
                preemptible=True,
            )
            if not lease_res.get("granted"):
                lease = lease_res.get("lease") or {}
                deny_reason = str(lease.get("deny_reason") or "lease_denied")
                self._record(
                    "llm_inference_denied",
                    turn_id=turn_id,
                    model=requested_model,
                    effective_model=effective_model,
                    reason=deny_reason,
                    required_mb=effective_required,
                    budget=budget,
                )
                self._counters["llm_denied"] += 1
                self.last_error = deny_reason
                return {
                    "granted": False,
                    "error": deny_reason,
                    "model": requested_model,
                    "effective_model": effective_model,
                    "turn_id": turn_id,
                    "strategy": strategy,
                    "leasing": lease,
                    "decision": self._decisions[-1],
                    "budget": budget,
                }
            lease = lease_res.get("lease") or {}
            if effective_model in self.policy.managed_ollama_models:
                self._owned_ollama.add(effective_model)
            # If the model is already loaded, remember it as owned too (no warm call).
            if target_loaded or any(self._catalog_matches(effective_model, m.get("name", "")) for m in loaded):
                self._owned_ollama.add(effective_model)
            self._active[turn_id] = {
                "lease_id": lease.get("lease_id"),
                "fencing_token": lease.get("fencing_token"),
                "model": effective_model,
                "requested_model": requested_model,
                "required_mb": effective_required,
                "voice_output": bool(voice_output),
                "started_at": self._now(),
                "strategy": strategy,
            }
            self._counters["llm_granted"] += 1
            decision = self._record(
                "llm_inference_admitted",
                turn_id=turn_id,
                model=effective_model,
                requested_model=requested_model,
                required_mb=effective_required,
                voice_output=bool(voice_output),
                strategy=strategy,
                already_resident=bool(target_loaded),
                lease_id=lease.get("lease_id"),
                fencing_token=lease.get("fencing_token"),
                usable_mb=usable_for_target,
            )
            return {
                "granted": True,
                "turn_id": turn_id,
                "model": effective_model,
                "requested_model": requested_model,
                "model_override": model_override,
                "required_mb": effective_required,
                "strategy": strategy,
                "ollama_options": ollama_options,
                "already_resident": bool(target_loaded),
                "lease": lease,
                "decision": decision,
                "budget": self._budget_locked(target_model=effective_model),
            }

    def end_inference(
        self,
        turn_id: str,
        *,
        outcome: str = "completed",
        expect_tts: bool = False,
        tts_model: str | None = None,
        model: str | None = None,
        cancel_event: Any | None = None,
        voice_turn_id: str | None = None,
    ) -> dict[str, Any]:
        """Released after confirmed worker end; optionally prepares TTS VRAM."""
        recovery_probe = (
            self._probe_tts_status_for_recovery(ignore_active=True)
            if (expect_tts and not _is_cancelled(cancel_event))
            else None
        )
        with self._lock:
            active = self._active.pop(turn_id, None)
            if active is None:
                self._record("inference_end_ignored", turn_id=turn_id, reason="not_active")
                return {"ok": False, "error": "inference_not_active", "decision": self._decisions[-1]}
            lease_id = active.get("lease_id")
            token = active.get("fencing_token")
            release_code = self._lease_release_locked(
                str(lease_id) if lease_id else None,
                token if isinstance(token, int) else None,
            )
            released = release_code in ("released", "lease_not_found")
            active_model = str(active.get("model"))
            model_hint_mismatch = bool(model and model != active_model)
            cancelled = _is_cancelled(cancel_event)
            effective_expect_tts = bool(expect_tts) and not cancelled
            tts_res: dict[str, Any] | None = None
            if effective_expect_tts:
                target_tts = tts_model or self.policy.tts_model
                tts_res = self._ensure_tts_vram_locked(
                    target_tts,
                    reason="confirmed_inference_end",
                    just_used_ollama=active_model,
                    cancel_event=cancel_event,
                    voice_turn_id=voice_turn_id,
                    recovery_probe=recovery_probe,
                )
            decision = self._record(
                "inference_end_confirmed",
                turn_id=turn_id,
                outcome=str(outcome)[:32],
                model=active_model,
                expect_tts=effective_expect_tts,
                cancelled=cancelled,
                lease_released=released,
                lease_release_code=release_code,
                model_hint_mismatch=model_hint_mismatch,
                tts=(
                    {
                        "ok": bool(tts_res.get("ok")),
                        "already_reserved": bool(tts_res.get("already_reserved")),
                        "error": tts_res.get("error"),
                    }
                    if tts_res is not None
                    else None
                ),
            )
            out: dict[str, Any] = {
                "ok": True,
                "turn_id": turn_id,
                "model": active_model,
                "cancelled": cancelled,
                "lease_released": released,
                "tts": tts_res,
                "decision": decision,
                "budget": self._budget_locked(),
            }
            if tts_res is not None and not tts_res.get("ok", False):
                out["ok"] = False
                out["error"] = tts_res.get("error")
            return out

    def cancel_tts_reservation(
        self, reason: str = "cancelled_before_playback", *, voice_turn_id: str | None = None
    ) -> dict[str, Any]:
        """Cancel a pending TTS reservation that has not started playback."""
        with self._lock:
            if self._tts.get("state") != "reserved":
                return {"ok": False, "error": "no_pending_tts_reservation", "state": self._tts.get("state")}
            if voice_turn_id is not None:
                current = self._tts.get("voice_turn_id")
                if current != voice_turn_id:
                    decision = self._record(
                        "tts_reservation_cancel_rejected",
                        reason=reason,
                        voice_turn_id=voice_turn_id,
                        current_voice_turn_id=current,
                        why="voice_turn_mismatch",
                    )
                    return {
                        "ok": False,
                        "error": "voice_turn_mismatch",
                        "state": "reserved",
                        "decision": decision,
                    }
            lease_release_code = self._release_tts_lease_locked()
            if lease_release_code not in ("released", "lease_not_found"):
                decision = self._record(
                    "tts_reservation_cancel_release_failed",
                    reason=reason,
                    state="reserved",
                    error=lease_release_code,
                )
                return {
                    "ok": False,
                    "error": lease_release_code,
                    "state": "reserved",
                    "decision": decision,
                }
            self._tts.update(
                {
                    "state": "unloaded",
                    "resident": False,
                    "model": None,
                    "required_mb": 0,
                    "voice_turn_id": None,
                    "last_used": self._now(),
                    "last_event": "tts_reservation_cancelled",
                }
            )
            decision = self._record(
                "tts_reservation_cancelled",
                reason=reason,
                lease_release_code=lease_release_code,
            )
            return {"ok": True, "state": "unloaded", "decision": decision}

    def ensure_tts_vram(
        self,
        tts_model: str | None = None,
        *,
        reason: str = "explicit",
        just_used_ollama: str | None = None,
        cancel_event: Any | None = None,
        voice_turn_id: str | None = None,
    ) -> dict[str, Any]:
        recovery_probe = self._probe_tts_status_for_recovery()
        with self._lock:
            return self._ensure_tts_vram_locked(
                tts_model or self.policy.tts_model,
                reason=reason,
                just_used_ollama=just_used_ollama,
                cancel_event=cancel_event,
                voice_turn_id=voice_turn_id,
                recovery_probe=recovery_probe,
            )

    def note_tts_event(self, envelope: Any) -> dict[str, Any] | None:
        """Consume an existing ``ferrum.voice.v1`` event for residency state."""
        if (
            not isinstance(envelope, dict)
            or envelope.get("proto") != "ferrum.voice.v1"
            or not isinstance(envelope.get("type"), str)
            or not isinstance(envelope.get("data"), dict)
        ):
            return None
        etype = envelope["type"]
        data = envelope["data"]
        phase = data.get("phase")
        voice_tid = _voice_turn_id(data)
        with self._lock:
            self._counters["tts_events"] += 1
            state = self._tts.get("state")
            if etype == "voice.playback" and phase in ("started", "ended", "cancelled", "error"):
                self._tts["last_event"] = f"voice.playback.{phase}"
                self._observe_free_vram_locked()
                if phase == "started":
                    if state not in ("reserved", "idle_resident", "unloaded", "active"):
                        return None
                    current = self._tts.get("voice_turn_id")
                    if state == "active" and current and voice_tid and voice_tid != current:
                        return self._record("tts_playback_event_turn_mismatch", phase=phase)
                    if voice_tid and self._is_finished_voice_turn(voice_tid) and voice_tid != current:
                        return self._record("tts_playback_event_ignored_stale_turn", phase=phase)
                    self._tts.update(
                        {
                            "state": "active",
                            "resident": True,
                            "playback_started_at": self._now(),
                            "last_used": self._now(),
                            "voice_turn_id": voice_tid or current,
                            "required_mb": int(self._tts.get("required_mb") or self.policy.tts_admission_budget_mb(str(self._tts.get("model") or self.policy.tts_model)) or 0),
                            "model": self._tts.get("model") or self.policy.tts_model,
                        }
                    )
                    return self._record(
                        "tts_playback_started",
                        model=self._tts.get("model"),
                        required_mb=self._tts.get("required_mb"),
                    )
                # ended / cancelled / error
                if state == "reserved":
                    if phase == "ended":
                        current = self._tts.get("voice_turn_id")
                        if voice_tid and self._is_finished_voice_turn(voice_tid):
                            return self._record("tts_playback_event_ignored_stale_turn", phase=phase)
                        if current and voice_tid and voice_tid != current:
                            return self._record("tts_playback_event_turn_mismatch", phase=phase)
                        if current and not voice_tid:
                            return self._record("tts_playback_event_turn_missing", phase=phase)
                        if not current and voice_tid:
                            # Uncorrelated reservation: a foreign turn ID is not
                            # proof that the pending TTS reservation ended.  Ignore
                            # it and let the reservation TTL handle cleanup.
                            return self._record(
                                "tts_playback_event_ignored_uncorrelated_turn", phase=phase
                            )
                        # A playback end without an observed start for the current
                        # (or uncorrelated-without-ID) reservation: release the pending lease
                        # instead of leaving it until TTL.  Old turn IDs are
                        # filtered above by finished-storage or expected-turn match.
                        release_code = self._release_tts_lease_locked()
                        if release_code not in ("released", "lease_not_found"):
                            return self._record(
                                "tts_playback_release_failed",
                                phase=phase,
                                state=state,
                                model=self._tts.get("model"),
                                error=release_code,
                            )
                        self._mark_finished_voice_turn(voice_tid or current)
                        self._tts.update(
                            {
                                "state": "idle_resident",
                                "resident": True,
                                "voice_turn_id": None,
                                "last_used": self._now(),
                                "last_event": "voice.playback.ended",
                            }
                        )
                        return self._record(
                            "tts_playback_released_without_started",
                            phase=phase,
                            model=self._tts.get("model"),
                            lease_release_code=release_code,
                        )
                    if self._is_finished_voice_turn(voice_tid):
                        return self._record("tts_playback_event_ignored_stale_turn", phase=phase)
                    if phase == "error":
                        release_code = self._release_tts_lease_locked()
                        if release_code not in ("released", "lease_not_found"):
                            return self._record(
                                "tts_playback_release_failed",
                                phase=phase,
                                state=state,
                                model=self._tts.get("model"),
                                error=release_code,
                            )
                        self._mark_finished_voice_turn(voice_tid)
                        self._tts.update(
                            {
                                "state": "unloaded",
                                "resident": False,
                                "voice_turn_id": None,
                                "last_used": self._now(),
                                "last_event": "voice.playback.error",
                            }
                        )
                        return self._record(
                            "tts_playback_error_not_resident",
                            model=self._tts.get("model"),
                            lease_release_code=release_code,
                        )
                    self._mark_finished_voice_turn(voice_tid)
                    return self.cancel_tts_reservation("playback_cancelled_before_started")
                current = self._tts.get("voice_turn_id")
                if self._is_finished_voice_turn(voice_tid) and voice_tid != current:
                    return self._record("tts_playback_event_ignored_stale_turn", phase=phase)
                if state == "active":
                    if current and voice_tid and voice_tid != current:
                        return self._record("tts_playback_event_turn_mismatch", phase=phase)
                    if current and not voice_tid:
                        return self._record("tts_playback_event_turn_missing", phase=phase)
                release_code = None
                if state in ("reserved", "active"):
                    release_code = self._release_tts_lease_locked()
                    if release_code not in ("released", "lease_not_found"):
                        return self._record(
                            "tts_playback_release_failed",
                            phase=phase,
                            state=state,
                            model=self._tts.get("model"),
                            error=release_code,
                        )
                if state in ("reserved", "active", "idle_resident"):
                    self._mark_finished_voice_turn(voice_tid or current)
                    self._tts.update(
                        {
                            "state": "idle_resident",
                            "resident": True,
                            "voice_turn_id": None,
                            "last_used": self._now(),
                            "last_event": f"voice.playback.{phase}",
                        }
                    )
                    return self._record(
                        "tts_playback_released_idle",
                        phase=phase,
                        model=self._tts.get("model"),
                        tts_idle_unload_ms=self.policy.tts_idle_unload_ms,
                        lease_release_code=release_code,
                    )
                self._mark_finished_voice_turn(voice_tid)
                return self._record("tts_playback_event_ignored_idle", phase=phase)
            if etype == "voice.barge_in" and phase in ("detected", "stop", "preempted"):
                self._tts["last_event"] = f"voice.barge_in.{phase}"
                if self._is_finished_voice_turn(voice_tid):
                    return self._record("tts_barge_in_ignored_stale_turn", phase=phase)
                if state == "reserved":
                    current = self._tts.get("voice_turn_id")
                    if current and voice_tid and voice_tid != current:
                        return self._record("tts_barge_in_turn_mismatch", phase=phase)
                    if voice_tid:
                        self._mark_finished_voice_turn(voice_tid)
                    return self.cancel_tts_reservation("barge_in_before_playback")
                if state == "active" and phase == "preempted":
                    current = self._tts.get("voice_turn_id")
                    if current and voice_tid and voice_tid != current:
                        return self._record("tts_barge_in_turn_mismatch", phase=phase)
                    if current and not voice_tid:
                        return self._record("tts_barge_in_turn_missing", phase=phase)
                    release_code = self._release_tts_lease_locked()
                    if release_code not in ("released", "lease_not_found"):
                        return self._record(
                            "tts_barge_in_preempted_release_failed",
                            phase=phase,
                            state=state,
                            model=self._tts.get("model"),
                            error=release_code,
                        )
                    if release_code == "lease_not_found":
                        self._record(
                            "tts_barge_in_preempted_lease_already_gone",
                            phase=phase,
                            state=state,
                            model=self._tts.get("model"),
                        )
                    self._mark_finished_voice_turn(voice_tid or current)
                    self._tts.update(
                        {
                            "state": "idle_resident",
                            "resident": True,
                            "voice_turn_id": None,
                            "last_used": self._now(),
                            "last_event": "voice.barge_in.preempted",
                        }
                    )
                    return self._record(
                        "tts_barge_in_preempted",
                        phase=phase,
                        model=self._tts.get("model"),
                        lease_release_code=release_code,
                    )
                return self._record("tts_barge_in_observed", phase=phase, state=state)
            if etype == "voice.turn" and phase in ("cancelled", "stopped", "preempted"):
                self._tts["last_event"] = f"voice.turn.{phase}"
                if self._is_finished_voice_turn(voice_tid):
                    return self._record("tts_turn_cancelled_ignored_stale_turn", phase=phase)
                if state == "reserved":
                    current = self._tts.get("voice_turn_id")
                    if current and voice_tid and voice_tid != current:
                        return self._record("tts_turn_cancelled_turn_mismatch", phase=phase)
                    if voice_tid:
                        self._mark_finished_voice_turn(voice_tid)
                    return self.cancel_tts_reservation(f"voice_turn_{phase}_before_playback")
                if state == "active":
                    current = self._tts.get("voice_turn_id")
                    if current and voice_tid and voice_tid != current:
                        return self._record("tts_turn_cancelled_turn_mismatch", phase=phase)
                    if current and not voice_tid:
                        return self._record("tts_turn_cancelled_turn_missing", phase=phase)
                    release_code = self._release_tts_lease_locked()
                    if release_code not in ("released", "lease_not_found"):
                        return self._record(
                            "tts_turn_cancelled_release_failed",
                            phase=phase,
                            state=state,
                            model=self._tts.get("model"),
                            error=release_code,
                        )
                    if release_code == "lease_not_found":
                        self._record(
                            "tts_turn_cancelled_lease_already_gone",
                            phase=phase,
                            state=state,
                            model=self._tts.get("model"),
                        )
                    self._mark_finished_voice_turn(voice_tid or current)
                    self._tts.update(
                        {
                            "state": "idle_resident",
                            "resident": True,
                            "voice_turn_id": None,
                            "last_used": self._now(),
                            "last_event": f"voice.turn.{phase}",
                        }
                    )
                    return self._record(
                        "tts_turn_cancelled",
                        phase=phase,
                        model=self._tts.get("model"),
                        lease_release_code=release_code,
                    )
                return self._record("tts_turn_cancelled_observed", phase=phase, state=state)
            if etype == "voice.error":
                self._tts["last_event"] = "voice.error"
                current = self._tts.get("voice_turn_id")
                if state in ("reserved", "active"):
                    # Correlate like voice.turn/voice.barge_in: only the own
                    # turn (or an uncorrelated reservation without any ID) may
                    # release a reservation or active playback.
                    if current:
                        if (
                            not voice_tid
                            or voice_tid != current
                            or self._is_finished_voice_turn(voice_tid)
                        ):
                            reason = (
                                "voice_turn_missing"
                                if not voice_tid
                                else (
                                    "voice_turn_mismatch"
                                    if voice_tid != current
                                    else "stale_turn"
                                )
                            )
                            return self._record(
                                "tts_error_event_ignored_turn_mismatch",
                                state=state,
                                voice_turn_id=voice_tid,
                                current_voice_turn_id=current,
                                reason=reason,
                            )
                    elif voice_tid:
                        return self._record(
                            "tts_error_event_ignored_turn_mismatch",
                            state=state,
                            voice_turn_id=voice_tid,
                            current_voice_turn_id=None,
                            reason="uncorrelated_reservation",
                        )
                    release_code = self._release_tts_lease_locked()
                    if release_code not in ("released", "lease_not_found"):
                        return self._record(
                            "tts_error_release_failed",
                            state=state,
                            model=self._tts.get("model"),
                            error=release_code,
                        )
                    self._mark_finished_voice_turn(voice_tid or current)
                    self._tts.update(
                        {
                            "state": "unloaded",
                            "resident": False,
                            "voice_turn_id": None,
                            "last_used": self._now(),
                            "last_event": "voice.error",
                        }
                    )
                    return self._record(
                        "tts_error_released",
                        model=self._tts.get("model"),
                        voice_turn_id=voice_tid or current,
                        lease_release_code=release_code,
                    )
                if self._is_finished_voice_turn(voice_tid):
                    return self._record("tts_error_ignored_stale_turn")
            return None

    def hybrid_routing_criteria(self, *, cloud_consent: bool = False) -> dict[str, Any]:
        """Read-only VRAM criterion prepared for the existing HYBRID routing.

        It never calls a cloud provider and never triggers cloud use on its own.
        A gateway may only consider cloud when its existing opt-in and the
        per-request consent are already present and true.
        """
        with self._lock:
            _ok, loaded, _err = self._loaded_ollama()
            budget = self._budget_locked(loaded=loaded)
            default_model = getattr(self._rc, "default_gpu_model", "qwen3:8b")
            required = self._model_vram_mb(default_model)
            if required is None:
                required = max(self.policy.model_vram_mb.values())
            fits_without_unload = int(budget.get("usable_free_mb") or 0) >= required
            fits_after_reclaim = int(budget.get("usable_after_ollama_unload_mb") or 0) >= required
            local_cpu_configured = bool(self.policy.allow_cpu_offload or self.policy.allow_smaller_llm)
            if fits_without_unload:
                recommended = "local_gpu"
                reason = "vram_sufficient"
            elif fits_after_reclaim:
                recommended = "local_gpu_after_unload"
                reason = "vram_sufficient_after_owned_ollama_unload"
            elif local_cpu_configured:
                recommended = "local_reduced"
                reason = "vram_insufficient_explicit_local_strategy"
            else:
                recommended = "local_wait_or_deny"
                reason = "vram_insufficient_no_automatic_degradation"
            cloud_candidate = (not fits_without_unload) and bool(cloud_consent)
            return {
                "schema": "vortek.gpu-routing-criteria.v1",
                "local_gpu_admissible": bool(fits_without_unload or fits_after_reclaim),
                "recommended_local": recommended,
                "reason": reason,
                "required_mb": required,
                "usable_free_mb": budget.get("usable_free_mb"),
                "usable_after_owned_unload_mb": budget.get("usable_after_ollama_unload_mb"),
                "safety_reserve_mb": budget.get("safety_reserve_mb"),
                "local_cpu_strategy_configured": local_cpu_configured,
                "cloud_consideration_allowed": bool(cloud_consent),
                "cloud_candidate_if_consented": cloud_candidate,
                "requires_existing_cloud_consent": True,
                "auto_cloud_triggered": False,
                "note": "Prepared criterion only; VORTEK never starts cloud usage automatically.",
            }

    # ----------------------------------------------------------- diagnostics
    def snapshot(self) -> dict[str, Any]:
        with self._lock:
            _ok, loaded, load_err = self._loaded_ollama()
            budget = self._budget_locked(loaded=loaded)
            tts = {
                "state": self._tts.get("state"),
                "resident": bool(self._tts.get("resident")),
                "model": self._tts.get("model"),
                "required_mb": self._tts.get("required_mb"),
                "lease_present": bool(self._tts.get("lease_id")),
                "voice_turn_id": self._tts.get("voice_turn_id"),
                "last_event": self._tts.get("last_event"),
                "unload_supported": self._tts.get("unload_supported"),
                "tts_idle_unload_ms": self.policy.tts_idle_unload_ms,
            }
            return {
                "schema": "vortek.gpu-residency.v1",
                "timestamp_monotonic": round(self._now(), 3),
                "policy": self.policy.as_dict(),
                "budget": budget,
                "reserve": self._reserve_report(
                    budget, self._model_vram_mb(getattr(self._rc, "default_gpu_model", "qwen3:8b")), loaded
                ),
                "llm": {
                    "active_inferences": [
                        {
                            "turn_id": tid,
                            "model": info.get("model"),
                            "required_mb": info.get("required_mb"),
                            "voice_output": info.get("voice_output"),
                            "strategy": info.get("strategy"),
                        }
                        for tid, info in self._active.items()
                    ],
                    "active_count": len(self._active),
                    "owned_ollama_models": sorted(self._owned_ollama),
                    "loaded_ollama_models": [
                        {"name": m.get("name"), "vram_mb": m.get("vram_mb")} for m in loaded
                    ],
                    "ollama_error": load_err,
                },
                "tts": tts,
                "stt": dict(self._stt),
                "counters": dict(self._counters),
                "decisions": list(self._decisions),
                "last_error": self.last_error,
                "hybrid_routing": self.hybrid_routing_criteria(cloud_consent=False),
                "invariants": {
                    "local_offline_capable": True,
                    "cloud_auto_triggered": False,
                    "silent_voice_quality_fallback": False,
                    "foreign_processes_untouched": True,
                    "unload_only_owned_managed_ollama_models": True,
                },
            }

    # ------------------------------------------------------- external hooks
    def on_external_ollama_unload(self) -> None:
        with self._lock:
            self._owned_ollama.clear()

    def reset_after_gaming(self) -> None:
        with self._lock:
            self._owned_ollama.clear()
            self._release_tts_lease_locked()
            self._tts.update(
                {
                    "state": "unloaded",
                    "resident": False,
                    "model": None,
                    "required_mb": 0,
                    "voice_turn_id": None,
                    "last_event": "gaming_reset",
                }
            )
