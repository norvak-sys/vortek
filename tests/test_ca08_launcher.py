"""CA08: `stop` raeumt auch den Rest einer hart geschlossenen Sitzung auf (Monitor auf 8791)."""

from __future__ import annotations

if __name__ == "__main__":
    import _isolate  # noqa: F401,E402 - direkter Aufruf: Profilisolation
import contextlib
import io
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

REPO_ROOT = Path(__file__).resolve().parent.parent
if str(REPO_ROOT / "scripts") not in sys.path:
    sys.path.insert(0, str(REPO_ROOT / "scripts"))

import vortek_runtime  # noqa: E402


class StopLeftovers(unittest.TestCase):
    def stop(self, *, busy: set[int], script_exit: int = 0):
        calls: list[str] = []

        def run_script(args, script, env, extra, log):
            calls.append(script)
            return script_exit

        with tempfile.TemporaryDirectory() as tmp:
            args = vortek_runtime.build_parser().parse_args(["stop", "--run-dir", tmp])
            output = io.StringIO()
            with mock.patch.object(vortek_runtime, "_port_free", lambda port: port not in busy), \
                    mock.patch.object(vortek_runtime, "_run_voice_script", run_script), \
                    contextlib.redirect_stdout(output):
                code = vortek_runtime.cmd_stop(args)
        return code, calls, output.getvalue()

    def test_a_leftover_monitor_is_stopped_by_the_existing_script(self):
        code, calls, text = self.stop(busy={8791})
        self.assertEqual((0, ["stop-v06b.ps1"]), (code, calls))
        self.assertIn("Rest", text)

    def test_nothing_is_started_when_nothing_is_left(self):
        code, calls, text = self.stop(busy=set())
        self.assertEqual((0, []), (code, calls))
        self.assertIn("Keine laufende Sitzung", text)

    def test_a_failed_cleanup_is_reported_as_failure(self):
        code, _calls, text = self.stop(busy={8788, 8791}, script_exit=1)
        self.assertEqual(1, code)
        self.assertIn("unvollstaendig", text)


class HybridSelection(unittest.TestCase):
    """Moduswahl des Starts: ohne gespeicherten Schluessel nichts, Freigabe nur auf ausdrueckliche Option."""

    def select(self, *, key: bool, consent: bool, adopted: bool = True):
        posted: list[dict] = []

        def request(url, token, body=None, timeout=5.0):
            if url.endswith("/v1/status"):
                return 200, {"providers": [{"provider_class": "cloud", "key_present": key}]}
            posted.append(body)
            return 200, {"mode": body["mode"], "cloud_opt_in": adopted}

        with mock.patch.object(vortek_runtime, "_request", request):
            return vortek_runtime._select_session("http://127.0.0.1:1", "t", "hybrid", consent), posted

    def test_without_a_stored_key_nothing_is_selected(self):
        failure, posted = self.select(key=False, consent=True)
        self.assertIn("Schluessel", failure)
        self.assertEqual([], posted)

    def test_consent_is_sent_only_with_the_explicit_option(self):
        self.assertEqual(("", [{"mode": "hybrid"}]), self.select(key=True, consent=False))
        self.assertEqual(("", [{"mode": "hybrid", "cloud_consent": True}]), self.select(key=True, consent=True))

    def test_a_gateway_that_does_not_adopt_the_mode_is_a_failure(self):
        self.assertIn("nicht uebernommen", self.select(key=True, consent=True, adopted=False)[0])


if __name__ == "__main__":
    unittest.main()
