"""Resource Coordinator – 1. funktionsfähige Stufe (E06A).

Koordiniert CPU, RAM, VRAM, aktive Ollama-Modelle, Gaming-Vorrang (P0),
konkurrierende KI-Anfragen (P1–P4), Hintergrundaufgaben sowie Provider-/Budgetstatus.
Verwendet Win32-CTypes für latenzfreie RAM-/CPU-Abfrage, nvidia-smi für Gesamt- und
Pro-Prozess-VRAM sowie Loopback-HTTP gegen Ollama (127.0.0.1:11434).
"""

from __future__ import annotations

import ctypes
import http.client
import json
import os
import subprocess
import threading
import time
import urllib.error
import urllib.parse
import urllib.request
from datetime import datetime, timedelta, timezone
from typing import Any, Callable

from .contracts import new_id, utc_now_iso
from .vortek.gpu_residency import (
    DEFAULT_SAFETY_RESERVE_MB,
    GpuResidencyCoordinator,
    HttpVoiceTtsPort,
    ResidencyPolicy,
)

DEFAULT_OLLAMA_URL = "http://127.0.0.1:11434"
DEFAULT_GPU_MODEL = "qwen3:8b"

# Konfigurierbare Sicherheitsreserve (Default 1024 MiB) gegen gemessenes free_mb und
# dynamisches Gesamtbudget (VRAM_total - Reserve) geprüft.
CONSERVATIVE_VRAM_HEADROOM_MB = DEFAULT_SAFETY_RESERVE_MB


class _MEMORYSTATUSEX(ctypes.Structure):
    _fields_ = [
        ("dwLength", ctypes.c_ulong),
        ("dwMemoryLoad", ctypes.c_ulong),
        ("ullTotalPhys", ctypes.c_ulonglong),
        ("ullAvailPhys", ctypes.c_ulonglong),
        ("ullTotalPageFile", ctypes.c_ulonglong),
        ("ullAvailPageFile", ctypes.c_ulonglong),
        ("ullTotalVirtual", ctypes.c_ulonglong),
        ("ullAvailVirtual", ctypes.c_ulonglong),
        ("ullAvailExtendedVirtual", ctypes.c_ulonglong),
    ]


class _FILETIME(ctypes.Structure):
    _fields_ = [("dwLowDateTime", ctypes.c_ulong), ("dwHighDateTime", ctypes.c_ulong)]


def _ft_to_int(ft: _FILETIME) -> int:
    return (ft.dwHighDateTime << 32) | ft.dwLowDateTime


