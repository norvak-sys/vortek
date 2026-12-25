"""Durchstich Voice-Kanal -> Plattform (strict) -> echtes G1-B-Gateway -> JARVIS-Fake.

Laeuft nur mit `VORTEK_GATEWAY_EXE=<ferrum-gateway.exe>`. JARVIS, Ollama und der
Voice-Ereigniskanal sind synthetisch; keine Inferenz, kein Mikrofon.
"""

from __future__ import annotations

if __name__ == "__main__":
    import _isolate  # noqa: F401,E402 - direkter Aufruf: Profilisolation
import http.client
import json
import os
import secrets
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import threading
import time
import unittest
import wave
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from unittest import mock

from evolution_platform.resource_coordinator import OllamaClient
from evolution_platform.server import create_platform_server
from evolution_platform.vortek.brain_provider import OllamaLocalBrain
from tests.ca07g1c_support import offline_runtime
from tests.test_ca07d1_cognitive_transport import SseFixture, snap, wait_for
from tests.test_ca07g1c_hf01 import _Ollama

GATEWAY_EXE = os.environ.get("VORTEK_GATEWAY_EXE")
IDENTITY = os.environ.get("VORTEK_E2E_IDENTITY", "strict")

_FAKE_JARVIS = r'''
import json, sys, threading
sys.stdin.reconfigure(encoding="utf-8")
sys.stdout.reconfigure(encoding="utf-8")
lock = threading.Lock()
log = open(sys.argv[1], "a", encoding="utf-8")
import os
pending = {}
# Launcher-Tests setzen FAKE_JARVIS_STARTS=ECO: wie das echte JARVIS, das dort das lokale Modell sperrt.
mode = os.environ.get("FAKE_JARVIS_STARTS", "LOCAL")

def send(ident, event, data):
    with lock:
        sys.stdout.write(json.dumps({"id": ident, "event": event, "data": data}) + "\n")
        sys.stdout.flush()

import os
for line in sys.stdin:
    req = json.loads(line)
    log.write(line)
    log.flush()
    ident, op = req["id"], req.get("op")
    if op == "mode":
        mode = req.get("mode")
        send(ident, "done", {"connected": True, "mode": mode})
    elif op == "ask" and (mode != "LOCAL" or os.environ.get("FAKE_JARVIS_FAIL")):
        send(ident, "error", {"code": os.environ.get("FAKE_JARVIS_FAIL") or "mode_blocked", "message": "gesperrt"})
    elif op == "ask":
        send(ident, "start", {"kind": "local_chat"})
        if "Absturz" in req.get("text", ""):
            os._exit(3)
        if "lange" in req.get("text", ""):
            timer = threading.Timer(40.0 if "ewig" in req.get("text", "") else 20.0, send, (ident, "done", {"kind": "local_chat"}))
            timer.daemon = True
            pending[ident] = timer
            timer.start()
        else:
            send(ident, "delta", {"text": "Antwort auf: " + req.get("text", "")})
            send(ident, "done", {"kind": "local_chat",
                                 "model": os.environ.get("FAKE_JARVIS_MODEL") or os.environ.get("FERRUM_GPU_MODEL")})
    elif op == "cancel":
        timer = pending.pop(req.get("target"), None)
        if timer is not None:
            timer.cancel()
            send(req.get("target"), "error", {"code": "cancelled", "message": "abgebrochen"})
        send(ident, "done", {})
    else:
        send(ident, "done", {"connected": True, "active": None})
'''


def _bindable(port: int) -> bool:
    with socket.socket() as sock:
        try:
            sock.bind(("127.0.0.1", port))
            return True
        except OSError:
            return False


def _free_port() -> int:
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]


