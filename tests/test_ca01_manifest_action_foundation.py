"""CA01 - Manifest & Action Foundation: automatisierte Positiv- und Negativtests."""

from __future__ import annotations

if __name__ == "__main__":
    import _isolate  # noqa: F401,E402 - direkter Aufruf: Profilisolation
import copy
import http.client
import os
import json
import sys
import threading
import time
import unittest
from datetime import datetime, timedelta, timezone
from pathlib import Path
from unittest import mock

REPO_ROOT = Path(__file__).resolve().parent.parent
if str(REPO_ROOT) not in sys.path:
    sys.path.insert(0, str(REPO_ROOT))

from evolution_platform.resource_coordinator import ResourceCoordinator
from evolution_platform.runtime_manager import UnifiedRuntimeManager
from evolution_platform.server import create_platform_server
from evolution_platform.vortek import SCHEMA_ACTION_REGISTRY_V1
from evolution_platform.vortek.activity import ActivitySink
from evolution_platform.vortek.adapters import (
    AdapterError,
    adapt_platform_trace,
    adapt_platform_trust_zone,
)
from evolution_platform.vortek.approval import (
    ApprovalChallengeStore,
    compute_binding_digest,
)
from evolution_platform.vortek.contracts import (
    descriptor_sha256,
    parameter_digest,
    validate_action_descriptor,
    validate_action_request,
    validate_action_result,
    validate_activity_event,
    validate_manifest,
    validate_permission_decision,
)
from evolution_platform.vortek.engine import ActionEngine
from evolution_platform.vortek.policy import PolicyEngine, PrincipalContext
from evolution_platform.vortek.handlers import make_builtin_handler_specs as make_builtin_handler_specs_for_test
from evolution_platform.vortek.registry import (
    CapabilityRegistry,
    RegistryConfig,
    RegistryError,
    build_default_registry,
    load_registry_documents,
)

FIXED_NOW = datetime(2026, 12, 20, 10, 15, 0, tzinfo=timezone.utc)


def fixed_clock() -> datetime:
    return FIXED_NOW


def principal(role: str = "local_readonly", trust_zone: str = "local_process", actor: str = "owner") -> PrincipalContext:
    return PrincipalContext(
        actor=actor,
        role=role,
        session_id="ses_9f8e7d6c5b4a3210",
        device_id="local-desktop",
        component="platform-runtime",
        trust_zone=trust_zone,
    )


def make_request(**overrides):
    doc = {
        "schema": "vortek.action.v1",
        "document_type": "action_request",
        "request_id": "req_1234abcd5678ef90",
        "trace": {
            "trace_id": "tr_a1b2c3d4e5f60718",
            "span_id": "sp_1a2b",
            "correlation_id": "cor_0a1b2c3d4e5f",
            "session_id": "ses_9f8e7d6c5b4a3210",
            "device_id": "local-desktop",
            "cascade_depth": 0,
        },
        "action_id": "system.read_status",
        "action_version": "0.1.0",
        "parameters": {},
        "requester": {
            "actor": "user",
            "component": "cognitive-core",
            "device_id": "local-desktop",
        },
        "created_at_utc": "2026-12-20T10:15:00Z",
    }
    doc.update(overrides)
    return doc


def make_snapshot(captured: datetime = FIXED_NOW, **state_overrides):
    state = {
        "power_profile": "active",
        "connectivity_mode": "hybrid",
        "conversation_state": "idle",
        "device_state": {"gaming_detected": False},
        "overlays": {"diagnostic": False, "maintenance": False, "learning": False},
    }
    state.update(state_overrides)
    return {
        "present": True,
        "captured_at_utc": captured.strftime("%Y-%m-%dT%H:%M:%S.%f")[:-3] + "Z",
        "state_version": 7,
        "operating_state": state,
    }


def make_engine(snapshot=None, clock=fixed_clock, registry=None, **kwargs):
    reg = registry or build_default_registry(integrity_mode="development_unsigned", clock=clock)
    provider = snapshot if callable(snapshot) else (lambda: snapshot if snapshot is not None else make_snapshot())
    return ActionEngine(
        registry=reg,
        policy=PolicyEngine(),
        snapshot_provider=provider,
        clock=clock,
        allow_legacy_internal=True,  # explizite Testkonfiguration fuer CA01-Kompatibilitaet
        **kwargs,
    )