def sample_host_memory() -> dict[str, Any]:
    """Liest realen Windows-Arbeitsspeicher über GlobalMemoryStatusEx (0 ms Overhead)."""
    if os.name != "nt":
        return {"total_mb": None, "available_mb": None, "used_mb": None, "load_pct": None}
    stat = _MEMORYSTATUSEX()
    stat.dwLength = ctypes.sizeof(_MEMORYSTATUSEX)
    ok = ctypes.windll.kernel32.GlobalMemoryStatusEx(ctypes.byref(stat))
    if not ok:
        return {"total_mb": None, "available_mb": None, "used_mb": None, "load_pct": None}
    total_mb = int(stat.ullTotalPhys // (1024 * 1024))
    avail_mb = int(stat.ullAvailPhys // (1024 * 1024))
    return {
        "total_mb": total_mb,
        "available_mb": avail_mb,
        "used_mb": max(0, total_mb - avail_mb),
        "load_pct": int(stat.dwMemoryLoad),
    }


class _CpuSampler:
    def __init__(self) -> None:
        self._prev: tuple[int, int, int] | None = None
        self._lock = threading.Lock()

    def sample_pct(self) -> float | None:
        if os.name != "nt":
            return None
        idle, kernel, user = _FILETIME(), _FILETIME(), _FILETIME()
        if not ctypes.windll.kernel32.GetSystemTimes(
            ctypes.byref(idle), ctypes.byref(kernel), ctypes.byref(user)
        ):
            return None
        cur = (_ft_to_int(idle), _ft_to_int(kernel), _ft_to_int(user))
        with self._lock:
            prev = self._prev
            self._prev = cur
        if prev is None:
            time.sleep(0.06)
            return self.sample_pct()
        d_idle = cur[0] - prev[0]
        d_kernel = cur[1] - prev[1]
        d_user = cur[2] - prev[2]
        total = d_kernel + d_user
        if total <= 0:
            return 0.0
        busy = max(0, total - d_idle)
        return round((busy / total) * 100.0, 1)


_CPU_SAMPLER = _CpuSampler()


def query_gpu_telemetry() -> dict[str, Any]:
    """Liest Gesamt-GPU-VRAM sowie pro-Prozess-VRAM via nvidia-smi (read-only)."""
    flags = subprocess.CREATE_NO_WINDOW if os.name == "nt" else 0
    gpu: dict[str, Any] = {
        "available": False,
        "name": None,
        "vram_total_mb": None,
        "vram_used_mb": None,
        "vram_free_mb": None,
        "temp_c": None,
        "utilization_pct": None,
        "compute_processes": [],
    }
    try:
        out = subprocess.check_output(
            [
                "nvidia-smi",
                "--query-gpu=name,memory.total,memory.used,memory.free,temperature.gpu,utilization.gpu",
                "--format=csv,noheader,nounits",
            ],
            stderr=subprocess.DEVNULL,
            timeout=3,
            creationflags=flags,
        ).decode("utf-8", errors="replace").strip()
        first = out.splitlines()[0] if out else ""
        parts = [p.strip() for p in first.split(",")]
        if len(parts) >= 6:
            gpu.update(
                {
                    "available": True,
                    "name": parts[0],
                    "vram_total_mb": int(float(parts[1])),
                    "vram_used_mb": int(float(parts[2])),
                    "vram_free_mb": int(float(parts[3])),
                    "temp_c": int(float(parts[4])),
                    "utilization_pct": int(float(parts[5])),
                }
            )
    except Exception:
        return gpu

    try:
        pout = subprocess.check_output(
            [
                "nvidia-smi",
                "--query-compute-apps=pid,process_name,used_gpu_memory",
                "--format=csv,noheader,nounits",
            ],
            stderr=subprocess.DEVNULL,
            timeout=3,
            creationflags=flags,
        ).decode("utf-8", errors="replace").strip()
        procs = []
        for line in pout.splitlines():
            if not line.strip():
                continue
            p = [x.strip() for x in line.split(",")]
            if len(p) >= 3:
                try:
                    procs.append(
                        {
                            "pid": int(p[0]),
                            "name": p[1],
                            "vram_mb": int(float(p[2])),
                        }
                    )
                except ValueError:
                    continue
        gpu["compute_processes"] = procs
    except Exception:
        pass
    return gpu


def _http_json(
    url: str,
    method: str = "GET",
    payload: dict[str, Any] | None = None,
    headers: dict[str, str] | None = None,
    timeout: float = 3.0,
) -> tuple[int, dict[str, Any] | None, str | None]:
    data = json.dumps(payload).encode("utf-8") if payload is not None else None
    req_headers = {"Accept": "application/json"}
    if data is not None:
        req_headers["Content-Type"] = "application/json; charset=utf-8"
    if headers:
        req_headers.update(headers)
    req = urllib.request.Request(url, data=data, headers=req_headers, method=method)
    try:
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            raw = resp.read().decode("utf-8", errors="replace")
            return resp.status, json.loads(raw) if raw.strip() else {}, None
    except urllib.error.HTTPError as e:
        return e.code, None, f"http_{e.code}"
    except Exception as exc:
        return 0, None, str(exc)


def _http_json_authorized(
    url: str, payload: dict[str, Any], timeout: float, authorize: Callable[[], bool]
) -> tuple[int, dict[str, Any] | None, str | None]:
    """POST mit Dispatch-Autorisierung an der Transportgrenze: erst verbinden, dann
    autorisieren, dann senden. Loopback ohne Proxy, kein Retry."""
    parts = urllib.parse.urlsplit(url)
    body = json.dumps(payload).encode("utf-8")
    headers = {"Accept": "application/json", "Content-Type": "application/json; charset=utf-8"}
    conn = http.client.HTTPConnection(parts.hostname or "", parts.port or 80, timeout=timeout)
    try:
        conn.connect()
        if not authorize():
            return 0, None, "dispatch_refused"
        conn.request("POST", parts.path, body=body, headers=headers)
        resp = conn.getresponse()
        raw = resp.read().decode("utf-8", errors="replace")
        if not 200 <= resp.status < 300:
            return resp.status, None, f"http_{resp.status}"
        return resp.status, json.loads(raw) if raw.strip() else {}, None
    except Exception as exc:
        return 0, None, str(exc)
    finally:
        conn.close()


class OllamaClient:
    """Kapselt lokale Ollama-Loopback-Abfragen (ersetzbar in Tests über Dependency Injection)."""

    def __init__(self, base_url: str = DEFAULT_OLLAMA_URL) -> None:
        self.base_url = base_url.rstrip("/")
        self.last_request_options: dict[str, Any] | None = None

    def list_installed(self) -> tuple[bool, list[dict[str, Any]], str | None]:
        status, data, err = _http_json(f"{self.base_url}/api/tags", timeout=2.0)
        if status != 200 or not isinstance(data, dict):
            return False, [], err or "ollama_unreachable"
        models = []
        for m in data.get("models", []):
            models.append(
                {
                    "name": m.get("name"),
                    "size_mb": round(int(m.get("size", 0)) / (1024 * 1024), 1),
                }
            )
        return True, models, None

    def list_loaded(self) -> tuple[bool, list[dict[str, Any]], str | None]:
        status, data, err = _http_json(f"{self.base_url}/api/ps", timeout=2.0)
        if status != 200 or not isinstance(data, dict):
            return False, [], err or "ollama_unreachable"
        loaded = []
        for m in data.get("models", []):
            size_b = int(m.get("size", 0))
            vram_b = int(m.get("size_vram", 0))
            loaded.append(
                {
                    "name": m.get("name"),
                    "size_mb": round(size_b / (1024 * 1024), 1),
                    "vram_mb": round(vram_b / (1024 * 1024), 1),
                    "gpu_pct": round((vram_b / size_b) * 100.0, 1) if size_b > 0 else 0.0,
                }
            )
        return True, loaded, None

    def unload_model(self, model: str) -> bool:
        status, _, _ = _http_json(
            f"{self.base_url}/api/generate",
            method="POST",
            payload={"model": model, "prompt": "", "keep_alive": 0, "stream": False},
            timeout=10.0,
        )
        return status == 200

    def unload_all(self) -> list[str]:
        ok, loaded, _ = self.list_loaded()
        if not ok:
            return []
        unloaded = []
        for m in loaded:
            name = m.get("name")
            if name and self.unload_model(str(name)):
                unloaded.append(str(name))
        return unloaded

    def generate_text(
        self,
        model: str,
        prompt: str,
        *,
        timeout: float = 6.0,
        keep_alive: str = "30s",
        num_ctx: int | None = None,
        think: bool | None = None,
        authorize: Callable[[], bool] | None = None,
        num_gpu: int | None = None,
    ) -> tuple[bool, str | None, str | None]:
        """Begrenzter lokaler Generate-Aufruf fuer den CA05-BrainPort (read-only, Loopback)."""
        options: dict[str, Any] = {"temperature": 0, "num_predict": 128}
        if num_ctx is not None:
            if isinstance(num_ctx, bool) or not isinstance(num_ctx, int) or not (256 <= num_ctx <= 32768):
                raise ValueError("num_ctx_invalid")
            # Kontextgroesse nur pro Anfrage setzen, nie global in Ollama.
            options["num_ctx"] = num_ctx
        if num_gpu is not None:
            # Explizite CPU-/Partial-Offload-Strategie (nur pro Anfrage, nie global).
            if isinstance(num_gpu, bool) or not isinstance(num_gpu, int) or not (0 <= num_gpu <= 999):
                raise ValueError("num_gpu_invalid")
            options["num_gpu"] = num_gpu
        if think is not None and not isinstance(think, bool):
            raise ValueError("think_invalid")
        effective: dict[str, Any] = {}
        if think is not None:
            # Thinking-Steuerung nur pro Anfrage, nie global in Ollama.
            effective["think"] = think
        effective.update(options)
        self.last_request_options = dict(effective)
        payload: dict[str, Any] = {
            "model": model,
            "prompt": prompt,
            "stream": False,
            "keep_alive": keep_alive,
            "options": options,
        }
        if think is not None:
            payload["think"] = think
        url = f"{self.base_url}/api/generate"
        if authorize is None:
            status, data, err = _http_json(url, method="POST", payload=payload,
                                           timeout=max(0.05, float(timeout)))
        else:
            status, data, err = _http_json_authorized(url, payload, max(0.05, float(timeout)), authorize)
        if status == 200 and isinstance(data, dict) and isinstance(data.get("response"), str):
            return True, data["response"], None
        return False, None, err or f"http_{status}"

    def warm_model(self, model: str, keep_alive: str = "2m") -> tuple[bool, float, str | None]:
        t0 = time.perf_counter()
        status, data, err = _http_json(
            f"{self.base_url}/api/generate",
            method="POST",
            payload={
                "model": model,
                "prompt": "",
                "keep_alive": keep_alive,
                "stream": False,
            },
            timeout=45.0,
        )
        elapsed_ms = round((time.perf_counter() - t0) * 1000.0, 1)
        if status == 200 and isinstance(data, dict):
            return True, elapsed_ms, None
        return False, elapsed_ms, err or f"warm_failed_http_{status}"


class ResourceCoordinator:
    """Autoritative Stufe-1-Ressourcenkoordination (CPU, RAM, VRAM, Gaming, Leases, Budgets)."""

    def __init__(
        self,
        ollama: OllamaClient | None = None,
        gpu_probe=query_gpu_telemetry,
        mem_probe=sample_host_memory,
        cpu_probe=None,
        default_gpu_model: str = DEFAULT_GPU_MODEL,
        gateway_mode_callback=None,
        residency_policy: ResidencyPolicy | None = None,
        tts_residency_port: Any | None = None,
        vram_safety_reserve_mb: int | None = None,
    ) -> None:
        self._lock = threading.RLock()
        self.ollama = ollama or OllamaClient()
        self._gpu_probe = gpu_probe
        self._mem_probe = mem_probe
        self._cpu_probe = cpu_probe or _CPU_SAMPLER.sample_pct
        self.default_gpu_model = default_gpu_model
        self._gateway_mode_cb = gateway_mode_callback

        # VORTEK GPU-Residency: bestehende Leases/Ollama-Mechanismen erweitert,
        # keine parallele Runtime. Fehlerhafte ENV-Konfiguration ist fail-safe
        # (Default-Policy + Diagnose), damit LOCAL offline lauffaehig bleibt.
        self._residency_config_error: str | None = None
        policy = residency_policy
        if policy is None:
            try:
                policy = ResidencyPolicy.from_env()
            except ValueError as exc:
                self._residency_config_error = str(exc)
                policy = ResidencyPolicy()
        if vram_safety_reserve_mb is not None:
            try:
                if isinstance(vram_safety_reserve_mb, bool) or not isinstance(vram_safety_reserve_mb, int):
                    raise ValueError("residency_safety_reserve_invalid")
                policy = ResidencyPolicy(
                    safety_reserve_mb=vram_safety_reserve_mb,
                    tts_model=policy.tts_model,
                    stt_model=policy.stt_model,
                    model_vram_mb=policy.model_vram_mb,
                    model_layers=policy.model_layers,
                    managed_ollama_models=policy.managed_ollama_models,
                    demand_unload_ollama=policy.demand_unload_ollama,
                    allow_smaller_llm=policy.allow_smaller_llm,
                    smaller_llm_model=policy.smaller_llm_model,
                    allow_cpu_offload=policy.allow_cpu_offload,
                    cpu_offload_gpu_layers=policy.cpu_offload_gpu_layers,
                    tts_idle_unload_ms=policy.tts_idle_unload_ms,
                    tts_reservation_ttl_sec=policy.tts_reservation_ttl_sec,
                    unload_settle_ms=policy.unload_settle_ms,
                )
            except ValueError as exc:
                self._residency_config_error = str(exc)
        self._vram_safety_reserve_mb = policy.safety_reserve_mb
        if tts_residency_port is None:
            tts_url = os.environ.get("VORTEK_VOICE_RESIDENCY_URL")
            if tts_url:
                try:
                    tts_residency_port = HttpVoiceTtsPort(
                        tts_url, os.environ.get("VORTEK_VOICE_RESIDENCY_TOKEN") or None
                    )
                except ValueError as exc:
                    self._residency_config_error = str(exc)
                    tts_residency_port = None
        self.residency = GpuResidencyCoordinator(self, policy, tts_port=tts_residency_port)

        self._fencing_counter = 0
        self._leases: dict[str, dict[str, Any]] = {}
        self._lease_history: list[dict[str, Any]] = []
        self._gaming_active = False
        self._saved_model_before_gaming: str | None = None
        self._saved_mode_before_gaming: str | None = None

        # Provider- und Budget-Register (lokale Provider: 0 EUR, externe Provider mit Hard-Cap)
        self._budgets: dict[str, dict[str, Any]] = {
            "ollama-cuda": {
                "daily_limit_requests": None,
                "used_requests": 0,
                "daily_limit_tokens": None,
                "used_tokens": 0,
                "cost_eur_est": 0.0,
                "soft_warning": False,
                "hard_stopped": False,
            },
            "llama-cpu": {
                "daily_limit_requests": None,
                "used_requests": 0,
                "daily_limit_tokens": None,
                "used_tokens": 0,
                "cost_eur_est": 0.0,
                "soft_warning": False,
                "hard_stopped": False,
            },
            "fcc-nemotron": {
                "daily_limit_requests": 8,
                "used_requests": 0,
                "daily_limit_tokens": 4096,
                "used_tokens": 0,
                "cost_eur_est": 0.0,
                "soft_warning": False,
                "hard_stopped": False,
            },
        }

    def _next_fencing_token(self) -> int:
        self._fencing_counter += 1
        return self._fencing_counter

    def _expire_stale_leases_locked(self) -> None:
        now = datetime.now(timezone.utc)
        for lease in list(self._leases.values()):
            if lease["state"] != "granted":
                continue
            exp = datetime.fromisoformat(lease["expires_at_utc"].replace("Z", "+00:00"))
            if now >= exp:
                lease["state"] = "expired"
                self._archive_lease_locked(lease)

    def _archive_lease_locked(self, lease: dict[str, Any]) -> None:
        self._leases.pop(lease["lease_id"], None)
        self._lease_history.append(dict(lease))
        if len(self._lease_history) > 64:
            self._lease_history = self._lease_history[-64:]

    def active_leases(self) -> list[dict[str, Any]]:
        with self._lock:
            self._expire_stale_leases_locked()
            return [dict(v) for v in self._leases.values() if v["state"] == "granted"]

    def request_lease(
        self,
        holder_component: str,
        workload_kind: str,
        priority: int,
        vram_mb: int = 0,
        ram_mb: int = 256,
        cpu_threads: int = 2,
        network_class: str = "local",
        max_cost_eur: float = 0.0,
        ttl_sec: int = 300,
        preemptible: bool = True,
    ) -> dict[str, Any]:
        """Beantragt ein typisiertes, zeitlich begrenztes ResourceLease mit Prioritäts-Preemption."""
        with self._lock:
            self._expire_stale_leases_locked()
            now = datetime.now(timezone.utc)
            granted_at = now.strftime("%Y-%m-%dT%H:%M:%SZ")
            expires_at = (now + timedelta(seconds=max(1, min(ttl_sec, 86400)))).strftime(
                "%Y-%m-%dT%H:%M:%SZ"
            )
            token = self._next_fencing_token()
            lease = {
                "lease_id": new_id("lease"),
                "fencing_token": token,
                "holder_component": holder_component,
                "workload_kind": workload_kind,
                "priority": priority,
                "cpu_threads": cpu_threads,
                "ram_mb": ram_mb,
                "vram_mb": vram_mb,
                "network_class": network_class,
                "max_cost_eur": float(max_cost_eur),
                "ttl_sec": ttl_sec,
                "preemptible": preemptible,
                "state": "denied",
                "granted_at_utc": granted_at,
                "expires_at_utc": expires_at,
            }

            # Regel 1: Gaming (P0) sperrt alle GPU- und Hintergrund-KI-Leases (P1-P4)
            if self._gaming_active and priority > 0 and (
                vram_mb > 0 or workload_kind in ("background_eval", "vision_vlm", "agent_build")
            ):
                lease["deny_reason"] = "gaming_zero_vram_priority"
                self._lease_history.append(dict(lease))
                return {"granted": False, "lease": lease, "preempted": []}

            # Regel 2: Konfliktprüfung gegen aktive GPU-Leases
            preempted: list[dict[str, Any]] = []
            if vram_mb > 0 or priority == 0:
                gpu = self._gpu_probe()
                free_vram = gpu.get("vram_free_mb")
                total_vram = gpu.get("vram_total_mb")
                reserve_mb = int(getattr(self, "_vram_safety_reserve_mb", CONSERVATIVE_VRAM_HEADROOM_MB))
                dynamic_budget_mb = (
                    max(0, int(total_vram) - reserve_mb)
                    if isinstance(total_vram, (int, float)) and total_vram > 0
                    else 8200
                )
                active_gpu_leases = [
                    l
                    for l in self._leases.values()
                    if l["state"] == "granted" and (l["vram_mb"] > 0 or l["priority"] == 0)
                ]
                reserved_vram = sum(l["vram_mb"] for l in active_gpu_leases)
                # RD03: an active lease for an already resident model is already
                # reflected in used/free; do not add it a second time as if it
                # were still free capacity.
                try:
                    _ok_cur, cur_loaded_early, _err_cur = self.ollama.list_loaded()
                    current_ai_vram = (
                        int(sum(float(m.get("vram_mb", 0) or 0) for m in cur_loaded_early))
                        if _ok_cur
                        else 0
                    )
                except Exception:  # noqa: BLE001 - keep the conservative lease check
                    current_ai_vram = 0
                pending_reserved = max(0, reserved_vram - current_ai_vram)

                # Prüfen, ob aktive Leases verdrängt werden müssen (z.B. P0 verdrängt alles; P1 verdrängt P3)
                need_preempt = priority == 0 or (
                    vram_mb > 0
                    and (
                        len(active_gpu_leases) > 0
                        and (
                            (free_vram is not None and (free_vram - reserve_mb) < vram_mb)
                            or pending_reserved + vram_mb > dynamic_budget_mb
                        )
                    )
                )
                if need_preempt:
                    blockers = [
                        l
                        for l in active_gpu_leases
                        if l["priority"] <= priority and priority != 0
                    ]
                    non_preemptible = [
                        l
                        for l in active_gpu_leases
                        if l["priority"] > priority and not l["preemptible"]
                    ]
                    if blockers or non_preemptible:
                        lease["deny_reason"] = "gpu_lease_conflict_higher_or_equal_priority"
                        self._lease_history.append(dict(lease))
                        return {"granted": False, "lease": lease, "preempted": []}
                    for victim in list(active_gpu_leases):
                        if priority == 0 or victim["priority"] > priority:
                            victim["state"] = "preempted"
                            preempted.append(dict(victim))
                            self._archive_lease_locked(victim)

                # Dynamische VRAM-Plausibilitätsprüfung (berücksichtigt bereits von Ollama belegtes AI-VRAM für denselben Slot)
                if priority > 0 and vram_mb > 0 and free_vram is not None and not preempted:
                    # Reusable capacity is only a physically loaded LLM model that
                    # is already in used/free and must not be paid twice.  Lease
                    # promises of other workloads are never added to free VRAM.
                    reusable_vram = current_ai_vram if workload_kind == "interactive_llm" else 0
                    if (free_vram + reusable_vram - reserve_mb) < vram_mb:
                        lease["deny_reason"] = (
                            f"insufficient_vram_free_{free_vram}mb_need_{vram_mb}mb_reserve_{reserve_mb}mb"
                        )
                        self._lease_history.append(dict(lease))
                        return {"granted": False, "lease": lease, "preempted": []}

            lease["state"] = "granted"
            self._leases[lease["lease_id"]] = lease
            return {"granted": True, "lease": dict(lease), "preempted": preempted}

    def release_lease(self, lease_id: str, fencing_token: int | None = None) -> dict[str, Any]:
        with self._lock:
            lease = self._leases.get(lease_id)
            if not lease:
                return {"ok": False, "error": "lease_not_found"}
            if fencing_token is not None and lease["fencing_token"] != fencing_token:
                return {"ok": False, "error": "fencing_token_mismatch"}
            lease["state"] = "released"
            self._archive_lease_locked(lease)
            return {"ok": True, "lease": dict(lease)}

    def enter_gaming(self, reason: str = "manual_or_detected") -> dict[str, Any]:
        """Erzwingt P0-Gaming-Vorrang: preempted P1–P4, entlädt Ollama-VRAM real und prüft Ergebnis."""
        with self._lock:
            vram_before = self._gpu_probe().get("vram_used_mb")
            ok_ps, loaded_before, _ = self.ollama.list_loaded()
            if ok_ps and loaded_before and not self._saved_model_before_gaming:
                self._saved_model_before_gaming = str(loaded_before[0]["name"])
            self._gaming_active = True

            # P0 Gaming-Lease vergeben & alle P1–P4 GPU/Hintergrund-Leases verdrängen
            res = self.request_lease(
                holder_component="gaming-guard",
                workload_kind="gaming",
                priority=0,
                vram_mb=0,
                ram_mb=0,
                cpu_threads=0,
                network_class="none",
                ttl_sec=7200,
                preemptible=False,
            )

            # Optional Gateway/JARVIS in GAMING-Modus schalten
            gateway_synced = False
            if self._gateway_mode_cb is not None:
                try:
                    prev_mode = self._gateway_mode_cb("GAMING")
                    if prev_mode and prev_mode != "GAMING":
                        self._saved_mode_before_gaming = prev_mode
                    gateway_synced = True
                except Exception:
                    gateway_synced = False

            # Echtes Entladen aller geladenen Ollama-Modelle (keep_alive=0)
            unloaded = self.ollama.unload_all()
            if unloaded:
                time.sleep(1.0)
            _, loaded_after, _ = self.ollama.list_loaded()
            vram_after = self._gpu_probe().get("vram_used_mb")
            result = {
                "ok": len(loaded_after) == 0,
                "gaming_active": True,
                "reason": reason,
                "gaming_lease": res["lease"],
                "preempted_leases": res["preempted"],
                "unloaded_models": unloaded,
                "loaded_models_after": loaded_after,
                "vram_before_mb": vram_before,
                "vram_after_mb": vram_after,
                "vram_freed_mb": (
                    (vram_before - vram_after)
                    if vram_before is not None and vram_after is not None
                    else None
                ),
                "saved_model": self._saved_model_before_gaming or self.default_gpu_model,
                "gateway_synced": gateway_synced,
            }
        # Hook ausserhalb des RC-Locks: Residency ruft ihrerseits RC-Lease-Methoden
        # (keine Lock-Umkehr / kein Deadlock mit laufenden Turn-Pfaden).
        self.residency.on_external_ollama_unload()
        return result

    def exit_gaming(self, restore_model: bool = True) -> dict[str, Any]:
        """Beendet P0-Gaming-Sperre, stellt Modus wieder her und lädt optional Zielmodell sauber nach."""
        with self._lock:
            self._gaming_active = False
            for lid, lease in list(self._leases.items()):
                if lease["workload_kind"] == "gaming":
                    lease["state"] = "released"
                    self._archive_lease_locked(lease)

            gateway_restored = False
            target_mode = self._saved_mode_before_gaming or "HYBRID"
            if self._gateway_mode_cb is not None:
                try:
                    self._gateway_mode_cb(target_mode)
                    gateway_restored = True
                except Exception:
                    gateway_restored = False

            target_model = self._saved_model_before_gaming or self.default_gpu_model
            self._saved_model_before_gaming = None
            self._saved_mode_before_gaming = None

            restored: dict[str, Any] | None = None
            if restore_model:
                restored = self.restore_local_model(target_model)

            return {
                "ok": True,
                "gaming_active": False,
                "restored_mode": target_mode if gateway_restored else None,
                "restored_model": restored,
            }

    def unload_local_models(self) -> dict[str, Any]:
        with self._lock:
            vram_before = self._gpu_probe().get("vram_used_mb")
            unloaded = self.ollama.unload_all()
            for lease in list(self._leases.values()):
                if lease["workload_kind"] == "interactive_llm" and lease["state"] == "granted":
                    lease["state"] = "released"
                    self._archive_lease_locked(lease)
            if unloaded:
                time.sleep(1.0)
            _, loaded_after, _ = self.ollama.list_loaded()
            vram_after = self._gpu_probe().get("vram_used_mb")
            result = {
                "ok": len(loaded_after) == 0,
                "unloaded_models": unloaded,
                "loaded_models_after": loaded_after,
                "vram_before_mb": vram_before,
                "vram_after_mb": vram_after,
                "vram_freed_mb": (
                    (vram_before - vram_after)
                    if vram_before is not None and vram_after is not None
                    else None
                ),
            }
        self.residency.on_external_ollama_unload()
        return result

    def restore_local_model(self, model: str | None = None) -> dict[str, Any]:
        """Fordert ein P1-Lease an und wärmt das lokale GPU-Modell kontrolliert wieder auf."""
        target = model or self.default_gpu_model
        with self._lock:
            # Residenz-Reuse: bereits geladenes Zielmodell nicht erneut waermen.
            ok_ps, loaded_now, _ = self.ollama.list_loaded()
            if ok_ps and any(
                isinstance(m, dict)
                and isinstance(m.get("name"), str)
                and (m["name"] == target or (":" not in target and m["name"].split(":", 1)[0] == target))
                for m in loaded_now
            ):
                return {
                    "ok": True,
                    "model": target,
                    "already_resident": True,
                    "warm_ms": 0.0,
                    "error": None,
                    "lease": None,
                    "loaded_models_after": loaded_now,
                    "vram_before_mb": self._gpu_probe().get("vram_used_mb"),
                    "vram_after_mb": self._gpu_probe().get("vram_used_mb"),
                }
            lease_res = self.request_lease(
                holder_component="ferrum-jarvis",
                workload_kind="interactive_llm",
                priority=1,
                vram_mb=5650 if "8b" in target else (6800 if "9b" in target else 3500),
                ram_mb=450,
                cpu_threads=2,
                network_class="local",
                ttl_sec=600,
                preemptible=True,
            )
            if not lease_res["granted"]:
                return {
                    "ok": False,
                    "model": target,
                    "error": lease_res["lease"].get("deny_reason", "lease_denied"),
                    "lease": lease_res["lease"],
                }
            vram_before = self._gpu_probe().get("vram_used_mb")
            warm_ok, elapsed_ms, err = self.ollama.warm_model(target)
            _, loaded_after, _ = self.ollama.list_loaded()
            vram_after = self._gpu_probe().get("vram_used_mb")
            if not warm_ok:
                self.release_lease(lease_res["lease"]["lease_id"])
            return {
                "ok": warm_ok,
                "model": target,
                "already_resident": False,
                "warm_ms": elapsed_ms,
                "error": err,
                "lease": lease_res["lease"],
                "loaded_models_after": loaded_after,
                "vram_before_mb": vram_before,
                "vram_after_mb": vram_after,
            }

    def record_provider_usage(
        self, provider_id: str, requests: int = 1, tokens: int = 0, cost_eur: float = 0.0
    ) -> dict[str, Any]:
        with self._lock:
            b = self._budgets.setdefault(
                provider_id,
                {
                    "daily_limit_requests": None,
                    "used_requests": 0,
                    "daily_limit_tokens": None,
                    "used_tokens": 0,
                    "cost_eur_est": 0.0,
                    "soft_warning": False,
                    "hard_stopped": False,
                },
            )
            b["used_requests"] += requests
            b["used_tokens"] += tokens
            b["cost_eur_est"] = round(b["cost_eur_est"] + cost_eur, 6)
            req_lim = b["daily_limit_requests"]
            tok_lim = b["daily_limit_tokens"]
            if (req_lim and b["used_requests"] >= req_lim) or (
                tok_lim and b["used_tokens"] >= tok_lim
            ):
                b["hard_stopped"] = True
                b["soft_warning"] = True
            elif (req_lim and b["used_requests"] >= req_lim * 0.8) or (
                tok_lim and b["used_tokens"] >= tok_lim * 0.8
            ):
                b["soft_warning"] = True
            return dict(b)

    def provider_statuses(self, fcc_reachable: bool = False) -> list[dict[str, Any]]:
        ok_tags, installed, tags_err = self.ollama.list_installed()
        ok_ps, loaded, ps_err = self.ollama.list_loaded()
        loaded_vram = int(sum(m.get("vram_mb", 0) for m in loaded))
        active_model = loaded[0]["name"] if loaded else self.default_gpu_model
        with self._lock:
            gpu_bud = dict(self._budgets["ollama-cuda"])
            cpu_bud = dict(self._budgets["llama-cpu"])
            fcc_bud = dict(self._budgets["fcc-nemotron"])

        return [
            {
                "provider_id": "ollama-cuda",
                "kind": "local_gpu",
                "model": active_model,
                "available": ok_tags and not self._gaming_active,
                "loaded": bool(loaded),
                "warm": bool(loaded),
                "vram_mb": loaded_vram,
                "ram_mb": 450 if loaded else 65,
                "budget": gpu_bud,
                "last_error": "gaming_zero_vram_active"
                if self._gaming_active
                else (tags_err or ps_err),
            },
            {
                "provider_id": "llama-cpu",
                "kind": "local_cpu",
                "model": "Qwen3.5-4B",
                "available": True,
                "loaded": False,
                "warm": False,
                "vram_mb": 0,
                "ram_mb": 0,
                "budget": cpu_bud,
                "last_error": None,
            },
            {
                "provider_id": "fcc-nemotron",
                "kind": "online_fcc",
                "model": "nvidia_nim/nvidia/nemotron-3.5-lightning-30b-a3b",
                "available": fcc_reachable and not fcc_bud["hard_stopped"],
                "loaded": False,
                "warm": fcc_reachable,
                "vram_mb": 0,
                "ram_mb": 0,
                "budget": fcc_bud,
                "last_error": None if fcc_reachable else "fcc_not_running_no_auto_escalation",
            },
        ]

    def snapshot(self, fcc_reachable: bool = False) -> dict[str, Any]:
        """Liefert vollständige Ressourcen- und Lease-Diagnose (CPU, RAM, VRAM, Modelle, Leases, Budgets)."""
        mem = self._mem_probe()
        gpu = self._gpu_probe()
        cpu_pct = self._cpu_probe()
        ok_tags, installed, _ = self.ollama.list_installed()
        ok_ps, loaded, _ = self.ollama.list_loaded()
        with self._lock:
            self._expire_stale_leases_locked()
            leases = [dict(v) for v in self._leases.values() if v["state"] == "granted"]
            history = list(self._lease_history[-12:])
            gaming = self._gaming_active
            saved_model = self._saved_model_before_gaming
        return {
            "timestamp_utc": utc_now_iso(),
            "gaming_active": gaming,
            "saved_model_before_gaming": saved_model,
            "cpu_pct": cpu_pct,
            "ram": mem,
            "gpu": gpu,
            "ollama": {
                "reachable": ok_tags or ok_ps,
                "installed_models": installed,
                "loaded_models": loaded,
                "ai_vram_mb": int(sum(m.get("vram_mb", 0) for m in loaded)),
            },
            "active_leases": leases,
            "recent_lease_history": history,
            "providers": self.provider_statuses(fcc_reachable=fcc_reachable),
            "residency": self.residency.snapshot(),
            "residency_config_error": self._residency_config_error,
            "policy": {
                "gaming_priority": "P0_ABSOLUTE_ZERO_AI_VRAM",
                "auto_cloud_escalation_on_local_failure": False,
                "vram_safety_reserve_mb": self._vram_safety_reserve_mb,
                "dynamic_vram_budget": "vram_total_mb - safety_reserve_mb",
            },
        }
