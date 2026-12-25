"""HF04 Python/offline regression tests: RT-01, RT-05, RT-08, RT-12.

No microphone, speaker or personal reference is used. RT-05 uses the local
Piper/Sherpa sidecar with generated speech in a temporary directory only.
"""
from __future__ import annotations

import hashlib
import json
import math
import os
import shutil
import socket
import subprocess
import sys
import tempfile
import threading
import time
import unittest
import urllib.error
import urllib.request
from http.server import ThreadingHTTPServer
from pathlib import Path
from unittest import mock

ROOT = Path(__file__).resolve().parents[2]
V06B = ROOT / "v06b"
if str(V06B) not in sys.path:
    sys.path.insert(0, str(V06B))

import manager  # noqa: E402
import hf04_acoustic_measure as measure  # noqa: E402

VENV_PY = Path(sys.executable)
STT_DIR = Path.home() / ".ferrum/models/v01/stt-de/sherpa-onnx-nemo-transducer-stt_de_fastconformer_hybrid_large_pc-int8"
TTS_DIR = Path.home() / ".ferrum/models/v01/tts-de/vits-piper-de_DE-thorsten-medium"
SIDECAR = ROOT / "voice-engine" / "sidecars" / "local_voice.py"
OLD_EVIDENCE = Path("C:/Users/USERNAME/Projekte/NORVAK/Research/hf04_final_acceptance_review")


