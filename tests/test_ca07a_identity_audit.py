"""CA07-A: Audit fehlgeschlagener Credential-Pruefungen am Voice-Eintritt.
Offline, synthetisch. Prueft Vollstaendigkeit UND Nicht-Offenlegung."""

from __future__ import annotations

if __name__ == "__main__":
    import _isolate  # noqa: F401,E402 - direkter Aufruf: Profilisolation
import json
import sys
import unittest
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parent.parent
if str(REPO_ROOT) not in sys.path:
    sys.path.insert(0, str(REPO_ROOT))
if str(REPO_ROOT / "scripts") not in sys.path:
    sys.path.insert(0, str(REPO_ROOT / "scripts"))

from evolution_platform.vortek.audit import AuditError  # noqa: E402
from evolution_platform.vortek.voice_adapter import VoiceTurnCoordinator  # noqa: E402
from tests.test_ca06_voice_cognitive_convergence import JOKE_Q, voice_env  # noqa: E402

SES = "ses_aaaaaaaaaaaaaaaa"
DEV = "local-desktop"


def env_with_audit(**kw):
    env = voice_env(**kw)
    env.coordinator = VoiceTurnCoordinator(env.bridge, env.adapter, auth_service=env.auth, audit_log=env.audit)
    return env


def rejections(env):
    return [r for r in env.audit.records() if r.get("event_type") == "identity.rejected"]


