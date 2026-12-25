"""Unified Runtime & Component Management (E06A).

Erkennt real laufende Dienste, Versionen, Erreichbarkeit, geladene Modelle,
belegte Ports, Demo- vs. Live-Betrieb sowie sämtliche 7 bekannten Betriebskonflikte:
1. Konkurrierende Voice Engines
2. Mehrfach gestartete Gateway-Instanzen
3. Falsche oder veraltete Binaries
4. Verlorene / fehlende UI-Konfiguration (/ui-config.js)
5. Ungewollter Demo- oder Mock-Modus
6. Fehlerhafte Modell- und Worker-Pfade
7. Veraltete oder fehlende J04SIG2-Telemetrie
"""

from __future__ import annotations

import json
import os
import socket
import subprocess
import time
import urllib.error
import urllib.request
from pathlib import Path
from typing import Any

from . import PLATFORM_PROTO, PLATFORM_VERSION
from .contracts import REPO_ROOT, utc_now_iso
from .resource_coordinator import ResourceCoordinator

WATCHED_PORTS = (8082, 8787, 8788, 8790, 9888, 9988, 11434, 18787, 19887, 19890, 19987)


def _port_open(port: int, timeout: float = 0.25) -> bool:
    try:
        with socket.create_connection(("127.0.0.1", port), timeout=timeout):
            return True
    except OSError:
        return False


def _http_get(
    url: str,
    bearer_token: str | None = None,
    timeout: float = 2.0,
) -> tuple[int, str, str | None]:
    headers = {"Accept": "application/json"}
    if bearer_token:
        headers["Authorization"] = f"Bearer {bearer_token}"
    req = urllib.request.Request(url, headers=headers, method="GET")
    try:
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            return resp.status, resp.read().decode("utf-8", errors="replace"), None
    except urllib.error.HTTPError as e:
        return e.code, "", f"http_{e.code}"
    except Exception as exc:
        return 0, "", str(exc)


def inspect_windows_processes() -> list[dict[str, Any]]:
    """Liest relevante laufende Windows-Prozesse (read-only, ohne fremde Prozesse zu stören)."""
    if os.name != "nt":
        return []
    ps_cmd = (
        "Get-CimInstance Win32_Process | Where-Object { "
        "$_.Name -match 'ferrum|jarvis|ollama|sysguard|python' } | "
        "Select-Object ProcessId,Name,ExecutablePath,CommandLine,WorkingSetSize | "
        "ConvertTo-Json -Compress"
    )
    try:
        out = subprocess.check_output(
            ["powershell", "-NoProfile", "-Command", ps_cmd],
            stderr=subprocess.DEVNULL,
            timeout=6,
            creationflags=subprocess.CREATE_NO_WINDOW,
        ).decode("utf-8", errors="replace").strip()
        if not out:
            return []
        parsed = json.loads(out)
        if isinstance(parsed, dict):
            parsed = [parsed]
        procs = []
        for p in parsed:
            procs.append(
                {
                    "pid": int(p.get("ProcessId", 0)),
                    "name": str(p.get("Name") or ""),
                    "path": p.get("ExecutablePath"),
                    "cmdline": p.get("CommandLine") or "",
                    "ram_mb": round(int(p.get("WorkingSetSize") or 0) / (1024 * 1024), 1),
                }
            )
        return procs
    except Exception:
        return []


