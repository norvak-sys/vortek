#!/usr/bin/env python3
"""Persistent Pocket TTS 6L CPU streaming worker for FERRUM Voice V05B.

The model is loaded once and reused for all requests. A request does not
produce a WAV file; audio frames are streamed while synthesis is running.

Protocol (stdout):

* ``--protocol binary`` (default): length-prefixed binary frames.
  Header: ``<4sBIII`` = magic ``FVB1``, kind, stream_id, seq, payload_len.
  kind 1 = UTF-8 JSON event, kind 2 = raw PCM (mono, i16 little-endian, 24 kHz).
* ``--protocol json``: JSON lines (used only for the A/B IPC comparison).
  Events: ``{"type":"event","event":{...}}``
  Audio:  ``{"type":"chunk","stream_id":..,"seq":..,"samples":..,"pcm_b64":".."}``

Requests (stdin, one JSON object per line):
  {"op":"hello","id":1}
  {"op":"set_voice","voice":"bill_boerst"}
  {"op":"synthesize","stream_id":12,"text":"...","voice":"juergen","speed":1.0}
  {"op":"cancel","stream_id":12}
  {"op":"unload"}
  {"op":"ping","id":2}
  {"op":"shutdown","id":3}

stdout is reserved for protocol data. All library output goes to stderr.
"""

from __future__ import annotations

import argparse
import base64
import gc
import json
import os
import struct
import sys
import threading
import time
import traceback
import wave
from pathlib import Path

MAGIC = b"FVB1"
HEADER = struct.Struct("<4sBIII")
KIND_EVENT = 1
KIND_PCM = 2

PROTOCOL = "binary"
WRITE_LOCK = threading.Lock()
PROTO_OUT = sys.stdout.buffer
sys.stdout = sys.stderr

VOICE_ALIASES = {
    "juergen": "juergen",
    "bill": "bill_boerst",
    "bill_boerst": "bill_boerst",
    "anna": "anna",
    "caro": "caro",
    "pocket6_juergen": "juergen",
    "pocket6_bill": "bill_boerst",
    "pocket6_anna": "anna",
    "pocket6_caro": "caro",
}


def emit_event(payload: dict) -> None:
    data = json.dumps(payload, ensure_ascii=False, separators=(",", ":")).encode("utf-8")
    if PROTOCOL == "binary":
        stream_id = int(payload.get("stream_id") or 0)
        header = HEADER.pack(MAGIC, KIND_EVENT, stream_id, 0, len(data))
        with WRITE_LOCK:
            PROTO_OUT.write(header)
            PROTO_OUT.write(data)
            PROTO_OUT.flush()
    else:
        line = json.dumps({"type": "event", "event": payload}, ensure_ascii=False, separators=(",", ":")) + "\n"
        with WRITE_LOCK:
            PROTO_OUT.write(line.encode("utf-8"))
            PROTO_OUT.flush()


def emit_pcm(stream_id: int, seq: int, raw: bytes, t_ms: float) -> None:
    if PROTOCOL == "binary":
        header = HEADER.pack(MAGIC, KIND_PCM, stream_id, seq, len(raw))
        with WRITE_LOCK:
            PROTO_OUT.write(header)
            PROTO_OUT.write(raw)
            PROTO_OUT.flush()
    else:
        line = json.dumps(
            {
                "type": "chunk",
                "stream_id": stream_id,
                "seq": seq,
                "samples": len(raw) // 2,
                "t_ms": round(t_ms, 2),
                "pcm_b64": base64.b64encode(raw).decode("ascii"),
            },
            separators=(",", ":"),
        ) + "\n"
        with WRITE_LOCK:
            PROTO_OUT.write(line.encode("utf-8"))
            PROTO_OUT.flush()


