"""CA09: der regulaere Signaturweg mit eigenem Schluessel, ohne Ausnahme und ohne Testschluessel.

Alle Dateien liegen in einem Temp-Ordner; der Schluessel entsteht je Lauf neu.
"""

from __future__ import annotations

if __name__ == "__main__":
    import _isolate  # noqa: F401,E402 - direkter Aufruf: Profilisolation
import contextlib
import http.client
import io
import json
import os
import subprocess
import sys
import tempfile
import threading
import unittest
from pathlib import Path
from unittest import mock

REPO_ROOT = Path(__file__).resolve().parent.parent
for extra in (REPO_ROOT, REPO_ROOT / "scripts"):
    if str(extra) not in sys.path:
        sys.path.insert(0, str(extra))

import vortek_runtime  # noqa: E402
from evolution_platform.server import create_platform_server  # noqa: E402
from evolution_platform.vortek.integrity import IntegrityError, verify_registry_bundle  # noqa: E402

ADMIN = REPO_ROOT / "scripts" / "ad04_trust_admin.py"


def admin(folder: Path, *args: str) -> tuple[int, dict]:
    done = subprocess.run([sys.executable, str(ADMIN), *args, "--trust-dir", str(folder)],
                          capture_output=True, text=True, timeout=60, cwd=REPO_ROOT)
    return done.returncode, json.loads(done.stdout or "{}")


