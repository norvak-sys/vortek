"""FERRUM V06B – Voice Profile Manager + local control UI backend.

Stdlib only (threading HTTP server). Keeps all personal voice references and
profile state outside Git (~/.ferrum/v06b). Proxies the local Rust voice engine
with the shared loopback token. No external network calls, no paid APIs.
"""
from __future__ import annotations

import argparse
import base64
import io
import json
import os
import re
import shutil
import subprocess
import sys
import threading
import time
import urllib.error
import urllib.request
import wave
from pathlib import Path
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import urlparse, parse_qs

sys.path.insert(0, str(Path(__file__).resolve().parent))
from conversation import ConversationLog  # noqa: E402

CONVERSATION = ConversationLog()

ROOT = Path(__file__).resolve().parents[1]
RUNTIME = Path(os.environ.get("FERRUM_RUNTIME_DIR") or (Path.home() / ".ferrum"))
STATE_DIR = RUNTIME / "v06b"
STATE_FILE = STATE_DIR / "state.json"
DESIGN_DIR = STATE_DIR / "voice-design-refs"
WEB_DIR = Path(__file__).resolve().parent / "web"
PERSONAL_REF = RUNTIME / "v06a_hf01" / "reference" / "own_voice_ref15.wav"
LOCAL_REF_ID = "own_voice_ref15"
VOICE_LIBRARY_FILE = Path(os.environ.get("FERRUM_V06B_VOICE_LIBRARY") or (STATE_DIR / "voice_library" / "voice_library.json"))

PERSONALITIES = [
    {"id": "JARVIS", "label": "JARVIS", "traits": ["ruhig", "praezise", "elegant", "trockener Humor"],
     "tone": "Ruhig, praezise, elegant, trockener Humor", "status": "placeholder"},
    {"id": "ULTRON", "label": "ULTRON", "traits": ["tiefgruendig", "selbstbewusst", "sarkastisch", "dunkel kontrolliert"],
     "tone": "Tiefgruendig, selbstbewusst, sarkastisch, dunkler kontrollierter Sprachstil", "status": "placeholder"},
    {"id": "NOVA", "label": "NOVA", "traits": ["freundlich", "natuerlich", "warm"],
     "tone": "Freundlich, natuerlich, warm", "status": "placeholder"},
    {"id": "ROBIN", "label": "ROBIN", "traits": ["eigene autorisierte Stimme"],
     "tone": "Eigene autorisierte Stimme von Robin", "status": "authorized_reference_local"},
    {"id": "CUSTOM", "label": "CUSTOM", "traits": ["frei konfigurierbar"],
     "tone": "Frei konfigurierbare Persoenlichkeit und Stimme", "status": "placeholder"},
]

DEFAULT_PROFILES = [
    {
        "id": "robin_qwen17", "label": "Robin (Qwen3-TTS 1.7B, beste Qualitaet)",
        "engine_voice_profile": "qwen17_jarvis", "runtime_profile": "quality",
        "model": "Qwen3-TTS-12Hz-1.7B-Base Q8_0 CUDA", "engine": "audiocpp",
        "reference_id": LOCAL_REF_ID, "reference_path": str(PERSONAL_REF),
        "reference_sha256": "8f6fc0d8d0d9a6f5ada7e634a330e33a2f6b566bbe951a5584b559f54e4936bb",
        "fallback_profile": "robin_qwen06", "preview_via": "engine",
        "usage_clearance": "own_voice_authorized_local_tests", "builtin": True,
    },
    {
        "id": "robin_qwen06", "label": "Robin (Qwen3-TTS 0.6B, ausgewogen)",
        "engine_voice_profile": "qwen06_jarvis", "runtime_profile": "balanced",
        "model": "Qwen3-TTS-12Hz-0.6B-Base Q8_0 CUDA", "engine": "audiocpp",
        "reference_id": LOCAL_REF_ID, "reference_path": str(PERSONAL_REF),
        "reference_sha256": "8f6fc0d8d0d9a6f5ada7e634a330e33a2f6b566bbe951a5584b559f54e4936bb",
        "fallback_profile": "robin_qwen17", "preview_via": "engine",
        "usage_clearance": "own_voice_authorized_local_tests", "builtin": True,
    },
    {
        "id": "gaming_pocket", "label": "Gaming (PocketTTS CPU, kein GPU-VRAM)",
        "engine_voice_profile": "pocket_juergen", "runtime_profile": "gaming",
        "model": "PocketTTS 6L CPU (juergen)", "engine": "pocket",
        "reference_id": "", "reference_path": "", "reference_sha256": "",
        "fallback_profile": "eco_thorsten", "preview_via": "engine",
        "usage_clearance": "bundled_tts_voice", "builtin": True,
    },
    {
        "id": "eco_thorsten", "label": "ECO (Piper Thorsten CPU, sparsam)",
        "engine_voice_profile": "thorsten", "runtime_profile": "eco",
        "model": "Piper Thorsten (de_DE, CPU)", "engine": "piper",
        "reference_id": "", "reference_path": "", "reference_sha256": "",
        "fallback_profile": "gaming_pocket", "preview_via": "engine",
        "usage_clearance": "bundled_tts_voice", "builtin": True,
    },
    {
        "id": "voice_lab_omni", "label": "Voice Lab: OmniVoice Q8 (eigene Referenz, experimentell)",
        "engine_voice_profile": "qwen06_jarvis", "runtime_profile": "balanced",
        "model": "OmniVoice Q8_0 CUDA", "engine": "omnivoice",
        "reference_id": LOCAL_REF_ID, "reference_path": str(PERSONAL_REF),
        "reference_sha256": "8f6fc0d8d0d9a6f5ada7e634a330e33a2f6b566bbe951a5584b559f54e4936bb",
        "fallback_profile": "robin_qwen06", "preview_via": "engine", "hf02_profile": "jarvis-omni-q8",
        "usage_clearance": "own_voice_authorized_local_tests", "builtin": True,
    },
    {
        "id": "voice_lab_chatterbox", "label": "Voice Lab: Chatterbox Multilingual Q8 (eigene Referenz, experimentell)",
        "engine_voice_profile": "qwen06_jarvis", "runtime_profile": "balanced",
        "model": "Chatterbox Multilingual Q8_0 CUDA", "engine": "chatterbox",
        "reference_id": LOCAL_REF_ID, "reference_path": str(PERSONAL_REF),
        "reference_sha256": "8f6fc0d8d0d9a6f5ada7e634a330e33a2f6b566bbe951a5584b559f54e4936bb",
        "fallback_profile": "robin_qwen06", "preview_via": "engine", "hf02_profile": "jarvis-chatterbox-multi",
        "usage_clearance": "own_voice_authorized_local_tests", "builtin": True,
    },
]