def inspect_listening_ports(ports: tuple[int, ...] = WATCHED_PORTS) -> list[dict[str, Any]]:
    """Erfasst lokale Listening-Ports und ihren Prozessbesitzer auf Windows."""
    if os.name != "nt":
        return [
            {"port": p, "listening": _port_open(p), "pid": None, "process": None}
            for p in ports
        ]
    port_list = ",".join(str(p) for p in ports)
    ps_cmd = (
        f"$pts = @({port_list}); "
        "Get-NetTCPConnection -State Listen -ErrorAction SilentlyContinue | "
        "Where-Object { $pts -contains $_.LocalPort } | "
        "ForEach-Object { "
        "  $pr = Get-Process -Id $_.OwningProcess -ErrorAction SilentlyContinue; "
        "  [PSCustomObject]@{ port=$_.LocalPort; addr=$_.LocalAddress; pid=$_.OwningProcess; proc=if($pr){$pr.ProcessName}else{$null} } "
        "} | ConvertTo-Json -Compress"
    )
    found: dict[int, dict[str, Any]] = {}
    try:
        out = subprocess.check_output(
            ["powershell", "-NoProfile", "-Command", ps_cmd],
            stderr=subprocess.DEVNULL,
            timeout=5,
            creationflags=subprocess.CREATE_NO_WINDOW,
        ).decode("utf-8", errors="replace").strip()
        if out:
            parsed = json.loads(out)
            if isinstance(parsed, dict):
                parsed = [parsed]
            for row in parsed:
                pt = int(row["port"])
                found[pt] = {
                    "port": pt,
                    "listening": True,
                    "address": row.get("addr", "127.0.0.1"),
                    "pid": row.get("pid"),
                    "process": row.get("proc"),
                }
    except Exception:
        pass
    out_rows = []
    for pt in ports:
        if pt in found:
            out_rows.append(found[pt])
        else:
            out_rows.append(
                {
                    "port": pt,
                    "listening": False,
                    "address": "127.0.0.1",
                    "pid": None,
                    "process": None,
                }
            )
    return out_rows


def inspect_j04sig2_export() -> dict[str, Any]:
    """Prüft den echten Ferrum-Core-J04SIG2-Export über ferrum-rc2.settings (read-only)."""
    local_app = os.environ.get("LOCALAPPDATA", "")
    settings_path = Path(local_app) / "FERRUM LABS" / "Ferrum Core" / "ferrum-rc2.settings"
    result: dict[str, Any] = {
        "settings_found": settings_path.exists(),
        "settings_path": str(settings_path),
        "export_dir": None,
        "telemetry_file": None,
        "fresh": False,
        "age_ms": None,
        "signed_j04sig2": False,
        "error": None,
    }
    if not settings_path.exists():
        result["error"] = "ferrum_core_settings_missing"
        return result
    try:
        lines = [l.strip() for l in settings_path.read_text(encoding="utf-8", errors="replace").splitlines() if l.strip()]
        if len(lines) < 2:
            result["error"] = "ferrum_core_settings_incomplete"
            return result
        export_dir = Path(lines[1])
        result["export_dir"] = str(export_dir)
        # Ferrum Core schreibt typischerweise telemetry.json / j04-telemetry.json im Export-Ordner
        candidates = [
            export_dir / "telemetry.json",
            export_dir / "j04-telemetry.json",
            export_dir / "live.json",
            export_dir / "j04-state.json",
        ]
        found_file = next((c for c in candidates if c.exists()), None)
        if found_file is None and export_dir.exists():
            jsons = sorted(
                export_dir.glob("*.json"),
                key=lambda p: p.stat().st_mtime,
                reverse=True,
            )
            found_file = jsons[0] if jsons else None
        if found_file is None:
            result["error"] = "j04_telemetry_file_missing"
            return result
        result["telemetry_file"] = str(found_file)
        age_ms = max(0, int((time.time() - found_file.stat().st_mtime) * 1000))
        result["age_ms"] = age_ms
        raw = found_file.read_text(encoding="utf-8", errors="replace")
        result["signed_j04sig2"] = ("J04SIG2" in raw) or ("sig" in raw and "kid" in raw)
        # Normal-Profil TTL 5 s, Eco 12 s
        result["fresh"] = age_ms <= 12_000
        if not result["fresh"]:
            result["error"] = f"j04_telemetry_stale_{age_ms}ms"
    except Exception as exc:
        result["error"] = str(exc)
    return result


def _is_binary_stale(binary_path: Path, src_dir: Path) -> bool:
    if not binary_path.exists() or not src_dir.exists():
        return False
    bin_mtime = binary_path.stat().st_mtime
    for p in src_dir.rglob("*.rs"):
        try:
            if p.stat().st_mtime > bin_mtime + 2.0:
                return True
        except OSError:
            continue
    return False


