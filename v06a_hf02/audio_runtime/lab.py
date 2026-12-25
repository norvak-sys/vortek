"""Isolated loopback Unified Audio Lab (HTTP + minimal Web UI)."""

from __future__ import annotations

import base64
import json
import mimetypes
import threading
import time
import urllib.parse
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from typing import Any

from .contracts import AudioFormat, ValidationError, new_id
from .controller import UnifiedAudioController, write_wav
from .model_catalog import runtime_root, default_models_root
from .voice_profiles import local_reference_dir

MAX_BODY = 2 * 1024 * 1024
UI_PATH = Path(__file__).with_name("ui.html")


class LabState:
    def __init__(self, controller: UnifiedAudioController):
        self.controller = controller
        self.lock = threading.Lock()
        self.last_bargein: dict[str, Any] | None = None
        self.last_stt: dict[str, Any] | None = None
        self.started_at = time.time()

    def allowed_audio_path(self, raw: str) -> Path:
        p = Path(raw).resolve()
        roots = [
            runtime_root().resolve(),
            local_reference_dir().resolve(),
            (Path(__file__).resolve().parents[2] / "ergebnisse").resolve(),
        ]
        if p.suffix.lower() != ".wav":
            raise ValidationError("only .wav paths are accepted")
        if not any(p.is_relative_to(r) for r in roots):
            raise ValidationError("audio path is outside the allowed local runtime roots")
        if not p.is_file():
            raise ValidationError(f"audio file not found: {p}")
        return p