ID_RE = re.compile(r"^[a-z0-9][a-z0-9_-]{1,39}$")
_LOCK = threading.RLock()
_ENGINE_URL = "http://127.0.0.1:8788"
_TOKEN = ""
MAX_BODY_BYTES = 1_000_000
LOOPBACK_HOSTS = {"127.0.0.1", "localhost", "::1"}


def load_voice_library() -> dict:
    """Read the local VoiceStudio-imported voice library (outside Git)."""
    if not VOICE_LIBRARY_FILE.is_file():
        return {}
    try:
        data = json.loads(VOICE_LIBRARY_FILE.read_text(encoding="utf-8"))
    except Exception:
        return {}
    return data if isinstance(data, dict) else {}


def library_profiles() -> list[dict]:
    """Build manager profiles from the local library; no paths in the repo."""
    lib = load_voice_library()
    refs = lib.get("references") if isinstance(lib.get("references"), dict) else {}
    out: list[dict] = []
    for pid, entry in (lib.get("profiles") or {}).items():
        if not isinstance(entry, dict) or not entry.get("manager_profile", True):
            continue
        ref = refs.get(entry.get("local_reference_id") or "") or {}
        out.append({
            "id": pid,
            "label": entry.get("manager_label") or entry.get("label") or pid,
            "engine_voice_profile": pid,
            "runtime_profile": entry.get("manager_runtime_profile") or "balanced",
            "model": entry.get("model_display") or entry.get("model_version") or entry.get("model") or "",
            "engine": "audiocpp",
            "reference_id": entry.get("local_reference_id") or "",
            "reference_path": ref.get("audio_path") or "",
            "reference_sha256": ref.get("sha256") or "",
            "fallback_profile": entry.get("fallback_profile") or "",
            "preview_via": "engine",
            "usage_clearance": entry.get("usage_clearance") or "voicestudio_import_local_tests",
            "builtin": True,
            "voice_id": entry.get("voice_id") or "",
            "source": "local_voice_library",
        })
    return out


def all_builtin_profiles() -> list[dict]:
    return [*DEFAULT_PROFILES, *library_profiles()]


def known_engine_voice_profiles() -> set[str]:
    return {"qwen17_jarvis", "qwen06_jarvis", "pocket_juergen", "thorsten", "auto"} | set(
        (load_voice_library().get("profiles") or {}).keys()
    )


def default_state() -> dict:
    return {
        "contract": "ferrum.v06b.voice_manager.v1",
        "note": "Local only. Personal voice references stay outside Git.",
        "voice_profiles": [dict(p) for p in all_builtin_profiles()],
        "active_profile_id": "robin_qwen17",
        "active_personality": "JARVIS",
        "active_mode": "quality",
        "autostart": {"enabled": False, "configured": False, "note": "Nur Option; keine Windows-Autostart-Aenderung vorgenommen."},
        "wake_enabled": True,
        "hands_free": True,
        "updated_at": None,
    }


def load_state() -> dict:
    with _LOCK:
        if STATE_FILE.is_file():
            try:
                data = json.loads(STATE_FILE.read_text(encoding="utf-8"))
                base = default_state()
                base.update(data)
                # Builtin defaults and local-library profiles are always present;
                # custom profiles stay preserved. Imported library profiles are
                # refreshed from the local library on every load.
                ids = {p["id"] for p in base.get("voice_profiles", [])}
                for p in all_builtin_profiles():
                    if p["id"] not in ids:
                        base["voice_profiles"].append(dict(p))
                    elif p.get("source") == "local_voice_library":
                        for idx, cur in enumerate(base["voice_profiles"]):
                            if cur.get("id") == p["id"]:
                                base["voice_profiles"][idx] = dict(p)
                                break
                return base
            except Exception:
                pass
        return default_state()


def save_state(state: dict) -> None:
    STATE_DIR.mkdir(parents=True, exist_ok=True)
    state["updated_at"] = time.strftime("%Y-%m-%dT%H:%M:%S%z")
    tmp = STATE_FILE.with_suffix(".tmp")
    tmp.write_text(json.dumps(state, ensure_ascii=False, indent=2), encoding="utf-8")
    tmp.replace(STATE_FILE)


