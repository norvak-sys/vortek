"""Resource Coordinator: operating profiles, admission control, leases, LRU/unload."""

from __future__ import annotations

import json
import os
import subprocess
import threading
import time
from pathlib import Path
from typing import Any

from .contracts import ModelDescriptor, ResourceError, ValidationError, WorkerError
from .model_catalog import build_catalog, default_models_root, runtime_root
from .profiles import OperatingProfile, get_profile
from .worker import AudioCppServer


SERVER_TASKS = {"tts", "clon", "asr"}


class ResourceCoordinator:
    """Owns audio.cpp server processes and model lifecycle on the target host."""

    def __init__(
        self,
        *,
        profile: str = "balanced",
        models_root: Path | None = None,
        work_dir: Path | None = None,
        threads: int = 8,
        port_map: dict[str, int] | None = None,
    ):
        self.profile: OperatingProfile = get_profile(profile)
        self.models_root = models_root or default_models_root()
        self.catalog: dict[str, ModelDescriptor] = build_catalog(self.models_root)
        env_work_dir = os.environ.get("FERRUM_AUDIO_WORK_DIR", "").strip()
        if work_dir is None and env_work_dir:
            work_dir = Path(env_work_dir)
        self.work_dir = work_dir or (runtime_root() / "run")
        self.work_dir.mkdir(parents=True, exist_ok=True)
        self.threads = threads
        if port_map is None:
            env_ports = os.environ.get("FERRUM_AUDIO_PORTS", "").strip()
            if env_ports:
                try:
                    loaded = json.loads(env_ports)
                    if isinstance(loaded, dict):
                        port_map = {str(k): int(v) for k, v in loaded.items()}
                except Exception:  # noqa: BLE001
                    port_map = None
        self.port_map = port_map or {"cuda": 8801, "cpu": 8802, "vulkan": 8803}
        self.servers: dict[str, AudioCppServer] = {}
        self._lock = threading.RLock()
        self._leases: dict[str, dict[str, Any]] = {}
        self._resident_by_backend: dict[str, str] = {}
        self._epoch = 0
        self._last_activity = time.monotonic()
        self.events: list[dict[str, Any]] = []
        self._idle_stop = threading.Event()
        self._idle_thread: threading.Thread | None = None

    # ------------------------------------------------------------------ events
    def _event(self, kind: str, **data: Any) -> dict[str, Any]:
        ev = {"ts": time.time(), "kind": kind, "profile": self.profile.name, **data}
        self.events.append(ev)
        if len(self.events) > 500:
            self.events = self.events[-500:]
        return ev

    @property
    def epoch(self) -> int:
        return self._epoch

    # ------------------------------------------------------------------ memory
    def gpu_memory(self) -> dict[str, Any]:
        try:
            out = subprocess.check_output(
                [
                    "nvidia-smi",
                    "--query-gpu=name,memory.total,memory.used,memory.free,utilization.gpu",
                    "--format=csv,noheader,nounits",
                ],
                timeout=5,
                stderr=subprocess.DEVNULL,
                text=True,
            ).strip().splitlines()
            if not out:
                return {"available": False}
            parts = [p.strip() for p in out[0].split(",")]
            return {
                "available": True,
                "name": parts[0],
                "total_mb": float(parts[1]),
                "used_mb": float(parts[2]),
                "free_mb": float(parts[3]),
                "utilization_pct": float(parts[4]) if len(parts) > 4 else None,
            }
        except Exception:  # noqa: BLE001
            return {"available": False}

    def _server_models(self, backend: str) -> list[ModelDescriptor]:
        out: list[ModelDescriptor] = []
        for m in self.catalog.values():
            if m.task not in SERVER_TASKS:
                continue
            if backend not in m.backend_support:
                continue
            if not Path(m.path).is_file():
                continue
            out.append(m)
        return out

    def get_server(self, backend: str) -> AudioCppServer:
        with self._lock:
            if backend not in self.profile.backends:
                raise ResourceError(
                    f"backend {backend!r} is not allowed in profile {self.profile.name!r}",
                    details={"profile": self.profile.name, "allowed": list(self.profile.backends)},
                )
            if backend not in self.servers:
                self.servers[backend] = AudioCppServer(
                    backend,
                    self.port_map.get(backend, 8801),
                    self._server_models(backend),
                    work_dir=self.work_dir,
                    threads=self.threads,
                    max_loaded_models=self.profile.max_loaded_models,
                    idle_unload_ms=self.profile.idle_unload_ms,
                )
            return self.servers[backend]

    def ensure_backend(self, backend: str) -> AudioCppServer:
        server = self.get_server(backend)
        if not server.is_running():
            self._event("server_start", backend=backend)
            server.start()
            self._event("server_started", backend=backend, startup_ms=server.last_start_ms)
        return server

    def choose_backend(self, model: ModelDescriptor) -> str:
        if not self.profile.allow_gpu:
            if "cpu" not in model.backend_support:
                raise ResourceError(f"model {model.model_id} has no CPU fallback for profile {self.profile.name}")
            return "cpu"
        for b in ("cuda", "vulkan", "cpu"):
            if b in self.profile.backends and b in model.backend_support:
                return b
        raise ResourceError(f"no allowed backend supports model {model.model_id}")

    def has_resident_model(self, model_id: str, backend: str) -> bool:
        """True when this backend really holds the model and a lease for it."""
        with self._lock:
            server = self.servers.get(backend)
            return bool(
                server
                and server.is_running()
                and model_id in self._leases
                and self._resident_by_backend.get(backend) == model_id
            )

    def prepare_for_model(self, model_id: str, backend: str) -> list[str]:
        """Unload a different resident model before admission/load.

        Admission must never count VRAM as free that the running audio.cpp
        server still holds. With a single resident model per backend the old
        model is unloaded explicitly before a new one is accepted.
        """
        unloaded: list[str] = []
        with self._lock:
            server = self.servers.get(backend)
            if server is None or not server.is_running():
                self._resident_by_backend.pop(backend, None)
                return unloaded
            prev = self._resident_by_backend.get(backend)
            if prev and prev != model_id:
                res = server.unload_all()
                unloaded = list(res.get("unloaded") or [prev])
                self._leases.pop(prev, None)
                self._resident_by_backend.pop(backend, None)
                self._event(
                    "model_switch_unload",
                    backend=backend,
                    from_model=prev,
                    to_model=model_id,
                    unloaded=unloaded,
                )
            for mid in list(self._leases):
                if mid != model_id and self._leases[mid].get("active", 0) == 0:
                    self._leases.pop(mid, None)
        return unloaded

    def invalidate_model(self, model_id: str, backend: str = "") -> None:
        """Clear resident/lease bookkeeping after a failed synthesis."""
        with self._lock:
            self._leases.pop(model_id, None)
            if backend and self._resident_by_backend.get(backend) == model_id:
                self._resident_by_backend.pop(backend, None)

    def check_admission(self, model: ModelDescriptor, backend: str) -> dict[str, Any]:
        """Check VRAM/RAM guard before a load. Returns the memory snapshot."""
        snap = self.gpu_memory()
        if backend == "cuda":
            if not snap.get("available"):
                raise ResourceError("CUDA backend requested but nvidia-smi is unavailable")
            free = float(snap["free_mb"])
            need = max(256.0, float(model.estimate_vram_mb))
            # prepare_for_model() already unloaded a different resident model;
            # only real free VRAM is counted here so stale leases can never
            # make an overcommitted load look admissible.
            if need > self.profile.max_audio_vram_mb + 512:
                raise ResourceError(
                    f"model {model.model_id} estimate {need:.0f} MiB exceeds profile budget {self.profile.max_audio_vram_mb} MiB",
                    details={"profile": self.profile.name, "need_mb": need, "budget_mb": self.profile.max_audio_vram_mb},
                )
            if free < need:
                raise ResourceError(
                    f"insufficient free VRAM for {model.model_id}: {free:.0f} MiB free, ~{need:.0f} MiB needed",
                    details={"free_mb": free, "effective_free_mb": free, "need_mb": need, "gpu": snap},
                )
        return snap

    def resolve_model_for_profile(self, model_id: str, fallback_chain: list[str] | None = None) -> tuple[str, str | None]:
        """Return (effective_model_id, fallback_from or None).

        ``model_id`` and every entry of ``fallback_chain`` are model IDs. Voice-profile
        fallback chains (profile IDs) are resolved separately in the controller's
        ``_fallback_chain`` so the two namespaces never mix.
        """
        if model_id not in self.catalog:
            raise ValidationError(f"unknown model: {model_id!r}")
        if model_id in self.profile.allowed_tts_models:
            return model_id, None
        chain = list(fallback_chain or [])
        for cand in chain:
            if cand in self.catalog and cand in self.profile.allowed_tts_models:
                return cand, model_id
        # Conservative runtime fallback inside the same profile.
        for cand in self.profile.preferred_tts_models:
            if cand in self.catalog and cand != model_id:
                return cand, model_id
        raise ResourceError(
            f"model {model_id!r} is not allowed in profile {self.profile.name!r} and no fallback is available",
            details={"profile": self.profile.name, "allowed": list(self.profile.allowed_tts_models)},
        )

    # --------------------------------------------------------------- lifecycle
    def note_request_start(self, model_id: str, backend: str | None = None) -> None:
        with self._lock:
            if backend:
                self._resident_by_backend[backend] = model_id
            now = time.monotonic()
            self._last_activity = now
            lease = self._leases.setdefault(model_id, {"active": 0, "uses": 0, "loaded_at": None, "last_used": None})
            lease["active"] += 1
            lease["uses"] += 1
            lease["last_used"] = now
            if lease["loaded_at"] is None:
                lease["loaded_at"] = now
            if len(self._leases) > self.profile.max_loaded_models:
                self._evict_lru_locked(keep=model_id)

    def note_request_end(self, model_id: str) -> None:
        with self._lock:
            lease = self._leases.get(model_id)
            if lease:
                lease["active"] = max(0, lease["active"] - 1)
                lease["last_used"] = time.monotonic()
            self._last_activity = time.monotonic()

    def _evict_lru_locked(self, keep: str | None = None) -> list[str]:
        """Coordinator-side LRU bookkeeping; audio.cpp enforces max_loaded_models."""
        evicted: list[str] = []
        while len(self._leases) > max(1, self.profile.max_loaded_models):
            candidates = [
                (mid, lease) for mid, lease in self._leases.items()
                if mid != keep and lease.get("active", 0) == 0
            ]
            if not candidates:
                break
            mid, _ = min(candidates, key=lambda kv: kv[1].get("last_used") or 0)
            del self._leases[mid]
            evicted.append(mid)
        if evicted:
            self._event("lru_evict", models=evicted)
        return evicted

    def unload_all(self, *, stop_gpu: bool = False) -> dict[str, Any]:
        with self._lock:
            unloaded: list[str] = []
            for backend, server in list(self.servers.items()):
                if server.is_running():
                    res = server.unload_all()
                    unloaded.extend(res.get("unloaded") or [])
                    if stop_gpu and backend != "cpu":
                        server.stop()
                        self._event("server_stop", backend=backend, reason="unload_all")
            self._leases.clear()
            self._resident_by_backend.clear()
            self._event("unload_all", unloaded=unloaded, stop_gpu=stop_gpu)
            return {"unloaded": sorted(set(unloaded)), "stopped_gpu": stop_gpu}

    def stop_all(self) -> None:
        with self._lock:
            for backend, server in list(self.servers.items()):
                if server.is_running():
                    server.stop()
                    self._event("server_stop", backend=backend, reason="shutdown")
            self._leases.clear()
            self._resident_by_backend.clear()

    # --------------------------------------------------------------- profile
    def switch_profile(self, name: str) -> dict[str, Any]:
        new_profile = get_profile(name)
        with self._lock:
            old = self.profile
            if new_profile.name == old.name:
                return {"changed": False, "profile": old.name, "unloaded": [], "stopped_backends": [], "epoch": self._epoch}
            t0 = time.perf_counter()
            self._epoch += 1
            unloaded: list[str] = []
            stopped: list[str] = []
            reset: list[str] = []
            for backend, server in list(self.servers.items()):
                if backend not in new_profile.backends:
                    if server.is_running():
                        res = server.unload_all()
                        unloaded.extend(res.get("unloaded") or [])
                        server.stop()
                        self._event("server_stop", backend=backend, reason="profile_switch", new_profile=new_profile.name)
                    stopped.append(backend)
                else:
                    # Enforce per-model allow-list by unloading disallowed TTS/clone models.
                    disallowed = [m.model_id for m in server.models if m.model_id not in new_profile.allowed_tts_models and m.task in ("tts", "clon")]
                    if disallowed and server.is_running():
                        res = server.unload_models(disallowed)
                        unloaded.extend(res.get("unloaded") or [])
                    # Worker config (max_loaded_models / idle_unload_ms) is fixed at start.
                    # If policy changed, retire the worker so the next request starts it with
                    # the new profile settings instead of silently keeping stale values.
                    if (server.max_loaded_models != new_profile.max_loaded_models
                            or server.idle_unload_ms != new_profile.idle_unload_ms):
                        if server.is_running():
                            res = server.unload_all()
                            unloaded.extend(res.get("unloaded") or [])
                            server.stop()
                            self._event("server_stop", backend=backend, reason="profile_config_reset", new_profile=new_profile.name)
                        self.servers.pop(backend, None)
                        reset.append(backend)
            self._leases.clear()
            for backend in set(stopped) | set(reset):
                self._resident_by_backend.pop(backend, None)
            self.profile = new_profile
            result = {
                "changed": True,
                "from": old.name,
                "profile": new_profile.name,
                "unloaded": sorted(set(unloaded)),
                "stopped_backends": sorted(set(stopped)),
                "reset_backends": sorted(set(reset)),
                "epoch": self._epoch,
                "switch_ms": round((time.perf_counter() - t0) * 1000.0, 2),
                "gpu": self.gpu_memory(),
            }
            self._event("profile_switch", **{k: v for k, v in result.items() if k != "gpu"})
            return result

    # ------------------------------------------------------------------ idle
    def start_idle_monitor(self) -> None:
        if self._idle_thread and self._idle_thread.is_alive():
            return
        self._idle_stop.clear()
        self._idle_thread = threading.Thread(target=self._idle_loop, name="idle-monitor", daemon=True)
        self._idle_thread.start()

    def stop_idle_monitor(self) -> None:
        self._idle_stop.set()
        if self._idle_thread:
            self._idle_thread.join(timeout=2.0)

    def idle_unload_tick(self) -> list[str]:
        idle_ms = self.profile.idle_unload_ms
        if idle_ms <= 0:
            return []
        with self._lock:
            if any(l.get("active", 0) > 0 for l in self._leases.values()):
                return []
            if (time.monotonic() - self._last_activity) * 1000.0 < idle_ms:
                return []
            if not self._leases:
                return []
            unloaded: list[str] = []
            for server in self.servers.values():
                if server.is_running():
                    res = server.unload_all()
                    unloaded.extend(res.get("unloaded") or [])
            self._leases.clear()
            self._resident_by_backend.clear()
            self._last_activity = time.monotonic()
            if unloaded:
                self._event("idle_unload", unloaded=unloaded)
            return unloaded

    def _idle_loop(self) -> None:
        while not self._idle_stop.wait(1.0):
            try:
                self.idle_unload_tick()
            except Exception:  # noqa: BLE001
                pass

    # ----------------------------------------------------------------- status
    def status(self) -> dict[str, Any]:
        with self._lock:
            servers = {}
            for backend, s in self.servers.items():
                servers[backend] = {
                    "running": s.is_running(),
                    "port": s.port,
                    "pid": s.proc.pid if s.proc else None,
                    "restarts": s.restarts,
                    "startup_ms": s.last_start_ms,
                    "log": str(s.log_path),
                }
            return {
                "profile": self.profile.to_dict(),
                "profiles": [],
                "epoch": self._epoch,
                "servers": servers,
                "leases": {
                    k: {
                        **v,
                        "active": v.get("active", 0),
                        "uses": v.get("uses", 0),
                        "last_used_age_ms": round((time.monotonic() - (v.get("last_used") or time.monotonic())) * 1000.0, 1),
                    }
                    for k, v in self._leases.items()
                },
                "gpu": self.gpu_memory(),
                "resident_by_backend": dict(self._resident_by_backend),
                "recent_events": self.events[-30:],
                "models_root": str(self.models_root),
            }