class PocketStreamingEngine:
    def __init__(self, prewarm_voice: str = "juergen", language: str = "german") -> None:
        self.language = language
        self.model = None
        self.states: dict[str, object] = {}
        self.sample_rate = 24000
        self.model_load_ms = 0.0
        self.prewarm_load_ms = 0.0
        self.voice = VOICE_ALIASES.get(prewarm_voice, prewarm_voice)
        self.active: dict | None = None
        self.active_lock = threading.Lock()
        self.torch_threads = int(os.environ.get("FERRUM_POCKET_THREADS", "2") or "2")

    def load(self) -> None:
        if self.model is not None:
            return
        import torch
        from pocket_tts import TTSModel

        # V05B-HF03: PyTorch defaulted to 16 intra-op threads on this 24-thread
        # CPU, causing oversubscription and a real-time factor near 1.0. That
        # starved the WASAPI output queue between streaming chunks (audible
        # micro-gaps/stretched playback). 2 threads measured RTF 0.43-0.80 and
        # keeps synthesis reliably faster than real time. Speech speed itself
        # is unchanged.
        n = max(1, min(8, self.torch_threads))
        try:
            torch.set_num_threads(n)
            torch.set_num_interop_threads(1)
        except RuntimeError:
            pass
        self.torch_threads = n
        t0 = time.perf_counter()
        self.model = TTSModel.load_model(language=self.language)
        self.sample_rate = int(getattr(self.model, "sample_rate", 24000) or 24000)
        self.model_load_ms = (time.perf_counter() - t0) * 1000.0

    def state_for(self, voice: str) -> tuple[str, object]:
        if self.model is None:
            self.load()
        name = VOICE_ALIASES.get(voice, voice)
        state = self.states.get(name)
        if state is None:
            t0 = time.perf_counter()
            state = self.model.get_state_for_audio_prompt(name)
            self.states[name] = state
            self.prewarm_load_ms = (time.perf_counter() - t0) * 1000.0
        return name, state


def run_synth(engine: PocketStreamingEngine, req: dict, state: dict) -> None:
    import numpy as np

    stream_id = state["stream_id"]
    text = str(req.get("text", "")).strip()
    voice = str(req.get("voice") or engine.voice)
    t0 = time.perf_counter()
    try:
        if not text:
            raise ValueError("empty text")
        name, model_state = engine.state_for(voice)
        emit_event(
            {
                "stage": "start",
                "stream_id": stream_id,
                "sample_rate": engine.sample_rate,
                "streaming": True,
                "streaming_kind": "true_audio_stream",
                "voice": name,
                "protocol": PROTOCOL,
            }
        )
        # V05B-HF03: 1 frame after EOS keeps ~190 ms natural tail instead of
        # ~390 ms trailing silence, without changing the spoken speech rate.
        gen = engine.model.generate_audio_stream(
            model_state, text, stop=state["stop"], frames_after_eos=1
        )
        seq = 0
        total_samples = 0
        first_frame_ms = None
        lead_started = False
        lead_threshold = 0.003
        lead_preroll = 240  # 10 ms at 24 kHz to keep the consonant attack
        try:
            for chunk in gen:
                if state["stop"].is_set():
                    break
                if hasattr(chunk, "detach"):
                    arr = chunk.detach().cpu().numpy().reshape(-1).astype("float32", copy=False)
                else:
                    arr = np.asarray(chunk, dtype="float32").reshape(-1)
                if arr.size == 0:
                    continue
                start = 0
                if not lead_started:
                    # Drop model padding silence before the first spoken sample
                    # (measured 0-520 ms per synthesis, stochastic). Keep 10 ms
                    # pre-roll so soft consonants are not clipped.
                    audible = np.flatnonzero(np.abs(arr) >= lead_threshold)
                    if audible.size == 0:
                        continue
                    start = max(0, int(audible[0]) - lead_preroll)
                    arr = arr[start:]
                    lead_started = True
                now = time.perf_counter()
                if first_frame_ms is None:
                    first_frame_ms = (now - t0) * 1000.0
                pcm = (np.clip(arr, -1.0, 1.0) * 32767.0).astype("<i2")
                emit_pcm(stream_id, seq, pcm.tobytes(), (now - t0) * 1000.0)
                seq += 1
                total_samples += int(arr.size)
                if state["stop"].is_set():
                    break
        finally:
            try:
                gen.close()
            except Exception:
                pass
        end_ts = time.perf_counter()
        synth_ms = (end_ts - t0) * 1000.0
        duration_ms = total_samples * 1000.0 / max(1, engine.sample_rate)
        cancelled = bool(state["stop"].is_set())
        emit_event(
            {
                "stage": "cancelled" if cancelled else "end",
                "stream_id": stream_id,
                "chunks": seq,
                "total_samples": total_samples,
                "duration_ms": round(duration_ms, 1),
                "synth_ms": round(synth_ms, 1),
                "rtf": round(synth_ms / duration_ms, 3) if duration_ms > 0 else 0.0,
                "first_frame_ms": round(first_frame_ms, 1) if first_frame_ms is not None else None,
                "cancelled": cancelled,
            }
        )
    except Exception as exc:  # noqa: BLE001
        traceback.print_exc(file=sys.stderr)
        emit_event(
            {
                "stage": "error",
                "stream_id": stream_id,
                "code": "synth_failed",
                "message": f"{type(exc).__name__}: {exc}",
            }
        )
    finally:
        state["done"] = True


