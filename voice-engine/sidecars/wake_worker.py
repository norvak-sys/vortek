#!/usr/bin/env python3
"""FERRUM Voice Engine V03 – local wake-word sidecar (openWakeWord pipeline).

Runs the openWakeWord ONNX pipeline ("hey_jarvis_v0.1") with the already
installed onnxruntime + numpy (no extra Python packages, no network).

Pipeline (same as openWakeWord 0.6 AudioFeatures/Model):
  16 kHz int16 mono -> 80 ms chunks (1280 samples) -> melspectrogram.onnx
  (1280 + 480 lookback samples, /10 + 2) -> 76x32 mel window every 8 frames
  -> embedding_model.onnx (96 dims) -> feature buffer (last 16) ->
  hey_jarvis_v0.1.onnx -> score 0..1.

Binary protocol on stdin (little endian):
  [type u8][len u32 LE][payload]
    type 0 = audio, payload = int16 LE mono 16 kHz samples
    type 1 = reset (len 0)
    type 2 = shutdown (len 0)

JSON lines on stdout:
  {"type":"ready","model":"hey_jarvis_v0.1","threshold":0.4,...}
  {"type":"score","score":0.123,"inferMs":1.2,"frame":42}
  {"type":"error","message":"..."}

The first `--warmup-frames` predictions after start/reset are forced to 0.0
because the feature buffer is filled with random-noise embeddings.

Selftest:
  python wake_worker.py --models-dir DIR --selftest [--wav FILE]
"""

from __future__ import annotations

import argparse
import json
import os
import struct
import sys
import time
import wave
from collections import deque
from pathlib import Path

import numpy as np

SAMPLE_RATE = 16000
FRAME_SAMPLES = 1280  # 80 ms
MEL_LOOKBACK = 480    # 30 ms
MEL_WINDOW = 76
MEL_STEP = 8
MEL_MAX_LEN = 970
FEATURE_DIM = 96
FEATURE_WINDOW = 16
FEATURE_MAX_LEN = 120
RAW_MAX_LEN = SAMPLE_RATE * 10

PROTO_OUT = sys.stdout.buffer
sys.stdout = sys.stderr
try:
    sys.stdin.reconfigure(encoding="utf-8", errors="strict")
except Exception:  # pragma: no cover
    pass
try:
    sys.stderr.reconfigure(encoding="utf-8", errors="replace")
except Exception:  # pragma: no cover
    pass


def log(message: str) -> None:
    print(f"[ferrum-wake] {message}", file=sys.stderr, flush=True)


def send(obj: dict) -> None:
    data = json.dumps(obj, ensure_ascii=False, separators=(",", ":")).encode("utf-8") + b"\n"
    try:
        PROTO_OUT.write(data)
        PROTO_OUT.flush()
    except (BrokenPipeError, OSError):
        raise SystemExit(0)


def read_wav_int16(path: str) -> np.ndarray:
    with wave.open(path, "rb") as wf:
        channels = wf.getnchannels()
        width = wf.getsampwidth()
        rate = wf.getframerate()
        raw = wf.readframes(wf.getnframes())
    if width != 2:
        raise ValueError(f"nur 16-bit WAV unterstuetzt (erhalten: {width} Byte)")
    arr = np.frombuffer(raw, dtype="<i2").astype(np.float32)
    if channels > 1:
        arr = arr.reshape(-1, channels).mean(axis=1)
    if rate != SAMPLE_RATE and len(arr) > 1:
        n_out = max(1, int(round(len(arr) * SAMPLE_RATE / rate)))
        x_old = np.linspace(0.0, 1.0, num=len(arr), endpoint=False)
        x_new = np.linspace(0.0, 1.0, num=n_out, endpoint=False)
        arr = np.interp(x_new, x_old, arr)
    return np.clip(arr, -32768.0, 32767.0).astype(np.int16)