def make_handler(state: LabState):
    controller = state.controller

    class Handler(BaseHTTPRequestHandler):
        server_version = "FerrumUnifiedAudioLab/1.0"

        def log_message(self, fmt: str, *args: Any) -> None:  # noqa: A003
            return

        def _send_json(self, obj: Any, status: int = 200) -> None:
            raw = json.dumps(obj, ensure_ascii=False).encode("utf-8")
            self.send_response(status)
            self.send_header("Content-Type", "application/json; charset=utf-8")
            self.send_header("Content-Length", str(len(raw)))
            self.send_header("Cache-Control", "no-store")
            self.end_headers()
            self.wfile.write(raw)

        def _read_json(self) -> dict[str, Any]:
            n = int(self.headers.get("Content-Length") or 0)
            if n > MAX_BODY:
                raise ValidationError("request body too large")
            raw = self.rfile.read(n) if n else b"{}"
            try:
                data = json.loads(raw.decode("utf-8"))
            except Exception as e:  # noqa: BLE001
                raise ValidationError(f"invalid JSON: {e}") from e
            if not isinstance(data, dict):
                raise ValidationError("JSON body must be an object")
            return data

        def _state_payload(self) -> dict[str, Any]:
            st = controller.status()
            st["lab"] = {
                "started_at": state.started_at,
                "uptime_s": round(time.time() - state.started_at, 1),
                "last_bargein": state.last_bargein,
                "last_stt": state.last_stt,
                "models_catalog": [
                    {
                        "model_id": m.model_id,
                        "family": m.family,
                        "task": m.task,
                        "mode": m.mode,
                        "quantization": m.quantization,
                        "backend_support": m.backend_support,
                        "streaming_kind": m.streaming_kind,
                        "license": m.license,
                        "commercial_use": m.commercial_use,
                        "estimate_vram_mb": m.estimate_vram_mb,
                        "file_exists": Path(m.path).exists(),
                    }
                    for m in controller.catalog.values()
                ],
            }
            return st

        def do_GET(self) -> None:  # noqa: N802
            try:
                parsed = urllib.parse.urlparse(self.path)
                if parsed.path in ("/", "/index.html", "/ui"):
                    raw = UI_PATH.read_bytes()
                    self.send_response(200)
                    self.send_header("Content-Type", "text/html; charset=utf-8")
                    self.send_header("Content-Length", str(len(raw)))
                    self.end_headers()
                    self.wfile.write(raw)
                    return
                if parsed.path == "/api/state":
                    self._send_json(self._state_payload())
                    return
                if parsed.path == "/health":
                    self._send_json({"status": "ok", "service": "ferrum-unified-audio-lab"})
                    return
                if parsed.path == "/api/export":
                    self._send_json({
                        "exported_at": time.time(),
                        "state": self._state_payload(),
                        "recent_metrics": controller.metrics,
                    })
                    return
                self._send_json({"error": "not found"}, 404)
            except Exception as e:  # noqa: BLE001
                self._send_json({"error": getattr(e, "message", str(e))}, getattr(e, "http_status", 500))

        def do_POST(self) -> None:  # noqa: N802
            try:
                path = urllib.parse.urlparse(self.path).path
                body = self._read_json()
                if path == "/api/tts":
                    self._handle_tts(body)
                    return
                if path == "/api/cancel":
                    uid = str(body.get("utterance_id") or "")
                    if uid:
                        res = controller.cancel_utterance(uid)
                    else:
                        res = {"cancelled": controller.cancel_all()}
                    self._send_json(res)
                    return
                if path == "/api/profile":
                    res = controller.switch_profile(str(body.get("profile") or ""))
                    self._send_json(res)
                    return
                if path == "/api/unload":
                    self._send_json(controller.unload_all())
                    return
                if path == "/api/bargein":
                    self._handle_bargein(body)
                    return
                if path == "/api/stt":
                    wav = state.allowed_audio_path(str(body.get("path") or ""))
                    res = controller.transcribe(wav, model_id=str(body.get("model_id") or "parakeet"))
                    state.last_stt = res
                    self._send_json(res)
                    return
                if path == "/api/vad":
                    wav = state.allowed_audio_path(str(body.get("path") or ""))
                    res = controller.detect_speech(wav)
                    state.last_stt = res
                    self._send_json(res)
                    return
                self._send_json({"error": "not found"}, 404)
            except ValidationError as e:
                self._send_json(e.to_dict(), 400)
            except Exception as e:  # noqa: BLE001
                self._send_json({"code": getattr(e, "code", "error"), "message": getattr(e, "message", str(e))}, 500)

        def _handle_tts(self, body: dict[str, Any]) -> None:
            profile_id = str(body.get("profile_id") or "jarvis-qwen17-base")
            text = str(body.get("input") or "").strip()
            if not text:
                raise ValidationError("input is required")
            stream = bool(body.get("stream", True))
            handle, meta = controller.synthesize_stream(profile_id, text)
            uid = meta["utterance_id"]
            if not stream:
                pcm = bytearray()
                fmt = AudioFormat(sample_rate=controller.catalog[meta["model_id"]].sample_rate)
                events = []
                first_audio_ms = None
                error = None
                try:
                    for ev in handle.events():
                        events.append(ev.to_public_dict())
                        if ev.type == "delta":
                            if first_audio_ms is None:
                                first_audio_ms = ev.timestamp_ms
                            pcm.extend(ev.pcm)
                            fmt = ev.audio_format
                        elif ev.type == "error":
                            error = ev.error
                finally:
                    controller.coordinator.note_request_end(meta["model_id"])
                    with controller._active_lock:  # noqa: SLF001
                        controller.active.pop(uid, None)
                wav_path = runtime_root() / "lab_outputs" / f"{uid}.wav"
                if pcm:
                    write_wav(wav_path, bytes(pcm), fmt.sample_rate, fmt.channels)
                self._send_json({
                    "ok": error is None and bool(pcm),
                    "meta": meta,
                    "error": error,
                    "first_audio_ms": first_audio_ms,
                    "audio_duration_ms": fmt.pcm_bytes_to_ms(len(pcm)),
                    "wav_path": str(wav_path) if pcm else None,
                    "wav_b64": base64.b64encode(wav_path.read_bytes()).decode("ascii") if pcm else None,
                    "events": events,
                })
                return
            # SSE response with unified contract events.
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream; charset=utf-8")
            self.send_header("Cache-Control", "no-cache")
            self.send_header("Connection", "close")
            self.end_headers()
            self.wfile.write(f"data: {json.dumps({'type': 'meta', **meta})}\n\n".encode("utf-8"))
            self.wfile.flush()
            try:
                for ev in handle.events():
                    self.wfile.write(f"data: {json.dumps(ev.to_public_dict())}\n\n".encode("utf-8"))
                    self.wfile.flush()
                    if ev.is_final:
                        break
                self.wfile.write(b"data: [DONE]\n\n")
                self.wfile.flush()
            except (BrokenPipeError, ConnectionResetError):
                controller.cancel_utterance(uid)
            finally:
                controller.coordinator.note_request_end(meta["model_id"])
                with controller._active_lock:  # noqa: SLF001
                    controller.active.pop(uid, None)

        def _handle_bargein(self, body: dict[str, Any]) -> None:
            profile_id = str(body.get("profile_id") or "jarvis-qwen17-base")
            text = str(body.get("input") or "Guten Morgen, Robin. Alle Systeme sind online. Die RTX 3080 liegt bei 54 Grad Celsius. Das Backup wurde erfolgreich abgeschlossen und alle Updates sind installiert.")
            delay_ms = float(body.get("delay_ms") or 400)
            handle, meta = controller.synthesize_stream(profile_id, text)
            uid = meta["utterance_id"]
            t0 = time.perf_counter()
            timer = threading.Timer(delay_ms / 1000.0, lambda: controller.cancel_utterance(uid))
            timer.start()
            deltas = 0
            first_audio = None
            last_delta = None
            final = None
            cancel_meta = None
            try:
                for ev in handle.events():
                    if ev.type == "delta":
                        deltas += 1
                        if first_audio is None:
                            first_audio = ev.timestamp_ms
                        last_delta = ev.timestamp_ms
                    elif ev.is_final:
                        final = ev.type
                        cancel_meta = ev.meta
                        break
            finally:
                timer.cancel()
                controller.coordinator.note_request_end(meta["model_id"])
                with controller._active_lock:  # noqa: SLF001
                    controller.active.pop(uid, None)
            res = {
                "ok": True,
                "utterance_id": uid,
                "requested_delay_ms": delay_ms,
                "deltas_before_stop": deltas,
                "first_audio_ms": first_audio,
                "last_delta_ms": last_delta,
                "final": final,
                "cancel_meta": cancel_meta,
                "total_wall_ms": round((time.perf_counter() - t0) * 1000.0, 2),
            }
            state.last_bargein = res
            self._send_json(res)

    return Handler


def serve(profile: str = "balanced", port: int = 8790, threads: int = 8) -> None:
    controller = UnifiedAudioController(profile=profile, threads=threads)
    state = LabState(controller)
    httpd = ThreadingHTTPServer(("127.0.0.1", port), make_handler(state))
    httpd.daemon_threads = True
    print(f"Unified Audio Lab: http://127.0.0.1:{port} (profile={profile}, models={default_models_root()})", flush=True)
    try:
        httpd.serve_forever()
    except KeyboardInterrupt:
        pass
    finally:
        httpd.server_close()
        controller.shutdown()