def selftest(out_path: str) -> int:
    """Non-protocol smoke test: synthesize one sentence and write a WAV."""
    import numpy as np

    engine = PocketStreamingEngine()
    t0 = time.perf_counter()
    engine.load()
    name, state = engine.state_for("juergen")
    print(f"[pocket-worker] model loaded in {engine.model_load_ms:.0f} ms, voice={name}", file=sys.stderr)
    stop = threading.Event()
    gen = engine.model.generate_audio_stream(
        state,
        "Guten Abend, Owner. Die Temperatur beträgt vierundfünfzig Grad Celsius.",
        stop=stop,
    )
    parts = []
    first = None
    for chunk in gen:
        arr = chunk.detach().cpu().numpy().reshape(-1).astype("float32", copy=False)
        if first is None:
            first = (time.perf_counter() - t0) * 1000.0
        parts.append(arr)
    pcm = np.concatenate(parts)
    pcm_i16 = (np.clip(pcm, -1.0, 1.0) * 32767.0).astype("<i2")
    path = Path(out_path)
    path.parent.mkdir(parents=True, exist_ok=True)
    with wave.open(str(path), "wb") as wf:
        wf.setnchannels(1)
        wf.setsampwidth(2)
        wf.setframerate(engine.sample_rate)
        wf.writeframes(pcm_i16.tobytes())
    print(
        json.dumps(
            {
                "ok": True,
                "voice": name,
                "sample_rate": engine.sample_rate,
                "samples": int(pcm.size),
                "duration_ms": round(pcm.size * 1000.0 / engine.sample_rate, 1),
                "first_chunk_ms": round(first, 1) if first is not None else None,
                "load_ms": round(engine.model_load_ms, 1),
                "out": str(path),
            }
        )
    )
    return 0


