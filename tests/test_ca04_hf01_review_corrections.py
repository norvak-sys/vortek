"""CA04-HF01 - gezielte Review-Korrekturen R01-R03.

R01 Catalog Upgrade Integrity, R02 Telemetry Signal Integrity,
R03 Truthful Activity Events. Deterministisch, isolierter Test-Trust-State,
keine produktiven Schluessel, keine Live-/GPU-/Ollama-/Mikrofon-Tests.
"""

from __future__ import annotations

if __name__ == "__main__":
    import _isolate  # noqa: F401,E402 - direkter Aufruf: Profilisolation
import copy
import json
import shutil
import sys
import tempfile
import unittest
from datetime import datetime, timedelta, timezone
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parent.parent
if str(REPO_ROOT) not in sys.path:
    sys.path.insert(0, str(REPO_ROOT))

from evolution_platform.vortek.core_telemetry import (
    CORE_TELEMETRY_SNAPSHOT_SCHEMA,
    TEST_SOURCE,
    CoreTelemetryAdapter,
    core_snapshot_from_gateway_telemetry,
)
from evolution_platform.vortek.integrity import (
    IntegrityError,
    bootstrap_trust_state,
    build_signed_envelope,
    ensure_protected_directory,
    parse_strict_json_bytes,
    verify_registry_bundle,
)
from tests.test_ca04_cognitive_action_integration import (
    CATALOG_PATH,
    DEVICE_ID,
    ENVELOPE_PATH,
    FIXTURE_DIR,
    GIB,
    MANIFEST_PATH,
    NOW,
    SESSION_ID,
    STORE_TEMPLATE,
    issue,
    iso,
    make_core_snapshot,
    make_env,
    valid_proposal,
)

FIXED_NOW = datetime(2026, 12, 20, 13, 0, 0, tzinfo=timezone.utc)
TEST_SEED = bytes.fromhex((FIXTURE_DIR / "test_signing_key.seed").read_text(encoding="utf-8").strip())
HF01_FIXTURES = REPO_ROOT / "tests" / "fixtures" / "ca04_hf01"
OLD_AD04_CATALOG = HF01_FIXTURES / "ad04_action_catalog.json"
OLD_AD04_ENVELOPE = HF01_FIXTURES / "ad04_signature-envelope.v1.json"


def _write_json(path: Path, doc: dict) -> None:
    path.write_text(json.dumps(doc, indent=2, ensure_ascii=False) + "\n", encoding="utf-8", newline="\n")