class TestIdentityRejectionAudit(unittest.TestCase):
    def test_a01_each_failure_class_is_audited_with_normalized_reason(self):
        env = env_with_audit()
        good, _ = env.auth.issue_credential(actor="owner", role="owner", session_id=SES, device_id=DEV, ttl_seconds=300)
        revoked, ctx_r = env.auth.issue_credential(actor="owner", role="owner", session_id=SES, device_id=DEV, ttl_seconds=300)
        env.auth.revoke_credential(ctx_r.credential_id)
        cases = [
            ("garbage", SES, DEV, "invalid_credential"),
            (None, SES, DEV, "identity_missing"),
            (good, "ses_bbbbbbbbbbbbbbbb", DEV, "session_mismatch"),
            (good, SES, "other-device", "device_mismatch"),
            (revoked, SES, DEV, "credential_revoked"),
        ]
        for i, (secret, ses, dev, expected) in enumerate(cases):
            out = env.coordinator.handle_voice_turn_with_credential(secret, ses, dev, f"v{i}", JOKE_Q)
            self.assertEqual(out["error_code"], expected)
        recs = rejections(env)
        self.assertEqual([r["error_code"] for r in recs], [c[3] for c in cases])
        self.assertTrue(all(r["status"] == "rejected" and r["principal"] is None for r in recs))
        self.assertTrue(env.audit.verify_chain()["valid"])
        self.assertEqual(env.adapter.mapped_turns(), 0)

    def test_a02_nothing_sensitive_reaches_the_audit(self):
        env = env_with_audit()
        good, _ = env.auth.issue_credential(actor="owner", role="owner", session_id=SES, device_id=DEV, ttl_seconds=300)
        tampered = good[:-4] + "XXXX"
        # CA07-D1: unzulaessige ID (Credential-Praefix) wird einheitlich VOR der Auth abgelehnt.
        bad = env.coordinator.handle_voice_turn_with_credential(tampered, SES, DEV, "crd_turnref", "Das ist ein geheimes Transkript")
        self.assertEqual(bad["error_code"], "voice_turn_invalid")
        env.coordinator.handle_voice_turn_with_credential(tampered, SES, DEV, "v1", "Das ist ein geheimes Transkript")
        # Direkter Audit-Aufruf mit unzulaessiger Referenz: Referenz wird verworfen.
        env.audit.write_identity_rejection(
            channel="voice", reason_code="invalid_credential", credential_presented=True, format_valid=True, turn_ref="crd_turnref"
        )
        env.coordinator.handle_voice_turn_with_credential(good, "ses_zzzzzzzzzzzzzzzz", "geraet-geheim", "v2", "Transkript zwei")
        blob = json.dumps(env.audit.records(), ensure_ascii=False)
        for forbidden in (good, tampered, good[:12], good[-8:], "geheim", "Transkript", "ses_zzzzzzzzzzzzzzzz", SES, "Bearer"):
            self.assertNotIn(forbidden, blob)
        recs = rejections(env)
        self.assertEqual([r["request_id"] for r in recs], ["v1", "identity", "v2"])  # crd_-Referenz verworfen
        self.assertEqual(recs[0]["request_id"], "v1")
        recs = [recs[1]]
        self.assertEqual(
            set(recs[0]["identity_rejection"]), {"channel", "reason_code", "evidence_presented", "evidence_format_valid"}
        )
        self.assertTrue(recs[0]["identity_rejection"]["evidence_format_valid"])

    def test_a03_rate_limited_attempts_do_not_flood_the_audit(self):
        env = env_with_audit()
        env.coordinator._max_turns = 3
        for i in range(40):
            env.coordinator.handle_voice_turn_with_credential("garbage", SES, DEV, f"v{i}", JOKE_Q)
        recs = rejections(env)
        reasons = [r["error_code"] for r in recs]
        self.assertEqual(reasons.count("invalid_credential"), 3)
        self.assertEqual(reasons.count("rate_limited"), 1)  # ein Eintrag je Fenster
        self.assertEqual(len(recs), 4)

    def test_a04_audit_failure_keeps_rejection_and_is_counted(self):
        env = env_with_audit()

        class Broken:
            def write_identity_rejection(self, **kw):
                raise AuditError("audit_write_failed")

        env.coordinator._audit = Broken()
        out = env.coordinator.handle_voice_turn_with_credential("garbage", SES, DEV, "v1", JOKE_Q)
        self.assertEqual(out["error_code"], "invalid_credential")
        self.assertFalse(out.get("executed", False))
        self.assertEqual(env.coordinator.audit_failures, 1)
        self.assertEqual(env.adapter.mapped_turns(), 0)

    def test_a05_success_writes_no_rejection_and_unknown_reason_is_normalized(self):
        env = env_with_audit()
        good, _ = env.auth.issue_credential(actor="owner", role="owner", session_id=SES, device_id=DEV, ttl_seconds=300)
        out = env.coordinator.handle_voice_turn_with_credential(good, SES, DEV, "v1", JOKE_Q)
        self.assertEqual(out["phase"], "awaiting_audio")
        self.assertEqual(rejections(env), [])
        rec = env.audit.write_identity_rejection(
            channel="voice", reason_code="<script>boom</script>", credential_presented=True, format_valid=False, turn_ref="a b"
        )
        self.assertEqual(rec["identity_rejection"]["reason_code"], "identity_invalid")
        self.assertEqual(rec["request_id"], "identity")
        self.assertTrue(env.audit.verify_chain()["valid"])



class TestPlaybackErrorPhase(unittest.TestCase):
    def test_a06_playback_error_is_an_error_not_a_cancel_and_stops_the_turn(self):
        from tests.test_ca06_voice_cognitive_convergence import vev

        env = env_with_audit()
        out = env.coordinator.handle_voice_turn(env.ctx, "v1", JOKE_Q)
        env.adapter.handle_event(vev("voice.playback", "v1", phase="started"))
        ev = env.adapter.handle_event(vev("voice.playback", "v1", phase="error", code="device_lost"))
        self.assertEqual((ev["state"], ev["error_code"], ev["turn_id"]), ("error", "device_lost", out["turn_id"]))
        self.assertEqual(env.adapter.mapped_turns(), 0)
        # Fehler vor dem Wiedergabestart (awaiting_audio) ist ebenfalls ein Fehler.
        env.coordinator.handle_voice_turn(env.ctx, "v2", JOKE_Q)
        ev2 = env.adapter.handle_event(vev("voice.playback", "v2", phase="error"))
        self.assertEqual((ev2["state"], ev2["error_code"]), ("error", "playback_error"))


if __name__ == "__main__":
    unittest.main()
