"""Echter Plattform-Client gegen das Hybrid-Gateway. Cloud und JARVIS sind lokale Mocks.

VORTEK_GATEWAY_EXE: zu pruefendes Gateway; PYTHONPATH muss die Plattform (evolution_platform) enthalten.
"""
from __future__ import annotations

if __name__ == "__main__":
    import _isolate  # noqa: F401,E402 - direkter Aufruf: Profilisolation
import json
import os
import socket
import subprocess
import sys
import tempfile
import threading
import time
import unittest
from unittest import mock
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

from evolution_platform.server import _gateway_stream_ask, _routing_summary, create_platform_server

GATEWAY = os.environ.get("VORTEK_GATEWAY_EXE")
TOKEN = "e2e-gateway-token-000000000000000000"

FAKE_JARVIS = r'''
import json, sys
def out(i, event, data):
    print(json.dumps({"id": i, "event": event, "data": data}), flush=True)
for line in sys.stdin:
    r = json.loads(line)
    i, op = r.get("id", 0), r.get("op")
    if op == "preview":
        out(i, "done", {"targetPath": "local_model"})
    elif op == "capabilities":
        out(i, "done", {"contextTurns": 1})
    elif op == "ask":
        out(i, "start", {"kind": "local_chat", "provider": "llama.cpp", "model": "fake"})
        out(i, "delta", {"text": "Lokale Antwort"})
        out(i, "done", {"kind": "local_chat"})
    else:
        out(i, "done", {"protocol": "e01b-stdio/1", "connected": True, "mode": "ECO", "active": None, "state": "ready"})
'''


class Cloud(BaseHTTPRequestHandler):
    hang = False
    closed = threading.Event()

    def log_message(self, *args) -> None:
        pass

    def do_POST(self) -> None:
        self.rfile.read(int(self.headers["Content-Length"]))
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()

        def send(line: str) -> None:
            self.wfile.write(line.encode() + b"\n\n")
            self.wfile.flush()

        def chunk(text: str) -> str:
            return "data: " + json.dumps({"id": "c", "model": "m", "choices": [{"index": 0, "delta": {"content": text}}]})

        try:
            send(chunk("Cloud "))
            while Cloud.hang:
                time.sleep(0.05)
                send(": ping")
            send(chunk("Antwort"))
            send("data: [DONE]")
        except OSError:
            Cloud.closed.set()


def free_port() -> int:
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]


