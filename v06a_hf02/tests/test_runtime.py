"""Unit tests for the V06A-HF02 Unified Audio Runtime core (no GPU needed)."""

from __future__ import annotations

import json
import sys
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
if str(ROOT) not in sys.path:
    sys.path.insert(0, str(ROOT))

from v06a_hf02.audio_runtime.contracts import (  # noqa: E402
    AudioFormat,
    StreamEvent,
    ValidationError,
    VoiceProfile,
)
from v06a_hf02.audio_runtime.profiles import OPERATING_PROFILES, get_profile  # noqa: E402
from v06a_hf02.audio_runtime.voice_profiles import builtin_profiles  # noqa: E402
from v06a_hf02.audio_runtime.worker import _ChunkedHttpReader  # noqa: E402


class ContractTests(unittest.TestCase):
    def test_audio_format_math(self) -> None:
        fmt = AudioFormat(24000, 1)
        self.assertAlmostEqual(fmt.pcm_bytes_to_ms(48000), 1000.0)
        self.assertEqual(fmt.bytes_per_frame, 2)

    def test_stream_event_public_shape(self) -> None:
        ev = StreamEvent(
            type="delta",
            session_id="s1",
            utterance_id="u1",
            seq=1,
            timestamp_ms=12.5,
            audio_format=AudioFormat(),
            pcm=b"\x00\x00" * 10,
            audio_ms=10 / 24.0,
        )
        d = ev.to_public_dict()
        for key in ("session_id", "utterance_id", "seq", "timestamp_ms", "audio_format", "audio_ms", "is_final"):
            self.assertIn(key, d)
        self.assertTrue(d["audio_b64"])
        self.assertEqual(d["bytes"], 20)

    def test_voice_profile_validation(self) -> None:
        bad = VoiceProfile(
            profile_id="x", display_name="X", engine="qwen3_tts", model="qwen17-base",
            local_reference_id="", provenance="", usage_clearance="",
        )
        self.assertTrue(bad.validate())
        for p in builtin_profiles().values():
            self.assertEqual(p.validate(), [], p.profile_id)

    def test_profiles_policy(self) -> None:
        self.assertFalse(OPERATING_PROFILES["gaming"].allow_gpu)
        self.assertTrue(OPERATING_PROFILES["balanced"].allow_gpu)
        self.assertEqual(get_profile("ECO").name, "eco")
        with self.assertRaises(ValueError):
            get_profile("nope")


class ChunkedReaderTests(unittest.TestCase):
    def test_decodes_chunked_sse(self) -> None:
        payload = b'data: {"type":"speech.audio.delta","audio":"AAAA"}\n\ndata: [DONE]\n\n'
        chunked = b""
        for i in range(0, len(payload), 17):
            part = payload[i:i + 17]
            chunked += f"{len(part):x}\r\n".encode() + part + b"\r\n"
        chunked += b"0\r\n\r\n"
        head = b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n"
        raw = head + chunked
        import socket
        a, b = socket.socketpair()
        try:
            a.sendall(raw)
            a.shutdown(socket.SHUT_WR)
            reader = _ChunkedHttpReader(b, timeout=1.0)
            line = reader.read_raw_line()
            self.assertTrue(line.startswith(b"HTTP/1.1 200"))
            while reader.read_raw_line() not in (b"\r\n", None):
                pass
            lines = []
            while True:
                ln = reader.read_line()
                if ln is None:
                    break
                lines.append(ln)
            joined = b"".join(lines)
            self.assertIn(b"speech.audio.delta", joined)
            self.assertIn(b"[DONE]", joined)
        finally:
            a.close()
            b.close()


if __name__ == "__main__":
    unittest.main(verbosity=2)