@unittest.skipUnless(GATEWAY_EXE, "VORTEK_GATEWAY_EXE nicht gesetzt")
class TestIntegratedTurn(unittest.TestCase):
    def setUp(self) -> None:
        self.dir = Path(tempfile.mkdtemp(prefix="vortek-e2e-"))
        self.addCleanup(shutil.rmtree, self.dir, True)
        env = mock.patch.dict(os.environ, {"VORTEK_INTEGRITY_MODE": "development_unsigned"})
        env.start()
        self.addCleanup(env.stop)

        self.jarvis_log = self.dir / "jarvis.jsonl"
        (self.dir / "jarvis.py").write_text(_FAKE_JARVIS, encoding="utf-8")
        launcher = self.dir / "jarvis.cmd"
        launcher.write_text(
            f'@"{sys.executable}" -I -u "{self.dir / "jarvis.py"}" "{self.jarvis_log}"\n', encoding="utf-8"
        )

        self.gateway_token, self.voice_token, self.operator_token, client_token = (
            secrets.token_hex(24) for _ in range(4)
        )
        port = _free_port()
        gateway_env = {k: v for k, v in os.environ.items() if not k.startswith("FERRUM_")}
        gateway_env.update(
            FERRUM_GATEWAY_BIND="127.0.0.1", FERRUM_GATEWAY_PORT=str(port),
            FERRUM_GATEWAY_TOKEN=self.gateway_token, FERRUM_JARVIS_ENABLED="1",
            FERRUM_JARVIS_BIN=str(launcher), FERRUM_JARVIS_IDENTITY_MODE=IDENTITY,
            FERRUM_GATEWAY_AUDIT_LOG=str(self.dir / "gateway-audit.jsonl"),
            FERRUM_GATEWAY_USAGE_FILE=str(self.dir / "usage.json"),
        )
        config = Path(os.environ["VORTEK_GATEWAY_CONFIG"])
        self.gateway_log = open(self.dir / "gateway.log", "w", encoding="utf-8")
        self.addCleanup(self.gateway_log.close)
        self.gateway = subprocess.Popen(
            [GATEWAY_EXE, "--config", str(config)], cwd=str(self.dir), env=gateway_env,
            stdout=self.gateway_log, stderr=subprocess.STDOUT,
        )
        self.addCleanup(self._stop_gateway)
        self.assertTrue(wait_for(lambda: self._open(port), 15.0), "Gateway startet nicht")

        if self.real_voice:
            self.voice_port = _free_port()
        else:
            self.voice = SseFixture([[("event", snap(1)), ("sleep", 120.0)]], self.voice_token)
            self.addCleanup(self.voice.close)
            self.voice_port = self.voice.port
        self.brain = _Ollama()
        self.addCleanup(self.brain.close)

        rc, rt = offline_runtime(port)
        rt.gateway_token = self.gateway_token
        self.server, _ = create_platform_server(
            port=0, auth_token=client_token, resource_coordinator=rc, runtime_manager=rt,
            voice_token=self.voice_token, voice_channel_token=self.voice_token + "c",
            voice_events_url=f"http://127.0.0.1:{self.voice_port}/v1/voice/events",
            identity_mode=IDENTITY, lifecycle_dir=self.dir / "State",
            lifecycle_audit_path=self.dir / "Audit" / "lifecycle.jsonl",
            lifecycle_operator_token=self.operator_token,
        )
        self.store = self.server.state_store
        url = f"http://127.0.0.1:{self.brain.port}"
        self.store.cognitive_runtime._provider = OllamaLocalBrain(
            base_url=url, client=OllamaClient(url), timeout_ms=3000
        )
        self.store.voice_event_consumer.start()
        thread = threading.Thread(target=self.server.serve_forever, kwargs={"poll_interval": 0.05}, daemon=True)
        thread.start()
        self.addCleanup(self._stop_platform)
        if self.real_voice:
            self._start_voice_engine()
        self.assertTrue(wait_for(self.store.voice_event_consumer.is_reliable, 10.0))

    real_voice = False

    def _start_voice_engine(self) -> None:
        engine = Path(VOICE_EXE).resolve().parents[2]
        config = engine / "config" / f"_e2e_{self.voice_port}.toml"
        config.write_text(_voice_config(engine / "config" / "voice-v06b.toml", self.voice_port,
                                        f"http://127.0.0.1:{self.server.server_port}"), encoding="utf-8")
        self.addCleanup(config.unlink)
        env = {k: v for k, v in os.environ.items() if not k.startswith("FERRUM_")}
        env.update(FERRUM_VOICE_TOKEN=self.voice_token, NORVAK_VOICE_CHANNEL_TOKEN=self.voice_token + "c",
                   FERRUM_FORBID_LIVE_AUDIO="1",
                   FERRUM_RUNTIME_DIR=str(self.dir / "ferrum"), FERRUM_DIAG_DIR=str(self.dir / "diag"),
                   FERRUM_CALIBRATION_DIR=str(self.dir / "calibration"))
        log = open(self.dir / "voice.log", "w", encoding="utf-8")
        self.addCleanup(log.close)
        silence = self.dir / "silence.wav"   # niemals das Mikrofon oeffnen
        with wave.open(str(silence), "wb") as wav:
            wav.setnchannels(1)
            wav.setsampwidth(2)
            wav.setframerate(16000)
            wav.writeframes(bytes(32000))
        process = subprocess.Popen([VOICE_EXE, "--config", str(config), "--null-output",
                                    "--input-wav", str(silence)],
                                   cwd=str(engine), env=env, stdin=subprocess.DEVNULL,
                                   stdout=log, stderr=subprocess.STDOUT)
        self.addCleanup(lambda: (process.kill(), process.wait(timeout=10)))
        ready = wait_for(lambda: self._open(self.voice_port) or process.poll() is not None, 30.0)
        self.assertTrue(ready and process.poll() is None, (self.dir / "voice.log").read_text(encoding="utf-8"))
        source = self.voice_call("GET", "/v1/voice/status")[1]["input"]
        self.assertFalse(source["live"], source)
        self.assertEqual(source["source"], "wav-file", source)

    def voice_call(self, method: str, path: str, body: dict | None = None) -> tuple[int, dict]:
        conn = http.client.HTTPConnection("127.0.0.1", self.voice_port, timeout=10)
        conn.request(method, path, body=None if body is None else json.dumps(body).encode(), headers={
            "Content-Type": "application/json", "Authorization": f"Bearer {self.voice_token}",
        })
        resp = conn.getresponse()
        raw = resp.read().decode("utf-8", errors="replace")
        conn.close()
        return resp.status, json.loads(raw or "{}")

    def _open(self, port: int) -> bool:
        try:
            with socket.create_connection(("127.0.0.1", port), timeout=0.2):
                return True
        except OSError:
            return False

    def _stop_gateway(self) -> None:
        self.gateway.terminate()
        self.gateway.wait(timeout=10)

    def _stop_platform(self) -> None:
        self.store.voice_event_consumer.stop()
        self.server.shutdown()
        self.server.server_close()

    def _post(self, path: str, body: dict, token: str) -> tuple[int, str]:
        conn = http.client.HTTPConnection("127.0.0.1", self.server.server_port, timeout=15)
        conn.request("POST", path, body=json.dumps(body).encode(), headers={
            "Content-Type": "application/json", "Authorization": f"Bearer {token}",
        })
        resp = conn.getresponse()
        raw = resp.read().decode("utf-8", errors="replace")
        conn.close()
        return resp.status, raw

    def ask(self, text: str, turn: str) -> str:
        status, raw = self._post("/v1/jarvis/ask", {"text": text, "requestId": turn}, self.voice_token + "c")
        print(f"\n[{turn}] {status} {raw.strip()[:600]}")
        # The fake voice plays nothing; report the playback end the real engine sends (GPU residency).
        turn_id = self.store.rc.residency.snapshot()["tts"]["voice_turn_id"]
        self.store.handle_voice_event({"proto": "ferrum.voice.v1", "type": "voice.playback",
                                       "data": {"phase": "ended", **({"turnId": turn_id} if turn_id else {})}})
        return raw

    def release_quarantine(self) -> None:
        status, raw = self._post("/v1/lifecycle/challenge", {"purpose": "release"}, self.operator_token)
        self.assertEqual(status, 200, raw)
        ch = json.loads(raw)
        status, raw = self._post("/v1/lifecycle/release", {
            "challengeId": ch["challengeId"], "epoch": ch["epoch"], "digest": ch["digest"],
        }, self.operator_token)
        self.assertEqual(status, 200, raw)

    def state(self) -> str:
        info = self.store.inference_gate.quarantine_info() or {}
        return f"quarantine={[r['reason'] for r in info.get('reports', [])]}"

    def test_first_start_release_answer_follow_up_and_interrupt(self) -> None:
        print("\nidentity:", IDENTITY, "| first start:", self.state())
        if IDENTITY == "strict":
            self.assertTrue(self.store.inference_gate.is_quarantined(), "Erststart muss gesperrt sein")
            self.release_quarantine()
        first = self.ask("Erkläre mir kurz die Photosynthese", "e2e-1")
        self.assertIn("Antwort auf", first, self.state())
        second = self.ask("Und warum ist das wichtig", "e2e-2")
        self.assertIn("Antwort auf", second, self.state())

        if IDENTITY == "legacy":
            time.sleep(6.0)   # Recovery verlangt >= 5 s Gateway-Laufzeit (Kontinuitaetsnachweis)
        # Unterbrechung waehrend laufender Inferenz: Voice trennt die Verbindung.
        conn = http.client.HTTPConnection("127.0.0.1", self.server.server_port, timeout=15)
        conn.request("POST", "/v1/jarvis/ask", body=json.dumps(
            {"text": "eine lange Geschichte", "requestId": "e2e-3"}).encode(), headers={
            "Content-Type": "application/json", "Authorization": f"Bearer {self.voice_token}c"})
        self.assertTrue(wait_for(lambda: "lange" in self.jarvis_log.read_text(encoding="utf-8"), 10.0))
        conn.sock.shutdown(socket.SHUT_RDWR)
        conn.close()
        cancelled = wait_for(lambda: '"cancel"' in self.jarvis_log.read_text(encoding="utf-8"), 10.0)
        wait_for(lambda: self.store.inference_gate.active_workers == 0, 10.0)
        print("\nafter interrupt: cancel reached child =", cancelled, self.state())
        self.assertTrue(cancelled, "Abbruch erreicht das Kind nicht")
        time.sleep(1.5)   # Legacy-Recovery ist ereignisgetrieben mit Mindestabstand
        third = self.ask("Wie entsteht ein Regenbogen", "e2e-4")
        if IDENTITY == "strict":
            # Geltender Vertrag (Option 1): ein Abbruch waehrend der Inferenz loest
            # sich nie selbst, auch nicht durch den Terminalevent des Kindes.
            self.assertNotIn("Antwort auf", third)
            self.assertIn("gesperrt", third)
            self.assertIn("backend_end_unconfirmed", self.state())
            self.release_quarantine()
            third = self.ask("Wie entsteht ein Regenbogen", "e2e-5")
        self.assertIn("Antwort auf", third, self.state())