def engine_request(method: str, path: str, body: dict | None = None, timeout: float = 60.0) -> tuple[int, dict]:
    url = _ENGINE_URL.rstrip("/") + path
    data = None
    headers = {"Authorization": f"Bearer {_TOKEN}"}
    if body is not None:
        data = json.dumps(body, ensure_ascii=False).encode("utf-8")
        headers["Content-Type"] = "application/json"
    req = urllib.request.Request(url, data=data, headers=headers, method=method)
    try:
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            raw = resp.read().decode("utf-8", "replace")
            try:
                return resp.status, json.loads(raw) if raw else {}
            except Exception:
                return resp.status, {"raw": raw}
    except urllib.error.HTTPError as e:
        raw = e.read().decode("utf-8", "replace")
        try:
            return e.code, json.loads(raw)
        except Exception:
            return e.code, {"error": raw}
    except Exception as e:
        return 503, {"error": str(e), "engine_offline": True}


def pcm16_hex_to_wav_b64(hex_data: str, sample_rate: int) -> str:
    pcm = bytes.fromhex(hex_data)
    buf = io.BytesIO()
    with wave.open(buf, "wb") as w:
        w.setnchannels(1)
        w.setsampwidth(2)
        w.setframerate(int(sample_rate))
        w.writeframes(pcm)
    return base64.b64encode(buf.getvalue()).decode("ascii")


def apply_profile_to_engine(profile: dict, mode_override: str | None = None) -> dict:
    payload = {
        "voice_profile": profile.get("engine_voice_profile") or "auto",
        "performance_profile": mode_override or profile.get("runtime_profile") or "balanced",
    }
    status, res = engine_request("POST", "/v1/voice/settings", payload, timeout=25.0)
    if status >= 400:
        return {"ok": False, "status": status, "response": res}
    # Verify the runtime switch actually took effect (worker unload/load can take a moment).
    want_mode = str(payload["performance_profile"])
    want_voice = str(payload["voice_profile"])
    verified = False
    last_perf = {}
    deadline = time.time() + 8.0
    while time.time() < deadline:
        code, st = engine_request("GET", "/v1/voice/status", timeout=5.0)
        last_perf = (st.get("performance") or {}) if code < 400 else {}
        requested_voice = last_perf.get("requestedProfile")
        effective_voice = last_perf.get("voiceProfile")
        # Real router path: requested profile must be preserved AND the
        # effective voice must either match it or be a declared, unavoidable
        # change (BALANCED pair / resource fallback). A silent fallback is not
        # accepted as verified.
        voice_ok = (
            requested_voice == want_voice
            and bool(effective_voice)
            and (
                effective_voice == want_voice
                or bool(last_perf.get("voiceChanged"))
                or bool(last_perf.get("voiceChangeReason"))
            )
        )
        if last_perf.get("profile") == want_mode and voice_ok:
            verified = True
            break
        if not last_perf:
            # Mock/legacy engines expose no TTS-router performance block; verify
            # the persisted runtime settings instead so profile/mode separation
            # remains testable without changing the real-engine verification.
            sc, sres = engine_request("GET", "/v1/voice/settings", timeout=5.0)
            sset = (sres.get("settings") or {}) if sc < 400 else {}
            if sset.get("performance_profile") == want_mode and sset.get("voice_profile") == want_voice:
                verified = True
                last_perf = {"profile": want_mode, "requestedProfile": want_voice, "voiceProfile": want_voice,
                             "verifiedVia": "settings-fallback"}
                break
        time.sleep(0.1)
    return {"ok": verified, "status": status, "verified": verified, "performance": last_perf, "response": res}




def find_profile(state: dict, pid: str) -> dict | None:
    for p in state.get("voice_profiles", []):
        if p.get("id") == pid:
            return p
    return None


def normalize_profile(body: dict, existing: dict | None = None) -> dict:
    p = dict(existing or {})
    allowed = [
        "id", "label", "engine_voice_profile", "runtime_profile", "model", "engine",
        "reference_id", "reference_path", "reference_sha256", "fallback_profile",
        "preview_via", "hf02_profile", "usage_clearance", "design", "notes",
    ]
    for k in allowed:
        if k in body:
            p[k] = body[k]
    if existing is None:
        p.setdefault("builtin", False)
        p["preview_via"] = p.get("preview_via") or ("hf02" if p.get("hf02_profile") else "engine")
        p.setdefault("runtime_profile", "balanced")
        p.setdefault("engine_voice_profile", "qwen06_jarvis")
        p.setdefault("engine", "audiocpp")
        p.setdefault("reference_id", "")
        p.setdefault("reference_path", "")
        p.setdefault("reference_sha256", "")
        p.setdefault("fallback_profile", "robin_qwen06")
        p.setdefault("usage_clearance", "local_research_personal_tests")
    if p.get("engine_voice_profile") not in known_engine_voice_profiles():
        raise ValueError("engine_voice_profile muss ein bekanntes Engine-Profil sein (Standard oder lokale Stimmbibliothek)")
    if p.get("runtime_profile") not in ("quality", "balanced", "gaming", "eco"):
        raise ValueError("runtime_profile muss quality, balanced, gaming oder eco sein")
    # V06B: previews always use the single engine audio.cpp runtime; a second
    # UnifiedAudioController in the manager would collide on the audio.cpp server.
    # Existing profiles with legacy preview_via=hf02 are migrated transparently.
    if p.get("preview_via") not in ("engine", "hf02"):
        raise ValueError("preview_via muss engine sein")
    p["preview_via"] = "engine"
    # Personal references are referenced by path only; never copied into Git.
    ref_path = p.get("reference_path") or ""
    if ref_path and not Path(ref_path).exists():
        raise ValueError(f"Referenzdatei nicht gefunden: {ref_path}")
    if not p.get("reference_id"):
        p["reference_path"] = ""
    return p


