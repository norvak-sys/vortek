#!/usr/bin/env python3
"""Persistent Kokoro-ONNX CPU sidecar for FERRUM Voice V05B-HF04.

Protocol: one JSON object per line on stdin/stdout. Library logs go to stderr.

  {"id":1,"op":"hello"}
  {"id":2,"op":"synthesize","out":"C:/.../out.wav","voice":"victoria",
   "speed":1.0,"text":"clean fallback text",
   "segments":[{"type":"ipa","value":"ˈʌpdeɪts","text":"Updates"},
               {"type":"text","value":" für "}, ...]}
  {"id":3,"op":"shutdown"}

Direct IPA segments are validated against the model token vocabulary (`tokens.txt`)
and code-switch markers `(en)`/`(de)` are always removed before synthesis. If a
segment or the whole IPA path fails, the worker cleanly falls back to text.
CPU only, no model download, no live audio output.
"""

from __future__ import annotations

import argparse
import json
import os
import re
import sys
import time
import traceback
import wave
from pathlib import Path

# Keep CPU usage bounded even before onnxruntime is imported.
os.environ.setdefault("CUDA_VISIBLE_DEVICES", "")
os.environ.setdefault("OMP_NUM_THREADS", "2")
os.environ.setdefault("OPENBLAS_NUM_THREADS", "2")
os.environ.setdefault("MKL_NUM_THREADS", "2")
os.environ.setdefault("NUMEXPR_NUM_THREADS", "2")
os.environ.setdefault("ONNX_PROVIDER", "CPUExecutionProvider")

PROTO_OUT = sys.stdout.buffer
sys.stdout = sys.stderr
try:
    sys.stdin.reconfigure(encoding="utf-8", errors="strict")
except Exception:
    pass
try:
    sys.stderr.reconfigure(encoding="utf-8", errors="replace")
except Exception:
    pass

# Only Kokoro code-switch markers (en)/(de) are markers; keep e.g. "(TV)".
MARKER_RE = re.compile(r"\((?:en|de)\)", re.IGNORECASE)
SAMPLE_RATE = 24000
VOICE_ALIASES = {
    "victoria": "victoria",
    "kokoro_victoria": "victoria",
    "victoria_kokoro": "victoria",
}


def log(message: str) -> None:
    print(f"[ferrum-kokoro] {message}", file=sys.stderr, flush=True)


def emit(payload: dict) -> None:
    line = json.dumps(payload, ensure_ascii=False, separators=(",", ":")) + "\n"
    PROTO_OUT.write(line.encode("utf-8"))
    PROTO_OUT.flush()


def strip_markers(text: str) -> tuple[str, int]:
    count = len(MARKER_RE.findall(text))
    return MARKER_RE.sub("", text), count


def write_wav_i16(path: str, samples, sample_rate: int) -> None:
    import numpy as np

    arr = np.clip(np.asarray(samples, dtype=np.float32), -1.0, 1.0)
    pcm = (arr * 32767.0).astype("<i2")
    parent = os.path.dirname(os.path.abspath(path))
    if parent:
        os.makedirs(parent, exist_ok=True)
    with wave.open(path, "wb") as wf:
        wf.setnchannels(1)
        wf.setsampwidth(2)
        wf.setframerate(int(sample_rate))
        wf.writeframes(pcm.tobytes())


