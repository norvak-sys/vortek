"""audio.cpp server worker: lifecycle, HTTP/SSE client and cancellation."""

from __future__ import annotations

import base64
import json
import os
import queue
import socket
import subprocess
import threading
import time
import urllib.error
import urllib.parse
import urllib.request
from pathlib import Path
from typing import Any, Iterator, Optional

from .contracts import (
    AudioFormat,
    ModelDescriptor,
    StreamEvent,
    WorkerError,
    CancelledError,
    now_ms,
)
from .model_catalog import default_bin_root, runtime_root


BIN_DIRS = {
    "cuda": "audio-v0.9.8-bin-windows-x64-cuda12.4",
    "vulkan": "audio-v0.9.8-bin-windows-x64-vulkan",
    "cpu": "audio-v0.9.8-bin-windows-x64-cpu",
}


def binary_dir(backend: str) -> Path:
    key = backend.lower()
    if key not in BIN_DIRS:
        raise WorkerError(f"unsupported backend: {backend}")
    # Workaround for the v0.9.8 CPU-only Windows release: on the target
    # i9-12900KF it exits with code 132 during inference (observed on Silero
    # VAD). The CUDA release contains the same CPU backend and works with
    # --backend cpu. Set FERRUM_V06A_HF02_USE_RELEASE_CPU_BINARY=1 to use the
    # CPU-only package explicitly.
    if key == "cpu" and os.environ.get("FERRUM_V06A_HF02_USE_RELEASE_CPU_BINARY") != "1":
        cuda_dir = default_bin_root() / BIN_DIRS["cuda"]
        if (cuda_dir / ("audiocpp_server.exe" if os.name == "nt" else "audiocpp_server")).is_file():
            return cuda_dir
    return default_bin_root() / BIN_DIRS[key]


def binary_path(backend: str, executable: str) -> Path:
    d = binary_dir(backend)
    name = executable + (".exe" if os.name == "nt" else "")
    path = d / name
    if not path.is_file():
        raise WorkerError(f"audio.cpp binary not found: {path}")
    return path


def model_language(family: str, language: str) -> str:
    lang = (language or "").strip()
    if family == "qwen3_tts":
        return {"de": "German", "en": "English", "fr": "French", "es": "Spanish", "it": "Italian"}.get(lang.lower(), lang or "German")
    if family == "chatterbox":
        return {"de": "de", "en": "en"}.get(lang.lower(), lang or "de")
    if family == "omnivoice":
        return lang or "de"
    return lang


def _http_json(method: str, url: str, body: dict[str, Any] | None = None, timeout: float = 30.0) -> Any:
    data = json.dumps(body).encode("utf-8") if body is not None else None
    req = urllib.request.Request(url, data=data, method=method)
    if data is not None:
        req.add_header("Content-Type", "application/json")
    try:
        with urllib.request.urlopen(req, timeout=timeout) as r:
            raw = r.read()
            return json.loads(raw.decode("utf-8")) if raw else {}
    except urllib.error.HTTPError as e:
        detail = e.read().decode("utf-8", "replace")[:1000]
        raise WorkerError(f"HTTP {e.code} from {url}: {detail}", details={"status": e.code, "url": url}) from e
    except Exception as e:  # noqa: BLE001
        raise WorkerError(f"HTTP request failed for {url}: {e}", details={"url": url}) from e