class TestCA01Registry(unittest.TestCase):
    def test_valid_manifest_and_registry_start(self):
        manifest_doc, catalog_doc = load_registry_documents()
        self.assertEqual(validate_manifest(manifest_doc), [])
        for desc in catalog_doc["actions"]:
            self.assertEqual(validate_action_descriptor(desc), [], desc["action_id"])
        reg = build_default_registry(integrity_mode="development_unsigned")
        summary = reg.summary()
        self.assertEqual(summary["schema"], "vortek.manifest.v1")
        self.assertEqual(summary["manifest_version"], "0.2.0")
        self.assertFalse(summary["writes_enabled"])
        self.assertEqual(len(summary["capabilities"]), 8)
        self.assertEqual(
            [(h["action_id"], h["version"]) for h in summary["installed_handlers"]],
            [("system.read_status", "0.1.0")],
        )
        views = {v["capability_id"]: v for v in summary["capabilities"]}
        self.assertEqual(views["system.read_status"]["state"], "available")
        self.assertTrue(views["system.read_status"]["available"])
        for cid in (
            "system.read_temperatures",
            "system.read_resources",
            "memory.read",
            "memory.write",
            "task.read_status",
            "diagnostic.read_status",
            "application.launch",
        ):
            self.assertEqual(views[cid]["state"], "unavailable", cid)
            self.assertEqual(views[cid]["reason"], "handler_not_installed", cid)
            self.assertFalse(views[cid]["installed_handler"], cid)

    def test_unknown_manifest_major_rejected(self):
        manifest_doc, catalog_doc = load_registry_documents()
        bad = copy.deepcopy(manifest_doc)
        bad["schema"] = "vortek.manifest.v2"
        with self.assertRaises(RegistryError) as ctx:
            CapabilityRegistry(bad, catalog_doc)
        self.assertEqual(ctx.exception.code, "manifest_schema_unsupported")

    def test_unknown_descriptor_major_rejected(self):
        manifest_doc, catalog_doc = load_registry_documents()
        bad_cat = copy.deepcopy(catalog_doc)
        bad_cat["schema"] = "vortek.action-registry.v2"
        with self.assertRaises(RegistryError) as ctx:
            CapabilityRegistry(manifest_doc, bad_cat)
        self.assertEqual(ctx.exception.code, "descriptor_catalog_schema_unsupported")

        bad_desc = copy.deepcopy(catalog_doc)
        bad_desc["actions"][0]["schema"] = "vortek.action.v2"
        with self.assertRaises(RegistryError) as ctx2:
            CapabilityRegistry(manifest_doc, bad_desc)
        self.assertEqual(ctx2.exception.code, "descriptor_schema_unsupported")

    def test_manifest_protocol_and_runtime_compatibility(self):
        manifest_doc, catalog_doc = load_registry_documents()
        bad = copy.deepcopy(manifest_doc)
        bad["compatibility"]["protocols"].append({"name": "vortek.unknown.v1", "version": "1.0.0"})
        with self.assertRaises(RegistryError) as ctx:
            CapabilityRegistry(bad, catalog_doc)
        self.assertEqual(ctx.exception.code, "protocol_unknown")

        bad2 = copy.deepcopy(manifest_doc)
        bad2["compatibility"]["protocols"][0]["version"] = "9.9.9"
        with self.assertRaises(RegistryError) as ctx2:
            CapabilityRegistry(bad2, catalog_doc)
        self.assertEqual(ctx2.exception.code, "protocol_version_incompatible")

        bad3 = copy.deepcopy(manifest_doc)
        bad3["compatibility"]["min_runner_version"] = "9.0.0"
        with self.assertRaises(RegistryError) as ctx3:
            CapabilityRegistry(bad3, catalog_doc)
        self.assertEqual(ctx3.exception.code, "manifest_runtime_incompatible")

    def test_invalid_handler_references_rejected(self):
        manifest_doc, catalog_doc = load_registry_documents()
        good_sha = descriptor_sha256(catalog_doc["actions"][0])
        bad_hash = [{
            "action_id": "system.read_status",
            "version": "0.1.0",
            "descriptor_sha256": "0" * 64,
            "handler": lambda *a: {},
        }]
        with self.assertRaises(RegistryError) as ctx:
            CapabilityRegistry(manifest_doc, catalog_doc, handler_specs=bad_hash)
        self.assertEqual(ctx.exception.code, "handler_ref_invalid")
        self.assertIn("descriptor_hash_mismatch", str(ctx.exception))

        unknown_action = [{
            "action_id": "system.nope",
            "version": "0.1.0",
            "descriptor_sha256": good_sha,
            "handler": lambda *a: {},
        }]
        with self.assertRaises(RegistryError) as ctx2:
            CapabilityRegistry(manifest_doc, catalog_doc, handler_specs=unknown_action)
        self.assertEqual(ctx2.exception.code, "handler_ref_invalid")

        missing_handler = [{
            "action_id": "system.read_status",
            "version": "0.1.0",
            "descriptor_sha256": good_sha,
        }]
        with self.assertRaises(RegistryError) as ctx3:
            CapabilityRegistry(manifest_doc, catalog_doc, handler_specs=missing_handler)
        self.assertEqual(ctx3.exception.code, "handler_ref_invalid")

        # Falsche Action-Version gegenueber Deskriptor
        bad_version = [{
            "action_id": "system.read_status",
            "version": "0.2.0",
            "descriptor_sha256": good_sha,
            "handler": lambda *a: {},
        }]
        with self.assertRaises(RegistryError) as ctx4:
            CapabilityRegistry(manifest_doc, catalog_doc, handler_specs=bad_version)
        self.assertEqual(ctx4.exception.code, "handler_ref_invalid")

    def test_cpu_temperature_is_unsupported_and_core_field_names_used(self):
        reg = build_default_registry(integrity_mode="development_unsigned")
        sensors = reg.sensor_support()
        self.assertEqual(sensors["cpu.temp"]["state"], "unsupported")
        self.assertEqual(sensors["cpu.temp"]["reason"], "sensor_not_in_core_contract")
        self.assertIsNone(sensors["cpu.temp"]["core_field"])
        self.assertEqual(sensors["gpu.temp"]["state"], "supported")
        self.assertEqual(sensors["gpu.temp"]["core_field"], "gpu.temp")
        view = reg.capability_view("system.read_temperatures")
        self.assertEqual(view["unsupported_sensors"], ["cpu.temp"])

        manifest_doc, catalog_doc = load_registry_documents()
        manifest_doc = copy.deepcopy(manifest_doc)
        for cap in manifest_doc["capabilities"]:
            if cap["capability_id"] == "system.read_temperatures":
                for prereq in cap["prerequisites"]:
                    if prereq["ref"] == "cpu.temp":
                        prereq["required"] = True
        reg2 = CapabilityRegistry(manifest_doc, catalog_doc)
        view2 = reg2.capability_view("system.read_temperatures")
        self.assertEqual(view2["state"], "unsupported")
        self.assertEqual(view2["reason"], "sensor_unsupported")

    def test_write_action_remains_disabled_even_if_handler_registered(self):
        manifest_doc, catalog_doc = load_registry_documents()
        write_desc = next(d for d in catalog_doc["actions"] if d["action_id"] == "memory.write")
        wsha = descriptor_sha256(write_desc)
        specs = [{
            "action_id": "memory.write",
            "version": "0.1.0",
            "descriptor_sha256": wsha,
            "handler": lambda *a: {"never": "called"},
        }]
        cfg = RegistryConfig(enabled_actions=frozenset({"system.read_status", "memory.write"}))
        reg = CapabilityRegistry(manifest_doc, catalog_doc, config=cfg, handler_specs=specs)
        view = reg.capability_view("memory.write")
        self.assertTrue(view["installed_handler"])
        self.assertTrue(view["configured"])
        self.assertEqual(view["state"], "disabled")
        self.assertEqual(view["reason"], "write_action_disabled")
        self.assertFalse(view["available"])

        # Auch die Engine fuehrt eine registrierte, konfigurierte Schreibaktion nicht aus.
        catalog_custom = copy.deepcopy(catalog_doc)
        write_test = copy.deepcopy(write_desc)
        write_test.update(
            {
                "action_id": "test.write_disabled",
                "display_name": "Schreibtest",
                "effect_class": "write",
                "risk_tier": 1,
                "approval_requirement": "explicit",
                "permissions_required": ["action.invoke.test.write_disabled"],
                "input_schema": {"type": "object", "additionalProperties": False, "properties": {}, "maxProperties": 0},
                "output_schema": {"type": "object"},
            }
        )
        catalog_custom["actions"].append(write_test)
        manifest_custom = copy.deepcopy(manifest_doc)
        manifest_custom["capabilities"].append(
            {
                "capability_id": "test.write_disabled",
                "version": "0.1.0",
                "kind": "tool",
                "action_ref": {"action_id": "test.write_disabled", "version": "0.1.0"},
                "prerequisites": [],
                "permissions_required": ["action.invoke.test.write_disabled"],
                "runtime_availability": {"source": "test", "max_age_ms": 2000, "fail_closed": True},
                "offline_capable": True,
                "gaming_allowed": False,
                "privacy_scope": "local_only",
                "risk_tier": 1,
            }
        )
        write_specs = [{
            "action_id": "test.write_disabled",
            "version": "0.1.0",
            "descriptor_sha256": descriptor_sha256(write_test),
            "handler": lambda *a: {"never": "called"},
        }]
        cfg2 = RegistryConfig(enabled_actions=frozenset({"system.read_status", "test.write_disabled"}))
        reg2 = CapabilityRegistry(
            manifest_custom, catalog_custom, config=cfg2,
            handler_specs=make_builtin_handler_specs_for_test(
                {(d["action_id"], d["version"]): d for d in catalog_custom["actions"]}
            ) + write_specs,
        )
        engine = make_engine(registry=reg2)
        req = make_request(action_id="test.write_disabled")
        res = engine.execute(principal(), req)
        self.assertEqual(res["status"], "denied")
        self.assertEqual(res["error"]["code"], "write_action_disabled")
        self.assertEqual(validate_action_result(res), [])
        self.assertNotIn("action.started", [e["event_type"] for e in engine.activity_events()])

    def test_unknown_effect_class_is_defined_and_never_executable(self):
        manifest_doc, catalog_doc = load_registry_documents()
        manifest_doc = copy.deepcopy(manifest_doc)
        catalog_doc = copy.deepcopy(catalog_doc)
        base = next(d for d in catalog_doc["actions"] if d["action_id"] == "memory.read")
        unknown_desc = copy.deepcopy(base)
        unknown_desc.update(
            {
                "action_id": "test.unknown_effect",
                "display_name": "Unbekannte Wirkung",
                "effect_class": "unknown",
                "risk_tier": 3,
                "approval_requirement": "explicit",
                "permissions_required": ["action.invoke.test.unknown_effect"],
            }
        )
        self.assertEqual(validate_action_descriptor(unknown_desc), [])
        catalog_doc["actions"].append(unknown_desc)
        manifest_doc["capabilities"].append(
            {
                "capability_id": "test.unknown_effect",
                "version": "0.1.0",
                "kind": "tool",
                "action_ref": {"action_id": "test.unknown_effect", "version": "0.1.0"},
                "prerequisites": [],
                "permissions_required": ["action.invoke.test.unknown_effect"],
                "runtime_availability": {"source": "test", "max_age_ms": 2000, "fail_closed": True},
                "offline_capable": True,
                "gaming_allowed": False,
                "privacy_scope": "local_only",
                "risk_tier": 3,
            }
        )
        specs = [{
            "action_id": "test.unknown_effect",
            "version": "0.1.0",
            "descriptor_sha256": descriptor_sha256(unknown_desc),
            "handler": lambda *a: {},
        }]
        cfg = RegistryConfig(enabled_actions=frozenset({"system.read_status", "test.unknown_effect"}))
        reg = CapabilityRegistry(manifest_doc, catalog_doc, config=cfg, handler_specs=specs)
        view = reg.capability_view("test.unknown_effect")
        self.assertEqual(view["effect_class"], "unknown")
        self.assertEqual(view["state"], "disabled")
        self.assertEqual(view["reason"], "unknown_effect_disabled")

        # Inkonsistente Kombination (unknown mit risk_tier 1) wird am Deskriptor abgelehnt.
        bad = copy.deepcopy(unknown_desc)
        bad["risk_tier"] = 1
        self.assertNotEqual(validate_action_descriptor(bad), [])

    def test_states_denied_stale_initializing_unavailable_are_distinct(self):
        reg = build_default_registry(integrity_mode="development_unsigned")
        self.assertEqual(reg.capability_view("system.read_status", role="local_readonly")["state"], "available")
        denied = reg.capability_view("system.read_status", role="intruder_role")
        self.assertEqual(denied["state"], "denied")
        self.assertEqual(denied["reason"], "permission_denied")

        reg.report_source_state("stale")
        self.assertEqual(reg.capability_view("system.read_status")["state"], "stale")
        reg.report_source_state("unavailable")
        self.assertEqual(reg.capability_view("system.read_status")["state"], "unavailable")
        reg.report_source_state("initializing")
        self.assertEqual(reg.capability_view("system.read_status")["state"], "initializing")
        reg.report_source_state("available")
        self.assertEqual(reg.capability_view("system.read_status")["state"], "available")

        manifest_doc, catalog_doc = load_registry_documents()
        init = CapabilityRegistry(
            manifest_doc, catalog_doc, config=RegistryConfig(source_state="initializing")
        )
        self.assertEqual(init.capability_view("system.read_status")["state"], "initializing")

    def test_platform_adapters_are_explicit(self):
        wire = adapt_platform_trace(
            {
                "trace_id": "trc-112233445566",
                "span_id": "spn-aabbccddeeff",
                "correlation_id": "trc-112233445566",
                "session_id": "ses-001122334455",
                "device_id": "windows-master-hud",
                "cascade_depth": 0,
            }
        )
        self.assertEqual(wire["trace_id"], "tr_112233445566")
        self.assertEqual(wire["span_id"], "sp_aabbccddeeff")
        self.assertEqual(wire["correlation_id"], "cor_112233445566")
        self.assertEqual(wire["session_id"], "ses_001122334455")
        self.assertEqual(adapt_platform_trust_zone("loopback"), "local_process")
        self.assertEqual(adapt_platform_trust_zone("lan"), "remote_device")
        with self.assertRaises(AdapterError):
            adapt_platform_trust_zone("unknown-zone")
        with self.assertRaises(AdapterError):
            adapt_platform_trace({"trace_id": "trc-xyz", "span_id": "spn-1", "correlation_id": "trc-xyz",
                                  "session_id": "ses-1", "device_id": "d", "cascade_depth": 0})
        with self.assertRaises(AdapterError):
            adapt_platform_trust_zone(None)