@unittest.skipUnless(GATEWAY, "VORTEK_GATEWAY_EXE nicht gesetzt")
class TestPlatformAgainstHybridGateway(unittest.TestCase):
    def setUp(self) -> None:
        tmp = tempfile.TemporaryDirectory(prefix="vortek-hybrid-", ignore_cleanup_errors=True)
        self.addCleanup(tmp.cleanup)
        self.dir = Path(tmp.name)
        Cloud.hang = False
        Cloud.closed.clear()
        cloud = ThreadingHTTPServer(("127.0.0.1", 0), Cloud)
        cloud.daemon_threads = True
        threading.Thread(target=cloud.serve_forever, daemon=True).start()
        self.addCleanup(cloud.server_close)
        self.addCleanup(cloud.shutdown)
        self.cloud_url = f"http://127.0.0.1:{cloud.server_port}/v1"

    def start(self, mode: str, voice_opt_in: bool) -> str:
        (self.dir / "fake_jarvis.py").write_text(FAKE_JARVIS, encoding="utf-8")
        jarvis = self.dir / "ferrum-jarvis.cmd"
        jarvis.write_text(f'@"{sys.executable}" -u "{self.dir / "fake_jarvis.py"}"\r\n', encoding="utf-8")
        port = free_port()
        config = self.dir / "gateway.toml"
        config.write_text(f'''
[server]
bind = "127.0.0.1"
port = {port}
[auth]
token_env = "FERRUM_GATEWAY_TOKEN"
[routing]
mode = "{mode}"
cloud_opt_in = {"true" if mode != "local" else "false"}
[voice_routing]
cloud_opt_in = {"true" if voice_opt_in else "false"}
[[providers]]
kind = "nvidia_nim"
name = "nvidia-e2e"
base_url = "{self.cloud_url}"
model = "nvidia/e2e-model"
[jarvis]
enabled = true
binary = '{jarvis}'
''', encoding="utf-8")
        env = {k: v for k, v in os.environ.items() if not k.startswith(("FERRUM_", "NVIDIA_"))}
        env.update(FERRUM_GATEWAY_TOKEN=TOKEN, NVIDIA_API_KEY="nvapi-e2e-fake", FERRUM_BRAIN_LAB="5",
                   FERRUM_GATEWAY_USAGE_FILE=str(self.dir / "usage.json"))
        log = (self.dir / "gateway.log").open("w")
        self.addCleanup(log.close)
        process = subprocess.Popen([GATEWAY, "--config", str(config)], env=env, stdout=log, stderr=log, cwd=self.dir)
        self.addCleanup(process.wait)
        self.addCleanup(process.kill)
        deadline = time.monotonic() + 15
        while time.monotonic() < deadline:
            with socket.socket() as sock:
                if sock.connect_ex(("127.0.0.1", port)) == 0:
                    return f"http://127.0.0.1:{port}"
            self.assertIsNone(process.poll(), (self.dir / "gateway.log").read_text(errors="replace"))
            time.sleep(0.05)
        self.fail("Gateway startet nicht")

    def test_interface_selects_mode_and_consent_without_restart(self) -> None:
        base = self.start("hybrid", True)
        server, _ = create_platform_server(port=free_port(), gateway_port=int(base.rsplit(":", 1)[1]), gateway_token=TOKEN)
        self.addCleanup(server.server_close)
        store = server.state_store
        status, view = store.cloud_routing()
        self.assertEqual((status, view["mode"], view["cloud_consent"]), (200, "hybrid", "per_request"), view)
        self.assertNotIn("nvapi", json.dumps(view))
        self.assertEqual(view["resources"]["schema"], "vortek.runtime-resources.v1", view)
        question = {"text": "Analysiere bitte zwei Sortierverfahren", "requestId": "e2e"}
        ask = lambda: _gateway_stream_ask(base, question, TOKEN, None, 20.0, threading.Event(), {})[1]["data"]
        self.assertEqual(ask()["text"], "Lokale Antwort")
        self.assertEqual(store.cloud_routing({"cloud_consent": True})[1]["cloud_consent"], "granted")
        self.assertEqual(ask()["text"], "Cloud Antwort")
        self.assertEqual(store.cloud_routing()[1]["last_route"]["provider_class"], "cloud")
        self.assertEqual(store.cloud_routing({"cloud_consent": False})[1]["cloud_consent"], "revoked")
        self.assertEqual(ask()["text"], "Lokale Antwort")
        self.assertEqual(store.cloud_routing({"mode": "local"})[1]["mode"], "local")
        for bad in ({}, {"mode": "turbo"}, {"cloud_consent": "1"}, {"persist": True}):
            self.assertEqual(store.cloud_routing(bad)[0], 400, bad)

    def test_routing_display_fields_and_refusal_do_not_lock_inference(self) -> None:
        base = self.start("hybrid", True)
        _, body, _, _ = self.ask(base)
        shown = _routing_summary(body["data"])
        self.assertEqual((shown["providerClass"], shown["provider"], shown["model"]),
                         ("cloud", "nvidia-e2e", "nvidia/e2e-model"), shown)
        self.assertTrue(shown["reasonText"] and shown["localContext"] is True, shown)
        self.assertIsNone(_routing_summary({"text": "x"}))

        abort, telemetry = threading.Event(), {}
        status, body, error = _gateway_stream_ask(
            self.start("cloud", True), {"text": "Analysiere was ein gutes Passwort ausmacht", "requestId": "e2e", "allow_cloud_context": True},
            TOKEN, None, 20.0, abort, telemetry)
        self.assertEqual((status, error), (502, "mode_blocked"), body)
        self.assertEqual(_routing_summary(body["error"])["providerClass"], "none")
        # None = nichts gestartet; False wuerde die lokale Inferenz sperren.
        self.assertIsNone(telemetry["backend_end_confirmed"], telemetry)

    def ask(self, base: str, abort_after: float | None = None):
        abort, telemetry = threading.Event(), {}
        if abort_after is not None:
            threading.Timer(abort_after, abort.set).start()
        status, body, error = _gateway_stream_ask(
            base, {"text": "Analysiere bitte zwei Sortierverfahren", "requestId": "e2e", "allow_cloud_context": True},
            TOKEN, None, 20.0, abort, telemetry)
        return status, body, error, telemetry

    def test_cloud_turn_is_complete_and_confirmed(self) -> None:
        status, body, error, tele = self.ask(self.start("hybrid", True))
        self.assertEqual((status, error), (200, None), body)
        data = body["data"]
        self.assertEqual((data["text"], data["provider"], data["model"]),
                         ("Cloud Antwort", "nvidia-e2e", "nvidia/e2e-model"))
        self.assertEqual(data["routing"]["reason"], "hybrid_complex_task_cloud")
        self.assertEqual((tele["backend_end_confirmed"], tele["backend_state"]), (True, "done_received"))

    def test_platform_cancel_stops_the_cloud_turn_and_confirms_the_end(self) -> None:
        base = self.start("hybrid", True)
        time.sleep(5.5)  # die Plattform bestaetigt Abbrueche erst ab 5 s Gateway-Laufzeit
        Cloud.hang = True
        status, _, error, tele = self.ask(base, abort_after=0.8)
        self.assertEqual((status, error), (499, "cancelled"), tele)
        self.assertEqual(tele["cancel_result"], "acked", tele)
        self.assertIs(tele["backend_end_confirmed"], True, tele)
        self.assertTrue(Cloud.closed.wait(3.0), "Verbindung zum Cloud-Mock blieb offen")
        Cloud.hang = False
        self.assertEqual(self.ask(base)[1]["data"]["text"], "Cloud Antwort")

    def test_default_and_missing_voice_opt_in_stay_local(self) -> None:
        for mode, opt_in in (("local", True), ("hybrid", False)):
            status, body, _, tele = self.ask(self.start(mode, opt_in))
            self.assertEqual((status, body["data"]["text"]), (200, "Lokale Antwort"), (mode, opt_in, body))
            self.assertIs(tele["backend_end_confirmed"], True)


if __name__ == "__main__":
    unittest.main()