class AudioCppServer:
    """One isolated audio.cpp server process with a fixed backend."""

    def __init__(
        self,
        backend: str,
        port: int,
        models: list[ModelDescriptor],
        *,
        work_dir: Path | None = None,
        threads: int = 8,
        max_loaded_models: int = 1,
        idle_unload_ms: int = 60000,
        lazy_load: bool = True,
        log_requests: bool = False,
    ):
        self.backend = backend
        self.port = port
        self.models = list(models)
        self.work_dir = work_dir or (runtime_root() / "run")
        self.threads = threads
        self.max_loaded_models = max_loaded_models
        self.idle_unload_ms = idle_unload_ms
        self.lazy_load = lazy_load
        self.log_requests = log_requests
        self.proc: subprocess.Popen[bytes] | None = None
        self.config_path = self.work_dir / f"server_{backend}_{port}.json"
        self.log_path = self.work_dir / f"server_{backend}_{port}.log"
        self.started_at: float | None = None
        self.last_start_ms: float | None = None
        self._lock = threading.Lock()
        self.restarts = 0
        self.last_error: str | None = None
        self.base_url = f"http://127.0.0.1:{port}"

    def config_dict(self) -> dict[str, Any]:
        entries = []
        for m in self.models:
            entry: dict[str, Any] = {
                "id": m.model_id,
                "family": m.family,
                "path": m.path,
                "task": m.task,
                "mode": m.mode,
            }
            if m.session_options:
                entry["session_options"] = dict(m.session_options)
            if m.request_defaults:
                entry["default_request_options"] = dict(m.request_defaults)
            if m.default_voice_preset:
                entry["default_voice_preset"] = dict(m.default_voice_preset)
            entries.append(entry)
        return {
            "host": "127.0.0.1",
            "port": self.port,
            "backend": self.backend,
            "device": 0,
            "threads": self.threads,
            "lazy_load": self.lazy_load,
            "max_loaded_models": self.max_loaded_models,
            "idle_unload_ms": self.idle_unload_ms,
            "log_request_body": False,
            "models": entries,
        }

    def is_running(self) -> bool:
        return self.proc is not None and self.proc.poll() is None

    def start(self, timeout_s: float = 120.0) -> float:
        with self._lock:
            if self.is_running():
                return 0.0
            self.work_dir.mkdir(parents=True, exist_ok=True)
            self.config_path.write_text(json.dumps(self.config_dict(), indent=2), encoding="utf-8")
            exe = binary_path(self.backend, "audiocpp_server")
            d = binary_dir(self.backend)
            args = [
                str(exe),
                "--config", str(self.config_path),
                "--no-ui",
                "--log",
                "--log-file", str(self.log_path),
            ]
            env = os.environ.copy()
            env["PATH"] = str(d) + os.pathsep + env.get("PATH", "")
            creationflags = 0
            if os.name == "nt":
                creationflags = getattr(subprocess, "CREATE_NO_WINDOW", 0)
            t0 = time.perf_counter()
            self.proc = subprocess.Popen(
                args,
                cwd=str(d),
                env=env,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
                creationflags=creationflags,
            )
            self.started_at = time.time()
            deadline = time.time() + timeout_s
            while time.time() < deadline:
                if self.proc.poll() is not None:
                    raise WorkerError(
                        f"audio.cpp server exited during startup (code {self.proc.returncode}); see {self.log_path}",
                        details={"log": str(self.log_path)},
                    )
                try:
                    h = self.health(timeout=1.5)
                    if h.get("status") == "ok":
                        self.last_start_ms = (time.perf_counter() - t0) * 1000.0
                        return self.last_start_ms
                except Exception:  # noqa: BLE001
                    time.sleep(0.15)
            self.stop()
            raise WorkerError(f"audio.cpp server did not become healthy in {timeout_s}s")

    def stop(self, grace_s: float = 3.0) -> None:
        with self._lock:
            proc = self.proc
            self.proc = None
            if proc is None:
                return
            try:
                if proc.poll() is None:
                    try:
                        urllib.request.urlopen(
                            urllib.request.Request(self.base_url + "/v1/tasks/unload_all_models", method="POST", data=b"{}"),
                            timeout=1.0,
                        ).read()
                    except Exception:  # noqa: BLE001
                        pass
                    proc.terminate()
                    try:
                        proc.wait(timeout=grace_s)
                    except subprocess.TimeoutExpired:
                        proc.kill()
                        try:
                            proc.wait(timeout=2.0)
                        except subprocess.TimeoutExpired:
                            pass
            finally:
                self.last_error = None

    def restart(self, timeout_s: float = 120.0) -> float:
        self.stop()
        self.restarts += 1
        return self.start(timeout_s=timeout_s)

    def health(self, timeout: float = 3.0) -> dict[str, Any]:
        return _http_json("GET", self.base_url + "/health", timeout=timeout)

    def list_models(self) -> Any:
        return _http_json("GET", self.base_url + "/v1/models", timeout=10.0)

    def unload_all(self) -> dict[str, Any]:
        try:
            return _http_json("POST", self.base_url + "/v1/tasks/unload_all_models", {}, timeout=15.0)
        except WorkerError:
            return {}

    def unload_models(self, model_ids: list[str]) -> dict[str, Any]:
        try:
            return _http_json("POST", self.base_url + "/v1/tasks/unload_models", {"model_ids": model_ids}, timeout=15.0)
        except WorkerError:
            return {}

    def synthesize_offline(
        self,
        model_id: str,
        text: str,
        *,
        voice_ref: str | None = None,
        reference_text: str = "",
        language: str = "de",
        options: dict[str, Any] | None = None,
        voice: str | None = None,
        instruct: str | None = None,
        timeout: float = 240.0,
    ) -> dict[str, Any]:
        model = next((m for m in self.models if m.model_id == model_id), None)
        body: dict[str, Any] = {"model": model_id, "input": text}
        if voice_ref:
            body["voice_ref"] = {"type": "path", "path": voice_ref}
        if reference_text:
            body["reference_text"] = reference_text
        if voice:
            body["voice"] = voice
        if instruct:
            body["instruct"] = instruct
        if model:
            body["language"] = model_language(model.family, language)
            opts = dict(model.request_defaults)
            if options:
                opts.update(options)
            if opts:
                body["options"] = opts
        data = json.dumps(body).encode("utf-8")
        req = urllib.request.Request(self.base_url + "/v1/audio/speech", data=data, method="POST")
        req.add_header("Content-Type", "application/json")
        t0 = time.perf_counter()
        try:
            with urllib.request.urlopen(req, timeout=timeout) as r:
                wav = r.read()
                headers = {k.lower(): v for k, v in r.headers.items()}
                status = r.status
        except urllib.error.HTTPError as e:
            detail = e.read().decode("utf-8", "replace")[:1500]
            raise WorkerError(
                f"offline TTS failed ({e.code}): {detail}",
                details={"status": e.code, "model": model_id},
            ) from e
        except Exception as e:  # noqa: BLE001
            raise WorkerError(f"offline TTS request failed: {e}", details={"model": model_id}) from e
        return {
            "wav": wav,
            "total_ms": round((time.perf_counter() - t0) * 1000.0, 2),
            "headers": headers,
            "status": status,
        }

    def transcribe(
        self,
        model_id: str,
        wav_path: Path | str,
        *,
        language: str = "de",
        timeout: float = 240.0,
    ) -> dict[str, Any]:
        """Transcribe a WAV file using multipart upload to /v1/audio/transcriptions."""
        wav = Path(wav_path)
        if not wav.is_file():
            raise WorkerError(f"audio file not found: {wav}")
        boundary = "----ferrum" + os.urandom(8).hex()
        parts: list[bytes] = []

        def field(name: str, value: str) -> None:
            parts.append(
                f"--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n".encode("utf-8")
            )

        field("model", model_id)
        field("language", model_language(next((m.family for m in self.models if m.model_id == model_id), ""), language))
        field("response_format", "json")
        parts.append(
            f"--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{wav.name}\"\r\nContent-Type: audio/wav\r\n\r\n".encode("utf-8")
            + wav.read_bytes()
            + b"\r\n"
        )
        parts.append(f"--{boundary}--\r\n".encode("utf-8"))
        body = b"".join(parts)
        req = urllib.request.Request(self.base_url + "/v1/audio/transcriptions", data=body, method="POST")
        req.add_header("Content-Type", f"multipart/form-data; boundary={boundary}")
        t0 = time.perf_counter()
        try:
            with urllib.request.urlopen(req, timeout=timeout) as r:
                raw = r.read().decode("utf-8", "replace")
        except urllib.error.HTTPError as e:
            detail = e.read().decode("utf-8", "replace")[:1500]
            raise WorkerError(f"STT failed ({e.code}): {detail}", details={"status": e.code, "model": model_id}) from e
        except Exception as e:  # noqa: BLE001
            raise WorkerError(f"STT request failed: {e}", details={"model": model_id}) from e
        try:
            data = json.loads(raw)
        except json.JSONDecodeError:
            data = {"text": raw}
        return {
            "text": (data.get("text") or "").strip(),
            "raw": data,
            "total_ms": round((time.perf_counter() - t0) * 1000.0, 2),
        }


