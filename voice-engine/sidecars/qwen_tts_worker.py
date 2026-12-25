#!/usr/bin/env python3
"""FERRUM Voice Engine V04 optional Qwen3-TTS sidecar (JSON Lines on stdin/stdout).

Runs in its own virtual environment (~/.ferrum/voice-venv-v04) with PyTorch and
CUDA. It is spawned lazily by the Rust TTS router only in the QUALITY profile
when the VRAM guard allows it. The model is loaded on first synthesis and
unloaded on explicit `unload`/`shutdown` or after the idle timeout, so VRAM is
released for games or local LLMs (E05).

Protocol (one JSON request per line on stdin):
  {"id": 1, "op": "hello"}
  {"id": 2, "op": "load"}
  {"id": 3, "op": "synthesize", "text": "...", "out": "C:/.../out.wav",
   "speaker": "Ryan", "language": "German", "instruct": "..."}
  {"id": 4, "op": "unload"}
  {"id": 5, "op": "shutdown"}
Response: {"id": ..., "ok": true, "data": {...}} or {"id": ..., "ok": false, "error": {...}}
Library output is redirected to stderr so stdout stays valid protocol.
"""

from __future__ import annotations

import argparse
import json
import os
import sys
import threading
import time
import traceback
import wave
from pathlib import Path

PROTO = "ferrum.voice.worker.v1"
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
SAMPLE_RATE = 24000


def log(message: str) -> None:
    print(f"[ferrum-qwen-tts] {message}", file=sys.stderr, flush=True)


def write_wav_i16(path: str, samples, sample_rate: int) -> None:
    import numpy as np

    arr = np.clip(np.asarray(samples, dtype=np.float32).reshape(-1), -1.0, 1.0)
    pcm = (arr * 32767.0).astype("<i2")
    parent = os.path.dirname(os.path.abspath(path))
    if parent:
        os.makedirs(parent, exist_ok=True)
    with wave.open(path, "wb") as wf:
        wf.setnchannels(1)
        wf.setsampwidth(2)
        wf.setframerate(int(sample_rate))
        wf.writeframes(pcm.tobytes())


def gpu_stats() -> dict:
    try:
        import torch

        if not torch.cuda.is_available():
            return {"cuda": False}
        free, total = torch.cuda.mem_get_info(0)
        return {
            "cuda": True,
            "device": torch.cuda.get_device_name(0),
            "freeMb": round(free / 1048576.0, 1),
            "totalMb": round(total / 1048576.0, 1),
            "allocatedMb": round(torch.cuda.memory_allocated(0) / 1048576.0, 1),
            "reservedMb": round(torch.cuda.memory_reserved(0) / 1048576.0, 1),
        }
    except Exception as exc:  # noqa: BLE001
        return {"cuda": False, "error": str(exc)}