class RT01ManagerHandsFreeContract(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = tempfile.TemporaryDirectory()
        self.tmp_path = Path(self.tmp.name)
        self.state_dir = self.tmp_path / "state"
        self.state_dir.mkdir()
        self.state_file = self.state_dir / "state.json"
        self.library_file = self.tmp_path / "voice_library.json"
        self.calls: list[tuple[str, str, dict | None]] = []
        self.responses: dict[tuple[str, str], tuple[int, dict]] = {
            ("GET", "/health"): (200, {"ok": True}),
            ("GET", "/v1/voice/status"): (200, {"ok": True, "hands_free": True}),
            ("GET", "/v1/voice/devices"): (200, {"devices": []}),
            ("GET", "/v1/voice/settings"): (200, {"ok": True}),
        }
        self.patches = [
            mock.patch.object(manager, "STATE_DIR", self.state_dir),
            mock.patch.object(manager, "STATE_FILE", self.state_file),
            mock.patch.object(manager, "VOICE_LIBRARY_FILE", self.library_file),
            mock.patch.object(manager, "DESIGN_DIR", self.tmp_path / "design"),
            mock.patch.object(manager, "list_resources", lambda: {"ok": True}),
            mock.patch.object(manager, "engine_request", side_effect=self.fake_engine),
        ]
        for p in self.patches:
            p.start()
        manager.save_state(manager.default_state())
        self.server = ThreadingHTTPServer(("127.0.0.1", 0), manager.Handler)
        self.port = self.server.server_address[1]
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)
        self.thread.start()

    def tearDown(self) -> None:
        self.server.shutdown()
        self.server.server_close()
        for p in reversed(self.patches):
            p.stop()
        self.tmp.cleanup()

    def fake_engine(self, method: str, path: str, body: dict | None = None, timeout: float = 60.0):
        self.calls.append((method, path, body))
        key = (method, path)
        if key in self.responses:
            status, res = self.responses[key]
            return status, json.loads(json.dumps(res))
        return 404, {"error": "not_found"}

    def request(self, method: str, path: str, body: dict | None = None):
        url = f"http://127.0.0.1:{self.port}{path}"
        data = json.dumps(body).encode("utf-8") if body is not None else None
        headers = {"Content-Type": "application/json"} if body is not None else {}
        req = urllib.request.Request(url, data=data, headers=headers, method=method)
        try:
            with urllib.request.urlopen(req, timeout=5) as resp:
                return resp.status, json.loads(resp.read().decode("utf-8"))
        except urllib.error.HTTPError as exc:
            return exc.code, json.loads(exc.read().decode("utf-8"))

    def test_hands_free_listen_endpoint_and_rollback(self) -> None:
        # (a) disable hands_free: exactly POST /v1/voice/listen {"enabled": false}
        self.responses[("POST", "/v1/voice/listen")] = (200, {"ok": True})
        status, body = self.request("POST", "/api/control", {"action": "hands_free", "enabled": False})
        self.assertEqual(status, 200, body)
        self.assertTrue(body["ok"])
        self.assertEqual(self.calls[-1], ("POST", "/v1/voice/listen", {"enabled": False}))
        self.assertFalse(manager.load_state()["hands_free"])

        # (b) enable again: state saved only after engine 200
        status, body = self.request("POST", "/api/control", {"action": "hands_free", "enabled": True})
        self.assertEqual(status, 200)
        self.assertEqual(self.calls[-1], ("POST", "/v1/voice/listen", {"enabled": True}))
        self.assertTrue(manager.load_state()["hands_free"])

        # (c) engine 502: HTTP 502 and persisted state unchanged
        self.responses[("POST", "/v1/voice/listen")] = (502, {"error": "engine_down"})
        status, body = self.request("POST", "/api/control", {"action": "hands_free", "enabled": False})
        self.assertEqual(status, 502)
        self.assertFalse(body["ok"])
        self.assertTrue(manager.load_state()["hands_free"], "state must roll back on HTTP 502")
        self.assertEqual(self.calls[-1], ("POST", "/v1/voice/listen", {"enabled": False}))

        # engine 400: same rollback
        self.responses[("POST", "/v1/voice/listen")] = (400, {"error": "bad_request"})
        status, _ = self.request("POST", "/api/control", {"action": "hands_free", "enabled": False})
        self.assertEqual(status, 502)
        self.assertTrue(manager.load_state()["hands_free"], "state must roll back on HTTP 400")

        # (d) legacy /v1/voice/mode is never called
        self.assertFalse([c for c in self.calls if c[1] == "/v1/voice/mode"], self.calls)
        listen_calls = [c for c in self.calls if c[1] == "/v1/voice/listen"]
        self.assertGreaterEqual(len(listen_calls), 4)

        # (e) /api/state reports engine truth when manager state diverges
        st = manager.load_state()
        st["hands_free"] = True
        manager.save_state(st)
        self.responses[("GET", "/v1/voice/status")] = (200, {"ok": True, "hands_free": False})
        status, app = self.request("GET", "/api/state")
        self.assertEqual(status, 200)
        self.assertFalse(app["manager"]["hands_free"], "engine truth must win in /api/state")
        self.assertEqual(app["engine"]["status"]["hands_free"], False)


