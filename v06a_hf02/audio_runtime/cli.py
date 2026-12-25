"""Command line entry point for the V06A-HF02 runtime."""

from __future__ import annotations

import argparse
import json
import sys
import time
from pathlib import Path

from .controller import UnifiedAudioController
from .lab import serve
from .model_catalog import runtime_root
from .profiles import profile_names


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(prog="ferrum-audio-runtime", description="V06A-HF02 Unified Audio Runtime (audio.cpp)")
    sub = parser.add_subparsers(dest="cmd", required=True)

    p_serve = sub.add_parser("serve", help="Start the isolated Unified Audio Lab on 127.0.0.1")
    p_serve.add_argument("--profile", default="balanced", choices=profile_names())
    p_serve.add_argument("--port", type=int, default=8790)
    p_serve.add_argument("--threads", type=int, default=8)

    sub.add_parser("status", help="Print runtime and GPU status")

    p_tts = sub.add_parser("tts", help="Synthesize one text")
    p_tts.add_argument("--profile-id", default="jarvis-qwen17-base")
    p_tts.add_argument("--text", required=True)
    p_tts.add_argument("--out", required=True)
    p_tts.add_argument("--profile", default="balanced", choices=profile_names())

    p_stt = sub.add_parser("stt", help="Transcribe one WAV")
    p_stt.add_argument("--wav", required=True)
    p_stt.add_argument("--model", default="parakeet")
    p_stt.add_argument("--profile", default="balanced", choices=profile_names())

    p_vad = sub.add_parser("vad", help="Detect speech segments")
    p_vad.add_argument("--wav", required=True)

    args = parser.parse_args(argv)
    if args.cmd == "serve":
        serve(profile=args.profile, port=args.port, threads=args.threads)
        return 0
    c = UnifiedAudioController(profile=getattr(args, "profile", "balanced"))
    try:
        if args.cmd == "status":
            print(json.dumps(c.status(), ensure_ascii=False, indent=2, default=str))
            return 0
        if args.cmd == "tts":
            r = c.synthesize_audio(args.profile_id, args.text, args.out)
            slim = {k: v for k, v in r.items() if k != "events"}
            print(json.dumps(slim, ensure_ascii=False, indent=2, default=str))
            return 0 if r["ok"] else 2
        if args.cmd == "stt":
            r = c.transcribe(args.wav, model_id=args.model)
            print(json.dumps(r, ensure_ascii=False, indent=2, default=str))
            return 0 if r["ok"] else 2
        if args.cmd == "vad":
            r = c.detect_speech(args.wav)
            print(json.dumps(r, ensure_ascii=False, indent=2, default=str))
            return 0
        return 1
    finally:
        c.shutdown()


if __name__ == "__main__":
    raise SystemExit(main())
