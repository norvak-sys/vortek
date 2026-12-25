#!/usr/bin/env python3
"""FERRUM Voice Engine V01 local sidecar (JSON Lines on stdin/stdout).

STT: sherpa-onnx OfflineRecognizer (NeMo FastConformer German transducer, int8).
TTS: piper-tts (OHF-Voice/piper1-gpl, GPL-3.0-or-later) in a separate process.
VAD: optional Silero VAD file scan via sherpa-onnx for reference measurements.

Protocol: one JSON request per line on stdin:
  {"id": 1, "op": "hello"}
  {"id": 2, "op": "transcribe", "wav": "C:/.../utt.wav", "language": "de"}
  {"id": 3, "op": "synthesize", "text": "Hallo.", "out": "C:/.../out.wav", "speed": 1.0}
  {"id": 4, "op": "vad_scan", "wav": "C:/.../de.wav"}
  {"id": 5, "op": "voiceid_status", "model": "...", "profile": "..."}
  {"id": 6, "op": "voiceid_enroll", "wav": "...", "model": "...", "profile": "..."}
  {"id": 7, "op": "voiceid_verify", "wav": "...", "model": "...", "profile": "...", "threshold": 0.5}
  {"id": 8, "op": "voiceid_delete", "profile": "..."}
  {"id": 9, "op": "shutdown"}
Response: one JSON object per line on stdout: {"id": ..., "ok": true, "data": {...}}
Library output is redirected to stderr so stdout stays valid protocol.
"""

from __future__ import annotations

import argparse
import glob
import json
import os
import sys
import time
import traceback
import wave
from pathlib import Path

PROTO = "ferrum.voice.worker.v1"
# Protocol streams are always UTF-8, independent of the Windows console codepage.
# (HF01: JSON with German umlauts was written as cp1252 and broke the Rust reader.)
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
    print(f"[ferrum-voice-sidecar] {message}", file=sys.stderr, flush=True)


def confidence(result) -> dict | None:
    """Token-Logwahrscheinlichkeiten der Erkennung als Mittel und Minimum; ohne Werte `None`."""
    values = [float(v) for v in (getattr(result, "ys_log_probs", None) or [])]
    if not values:
        return None
    return {"mean": round(sum(values) / len(values), 2), "min": round(min(values), 2), "tokens": len(values)}


def read_wav(path: str) -> tuple[int, "list[float]"]:
    import numpy as np

    with wave.open(path, "rb") as wf:
        channels = wf.getnchannels()
        width = wf.getsampwidth()
        rate = wf.getframerate()
        frames = wf.readframes(wf.getnframes())
    if width == 2:
        arr = np.frombuffer(frames, dtype=np.int16).astype(np.float32) / 32768.0
    elif width == 4:
        arr = np.frombuffer(frames, dtype=np.int32).astype(np.float32) / 2147483648.0
    elif width == 1:
        arr = (np.frombuffer(frames, dtype=np.uint8).astype(np.float32) - 128.0) / 128.0
    else:
        raise ValueError(f"nicht unterstuetzte WAV-Samplebreite: {width} Byte")
    if channels > 1:
        arr = arr.reshape(-1, channels).mean(axis=1)
    return rate, arr.astype(np.float32)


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


