"""V06C-EARLY: offline tests for the calibration center proxy and UI shell.

The manager is started on a loopback test port with a fake engine_request.
No engine, no microphone, no LLM and no personal data are touched.
"""
from __future__ import annotations

import json
import sys
import threading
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


class CalibrationProxyTest(unittest.TestCase):
    def setUp(self) -> None:
        self.calls: list[tuple[str, str, dict | None]] = []
        self.next_response: tuple[int, dict] = (200, {"ok": True, "calibration": {"schema": "vortek.voice.calibration.v1", "phase": "idle"}})
        self.patch = mock.patch.object(manager, "engine_request", side_effect=self._fake_engine)
        self.patch.start()
        self.server = ThreadingHTTPServer(("127.0.0.1", 0), manager.Handler)
        self.port = self.server.server_address[1]
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)
        self.thread.start()

    def tearDown(self) -> None:
        self.server.shutdown()
        self.server.server_close()
        self.patch.stop()

    def _fake_engine(self, method: str, path: str, body: dict | None = None, timeout: float = 60.0):
        self.calls.append((method, path, body))
        return self.next_response

    def call(self, method: str, path: str, body: dict | bytes | None = None, content_type: str | None = "application/json"):
        data = None
        headers = {}
        if body is not None:
            data = body if isinstance(body, bytes) else json.dumps(body).encode("utf-8")
            if content_type:
                headers["Content-Type"] = content_type
        req = urllib.request.Request(f"http://127.0.0.1:{self.port}{path}", data=data, headers=headers, method=method)
        try:
            with urllib.request.urlopen(req, timeout=5) as resp:
                raw = resp.read()
                ctype = resp.headers.get("Content-Type", "")
                return resp.status, (json.loads(raw) if "json" in ctype else raw.decode("utf-8")), ctype
        except urllib.error.HTTPError as e:
            raw = e.read()
            return e.code, json.loads(raw) if raw else {}, e.headers.get("Content-Type", "")

    def test_calibration_page_served_with_required_safety_and_controls(self):
        status, html, ctype = self.call("GET", "/calibration")
        self.assertEqual(status, 200)
        self.assertIn("text/html", ctype)
        required = [
            "Kalibrierung ist eine Komfort- und Qualitätsfunktion, keine Authentisierung.",
            "Kalibrierung läuft – Assistent hört nicht auf Befehle",
            "Einwilligung",
            "Opt-in",
            "Echo-Schutz (AEC) ist nicht aktiv",
            "Standard-Stoppphrasen",
            "Weiter zur Echo-Prüfung",
            "Ausgewählte Einstellungen nur für diese Sitzung übernehmen",
            "Ausgewählte Einstellungen im Profil speichern (Opt-in)",
            "Alles auf Standard zurücksetzen",
            "Gespeichertes Profil löschen",
            "LLM-unabhängiger Akustik-Testmodus",
            "Ollama und jedes andere LLM werden nicht aufgerufen",
            "Test starten (TTS)",
            "Test abbrechen",
            "Fixture",
            "Echo-Guard",
            "Echo-Referenz",
            "Akzeptanz",
            "Akzeptanzschwelle",
            "Abstand zur Akzeptanzschwelle",
            "Ablehnungsgrund",
            "Beendet durch",
            "Erkannte Sprache",
            "Gesamtdauer",
            "TTS-Vorbereitung",
            "Testfenster",
            "Abschluss (stiller Nachlauf)",
            "Mit Hinweis fortfahren",
            "accept_noise_warning",
            "Mit Standardwerten fortfahren",
            "Schritt überspringen (Standardwert)",
            "Zusammenfassung der übernommenen und übersprungenen Einstellungen",
            "Persönliche Sitzungskalibrierung zurücksetzen",
            "reopen_",
            "Grundrauschen erneut",
            "continue_standard",
            "adopt_steps",
            "selectedSteps",
            "Pegelauffällige Frames (live, technisch + relativ)",
            "Grundrauschmessung eingeschränkt geeignet",
            "automatisch auf höchstens 6 Sekunden verlängert",
            "allow_adaptive_double_talk",
            "suppress_echo_tail",
            "allow_no_reference_quiet",
            "noise_outliers_max",
            "noise_relative_dips_max",
            "noise_speech_max",
            "noise_silence_max",
            "noise_missing_frames_max",
            "noise_audio_errors_max",
            "noise_zero_frames_max",
            "noise_active_reference_valid",
            "noise_interruptions_max",
            "noise_interruption_longest_max",
            "geeignet (Suitable)",
            "eingeschränkt geeignet (Limited)",
            "ungeeignet (Unsuitable)",
            "Ziel 6 dB; weitere Warnschwelle 9 dB",
            "Relative Pegelabfälle (statistisch, keine Unterbrechung)",
            "Ausgefallene Frames (Null + nahezu stumm)",
            "Technische Signalunterbrechungen (fehlend + still)",
            "Signalintegrität &amp; Messdiagnose",
            "Run-ID",
            "p10 / p50 / p90 (alle Frames, Untergrenze −140)",
            "Aktiver Median (Referenz)",
            "Numerische Untergrenze (−140 dBFS)",
            "Echte digitale Nullwerte",
            "Nahezu stumm (< −120 dBFS)",
            "Absolut still (Null + nahezu stumm)",
            "Relative Pegelabfälle",
            "Pre-AEC (roh)",
            "Post-AEC",
            "Delta Pre/Post-AEC",
            "Signalunterbrechungen",
            "Fehlende Frames",
            "längste ",
            "Audiofehler (CPAL) im Messlauf",
            "aria-live",
            'role="alert"',
            "focus-visible",
            "Pre-Roll",
        ]
        for needle in required:
            self.assertIn(needle, html, f"UI-Text fehlt: {needle}")
        # No external resources, no raw HTML injection, no direct engine URL/token in the page.
        self.assertNotIn("http://", html)
        self.assertNotIn("https://", html)
        self.assertNotIn("innerHTML", html)
        self.assertNotIn("<script src", html)
        self.assertNotIn("Bearer", html)
        self.assertNotIn("vortek.voice.calibration", html)

    def test_index_links_to_calibration_center(self):
        html = (V06B / "web" / "index.html").read_text(encoding="utf-8")
        self.assertIn('href="/calibration"', html)
        self.assertIn("Kalibrierung", html)

    def test_get_calibration_status_proxies_engine(self):
        status, data, _ = self.call("GET", "/api/engine/calibration")
        self.assertEqual(status, 200)
        self.assertEqual(data["calibration"]["schema"], "vortek.voice.calibration.v1")
        self.assertEqual(self.calls, [("GET", "/v1/voice/calibration", None)])

    def test_post_routes_proxy_with_json_body(self):
        routes = {
            "/api/engine/calibration/session": "/v1/voice/calibration/session",
            "/api/engine/calibration/session/step": "/v1/voice/calibration/session/step",
            "/api/engine/calibration/session/apply": "/v1/voice/calibration/session/apply",
            "/api/engine/calibration/reset": "/v1/voice/calibration/reset",
            "/api/engine/calibration/acoustic-test": "/v1/voice/calibration/acoustic-test",
            "/api/engine/calibration/acoustic-test/abort": "/v1/voice/calibration/acoustic-test/abort",
        }
        body = {"consent": True, "save_opt_in": False}
        for ui_path, engine_path in routes.items():
            with self.subTest(ui_path=ui_path):
                self.calls.clear()
                status, _, _ = self.call("POST", ui_path, body)
                self.assertEqual(status, 200)
                self.assertEqual(self.calls, [("POST", engine_path, body)])

    def test_delete_routes_and_profile_query_passthrough(self):
        status, _, _ = self.call("DELETE", "/api/engine/calibration/session")
        self.assertEqual(status, 200)
        status, _, _ = self.call("DELETE", "/api/engine/calibration/profile?confirm=true")
        self.assertEqual(status, 200)
        self.assertEqual(
            self.calls,
            [
                ("DELETE", "/v1/voice/calibration/session", None),
                ("DELETE", "/v1/voice/calibration/profile?confirm=true", None),
            ],
        )

    def test_post_requires_json_and_unknown_routes_are_blocked(self):
        status, data, _ = self.call("POST", "/api/engine/calibration/session", b"consent=true", content_type="text/plain")
        self.assertEqual(status, 415)
        self.assertEqual(data["error"], "content_type_must_be_application_json")
        self.assertEqual(self.calls, [])
        for method, path in [
            ("POST", "/api/engine/calibration/unknown"),
            ("GET", "/api/engine/calibration/../../v1/voice/status"),
            ("GET", "/api/engine/calibration/acoustic-test/abort"),
        ]:
            with self.subTest(path=path):
                status, _, _ = self.call(method, path, {"x": 1} if method == "POST" else None)
                self.assertEqual(status, 404)
        self.assertEqual(self.calls, [])

    def test_engine_errors_pass_through_status_and_body(self):
        self.next_response = (409, {"error": {"code": "calib_session_active", "message": "Es läuft bereits eine Kalibrierungssitzung", "retryable": False}})
        status, data, _ = self.call("POST", "/api/engine/calibration/session", {"consent": True})
        self.assertEqual(status, 409)
        self.assertEqual(data["error"]["code"], "calib_session_active")


if __name__ == "__main__":
    unittest.main(verbosity=2)