class KokoroEngine:
    def __init__(self, model_dir: Path, threads: int = 2) -> None:
        self.model_dir = model_dir
        self.threads = max(1, min(8, int(threads)))
        self.kokoro = None
        self.vocab: dict[str, int] = {}
        self.sample_rate = SAMPLE_RATE
        self.model_path = model_dir / "model.int8.onnx"
        if not self.model_path.is_file():
            alt = model_dir / "model.onnx"
            if alt.is_file():
                self.model_path = alt
        self.voices_path = model_dir / "voices-victoria.npz"
        if not self.voices_path.is_file():
            alt = model_dir / "voices.npz"
            if alt.is_file():
                self.voices_path = alt
        self.tokens_path = model_dir / "tokens.txt"
        self.load_ms = 0.0

    def load(self) -> None:
        if self.kokoro is not None:
            return
        if not self.model_path.is_file():
            raise FileNotFoundError(f"Kokoro-Modell fehlt: {self.model_path}")
        if not self.voices_path.is_file():
            raise FileNotFoundError(f"Kokoro-Stimmen fehlen: {self.voices_path}")
        import onnxruntime as ort
        from kokoro_onnx import Kokoro

        t0 = time.perf_counter()
        # HF04: cap ONNX Runtime threads explicitly. kokoro_onnx's default
        # create_session() uses ORT defaults (all cores on this machine), which
        # would compete with gaming/desktop work despite --threads 2.
        opts = ort.SessionOptions()
        opts.intra_op_num_threads = self.threads
        opts.inter_op_num_threads = 1
        opts.execution_mode = ort.ExecutionMode.ORT_SEQUENTIAL
        opts.graph_optimization_level = ort.GraphOptimizationLevel.ORT_ENABLE_ALL
        session = ort.InferenceSession(
            str(self.model_path),
            sess_options=opts,
            providers=["CPUExecutionProvider"],
        )
        try:
            kokoro = Kokoro.__new__(Kokoro)
            kokoro._setup(session, str(self.model_path), str(self.voices_path), None, None)
        except Exception as exc:  # noqa: BLE001
            # Version guard: if the private setup hook changes in a future
            # kokoro-onnx release, fall back to the public constructor.
            log(f"Kokoro._setup nicht verfuegbar ({exc}); nutze oeffentliche API ohne Thread-Deckel")
            kokoro = Kokoro(str(self.model_path), str(self.voices_path))
        self.kokoro = kokoro
        self.vocab = dict(self.kokoro.tokenizer.vocab)
        self.load_ms = (time.perf_counter() - t0) * 1000.0
        log(
            f"Kokoro geladen: {self.model_path.name} / {self.voices_path.name} "
            f"({self.load_ms:.0f} ms, {len(self.vocab)} Symbole, Threads {self.threads}, CPU)"
        )

    def voice_name(self, voice: str) -> str:
        name = VOICE_ALIASES.get((voice or "").strip().lower(), (voice or "victoria").strip())
        if self.kokoro is not None and name not in self.kokoro.voices:
            raise ValueError(f"Kokoro-Stimme nicht gefunden: {name}")
        return name

    def known_phonemes(self, phonemes: str) -> tuple[str, list[str]]:
        unsupported = sorted(
            {c for c in phonemes if c not in self.vocab and not c.isspace()}
        )
        return phonemes, unsupported

    def phonemize_text(self, text: str) -> tuple[str, int, list[str]]:
        clean, removed = strip_markers(text)
        clean = " ".join(clean.split())
        if not clean:
            return "", removed, []
        assert self.kokoro is not None
        raw = self.kokoro.tokenizer.phonemize(clean, "de")
        raw, removed2 = strip_markers(raw)
        raw = raw.replace("ʏ", "y")
        raw = " ".join(raw.split())
        if not raw:
            return "", removed + removed2, []
        _, unsupported = self.known_phonemes(raw)
        return raw, removed + removed2, unsupported

    def synthesize(self, req: dict) -> dict:
        self.load()
        assert self.kokoro is not None
        out_path = str(req.get("out") or "").strip()
        if not out_path:
            raise ValueError("out-Pfad fehlt")
        voice = self.voice_name(str(req.get("voice") or "victoria"))
        try:
            speed = float(req.get("speed", 1.0))
        except (TypeError, ValueError):
            speed = 1.0
        speed = max(0.5, min(2.0, speed))
        fallback_text = str(req.get("text") or "")
        segments = req.get("segments") or []
        if not isinstance(segments, list):
            segments = []
        markers_removed = 0
        dropped_chars: list[str] = []
        fallback_reason = None
        used_ipa = False
        ipa_segments = 0
        parts: list[str] = []
        ok = True
        if segments:
            for seg in segments:
                if not isinstance(seg, dict):
                    continue
                kind = str(seg.get("type") or "text").lower()
                value = str(seg.get("value") or "")
                if kind == "ipa":
                    ipa = value.strip()
                    ipa = MARKER_RE.sub("", ipa).replace("ʏ", "y")
                    if ipa and all(c in self.vocab or c == " " for c in ipa):
                        parts.append(ipa)
                        used_ipa = True
                        ipa_segments += 1
                    else:
                        fallback_reason = "ipa_segment_fallback_text"
                        fb = str(seg.get("text") or fallback_text)
                        ph, rem, unsupported = self.phonemize_text(fb)
                        markers_removed += rem
                        dropped_chars.extend(unsupported)
                        if not ph:
                            ok = False
                            break
                        parts.append(ph)
                else:
                    ph, rem, unsupported = self.phonemize_text(value)
                    markers_removed += rem
                    dropped_chars.extend(unsupported)
                    if not ph:
                        # Pure punctuation/whitespace is allowed to disappear.
                        if any(ch.isalnum() for ch in value):
                            ok = False
                            fallback_reason = "text_segment_phonemize_failed"
                            break
                    else:
                        parts.append(ph)
        phonemes = ""
        if ok and parts:
            phonemes = " ".join(" ".join(parts).split())
        if not phonemes:
            # Clean fallback: text path with markers stripped + espeak-de.
            clean, rem = strip_markers(fallback_text)
            markers_removed += rem
            if not clean.strip():
                clean = " ".join(
                    str(seg.get("text") or seg.get("value") or "")
                    for seg in segments
                    if isinstance(seg, dict)
                )
                clean, rem = strip_markers(clean)
                markers_removed += rem
            ph, rem, unsupported = self.phonemize_text(clean)
            markers_removed += rem
            dropped_chars.extend(unsupported)
            if not ph:
                raise ValueError("Kokoro-Textpfad erzeugte keine Phoneme")
            phonemes = ph
            used_ipa = False
            fallback_reason = fallback_reason or "text_fallback"
        _, unsupported = self.known_phonemes(phonemes)
        if unsupported:
            raise ValueError(
                "Phoneme enthalten nicht unterstuetzte Kokoro-Symbole: "
                + " ".join(repr(c) for c in unsupported)
            )
        t0 = time.perf_counter()
        audio, sample_rate = self.kokoro.create(
            phonemes,
            voice=voice,
            speed=speed,
            lang="de",
            is_phonemes=True,
        )
        synth_ms = (time.perf_counter() - t0) * 1000.0
        audio = audio.astype("float32")
        write_wav_i16(out_path, audio, sample_rate)
        duration_ms = len(audio) * 1000.0 / max(1, int(sample_rate))
        return {
            "duration_ms": round(duration_ms, 2),
            "sample_rate": int(sample_rate),
            "voice": voice,
            "speed": speed,
            "phonemes": phonemes,
            "used_ipa": used_ipa,
            "ipa_segments": ipa_segments,
            "fallback_reason": fallback_reason,
            "markers_removed": markers_removed,
            "dropped_chars": "".join(sorted(set(dropped_chars))),
            "synth_ms": round(synth_ms, 2),
            "cpu_threads": self.threads,
            "device": "cpu",
        }


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--model-dir", required=True)
    parser.add_argument("--threads", type=int, default=2)
    args = parser.parse_args()
    engine = KokoroEngine(Path(args.model_dir), threads=args.threads)
    log(f"Worker bereit (Modell wird beim ersten Bedarf geladen): {args.model_dir}")
    for line in sys.stdin:
        line = line.strip()
        if not line:
            continue
        try:
            req = json.loads(line)
        except Exception as exc:
            log(f"ungueltige Anfrage: {exc}")
            continue
        req_id = req.get("id")
        op = req.get("op")
        try:
            if op == "hello":
                # Do not load the model in hello; the router warms it explicitly.
                data = {
                    "proto": "ferrum.kokoro.worker.v1",
                    "device": "cpu",
                    "threads": engine.threads,
                    "model_path": str(engine.model_path),
                    "voices_path": str(engine.voices_path),
                    "voices": ["victoria"],
                    "sample_rate": SAMPLE_RATE,
                    "speed_supported": True,
                    "ipa_supported": True,
                    "language": "de",
                    "loaded": engine.kokoro is not None,
                }
            elif op == "load":
                t0 = time.perf_counter()
                engine.load()
                data = {
                    "loaded": True,
                    "load_ms": round(engine.load_ms, 2),
                    "vocab_size": len(engine.vocab),
                }
            elif op == "synthesize":
                data = engine.synthesize(req)
            elif op == "shutdown":
                emit({"id": req_id, "ok": True, "data": {"bye": True}})
                break
            else:
                raise ValueError(f"unbekannte Operation: {op}")
            emit({"id": req_id, "ok": True, "data": data})
        except Exception as exc:
            log(f"Fehler bei {op}: {exc}\n{traceback.format_exc()}")
            emit({"id": req_id, "ok": False, "error": {"code": f"{op}_failed", "message": str(exc)}})


if __name__ == "__main__":
    main()