class _ChunkedHttpReader:
    """Decoded-byte reader for an HTTP/1.1 chunked response over a socket."""

    def __init__(self, sock: socket.socket, timeout: float = 0.25):
        self.sock = sock
        self.sock.settimeout(timeout)
        self._buf = bytearray()
        self._decoded = bytearray()
        self._eof = False
        self._chunk_remaining = 0
        self._need_chunk_crlf = False

    def _recv_more(self) -> bool:
        try:
            d = self.sock.recv(65536)
        except socket.timeout:
            return True
        except OSError:
            self._eof = True
            return False
        if not d:
            self._eof = True
            return False
        self._buf.extend(d)
        return True

    def _decode_chunked(self) -> None:
        while True:
            if self._chunk_remaining == 0:
                if self._need_chunk_crlf:
                    if len(self._buf) < 2:
                        return
                    del self._buf[:2]
                    self._need_chunk_crlf = False
                nl = self._buf.find(b"\r\n")
                if nl < 0:
                    return
                size_line = bytes(self._buf[:nl]).split(b";", 1)[0].strip()
                del self._buf[: nl + 2]
                try:
                    size = int(size_line, 16)
                except ValueError:
                    self._eof = True
                    return
                if size == 0:
                    self._eof = True
                    return
                self._chunk_remaining = size
            take = min(self._chunk_remaining, len(self._buf))
            if take == 0:
                return
            self._decoded.extend(self._buf[:take])
            del self._buf[:take]
            self._chunk_remaining -= take
            if self._chunk_remaining == 0:
                self._need_chunk_crlf = True

    def read_raw_line(self, cancel_event: threading.Event | None = None) -> bytes | None:
        """Read an unchunked HTTP status/header line (before chunk decoding)."""
        while True:
            nl = self._buf.find(b"\n")
            if nl >= 0:
                line = bytes(self._buf[: nl + 1])
                del self._buf[: nl + 1]
                return line
            if cancel_event is not None and cancel_event.is_set():
                return None
            if not self._recv_more():
                if self._buf:
                    line = bytes(self._buf)
                    self._buf.clear()
                    return line
                return None

    def read_line(self, cancel_event: threading.Event | None = None) -> bytes | None:
        while True:
            self._decode_chunked()
            nl = self._decoded.find(b"\n")
            if nl >= 0:
                line = bytes(self._decoded[: nl + 1])
                del self._decoded[: nl + 1]
                return line
            if self._eof:
                if self._decoded:
                    line = bytes(self._decoded)
                    self._decoded.clear()
                    return line
                return None
            if cancel_event is not None and cancel_event.is_set():
                return None
            if not self._recv_more():
                if self._decoded:
                    line = bytes(self._decoded)
                    self._decoded.clear()
                    return line
                return None