def list_resources() -> dict:
    out: dict = {"timestamp": time.strftime("%Y-%m-%dT%H:%M:%S%z"), "gpu": None, "ram": None, "processes": []}
    try:
        ps = subprocess.run(
            ["nvidia-smi", "--query-gpu=name,memory.total,memory.used,memory.free,utilization.gpu,temperature.gpu",
             "--format=csv,noheader,nounits"], capture_output=True, text=True, timeout=5, creationflags=0x08000000)
        if ps.returncode == 0 and ps.stdout.strip():
            parts = [x.strip() for x in ps.stdout.strip().splitlines()[0].split(",")]
            if len(parts) >= 6:
                out["gpu"] = {"name": parts[0], "totalMiB": int(float(parts[1])), "usedMiB": int(float(parts[2])),
                              "freeMiB": int(float(parts[3])), "utilPct": int(float(parts[4])), "tempC": int(float(parts[5]))}
    except Exception as e:
        out["gpu_error"] = str(e)
    try:
        import psutil  # type: ignore
        vm = psutil.virtual_memory()
        out["ram"] = {"totalMiB": vm.total // 1048576, "usedMiB": (vm.total - vm.available) // 1048576,
                      "availableMiB": vm.available // 1048576, "percent": vm.percent}
        for proc in psutil.process_iter(["pid", "name", "memory_info", "cmdline"]):
            try:
                name = (proc.info.get("name") or "").lower()
                cmd = " ".join(proc.info.get("cmdline") or [])
                if any(k in name for k in ("ferrum-voice", "audiocpp", "ollama")) or "local_voice.py" in cmd or "wake_worker.py" in cmd or "pocket_tts_worker.py" in cmd or "audio_cpp_worker.py" in cmd:
                    rss = proc.info.get("memory_info").rss // 1048576 if proc.info.get("memory_info") else 0
                    out["processes"].append({"pid": proc.info["pid"], "name": proc.info.get("name"), "rssMiB": rss, "cmd": cmd[:160]})
            except Exception:
                pass
    except Exception as e:
        out["ram_error"] = str(e)
    return out


def build_app_state() -> dict:
    state = load_state()
    status, engine_health = engine_request("GET", "/health", timeout=5.0)
    status_code, engine_status = engine_request("GET", "/v1/voice/status", timeout=5.0)
    _, devices = engine_request("GET", "/v1/voice/devices", timeout=5.0)
    _, settings = engine_request("GET", "/v1/voice/settings", timeout=5.0)
    if status_code < 400 and isinstance(engine_status, dict) and "hands_free" in engine_status:
        # Engine truth wins over a stale persisted manager state.
        state["hands_free"] = bool(engine_status["hands_free"])
    return {
        "manager": state,
        "personalities": PERSONALITIES,
        "engine": {"online": status < 400 and not engine_health.get("engine_offline"), "health": engine_health,
                   "status": engine_status, "devices": devices, "settings": settings},
        "resources": list_resources(),
        "reference": {"id": LOCAL_REF_ID, "path": str(PERSONAL_REF), "exists": PERSONAL_REF.is_file(),
                      "sha256_expected": "8f6fc0d8d0d9a6f5ada7e634a330e33a2f6b566bbe951a5584b559f54e4936bb"},
        "voice_library": {"path": str(VOICE_LIBRARY_FILE), "exists": VOICE_LIBRARY_FILE.is_file(),
                          "engine_profiles": sorted((load_voice_library().get("profiles") or {}).keys())},
        "directories": {"state": str(STATE_FILE), "design_refs": str(DESIGN_DIR)},
        "note": "Persoenliche akustische Abnahme (Wake Word, Barge-in, Geraete) bleibt Robin vorbehalten.",
    }


class Handler(BaseHTTPRequestHandler):
    server_version = "FerrumV06BManager/1.0"

    def log_message(self, fmt, *args):
        sys.stderr.write("[v06b-manager] " + (fmt % args) + "\n")

    def _send(self, code: int, obj, content_type: str = "application/json; charset=utf-8"):
        if isinstance(obj, (dict, list)):
            raw = json.dumps(obj, ensure_ascii=False).encode("utf-8")
        elif isinstance(obj, str):
            raw = obj.encode("utf-8")
        else:
            raw = obj
        self.send_response(code)
        self.send_header("Content-Type", content_type)
        self.send_header("Content-Length", str(len(raw)))
        self.send_header("Cache-Control", "no-store")
        self.send_header("X-Content-Type-Options", "nosniff")
        self.send_header("X-Frame-Options", "DENY")
        self.send_header("Referrer-Policy", "no-referrer")
        self.end_headers()
        self.wfile.write(raw)

    def _host_allowed(self) -> bool:
        host = (self.headers.get("Host") or "").strip().lower()
        if not host:
            return False
        if host.startswith("["):
            hostname = host[1:].split("]", 1)[0]
        else:
            hostname = host.split(":", 1)[0]
        return hostname in LOOPBACK_HOSTS

    def _origin_allowed(self) -> bool:
        origin = (self.headers.get("Origin") or "").strip()
        if not origin or origin == "null":
            return not origin
        try:
            u = urlparse(origin)
            return u.scheme == "http" and (u.hostname or "").lower() in LOOPBACK_HOSTS
        except Exception:
            return False

    def _guard(self, require_json: bool = False) -> bool:
        # Loopback-only API: blocks DNS rebinding (Host), cross-origin browser
        # requests (Origin) and simple text/plain CSRF POSTs (Content-Type).
        if not self._host_allowed() or not self._origin_allowed():
            self._send(403, {"error": "forbidden_origin_or_host"})
            return False
        if require_json:
            ctype = (self.headers.get("Content-Type") or "").split(";", 1)[0].strip().lower()
            if ctype != "application/json":
                self._send(415, {"error": "content_type_must_be_application_json"})
                return False
            if (self.headers.get("Transfer-Encoding") or "").strip():
                self._send(411, {"error": "content_length_required"})
                return False
        return True

    def _body(self) -> dict:
        try:
            n = int(self.headers.get("Content-Length") or 0)
        except Exception:
            raise ValueError("Content-Length ungueltig")
        if n < 0 or n > MAX_BODY_BYTES:
            raise ValueError("Anfrage zu gross")
        if n == 0:
            return {}
        raw = self.rfile.read(n)
        try:
            data = json.loads(raw.decode("utf-8"))
        except Exception:
            return {}
        return data if isinstance(data, dict) else {}

    def do_GET(self):
        if not self._guard():
            return
        parsed = urlparse(self.path)
        path = parsed.path
        q = parse_qs(parsed.query)
        try:
            if path in ("/", "/index.html"):
                data = (WEB_DIR / "index.html").read_bytes()
                return self._send(200, data, "text/html; charset=utf-8")
            if path in ("/calibration", "/calibration.html"):
                data = (WEB_DIR / "calibration.html").read_bytes()
                return self._send(200, data, "text/html; charset=utf-8")
            if path == "/api/conversation":
                try:
                    since = int((q.get("since") or ["-1"])[0])
                except ValueError:
                    since = -1
                return self._send(200, CONVERSATION.snapshot(since))
            if path == "/api/state":
                return self._send(200, build_app_state())
            if path == "/api/profiles":
                st = load_state()
                return self._send(200, {"profiles": st["voice_profiles"], "activeProfileId": st["active_profile_id"]})
            if path == "/api/personalities":
                return self._send(200, {"personalities": PERSONALITIES, "active": load_state()["active_personality"]})
            if path == "/api/resources":
                return self._send(200, list_resources())
            if path == "/api/engine/status":
                return self._send(*engine_request("GET", "/v1/voice/status"))
            if path == "/api/engine/calibration":
                # V06C-EARLY: Interactive Voice Calibration Center (proxy only).
                return self._send(*engine_request("GET", "/v1/voice/calibration"))
            if path == "/api/engine/devices":
                return self._send(*engine_request("GET", "/v1/voice/devices"))
            if path == "/api/engine/settings":
                return self._send(*engine_request("GET", "/v1/voice/settings"))
            if path == "/api/engine/performance":
                return self._send(*engine_request("GET", "/v1/voice/performance"))
            if path == "/api/engine/health":
                return self._send(*engine_request("GET", "/health"))
            if path == "/api/engine/events":
                # Short bounded event poll for the UI (SSE would pin a thread).
                status, health = engine_request("GET", "/v1/voice/events?since=0&timeout_ms=800", timeout=3.0)
                return self._send(status, health)
            if path == "/favicon.ico":
                return self._send(204, b"", "image/x-icon")
            return self._send(404, {"error": "not_found", "path": path})
        except Exception as e:
            return self._send(500, {"error": "internal_error", "message": str(e)})

    def do_POST(self):
        if not self._guard(require_json=True):
            return
        parsed = urlparse(self.path)
        path = parsed.path
        try:
            body = self._body()
        except ValueError as e:
            return self._send(413, {"error": "body_too_large", "message": str(e)})
        try:
            if path == "/api/conversation/clear":
                CONVERSATION.clear()
                return self._send(200, {"ok": True})
            if path == "/api/profiles":
                return self.create_profile(body)
            m = re.match(r"^/api/profiles/([a-z0-9_-]+)/duplicate$", path)
            if m:
                return self.duplicate_profile(m.group(1), body)
            m = re.match(r"^/api/profiles/([a-z0-9_-]+)/activate$", path)
            if m:
                return self.activate_profile(m.group(1))
            m = re.match(r"^/api/profiles/([a-z0-9_-]+)/preview$", path)
            if m:
                return self.preview_profile(m.group(1), body)
            if path == "/api/personality":
                st = load_state()
                pid = str(body.get("id", "")).upper()
                if not any(p["id"] == pid for p in PERSONALITIES):
                    return self._send(400, {"error": "unknown_personality"})
                st["active_personality"] = pid
                save_state(st)
                return self._send(200, {"ok": True, "activePersonality": pid,
                                        "note": "Persoenlichkeitsplatzhalter gespeichert; Brain-Prompt-Anbindung erfolgt in V06P."})
            if path == "/api/mode":
                return self.set_mode(body)
            if path in ("/api/control", "/api/engine/control"):
                return self.control(body)
            if path == "/api/engine/settings":
                status, res = engine_request("POST", "/v1/voice/settings", body, timeout=30.0)
                return self._send(status, res)
            if path in (
                "/api/engine/calibration/session",
                "/api/engine/calibration/session/step",
                "/api/engine/calibration/session/apply",
                "/api/engine/calibration/reset",
                "/api/engine/calibration/acoustic-test",
                "/api/engine/calibration/acoustic-test/abort",
            ):
                # V06C-EARLY: JSON-only proxy; engine keeps all validation/state.
                eng_path = "/v1/voice/" + path[len("/api/engine/"):]
                status, res = engine_request("POST", eng_path, body, timeout=35.0)
                return self._send(status, res)
            if path == "/api/autostart":
                st = load_state()
                # Only the configuration flag is stored; Windows autostart is NOT touched.
                st["autostart"] = {"enabled": bool(body.get("enabled", False)), "configured": bool(body.get("enabled", False)),
                                   "note": "Option gespeichert. Keine Windows-Autostart-Aenderung durch V06B; Umsetzung nur nach Freigabe."}
                save_state(st)
                return self._send(200, {"ok": True, "autostart": st["autostart"]})
            if path == "/api/design/preview":
                return self.design_preview(body)
            return self._send(404, {"error": "not_found", "path": path})
        except ValueError as e:
            return self._send(400, {"error": "validation_error", "message": str(e)})
        except Exception as e:
            return self._send(500, {"error": "internal_error", "message": str(e)})

    def do_PUT(self):
        if not self._guard(require_json=True):
            return
        parsed = urlparse(self.path)
        try:
            body = self._body()
        except ValueError as e:
            return self._send(413, {"error": "body_too_large", "message": str(e)})
        m = re.match(r"^/api/profiles/([a-z0-9_-]+)$", parsed.path)
        if not m:
            return self._send(404, {"error": "not_found"})
        try:
            pid = m.group(1)
            st = load_state()
            existing = find_profile(st, pid)
            if existing is None:
                return self._send(404, {"error": "profile_not_found", "id": pid})
            if "id" in body and body["id"] != pid:
                new_id = str(body["id"])
                if not ID_RE.match(new_id):
                    raise ValueError("Neue ID ungueltig (a-z, 0-9, _-, 2-40 Zeichen)")
                if find_profile(st, new_id):
                    raise ValueError("Neue ID existiert bereits")
                body["id"] = new_id
            updated = normalize_profile(body, existing)
            idx = st["voice_profiles"].index(existing)
            st["voice_profiles"][idx] = updated
            if st.get("active_profile_id") == pid and updated["id"] != pid:
                st["active_profile_id"] = updated["id"]
            save_state(st)
            return self._send(200, {"ok": True, "profile": updated, "renamed": updated["id"] != pid})
        except ValueError as e:
            return self._send(400, {"error": "validation_error", "message": str(e)})

    def do_DELETE(self):
        if not self._guard():
            return
        parsed = urlparse(self.path)
        if parsed.path == "/api/engine/calibration/session":
            status, res = engine_request("DELETE", "/v1/voice/calibration/session", timeout=15.0)
            return self._send(status, res)
        if parsed.path == "/api/engine/calibration/profile":
            qs = f"?{parsed.query}" if parsed.query else ""
            status, res = engine_request("DELETE", "/v1/voice/calibration/profile" + qs, timeout=15.0)
            return self._send(status, res)
        m = re.match(r"^/api/profiles/([a-z0-9_-]+)$", parsed.path)
        if not m:
            return self._send(404, {"error": "not_found"})
        pid = m.group(1)
        st = load_state()
        existing = find_profile(st, pid)
        if existing is None:
            return self._send(404, {"error": "profile_not_found", "id": pid})
        if existing.get("builtin"):
            return self._send(400, {"error": "builtin_profile_protected", "message": "Standardprofile koennen nicht geloescht werden (nur duplizieren/umbenennen)."})
        if len(st["voice_profiles"]) <= 1:
            return self._send(400, {"error": "last_profile"})
        st["voice_profiles"] = [p for p in st["voice_profiles"] if p["id"] != pid]
        if st.get("active_profile_id") == pid:
            st["active_profile_id"] = st["voice_profiles"][0]["id"]
        save_state(st)
        return self._send(200, {"ok": True, "deleted": pid, "activeProfileId": st["active_profile_id"]})

    def create_profile(self, body: dict):
        st = load_state()
        pid = str(body.get("id") or "").strip().lower()
        if not ID_RE.match(pid):
            raise ValueError("ID ungueltig: 2-40 Zeichen, a-z, 0-9, _, -")
        if find_profile(st, pid):
            raise ValueError("ID existiert bereits")
        if body.get("duplicate_of"):
            src = find_profile(st, str(body["duplicate_of"]))
            if src is None:
                raise ValueError("Quellprofil nicht gefunden")
            p = dict(src)
            p["id"] = pid
            p["label"] = body.get("label") or f"{src['label']} (Kopie)"
            p["builtin"] = False
            p = normalize_profile(p, None)
            p["builtin"] = False
        else:
            body = dict(body)
            body["id"] = pid
            if not body.get("label"):
                raise ValueError("label fehlt")
            p = normalize_profile(body, None)
        st["voice_profiles"].append(p)
        save_state(st)
        return self._send(200, {"ok": True, "profile": p})

    def duplicate_profile(self, pid: str, body: dict):
        st = load_state()
        src = find_profile(st, pid)
        if src is None:
            return self._send(404, {"error": "profile_not_found", "id": pid})
        base = str(body.get("id") or f"{pid}_copy").strip().lower()
        candidate = base
        n = 2
        while find_profile(st, candidate) or not ID_RE.match(candidate):
            candidate = f"{base[:34]}_{n}"
            n += 1
        p = dict(src)
        p["id"] = candidate
        p["label"] = body.get("label") or f"{src['label']} (Kopie)"
        p["builtin"] = False
        st["voice_profiles"].append(p)
        save_state(st)
        return self._send(200, {"ok": True, "profile": p})

    def activate_profile(self, pid: str):
        st = load_state()
        p = find_profile(st, pid)
        if p is None:
            return self._send(404, {"error": "profile_not_found", "id": pid})
        # V06B-HF01: voice identity and operating mode are separate. Selecting a
        # normal voice profile keeps the current operating mode; only explicit
        # GAMING/ECO resource presets also switch the mode.
        profile_mode = p.get("runtime_profile") or "balanced"
        current_mode = st.get("active_mode") or profile_mode
        resource_preset = profile_mode in ("gaming", "eco")
        target_mode = profile_mode if resource_preset else current_mode
        applied = apply_profile_to_engine(p, mode_override=target_mode)
        if not applied.get("ok"):
            return self._send(502, {"ok": False, "error": "engine_switch_failed", "activeProfileId": st.get("active_profile_id"),
                                    "requestedProfileId": pid, "applied": applied})
        st["active_profile_id"] = pid
        if resource_preset:
            st["active_mode"] = target_mode
        save_state(st)
        return self._send(200, {"ok": True, "activeProfileId": pid, "activeMode": st.get("active_mode"), "applied": applied,
                                "note": "Stimmprofil angewendet; Betriebsmodus bleibt unabhaengig. Ressourcenmodi koennen die Stimme unvermeidbar ersetzen und stellen das Profil beim Rueckwechsel wieder her."})

    def preview_profile(self, pid: str, body: dict):
        st = load_state()
        p = find_profile(st, pid)
        if p is None:
            return self._send(404, {"error": "profile_not_found", "id": pid})
        text = str(body.get("text") or "Hallo Robin, das ist eine Stimmprobe fuer dieses Profil.")[:400]
        # Single audio.cpp owner: previews run through the engine's runtime only.
        status, res = engine_request("POST", "/v1/voice/preview", {
            "text": text,
            "voiceProfile": p.get("engine_voice_profile") or "auto",
            "performanceProfile": p.get("runtime_profile") or "balanced",
        }, timeout=120.0)
        if status >= 400 or not res.get("pcm16Hex"):
            return self._send(status if status >= 400 else 502, {"error": "preview_failed", "engineResponse": res, "profileId": pid})
        wav = pcm16_hex_to_wav_b64(res["pcm16Hex"], int(res.get("sampleRate", 24000)))
        return self._send(200, {"ok": True, "profileId": pid, "previewEngine": "engine/" + (res.get("provider", {}).get("provider", "tts") if isinstance(res.get("provider"), dict) else "tts"),
                                "sampleRate": res.get("sampleRate"), "durationMs": res.get("durationMs"),
                                "latencyMs": res.get("latencyMs"), "provider": res.get("provider"), "wavBase64": wav})

    def set_mode(self, body: dict):
        mode = str(body.get("mode") or "").lower()
        if mode not in ("quality", "balanced", "gaming", "eco"):
            return self._send(400, {"error": "invalid_mode"})
        # V06B-HF01: changing the operating mode never overwrites the selected
        # voice profile; the engine resolves the effective voice for this mode.
        payload = {"performance_profile": mode}
        if body.get("voice_profile"):
            payload["voice_profile"] = body["voice_profile"]
        status, res = engine_request("POST", "/v1/voice/settings", payload, timeout=30.0)
        if status >= 400:
            st = load_state()
            return self._send(502, {"ok": False, "mode": mode, "activeMode": st.get("active_mode"), "engine": res})
        want_mode = mode
        verified = False
        perf = {}
        deadline = time.time() + 8.0
        while time.time() < deadline:
            code, eng_st = engine_request("GET", "/v1/voice/status", timeout=5.0)
            perf = (eng_st.get("performance") or {}) if code < 400 else {}
            if perf.get("profile") == want_mode:
                verified = True
                break
            if not perf:
                # Mock/legacy engines expose no performance block; confirm the
                # mode via persisted settings without masking real mismatches.
                sc, sres = engine_request("GET", "/v1/voice/settings", timeout=5.0)
                sset = (sres.get("settings") or {}) if sc < 400 else {}
                if sset.get("performance_profile") == want_mode:
                    verified = True
                    perf = {"profile": want_mode, "verifiedVia": "settings-fallback"}
                    break
            time.sleep(0.1)
        if not verified:
            return self._send(502, {"ok": False, "error": "mode_not_applied", "mode": mode, "engine": res, "performance": perf})
        st = load_state()
        st["active_mode"] = mode
        save_state(st)
        return self._send(200, {"ok": True, "mode": mode, "activeProfileId": st.get("active_profile_id"), "performance": perf, "engine": res,
                                "note": "Betriebsmodus geaendert; gewaehltes Stimmprofil bleibt gespeichert."})

    def control(self, body: dict):
        action = str(body.get("action") or "").lower()
        payload = body.get("payload") or {}
        st = load_state()
        if action == "wake":
            enabled = bool(body.get("enabled", not st.get("wake_enabled", True)))
            st["wake_enabled"] = enabled
            save_state(st)
            status, res = engine_request("POST", "/v1/voice/wake", {"enabled": enabled}, timeout=10.0)
            return self._send(200 if status < 400 else 502, {"ok": status < 400, "action": action, "enabled": enabled, "engine": res})
        if action == "hands_free":
            enabled = bool(body.get("enabled", not st.get("hands_free", True)))
            status, res = engine_request("POST", "/v1/voice/listen", {"enabled": enabled}, timeout=10.0)
            if status < 400:
                st["hands_free"] = enabled
                save_state(st)
            return self._send(200 if status < 400 else 502, {"ok": status < 400, "action": action, "enabled": enabled, "engine": res})
        if action == "ptt":
            status, res = engine_request("POST", "/v1/voice/ptt", {"pressed": bool(body.get("pressed", False))}, timeout=10.0)
            return self._send(200 if status < 400 else 502, {"ok": status < 400, "engine": res})
        if action in ("interrupt", "stop"):
            status, res = engine_request("POST", "/v1/voice/interrupt", {}, timeout=10.0)
            return self._send(200 if status < 400 else 502, {"ok": status < 400, "engine": res})
        if action == "mute":
            muted = bool(body.get("muted", True))
            status, res = engine_request("POST", "/v1/voice/mute", {"muted": muted}, timeout=10.0)
            return self._send(200 if status < 400 else 502, {"ok": status < 400, "muted": muted, "engine": res})
        if action == "ask":
            text = str(body.get("text") or "").strip()
            if not text:
                return self._send(400, {"error": "empty_text"})
            status, res = engine_request("POST", "/v1/voice/ask", {"text": text}, timeout=15.0)
            return self._send(200 if status < 400 else 502, {"ok": status < 400, "engine": res})
        if action == "devices":
            patch = {}
            if "input_device" in body:
                patch["input_device"] = body["input_device"]
            if "output_device" in body:
                patch["output_device"] = body["output_device"]
            status, res = engine_request("POST", "/v1/voice/settings", patch, timeout=20.0)
            return self._send(200 if status < 400 else 502, {"ok": status < 400, "engine": res})
        if action == "settings":
            status, res = engine_request("POST", "/v1/voice/settings", payload, timeout=30.0)
            return self._send(200 if status < 400 else 502, {"ok": status < 400, "engine": res})
        return self._send(400, {"error": "unknown_action", "action": action})

    def design_preview(self, body: dict):
        text = str(body.get("text") or "Hallo, das ist eine entworfene Teststimme.")[:400]
        instruct = str(body.get("description") or body.get("instruct") or "freundliche, warme erwachsene Stimme, ruhig und klar").strip()[:240]
        save = bool(body.get("save", False))
        # Single audio.cpp owner: design/cloning experiments through the HF02 lab
        # controller are NOT started in parallel to the live engine sidecar (port
        # 8801 would collide). The manager preview uses the engine Qwen path and
        # reports that limitation honestly; native Omni/Chatterbox synthesis stays
        # available via the separate V06A-HF02 lab when the engine sidecar is idle.
        status, res = engine_request("POST", "/v1/voice/preview", {
            "text": text, "voiceProfile": "qwen17_jarvis", "performanceProfile": "quality"}, timeout=120.0)
        if status >= 400 or not res.get("pcm16Hex"):
            return self._send(502, {"error": "design_preview_failed", "engineResponse": res})
        wav = pcm16_hex_to_wav_b64(res["pcm16Hex"], int(res.get("sampleRate", 24000)))
        saved_path = None
        if save:
            try:
                DESIGN_DIR.mkdir(parents=True, exist_ok=True)
                saved_path = DESIGN_DIR / f"preview_{time.strftime('%Y%m%d_%H%M%S')}.wav"
                saved_path.write_bytes(base64.b64decode(wav))
            except Exception as e:
                return self._send(500, {"error": "save_failed", "message": str(e)})
        return self._send(200, {"ok": True, "engine": "Qwen3-TTS 1.7B via gemeinsamer Engine-Preview (Fallback)",
                                "instruct": instruct, "savedReferenceDir": str(DESIGN_DIR) if save else None,
                                "savedReferencePath": str(saved_path) if saved_path else None,
                                "wavBase64": wav, "sampleRate": res.get("sampleRate"),
                                "durationMs": res.get("durationMs"), "latencyMs": res.get("latencyMs"),
                                "note": "V06B-Manager startet keinen zweiten HF02-Controller (Port-/VRAM-Konflikt). Native OmniVoice-/Chatterbox-/Design-Synthese bleibt im getrennten V06A-HF02-Labor; entworfenes Audio ist eine Referenzkandidat, Nutzungsrechte/Qualitaet/Konsistenz vor Uebernahme pruefen."})


def main():
    global _ENGINE_URL, _TOKEN
    ap = argparse.ArgumentParser()
    ap.add_argument("--port", type=int, default=int(os.environ.get("FERRUM_V06B_MANAGER_PORT", "8791")))
    ap.add_argument("--bind", default="127.0.0.1")
    ap.add_argument("--engine-url", default=os.environ.get("FERRUM_V06B_ENGINE_URL", "http://127.0.0.1:8788"))
    ap.add_argument("--root", default=str(ROOT))
    args = ap.parse_args()
    if args.bind not in LOOPBACK_HOSTS:
        ap.error("--bind muss eine Loopback-Adresse sein (127.0.0.1, localhost oder ::1)")
    _ENGINE_URL = args.engine_url
    _TOKEN = os.environ.get("FERRUM_VOICE_TOKEN", "").strip()
    if not _TOKEN:
        tf = RUNTIME / "gateway-token"
        if tf.is_file():
            _TOKEN = tf.read_text(encoding="ascii").strip()
    STATE_DIR.mkdir(parents=True, exist_ok=True)
    if not STATE_FILE.is_file():
        save_state(default_state())
    srv = ThreadingHTTPServer((args.bind, args.port), Handler)
    print(f"[v06b-manager] listening on http://{args.bind}:{args.port} -> engine {_ENGINE_URL}", flush=True)
    stop = threading.Event()
    threading.Thread(target=CONVERSATION.follow, args=(_ENGINE_URL, _TOKEN, stop), daemon=True).start()
    try:
        srv.serve_forever()
    except KeyboardInterrupt:
        pass
    finally:
        stop.set()
        srv.server_close()


if __name__ == "__main__":
    main()