class TestCA04HF01R01CatalogUpgradeIntegrity(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = Path(tempfile.mkdtemp(prefix="norvak-ca04-hf01-r01-"))
        ensure_protected_directory(self.tmp, code="integrity_trust_store_invalid")
        self.store_path = self.tmp / "trust-store.v1.json"
        self.state_path = self.tmp / "trust-state.v1.json"
        _write_json(self.store_path, copy.deepcopy(STORE_TEMPLATE))
        bootstrap_trust_state(trust_state_path=self.state_path, confirm=True)
        self.manifest = parse_strict_json_bytes(MANIFEST_PATH.read_bytes(), label="manifest")
        self.catalog = parse_strict_json_bytes(CATALOG_PATH.read_bytes(), label="catalog")

    def tearDown(self) -> None:
        shutil.rmtree(self.tmp, ignore_errors=True)

    def _verify(self, *, catalog_path=CATALOG_PATH, envelope_path=ENVELOPE_PATH):
        return verify_registry_bundle(
            manifest_path=MANIFEST_PATH,
            catalog_path=catalog_path,
            envelope_path=envelope_path,
            trust_store_path=self.store_path,
            trust_state_path=self.state_path,
            now=FIXED_NOW,
        )

    def _state(self) -> dict:
        from evolution_platform.vortek import integrity as integrity_mod

        return integrity_mod._read_trust_state(
            self.state_path, unprotect=integrity_mod._dpapi_unprotect
        )

    def _sign_catalog_variant(self, catalog: dict) -> tuple[Path, Path]:
        d = self.tmp / "variant"
        d.mkdir(exist_ok=True)
        cpath = d / "action_catalog.json"
        epath = d / "vortek.signature-envelope.v1.json"
        _write_json(cpath, catalog)
        env = build_signed_envelope(
            self.manifest,
            catalog,
            private_seed=TEST_SEED,
            publisher_id="norvak-local",
            issued_at_utc="2026-12-20T12:00:00Z",
        )
        _write_json(epath, env)
        return cpath, epath

    def test_r01_ad04_to_ca04_upgrade_and_replay_and_downgrade(self):
        # 1) Vorherigen AD04-Stand (Katalog 0.2.0) mit temporaerem Trust State akzeptieren.
        old = self._verify(catalog_path=OLD_AD04_CATALOG, envelope_path=OLD_AD04_ENVELOPE)
        self.assertEqual(old.manifest_version, "0.2.0")
        self.assertEqual(old.catalog_version, "0.2.0")
        self.assertEqual(old.trust_state_generation, 1)
        expected_old = self._state()["publishers"]["norvak-local"]
        self.assertEqual(expected_old["highest_catalog_version"], "0.2.0")

        # 2) CA04-Katalog mit unveraenderter Katalogversion 0.2.0:
        #    gueltig signiert, aber anderer Inhalt -> Replay-Ablehnung.
        same_version = copy.deepcopy(self.catalog)
        same_version["registry_version"] = "0.2.0"
        replay_catalog, replay_env = self._sign_catalog_variant(same_version)
        with self.assertRaises(IntegrityError) as ctx:
            self._verify(catalog_path=replay_catalog, envelope_path=replay_env)
        self.assertEqual(ctx.exception.code, "integrity_replay_denied")
        self.assertEqual(ctx.exception.detail, "catalog_same_version")
        state_after_replay = self._state()["publishers"]["norvak-local"]
        self.assertEqual(state_after_replay["generation"], 1)
        self.assertEqual(state_after_replay["highest_catalog_version"], "0.2.0")

        # 3) Fortgeschriebene CA04-Katalogversion 0.2.1: Upgrade mit erhaltenem State.
        upgraded = self._verify()
        self.assertEqual(upgraded.manifest_version, "0.2.0")
        self.assertEqual(upgraded.catalog_version, "0.2.1")
        self.assertEqual(upgraded.trust_state_generation, 2)
        self.assertFalse(upgraded.trust_state_idempotent)
        state_upgraded = self._state()["publishers"]["norvak-local"]
        self.assertEqual(state_upgraded["highest_catalog_version"], "0.2.1")
        self.assertEqual(state_upgraded["accepted_catalog_sha256"], upgraded.catalog_sha256)
        self.assertEqual(state_upgraded["accepted_envelope_sha256"], upgraded.envelope_sha256)

        # 4) Idempotenter Neustart: Generation bleibt, kein neuer Stand.
        restart = self._verify()
        self.assertEqual(restart.integrity_status, upgraded.integrity_status)
        self.assertTrue(restart.trust_state_idempotent)
        self.assertEqual(restart.trust_state_generation, 2)
        self.assertEqual(self._state()["publishers"]["norvak-local"]["generation"], 2)

        # 5) Aelterer AD04-Katalog (0.2.0) wird nach Upgrade abgelehnt.
        with self.assertRaises(IntegrityError) as ctx:
            self._verify(catalog_path=OLD_AD04_CATALOG, envelope_path=OLD_AD04_ENVELOPE)
        self.assertEqual(ctx.exception.code, "integrity_downgrade_denied")
        self.assertEqual(ctx.exception.detail, "version_lower")
        self.assertEqual(self._state()["publishers"]["norvak-local"]["generation"], 2)

    def test_r01_catalog_descriptor_manifest_consistency(self):
        self.assertEqual(self.catalog["registry_version"], "0.2.1")
        self.assertEqual(self.manifest["manifest_version"], "0.2.0")
        env = parse_strict_json_bytes(ENVELOPE_PATH.read_bytes(), label="envelope")
        self.assertEqual(env["catalog_version"], "0.2.1")
        self.assertEqual(env["manifest_version"], "0.2.0")
        descriptors = {(d["action_id"], d["version"]): d for d in self.catalog["actions"]}
        for cap in self.manifest["capabilities"]:
            ref = cap.get("action_ref")
            if isinstance(ref, dict):
                self.assertIn((ref["action_id"], ref["version"]), descriptors, cap["capability_id"])
        read_cap = next(c for c in self.manifest["capabilities"] if c["capability_id"] == "system.read_status")
        # Additive optionale Ausgabe: Descriptor bleibt 0.1.0; Capability und
        # Manifest-Referenz zeigen konsistent auf genau diese Descriptor-Version.
        self.assertEqual(read_cap["version"], "0.1.0")
        self.assertEqual(read_cap["action_ref"], {"action_id": "system.read_status", "version": "0.1.0"})
        desc = descriptors[("system.read_status", "0.1.0")]
        self.assertIn("telemetry", desc["output_schema"]["properties"])
        self.assertNotIn("telemetry", desc["output_schema"]["required"])

    def test_r01_older_ad04_catalog_cannot_bypass_with_same_manifest(self):
        # Auch ohne vorheriges Upgrade-Ergebnis: 0.2.0-Katalog bleibt der
        # AD04-Stand; ein abweichender 0.2.1-Katalog mit manipuliertem Digest
        # scheitert an der Signatur-/Digest-Pruefung (Replay-Schutz bleibt).
        self._verify(catalog_path=OLD_AD04_CATALOG, envelope_path=OLD_AD04_ENVELOPE)
        tampered = copy.deepcopy(self.catalog)
        tampered["note"] = "tampered 0.2.1"
        m, c, e = self.manifest, tampered, parse_strict_json_bytes(ENVELOPE_PATH.read_bytes(), label="env")
        d = self.tmp / "tampered"
        d.mkdir()
        cp = d / "action_catalog.json"
        ep = d / "envelope.json"
        _write_json(cp, c)
        _write_json(ep, e)
        with self.assertRaises(IntegrityError) as ctx:
            self._verify(catalog_path=cp, envelope_path=ep)
        self.assertEqual(ctx.exception.code, "integrity_digest_mismatch")
        self.assertEqual(ctx.exception.detail, "catalog")


class TestCA04HF01R02TelemetrySignalIntegrity(unittest.TestCase):
    def _adapter(self) -> CoreTelemetryAdapter:
        return CoreTelemetryAdapter(now=NOW, allow_test_source=True, max_age_ms=5000)

    def _readings(self, snapshot: dict) -> dict:
        out = self._adapter().project(snapshot)
        return {r["metric"]: r for r in out["readings"]}

    def test_r02_individual_stale_reading_despite_fresh_snapshot(self):
        snap = make_core_snapshot(overrides={"cpu.load": {"age_ms": 6000}, "gpu.load": {"age_ms": 100}})
        out = self._adapter().project(snap)
        self.assertFalse(out["stale"])
        readings = {r["metric"]: r for r in out["readings"]}
        self.assertEqual(readings["cpu.load"]["state"], "stale")
        self.assertEqual(readings["cpu.load"]["reason"], "telemetry_stale")
        self.assertEqual(readings["cpu.load"]["age_ms"], 6000)
        self.assertIsNone(readings["cpu.load"]["value"])
        self.assertEqual(readings["gpu.load"]["state"], "available")
        self.assertEqual(readings["gpu.load"]["age_ms"], 100)

    def test_r02_non_fresh_state_value_is_never_emitted(self):
        snap = make_core_snapshot(
            overrides={
                "cpu.load": {"state": "Available", "age_ms": 6000, "value": 23.5},
                "gpu.temp": {"state": "Stale", "age_ms": 100, "value": 55.0},
            }
        )
        readings = self._readings(snap)
        self.assertIsNone(readings["cpu.load"]["value"])
        self.assertEqual(readings["gpu.load"]["state"], "available")
        self.assertIsNone(readings["gpu.temp"]["value"])
        self.assertEqual(readings["gpu.temp"]["state"], "stale")

    def test_r02_effective_sensor_age_uses_gateway_observed_at_plus_reading_age(self):
        observed = NOW - timedelta(milliseconds=1500)
        gw = {
            "schema": "ferrum.telemetry.snapshot.v1",
            "source": "ferrum-core",
            "trust": "j04sig2-signed",
            "live": True,
            "observedAt": int(observed.timestamp() * 1000),
            "staleAfterMs": 5000,
            "values": {
                "cpuLoadPct": 12.5,
                "gpuLoadPct": 20.0,
                "gpuTempC": 48.0,
                "gpuPowerW": 75.0,
                "vramUsedGb": 2.0,
                "vramTotalGb": 8.0,
                "ramUsedGb": 10.0,
                "ramTotalGb": 32.0,
            },
            "readings": {
                "cpu": {"state": "fresh", "value": 12.5, "ageMs": 3000},
                "gpu": {"state": "fresh", "value": 20.0, "ageMs": 4000},
                "gpuTemp": {"state": "fresh", "value": 48.0, "ageMs": 3000},
            },
        }
        snap = core_snapshot_from_gateway_telemetry(gw, now=NOW)
        self.assertIsNotNone(snap)
        self.assertEqual(snap["captured_at_utc"], iso(observed))
        out = CoreTelemetryAdapter(now=NOW, allow_test_source=False, max_age_ms=12000).project(snap)
        readings = {r["metric"]: r for r in out["readings"]}
        # 1500 ms Snapshot-Alter + 3000 ms reading-age = 4500 ms -> noch frisch.
        self.assertEqual(readings["cpu.load"]["age_ms"], 4500)
        self.assertEqual(readings["cpu.load"]["state"], "available")
        self.assertEqual(readings["cpu.load"]["value"], 12.5)
        # 1500 + 4000 = 5500 ms > staleAfterMs 5000 -> veraltet, kein Wert.
        self.assertEqual(readings["gpu.load"]["age_ms"], 5500)
        self.assertEqual(readings["gpu.load"]["state"], "stale")
        self.assertIsNone(readings["gpu.load"]["value"])

    def test_r02_future_timestamps_fail_closed_without_clamping(self):
        future = make_core_snapshot(captured=NOW + timedelta(seconds=5))
        out = self._adapter().project(future)
        self.assertFalse(out["available"])
        self.assertEqual(out["reason"], "core_telemetry_timestamp_future")
        self.assertIsNone(out["age_ms"])
        self.assertTrue(all(r["value"] is None for r in out["readings"]))

        snap = make_core_snapshot()
        for r in snap["readings"]:
            if r["id"] == "cpu.load":
                r["captured_at_utc"] = iso(NOW + timedelta(seconds=5))
        readings = self._readings(snap)
        self.assertEqual(readings["cpu.load"]["state"], "invalid")
        self.assertEqual(readings["cpu.load"]["reason"], "captured_at_future")
        self.assertIsNone(readings["cpu.load"]["value"])

        gw = {
            "trust": "j04sig2-signed",
            "live": True,
            "observedAt": int((NOW + timedelta(seconds=5)).timestamp() * 1000),
            "values": {"cpuLoadPct": 12.5},
            "readings": {"cpu": {"state": "fresh", "ageMs": 100}},
        }
        self.assertIsNone(core_snapshot_from_gateway_telemetry(gw, now=NOW))

    def test_r02_percent_out_of_range_invalid_without_clamping(self):
        snap = make_core_snapshot(
            overrides={
                "cpu.load": {"value": 150.0},
                "gpu.load": {"value": -1.0},
                "gpu.memory": {"value": 100.1},
            }
        )
        readings = self._readings(snap)
        for metric in ("cpu.load", "gpu.load", "gpu.memory"):
            self.assertEqual(readings[metric]["state"], "invalid", metric)
            self.assertEqual(readings[metric]["reason"], "value_out_of_range", metric)
            self.assertIsNone(readings[metric]["value"], metric)
        boundary = make_core_snapshot(overrides={"cpu.load": {"value": 100.0}, "gpu.load": {"value": 0.0}})
        boundary_readings = self._readings(boundary)
        self.assertEqual(boundary_readings["cpu.load"]["state"], "available")
        self.assertEqual(boundary_readings["cpu.load"]["value"], 100.0)
        self.assertEqual(boundary_readings["gpu.load"]["state"], "available")
        self.assertEqual(boundary_readings["gpu.load"]["value"], 0.0)

    def test_r02_negative_and_inconsistent_memory_invalid_without_clamping(self):
        negative = make_core_snapshot(overrides={"ram.used": {"value": -GIB}})
        readings = self._readings(negative)
        self.assertEqual(readings["ram.used"]["state"], "invalid")
        self.assertEqual(readings["ram.used"]["reason"], "value_out_of_range")
        self.assertIsNone(readings["ram.used"]["value"])

        inconsistent = make_core_snapshot(
            overrides={"vram.used": {"value": 13 * GIB}, "vram.total": {"value": 12 * GIB}}
        )
        readings = self._readings(inconsistent)
        for metric in ("vram.used", "vram.total"):
            self.assertEqual(readings[metric]["state"], "invalid", metric)
            self.assertEqual(readings[metric]["reason"], "memory_inconsistent", metric)
            self.assertIsNone(readings[metric]["value"], metric)
        self.assertEqual(readings["ram.used"]["state"], "available")

        zero_total = make_core_snapshot(overrides={"ram.total": {"value": 0}})
        readings = self._readings(zero_total)
        self.assertEqual(readings["ram.used"]["state"], "invalid")
        self.assertEqual(readings["ram.total"]["state"], "invalid")
        self.assertEqual(readings["ram.total"]["reason"], "memory_inconsistent")
        self.assertIsNone(readings["ram.used"]["value"])
        self.assertIsNone(readings["ram.total"]["value"])

    def test_r02_derived_free_memory_is_explicitly_calculated(self):
        controller, _engine, _activity, _audit, auth, _reg = make_env()
        _secret, ctx = issue(auth, "owner")
        ram = controller.run_turn(ctx, "Wie viel Arbeitsspeicher habe ich noch?")
        self.assertEqual(ram["status"], "completed")
        self.assertIn("22,00 GiB frei", ram["text"])
        self.assertIn("berechnet aus ram.total - ram.used", ram["text"])
        self.assertTrue(ram["grounding"]["metrics"]["derived"])
        self.assertEqual(ram["grounding"]["metrics"]["origin"], "calculated")
        self.assertEqual(ram["grounding"]["metrics"]["formula"], "ram.total - ram.used")
        self.assertEqual(ram["grounding"]["metrics"]["free_bytes"], 22 * GIB)

        vram = controller.run_turn(ctx, "Wie viel Grafikspeicher ist noch frei?")
        self.assertEqual(vram["status"], "completed")
        self.assertIn("9,00 GiB frei", vram["text"])
        self.assertIn("berechnet aus vram.total - vram.used", vram["text"])
        self.assertTrue(vram["grounding"]["metrics"]["derived"])
        self.assertEqual(vram["grounding"]["metrics"]["origin"], "calculated")
        self.assertEqual(vram["grounding"]["metrics"]["free_bytes"], 9 * GIB)


class TestCA04HF01R03TruthfulActivityEvents(unittest.TestCase):
    def test_r03_policy_denial_not_executed_and_no_executing(self):
        calls = {"n": 0}

        def provider():
            calls["n"] += 1
            return {"present": True}

        controller, engine, activity, _audit, auth, _reg = make_env(provider=provider)
        # Rolle owner besteht Capability Discovery, aber Policy verweigert
        # remote_device -> reine Policy-Ablehnung vor Handlerstart.
        _secret, ctx = auth.issue_credential(
            actor="owner",
            role="owner",
            session_id=SESSION_ID,
            device_id=DEVICE_ID,
            trust_zone="remote_device",
            ttl_seconds=300,
        )
        result = controller.run_turn(ctx, "Wie stark ist mein PC ausgelastet?")
        self.assertEqual(result["status"], "rejected")
        self.assertIs(result["executed"], False)
        self.assertEqual(result["action_result"]["status"], "denied")
        self.assertEqual(result["action_result"]["error"]["code"], "trust_zone_denied")
        self.assertEqual(calls["n"], 0)
        event_types = [e["event_type"] for e in result["activity_events"]]
        self.assertNotIn("cognitive.executing", event_types)
        self.assertNotIn("cognitive.result_received", event_types)
        self.assertEqual(event_types[-1], "cognitive.rejected")
        aid = result["activity_events"][0]["activity_id"]
        engine_types = [e["event_type"] for e in activity.events() if e["activity_id"] == aid]
        self.assertNotIn("action.started", engine_types)

    def test_r03_principal_denial_not_executed_and_no_executing(self):
        calls = {"n": 0}

        def provider():
            calls["n"] += 1
            return {"present": True}

        controller, _engine, activity, _audit, auth, _reg = make_env(provider=provider)
        _secret, ctx = issue(auth, "owner")
        self.assertTrue(auth.revoke_credential(ctx.credential_id, reason="test"))
        result = controller.run_turn(ctx, "Wie stark ist mein PC ausgelastet?")
        self.assertEqual(result["status"], "rejected")
        self.assertIs(result["executed"], False)
        self.assertEqual(result["action_result"]["status"], "denied")
        self.assertEqual(result["action_result"]["error"]["code"], "credential_revoked")
        self.assertEqual(calls["n"], 0)
        event_types = [e["event_type"] for e in result["activity_events"]]
        self.assertNotIn("cognitive.executing", event_types)
        aid = result["activity_events"][0]["activity_id"]
        self.assertNotIn("action.started", [e["event_type"] for e in activity.events() if e["activity_id"] == aid])

    def test_r03_timeout_before_handler_start_no_executing(self):
        calls = {"n": 0}

        def provider():
            calls["n"] += 1
            return {"present": True}

        controller, engine, activity, _audit, auth, _reg = make_env(provider=provider)
        _secret, ctx = issue(auth, "owner")
        prop = valid_proposal()
        request_doc = controller._request_doc(
            ctx, prop, request_id="req_" + "1" * 16, trace=controller._trace(ctx), now=NOW
        )
        started = {"n": 0}
        aid = "act_" + "1" * 16
        res = engine.execute(
            ctx,
            request_doc,
            remaining_budget_ms=0,
            activity_id=aid,
            on_handler_start=lambda: started.__setitem__("n", started["n"] + 1),
        )
        self.assertEqual(res["status"], "rejected")
        self.assertEqual(res["error"]["code"], "time_budget")
        self.assertEqual(calls["n"], 0)
        self.assertEqual(started["n"], 0)
        engine_types = [e["event_type"] for e in activity.events() if e["activity_id"] == aid]
        self.assertNotIn("action.started", engine_types)
        self.assertNotIn("action.started", [e["event_type"] for e in engine.activity_events() if e["activity_id"] == aid])

    def test_r03_successful_start_executing_before_result(self):
        controller, _engine, activity, _audit, auth, _reg = make_env()
        _secret, ctx = issue(auth, "owner")
        result = controller.run_turn(ctx, "Wie stark ist mein PC ausgelastet?")
        self.assertEqual(result["status"], "completed")
        self.assertIs(result["executed"], True)
        aid = result["activity_events"][0]["activity_id"]
        events = [e for e in activity.events() if e["activity_id"] == aid]
        types = [e["event_type"] for e in events]
        for expected in ("action.started", "cognitive.executing", "action.result", "cognitive.result_received"):
            self.assertIn(expected, types)
            self.assertEqual(types.count(expected), 1, expected)
        self.assertLess(types.index("action.started"), types.index("cognitive.executing"))
        self.assertLess(types.index("cognitive.executing"), types.index("action.result"))
        self.assertLess(types.index("action.result"), types.index("cognitive.result_received"))
        controller_types = [e["event_type"] for e in result["activity_events"]]
        self.assertLess(controller_types.index("cognitive.executing"), controller_types.index("cognitive.result_received"))


if __name__ == "__main__":
    unittest.main()