class UtteranceStream:
    """Handle for one streaming utterance with bounded queue and cancellation."""

    def __init__(
        self,
        server: AudioCppServer,
        model: ModelDescriptor,
        session_id: str,
        utterance_id: str,
        text: str,
        *,
        voice_ref: str | None,
        reference_text: str,
        language: str,
        options: dict[str, Any] | None = None,
        voice: str | None = None,
        instruct: str | None = None,
        queue_size: int = 64,
        sample_rate: int = 24000,
    ):
        self.server = server
        self.model = model
        self.session_id = session_id
        self.utterance_id = utterance_id
        self.text = text
        self.voice_ref = voice_ref
        self.reference_text = reference_text
        self.language = language
        self.options = options or {}
        self.voice = voice
        self.instruct = instruct
        self.audio_format = AudioFormat(sample_rate=sample_rate, channels=1)
        self._q: queue.Queue[StreamEvent] = queue.Queue(maxsize=queue_size)
        self._cancel = threading.Event()
        self._socket: socket.socket | None = None
        self._sock_lock = threading.Lock()
        self._t0 = time.perf_counter()
        self._seq = 0
        self._finished = threading.Event()
        self._cancelled_by_caller = False
        self.cancel_requested_at_ms: float | None = None
        self.socket_closed_at_ms: float | None = None
        self.last_delta_at_ms: float | None = None
        self.first_delta_at_ms: float | None = None
        self._error: dict[str, Any] | None = None
        self._thread = threading.Thread(target=self._run, name=f"utterance-{utterance_id}", daemon=True)

    def start(self) -> "UtteranceStream":
        self._thread.start()
        return self

    def _emit(self, ev: StreamEvent) -> None:
        while not self._cancel.is_set():
            try:
                self._q.put(ev, timeout=0.2)
                return
            except queue.Full:
                continue

    def _emit_force(self, ev: StreamEvent) -> None:
        while True:
            try:
                self._q.put(ev, timeout=0.2)
                return
            except queue.Full:
                # Drain one item only if cancelled/finished to avoid deadlock.
                if self._cancel.is_set():
                    try:
                        self._q.get_nowait()
                    except queue.Empty:
                        pass
                continue

    def _build_request(self) -> bytes:
        body: dict[str, Any] = {
            "model": self.model.model_id,
            "input": self.text,
            "response_format": "pcm",
            "stream_format": "sse",
        }
        if self.voice_ref:
            body["voice_ref"] = {"type": "path", "path": self.voice_ref}
        if self.reference_text:
            body["reference_text"] = self.reference_text
        if self.voice:
            body["voice"] = self.voice
        if self.instruct:
            body["instruct"] = self.instruct
        body["language"] = model_language(self.model.family, self.language)
        opts = dict(self.model.request_defaults)
        opts.update(self.options)
        if opts:
            body["options"] = opts
        raw = json.dumps(body, ensure_ascii=False).encode("utf-8")
        req_head = (
            "POST /v1/audio/speech HTTP/1.1\r\n"
            f"Host: 127.0.0.1:{self.server.port}\r\n"
            "Content-Type: application/json\r\n"
            "Accept: text/event-stream\r\n"
            "Connection: close\r\n"
            f"Content-Length: {len(raw)}\r\n\r\n"
        ).encode("ascii")
        return req_head + raw

    def _run(self) -> None:
        sock: socket.socket | None = None
        try:
            self._emit(StreamEvent(
                type="start",
                session_id=self.session_id,
                utterance_id=self.utterance_id,
                seq=-1,
                timestamp_ms=0.0,
                audio_format=self.audio_format,
                meta={"model": self.model.model_id, "backend": self.server.backend},
            ))
            sock = socket.create_connection(("127.0.0.1", self.server.port), timeout=15.0)
            with self._sock_lock:
                self._socket = sock
            sock.settimeout(10.0)
            sock.sendall(self._build_request())
            reader = _ChunkedHttpReader(sock, timeout=0.25)
            # Read HTTP status and headers (not chunk-encoded).
            status_line = reader.read_raw_line(self._cancel)
            if not status_line:
                raise WorkerError("connection closed before HTTP response")
            try:
                status = int(status_line.split()[1])
            except Exception:  # noqa: BLE001
                status = 0
            headers: dict[str, str] = {}
            while True:
                line = reader.read_raw_line(self._cancel)
                if line is None:
                    break
                if line in (b"\r\n", b"\n"):
                    break
                k, _, v = line.decode("latin1").partition(":")
                headers[k.strip().lower()] = v.strip()
            if status != 200:
                body = reader._buf[:4096]
                raise WorkerError(
                    f"streaming TTS failed HTTP {status}: {bytes(body).decode('utf-8', 'replace')[:1200]}",
                    details={"status": status, "model": self.model.model_id},
                )
            # SSE lines.
            while not self._cancel.is_set():
                line = reader.read_line(self._cancel)
                if line is None:
                    if self._cancel.is_set():
                        break
                    if reader._eof:
                        break
                    continue
                text_line = line.decode("utf-8", "replace").rstrip("\r\n")
                if not text_line.startswith("data:"):
                    continue
                payload = text_line[5:].strip()
                if payload == "[DONE]":
                    break
                try:
                    obj = json.loads(payload)
                except json.JSONDecodeError:
                    continue
                etype = obj.get("type")
                if etype == "speech.audio.delta":
                    if self._cancel.is_set():
                        break
                    pcm = base64.b64decode(obj.get("audio") or "")
                    elapsed = now_ms(self._t0)
                    if self.first_delta_at_ms is None:
                        self.first_delta_at_ms = elapsed
                    self.last_delta_at_ms = elapsed
                    self._seq += 1
                    self._emit(StreamEvent(
                        type="delta",
                        session_id=self.session_id,
                        utterance_id=self.utterance_id,
                        seq=self._seq,
                        timestamp_ms=elapsed,
                        audio_format=self.audio_format,
                        pcm=pcm,
                        audio_ms=self.audio_format.pcm_bytes_to_ms(len(pcm)),
                        meta={"source": "audio.cpp.sse"},
                    ))
                elif etype == "speech.audio.done":
                    details = dict(obj.get("timing") or {})
                    if self._cancel.is_set():
                        break
                    self._seq += 1
                    self._emit(StreamEvent(
                        type="done",
                        session_id=self.session_id,
                        utterance_id=self.utterance_id,
                        seq=self._seq,
                        timestamp_ms=now_ms(self._t0),
                        audio_format=self.audio_format,
                        is_final=True,
                        meta={"timing": details},
                    ))
                    return
                elif etype == "error":
                    raise WorkerError("audio.cpp stream error: " + json.dumps(obj.get("error") or obj))
            # Stream ended without done; treat cancellation vs error.
            if self._cancel.is_set():
                self._finalize_cancelled()
            else:
                raise WorkerError("audio.cpp SSE stream ended without speech.audio.done")
        except Exception as e:  # noqa: BLE001
            if self._cancel.is_set():
                self._finalize_cancelled()
            else:
                msg = e.message if isinstance(e, WorkerError) else str(e)
                self._error = {"code": "worker_error", "message": msg}
                self._seq += 1
                self._emit_force(StreamEvent(
                    type="error",
                    session_id=self.session_id,
                    utterance_id=self.utterance_id,
                    seq=self._seq,
                    timestamp_ms=now_ms(self._t0),
                    audio_format=self.audio_format,
                    is_final=True,
                    error=self._error,
                ))
        finally:
            if sock is not None:
                try:
                    sock.close()
                except OSError:
                    pass
            with self._sock_lock:
                self._socket = None
            self._finished.set()

    def _finalize_cancelled(self) -> None:
        if self.cancel_requested_at_ms is None:
            self.cancel_requested_at_ms = now_ms(self._t0)
        self._seq += 1
        self._emit_force(StreamEvent(
            type="cancelled",
            session_id=self.session_id,
            utterance_id=self.utterance_id,
            seq=self._seq,
            timestamp_ms=now_ms(self._t0),
            audio_format=self.audio_format,
            is_final=True,
            meta={
                "cancel_requested_at_ms": self.cancel_requested_at_ms,
                "socket_closed_at_ms": self.socket_closed_at_ms,
                "last_delta_at_ms": self.last_delta_at_ms,
            },
        ))

    def cancel(self) -> float:
        """Request immediate cancellation: mark and close the socket."""
        if not self._cancelled_by_caller:
            self._cancelled_by_caller = True
            self.cancel_requested_at_ms = now_ms(self._t0)
            self._cancel.set()
            with self._sock_lock:
                sock = self._socket
                if sock is not None:
                    try:
                        sock.shutdown(socket.SHUT_RDWR)
                    except OSError:
                        pass
                    try:
                        sock.close()
                    except OSError:
                        pass
                self.socket_closed_at_ms = now_ms(self._t0)
        return self.cancel_requested_at_ms or now_ms(self._t0)

    def events(self) -> Iterator[StreamEvent]:
        """Iterate events until final event; drop stale deltas after cancel."""
        while True:
            ev = self._q.get()
            if self._cancel.is_set() and ev.type in ("start", "delta"):
                continue
            yield ev
            if ev.is_final or ev.type == "cancelled":
                return

    def wait(self, timeout: float | None = None) -> bool:
        return self._finished.wait(timeout)

    @property
    def is_cancelled(self) -> bool:
        return self._cancel.is_set()
