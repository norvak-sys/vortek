"""Unified Audio Controller: TTS streaming, cancellation, STT, VAD, wake, profiles."""

from __future__ import annotations

import io
import json
import os
import queue
import subprocess
import tempfile
import threading
import time
import wave
from pathlib import Path
from typing import Any, Iterator, Optional

from .contracts import (
    AudioFormat,
    CancelledError,
    ModelDescriptor,
    ResourceError,
    StreamEvent,
    ValidationError,
    VoiceProfile,
    WorkerError,
    new_id,
    now_ms,
)
from .coordinator import ResourceCoordinator
from .model_catalog import build_catalog, default_models_root, runtime_root
from .profiles import profile_names
from .voice_profiles import VoiceProfileStore, resolve_reference
from .worker import AudioCppServer, UtteranceStream, binary_path, model_language


def _wav_to_pcm(wav_bytes: bytes) -> tuple[bytes, int, int]:
    with wave.open(io.BytesIO(wav_bytes), "rb") as w:
        sr = w.getframerate()
        ch = w.getnchannels()
        sw = w.getsampwidth()
        pcm = w.readframes(w.getnframes())
    if sw != 2:
        raise WorkerError(f"unexpected WAV sample width: {sw}")
    return pcm, sr, ch


def write_wav(path: Path, pcm: bytes, sample_rate: int = 24000, channels: int = 1) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    with wave.open(str(path), "wb") as w:
        w.setnchannels(channels)
        w.setsampwidth(2)
        w.setframerate(sample_rate)
        w.writeframes(pcm)


class OfflineUtteranceStream:
    """Stream contract wrapper for offline-only models (Chatterbox/Pocket/Kokoro).

    audio.cpp cannot interrupt an offline run except by killing the worker.
    One delta event carries the whole PCM result.
    """

    def __init__(
        self,
        controller: "UnifiedAudioController",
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
    ):
        self.controller = controller
        self.server = server
        self.model = model
        self.session_id = session_id
        self.utterance_id = utterance_id
        self.text = text
        self.voice_ref = voice_ref
        self.reference_text = reference_text
        self.language = language
        self.options = options or {}
        self.voice = voice or model.request_defaults.get("voice")
        self.instruct = instruct
        self.audio_format = AudioFormat(sample_rate=model.sample_rate, channels=1)
        self._q: queue.Queue[StreamEvent] = queue.Queue(maxsize=16)
        self._cancel = threading.Event()
        self._finished = threading.Event()
        self._t0 = time.perf_counter()
        self._thread = threading.Thread(target=self._run, name=f"offline-{utterance_id}", daemon=True)
        self.cancel_requested_at_ms: float | None = None
        self.socket_closed_at_ms: float | None = None
        self.last_delta_at_ms: float | None = None
        self.first_delta_at_ms: float | None = None
        self._cancel_requested = False
        self._wav_result: bytes | None = None

    def start(self) -> "OfflineUtteranceStream":
        self._thread.start()
        return self

    def _put(self, ev: StreamEvent) -> None:
        while True:
            try:
                self._q.put(ev, timeout=0.2)
                return
            except queue.Full:
                if self._cancel.is_set():
                    try:
                        self._q.get_nowait()
                    except queue.Empty:
                        pass

    def _run(self) -> None:
        try:
            self._put(StreamEvent(
                type="start", session_id=self.session_id, utterance_id=self.utterance_id,
                seq=-1, timestamp_ms=0.0, audio_format=self.audio_format,
                meta={"model": self.model.model_id, "backend": self.server.backend, "offline": True},
            ))
            res = self.server.synthesize_offline(
                self.model.model_id,
                self.text,
                voice_ref=self.voice_ref,
                reference_text=self.reference_text,
                language=self.language,
                options=self.options,
                voice=self.voice,
                instruct=self.instruct,
            )
            self._wav_result = res["wav"]
            if self._cancel.is_set():
                self._finalize_cancelled()
                return
            pcm, sr, ch = _wav_to_pcm(res["wav"])
            self.audio_format = AudioFormat(sample_rate=sr, channels=ch)
            elapsed = now_ms(self._t0)
            self.first_delta_at_ms = elapsed
            self.last_delta_at_ms = elapsed
            self._put(StreamEvent(
                type="delta", session_id=self.session_id, utterance_id=self.utterance_id,
                seq=1, timestamp_ms=elapsed, audio_format=self.audio_format, pcm=pcm,
                audio_ms=self.audio_format.pcm_bytes_to_ms(len(pcm)),
                meta={"source": "audio.cpp.offline", "total_ms": res["total_ms"]},
            ))
            self._put(StreamEvent(
                type="done", session_id=self.session_id, utterance_id=self.utterance_id,
                seq=2, timestamp_ms=now_ms(self._t0), audio_format=self.audio_format,
                is_final=True, meta={"timing": {"offline_ms": res["total_ms"]}},
            ))
        except Exception as e:  # noqa: BLE001
            if self._cancel.is_set():
                self._finalize_cancelled()
            else:
                msg = e.message if isinstance(e, WorkerError) else str(e)
                self._put(StreamEvent(
                    type="error", session_id=self.session_id, utterance_id=self.utterance_id,
                    seq=99, timestamp_ms=now_ms(self._t0), audio_format=self.audio_format,
                    is_final=True, error={"code": "worker_error", "message": msg},
                ))
        finally:
            self._finished.set()

    def _finalize_cancelled(self) -> None:
        if self.cancel_requested_at_ms is None:
            self.cancel_requested_at_ms = now_ms(self._t0)
        self._put(StreamEvent(
            type="cancelled", session_id=self.session_id, utterance_id=self.utterance_id,
            seq=99, timestamp_ms=now_ms(self._t0), audio_format=self.audio_format,
            is_final=True,
            meta={
                "cancel_requested_at_ms": self.cancel_requested_at_ms,
                "note": "offline model cannot abort inference without worker restart",
            },
        ))

    def cancel(self) -> float:
        if not self._cancel_requested:
            self._cancel_requested = True
            self.cancel_requested_at_ms = now_ms(self._t0)
            self._cancel.set()
            self.socket_closed_at_ms = now_ms(self._t0)
        return self.cancel_requested_at_ms or now_ms(self._t0)

    def events(self) -> Iterator[StreamEvent]:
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