class LocalVoice:
    def __init__(self, args: argparse.Namespace) -> None:
        self.args = args
        self.threads = max(1, int(args.threads))
        self.stt_dir = Path(args.stt_dir).expanduser() if args.stt_dir else None
        self.tts_dir = Path(args.tts_dir).expanduser() if args.tts_dir else None
        self.canora_dir = Path(args.canora_dir).expanduser() if getattr(args, "canora_dir", "") else None
        self.piper_voices: dict = {}
        self.canora_models: dict = {}
        self.vad_model = Path(args.vad_model).expanduser() if args.vad_model else None
        self.recognizer = None
        self.tts = None
        self.stt_model = None
        self.tts_model = None
        self.stt_load_ms = None
        self.tts_load_ms = None
        self.vad = None
        self.voiceid_model = Path(args.voiceid_model).expanduser() if getattr(args, "voiceid_model", "") else None
        self.voice_profile = Path(args.voice_profile).expanduser() if getattr(args, "voice_profile", "") else None
        self.voiceid = None
        self.voiceid_dim = None
        self.voiceid_load_ms = None

    def _find_one(self, root: Path, pattern: str) -> Path:
        matches = sorted(root.rglob(pattern))
        if not matches:
            raise FileNotFoundError(f"keine Datei fuer Muster {pattern} unter {root}")
        return matches[0]

    def load_stt(self) -> None:
        if self.recognizer is not None:
            return
        if not self.stt_dir or not self.stt_dir.exists():
            raise FileNotFoundError(f"STT-Modellordner fehlt: {self.stt_dir}")
        import sherpa_onnx

        tokens = self._find_one(self.stt_dir, "tokens.txt")
        model_dir = tokens.parent
        encoder = self._find_one(model_dir, "encoder*.onnx")
        decoder = self._find_one(model_dir, "decoder*.onnx")
        joiner = self._find_one(model_dir, "joiner*.onnx")
        self.stt_model = model_dir.name
        t0 = time.perf_counter()
        kwargs = dict(
            encoder=str(encoder),
            decoder=str(decoder),
            joiner=str(joiner),
            tokens=str(tokens),
            num_threads=self.threads,
            sample_rate=16000,
            feature_dim=80,
            decoding_method="greedy_search",
            provider="cpu",
            model_type="nemo_transducer",
        )
        self.recognizer = sherpa_onnx.OfflineRecognizer.from_transducer(**kwargs)
        self.stt_load_ms = round((time.perf_counter() - t0) * 1000.0, 1)
        log(f"STT geladen: {self.stt_model} in {self.stt_load_ms} ms")

    def load_tts(self) -> None:
        if self.tts is not None:
            return
        if not self.tts_dir or not self.tts_dir.exists():
            raise FileNotFoundError(f"TTS-Modellordner fehlt: {self.tts_dir}")
        try:
            from piper_tts import PiperVoice, SynthesisConfig
        except Exception:  # pragma: no cover - older package layout
            from piper import PiperVoice, SynthesisConfig  # type: ignore

        onnx = self._find_one(self.tts_dir, "*.onnx")
        config_json = onnx.with_suffix(onnx.suffix + ".json")
        if not config_json.is_file():
            candidates = sorted(self.tts_dir.rglob("*.onnx.json"))
            if not candidates:
                raise FileNotFoundError(f"keine .onnx.json unter {self.tts_dir}")
            config_json = candidates[0]
        self.tts_model = onnx.stem
        t0 = time.perf_counter()
        self.tts = PiperVoice.load(str(onnx), config_path=str(config_json))
        self.SynthesisConfig = SynthesisConfig
        self.tts_load_ms = round((time.perf_counter() - t0) * 1000.0, 1)
        log(f"TTS geladen: {self.tts_model} ({self.tts.config.sample_rate} Hz) in {self.tts_load_ms} ms")

    def transcribe(self, params: dict) -> dict:
        import numpy as np

        self.load_stt()
        wav = params.get("wav")
        if not wav or not os.path.isfile(wav):
            raise FileNotFoundError(f"WAV fehlt: {wav}")
        rate, samples = read_wav(wav)
        stream = self.recognizer.create_stream()
        stream.accept_waveform(rate, samples)
        t0 = time.perf_counter()
        self.recognizer.decode_stream(stream)
        infer_ms = (time.perf_counter() - t0) * 1000.0
        text = (stream.result.text or "").strip()
        score = confidence(stream.result)
        if score:   # Grundlage fuer eine spaetere Rueckfrage-Schwelle; bewusst ohne erkannten Text
            log(f"STT confidence mean={score['mean']} min={score['min']} tokens={score['tokens']}")
        return {
            "text": text,
            "language": params.get("language", "de"),
            "provider": "sherpa-onnx",
            "model": self.stt_model,
            "audio_ms": round(len(samples) * 1000.0 / max(1, rate), 1),
            "infer_ms": round(infer_ms, 1),
            "durations": [round(float(x), 1) for x in (stream.result.timestamps or [])][:8],
        }

    def _load_piper_model(self, onnx: Path):
        key = str(onnx)
        if key in self.piper_voices:
            return self.piper_voices[key]
        try:
            from piper_tts import PiperVoice, SynthesisConfig
        except Exception:  # pragma: no cover - older package layout
            from piper import PiperVoice, SynthesisConfig  # type: ignore
        if not onnx.is_file():
            raise FileNotFoundError(f"Piper-Modell fehlt: {onnx}")
        config_json = Path(str(onnx) + ".json")
        if not config_json.is_file():
            candidates = sorted(onnx.parent.glob("*.onnx.json"))
            if not candidates:
                raise FileNotFoundError(f"keine .onnx.json fuer {onnx}")
            config_json = candidates[0]
        t0 = time.perf_counter()
        voice = PiperVoice.load(str(onnx), config_path=str(config_json))
        load_ms = (time.perf_counter() - t0) * 1000.0
        self.piper_voices[key] = (voice, SynthesisConfig, load_ms)
        self.tts = voice
        self.SynthesisConfig = SynthesisConfig
        self.tts_model = onnx.stem
        self.tts_load_ms = round(load_ms, 1)
        log(f"Piper-Modell geladen: {onnx.name} ({voice.config.sample_rate} Hz) in {self.tts_load_ms} ms")
        return self.piper_voices[key]

    def _load_canora(self, canora_dir: Path) -> dict:
        key = str(canora_dir)
        if key in self.canora_models:
            return self.canora_models[key]
        import onnxruntime as ort

        model_path = canora_dir / "model_quantized.onnx"
        if not model_path.is_file():
            raise FileNotFoundError(f"Canora-Modell fehlt: {model_path}")
        if str(canora_dir) not in sys.path:
            sys.path.insert(0, str(canora_dir))
        import g2p_de
        from piper_tts import espeakbridge
        from piper_tts.phonemize_espeak import ESPEAK_LOCK

        t0 = time.perf_counter()
        try:
            espeak_data = Path(espeakbridge.__file__).resolve().parent / "espeak-ng-data"
            if espeak_data.is_dir():
                espeakbridge.initialize(str(espeak_data))
        except Exception as exc:  # noqa: BLE001
            log(f"espeakbridge initialize Hinweis: {exc}")
        if not getattr(g2p_de, "_ferrum_bridged", False):
            class BridgeEspeak:
                """Drop-in for g2p_de.Espeak using piper-tts' bundled espeak-ng bridge."""

                def __init__(self, voice: str):
                    self.voice = voice

                def __call__(self, chunks: list[str]) -> list[str]:
                    out = []
                    with ESPEAK_LOCK:
                        espeakbridge.set_voice(self.voice)
                        for chunk in chunks:
                            parts = []
                            for phonemes, terminator, end_of_sentence in espeakbridge.get_phonemes(chunk):
                                parts.append(phonemes + terminator + ("" if end_of_sentence else " "))
                            out.append("".join(parts).strip())
                    return out

            g2p_de.Espeak = BridgeEspeak
            g2p_de._ferrum_bridged = True
        g2p = g2p_de.GermanG2P()
        config = json.loads((canora_dir / "config.json").read_text(encoding="utf-8"))
        opts = ort.SessionOptions()
        opts.intra_op_num_threads = self.threads
        opts.inter_op_num_threads = 1
        session = ort.InferenceSession(str(model_path), opts, providers=["CPUExecutionProvider"])
        load_ms = (time.perf_counter() - t0) * 1000.0
        entry = {
            "dir": canora_dir,
            "g2p": g2p,
            "vocab": config["vocab"],
            "session": session,
            "voices": {},
            "load_ms": round(load_ms, 1),
        }
        self.canora_models[key] = entry
        log(f"Canora German geladen: {model_path.name} (24 kHz, ONNX int8) in {entry['load_ms']} ms")
        return entry

    def _synthesize_canora(self, params: dict, text: str, out: str, speed: float) -> dict:
        import numpy as np

        model_value = params.get("model_path") or self.canora_dir
        if not model_value:
            raise ValueError("Canora-Modellordner fehlt")
        canora_dir = Path(model_value).expanduser()
        if canora_dir.is_file():
            canora_dir = canora_dir.parent
        entry = self._load_canora(canora_dir)
        voice = str(params.get("voice") or params.get("voice_profile") or "jonas").lower()
        if voice.startswith("canora_"):
            voice = voice.split("_", 1)[1]
        if voice not in ("lena", "jonas"):
            voice = "jonas"
        voices = entry["voices"]
        if voice not in voices:
            path = canora_dir / "voices" / f"{voice}.bin"
            if not path.is_file():
                raise FileNotFoundError(f"Canora-Stimmdatei fehlt: {path}")
            voices[voice] = np.frombuffer(path.read_bytes(), dtype="<f4").reshape(510, 256)
        style_all = voices[voice]
        t0 = time.perf_counter()
        phonemes, _ = entry["g2p"](text)
        ids = [0] + [entry["vocab"][p] for p in phonemes if p in entry["vocab"]] + [0]
        if len(ids) <= 2:
            raise RuntimeError("Canora G2P lieferte keine verwertbaren Phoneme")
        audio = entry["session"].run(
            None,
            {
                "input_ids": np.array([ids], dtype=np.int64),
                "style": style_all[min(len(phonemes), 509)][None, :],
                "speed": np.array([speed], dtype=np.float32),
            },
        )[0].reshape(-1).astype(np.float32)
        synth_ms = (time.perf_counter() - t0) * 1000.0
        sample_rate = 24000
        write_wav_i16(out, audio, sample_rate)
        duration_ms = len(audio) * 1000.0 / sample_rate
        return {
            "path": out,
            "provider": "canora-german",
            "model": "model_quantized.onnx",
            "voice": voice,
            "sample_rate": sample_rate,
            "samples": int(len(audio)),
            "duration_ms": round(duration_ms, 1),
            "synth_ms": round(synth_ms, 1),
        }

    def synthesize(self, params: dict) -> dict:
        import numpy as np

        text = str(params.get("text", "")).strip()
        if not text:
            raise ValueError("leerer TTS-Text")
        out = params.get("out")
        if not out:
            raise ValueError("TTS-Zielpfad fehlt")
        speed = float(params.get("speed", 1.0) or 1.0)
        speed = min(2.0, max(0.5, speed))
        engine = str(params.get("engine", "piper") or "piper").lower()
        model_path = params.get("model_path")
        if engine == "canora":
            return self._synthesize_canora(params, text, out, speed)

        if model_path:
            voice, SynthesisConfig, _load_ms = self._load_piper_model(Path(model_path).expanduser())
        else:
            self.load_tts()
            voice, SynthesisConfig = self.tts, self.SynthesisConfig
        speaker = params.get("speaker_id")
        speaker = int(speaker) if speaker is not None else None
        syn = SynthesisConfig(
            speaker_id=speaker,
            length_scale=1.0 / speed,
            normalize_audio=True,
        )
        t0 = time.perf_counter()
        pcm_parts = []
        for chunk in voice.synthesize(text, syn_config=syn):
            pcm_parts.append(np.frombuffer(chunk.audio_int16_bytes, dtype=np.int16))
        synth_ms = (time.perf_counter() - t0) * 1000.0
        if not pcm_parts:
            raise RuntimeError("Piper lieferte kein Audio")
        pcm = np.concatenate(pcm_parts)
        sample_rate = int(voice.config.sample_rate)
        write_wav_i16(out, pcm.astype(np.float32) / 32768.0, sample_rate)
        duration_ms = len(pcm) * 1000.0 / max(1, sample_rate)
        return {
            "path": out,
            "provider": "piper-tts",
            "model": self.tts_model,
            "sample_rate": sample_rate,
            "samples": int(len(pcm)),
            "duration_ms": round(duration_ms, 1),
            "synth_ms": round(synth_ms, 1),
        }

    def load_vad(self) -> None:
        if self.vad is not None:
            return
        if not self.vad_model or not self.vad_model.is_file():
            raise FileNotFoundError(f"Silero-VAD-Modell fehlt: {self.vad_model}")
        import sherpa_onnx

        cfg = sherpa_onnx.VadModelConfig()
        cfg.silero_vad = sherpa_onnx.SileroVadModelConfig(
            model=str(self.vad_model),
            threshold=0.5,
            min_silence_duration=0.35,
            min_speech_duration=0.1,
            window_size=512,
            max_speech_duration=20,
        )
        cfg.sample_rate = 16000
        cfg.num_threads = 1
        cfg.provider = "cpu"
        cfg.debug = False
        self.vad = sherpa_onnx.VoiceActivityDetector(cfg, buffer_size_in_seconds=30)

    def vad_scan(self, params: dict) -> dict:
        import numpy as np

        wav = params.get("wav")
        if not wav or not os.path.isfile(wav):
            raise FileNotFoundError(f"WAV fehlt: {wav}")
        ctx = _vad_context(wav)
        self.load_vad()
        self.vad.reset()
        t0 = time.perf_counter()
        ctx.accept_waveform(self.vad)
        self.vad.flush()
        segments = []
        while not self.vad.empty():
            seg = self.vad.front
            seg_samples = getattr(seg, "samples", []) or []
            segments.append(
                {
                    "start": round(float(getattr(seg, "start", 0.0)) / 16000.0, 3),
                    "samples": len(seg_samples),
                    "duration": round(len(seg_samples) / 16000.0, 3),
                }
            )
            self.vad.pop()
        return {
            "provider": "silero-vad-onnx",
            "segments": segments,
            "infer_ms": round((time.perf_counter() - t0) * 1000.0, 1),
            "note": "Datei-Scan als Referenz; Echtzeit-VAD im Rust-Kern ist der Energy-VAD.",
        }

    # ------------------------------------------------------------ voice id
    def _voiceid_paths(self, params: dict) -> tuple[Path, Path]:
        model = params.get("model")
        profile = params.get("profile")
        model_path = Path(model).expanduser() if model else self.voiceid_model
        profile_path = Path(profile).expanduser() if profile else self.voice_profile
        if not model_path:
            raise ValueError("Voice-ID-Modellpfad fehlt")
        if not profile_path:
            raise ValueError("Voice-ID-Profilpfad fehlt")
        return model_path, profile_path

    def load_voiceid(self, model_path: Path) -> None:
        if self.voiceid is not None:
            return
        if not model_path.is_file():
            raise FileNotFoundError(f"Voice-ID-Modell fehlt: {model_path}")
        import sherpa_onnx

        cfg = sherpa_onnx.SpeakerEmbeddingExtractorConfig(
            model=str(model_path), num_threads=1, debug=False, provider="cpu"
        )
        if not cfg.validate():
            raise RuntimeError(f"Voice-ID-Modell ungueltig: {model_path}")
        t0 = time.perf_counter()
        self.voiceid = sherpa_onnx.SpeakerEmbeddingExtractor(cfg)
        self.voiceid_dim = int(self.voiceid.dim)
        self.voiceid_load_ms = round((time.perf_counter() - t0) * 1000.0, 1)
        log(f"Voice-ID-Modell geladen: {model_path.name} (dim {self.voiceid_dim}) in {self.voiceid_load_ms} ms")

    def _voiceid_embedding(self, wav: str, model_path: Path) -> "tuple[list[float], float]":
        import numpy as np

        self.load_voiceid(model_path)
        if not wav or not os.path.isfile(wav):
            raise FileNotFoundError(f"WAV fehlt: {wav}")
        rate, samples = read_wav(wav)
        if rate != 16000 and len(samples) > 1:
            n_out = max(1, int(round(len(samples) * 16000.0 / rate)))
            x_old = np.linspace(0.0, 1.0, num=len(samples), endpoint=False)
            x_new = np.linspace(0.0, 1.0, num=n_out, endpoint=False)
            samples = np.interp(x_new, x_old, samples).astype(np.float32)
        duration = len(samples) / 16000.0
        arr = np.asarray(samples, dtype=np.float32)
        rms = float(np.sqrt(np.mean(np.square(arr)))) if arr.size else 0.0
        peak = float(np.max(np.abs(arr))) if arr.size else 0.0
        stream = self.voiceid.create_stream()
        stream.accept_waveform(16000, arr)
        stream.input_finished()
        emb = np.asarray(self.voiceid.compute(stream), dtype=np.float32)
        norm = float(np.linalg.norm(emb))
        if norm > 1e-8:
            emb = emb / norm
        self._last_voiceid_stats = {"rms": rms, "peak": peak, "duration": duration}
        return [round(float(x), 6) for x in emb], duration

    @staticmethod
    def _read_profile(profile_path: Path) -> dict | None:
        if not profile_path.is_file():
            return None
        try:
            data = json.loads(profile_path.read_text(encoding="utf-8"))
        except Exception:
            return None
        if not isinstance(data, dict) or not isinstance(data.get("embedding"), list):
            return None
        return data

    def voiceid_status(self, params: dict) -> dict:
        model_path, profile_path = self._voiceid_paths(params)
        profile = self._read_profile(profile_path)
        return {
            "available": model_path.is_file(),
            "model_present": model_path.is_file(),
            "model": model_path.name,
            "model_path": str(model_path),
            "profile_path": str(profile_path),
            "enrolled": profile is not None,
            "dim": len(profile["embedding"]) if profile else None,
            "created_at": profile.get("created_at") if profile else None,
            "enroll_seconds": profile.get("enroll_seconds") if profile else None,
            "audio_stored": False,
            "note": "Prototyp: lokales Stimm-Embedding (192 Dim., 3D-Speaker), keine Audiodateien gespeichert.",
        }

    def voiceid_enroll(self, params: dict) -> dict:
        import numpy as np

        if params.get("consent") is not True:
            raise ValueError(
                "Voice-ID-Einlernen verlangt ausdrueckliche Zustimmung (consent=true); nur lokales Komfortmerkmal, keine Sicherheitsauthentifizierung"
            )
        model_path, profile_path = self._voiceid_paths(params)
        wavs = params.get("wavs") or []
        if not isinstance(wavs, list) or not wavs:
            wav = params.get("wav")
            wavs = [wav] if wav else []
        if not wavs:
            raise ValueError("keine Aufnahme zum Einlernen uebergeben")
        embeddings = []
        total_duration = 0.0
        rms_values = []
        sample_count = 0
        for wav in wavs:
            embedding, duration = self._voiceid_embedding(wav, model_path)
            if duration < 1.5:
                raise ValueError(f"Aufnahme zu kurz zum Einlernen ({duration:.1f} s, mindestens 1,5 s)")
            rms = float(self._last_voiceid_stats.get("rms", 0.0))
            peak = float(self._last_voiceid_stats.get("peak", 0.0))
            if rms < 0.008 or peak < 0.04:
                raise ValueError(
                    f"Aufnahme zu leise zum Einlernen (Pegel {rms:.4f} RMS / {peak:.3f} Spitze) – bitte deutlich und nah am Mikrofon sprechen"
                )
            embeddings.append(np.asarray(embedding, dtype=np.float32))
            rms_values.append(rms)
            total_duration += duration
            sample_count += 1
        embedding = np.mean(np.stack(embeddings, axis=0), axis=0)
        norm = float(np.linalg.norm(embedding))
        if norm > 1e-8:
            embedding = embedding / norm
        embedding = [round(float(x), 6) for x in embedding]
        duration = total_duration
        rms = float(np.mean(rms_values)) if rms_values else 0.0
        profile = {
            "version": 2,
            "model": model_path.name,
            "dim": len(embedding),
            "embedding": embedding,
            "samples": sample_count,
            "created_at": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
            "enroll_seconds": round(duration, 2),
            "audio_stored": False,
            "consent": True,
            "usage_note": "Nur lokales Komfortmerkmal; keine Sicherheitsauthentifizierung.",
            "rms": round(rms, 5),
        }
        profile_path.parent.mkdir(parents=True, exist_ok=True)
        tmp = profile_path.with_suffix(profile_path.suffix + ".tmp")
        tmp.write_text(json.dumps(profile, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
        tmp.replace(profile_path)
        log(f"Stimmprofil gespeichert: {profile_path} ({duration:.1f} s, dim {len(embedding)})")
        return {
            "enrolled": True,
            "dim": len(embedding),
            "enroll_seconds": round(duration, 2),
            "created_at": profile["created_at"],
            "profile_path": str(profile_path),
            "audio_stored": False,
        }

    def voiceid_verify(self, params: dict) -> dict:
        import numpy as np

        model_path, profile_path = self._voiceid_paths(params)
        profile = self._read_profile(profile_path)
        if profile is None:
            raise FileNotFoundError(f"kein Stimmprofil vorhanden: {profile_path}")
        threshold = float(params.get("threshold", 0.5) or 0.5)
        embedding, duration = self._voiceid_embedding(params.get("wav"), model_path)
        ref = np.asarray(profile["embedding"], dtype=np.float32)
        cur = np.asarray(embedding, dtype=np.float32)
        if ref.shape != cur.shape:
            raise ValueError(f"Profil-Dimension passt nicht ({ref.shape} vs {cur.shape})")
        denom = float(np.linalg.norm(ref) * np.linalg.norm(cur))
        score = float(np.dot(ref, cur) / denom) if denom > 1e-8 else 0.0
        return {
            "accepted": bool(score >= threshold),
            "score": round(score, 4),
            "threshold": threshold,
            "duration": round(duration, 2),
        }

    def voiceid_delete(self, params: dict) -> dict:
        _model_path, profile_path = self._voiceid_paths(params)
        deleted = False
        if profile_path.is_file():
            profile_path.unlink()
            deleted = True
        log(f"Stimmprofil geloescht: {profile_path} (geloescht={deleted})")
        return {"deleted": deleted, "profile_path": str(profile_path), "enrolled": False}

    def hello(self) -> dict:
        if self.args.preload:
            if self.args.stt_dir:
                self.load_stt()
            if self.args.tts_dir:
                self.load_tts()
        return {
            "protocol": PROTO,
            "sherpa_onnx": _module_version("sherpa_onnx"),
            "piper_tts": _module_version("piper_tts"),
            "onnxruntime": _module_version("onnxruntime"),
            "canora": {
                "dir": str(self.canora_dir) if self.canora_dir else None,
                "model_present": bool(self.canora_dir and (self.canora_dir / "model_quantized.onnx").is_file()),
                "loaded": bool(self.canora_models),
                "voices": ["lena", "jonas"],
            },
            "stt": {
                "provider": "sherpa-onnx",
                "model": self.stt_model,
                "loaded": self.recognizer is not None,
                "load_ms": self.stt_load_ms,
            },
            "tts": {
                "provider": "piper-tts",
                "model": self.tts_model,
                "loaded": self.tts is not None,
                "load_ms": self.tts_load_ms,
            },
            "vad": {"model": self.vad_model.name if self.vad_model else None},
            "voiceid": {
                "model": self.voiceid_model.name if self.voiceid_model else None,
                "model_present": bool(self.voiceid_model and self.voiceid_model.is_file()),
                "loaded": self.voiceid is not None,
            },
            "mock": False,
        }


_VAD_ARRAYS: dict[str, object] = {}


def _vad_context(wav: str):
    """Resample the WAV to 16 kHz and return a lightweight context with accept_waveform()."""
    import numpy as np

    class Ctx:
        def accept_waveform(self, detector) -> None:
            arr = _VAD_ARRAYS[wav]
            for start in range(0, len(arr), 512):
                detector.accept_waveform(arr[start : start + 512])

    rate, samples = read_wav(wav)
    if rate != 16000 and len(samples) > 1:
        n_out = max(1, int(round(len(samples) * 16000.0 / rate)))
        x_old = np.linspace(0.0, 1.0, num=len(samples), endpoint=False)
        x_new = np.linspace(0.0, 1.0, num=n_out, endpoint=False)
        samples = np.interp(x_new, x_old, samples).astype(np.float32)
    _VAD_ARRAYS[wav] = samples
    return Ctx()


def _module_version(name: str) -> str | None:
    try:
        from importlib.metadata import version
        return version(name.replace("_", "-"))
    except Exception:
        try:
            mod = __import__(name)
            return str(getattr(mod, "__version__", "unknown"))
        except Exception:
            return None


def send(obj: dict) -> None:
    data = json.dumps(obj, ensure_ascii=False, separators=(",", ":")).encode("utf-8") + b"\n"
    try:
        PROTO_OUT.write(data)
        PROTO_OUT.flush()
    except (BrokenPipeError, OSError):
        raise SystemExit(0)


def main() -> int:
    parser = argparse.ArgumentParser(description="FERRUM local voice sidecar")
    parser.add_argument("--stt-dir", default="")
    parser.add_argument("--tts-dir", default="")
    parser.add_argument("--canora-dir", default="")
    parser.add_argument("--vad-model", default="")
    parser.add_argument("--voiceid-model", default="")
    parser.add_argument("--voice-profile", default="")
    parser.add_argument("--threads", type=int, default=4)
    parser.add_argument("--preload", action="store_true")
    args = parser.parse_args()
    voice = LocalVoice(args)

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
                data = voice.hello()
            elif op == "transcribe":
                data = voice.transcribe(params)
            elif op == "synthesize":
                data = voice.synthesize(params)
            elif op == "vad_scan":
                data = voice.vad_scan(params)
            elif op == "voiceid_status":
                data = voice.voiceid_status(params)
            elif op == "voiceid_enroll":
                data = voice.voiceid_enroll(params)
            elif op == "voiceid_verify":
                data = voice.voiceid_verify(params)
            elif op == "voiceid_delete":
                data = voice.voiceid_delete(params)
            elif op == "shutdown":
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
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