class TestCA01PolicyAndEngine(unittest.TestCase):
    def test_successful_system_read_status_and_correlated_activity(self):
        engine = make_engine()
        req = make_request()
        res = engine.execute(principal(), req)
        self.assertEqual(validate_action_result(res), [])
        self.assertEqual(res["status"], "succeeded")
        self.assertEqual(res["request_id"], req["request_id"])
        self.assertEqual(res["error"] if "error" in res else None, None)
        self.assertEqual(res["resource_usage"]["model_calls"], 0)
        output = res["result"]
        self.assertEqual(output["data_source"]["component"], "platform-runtime")
        self.assertEqual(output["operating_state"]["power_profile"], "active")
        self.assertEqual(output["operating_state"]["overlays"],
                         {"diagnostic": False, "maintenance": False, "learning": False})
        self.assertEqual(output["snapshot"]["state_version"], 7)
        self.assertEqual(output["snapshot"]["age_ms"], 0)
        # Keine freien Texte / PII / Telemetriedetails im Ergebnis
        self.assertEqual(
            sorted(output.keys()), ["checked_at_utc", "data_source", "operating_state", "snapshot"]
        )
        self.assertNotIn("headline", json.dumps(res))
        self.assertNotIn("last_answer_preview", json.dumps(res))

        events = engine.activity_events()
        self.assertEqual([e["event_type"] for e in events], ["policy.decided", "action.started", "action.result"])
        self.assertEqual(res["activity_event_ids"], [e["event_id"] for e in events])
        for ev in events:
            self.assertEqual(validate_activity_event(ev), [])
            self.assertEqual(ev["request_id"], req["request_id"])
            self.assertEqual(ev["activity_id"], res["activity_id"])
            self.assertEqual(ev["trace"]["trace_id"], req["trace"]["trace_id"])
            self.assertEqual(ev["action"]["action_id"], "system.read_status")
            self.assertNotIn("token", json.dumps(ev).lower())
        self.assertEqual(events[-1]["action"]["state"], "succeeded")

    def test_missing_identity_denied_and_requester_claims_ignored(self):
        engine = make_engine()
        req = make_request()
        # Request behauptet eine Rolle - das darf nicht autorisieren.
        req_with_claim = copy.deepcopy(req)
        req_with_claim["requester"] = {"actor": "admin", "component": "cognitive-core", "device_id": "local-desktop"}
        res = engine.execute(None, req_with_claim)
        self.assertEqual(validate_action_result(res), [])
        self.assertEqual(res["status"], "denied")
        self.assertEqual(res["error"]["code"], "identity_missing")
        # Kein Handler-Start
        self.assertNotIn("action.started", [e["event_type"] for e in engine.activity_events()])

    def test_wrong_role_and_trust_zone_denied(self):
        engine = make_engine()
        res = engine.execute(principal(role="local_admin_guess"), make_request())
        self.assertEqual(res["status"], "denied")
        self.assertEqual(res["error"]["code"], "role_unknown")

        res2 = engine.execute(principal(trust_zone="remote_device"), make_request())
        self.assertEqual(res2["status"], "denied")
        self.assertEqual(res2["error"]["code"], "trust_zone_denied")

        res3 = engine.execute(principal(role=""), make_request())
        self.assertEqual(res3["status"], "denied")

    def test_unknown_action_and_version_mismatch_denied(self):
        engine = make_engine()
        res = engine.execute(principal(), make_request(action_id="system.unknown_action"))
        self.assertEqual(res["status"], "denied")
        self.assertEqual(res["error"]["code"], "action_unknown")
        self.assertEqual(validate_action_result(res), [])

        res2 = engine.execute(principal(), make_request(action_version="9.9.9"))
        self.assertEqual(res2["status"], "denied")
        self.assertEqual(res2["error"]["code"], "action_version_mismatch")

    def test_extra_or_manipulated_parameters_rejected(self):
        engine = make_engine()
        for params in ({"extra": "x"}, {"compact": False}, {"sections": ["telemetry"]}, {"query": "geheim"}):
            res = engine.execute(principal(), make_request(parameters=params))
            self.assertEqual(validate_action_result(res), [])
            self.assertEqual(res["status"], "rejected", params)
            self.assertEqual(res["error"]["code"], "invalid_parameters", params)
        # Zusaetzliches Top-Level-Feld im Request
        req = make_request()
        req["approved"] = True
        res = engine.execute(principal(), req)
        self.assertEqual(res["status"], "rejected")
        self.assertIn(res["error"]["code"], ("invalid_request", "invalid_parameters"))
        self.assertNotIn("action.started", [e["event_type"] for e in engine.activity_events()])

    def test_missing_and_invalid_state_data_fail_closed(self):
        for snapshot in (
            None,
            {"present": False, "captured_at_utc": "2026-12-20T10:15:00.000Z"},
            {"present": True, "captured_at_utc": "2026-12-20T10:15:00.000Z", "state_version": 1,
             "operating_state": {"power_profile": "active"}},
            {"present": True, "captured_at_utc": "not-a-date", "state_version": 1,
             "operating_state": make_snapshot()["operating_state"]},
        ):
            engine = make_engine(snapshot=(lambda s=snapshot: s))
            res = engine.execute(principal(), make_request())
            self.assertEqual(validate_action_result(res), [])
            self.assertEqual(res["status"], "failed")
            self.assertIn(res["error"]["code"], ("state_unavailable", "state_invalid"))
            self.assertNotIn("result", res)

    def test_stale_state_is_rejected(self):
        stale_snapshot = make_snapshot(captured=FIXED_NOW - timedelta(seconds=10))
        engine = make_engine(snapshot=stale_snapshot, clock=fixed_clock)
        res = engine.execute(principal(), make_request())
        self.assertEqual(res["status"], "failed")
        self.assertEqual(res["error"]["code"], "state_stale")
        self.assertFalse(res["error"]["retryable"])

        # Genau an der Grenze (2000 ms) ist der Snapshot noch gueltig.
        edge = make_snapshot(captured=FIXED_NOW - timedelta(milliseconds=2000))
        res_edge = make_engine(snapshot=edge).execute(principal(), make_request())
        self.assertEqual(res_edge["status"], "succeeded")

        # Registry-Quellzustand stale blockiert zusaetzlich vor dem Handler.
        reg = build_default_registry(integrity_mode="development_unsigned", clock=fixed_clock)
        reg.report_source_state("stale")
        res2 = make_engine(registry=reg).execute(principal(), make_request())
        self.assertEqual(res2["status"], "failed")
        self.assertEqual(res2["error"]["code"], "state_stale")

    def test_parallel_calls_are_bounded_and_consistent(self):
        engine = make_engine()
        results = []
        errors = []
        barrier = threading.Barrier(8)

        def worker(i: int):
            try:
                barrier.wait(timeout=3.0)
                rid = f"req_{i:08x}1234"
                res = engine.execute(principal(), make_request(request_id=rid))
                results.append(res)
            except Exception as exc:  # pragma: no cover
                errors.append(exc)

        threads = [threading.Thread(target=worker, args=(i,)) for i in range(8)]
        for t in threads:
            t.start()
        for t in threads:
            t.join(timeout=10.0)
        self.assertEqual(errors, [])
        self.assertEqual(len(results), 8)
        self.assertTrue(all(r["status"] == "succeeded" for r in results), results)
        self.assertEqual(len({r["activity_id"] for r in results}), 8)
        self.assertEqual(len({r["request_id"] for r in results}), 8)
        for r in results:
            self.assertEqual(validate_action_result(r), [])
            self.assertEqual(r["result"]["operating_state"]["power_profile"], "active")
        events = engine.activity_events()
        self.assertEqual(len(events), 24)
        self.assertTrue(all(validate_activity_event(e) == [] for e in events))

    def test_shutdown_rejects_new_calls(self):
        engine = make_engine()
        self.assertEqual(engine.execute(principal(), make_request())["status"], "succeeded")
        engine.close()
        self.assertTrue(engine.closed)
        res = engine.execute(principal(), make_request())
        self.assertEqual(validate_action_result(res), [])
        self.assertEqual(res["status"], "rejected")
        self.assertEqual(res["error"]["code"], "engine_shutdown")

    def test_no_gpu_model_memory_or_network_calls(self):
        calls = {"snapshot": 0}

        def snapshot():
            calls["snapshot"] += 1
            return make_snapshot()

        engine = make_engine(snapshot=snapshot)
        with mock.patch("urllib.request.urlopen", side_effect=AssertionError("network call")), \
                mock.patch("subprocess.check_output", side_effect=AssertionError("process call")):
            res = engine.execute(principal(), make_request())
        self.assertEqual(res["status"], "succeeded")
        self.assertEqual(calls["snapshot"], 1)
        self.assertEqual(res["resource_usage"]["model_calls"], 0)

    def test_activity_sink_bounded_and_redacted(self):
        sink = ActivitySink(max_events=3, clock=fixed_clock)
        trace = make_request()["trace"]
        for i in range(5):
            ev = sink.emit(
                activity_id="act_0123456789ab",
                request_id="req_1234abcd5678ef90",
                event_type="action.proposed",
                trace=trace,
                actor={"component": "action-engine"},
                action={"action_id": "system.read_status", "action_version": "0.1.0", "state": "proposed"},
                summary="Action proposed.",
            )
            self.assertEqual(validate_activity_event(ev), [])
            self.assertNotIn("parameters_redacted", ev)
        self.assertEqual(len(sink.events()), 3)
        self.assertEqual(sink.dropped_count(), 2)