@unittest.skipUnless(GATEWAY_EXE, "VORTEK_GATEWAY_EXE nicht gesetzt")
class TestRuntimeLauncher(unittest.TestCase):
    """scripts/vortek_runtime.py mit echtem Gateway und echter Plattform, ohne Voice."""

    def setUp(self) -> None:
        self.dir = Path(tempfile.mkdtemp(prefix="vortek-run-"))
        self.addCleanup(shutil.rmtree, self.dir, True)
        (self.dir / "jarvis.py").write_text(_FAKE_JARVIS, encoding="utf-8")
        jarvis = self.dir / "jarvis.cmd"
        jarvis.write_text(f'@"{sys.executable}" -I -u "{self.dir / "jarvis.py"}" "{self.dir / "jarvis.jsonl"}"\n',
                          encoding="utf-8")
        outer = self

        class Tags(BaseHTTPRequestHandler):
            def log_message(self, *args) -> None:
                return

            def do_GET(self) -> None:
                raw = json.dumps({"models": [{"name": "fake:1b"}, {"name": "ferrum-qwen:4b"}]}).encode()
                self.send_response(200)
                self.send_header("Content-Length", str(len(raw)))
                self.end_headers()
                self.wfile.write(raw)

        ollama = ThreadingHTTPServer(("127.0.0.1", 0), Tags)
        ollama.daemon_threads = True
        threading.Thread(target=ollama.serve_forever, kwargs={"poll_interval": 0.05}, daemon=True).start()
        self.addCleanup(ollama.server_close)
        self.addCleanup(ollama.shutdown)
        self.operator = secrets.token_hex(24)
        self.env = dict(os.environ, FERRUM_FORBID_LIVE_AUDIO="1",
                        NORVAK_LIFECYCLE_OPERATOR_TOKEN=self.operator,
                        LOCALAPPDATA=str(self.dir / "local"), PYTHONIOENCODING="utf-8", FAKE_JARVIS_STARTS="ECO")
        self.env.pop("VORTEK_AUDIT_PATH", None)
        self.env.pop("VORTEK_INTEGRITY_MODE", None)
        self.script = str(Path(__file__).resolve().parents[1] / "scripts" / "vortek_runtime.py")
        self.common = [
            "--gateway-exe", GATEWAY_EXE, "--gateway-config", os.environ["VORTEK_GATEWAY_CONFIG"],
            "--jarvis-exe", str(jarvis), "--no-voice", "--model", "fake:1b", "--dev-unsigned-acceptance",
            "--ollama-url", f"http://127.0.0.1:{ollama.server_port}",
            "--gateway-port", str(_free_port()), "--platform-port", str(_free_port()),
            "--voice-port", str(_free_port()), "--allow-mock-providers", "--run-dir", str(outer.dir / "local" / "NORVAK" / "Runtime"),
        ]
        self.session = self.dir / "local" / "NORVAK" / "Runtime" / "session.json"

    def launcher(self) -> list[str]:
        # Strict ohne Signaturpruefung gibt es nur ueber diese Testnaht, nicht ueber eine Option.
        seam = ("import sys; sys.path.insert(0, sys.argv.pop(1)); import scripts.vortek_runtime as r; "
                "r.DEV_UNSIGNED_IDENTITIES = ('legacy', 'strict'); raise SystemExit(r.main())")
        return [sys.executable, "-c", seam, str(Path(self.script).parents[1])]

    def test_unsigned_exception_is_neither_ambient_nor_allowed_outside_legacy(self) -> None:
        command = [sys.executable, self.script, "preflight", *self.common]
        def run(env: dict) -> tuple[int, str]:
            done = subprocess.run(command, env=env, capture_output=True, text=True, encoding="utf-8", timeout=60)
            return done.returncode, done.stdout
        code, out = run(self.env)                       # Flag gesetzt, identity strict
        self.assertEqual(code, 1, out)
        self.assertIn("[FEHLT] dev-unsigned-nur-legacy", out)
        command += ["--identity", "legacy"]
        code, out = run(self.env)
        self.assertEqual(code, 0, out)
        code, out = run(dict(self.env, VORTEK_INTEGRITY_MODE="development_unsigned"))
        self.assertEqual(code, 1, out)
        self.assertIn("[FEHLT] integritaet-nicht-dauerhaft", out)
        command.remove("--dev-unsigned-acceptance")     # Standard bleibt Produktion
        code, out = run(self.env)
        self.assertEqual(code, 1, out)
        self.assertIn("ad04-trust-state", out)

    def run_cmd(self, command: str, *extra: str) -> tuple[int, str]:
        done = subprocess.run([*self.launcher(), command, *self.common, *extra], env=self.env,
                              capture_output=True, text=True, encoding="utf-8", timeout=180)
        return done.returncode, done.stdout + done.stderr

    def start(self) -> subprocess.Popen:
        log = open(self.dir / "supervisor.log", "w", encoding="utf-8")
        self.addCleanup(log.close)
        process = subprocess.Popen([*self.launcher(), "start", *self.common], env=self.env,
                                   stdout=log, stderr=subprocess.STDOUT)
        self.addCleanup(lambda: process.poll() is None and (self.run_cmd("stop"), process.wait(timeout=60)))
        ready = wait_for(lambda: self.session.is_file() or process.poll() is not None, 90.0)
        self.assertTrue(ready and process.poll() is None, (self.dir / "supervisor.log").read_text(encoding="utf-8"))
        return process

    def stop(self, process: subprocess.Popen) -> str:
        code, out = self.run_cmd("stop")
        self.assertEqual(code, 0, out)
        process.wait(timeout=60)
        text = (self.dir / "supervisor.log").read_text(encoding="utf-8")
        print(text)
        self.assertEqual(process.returncode, 0, text)
        self.assertNotIn("nicht sauber", text)
        return text

    def test_mock_providers_are_not_ready_for_a_real_session(self) -> None:
        command = [sys.executable, self.script, "preflight", *self.common, "--identity", "legacy"]
        command.remove("--allow-mock-providers")
        done = subprocess.run(command, env=self.env, capture_output=True, text=True, encoding="utf-8", timeout=60)
        self.assertEqual(done.returncode, 1, done.stdout)
        self.assertIn("[FEHLT] keine-mock-provider", done.stdout)
        live = Path(self.script).parents[1] / "ferrum-core" / "config" / "ferrum-gateway.live.toml"
        command[command.index("--gateway-config") + 1] = str(live)
        done = subprocess.run(command, env=self.env, capture_output=True, text=True, encoding="utf-8", timeout=60)
        self.assertIn("[OK] keine-mock-provider", done.stdout)
        self.assertIn("[FEHLT] ollama-endpunkt", done.stdout)   # Test-Ollama statt des festen Endpunkts

    def test_start_fails_closed_when_the_model_does_not_answer(self) -> None:
        self.env["FAKE_JARVIS_FAIL"] = "mode_blocked"
        code, out = self.run_cmd("start", "--identity", "legacy")
        self.assertEqual(code, 1, out)
        self.assertIn("Modellprobe fehlgeschlagen: mode_blocked: gesperrt", out)   # Meldung, nicht nur Code
        self.assertNotIn("VORTEK laeuft", out)
        self.assertFalse(self.session.is_file(), out)

    def test_legacy_start_switches_jarvis_to_local_before_reporting_ready(self) -> None:
        self.common += ["--identity", "legacy"]
        process = self.start()
        text = self.stop(process)
        self.assertIn("Modellprobe OK", text)
        self.assertIn('"op":"mode"', (self.dir / "jarvis.jsonl").read_text(encoding="utf-8").replace(" ", ""))

    def test_a_substitute_model_is_not_ready(self) -> None:
        self.env["FAKE_JARVIS_MODEL"] = "klein:1b"
        code, out = self.run_cmd("start", "--identity", "legacy")
        self.assertEqual(code, 1, out)
        self.assertIn("falsches_modell: klein:1b statt fake:1b", out)

    def test_cloud_modes_need_legacy_and_consent_needs_a_cloud_mode(self) -> None:
        code, out = self.run_cmd("preflight", "--mode", "hybrid")
        self.assertEqual(code, 1, out)
        self.assertIn("[FEHLT] cloud-nur-legacy", out)
        code, out = self.run_cmd("preflight", "--identity", "legacy", "--cloud-consent")
        self.assertIn("[FEHLT] freigabe-braucht-cloud-modus", out)

    def test_hybrid_without_a_cloud_key_is_not_ready(self) -> None:
        code, out = self.run_cmd("start", "--identity", "legacy", "--mode", "hybrid")
        self.assertEqual(code, 1, out)
        self.assertIn("Modus HYBRID nicht moeglich", out)
        self.assertNotIn("VORTEK laeuft", out)

    def test_stale_session_entry_does_not_block_stop(self) -> None:
        self.session.parent.mkdir(parents=True)
        self.session.write_text(json.dumps({"gatewayPort": _free_port(), "platformPort": _free_port()}), encoding="utf-8")
        code, out = self.run_cmd("stop")
        self.assertEqual(code, 0, out)
        self.assertIn("Veralteter Sitzungseintrag entfernt", out)

    def test_preflight_start_release_stop_and_clean_restart(self) -> None:
        code, out = self.run_cmd("preflight")
        self.assertEqual(code, 0, out)
        first = self.start()
        code, out = self.run_cmd("status")
        self.assertEqual(code, 0, out)
        self.assertIn("lifecycle_state_missing", out)
        code, out = self.run_cmd("release")
        self.assertEqual(code, 1, "ohne --confirm darf nichts freigegeben werden: " + out)
        code, out = self.run_cmd("release", "--confirm")
        self.assertEqual(code, 0, out)
        self.assertNotIn(self.operator, out + (self.dir / "supervisor.log").read_text(encoding="utf-8"))
        self.stop(first)
        second = self.start()
        code, out = self.run_cmd("status")
        print(out)
        self.assertIn("gesperrt=False", out, "geordneter Stopp muss einen sauberen Neustart erlauben")
        self.stop(second)