class UnifiedAudioController:
    """High-level unified runtime controller.

    Coordinates TTS streaming/cancellation, STT, VAD/wake CLI calls, voice
    profiles, operating profiles and resource leases. Isolated prototype; not
    wired into the productive voice-engine gateway.
    """

    def __init__(
        self,
        *,
        profile: str = "balanced",
        models_root: Path | None = None,
        work_dir: Path | None = None,
        profiles_path: Path | None = None,
        threads: int = 8,
    ):
        import os

        self.models_root = models_root or default_models_root()
        env_work_dir = os.environ.get("FERRUM_AUDIO_WORK_DIR", "").strip()
        if work_dir is None and env_work_dir:
            work_dir = Path(env_work_dir)
        self.work_dir = work_dir or (runtime_root() / "run")
        self.coordinator = ResourceCoordinator(
            profile=profile, models_root=self.models_root, work_dir=self.work_dir, threads=threads
        )
        self.catalog: dict[str, ModelDescriptor] = self.coordinator.catalog
        self.voice_profiles = VoiceProfileStore(profiles_path)
        self.active: dict[str, UtteranceStream | OfflineUtteranceStream] = {}
        self._active_lock = threading.Lock()
        self._shutdown = False
        self.metrics: dict[str, Any] = {
            "utterances_total": 0,
            "utterances_done": 0,
            "utterances_cancelled": 0,
            "utterances_error": 0,
            "ttfa_ms": [],
            "cancel_requested_total": 0,
        }
        self.coordinator.start_idle_monitor()

    # ------------------------------------------------------------- voice logic
    def _reference_for(self, vp: VoiceProfile) -> tuple[str, str, dict[str, Any]]:
        ref_path = ""
        transcript = vp.reference_transcript
        ref_meta: dict[str, Any] = {}
        if vp.local_reference_id:
            ref = resolve_reference(vp.local_reference_id)
            ref_path = ref["audio_path"]
            if not transcript:
                transcript = ref["transcript"]
            ref_meta = {
                "local_reference_id": ref["local_reference_id"],
                "sha256": ref["sha256"],
                "provenance": ref["provenance"],
                "usage_clearance": ref["usage_clearance"],
            }
        if vp.engine == "kokoro_tts" or not vp.local_reference_id:
            ref_path = ""
            transcript = ""
        return ref_path, transcript, ref_meta

    def resolve_voice(self, profile_id: str) -> tuple[VoiceProfile, str, str, dict[str, Any]]:
        """Return profile, effective model id, reference path, reference meta."""
        vp = self.voice_profiles.get(profile_id)
        vp.assert_valid()
        model_id, fallback_from = self.coordinator.resolve_model_for_profile(vp.model, [])
        ref_path, transcript, ref_meta = self._reference_for(vp)
        if fallback_from:
            # Keep requested profile id for provenance, but record fallback model.
            ref_meta["fallback_from_model"] = fallback_from
        self._last_transcript = transcript
        return vp, model_id, ref_path, {**ref_meta, "_transcript": transcript}

    def _fallback_chain(self, requested: VoiceProfile) -> list[VoiceProfile]:
        """Return the declared voice-profile fallback chain (introspection only).

        V06B-HF03: admission/resource failures never walk this chain silently;
        an explicit voice profile fails with a clear ResourceError instead.
        """
        chain = [requested]
        cur = requested
        while cur.fallback_profile and len(chain) < 6:
            try:
                nxt = self.voice_profiles.get(cur.fallback_profile)
            except Exception:  # noqa: BLE001
                break
            if any(p.profile_id == nxt.profile_id for p in chain):
                break
            chain.append(nxt)
            cur = nxt
        return chain

    def _prepare_synthesis(self, profile_id: str, text: str, overrides: dict[str, Any] | None = None) -> dict[str, Any]:
        """Prepare synthesis for the requested voice profile.

        V06B-HF03: an explicit voice profile is bound to its model. If admission
        or backend preparation fails, this raises a clear ResourceError instead
        of walking voice-profile fallbacks (for example Qwen17 -> Qwen06).
        Only operating-profile policy fallback (model not allowed in ECO/GAMING)
        is retained and is reported through fallback_from_model.
        """
        requested = self.voice_profiles.get(profile_id)
        requested.assert_valid()
        policy = self.coordinator.profile
        attempts: list[dict[str, Any]] = []
        last_error: Exception | None = None
        cand = requested
        # Honor policy allow-list and record model fallback (e.g. gaming -> pocket).
        model_id, policy_fallback = self.coordinator.resolve_model_for_profile(cand.model, [])
        model = self.catalog[model_id]
        if policy_fallback:
            primary = "cpu" if not policy.allow_gpu else self.coordinator.choose_backend(model)
        else:
            primary = self.coordinator.choose_backend(model)
        # CPU as a secondary backend only for explicitly CPU-friendly models.
        backend_order = [primary]
        if primary != "cpu" and "cpu" in policy.backends and "cpu" in model.backend_support and model_id in ("pocket-de", "kokoro"):
            backend_order.append("cpu")
        for backend in backend_order:
            try:
                self.coordinator.prepare_for_model(model_id, backend)
                if not self.coordinator.has_resident_model(model_id, backend):
                    self.coordinator.check_admission(model, backend)
                server = self.coordinator.ensure_backend(backend)
            except ResourceError as e:
                last_error = e
                attempts.append({"profile": cand.profile_id, "model": model_id, "backend": backend, "error": str(e)})
                continue
            ref_path, transcript, ref_meta = self._reference_for(cand)
            fallback_from_model = policy_fallback
            fallback_from_profile = None
            if fallback_from_model:
                ref_meta["fallback_from_model"] = fallback_from_model
            options: dict[str, Any] = dict(cand.style_params or {})
            if overrides:
                options.update(overrides)
            voice = options.pop("voice", None)
            instruct = options.pop("instruct", None)
            if cand.design_params:
                options.update(cand.design_params)
            if cand.seed is not None:
                options.setdefault("seed", cand.seed)
            if cand.speed and cand.speed != 1.0:
                options.setdefault("speed", cand.speed)
            return {
                "vp": cand, "requested_profile_id": requested.profile_id,
                "model": model, "model_id": model_id, "ref_path": ref_path,
                "transcript": transcript, "ref_meta": ref_meta, "backend": backend,
                "server": server, "options": options, "voice": voice, "instruct": instruct,
                "fallback_from_model": fallback_from_model,
                "fallback_from_profile": fallback_from_profile,
                "admission_attempts": attempts,
            }
        if isinstance(last_error, ResourceError):
            raise ResourceError(
                f"voice profile {requested.profile_id!r} (model {model_id}) cannot be synthesized in profile {policy.name!r}: {last_error}; automatic fallback to another voice profile is disabled",
                details={
                    "requested_profile": requested.profile_id,
                    "requested_model": model_id,
                    "policy_fallback": policy_fallback,
                    "attempts": attempts,
                    "silent_fallback": False,
                },
            ) from last_error
        raise ResourceError(
            f"no model/backend candidate available for profile {profile_id!r} in profile {policy.name!r}",
            details={"attempts": attempts},
        )

    # ------------------------------------------------------------------- TTS
    def synthesize_stream(
        self,
        profile_id: str,
        text: str,
        *,
        session_id: str | None = None,
        utterance_id: str | None = None,
        overrides: dict[str, Any] | None = None,
    ) -> tuple[UtteranceStream | OfflineUtteranceStream, dict[str, Any]]:
        if not text or not text.strip():
            raise ValidationError("text must not be empty")
        sid = session_id or new_id("sess")
        uid = utterance_id or new_id("utt")
        prep = self._prepare_synthesis(profile_id, text, overrides)
        vp: VoiceProfile = prep["vp"]
        model: ModelDescriptor = prep["model"]
        server: AudioCppServer = prep["server"]
        if model.mode == "streaming":
            handle: UtteranceStream | OfflineUtteranceStream = UtteranceStream(
                server, model, sid, uid, text,
                voice_ref=prep["ref_path"] or None,
                reference_text=prep["transcript"],
                language=vp.language,
                options=prep["options"],
                voice=prep["voice"],
                instruct=prep["instruct"],
                sample_rate=model.sample_rate,
            )
        else:
            handle = OfflineUtteranceStream(
                self, server, model, sid, uid, text,
                voice_ref=prep["ref_path"] or None,
                reference_text=prep["transcript"],
                language=vp.language,
                options=prep["options"],
                voice=prep["voice"],
                instruct=prep["instruct"],
            )
        meta = {
            "voice_profile": prep["requested_profile_id"],
            "effective_voice_profile": vp.profile_id,
            "model_id": model.model_id,
            "family": model.family,
            "backend": prep["backend"],
            "streaming_kind": model.streaming_kind,
            "reference": prep["ref_meta"],
            "fallback_from_model": prep["fallback_from_model"],
            "fallback_from_profile": prep["fallback_from_profile"],
            "admission_attempts": prep["admission_attempts"],
            "epoch": self.coordinator.epoch,
        }
        backend = prep["backend"]
        self.coordinator.note_request_start(model.model_id, backend=backend)
        with self._active_lock:
            self.active[uid] = handle
            self.metrics["utterances_total"] += 1
        try:
            handle.start()
        except Exception:
            with self._active_lock:
                self.active.pop(uid, None)
            self.coordinator.invalidate_model(model.model_id, backend)
            raise
        meta["session_id"] = sid
        meta["utterance_id"] = uid
        return handle, meta

    def synthesize_audio(
        self,
        profile_id: str,
        text: str,
        output_wav: Path | str | None = None,
        *,
        timeout: float = 300.0,
        overrides: dict[str, Any] | None = None,
    ) -> dict[str, Any]:
        """Synthesize to WAV, collecting streamed events into one signal."""
        t0 = time.perf_counter()
        handle, meta = self.synthesize_stream(profile_id, text, overrides=overrides)
        uid = meta["utterance_id"]
        pcm = bytearray()
        events = []
        first_audio_ms = None
        error = None
        cancelled = False
        fmt = AudioFormat(sample_rate=self.catalog[meta["model_id"]].sample_rate)
        done_ms = None
        try:
            for ev in handle.events():
                events.append(ev.to_public_dict())
                if ev.type == "delta":
                    if ev.seq == 1 or not pcm:
                        if first_audio_ms is None:
                            first_audio_ms = ev.timestamp_ms
                    pcm.extend(ev.pcm)
                    fmt = ev.audio_format
                elif ev.type == "error":
                    error = ev.error
                elif ev.type == "cancelled":
                    cancelled = True
                elif ev.type == "done":
                    done_ms = ev.timestamp_ms
        finally:
            self.coordinator.note_request_end(meta["model_id"])
            with self._active_lock:
                self.active.pop(uid, None)
        duration_ms = fmt.pcm_bytes_to_ms(len(pcm)) if pcm else 0.0
        wall_ms = (time.perf_counter() - t0) * 1000.0
        if error:
            self.metrics["utterances_error"] += 1
        elif cancelled:
            self.metrics["utterances_cancelled"] += 1
        else:
            self.metrics["utterances_done"] += 1
            if first_audio_ms is not None:
                self.metrics["ttfa_ms"].append(round(first_audio_ms, 2))
                self.metrics["ttfa_ms"] = self.metrics["ttfa_ms"][-200:]
        result: dict[str, Any] = {
            "ok": error is None and not cancelled and bool(pcm),
            "meta": meta,
            "text": text,
            "error": error,
            "cancelled": cancelled,
            "first_audio_ms": first_audio_ms,
            "done_ms": done_ms,
            "total_ms": round(wall_ms, 2),
            "audio_duration_ms": round(duration_ms, 2),
            "rtf": round(wall_ms / duration_ms, 4) if duration_ms > 0 else None,
            "audio_format": fmt.to_dict(),
            "pcm_bytes": len(pcm),
            "events": events,
        }
        if output_wav and pcm:
            path = Path(output_wav)
            write_wav(path, bytes(pcm), fmt.sample_rate, fmt.channels)
            result["wav_path"] = str(path)
        return result

    # ------------------------------------------------------------ cancellation
    def cancel_utterance(self, utterance_id: str) -> dict[str, Any]:
        with self._active_lock:
            handle = self.active.get(utterance_id)
        if handle is None:
            return {"ok": False, "error": "utterance not active", "utterance_id": utterance_id}
        t_cancel = time.perf_counter()
        cancel_at_ms = handle.cancel()
        self.metrics["cancel_requested_total"] += 1
        return {
            "ok": True,
            "utterance_id": utterance_id,
            "cancel_requested_at_ms": cancel_at_ms,
            "wall_requested_at": t_cancel,
        }

    def cancel_all(self) -> list[str]:
        with self._active_lock:
            ids = list(self.active.keys())
        out = []
        for uid in ids:
            res = self.cancel_utterance(uid)
            if res.get("ok"):
                out.append(uid)
        return out

    # ------------------------------------------------------------------- STT
    def transcribe(self, wav_path: Path | str, *, model_id: str = "parakeet", language: str = "de") -> dict[str, Any]:
        if model_id not in self.catalog:
            raise ValidationError(f"unknown STT model: {model_id!r}")
        model = self.catalog[model_id]
        if model.task != "asr":
            raise ValidationError(f"model {model_id} is not an ASR model")
        # STT is allowed in every profile; ECO/GAMING force CPU backend.
        backend = "cpu" if not self.coordinator.profile.allow_gpu else self.coordinator.choose_backend(model)
        if backend == "cuda":
            self.coordinator.check_admission(model, backend)
        server = self.coordinator.ensure_backend(backend)
        self.coordinator.note_request_start(model_id)
        try:
            res = server.transcribe(model_id, wav_path, language=language)
        finally:
            self.coordinator.note_request_end(model_id)
        return {"ok": True, "model_id": model_id, "backend": backend, **res}

    # -------------------------------------------------------------- VAD / wake
    def _cli(self, backend: str, args: list[str], timeout: float = 60.0) -> subprocess.CompletedProcess[bytes]:
        exe = binary_path(backend, "audiocpp_cli")
        return subprocess.run([str(exe)] + args, capture_output=True, timeout=timeout)

    def detect_speech(self, wav_path: Path | str, *, backend: str = "cpu") -> dict[str, Any]:
        model = self.catalog["silero-vad"]
        with tempfile.TemporaryDirectory(prefix="v06a_hf02_vad_") as td:
            out = Path(td) / "segments.json"
            t0 = time.perf_counter()
            proc = self._cli(backend, [
                "--task", "vad", "--family", "silero_vad", "--model", model.path,
                "--backend", backend, "--audio", str(wav_path), "--segments-out", str(out),
            ])
            elapsed = (time.perf_counter() - t0) * 1000.0
            if proc.returncode != 0:
                out = (proc.stdout + proc.stderr).decode("utf-8", "replace")[-1200:]
                raise WorkerError(f"VAD failed (exit {proc.returncode}): {out}")
            segments = json.loads(out.read_text(encoding="utf-8")) if out.is_file() else []
        return {"ok": True, "backend": backend, "segments": segments, "total_ms": round(elapsed, 2)}

    def detect_wake(self, wav_path: Path | str, *, model_id: str = "micro-wake", backend: str = "cpu") -> dict[str, Any]:
        model = self.catalog[model_id]
        with tempfile.TemporaryDirectory(prefix="v06a_hf02_wake_") as td:
            out = Path(td) / "segments.json"
            t0 = time.perf_counter()
            proc = self._cli(backend, [
                "--task", "wake", "--family", model.family, "--model", model.path,
                "--backend", backend, "--audio", str(wav_path), "--segments-out", str(out),
            ])
            elapsed = (time.perf_counter() - t0) * 1000.0
            if proc.returncode != 0:
                out = (proc.stdout + proc.stderr).decode("utf-8", "replace")[-1200:]
                raise WorkerError(f"wake detection failed (exit {proc.returncode}): {out}")
            segments = json.loads(out.read_text(encoding="utf-8")) if out.is_file() else []
        return {"ok": True, "model_id": model_id, "backend": backend, "segments": segments, "total_ms": round(elapsed, 2)}

    # --------------------------------------------------------------- lifecycle
    def switch_profile(self, name: str) -> dict[str, Any]:
        cancelled = self.cancel_all()
        result = self.coordinator.switch_profile(name)
        result["cancelled_utterances"] = cancelled
        return result

    def unload_all(self) -> dict[str, Any]:
        with self._active_lock:
            busy = list(self.active.keys())
        if busy:
            raise ResourceError("cannot unload while utterances are active", details={"active": busy})
        return self.coordinator.unload_all()

    def status(self) -> dict[str, Any]:
        st = self.coordinator.status()
        st["profiles_available"] = profile_names()
        with self._active_lock:
            active = list(self.active.keys())
        st["active_utterances"] = active
        st["voice_profiles"] = {
            k: {
                "profile_id": v.profile_id,
                "display_name": v.display_name,
                "engine": v.engine,
                "model": v.model,
                "fallback_profile": v.fallback_profile,
                "usage_clearance": v.usage_clearance,
                "local_reference_id": v.local_reference_id,
            }
            for k, v in self.voice_profiles.all().items()
        }
        st["metrics"] = {
            **{k: v for k, v in self.metrics.items() if k != "ttfa_ms"},
            "ttfa_recent_ms": self.metrics["ttfa_ms"][-10:],
        }
        return st

    def shutdown(self) -> None:
        if self._shutdown:
            return
        self._shutdown = True
        try:
            self.cancel_all()
        except Exception:  # noqa: BLE001
            pass
        self.coordinator.stop_idle_monitor()
        self.coordinator.stop_all()