class TestCA01ApprovalSemantics(unittest.TestCase):
    def test_binding_digest_consumption_replay_and_expiry(self):
        now = [FIXED_NOW]
        store = ApprovalChallengeStore(clock=lambda: now[0])
        kwargs = dict(
            action_id="memory.write",
            action_version="0.1.0",
            descriptor_sha256="a" * 64,
            parameters={"fact_text": "Test", "tier": "core"},
            session_id="ses_9f8e7d6c5b4a3210",
            device_id="local-desktop",
            manifest_version="0.2.0",
            policy_version="0.1.0",
        )
        challenge = store.issue(**kwargs)
        self.assertTrue(challenge["single_use"])
        self.assertEqual(challenge["max_uses"], 1)
        self.assertRegex(challenge["challenge_id"], r"^chl_[0-9a-f]{8,32}$")

        expected = compute_binding_digest(expires_at_utc=challenge["expires_at_utc"], **kwargs)
        self.assertEqual(challenge["binding_digest"], expected)

        # Geaenderte Parameter oder Sitzung aendern den Digest
        changed = compute_binding_digest(expires_at_utc=challenge["expires_at_utc"], **{**kwargs, "parameters": {"fact_text": "Anders"}})
        self.assertNotEqual(expected, changed)
        changed_session = compute_binding_digest(expires_at_utc=challenge["expires_at_utc"], **{**kwargs, "session_id": "ses_000000000000"})
        self.assertNotEqual(expected, changed_session)
        self.assertEqual(parameter_digest(kwargs["parameters"]), parameter_digest(dict(kwargs["parameters"])))

        self.assertEqual(store.consume(challenge["challenge_id"], changed)["error"], "approval_binding_mismatch")
        ok = store.consume(challenge["challenge_id"], expected)
        self.assertTrue(ok["ok"])
        self.assertEqual(store.consume(challenge["challenge_id"], expected)["error"], "approval_reused")

        second = store.issue(**kwargs)
        store.invalidate_all()
        self.assertEqual(store.consume(second["challenge_id"], second["binding_digest"])["error"], "approval_unknown")

        third = store.issue(**kwargs)
        now[0] = FIXED_NOW + timedelta(seconds=121)
        self.assertEqual(store.consume(third["challenge_id"], third["binding_digest"])["error"], "approval_expired")


