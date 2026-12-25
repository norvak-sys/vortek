#!/usr/bin/env python3
"""Line-JSON sidecar for OmniVoice PyTorch (CUDA or CPU).

Runs with the existing read-only VoiceStudio runtime interpreter
(.venv/Scripts/python.exe) and loads the already-cached k2-fsa/OmniVoice
checkpoint from its local snapshot path. No Hub download, no writes to the
VoiceStudio installation. One model instance stays resident per process.
"""

from __future__ import annotations

import argparse
import json
import os
import sys
import time
import traceback
import wave
from pathlib import Path
from typing import Any

import numpy as np


def emit(obj: dict[str, Any]) -> None:
    sys.stdout.write(json.dumps(obj, ensure_ascii=False) + "\n")
    sys.stdout.flush()


def gpu_snapshot(torch) -> dict[str, Any]:
    if not torch.cuda.is_available():
        return {"cuda": False}
    free_b, total_b = torch.cuda.mem_get_info()
    return {
        "cuda": True,
        "device": torch.cuda.get_device_name(0),
        "allocated_mb": round(torch.cuda.memory_allocated() / 1048576.0, 1),
        "reserved_mb": round(torch.cuda.memory_reserved() / 1048576.0, 1),
        "peak_allocated_mb": round(torch.cuda.max_memory_allocated() / 1048576.0, 1),
        "peak_reserved_mb": round(torch.cuda.max_memory_reserved() / 1048576.0, 1),
        "free_mb": round(free_b / 1048576.0, 1),
        "total_mb": round(total_b / 1048576.0, 1),
    }