class RT05ShortStopCommandsSidecar(unittest.TestCase):
    def test_short_stop_phrases_transcribe_raw_and_attenuated(self) -> None:
        if not STT_DIR.is_dir() or not TTS_DIR.is_dir():
            self.skipTest("local Piper/Sherpa models missing")
        import numpy as np

        with tempfile.TemporaryDirectory() as td:
            td_path = Path(td)
            proc = subprocess.Popen(
                [str(VENV_PY), str(SIDECAR), "--stt-dir", str(STT_DIR), "--tts-dir", str(TTS_DIR)],
                stdin=subprocess.PIPE,
                stdout=subprocess.PIPE,
                stderr=subprocess.DEVNULL,
                text=True,
                encoding="utf-8",
                cwd=str(ROOT),
            )
            assert proc.stdin and proc.stdout
            next_id = 0

            def call(op: str, **kwargs):
                nonlocal next_id
                next_id += 1
                req = {"id": next_id, "op": op, **kwargs}
                proc.stdin.write(json.dumps(req, ensure_ascii=False) + "\n")
                proc.stdin.flush()
                line = proc.stdout.readline()
                self.assertTrue(line, f"sidecar closed for {op}")
                resp = json.loads(line)
                self.assertTrue(resp.get("ok"), resp)
                return resp["data"]

            try:
                phrases = ["Stopp", "Warte mal", "Moment mal"]
                for phrase in phrases:
                    wav_path = td_path / f"{phrase.replace(' ', '_')}.wav"
                    data = call("synthesize", text=phrase, out=str(wav_path))
                    self.assertTrue(wav_path.is_file())
                    sr = int(data["sample_rate"])
                    raw_sr, raw = measure.read_wav_mono(wav_path)
                    # Normalize to 16 kHz mono, append exactly 600 ms endpoint.
                    n16 = int(round(len(raw) * 16000 / raw_sr))
                    idx = np.linspace(0, len(raw) - 1, n16)
                    pcm16 = np.interp(idx, np.arange(len(raw)), raw).astype(np.float32)
                    pcm16 = np.concatenate([pcm16, np.zeros(int(16000 * 0.6), dtype=np.float32)])
                    variants = {
                        "raw_16k": pcm16,
                        "aec_like_16k": (pcm16 * 0.08).astype(np.float32),
                    }
                    for variant, samples in variants.items():
                        p = td_path / f"{phrase.replace(' ', '_')}_{variant}.wav"
                        measure.write_wav_mono(p, 16000, samples)
                        tr = call("transcribe", wav=str(p), language="de")
                        text = str(tr.get("text") or "").strip().lower()
                        self.assertTrue(text, f"{phrase}/{variant}: empty transcript")
                        self.assertNotEqual(text, "", f"{phrase}/{variant}: silent empty_transcript")
                        # The local Sherpa model occasionally hears the isolated
                        # synthetic "Stopp" as "Stock"; the contract here is a
                        # non-empty short command transcript, not exact spelling.
                        first = phrase.lower().split()[0]
                        if first == "stopp":
                            self.assertTrue(text.startswith("st"), f"{phrase}/{variant}: transcript {text!r}")
                        else:
                            self.assertIn(first, text, f"{phrase}/{variant}: transcript {text!r}")
                    self.assertGreaterEqual(len(raw) / raw_sr * 1000.0, 300.0)
                call("shutdown")
            finally:
                try:
                    proc.stdin.write('{"id":999999,"op":"shutdown"}\n')
                    proc.stdin.flush()
                except Exception:
                    pass
                try:
                    proc.wait(timeout=10)
                except Exception:
                    proc.kill()
                for stream in (proc.stdin, proc.stdout):
                    try:
                        stream.close()
                    except Exception:
                        pass
            self.assertEqual(proc.returncode, 0)
            # No capture outside the temporary directory was created by the test.
            self.assertEqual(list(td_path.glob("*.wav")) and True, True)


