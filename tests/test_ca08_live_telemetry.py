"""CA08: ein signierter Core-Snapshot erreicht ueber Gateway-Abruf und Berechtigung die gesprochene Antwort.

SYNTHETISCH: das Gateway ist nachgebildet; die Werte sind keine Messwerte.
"""

from __future__ import annotations

if __name__ == "__main__":
    import _isolate  # noqa: F401,E402 - direkter Aufruf: Profilisolation
import json
import re
import sys
import threading
import time
import unittest
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

from test_ca07d1_cognitive_transport import RouteBase  # noqa: E402

GATEWAY_TOKEN = "ca08-gateway-token-000000000000"


def envelope(*, live: bool, age_ms: int = 100) -> dict:
    """Form von `GET /v1/jarvis/telemetry` (ferrum-gateway, build_jarvis_telemetry)."""
    state = "fresh" if live else "stale"
    return {"proto": "test", "type": "telemetry.snapshot", "data": {
        "schema": "ferrum.telemetry.snapshot.v1", "source": "ferrum-core", "trust": "j04sig2-signed",
        "live": live, "observedAt": int(time.time() * 1000) - age_ms, "staleAfterMs": 5000,
        "values": {"gpuTempC": 47.0} if live else {},
        "readings": {"gpuTemp": {"state": state, "value": 47.0, "ageMs": age_ms}},
    }}


class LiveTelemetry(RouteBase):
    def setUp(self):
        super().setUp()
        self.payload = envelope(live=True)
        self.seen: list[tuple[str, str]] = []
        test = self

        class Gateway(BaseHTTPRequestHandler):
            def log_message(self, *args):
                pass

            def do_GET(self):
                test.seen.append((self.path, self.headers.get("Authorization", "")))
                body = json.dumps(test.payload).encode()
                self.send_response(200 if test.payload else 503)
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

        gateway = ThreadingHTTPServer(("127.0.0.1", 0), Gateway)
        gateway.daemon_threads = True
        threading.Thread(target=gateway.serve_forever, kwargs={"poll_interval": 0.05}, daemon=True).start()
        self.addCleanup(gateway.server_close)
        self.addCleanup(gateway.shutdown)
        self.store.runtime.gateway_port = gateway.server_port
        self.store.runtime.gateway_token = GATEWAY_TOKEN

    def spoken(self, request_id: str) -> str:
        status, _headers, raw = self.ask({"text": "Wie warm ist meine Grafikkarte?", "requestId": request_id})
        self.assertEqual(200, status, raw)
        text = "".join(str((e.get("data") or {}).get("text") or "") for e in self.events(raw))
        # The capture time and age are digits too ("14:47:21" contains the value 47): drop them.
        return re.sub(r"\d{4}-\d\d-\d\dT[\d:.]+Z|Alter: \d+ ms", "", text)

    def test_a_fresh_signed_value_is_spoken(self):
        self.assertIn("47", self.spoken("t-fresh"))
        self.assertIn(("/v1/jarvis/telemetry", f"Bearer {GATEWAY_TOKEN}"), self.seen)
        self.assertEqual([], self.chat_calls)

    def test_a_stale_or_missing_snapshot_is_never_spoken_as_a_value(self):
        self.assertIn("47", self.spoken("t-first"))   # ein frueherer Wert darf nicht haengen bleiben
        for index, payload in enumerate((envelope(live=False), envelope(live=True, age_ms=60_000), {})):
            with self.subTest(index=index):
                self.payload = payload
                self.assertNotIn("47", self.spoken(f"t-stale-{index}"))


if __name__ == "__main__":
    unittest.main()