VOICE_EXE = os.environ.get("VORTEK_VOICE_EXE")


def _voice_config(source: Path, port: int, platform_url: str) -> str:
    """Produktionskonfiguration der Engine, aber Mock-STT/TTS, ohne Wake und Telemetrie."""
    section, out = "", []
    wanted = {
        ("server", "bind"): f'"127.0.0.1:{port}"',
        ("stt", "provider"): '"mock"', ("tts", "provider"): '"mock"',
        ("brain", "provider"): '"cognitive"', ("brain", "gateway_url"): f'"{platform_url}"',
        ("brain", "token_env"): '"NORVAK_VOICE_CHANNEL_TOKEN"',
        ("deterministic", "enabled"): "false", ("voice", "wake_word"): "false", ("wake", "engine"): '"stt"',
    }
    for line in source.read_text(encoding="utf-8").splitlines():
        if line.startswith("["):
            section = line.strip("[] ")
        key = line.split("=", 1)[0].strip()
        out.append(f"{key} = {wanted[(section, key)]}" if (section, key) in wanted else line)
    return "\n".join(out) + "\n"


@unittest.skipUnless(GATEWAY_EXE and VOICE_EXE, "VORTEK_GATEWAY_EXE/VORTEK_VOICE_EXE nicht gesetzt")
class TestRealVoiceEngine(TestIntegratedTurn):
    """Echtes Voice-Binary als Client und SSE-Quelle; kein Mikrofon, keine Audioausgabe."""

    real_voice = True

    def test_first_start_release_answer_follow_up_and_interrupt(self) -> None:
        def jarvis() -> str:
            return self.jarvis_log.read_text(encoding="utf-8") if self.jarvis_log.is_file() else ""

        def idle() -> bool:
            return self.voice_call("GET", "/v1/voice/status")[1].get("state") in ("idle", "follow_up") \
                and self.store.inference_gate.active_workers == 0

        def say(text: str) -> None:
            status, body = self.voice_call("POST", "/v1/voice/ask", {"text": text})
            self.assertEqual(status, 200, body)
            self.assertTrue(wait_for(lambda: text in jarvis(), 10.0), f"{text!r} erreicht JARVIS nicht; {self.state()}")

        if IDENTITY == "strict":
            self.release_quarantine()
        for text in ("Erkläre mir kurz die Photosynthese", "Und warum ist das wichtig"):
            say(text)
            self.assertTrue(wait_for(idle, 20.0), self.voice_call("GET", "/v1/voice/status"))
        self.assertTrue(self.store.voice_event_consumer.is_reliable())
        counters = self.store.voice_event_consumer.status()
        print("\nsse:", counters)
        print("presence:", json.dumps(self.store.get_presence_state(), ensure_ascii=False)[:600])
        self.assertFalse(self.store.inference_gate.is_quarantined(), self.state())

        if IDENTITY == "legacy":
            time.sleep(6.0)
        say("Erzähl mir eine lange Geschichte")
        status, body = self.voice_call("POST", "/v1/voice/interrupt", {})
        self.assertEqual(status, 200, body)
        self.assertTrue(wait_for(lambda: '"cancel"' in jarvis(), 10.0), "Abbruch erreicht das Kind nicht")
        wait_for(idle, 20.0)
        print("after interrupt:", self.state())
        if IDENTITY == "strict":
            self.assertIn("backend_end_unconfirmed", self.state())
            self.release_quarantine()
        time.sleep(1.5)
        say("Wie entsteht ein Regenbogen")
        self.assertTrue(wait_for(idle, 20.0))
        self.assertFalse(self.store.inference_gate.is_quarantined(), self.state())