class OperatorTrust(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.folder = Path(temp.name) / "Trust"

    def env(self, **extra):
        values = {"VORTEK_TRUST_STORE_PATH": str(self.folder / "trust-store.v1.json"),
                  "VORTEK_TRUST_STATE_PATH": str(self.folder / "trust-state.v1.json"),
                  "VORTEK_SIGNATURE_ENVELOPE_PATH": str(self.folder / "vortek.signature-envelope.v1.json"), **extra}
        patcher = mock.patch.dict(os.environ, values, clear=False)
        patcher.start()
        os.environ.pop("VORTEK_INTEGRITY_MODE", None)
        if "VORTEK_INTEGRITY_MODE" in extra:
            os.environ["VORTEK_INTEGRITY_MODE"] = extra["VORTEK_INTEGRITY_MODE"]
        self.addCleanup(patcher.stop)

    def files(self) -> dict[str, bytes]:
        return {p.name: p.read_bytes() for p in sorted(self.folder.iterdir())}

    def test_init_yields_a_production_verified_stand_without_exposing_the_key(self):
        code, out = admin(self.folder, "init", "--confirm")
        self.assertEqual((0, True), (code, out.get("ok")), out)
        self.env()
        bundle = verify_registry_bundle(commit_state=False)
        self.assertEqual(("signed_verified", "production", "norvak-owner"),
                         (bundle.integrity_status, bundle.mode, bundle.publisher_id))
        self.assertNotEqual(vortek_runtime._TEST_KEY_ID, out["key_id"])
        self.assertNotIn("seed", json.dumps(out))
        protected = (self.folder / "signing-key.v1.dpapi").read_bytes()
        self.assertGreater(len(protected), 100)   # DPAPI-Blob, kein 32-Byte-Seed und kein Hex

    def test_nothing_is_overwritten_and_confirmation_is_required(self):
        code, out = admin(self.folder, "init")
        self.assertEqual((1, "integrity_bootstrap_required"), (code, out["error_code"]))
        self.assertFalse(self.folder.exists())
        self.assertEqual(0, admin(self.folder, "init", "--confirm")[0])
        before = self.files()
        code, out = admin(self.folder, "init", "--confirm")
        self.assertEqual(1, code)
        self.assertIn("already_present", out["detail"])
        self.assertEqual(before, self.files())

    def test_sign_again_works_and_a_foreign_key_is_refused(self):
        self.assertEqual(0, admin(self.folder, "init", "--confirm")[0])
        self.assertEqual(0, admin(self.folder, "sign", "--confirm")[0])
        other = self.folder.parent / "Other"
        self.assertEqual(0, admin(other, "init", "--confirm")[0])
        before = self.files()
        code, out = admin(self.folder, "sign", "--confirm", "--key", str(other / "signing-key.v1.dpapi"))
        self.assertEqual((1, "integrity_key_unknown"), (code, out["error_code"]))
        self.assertEqual(before, self.files())

    def test_the_committed_test_envelope_is_not_accepted_by_the_operator_store(self):
        self.assertEqual(0, admin(self.folder, "init", "--confirm")[0])
        self.env()
        os.environ.pop("VORTEK_SIGNATURE_ENVELOPE_PATH")
        with self.assertRaises(IntegrityError) as caught:
            verify_registry_bundle(commit_state=False)
        self.assertIn(caught.exception.code, ("integrity_publisher_unknown", "integrity_key_unknown"))

    def test_an_envelope_path_inside_the_repository_or_relative_is_refused(self):
        self.assertEqual(0, admin(self.folder, "init", "--confirm")[0])
        for bad in (str(REPO_ROOT / "contracts" / "vortek" / "vortek.signature-envelope.v1.json"), "envelope.json"):
            with self.subTest(bad=bad):
                self.env(VORTEK_SIGNATURE_ENVELOPE_PATH=bad)
                with self.assertRaises(IntegrityError):
                    verify_registry_bundle(commit_state=False)

    def platform(self):
        server, token = create_platform_server(port=0, auth_token="ca09-general-token-0000000000000000",
                                               voice_channel_token="ca09-voice-token-000000000000000000")
        thread = threading.Thread(target=server.serve_forever, kwargs={"poll_interval": 0.05}, daemon=True)
        thread.start()
        self.addCleanup(server.server_close)
        self.addCleanup(server.shutdown)
        server.state_store.runtime.gateway_port = 1
        return server, token

    def select(self, server, token, body) -> tuple[int, dict]:
        connection = http.client.HTTPConnection("127.0.0.1", server.server_port, timeout=8)
        connection.request("POST", "/v1/voice/session", body=json.dumps(body).encode(), headers={
            "Host": f"127.0.0.1:{server.server_port}", "Authorization": f"Bearer {token}",
            "Content-Type": "application/json"})
        response = connection.getresponse()
        data = json.loads(response.read() or b"{}")
        connection.close()
        return response.status, data

    def test_the_platform_starts_signed_and_only_then_offers_cloud_modes(self):
        self.assertEqual(0, admin(self.folder, "init", "--confirm")[0])
        self.env()
        server, token = self.platform()
        store = server.state_store
        self.assertIsNone(store.action_init_error)
        self.assertEqual("signed_verified", store.action_registry.integrity_status)
        for body in ({"mode": "hybrid"}, {"cloud_consent": True}):
            status, data = store.cloud_routing(body)
            self.assertEqual((503, "gateway_unavailable"), (status, data["error"]))   # bis zum Gateway durchgelassen

    def test_unsigned_development_stays_local(self):
        self.env(VORTEK_INTEGRITY_MODE="development_unsigned")
        server, token = self.platform()
        for body in ({"mode": "hybrid"}, {"mode": "cloud"}, {"cloud_consent": True}):
            with self.subTest(body=body):
                status, data = server.state_store.cloud_routing(body)
                self.assertEqual((403, "unsigned_development_local_only"), (status, data["error"]))
        status, data = server.state_store.cloud_routing({"mode": "local", "cloud_consent": False})
        self.assertNotEqual(403, status)

    def checks(self, *argv: str) -> dict[str, tuple[bool, str]]:
        args = vortek_runtime.build_parser().parse_args(["preflight", *argv])
        with contextlib.redirect_stdout(io.StringIO()):
            return {name: (ok, note) for name, ok, note in vortek_runtime.preflight(args)}

    def test_preflight_refuses_unsigned_hybrid_and_verifies_the_signature(self):
        hybrid = self.checks("--identity", "legacy", "--mode", "hybrid", "--dev-unsigned-acceptance")
        self.assertFalse(hybrid["dev-unsigned-nur-local"][0])
        self.assertEqual(0, admin(self.folder, "init", "--confirm")[0])
        self.env()
        good = self.checks("--identity", "legacy", "--mode", "hybrid")
        self.assertNotIn("dev-unsigned-nur-local", good)
        for name in ("ad04-trust-state", "ad04-trust-store", "ad04-kein-testschluessel", "ad04-signatur"):
            self.assertTrue(good[name][0], (name, good[name]))
        envelope = self.folder / "vortek.signature-envelope.v1.json"
        doc = json.loads(envelope.read_text(encoding="utf-8"))
        doc["catalog_sha256"] = "0" * 64
        envelope.write_text(json.dumps(doc), encoding="utf-8")
        broken = self.checks("--identity", "legacy")
        self.assertFalse(broken["ad04-signatur"][0])
        self.assertIn("integrity_digest_mismatch", broken["ad04-signatur"][1])


if __name__ == "__main__":
    unittest.main()