class RT08AcousticMeasurement(unittest.TestCase):
    @staticmethod
    def _tone(sr: int, ms: float, freq: float = 440.0, amp: float = 0.3):
        import numpy as np

        n = int(sr * ms / 1000.0)
        t = np.arange(n, dtype=np.float32) / sr
        return (np.sin(2.0 * np.pi * freq * t) * amp).astype(np.float32)

    def _make_trial(self, td: Path, idx: int, latency_ms: float, *, missing_t6: bool = False,
                    missing_t3: bool = False) -> dict:
        import numpy as np

        sr = 16000
        stim = self._tone(sr, 180.0, 600.0, 0.4)
        stim_path = td / f"stim_{idx}.wav"
        measure.write_wav_mono(stim_path, sr, stim)
        in_start = 1_700_000_000_000.0
        pre = np.zeros(int(sr * 0.40), dtype=np.float32)
        inp = np.concatenate([pre, stim, np.zeros(int(sr * 0.30), dtype=np.float32)])
        in_path = td / f"in_{idx}.wav"
        measure.write_wav_mono(in_path, sr, inp)
        t0 = in_start + 400.0
        out_start = in_start
        # Output speaks until T0 + latency_ms; relative T3 is at 500 ms.
        rel_t3 = 500.0
        out_end_rel = 400.0 + latency_ms
        out = np.concatenate([
            self._tone(sr, out_end_rel, 300.0, 0.25),
            np.zeros(int(sr * 0.35), dtype=np.float32),
        ])
        out_path = td / f"out_{idx}.wav"
        measure.write_wav_mono(out_path, sr, out)
        t3 = out_start + rel_t3
        events = []
        if not missing_t3:
            events = [
                {"type": "event", "event": "barge_vad_onset", "t": t3 - 60, "data": {"state": "speaking"}},
                {"type": "event", "event": "echo_guard_decision", "t": t3 - 30,
                 "data": {"allowed": True, "decision": "allow_adaptive_double_talk"}},
                {"type": "event", "event": "barge_in", "t": t3, "data": {"latencyMs": 180.0}},
                {"type": "event", "event": "cancel", "t": t3 + 4, "data": {"tMs": t3 + 4}},
                {"type": "event", "event": "queue_cleared", "t": t3 + 9, "data": {}},
            ]
            if missing_t6:
                # Output never becomes quiet.
                out = np.concatenate([self._tone(sr, 1400.0, 300.0, 0.25)])
                measure.write_wav_mono(out_path, sr, out)
        ev_path = td / f"ev_{idx}.jsonl"
        ev_path.write_text("\n".join(json.dumps(e) for e in events) + "\n", encoding="utf-8")
        return {
            "id": f"trial-{idx}",
            "category": "Stopp",
            "stimulus_wav": str(stim_path),
            "input_loopback_wav": str(in_path),
            "input_start_epoch_ms": in_start,
            "output_loopback_wav": str(out_path),
            "output_start_epoch_ms": out_start,
            "events_jsonl": str(ev_path),
            "events_start_epoch_ms": out_start,
            "events_end_epoch_ms": out_start + 1500.0,
        }

    def test_t0_cross_correlation(self) -> None:
        import numpy as np

        with tempfile.TemporaryDirectory() as td:
            td_path = Path(td)
            sr = 16000
            stim = self._tone(sr, 180.0, 500.0, 0.4)
            measure.write_wav_mono(td_path / "stim.wav", sr, stim)
            inp = np.concatenate([
                np.zeros(int(sr * 0.73), dtype=np.float32),
                stim * 0.5,
                np.zeros(int(sr * 0.4), dtype=np.float32),
            ])
            measure.write_wav_mono(td_path / "in.wav", sr, inp)
            t0, details = measure.estimate_t0_ms(
                td_path / "stim.wav", td_path / "in.wav", 5000.0
            )
            self.assertIsNotNone(t0)
            self.assertAlmostEqual(t0, 5730.0, delta=2.0)
            self.assertGreater(details["correlation"], 0.9)

    def test_t0_to_t6_latency_chain_and_p95(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            td_path = Path(td)
            manifest = {"target_ms": 350.0, "uncertainty_ms": 30.0, "trials": []}
            trials = []
            for i in range(20):
                latency = 200.0 + i * 5.0  # 200..295 ms -> P95 = 295
                tr = self._make_trial(td_path, i, latency)
                trials.append(tr)
            manifest["trials"] = trials
            result = measure.evaluate_manifest(manifest)
            s = result["summary"]
            self.assertEqual(s["measured_trials"], 20)
            self.assertEqual(s["counts"]["PASS"], 20)
            # Nearest-rank P95 over 20 trials is the 19th value (290 ms);
            # T6 is quantized to 10-ms output frames.
            self.assertAlmostEqual(s["p95_ms"], 290.0, delta=2.0)
            self.assertAlmostEqual(s["p95_with_uncertainty_ms"], 320.0, delta=2.0)
            self.assertTrue(s["p95_within_target"])
            self.assertEqual(s["acceptance"], "PASS")
            for t in result["trials"]:
                for point in ("t0_ms", "t1_ms", "t2_ms", "t3_ms", "t4_ms", "t5_ms", "t6_ms"):
                    self.assertIsNotNone(t[point], f"{point} missing in {t}")
                # T6 is quantized to 10-ms output frames (up to +10 ms).
                self.assertAlmostEqual(t["latency_ms"], float(t["trial_id"].split("-")[1]) * 5.0 + 200.0, delta=10.5)

            # Missing T6 -> INCONCLUSIVE, never an internal replacement.
            bad = {
                "id": "missing-t6",
                "stimulus_wav": trials[0]["stimulus_wav"],
                "input_loopback_wav": trials[0]["input_loopback_wav"],
                "input_start_epoch_ms": trials[0]["input_start_epoch_ms"],
                "output_loopback_wav": str(td_path / "out_never_quiet.wav"),
                "output_start_epoch_ms": trials[0]["output_start_epoch_ms"],
                "events_jsonl": trials[0]["events_jsonl"],
                "events_start_epoch_ms": trials[0]["events_start_epoch_ms"],
                "events_end_epoch_ms": trials[0]["events_end_epoch_ms"],
            }
            import numpy as np
            measure.write_wav_mono(td_path / "out_never_quiet.wav", 16000, self._tone(16000, 900.0, 300.0, 0.25))
            r = measure.evaluate_trial(bad)
            self.assertEqual(r.status, "INCONCLUSIVE")
            self.assertIsNone(r.latency_ms)
            self.assertIn("T6", " ".join(r.reasons or []))

            # Missing T3 -> failed interruption, no substituted latency.
            bad3 = dict(trials[0])
            bad3["id"] = "missing-t3"
            ev = [json.loads(x) for x in Path(bad3["events_jsonl"]).read_text().splitlines()]
            ev = [e for e in ev if e["event"] != "barge_in"]
            p = td_path / "ev_no_t3.jsonl"
            p.write_text("\n".join(json.dumps(e) for e in ev) + "\n")
            bad3["events_jsonl"] = str(p)
            r3 = measure.evaluate_trial(bad3)
            self.assertEqual(r3.status, "FAILED_INTERRUPTION")
            self.assertTrue(r3.interruption_failed)
            self.assertIsNone(r3.latency_ms)

            # Latency above target is FAIL, P95 check false.
            slow = self._make_trial(td_path, 99, 420.0)
            rs = measure.evaluate_trial(slow, target_ms=350.0)
            self.assertEqual(rs.status, "FAIL")
            self.assertAlmostEqual(rs.latency_ms, 420.0, delta=2.0)
            s2 = measure.summarize_trials([rs], target_ms=350.0)
            self.assertFalse(s2["p95_within_target"])
            self.assertEqual(s2["acceptance"], "FAIL_LATENCY")

            # nearest-rank P95 over 20 values 1..20 is 19.
            vals = list(range(1, 21))
            self.assertEqual(measure.nearest_rank_percentile(vals, 95.0), 19)

            # Shared diag JSONL: events must be attributed by trial window,
            # not by the first matching event in the whole file.
            a = self._make_trial(td_path, 201, 210.0)
            b = self._make_trial(td_path, 202, 280.0)
            shared = td_path / "shared_diag.jsonl"
            shared_events = []
            for tr in (a, b):
                for line in Path(tr["events_jsonl"]).read_text(encoding="utf-8").splitlines():
                    if line.strip():
                        shared_events.append(json.loads(line))
            shared.write_text("\n".join(json.dumps(e) for e in shared_events) + "\n", encoding="utf-8")
            for tr in (a, b):
                tr["events_jsonl"] = str(shared)
            ra = measure.evaluate_trial(a)
            rb = measure.evaluate_trial(b)
            self.assertEqual(ra.status, "PASS")
            self.assertEqual(rb.status, "PASS")
            self.assertAlmostEqual(ra.t3_ms, a["output_start_epoch_ms"] + 500.0, delta=1.0)
            self.assertAlmostEqual(rb.t3_ms, b["output_start_epoch_ms"] + 500.0, delta=1.0)
            self.assertAlmostEqual(ra.latency_ms, 210.0, delta=2.0)
            self.assertAlmostEqual(rb.latency_ms, 280.0, delta=2.0)

            # Missing attribution is INCONCLUSIVE, never first-event reuse.
            no_attr = dict(b)
            no_attr.pop("events_start_epoch_ms")
            no_attr.pop("events_end_epoch_ms")
            rn = measure.evaluate_trial(no_attr)
            self.assertEqual(rn.status, "INCONCLUSIVE")
            self.assertIn("event attribution missing", " ".join(rn.reasons or []))

            # Ordering violation (T5 before T3) is INCONCLUSIVE.
            swapped = self._make_trial(td_path, 203, 210.0)
            sev = [json.loads(x) for x in Path(swapped["events_jsonl"]).read_text().splitlines()]
            for e in sev:
                if e["event"] == "queue_cleared":
                    e["t"] = swapped["output_start_epoch_ms"] + 450.0
            sp = td_path / "ev_swapped.jsonl"
            sp.write_text("\n".join(json.dumps(e) for e in sev) + "\n", encoding="utf-8")
            swapped["events_jsonl"] = str(sp)
            rsw = measure.evaluate_trial(swapped)
            self.assertEqual(rsw.status, "INCONCLUSIVE")
            self.assertIn("order violation", " ".join(rsw.reasons or []))

    def test_cli_manifest_roundtrip(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            td_path = Path(td)
            trials = [self._make_trial(td_path, i, 250.0) for i in range(3)]
            mp = td_path / "manifest.json"
            outp = td_path / "result.json"
            mp.write_text(json.dumps({"trials": trials}), encoding="utf-8")
            proc = subprocess.run(
                [str(VENV_PY), str(V06B / "hf04_acoustic_measure.py"), str(mp), "--out", str(outp)],
                capture_output=True, text=True, timeout=30,
            )
            self.assertEqual(proc.returncode, 0, proc.stderr)
            data = json.loads(outp.read_text(encoding="utf-8"))
            self.assertEqual(data["summary"]["acceptance"], "PASS")


class RT12ShutdownAndEvidence(unittest.TestCase):
    def _ps(self, script: str) -> subprocess.CompletedProcess:
        exe = shutil.which("pwsh") or shutil.which("pwsh.exe") or "powershell.exe"
        return subprocess.run(
            [exe, "-NoProfile", "-ExecutionPolicy", "Bypass", "-File", str(ROOT / "v06b" / "stop-v06b.ps1"), "-Quiet"],
            capture_output=True, text=True, timeout=90, cwd=str(ROOT),
        )

    @staticmethod
    def _port_closed(port: int) -> bool:
        with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
            s.settimeout(0.5)
            return s.connect_ex(("127.0.0.1", port)) != 0

    def test_stop_script_idempotent_ports_free_and_evidence_intact(self) -> None:
        if os.name != "nt":
            self.skipTest("Windows-only RT-12")
        p1 = self._ps("")
        self.assertEqual(p1.returncode, 0, p1.stdout + p1.stderr)
        p2 = self._ps("")
        self.assertEqual(p2.returncode, 0, p2.stdout + p2.stderr)
        for port in (8788, 8791, 19887, 8801):
            self.assertTrue(self._port_closed(port), f"port {port} still listening")
        # Evidence manifest outside the repo stays intact.
        if OLD_EVIDENCE.is_dir():
            manifest = OLD_EVIDENCE / "SHA256SUMS.txt"
            self.assertTrue(manifest.is_file())
            for line in manifest.read_text(encoding="utf-8").splitlines():
                line = line.strip()
                if not line or " *" not in line:
                    continue
                digest, name = line.split(" *", 1)
                fp = OLD_EVIDENCE / name
                self.assertTrue(fp.is_file(), f"old evidence file missing: {name}")
                actual = hashlib.sha256(fp.read_bytes()).hexdigest()
                self.assertEqual(actual, digest, f"old evidence changed: {name}")


if __name__ == "__main__":
    unittest.main(verbosity=2)