@unittest.skipUnless(GATEWAY_EXE and VOICE_EXE, "VORTEK_GATEWAY_EXE/VORTEK_VOICE_EXE nicht gesetzt")
class TestFullChain(unittest.TestCase):
    """Launcher -> Gateway -> Plattform -> start-v06b.ps1 -> ferrum-voice.exe -> stop-v06b.ps1; ohne Mikrofon."""

    setUpBase = TestRuntimeLauncher.setUp
    launcher_cmd = TestRuntimeLauncher.launcher

    def setUp(self) -> None:
        self.setUpBase()
        runtime = self.dir / "ferrum"
        subprocess.run([sys.executable, "-m", "venv", "--without-pip", str(runtime / "voice-venv-v05")], check=True)
        engine = Path(VOICE_EXE).resolve().parents[2]
        self.ports = [_free_port(), _free_port()]
        config = self.dir / "voice.toml"
        config.write_text(_voice_config(engine / "config" / "voice-v06b.toml", self.ports[0], "http://127.0.0.1:1"),
                          encoding="utf-8")
        silence = self.dir / "silence.wav"
        with wave.open(str(silence), "wb") as wav:
            wav.setnchannels(1)
            wav.setsampwidth(2)
            wav.setframerate(16000)
            wav.writeframes(bytes(32000))
        self.env.update(FERRUM_RUNTIME_DIR=str(runtime), FERRUM_DIAG_DIR=str(self.dir / "diag"))
        common = [a for a in self.common if a != "--no-voice"]
        common[common.index("--voice-port") + 1] = str(self.ports[0])
        self.common = common + [
            "--identity", "legacy", "--voice-manager-port", str(self.ports[1]),
            "--voice-root", str(engine.parent), "--voice-config", str(config),
            "--voice-input-wav", str(silence), "--voice-null-output",
            # Lifecycle test without an imported voice; the product default needs the user's reference recording.
            "--voice-profile", "auto",
        ]
        self.platform_port = int(self.common[self.common.index("--platform-port") + 1])
        self.gateway_port = int(self.common[self.common.index("--gateway-port") + 1])

    launcher = TestRuntimeLauncher.launcher
    run_cmd = TestRuntimeLauncher.run_cmd
    start = TestRuntimeLauncher.start
    stop = TestRuntimeLauncher.stop

    def voice_call(self, method: str, path: str, body: dict | None = None) -> dict:
        token = (self.dir / "ferrum" / "gateway-token").read_text(encoding="ascii").strip()
        conn = http.client.HTTPConnection("127.0.0.1", self.ports[0], timeout=10)
        conn.request(method, path, body=None if body is None else json.dumps(body).encode(), headers={
            "Content-Type": "application/json", "Authorization": f"Bearer {token}",
        })
        raw = conn.getresponse().read().decode("utf-8", errors="replace")
        conn.close()
        return json.loads(raw or "{}")

    def all_ports_free(self) -> bool:
        return wait_for(lambda: all(_bindable(p) for p in (*self.ports, self.platform_port, self.gateway_port)), 30.0)

    def check_turn(self, text: str) -> None:
        source = self.voice_call("GET", "/v1/voice/status")["input"]
        self.assertEqual((source["source"], source["live"]), ("wav-file", False), source)
        self.voice_call("POST", "/v1/voice/ask", {"text": text})
        log = self.dir / "jarvis.jsonl"
        self.assertTrue(wait_for(lambda: log.is_file() and text in log.read_text(encoding="utf-8"), 20.0))

    def test_full_start_turn_stop_and_restart(self) -> None:
        for text in ("Erste Frage", "Zweite Frage nach Neustart"):
            process = self.start()
            self.check_turn(text)
            self.stop(process)
            self.assertTrue(self.all_ports_free(), "Prozesse oder Ports bleiben zurueck")

    def test_gateway_death_ends_the_whole_session(self) -> None:
        process = self.start()
        self.check_turn("Vor dem Gateway-Ausfall")
        session = json.loads(self.session.read_text(encoding="utf-8"))
        os.kill(session["gatewayPid"], signal.SIGTERM)   # Windows: TerminateProcess
        self.assertEqual(process.wait(timeout=120), 1)
        self.assertTrue(self.all_ports_free(), "Prozesse oder Ports bleiben zurueck")
        self.assertFalse(self.session.exists())