def write_wav(path: Path, audio: np.ndarray, sr: int) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    pcm = (np.clip(audio, -1.0, 1.0) * 32767.0).astype("<i2")
    with wave.open(str(path), "wb") as wf:
        wf.setnchannels(1)
        wf.setsampwidth(2)
        wf.setframerate(int(sr))
        wf.writeframes(pcm.tobytes())


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--model-dir", required=True)
    ap.add_argument("--device", default="cuda", choices=["cuda", "cpu"])
    ap.add_argument("--dtype", default="float16")
    ap.add_argument("--ref-audio", default="")
    ap.add_argument("--ref-text", default="")
    args = ap.parse_args()

    emit({"type": "spawned", "pid": os.getpid(), "python": sys.version.split()[0]})
    model = None
    prompt = None
    torch_mod = None
    sampling_rate = 24000

    for line in sys.stdin:
        line = line.strip()
        if not line:
            continue
        try:
            req = json.loads(line)
        except Exception as exc:  # noqa: BLE001
            emit({"ok": False, "error": f"bad json: {exc}"})
            continue
        rid = req.get("id")
        op = req.get("op")
        try:
            if op == "ping":
                emit({"id": rid, "ok": True, "pong": True})
            elif op == "load":
                t_all = time.perf_counter()
                t0 = time.perf_counter()
                import torch

                torch_mod = torch
                t_import_torch = time.perf_counter()
                from omnivoice import OmniVoice

                t_import_omnivoice = time.perf_counter()
                if torch.cuda.is_available():
                    torch.cuda.init()
                    torch.cuda.reset_peak_memory_stats()
                device_map = "cuda:0" if args.device == "cuda" else "cpu"
                dtype_name = args.dtype if args.device == "cuda" else "float32"
                dtype = getattr(torch, dtype_name)
                if torch.cuda.is_available():
                    torch.cuda.reset_peak_memory_stats()
                model = OmniVoice.from_pretrained(
                    args.model_dir,
                    device_map=device_map,
                    dtype=dtype,
                    load_asr=False,
                )
                if torch.cuda.is_available():
                    torch.cuda.synchronize()
                t_loaded = time.perf_counter()
                sampling_rate = int(
                    getattr(model, "sampling_rate", 24000)
                    or getattr(getattr(model, "audio_tokenizer", None), "sampling_rate", 24000)
                    or 24000
                )
                emit(
                    {
                        "id": rid,
                        "ok": True,
                        "load": {
                            "total_ms": round((t_loaded - t_all) * 1000.0, 1),
                            "import_torch_ms": round((t_import_torch - t0) * 1000.0, 1),
                            "import_omnivoice_ms": round((t_import_omnivoice - t_import_torch) * 1000.0, 1),
                            "model_load_ms": round((t_loaded - t_import_omnivoice) * 1000.0, 1),
                            "torch": torch.__version__,
                            "cuda_version": torch.version.cuda,
                            "device": args.device,
                            "dtype": dtype_name,
                            "device_name": torch.cuda.get_device_name(0) if torch.cuda.is_available() else "CPU",
                            "sample_rate": sampling_rate,
                            "gpu_idle": gpu_snapshot(torch),
                        },
                    }
                )
            elif op == "prepare_voice":
                assert model is not None and torch_mod is not None
                if torch_mod.cuda.is_available():
                    torch_mod.cuda.reset_peak_memory_stats()
                ref_audio = req.get("ref_audio") or args.ref_audio
                ref_text = req.get("ref_text") or args.ref_text
                t0 = time.perf_counter()
                prompt = model.create_voice_clone_prompt(
                    ref_audio=ref_audio,
                    ref_text=ref_text,
                    preprocess_prompt=bool(req.get("preprocess_prompt", True)),
                )
                if torch_mod.cuda.is_available():
                    torch_mod.cuda.synchronize()
                t1 = time.perf_counter()
                emit(
                    {
                        "id": rid,
                        "ok": True,
                        "prepare_voice": {
                            "ms": round((t1 - t0) * 1000.0, 1),
                            "ref_audio": ref_audio,
                            "ref_text_chars": len(ref_text or ""),
                            "prompt_type": type(prompt).__name__,
                            "gpu": gpu_snapshot(torch_mod),
                        },
                    }
                )
            elif op == "synth":
                assert model is not None and torch_mod is not None
                if torch_mod.cuda.is_available():
                    torch_mod.cuda.reset_peak_memory_stats()
                text = req["text"]
                instruct = req.get("instruct") or None
                language = req.get("language") or "German"
                seed = req.get("seed")
                use_prompt = bool(req.get("use_prompt", True))
                kwargs: dict[str, Any] = {
                    "text": text,
                    "language": language,
                    "seed": int(seed) if seed is not None else None,
                }
                if instruct:
                    kwargs["instruct"] = instruct
                if use_prompt and prompt is not None:
                    kwargs["voice_clone_prompt"] = prompt
                elif use_prompt and req.get("ref_audio"):
                    kwargs["ref_audio"] = req["ref_audio"]
                    kwargs["ref_text"] = req.get("ref_text") or None
                t0 = time.perf_counter()
                audios = model.generate(**kwargs)
                if torch_mod.cuda.is_available():
                    torch_mod.cuda.synchronize()
                t_gen = time.perf_counter()
                audio = audios[0].detach().float().cpu().numpy().reshape(-1)
                t_cpu = time.perf_counter()
                # Leading silence inside the generated waveform (20 ms frames).
                frame = max(1, int(0.020 * sampling_rate))
                hop = max(1, int(0.010 * sampling_rate))
                lead_ms = None
                if audio.size:
                    starts = np.arange(0, max(1, audio.size - frame + 1), hop)
                    fr = np.sqrt(
                        np.array(
                            [np.mean(audio[s : s + frame].astype(np.float64) ** 2) for s in starts],
                            dtype=np.float64,
                        )
                    )
                    thresh = max(10 ** (-45 / 20), float(fr.max()) * 0.03) if fr.size else 0.0
                    active = np.where(fr >= thresh)[0]
                    if active.size:
                        lead_ms = round(int(starts[int(active[0])]) * 1000.0 / sampling_rate, 1)
                out_path = req.get("out")
                if out_path:
                    write_wav(Path(out_path), audio, sampling_rate)
                t_saved = time.perf_counter()
                audio_ms = round(len(audio) * 1000.0 / sampling_rate, 1)
                emit(
                    {
                        "id": rid,
                        "ok": True,
                        "synth": {
                            "core_ms": round((t_gen - t0) * 1000.0, 1),
                            "cpu_transfer_ms": round((t_cpu - t_gen) * 1000.0, 1),
                            "save_ms": round((t_saved - t_cpu) * 1000.0, 1),
                            "total_ms": round((t_saved - t0) * 1000.0, 1),
                            "audio_duration_ms": audio_ms,
                            "rtf": round((t_saved - t0) * 1000.0 / audio_ms, 4) if audio_ms else None,
                            "samples": int(audio.size),
                            "sample_rate": sampling_rate,
                            "pcm_leading_silence_ms": lead_ms,
                            "first_generated_frame_ms": round((t_gen - t0) * 1000.0, 1),
                            "first_audible_estimate_ms": round(
                                (t_saved - t0) * 1000.0 + (lead_ms or 0.0) + 40.0, 1
                            ),
                            "out": out_path,
                            "gpu": gpu_snapshot(torch_mod),
                        },
                    }
                )
            elif op == "shutdown":
                emit({"id": rid, "ok": True, "bye": True})
                break
            else:
                emit({"id": rid, "ok": False, "error": f"unknown op {op!r}"})
        except Exception as exc:  # noqa: BLE001
            traceback.print_exc(file=sys.stderr)
            emit(
                {
                    "id": rid,
                    "ok": False,
                    "error": f"{type(exc).__name__}: {exc}",
                    "gpu": gpu_snapshot(torch_mod) if torch_mod is not None else {},
                }
            )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