class QwenTtsWorker:
    def __init__(self, args: argparse.Namespace) -> None:
        self.args = args
        self.model_dir = Path(args.model_dir).expanduser()
        self.vram_fraction = float(args.vram_fraction)
        self.idle_unload_ms = max(0, int(args.idle_unload_ms))
        self.allow_cpu = bool(args.allow_cpu)
        self.model = None
        self.load_ms = None
        self.loaded_at = None
        self.last_used = 0.0
        self.lock = threading.Lock()
        self.stop_event = threading.Event()
        self.gpu_name = None
        self.supported_speakers: list[str] = []
        self._idle_thread: threading.Thread | None = None

    # ----------------------------------------------------------- model mgmt
    def _resolve_device(self) -> tuple[str, "object"]:
        import torch

        if torch.cuda.is_available():
            if self.gpu_name is None:
                self.gpu_name = torch.cuda.get_device_name(0)
            try:
                torch.cuda.set_per_process_memory_fraction(self.vram_fraction, 0)
            except Exception as exc:  # noqa: BLE001
                log(f"VRAM-Limit Hinweis: {exc}")
            return "cuda:0", torch.bfloat16
        if self.allow_cpu:
            return "cpu", torch.float32
        raise RuntimeError("CUDA nicht verfuegbar; Qwen3-TTS benoetigt die RTX-GPU (Profil QUALITY)")

    def _check_model_dir(self) -> None:
        required = [
            self.model_dir / "config.json",
            self.model_dir / "model.safetensors",
            self.model_dir / "speech_tokenizer" / "model.safetensors",
        ]
        missing = [str(p) for p in required if not p.is_file()]
        if missing:
            raise FileNotFoundError(f"Qwen3-TTS-Modell unvollstaendig, fehlt: {', '.join(missing)}")

    def load(self) -> dict:
        if self.model is not None:
            return {
                "loaded": True,
                "load_ms": self.load_ms,
                "speakers": self.supported_speakers,
                "gpu": gpu_stats(),
            }
        self._check_model_dir()
        import torch
        from qwen_tts import Qwen3TTSModel

        device, dtype = self._resolve_device()
        t0 = time.perf_counter()
        last_error: Exception | None = None
        for attn in ("sdpa", "eager"):
            try:
                model = Qwen3TTSModel.from_pretrained(
                    str(self.model_dir),
                    device_map=device,
                    dtype=dtype,
                    attn_implementation=attn,
                )
                last_error = None
                log(f"Modell geladen mit attn_implementation={attn}")
                break
            except Exception as exc:  # noqa: BLE001
                last_error = exc
                log(f"Laden mit {attn} fehlgeschlagen: {exc}")
        if last_error is not None:
            raise last_error
        self.model = model
        self.load_ms = round((time.perf_counter() - t0) * 1000.0, 1)
        self.loaded_at = time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())
        self.last_used = time.time()
        try:
            self.supported_speakers = sorted(str(s) for s in model.get_supported_speakers())
        except Exception:  # noqa: BLE001
            self.supported_speakers = []
        try:
            if torch.cuda.is_available():
                torch.cuda.synchronize()
        except Exception:  # noqa: BLE001
            pass
        log(
            f"Qwen3-TTS geladen in {self.load_ms} ms (device={device}, dtype={dtype}, "
            f"speakers={self.supported_speakers})"
        )
        self._ensure_idle_thread()
        return {
            "loaded": True,
            "load_ms": self.load_ms,
            "speakers": self.supported_speakers,
            "load_strategy": "sdpa/eager",
            "gpu": gpu_stats(),
        }

    def unload(self, reason: str = "explicit") -> dict:
        freed = {}
        if self.model is not None:
            before = gpu_stats()
            try:
                del self.model
            finally:
                self.model = None
            import gc

            gc.collect()
            try:
                import torch

                if torch.cuda.is_available():
                    torch.cuda.empty_cache()
                    torch.cuda.synchronize()
            except Exception as exc:  # noqa: BLE001
                log(f"CUDA-Bereinigung Hinweis: {exc}")
            after = gpu_stats()
            freed = {"before": before, "after": after}
            log(f"Qwen3-TTS entladen ({reason})")
        return {"loaded": False, "reason": reason, "freed": freed, "gpu": gpu_stats()}

    def _ensure_idle_thread(self) -> None:
        if self.idle_unload_ms <= 0 or self._idle_thread is not None:
            return

        def watch() -> None:
            while not self.stop_event.wait(1.0):
                if self.model is None:
                    continue
                if (time.time() - self.last_used) * 1000.0 < self.idle_unload_ms:
                    continue
                if not self.lock.acquire(blocking=False):
                    continue
                try:
                    if self.model is not None and (time.time() - self.last_used) * 1000.0 >= self.idle_unload_ms:
                        self.unload("idle_timeout")
                finally:
                    self.lock.release()

        self._idle_thread = threading.Thread(target=watch, name="qwen-idle-unload", daemon=True)
        self._idle_thread.start()

    # ------------------------------------------------------------ synthesis
    def synthesize(self, params: dict) -> dict:
        import numpy as np

        text = str(params.get("text", "")).strip()
        if not text:
            raise ValueError("leerer TTS-Text")
        out = params.get("out")
        if not out:
            raise ValueError("TTS-Zielpfad fehlt")
        speaker = str(params.get("speaker") or "Ryan")
        language = str(params.get("language") or "German")
        instruct = params.get("instruct") or None
        seed = params.get("seed")
        with self.lock:
            self.load()
            if seed is not None:
                try:
                    import torch

                    torch.manual_seed(int(seed))
                except Exception:  # noqa: BLE001
                    pass
            t0 = time.perf_counter()
            kwargs = {
                "do_sample": True,
                "top_k": 50,
                "top_p": 1.0,
                "temperature": 0.9,
                "repetition_penalty": 1.05,
                "max_new_tokens": 4096,
            }
            wavs, sample_rate = self.model.generate_custom_voice(
                text=text,
                speaker=speaker,
                language=language,
                instruct=instruct,
                non_streaming_mode=True,
                **kwargs,
            )
            if not wavs:
                raise RuntimeError("Qwen3-TTS lieferte kein Audio")
            try:
                import torch

                if torch.cuda.is_available():
                    torch.cuda.synchronize()
            except Exception:  # noqa: BLE001
                pass
            synth_ms = (time.perf_counter() - t0) * 1000.0
            self.last_used = time.time()
        audio = np.asarray(wavs[0], dtype=np.float32).reshape(-1)
        sample_rate = int(sample_rate or SAMPLE_RATE)
        write_wav_i16(out, audio, sample_rate)
        duration_ms = len(audio) * 1000.0 / max(1, sample_rate)
        return {
            "path": out,
            "provider": "qwen3-tts",
            "model": self.model_dir.name,
            "speaker": speaker,
            "language": language,
            "instruct_used": False,
            "sample_rate": sample_rate,
            "samples": int(len(audio)),
            "duration_ms": round(duration_ms, 1),
            "synth_ms": round(synth_ms, 1),
            "load_ms": self.load_ms,
            "gpu": gpu_stats(),
        }

    def hello(self) -> dict:
        import shutil

        executable = shutil.which("sox")
        return {
            "protocol": PROTO,
            "torch": _module_version("torch"),
            "qwen_tts": _module_version("qwen-tts"),
            "transformers": _module_version("transformers"),
            "model_dir": str(self.model_dir),
            "model_present": (self.model_dir / "config.json").is_file()
            and (self.model_dir / "model.safetensors").is_file(),
            "loaded": self.model is not None,
            "load_ms": self.load_ms,
            "vram_fraction": self.vram_fraction,
            "idle_unload_ms": self.idle_unload_ms,
            "allow_cpu": self.allow_cpu,
            "sox": executable,
            "gpu": gpu_stats(),
            "supported_speakers": self.supported_speakers,
            "note": "Qwen3-TTS 0.6B CustomVoice ignoriert instruct (Modellgroesse 0.6B); Sprache Deutsch ueber codec_language_id german.",
        }