def main() -> int:
    global PROTOCOL
    parser = argparse.ArgumentParser(description="FERRUM Pocket TTS persistent streaming worker")
    parser.add_argument("--protocol", choices=["binary", "json"], default="binary")
    parser.add_argument("--prewarm-voice", default="juergen")
    parser.add_argument("--language", default="german")
    parser.add_argument("--selftest", default="")
    args = parser.parse_args()
    PROTOCOL = args.protocol

    if args.selftest:
        return selftest(args.selftest)

    engine = PocketStreamingEngine(prewarm_voice=args.prewarm_voice, language=args.language)
    try:
        engine.load()
        engine.state_for(engine.voice)
    except Exception as exc:  # noqa: BLE001
        traceback.print_exc(file=sys.stderr)
        emit_event(
            {
                "stage": "error",
                "stream_id": 0,
                "code": "load_failed",
                "message": f"{type(exc).__name__}: {exc}",
            }
        )
        return 1

    try:
        import importlib.metadata

        pocket_version = importlib.metadata.version("pocket-tts")
    except Exception:  # noqa: BLE001
        pocket_version = None
    torch_cuda = False
    torch_version = None
    try:
        import torch

        torch_version = torch.__version__
        torch_cuda = bool(torch.cuda.is_available())
    except Exception:  # noqa: BLE001
        pass

    hello_event = {
        "stage": "hello",
        "stream_id": 0,
        "ok": True,
        "ready": True,
        "sample_rate": engine.sample_rate,
        "streaming": True,
        "streaming_kind": "true_audio_stream",
        "abort_mode": "cooperative",
        "model": "pocket-tts-german-6l",
        "language": engine.language,
        "pocket_tts": pocket_version,
        "torch": torch_version,
        "torch_cuda_available": torch_cuda,
        "device": "cuda" if torch_cuda else "cpu",
        "torch_threads": engine.torch_threads,
        "protocol": PROTOCOL,
        "voice": engine.voice,
        "voices": sorted(set(VOICE_ALIASES.keys())),
        "model_load_ms": round(engine.model_load_ms, 1),
        "voice_load_ms": round(engine.prewarm_load_ms, 1),
        "load_ms": round(engine.model_load_ms + engine.prewarm_load_ms, 1),
        "prewarmed": True,
        "speed_supported": False,
        "pid": os.getpid(),
    }
    emit_event(hello_event)

    active_thread: threading.Thread | None = None
    active_state: dict | None = None

    for line in sys.stdin:
        line = line.strip()
        if not line:
            continue
        try:
            req = json.loads(line)
        except Exception as exc:  # noqa: BLE001
            emit_event({"stage": "error", "stream_id": 0, "code": "invalid_json", "message": str(exc)})
            continue
        if not isinstance(req, dict):
            emit_event({"stage": "error", "stream_id": 0, "code": "invalid_request", "message": "not an object"})
            continue
        op = req.get("op")
        if op == "hello":
            reply = dict(hello_event)
            reply["id"] = req.get("id")
            emit_event(reply)
        elif op == "synthesize":
            stream_id = int(req.get("stream_id") or 0)
            if active_state is not None and not active_state["done"]:
                active_state["stop"].set()
                if active_thread is not None:
                    active_thread.join(timeout=0.6)
                if active_thread is not None and active_thread.is_alive():
                    emit_event(
                        {
                            "stage": "error",
                            "stream_id": stream_id,
                            "code": "worker_busy",
                            "message": "previous synthesis still running",
                        }
                    )
                    continue
            state = {"stream_id": stream_id, "stop": threading.Event(), "done": False}
            with engine.active_lock:
                engine.active = state
            thread = threading.Thread(target=run_synth, args=(engine, req, state), name="pocket-synth", daemon=True)
            active_state = state
            active_thread = thread
            thread.start()
        elif op == "cancel":
            target = int(req.get("stream_id") or 0)
            hit = False
            with engine.active_lock:
                state = engine.active
                if state is not None and state["stream_id"] == target and not state["done"]:
                    state["stop"].set()
                    hit = True
            emit_event({"stage": "cancel_ack", "stream_id": target, "hit": hit})
        elif op == "set_voice":
            voice = str(req.get("voice") or engine.voice)
            try:
                t0 = time.perf_counter()
                name, _ = engine.state_for(voice)
                engine.voice = name
                emit_event(
                    {
                        "stage": "voice_set",
                        "stream_id": 0,
                        "voice": name,
                        "load_ms": round((time.perf_counter() - t0) * 1000.0, 1),
                    }
                )
            except Exception as exc:  # noqa: BLE001
                emit_event({"stage": "error", "stream_id": 0, "code": "voice_failed", "message": str(exc)})
        elif op == "unload":
            if active_state is not None and not active_state["done"]:
                active_state["stop"].set()
                if active_thread is not None:
                    active_thread.join(timeout=0.6)
            engine.states.clear()
            engine.model = None
            gc.collect()
            emit_event({"stage": "unloaded", "stream_id": 0, "voice": engine.voice})
        elif op == "ping":
            emit_event({"stage": "pong", "stream_id": 0, "id": req.get("id")})
        elif op == "shutdown":
            if active_state is not None and not active_state["done"]:
                active_state["stop"].set()
                if active_thread is not None:
                    active_thread.join(timeout=0.6)
            engine.states.clear()
            engine.model = None
            emit_event({"stage": "bye", "stream_id": 0, "id": req.get("id")})
            return 0
        else:
            emit_event({"stage": "error", "stream_id": 0, "code": "unknown_op", "message": str(op)})
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