class _FakeOllama:
    def __init__(self) -> None:
        self.installed = []
        self.loaded = []

    def list_installed(self):
        return True, [], None

    def list_loaded(self):
        return True, [], None

    def unload_model(self, model):
        return True

    def unload_all(self):
        return []

    def warm_model(self, model, keep_alive="2m"):
        return True, 0.0, None


class TestCA01PlatformIntegration(unittest.TestCase):
    def setUp(self):
        patcher = mock.patch.dict(os.environ, {"VORTEK_DEV_LEGACY_PRINCIPAL": "1"})
        patcher.start()
        self.addCleanup(patcher.stop)

        def forbidden(*_a, **_k):
            raise AssertionError("probe must not be called by system.read_status")

        rc = ResourceCoordinator(
            ollama=_FakeOllama(),
            gpu_probe=forbidden,
            mem_probe=forbidden,
            cpu_probe=forbidden,
        )
        rt = UnifiedRuntimeManager(
            resource_coordinator=rc,
            gateway_port=1,
            voice_port=1,
            process_probe=forbidden,
            port_probe=forbidden,
            j04_probe=forbidden,
        )
        self._integrity_env = mock.patch.dict(
            os.environ, {"VORTEK_INTEGRITY_MODE": "development_unsigned"}, clear=False
        )
        self._integrity_env.start()
        self.server, self.token = create_platform_server(
            port=0,
            auth_token="test-ca01-token",
            resource_coordinator=rc,
            runtime_manager=rt,
        )
        self._integrity_env.stop()
        self.port = self.server.server_port
        self.thread = threading.Thread(target=self.server.serve_forever, kwargs={"poll_interval": 0.1}, daemon=True)
        self.thread.start()

    def tearDown(self):
        self.server.shutdown()
        self.server.server_close()
        self.thread.join(timeout=2.0)

    def _req(self, method, path, headers=None, body=None):
        conn = http.client.HTTPConnection("127.0.0.1", self.port, timeout=5)
        hdrs = {"Host": f"127.0.0.1:{self.port}"}
        if headers:
            hdrs.update(headers)
        raw = None
        if body is not None:
            raw = json.dumps(body).encode("utf-8")
            hdrs["Content-Type"] = "application/json"
        conn.request(method, path, body=raw, headers=hdrs)
        resp = conn.getresponse()
        data = resp.read().decode("utf-8", errors="replace")
        conn.close()
        return resp.status, data

    def test_internal_engine_uses_store_snapshot_without_side_effects(self):
        store = self.server.state_store
        self.assertIsNotNone(store.action_engine)
        self.assertIsNotNone(store.action_registry)
        self.assertIsNone(store.action_init_error)
        auth = {"Authorization": f"Bearer {self.token}"}

        # Bestehende Plattformfunktion bleibt unveraendert.
        st, body = self._req("GET", "/health")
        self.assertEqual(st, 200)
        self.assertTrue(json.loads(body)["ok"])

        st, _ = self._req("POST", "/v1/platform/operating-state", headers=auth, body={"power_profile": "eco"})
        self.assertEqual(st, 200)

        res = store.action_engine.execute(principal(), make_request())
        self.assertEqual(res["status"], "succeeded", res)
        self.assertEqual(res["result"]["operating_state"]["power_profile"], "eco")
        self.assertEqual(res["result"]["data_source"]["component"], "platform-runtime")
        self.assertEqual(res["result"]["snapshot"]["state_version"], 2)
        self.assertEqual(res["resource_usage"]["model_calls"], 0)

        # Keine neue oeffentliche Execute-Route
        st, body = self._req(
            "POST", "/v1/platform/actions/execute", headers=auth, body=make_request()
        )
        self.assertEqual(st, 404)
        self.assertEqual(json.loads(body)["error"], "not_found")

        # Unauthentifiziert bleibt alles gesperrt
        st, _ = self._req("POST", "/v1/platform/actions/execute", body=make_request())
        self.assertEqual(st, 401)

        # Handler bleibt intern: Request kann nicht ueber bestehende Betriebszustand-Route
        # eine Action ausloesen.
        st, body = self._req(
            "POST", "/v1/platform/operating-state", headers=auth, body={"action_id": "system.read_status"}
        )
        self.assertEqual(st, 200)
        self.assertNotIn("action_result", body)

    def test_server_close_closes_internal_engine(self):
        store = self.server.state_store
        engine = store.action_engine
        self.assertFalse(engine.closed)
        self.server.shutdown()
        self.server.server_close()
        self.thread.join(timeout=2.0)
        self.assertTrue(engine.closed)
        res = engine.execute(principal(), make_request())
        self.assertEqual(res["status"], "rejected")
        self.assertEqual(res["error"]["code"], "engine_shutdown")


if __name__ == "__main__":
    unittest.main(verbosity=2)