class OpenWakeWord:
    """Minimal dependency-free reimplementation of the openWakeWord ONNX path."""

    def __init__(self, models_dir: Path, warmup_frames: int = 5) -> None:
        import onnxruntime as ort

        self.models_dir = models_dir
        self.warmup_frames = max(0, int(warmup_frames))
        self.mel_path = models_dir / "melspectrogram.onnx"
        self.emb_path = models_dir / "embedding_model.onnx"
        self.wake_path = models_dir / "hey_jarvis_v0.1.onnx"
        for path in (self.mel_path, self.emb_path, self.wake_path):
            if not path.is_file():
                raise FileNotFoundError(f"Wake-Modell fehlt: {path}")
        opts = ort.SessionOptions()
        opts.inter_op_num_threads = 1
        opts.intra_op_num_threads = 1
        opts.log_severity_level = 3
        providers = ["CPUExecutionProvider"]
        self.mel = ort.InferenceSession(str(self.mel_path), sess_options=opts, providers=providers)
        self.emb = ort.InferenceSession(str(self.emb_path), sess_options=opts, providers=providers)
        self.wake = ort.InferenceSession(str(self.wake_path), sess_options=opts, providers=providers)
        self.wake_input = self.wake.get_inputs()[0].name
        self.emb_input = self.emb.get_inputs()[0].name
        self.mel_input = self.mel.get_inputs()[0].name
        self.rng = np.random.default_rng(42)
        self.reset()

    # -- feature extraction ------------------------------------------------
    def _mel(self, samples: np.ndarray) -> np.ndarray:
        x = samples.astype(np.float32)[None, :]
        spec = self.mel.run(None, {self.mel_input: x})[0]
        spec = np.squeeze(spec)
        return (spec / 10.0 + 2.0).astype(np.float32)

    def _embed(self, windows: np.ndarray) -> np.ndarray:
        # windows: (N, 76, 32) -> (N, 96)
        batch = np.expand_dims(windows, axis=-1).astype(np.float32)
        out = self.emb.run(None, {self.emb_input: batch})[0]
        return np.asarray(out, dtype=np.float32).reshape(batch.shape[0], FEATURE_DIM)

    def _initial_feature_buffer(self) -> np.ndarray:
        noise = self.rng.integers(-1000, 1000, SAMPLE_RATE * 4, dtype=np.int16)
        spec = self._mel(noise)
        windows = []
        for i in range(0, spec.shape[0], MEL_STEP):
            window = spec[i : i + MEL_WINDOW]
            if window.shape[0] == MEL_WINDOW:
                windows.append(window)
        if not windows:
            return np.zeros((1, FEATURE_DIM), dtype=np.float32)
        return self._embed(np.array(windows, dtype=np.float32))

    def reset(self) -> None:
        self.raw = deque(maxlen=RAW_MAX_LEN)
        self.mel_buffer = np.ones((MEL_WINDOW, 32), dtype=np.float32)
        self.accumulated = 0
        self.remainder = np.zeros(0, dtype=np.int16)
        self.feature_buffer = self._initial_feature_buffer()
        self.pred_count = 0

    # -- streaming prediction ---------------------------------------------
    def predict(self, chunk: np.ndarray) -> float:
        """Feed one 1280-sample int16 chunk; returns the wake score 0..1."""
        x = np.asarray(chunk, dtype=np.int16)
        if self.remainder.shape[0]:
            x = np.concatenate((self.remainder, x))
            self.remainder = np.zeros(0, dtype=np.int16)
        if self.accumulated + x.shape[0] >= FRAME_SAMPLES:
            remainder = (self.accumulated + x.shape[0]) % FRAME_SAMPLES
            if remainder:
                even = x[:-remainder]
                self.raw.extend(even.tolist())
                self.accumulated += len(even)
                self.remainder = x[-remainder:].copy()
            else:
                self.raw.extend(x.tolist())
                self.accumulated += len(x)
                self.remainder = np.zeros(0, dtype=np.int16)
        else:
            self.accumulated += len(x)
            self.raw.extend(x.tolist())

        if self.accumulated >= FRAME_SAMPLES and self.accumulated % FRAME_SAMPLES == 0:
            n_samples = self.accumulated
            raw_list = list(self.raw)
            seg = np.array(raw_list[-n_samples - MEL_LOOKBACK :], dtype=np.int16)
            spec = self._mel(seg)
            self.mel_buffer = np.vstack((self.mel_buffer, spec))
            if self.mel_buffer.shape[0] > MEL_MAX_LEN:
                self.mel_buffer = self.mel_buffer[-MEL_MAX_LEN:, :]
            for i in range(n_samples // FRAME_SAMPLES - 1, -1, -1):
                ndx = -MEL_STEP * i
                ndx = ndx if ndx != 0 else len(self.mel_buffer)
                window = self.mel_buffer[-MEL_WINDOW + ndx : ndx]
                if window.shape[0] == MEL_WINDOW:
                    emb = self._embed(window[None, :, :])
                    self.feature_buffer = np.vstack((self.feature_buffer, emb))
            self.accumulated = 0

        if self.feature_buffer.shape[0] > FEATURE_MAX_LEN:
            self.feature_buffer = self.feature_buffer[-FEATURE_MAX_LEN:, :]
        inp = self.feature_buffer[-FEATURE_WINDOW:, :][None, :, :].astype(np.float32)
        score = float(self.wake.run(None, {self.wake_input: inp})[0][0][0])
        self.pred_count += 1
        if self.pred_count <= self.warmup_frames:
            score = 0.0
        return max(0.0, min(1.0, score))


def run_selftest(model: OpenWakeWord, wav: str | None) -> int:
    if wav:
        audio = read_wav_int16(wav)
        audio = np.concatenate(
            (np.zeros(SAMPLE_RATE, dtype=np.int16), audio, np.zeros(SAMPLE_RATE, dtype=np.int16))
        )
    else:
        audio = np.zeros(SAMPLE_RATE, dtype=np.int16)
    model.reset()
    scores = []
    t0 = time.perf_counter()
    frames = 0
    for i in range(0, len(audio) - FRAME_SAMPLES + 1, FRAME_SAMPLES):
        score = model.predict(audio[i : i + FRAME_SAMPLES])
        frames += 1
        scores.append((round(i / SAMPLE_RATE, 2), round(score, 4)))
    elapsed_ms = (time.perf_counter() - t0) * 1000.0
    top = sorted(scores, key=lambda t: -t[1])[:5]
    result = {
        "ok": True,
        "wav": wav,
        "frames": frames,
        "durationSec": round(len(audio) / SAMPLE_RATE, 2),
        "maxScore": top[0][1] if top else 0.0,
        "maxAtSec": top[0][0] if top else 0.0,
        "top": top,
        "avgInferMs": round(elapsed_ms / max(1, frames), 2),
        "totalMs": round(elapsed_ms, 1),
    }
    PROTO_OUT.write(json.dumps(result, ensure_ascii=False) + "\n")
    PROTO_OUT.flush()
    return 0


def read_exact(stream, n: int) -> bytes | None:
    data = bytearray()
    while len(data) < n:
        chunk = stream.read(n - len(data))
        if not chunk:
            return None
        data.extend(chunk)
    return bytes(data)


def serve(model: OpenWakeWord, threshold: float) -> int:
    stdin = sys.stdin.buffer
    send(
        {
            "type": "ready",
            "model": "hey_jarvis_v0.1",
            "engine": "openwakeword",
            "sampleRate": SAMPLE_RATE,
            "frameSamples": FRAME_SAMPLES,
            "threshold": threshold,
            "warmupFrames": model.warmup_frames,
        }
    )
    frame_index = 0
    pending = np.zeros(0, dtype=np.int16)
    while True:
        header = read_exact(stdin, 5)
        if header is None:
            return 0
        msg_type, length = struct.unpack("<BI", header)
        payload = read_exact(stdin, length) if length else b""
        if payload is None:
            return 0
        if msg_type == 0:
            if length % 2 != 0:
                send({"type": "error", "message": "Audio-Payload muss int16 sein"})
                continue
            samples = np.frombuffer(payload, dtype="<i2")
            if pending.shape[0]:
                samples = np.concatenate((pending, samples))
            complete = (len(samples) // FRAME_SAMPLES) * FRAME_SAMPLES
            pending = samples[complete:].copy()
            # Process only complete 1280-sample chunks (80 ms); the tail waits
            # for the next 30 ms microphone frame from the engine.
            for start in range(0, complete, FRAME_SAMPLES):
                chunk = samples[start : start + FRAME_SAMPLES]
                t0 = time.perf_counter()
                score = model.predict(chunk)
                infer_ms = (time.perf_counter() - t0) * 1000.0
                frame_index += 1
                send(
                    {
                        "type": "score",
                        "score": round(score, 5),
                        "inferMs": round(infer_ms, 2),
                        "frame": frame_index,
                    }
                )
        elif msg_type == 1:
            pending = np.zeros(0, dtype=np.int16)
            model.reset()
        elif msg_type == 2:
            return 0
        else:
            send({"type": "error", "message": f"unbekannter Nachrichtentyp: {msg_type}"})


def main() -> int:
    parser = argparse.ArgumentParser(description="FERRUM local openWakeWord sidecar")
    parser.add_argument("--models-dir", default="")
    parser.add_argument("--threshold", type=float, default=0.4)
    parser.add_argument("--warmup-frames", type=int, default=5)
    parser.add_argument("--selftest", action="store_true")
    parser.add_argument("--wav", default="")
    args = parser.parse_args()

    models_dir = Path(args.models_dir).expanduser() if args.models_dir else (
        Path.home() / ".ferrum" / "models" / "v03" / "wake"
    )
    try:
        model = OpenWakeWord(models_dir, warmup_frames=args.warmup_frames)
    except Exception as exc:  # noqa: BLE001
        if args.selftest:
            PROTO_OUT.write(json.dumps({"ok": False, "error": f"{type(exc).__name__}: {exc}"}) + "\n")
            PROTO_OUT.flush()
            return 1
        send({"type": "error", "message": f"{type(exc).__name__}: {exc}"})
        return 1
    if args.selftest:
        return run_selftest(model, args.wav or None)
    log(f"openWakeWord bereit: {models_dir} (Schwelle {args.threshold:.2f})")
    return serve(model, args.threshold)


if __name__ == "__main__":
    raise SystemExit(main())