class UnifiedRuntimeManager:
    """Zentrale Komponenten-, Konflikt-, Health- und Diagnose-Instanz für E06A."""

    def __init__(
        self,
        resource_coordinator: ResourceCoordinator,
        repo_root: Path = REPO_ROOT,
        jarvis_root: Path | None = None,
        gateway_port: int = 19987,
        gateway_token: str | None = None,
        voice_port: int = 9988,
        voice_token: str | None = None,
        platform_port: int = 19890,
        process_probe=inspect_windows_processes,
        port_probe=inspect_listening_ports,
        j04_probe=inspect_j04sig2_export,
    ) -> None:
        self.rc = resource_coordinator
        self.repo_root = repo_root
        self.jarvis_root = jarvis_root or self._detect_jarvis_root()
        self.gateway_port = gateway_port
        self.identity_strict = False  # CA07-G1-C: vom Plattform-Store gesetzt
        self.gateway_token = gateway_token
        self.voice_port = voice_port
        self.voice_token = voice_token
        self.platform_port = platform_port
        self._process_probe = process_probe
        self._port_probe = port_probe
        self._j04_probe = j04_probe

    def _detect_jarvis_root(self) -> Path:
        for cand in (
            self.repo_root.parent / "ferrum-jarvis",
            Path(r"C:\Users\USERNAME\Projekte\Worktrees\ferrum-e05\ferrum-jarvis"),
            Path(r"C:\Users\USERNAME\Projekte\ferrum-jarvis"),
        ):
            if cand.exists():
                return cand
        return self.repo_root.parent / "ferrum-jarvis"

    def _git_short_rev(self, repo: Path) -> str | None:
        if not repo.exists():
            return None
        try:
            return (
                subprocess.check_output(
                    ["git", "-C", str(repo), "rev-parse", "--short=7", "HEAD"],
                    stderr=subprocess.DEVNULL,
                    timeout=2,
                    creationflags=subprocess.CREATE_NO_WINDOW if os.name == "nt" else 0,
                )
                .decode("utf-8", errors="replace")
                .strip()
            )
        except Exception:
            return None

    def check_paths_and_binaries(self) -> dict[str, Any]:
        """Prüft Modell-, Worker- und Binary-Pfade sowie Stale-Binary-Risiken."""
        runtime_dir = Path(os.environ.get("FERRUM_RUNTIME_DIR") or (Path.home() / ".ferrum"))
        models_dir = Path(os.environ.get("FERRUM_MODELS_DIR") or (runtime_dir / "models" / "v01"))
        gw_bin = self.repo_root / "ferrum-core" / "target" / "brain" / "release" / "ferrum-gateway.exe"
        # Fallback: E05-Worktree-Release-Binary falls im neuen E06A-Worktree noch nicht neu kompiliert
        e05_gw_bin = Path(r"C:\Users\USERNAME\Projekte\Worktrees\ferrum-e05\ferrum-evolution\ferrum-core\target\brain\release\ferrum-gateway.exe")
        if not gw_bin.exists() and e05_gw_bin.exists():
            gw_bin = e05_gw_bin

        voice_bin = self.repo_root / "voice-engine" / "target" / "release" / "ferrum-voice.exe"
        e05_voice_bin = Path(r"C:\Users\USERNAME\Projekte\Worktrees\ferrum-e05\ferrum-evolution\voice-engine\target\release\ferrum-voice.exe")
        if not voice_bin.exists() and e05_voice_bin.exists():
            voice_bin = e05_voice_bin

        jarvis_bin = self.jarvis_root / "target" / "brain" / "release" / "ferrum-jarvis.exe"
        py_venv = runtime_dir / "voice-venv" / "Scripts" / "python.exe"
        stt_dir = models_dir / "stt-de"
        tts_dir = models_dir / "tts-de"
        local_voice_py = self.repo_root / "voice-engine" / "sidecars" / "local_voice.py"
        wake_worker_py = self.repo_root / "voice-engine" / "sidecars" / "wake_worker.py"

        items = {
            "gateway_binary": {
                "path": str(gw_bin),
                "exists": gw_bin.exists(),
                "stale": _is_binary_stale(gw_bin, self.repo_root / "ferrum-core" / "crates"),
            },
            "jarvis_binary": {
                "path": str(jarvis_bin),
                "exists": jarvis_bin.exists(),
                "stale": _is_binary_stale(jarvis_bin, self.jarvis_root / "src"),
            },
            "voice_binary": {
                "path": str(voice_bin),
                "exists": voice_bin.exists(),
                "stale": _is_binary_stale(voice_bin, self.repo_root / "voice-engine" / "src"),
            },
            "voice_python_venv": {"path": str(py_venv), "exists": py_venv.exists()},
            "stt_model_dir": {"path": str(stt_dir), "exists": stt_dir.exists()},
            "tts_model_dir": {"path": str(tts_dir), "exists": tts_dir.exists()},
            "voice_sidecar": {"path": str(local_voice_py), "exists": local_voice_py.exists()},
            "wake_worker": {"path": str(wake_worker_py), "exists": wake_worker_py.exists()},
        }
        return items

    def probe_gateway_and_jarvis(self) -> dict[str, Any]:
        """Fragt das isolierte Gateway (Health, /ui-config.js, JARVIS-Status, Telemetrie) ab."""
        base = f"http://127.0.0.1:{self.gateway_port}"
        info: dict[str, Any] = {
            "reachable": False,
            "ui_config_ok": False,
            "ui_config_detail": None,
            "jarvis_connected": False,
            "jarvis_fields": None,
            "telemetry": None,
            "demo_mode_detected": False,
            "error": None,
        }
        st, body, err = _http_get(f"{base}/health", bearer_token=self.gateway_token, timeout=1.5)
        if st == 200:
            info["reachable"] = True
        elif st == 401:
            info["reachable"] = True
            info["error"] = "gateway_auth_token_mismatch"
            return info
        else:
            info["error"] = err or "gateway_unreachable"
            return info

        # Prüfe /ui-config.js (Problemklasse: verlorene UI-Konfiguration)
        st_ui, ui_body, ui_err = _http_get(f"{base}/ui-config.js", timeout=1.5)
        if st_ui == 200 and "__FERRUM_CONFIG__" in ui_body:
            info["ui_config_ok"] = True
            info["ui_config_detail"] = "runtime_config_present"
        else:
            info["ui_config_ok"] = False
            info["ui_config_detail"] = ui_err or f"ui_config_http_{st_ui}"

        # CA07-G1-C: im Strict-Betrieb nie durch eine Statusabfrage ein JARVIS-Kind starten.
        status_path = "/v1/jarvis/status?probe=1" if self.identity_strict else "/v1/jarvis/status"
        child_present = not self.identity_strict
        st_j, j_body, _ = _http_get(
            f"{base}{status_path}", bearer_token=self.gateway_token, timeout=2.5
        )
        if st_j == 200:
            try:
                j_env = json.loads(j_body)
                data = j_env.get("data", {})
                info["jarvis_connected"] = data.get("connection") == "connected"
                info["jarvis_fields"] = data.get("fields")
                if data.get("jarvisInstanceId"):
                    child_present = True
            except Exception:
                pass

        st_t, t_body = 0, ""
        if child_present:
            st_t, t_body, _ = _http_get(
                f"{base}/v1/jarvis/telemetry", bearer_token=self.gateway_token, timeout=2.5
            )
        if st_t == 200:
            try:
                t_env = json.loads(t_body)
                info["telemetry"] = t_env.get("data")
                if not info["telemetry"].get("live", False):
                    info["demo_mode_detected"] = True
            except Exception:
                pass
        return info

    def probe_voice_engine(self) -> dict[str, Any]:
        """Fragt die isolierte Voice Engine ab und erkennt Mock- vs. Live-Betrieb."""
        base = f"http://127.0.0.1:{self.voice_port}"
        info: dict[str, Any] = {
            "reachable": False,
            "mock_detected": False,
            "providers": None,
            "state": None,
            "error": None,
        }
        st, body, err = _http_get(f"{base}/health", bearer_token=self.voice_token, timeout=1.5)
        if st == 200:
            info["reachable"] = True
            try:
                parsed = json.loads(body)
                provs = parsed.get("providers", {})
                info["providers"] = provs
                info["mock_detected"] = any(
                    bool(provs.get(k, {}).get("mock")) for k in ("stt", "tts", "brain")
                )
            except Exception:
                pass
        elif st == 401:
            info["reachable"] = True
            info["error"] = "voice_auth_token_mismatch"
        else:
            info["error"] = err or "voice_unreachable"
        return info

    def inspect_system(self) -> dict[str, Any]:
        """Vollständige Live-Bestandsaufnahme: Komponenten, Ports, Modelle, Live/Demo, Konflikte."""
        procs = self._process_probe()
        ports = self._port_probe()
        j04 = self._j04_probe()
        paths = self.check_paths_and_binaries()
        gw_probe = self.probe_gateway_and_jarvis()
        voice_probe = self.probe_voice_engine()
        fcc_reachable = any(p["port"] == 8082 and p["listening"] for p in ports)
        resources = self.rc.snapshot(fcc_reachable=fcc_reachable)

        evo_rev = self._git_short_rev(self.repo_root)
        jarvis_rev = self._git_short_rev(self.jarvis_root)

        # Laufende Instanzen pro Rolle zählen
        core_procs = [p for p in procs if p["name"].lower() == "ferrum-core.exe"]
        gw_procs = [p for p in procs if p["name"].lower() == "ferrum-gateway.exe"]
        voice_procs = [p for p in procs if p["name"].lower() == "ferrum-voice.exe"]
        ollama_procs = [p for p in procs if p["name"].lower() == "ollama.exe"]
        voicelab_procs = [
            p for p in procs if "voice-lab" in p.get("cmdline", "").lower()
        ]

        # Standardisierte ComponentDescriptors nach evolution.platform.v1
        components: list[dict[str, Any]] = [
            {
                "component_id": "platform-runtime",
                "version": PLATFORM_VERSION,
                "git_commit": evo_rev,
                "role": "runtime_coordinator",
                "runtime_kind": "python_service",
                "protocol": PLATFORM_PROTO,
                "port": self.platform_port,
                "pid": os.getpid(),
                "mode": "live",
                "health": "healthy",
                "detail": "Unified Runtime & Resource Coordinator aktiv",
            },
            {
                "component_id": "ferrum-core",
                "version": "rc2-j04sig2",
                "role": "hardware_telemetry",
                "runtime_kind": "rust_bin",
                "protocol": "J04SIG2",
                "pid": core_procs[0]["pid"] if core_procs else None,
                "binary_path": core_procs[0]["path"] if core_procs else None,
                "mode": "live" if (core_procs and j04.get("fresh")) else ("degraded" if core_procs else "offline"),
                "health": "healthy"
                if (core_procs and (j04.get("fresh") or (gw_probe.get("telemetry") or {}).get("live")))
                else ("degraded" if core_procs else "down"),
                "detail": f"PID={core_procs[0]['pid']}, export_age_ms={j04.get('age_ms')}"
                if core_procs
                else "ferrum-core.exe nicht aktiv",
            },
            {
                "component_id": "ollama-cuda",
                "version": "local-api",
                "role": "local_gpu_llm",
                "runtime_kind": "external_service",
                "protocol": "ollama-http/1",
                "port": 11434,
                "pid": ollama_procs[0]["pid"] if ollama_procs else None,
                "mode": "live" if resources["ollama"]["reachable"] else "offline",
                "health": "healthy" if resources["ollama"]["reachable"] else "down",
                "detail": f"installiert={len(resources['ollama']['installed_models'])}, geladen={len(resources['ollama']['loaded_models'])}, KI-VRAM={resources['ollama']['ai_vram_mb']} MB",
            },
            {
                "component_id": "evolution-gateway",
                "version": "0.5.0-e06a",
                "git_commit": evo_rev,
                "binary_path": paths["gateway_binary"]["path"],
                "role": "http_sse_gateway",
                "runtime_kind": "rust_bin",
                "protocol": "ferrum.integration.v1",
                "port": self.gateway_port,
                "pid": next((p["pid"] for p in ports if p["port"] == self.gateway_port and p["listening"]), None),
                "mode": "live"
                if (gw_probe["reachable"] and not gw_probe["demo_mode_detected"])
                else ("demo" if gw_probe["demo_mode_detected"] else "offline"),
                "health": "conflict"
                if len(gw_procs) > 1
                else ("healthy" if gw_probe["reachable"] and not gw_probe["error"] else ("degraded" if gw_probe["reachable"] else "down")),
                "detail": gw_probe["error"] or f"ui-config={gw_probe['ui_config_detail']}",
            },
            {
                "component_id": "ferrum-jarvis",
                "version": (gw_probe.get("jarvis_fields") or {}).get("phaseVersion") or "E05",
                "git_commit": jarvis_rev,
                "binary_path": paths["jarvis_binary"]["path"],
                "role": "cognitive_brain",
                "runtime_kind": "rust_bin",
                "protocol": "e01b-stdio/1",
                "mode": "live" if gw_probe["jarvis_connected"] else "offline",
                "health": "healthy" if gw_probe["jarvis_connected"] else "down",
                "detail": f"mode={(gw_probe.get('jarvis_fields') or {}).get('mode')}, model={(gw_probe.get('jarvis_fields') or {}).get('model')}"
                if gw_probe["jarvis_connected"]
                else "über Gateway nicht verbunden",
            },
            {
                "component_id": "ferrum-voice",
                "version": "v03-e05-bridge",
                "git_commit": evo_rev,
                "binary_path": paths["voice_binary"]["path"],
                "role": "voice_pipeline",
                "runtime_kind": "rust_bin",
                "protocol": "ferrum.voice.v1",
                "port": self.voice_port,
                "pid": next((p["pid"] for p in ports if p["port"] == self.voice_port and p["listening"]), None),
                "mode": "mock"
                if voice_probe["mock_detected"]
                else ("live" if voice_probe["reachable"] else "offline"),
                "health": "conflict"
                if len(voice_procs) > 1
                else ("degraded" if voice_probe["mock_detected"] else ("healthy" if voice_probe["reachable"] else "down")),
                "detail": "MOCK aktiv!" if voice_probe["mock_detected"] else (voice_probe["error"] or "bereit"),
            },
            {
                "component_id": "fcc-proxy",
                "version": "ai03g-9f0697d",
                "role": "online_optin_proxy",
                "runtime_kind": "python_service",
                "protocol": "openai-loopback/1",
                "port": 8082,
                "mode": "live" if fcc_reachable else "offline",
                "health": "healthy" if fcc_reachable else "down",
                "detail": "Optionaler Online-Proxy (nur bei explizitem Opt-in)",
            },
        ]

        if voicelab_procs or any(p["port"] == 8790 and p["listening"] for p in ports):
            components.append(
                {
                    "component_id": "v05-voice-lab",
                    "version": "v05a-external",
                    "role": "independent_voice_lab",
                    "runtime_kind": "python_service",
                    "protocol": "http/1",
                    "port": 8790,
                    "pid": voicelab_procs[0]["pid"] if voicelab_procs else None,
                    "mode": "live",
                    "health": "healthy",
                    "detail": "Unabhängige V05-Entwicklungsinstanz (unberührt)",
                }
            )

        # Konflikt- und Fehleranalyse für alle 7 geforderten Problemklassen
        conflicts: list[dict[str, Any]] = []

        # 1. Konkurrierende Voice Engines
        if len(voice_procs) > 1:
            conflicts.append(
                {
                    "code": "CONFLICT_COMPETING_VOICE_ENGINE",
                    "severity": "error",
                    "message": f"{len(voice_procs)} parallele ferrum-voice.exe Prozesse erkannt (PIDs: {[p['pid'] for p in voice_procs]}).",
                    "remediation": "Alte Sitzung sauber beenden (start-platform.ps1 -Stop), bevor eine neue Voice Engine gestartet wird.",
                }
            )

        # 2. Mehrfach gestartete Gateway-Instanzen
        if len(gw_procs) > 1:
            conflicts.append(
                {
                    "code": "CONFLICT_DUPLICATE_GATEWAY",
                    "severity": "error",
                    "message": f"{len(gw_procs)} parallele ferrum-gateway.exe Prozesse erkannt (PIDs: {[p['pid'] for p in gw_procs]}).",
                    "remediation": "Nur eine Gateway-Instanz pro Port-Profil betreiben; verwaiste Instanzen per -Stop beenden.",
                }
            )

        # 3. Falsche oder veraltete Binaries
        for key in ("gateway_binary", "jarvis_binary", "voice_binary"):
            entry = paths[key]
            if not entry["exists"]:
                conflicts.append(
                    {
                        "code": "WARN_MISSING_BINARY",
                        "severity": "warning",
                        "message": f"Erwartetes Release-Binary fehlt: {entry['path']}",
                        "remediation": "Mit -Build starten oder gültiges Worktree-Binary konfigurieren.",
                    }
                )
            elif entry.get("stale"):
                conflicts.append(
                    {
                        "code": "WARN_STALE_OR_WRONG_BINARY",
                        "severity": "warning",
                        "message": f"Binary ist älter als Rust-Quellcode: {entry['path']}",
                        "remediation": "Neu bauen, damit keine veralteten Stände laufen.",
                    }
                )

        # 4. Verlorene UI-Konfiguration
        if gw_probe["reachable"] and not gw_probe["ui_config_ok"]:
            conflicts.append(
                {
                    "code": "ERROR_MISSING_UI_CONFIG",
                    "severity": "error",
                    "message": f"Gateway liefert keine gültige /ui-config.js ({gw_probe['ui_config_detail']}).",
                    "remediation": "Gateway über start-platform.ps1 / start-ferrum.ps1 mit gesetztem FERRUM_BRAIN_ENTRY und Token starten.",
                }
            )

        # 5. Ungewollter Demo- oder Mock-Modus
        if gw_probe["demo_mode_detected"]:
            conflicts.append(
                {
                    "code": "WARN_UNINTENDED_DEMO_OR_MOCK_MODE",
                    "severity": "warning",
                    "message": "Gateway-Telemetrie meldet live=false (Demo-Fallback aktiv statt J04SIG2-Live).",
                    "remediation": "Ferrum Core prüfen und JARVIS-Live-Telemetrie neu abrufen.",
                }
            )
        if voice_probe["mock_detected"]:
            conflicts.append(
                {
                    "code": "WARN_UNINTENDED_DEMO_OR_MOCK_MODE",
                    "severity": "error",
                    "message": "Voice Engine läuft mit aktivem MOCK-Provider (STT/TTS/Brain).",
                    "remediation": "Voice Engine ohne --mock und mit gültigem voice-venv sowie Modellpfaden starten.",
                }
            )

        # 6. Fehlerhafte Modell- und Worker-Pfade
        for key in ("voice_python_venv", "stt_model_dir", "tts_model_dir", "voice_sidecar", "wake_worker"):
            if not paths[key]["exists"]:
                conflicts.append(
                    {
                        "code": "ERROR_BROKEN_MODEL_OR_WORKER_PATHS",
                        "severity": "error",
                        "message": f"Erforderlicher Modell- oder Worker-Pfad fehlt ({key}): {paths[key]['path']}",
                        "remediation": "Pfad bzw. voice-venv prüfen; siehe docs/v01/WINDOWS_VALIDIERUNG.md.",
                    }
                )

        # 7. Veraltete oder fehlende J04SIG2-Telemetrie
        live_tel_ok = bool((gw_probe.get("telemetry") or {}).get("live"))
        if not core_procs:
            conflicts.append(
                {
                    "code": "ERROR_STALE_OR_MISSING_J04SIG2",
                    "severity": "error",
                    "message": "ferrum-core.exe läuft nicht – keine Live-J04SIG2-Hardwaretelemetrie verfügbar.",
                    "remediation": "Ferrum Core starten; UI darf fehlende Werte nicht als Demo-Zahlen tarnen.",
                }
            )
        elif not j04.get("fresh") and not live_tel_ok:
            conflicts.append(
                {
                    "code": "ERROR_STALE_OR_MISSING_J04SIG2",
                    "severity": "warning",
                    "message": f"J04SIG2-Export ist veraltet oder unlesbar ({j04.get('error')}, Alter={j04.get('age_ms')} ms).",
                    "remediation": "Ferrum Core Exportpfad in ferrum-rc2.settings prüfen.",
                }
            )

        return {
            "proto": PLATFORM_PROTO,
            "platform_version": PLATFORM_VERSION,
            "timestamp_utc": utc_now_iso(),
            "components": components,
            "ports": ports,
            "conflicts": conflicts,
            "conflict_count": len(conflicts),
            "j04sig2": j04,
            "paths": paths,
            "gateway_probe": gw_probe,
            "voice_probe": voice_probe,
            "resources": resources,
        }