@unittest.skipUnless(GATEWAY_EXE, "VORTEK_GATEWAY_EXE nicht gesetzt")
class TestFailureCases(TestIntegratedTurn):
    """R07-10 mit Fixtures (legacy): Absturz des JARVIS-Kinds und echtes 25-s-Zeitlimit."""

    def test_first_start_release_answer_follow_up_and_interrupt(self) -> None:
        if IDENTITY != "legacy":
            self.skipTest("R07-10 wird fuer die Legacy-Abnahme vorbereitet")
        time.sleep(6.0)
        for label, text in (("Kind-Absturz", "jetzt kommt ein Absturz"), ("Zeitlimit", "eine ewig lange Geschichte")):
            began = time.monotonic()
            conn = http.client.HTTPConnection("127.0.0.1", self.server.server_port, timeout=60)
            conn.request("POST", "/v1/jarvis/ask", body=json.dumps({"text": text, "requestId": f"f-{int(began)}"}).encode(),
                         headers={"Content-Type": "application/json", "Authorization": f"Bearer {self.voice_token}c"})
            failed = conn.getresponse().read().decode("utf-8", errors="replace")
            conn.close()
            print(f"\n{label}: {time.monotonic() - began:.1f}s {self.state()} {failed.strip()[-300:]}")
            self.assertNotIn("Antwort auf", failed)
            time.sleep(1.5)
            following = self.ask("Wie entsteht ein Regenbogen", f"after-{int(began)}")
            print(f"nach {label}: {self.state()}")
            self.assertIn("Antwort auf", following, self.state())


if __name__ == "__main__":
    unittest.main()