def _module_version(name: str) -> str | None:
    try:
        from importlib.metadata import version

        return version(name)
    except Exception:  # noqa: BLE001
        return None


def send(obj: dict) -> None:
    data = json.dumps(obj, ensure_ascii=False, separators=(",", ":")).encode("utf-8") + b"\n"
    try:
        PROTO_OUT.write(data)
        PROTO_OUT.flush()
    except (BrokenPipeError, OSError):
        raise SystemExit(0)


def main() -> int:
    parser = argparse.ArgumentParser(description="FERRUM Qwen3-TTS sidecar")
    parser.add_argument("--model-dir", default="")
    parser.add_argument("--vram-fraction", type=float, default=0.45)
    parser.add_argument("--idle-unload-ms", type=int, default=300000)
    parser.add_argument("--allow-cpu", action="store_true")
    args = parser.parse_args()
    if not args.model_dir:
        _home = Path.home()
        args.model_dir = str(_home / ".ferrum" / "models" / "v04" / "qwen3-tts-0.6b")
    worker = QwenTtsWorker(args)
    try:
        for line in sys.stdin:
            line = line.strip()
            if not line:
                continue
            try:
                req = json.loads(line)
            except Exception as exc:  # noqa: BLE001
                send({"id": None, "ok": False, "error": {"code": "invalid_json", "message": str(exc)}})
                continue
            req_id = req.get("id")
            op = req.get("op")
            params = req if isinstance(req, dict) else {}
            try:
                if op == "hello":
                    data = worker.hello()
                elif op == "load":
                    with worker.lock:
                        data = worker.load()
                elif op == "synthesize":
                    data = worker.synthesize(params)
                elif op == "unload":
                    with worker.lock:
                        data = worker.unload("explicit")
                elif op == "shutdown":
                    worker.stop_event.set()
                    with worker.lock:
                        worker.unload("shutdown")
                    send({"id": req_id, "ok": True, "data": {"bye": True}})
                    return 0
                else:
                    raise ValueError(f"unbekannte Operation: {op}")
                send({"id": req_id, "ok": True, "data": data})
            except Exception as exc:  # noqa: BLE001
                traceback.print_exc(file=sys.stderr)
                send(
                    {
                        "id": req_id,
                        "ok": False,
                        "error": {
                            "code": f"{op}_failed" if op else "worker_error",
                            "message": f"{type(exc).__name__}: {exc}",
                        },
                    }
                )
    finally:
        worker.stop_event.set()
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
