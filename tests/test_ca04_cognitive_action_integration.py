"""CA04 - Cognitive Action Integration: automatisierte Abnahme.

Deterministischer Brain-Mock, Core-Testadapter, bestehende Action Engine,
Policy, Audit, Activity Inspector und Loop Guard. Keine Live-/GPU-/Ollama-/
Mikrofon-Tests, keine produktiven Schluessel.
"""

from __future__ import annotations

if __name__ == "__main__":
    import _isolate  # noqa: F401,E402 - direkter Aufruf: Profilisolation
import copy
import json
import shutil
import sys
import tempfile
import threading
import time
import unittest
from datetime import datetime, timedelta, timezone
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parent.parent
if str(REPO_ROOT) not in sys.path:
    sys.path.insert(0, str(REPO_ROOT))

from evolution_platform.vortek.activity import ActivitySink
from evolution_platform.vortek.audit import AuditLog, MemoryAuditBackend
from evolution_platform.vortek.cognitive import (
    ConversationController,
    DeterministicGermanBrain,
    GroundedResponseFormatter,
    discover_capabilities,
    validate_action_proposal,
)
from evolution_platform.vortek.core_telemetry import (
    CORE_TELEMETRY_SNAPSHOT_SCHEMA,
    TEST_SOURCE,
    CoreTelemetryAdapter,
    core_snapshot_from_gateway_telemetry,
)
from evolution_platform.vortek.engine import ActionEngine
from evolution_platform.vortek.inspector import ActivityInspector
from evolution_platform.vortek.integrity import (
    bootstrap_trust_state,
    ensure_protected_directory,
    parse_strict_json_bytes,
)
from evolution_platform.vortek.policy import PolicyEngine
from evolution_platform.vortek.principals import TrustedPrincipalService
from evolution_platform.vortek.registry import (
    RegistryConfig,
    RegistryError,
    build_default_registry,
)

NOW = datetime(2026, 12, 20, 10, 15, 0, tzinfo=timezone.utc)
SESSION_ID = "ses_9f8e7d6c5b4a3210"
DEVICE_ID = "local-desktop"
GIB = 1073741824
FIXTURE_DIR = REPO_ROOT / "tests" / "fixtures" / "ad04"
MANIFEST_PATH = REPO_ROOT / "contracts" / "vortek" / "manifest.v1.json"
CATALOG_PATH = REPO_ROOT / "contracts" / "vortek" / "action_catalog.json"
ENVELOPE_PATH = REPO_ROOT / "contracts" / "vortek" / "vortek.signature-envelope.v1.json"
STORE_TEMPLATE = json.loads((FIXTURE_DIR / "trust_store.template.json").read_text(encoding="utf-8"))
_MISSING = object()


def fixed_clock() -> datetime:
    return NOW


def iso(dt: datetime) -> str:
    return dt.strftime("%Y-%m-%dT%H:%M:%S.%f")[:-3] + "Z"


def make_core_snapshot(
    *,
    captured: datetime = NOW,
    source: str = TEST_SOURCE,
    authorized: bool = True,
    live: bool = True,
    stale_after_ms: int = 5000,
    overrides: dict | None = None,
    omit: tuple[str, ...] = (),
    readings_override: list[dict] | None = None,
) -> dict:
    overrides = overrides or {}
    readings = readings_override
    if readings is None:
        base = [
            ("cpu.load", 23.5, "percent", "sysinfo"),
            ("gpu.load", 41.0, "percent", "NVML"),
            ("gpu.temp", 55.0, "celsius", "NVML"),
            ("gpu.memory", 12.0, "percent", "NVML"),
            ("vram.used", 3 * GIB, "bytes", "NVML"),
            ("vram.total", 12 * GIB, "bytes", "NVML"),
            ("ram.used", 10 * GIB, "bytes", "sysinfo"),
            ("ram.total", 32 * GIB, "bytes", "sysinfo"),
            ("gpu.power", 80.0, "watt", "NVML"),
            ("gpu.limit", 200.0, "watt", "NVML"),
        ]
        readings = []
        for metric, value, unit, reading_source in base:
            if metric in omit:
                continue
            ov = overrides.get(metric, {})
            readings.append(
                {
                    "id": metric,
                    "value": ov.get("value", value),
                    "unit": ov.get("unit", unit),
                    "state": ov.get("state", "Available"),
                    "age_ms": ov.get("age_ms", 120),
                    "source": reading_source,
                    "captured_at_utc": iso(captured),
                }
            )
        for metric, ov in overrides.items():
            if metric in omit or any(r["id"] == metric for r in readings):
                continue
            readings.append(
                {
                    "id": metric,
                    "value": ov.get("value"),
                    "unit": ov.get("unit", "percent"),
                    "state": ov.get("state", "Available"),
                    "age_ms": ov.get("age_ms", 120),
                    "source": "sysinfo",
                    "captured_at_utc": iso(captured),
                }
            )
    return {
        "schema": CORE_TELEMETRY_SNAPSHOT_SCHEMA,
        "source": source,
        "authorized": authorized,
        "live": live,
        "captured_at_utc": iso(captured),
        "stale_after_ms": stale_after_ms,
        "readings": readings,
    }


def make_state_snapshot(core_telemetry=_MISSING, *, state_version: int = 7, captured: datetime = NOW) -> dict:
    snap = {
        "present": True,
        "captured_at_utc": iso(captured),
        "source_updated_at_utc": iso(captured),
        "state_version": state_version,
        "operating_state": {
            "power_profile": "active",
            "connectivity_mode": "hybrid",
            "conversation_state": "idle",
            "device_state": {"gaming_detected": False},
            "overlays": {"diagnostic": False, "maintenance": False, "learning": False},
        },
    }
    if core_telemetry is not _MISSING:
        snap["core_telemetry"] = core_telemetry
    return snap


def make_registry(*, source_state: str = "available", allow_test_source: bool = True):
    return build_default_registry(
        integrity_mode="development_unsigned",
        config=RegistryConfig(
            source_state=source_state,
            allow_test_telemetry_source=allow_test_source,
        ),
        clock=fixed_clock,
    )


def make_auth():
    return TrustedPrincipalService(clock=fixed_clock)


def issue(auth, role: str = "owner", actor: str = "owner"):
    return auth.issue_credential(
        actor=actor,
        role=role,
        session_id=SESSION_ID,
        device_id=DEVICE_ID,
        ttl_seconds=300,
    )


def make_env(
    *,
    provider=None,
    registry=None,
    brain=None,
    auth=None,
    max_time_ms: int = 30000,
    activity=None,
    audit=None,
):
    auth = auth or make_auth()
    reg = registry if registry is not None else make_registry()
    activity = activity or ActivitySink(clock=fixed_clock)
    audit = audit or AuditLog(MemoryAuditBackend(max_records=500))
    engine = ActionEngine(
        registry=reg,
        policy=PolicyEngine(),
        snapshot_provider=provider or (lambda: make_state_snapshot(make_core_snapshot())),
        activity_sink=activity,
        auth_service=auth,
        audit_log=audit,
        clock=fixed_clock,
    )
    controller = ConversationController(
        engine=engine,
        registry=reg,
        brain=brain or DeterministicGermanBrain(),
        activity_sink=activity,
        clock=fixed_clock,
        max_time_ms=max_time_ms,
    )
    return controller, engine, activity, audit, auth, reg


def valid_proposal(intent: str = "cpu_load", action_id: str = "system.read_status", version: str = "0.1.0") -> dict:
    return {
        "schema": "vortek.action-proposal.v1",
        "document_type": "action_proposal",
        "proposal_id": "prp_0123456789abcdef",
        "intent": intent,
        "action_id": action_id,
        "action_version": version,
        "parameters": {},
        "reason_code": "scripted_test",
        "display_summary": "Testvorschlag",
    }


class ScriptedBrain:
    def __init__(self, proposal: dict | None) -> None:
        self.proposal = proposal
        self.calls = 0
        self.seen_capabilities: list[dict] = []

    def propose(self, utterance, capabilities, observations):
        self.calls += 1
        self.seen_capabilities = copy.deepcopy(capabilities)
        return copy.deepcopy(self.proposal)


class RecordingBrain:
    def __init__(self) -> None:
        self.inner = DeterministicGermanBrain()
        self.seen_capabilities: list[dict] = []

    def propose(self, utterance, capabilities, observations):
        self.seen_capabilities = copy.deepcopy(capabilities)
        return self.inner.propose(utterance, capabilities, observations)


class TestCA04CoreTelemetryAdapter(unittest.TestCase):
    def test_valid_core_snapshot_projects_allowlisted_values_with_source_and_age(self):
        adapter = CoreTelemetryAdapter(now=NOW, allow_test_source=True)
        out = adapter.project(make_core_snapshot())
        self.assertEqual(out["schema"], "vortek.core-telemetry.v1")
        self.assertTrue(out["available"])
        self.assertEqual(out["source"], TEST_SOURCE)
        self.assertEqual(out["age_ms"], 0)
        self.assertFalse(out["stale"])
        readings = {r["metric"]: r for r in out["readings"]}
        self.assertEqual(readings["cpu.load"]["value"], 23.5)
        self.assertEqual(readings["cpu.load"]["state"], "available")
        self.assertEqual(readings["gpu.temp"]["value"], 55.0)
        self.assertEqual(readings["vram.used"]["value"], 3 * GIB)
        self.assertEqual(out["unsupported"][0]["metric"], "cpu.temp")
        self.assertEqual(out["unsupported"][0]["state"], "unsupported")

    def test_test_source_requires_explicit_test_mode(self):
        adapter = CoreTelemetryAdapter(now=NOW, allow_test_source=False)
        out = adapter.project(make_core_snapshot())
        self.assertFalse(out["available"])
        self.assertEqual(out["reason"], "core_telemetry_unauthorized")
        self.assertTrue(all(r["value"] is None for r in out["readings"]))

    def test_unauthorized_or_non_live_snapshot_fails_closed(self):
        adapter = CoreTelemetryAdapter(now=NOW, allow_test_source=True)
        unauthorized = adapter.project(make_core_snapshot(authorized=False))
        self.assertFalse(unauthorized["available"])
        self.assertEqual(unauthorized["reason"], "core_telemetry_unauthorized")
        not_live = adapter.project(make_core_snapshot(live=False))
        self.assertFalse(not_live["available"])
        self.assertEqual(not_live["reason"], "core_telemetry_unavailable")
        bad = adapter.project({"schema": "other", "source": TEST_SOURCE})
        self.assertFalse(bad["available"])
        self.assertEqual(bad["reason"], "core_telemetry_invalid")

    def test_stale_and_missing_values_are_explicit(self):
        adapter = CoreTelemetryAdapter(now=NOW, allow_test_source=True)
        stale = adapter.project(make_core_snapshot(captured=NOW - timedelta(seconds=10)))
        readings = {r["metric"]: r for r in stale["readings"]}
        self.assertTrue(stale["stale"])
        self.assertEqual(readings["cpu.load"]["state"], "stale")
        self.assertEqual(readings["cpu.load"]["reason"], "telemetry_stale")
        self.assertGreater(readings["cpu.load"]["age_ms"], 5000)

        missing = adapter.project(make_core_snapshot(omit=("gpu.temp",)))
        missing_readings = {r["metric"]: r for r in missing["readings"]}
        self.assertEqual(missing_readings["gpu.temp"]["state"], "missing")
        self.assertIsNone(missing_readings["gpu.temp"]["value"])
        self.assertEqual(missing_readings["gpu.temp"]["reason"], "sensor_missing")

    def test_gateway_signed_snapshot_conversion_rejects_unsigned_or_non_live(self):
        gw = {
            "schema": "ferrum.telemetry.snapshot.v1",
            "source": "ferrum-core",
            "trust": "j04sig2-signed",
            "live": True,
            "observedAt": int(NOW.timestamp() * 1000),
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
                "cpu": {"state": "fresh", "value": 12.5},
                "gpu": {"state": "fresh", "value": 20.0},
                "gpuTemp": {"state": "fresh", "value": 48.0},
                "gpuPower": {"state": "fresh", "value": 75.0},
                "vram": {"state": "fresh", "value": 2 * GIB},
                "vramTotal": {"state": "fresh", "value": 8 * GIB},
                "ram": {"state": "fresh", "value": 10 * GIB},
                "ramTotal": {"state": "fresh", "value": 32 * GIB},
                "cpuTemp": {"state": "missing"},
            },
        }
        snap = core_snapshot_from_gateway_telemetry(gw, now=NOW)
        self.assertIsNotNone(snap)
        self.assertEqual(snap["source"], "j04sig2-signed")
        out = CoreTelemetryAdapter(now=NOW, allow_test_source=False).project(snap)
        self.assertTrue(out["available"])
        readings = {r["metric"]: r for r in out["readings"]}
        self.assertEqual(readings["cpu.load"]["value"], 12.5)
        self.assertEqual(readings["gpu.temp"]["value"], 48.0)
        self.assertEqual(readings["vram.total"]["value"], 8 * GIB)
        self.assertIsNone(core_snapshot_from_gateway_telemetry({**gw, "trust": "unsigned"}, now=NOW))
        self.assertIsNone(core_snapshot_from_gateway_telemetry({**gw, "live": False}, now=NOW))


class TestCA04BrainBridgeAndResponse(unittest.TestCase):
    def test_german_intent_mapping(self):
        brain = DeterministicGermanBrain()
        cases = {
            "Wie stark ist mein PC ausgelastet?": "cpu_load",
            "Wie viel Grafikspeicher ist noch frei?": "vram_free",
            "Wie warm ist meine Grafikkarte?": "gpu_temperature",
            "Wie viel Arbeitsspeicher habe ich noch?": "ram_free",
            "Wie sieht mein Systemstatus aus?": "system_status",
            "Wie warm ist meine CPU?": "cpu_temperature",
        }
        for utterance, expected in cases.items():
            self.assertEqual(brain.classify(utterance), expected, utterance)
        self.assertIsNone(brain.classify("Wie ist das Wetter?"))
        self.assertIsNone(brain.classify(""))

    def test_successful_cpu_query_grounded_and_activity_sequence(self):
        provider_calls = {"n": 0}

        def provider():
            provider_calls["n"] += 1
            return make_state_snapshot(make_core_snapshot())

        controller, engine, activity, audit, auth, _reg = make_env(provider=provider)
        _secret, ctx = issue(auth, "owner")
        result = controller.run_turn(ctx, "Wie stark ist mein PC ausgelastet?")
        self.assertEqual(result["status"], "completed")
        self.assertTrue(result["executed"])
        self.assertTrue(result["grounded"])
        self.assertEqual(result["intent"], "cpu_load")
        self.assertEqual(result["action_result"]["status"], "succeeded")
        self.assertIn("23,5 %", result["text"])
        self.assertIn(TEST_SOURCE, result["text"])
        self.assertIn("Alter: 120 ms", result["text"])
        self.assertEqual(result["grounding"]["metrics"]["cpu.load"]["value"], 23.5)
        self.assertEqual(provider_calls["n"], 1)
        event_types = [e["event_type"] for e in result["activity_events"]]
        self.assertEqual(
            event_types,
            [
                "cognitive.understanding",
                "cognitive.planning",
                "cognitive.action_proposed",
                "cognitive.permission_check",
                "cognitive.executing",
                "cognitive.result_received",
                "cognitive.completed",
            ],
        )
        controller_activity_id = result["activity_events"][0]["activity_id"]
        self.assertEqual(result["action_result"]["activity_id"], controller_activity_id)
        self.assertTrue(all(e["activity_id"] == controller_activity_id for e in result["activity_events"]))
        engine_events = [e for e in activity.events() if e["activity_id"] == controller_activity_id]
        self.assertTrue(any(e["event_type"] == "action.result" for e in engine_events))
        self.assertTrue(any(e["event_type"] == "policy.decided" for e in engine_events))
        records = audit.records()
        self.assertTrue(any(r["event_type"] == "action.result" for r in records))

    def test_all_example_queries_reflect_actual_values_and_provenance(self):
        controller, _engine, _activity, _audit, auth, _reg = make_env()
        _secret, ctx = issue(auth, "observer")
        cases = [
            ("Wie stark ist mein PC ausgelastet?", ["23,5 %", "CPU-Auslastung"]),
            ("Wie viel Grafikspeicher ist noch frei?", ["9,00 GiB frei", "belegt: 3,00 GiB", "gesamt: 12,00 GiB"]),
            ("Wie warm ist meine Grafikkarte?", ["55,0 °C", "GPU-Temperatur"]),
            ("Wie viel Arbeitsspeicher habe ich noch?", ["22,00 GiB frei", "belegt: 10,00 GiB", "gesamt: 32,00 GiB"]),
            ("Wie sieht mein Systemstatus aus?", ["Systemstatus:", "Betriebsmodus active", "CPU-Auslastung: 23,5 %", "GPU-Temperatur: 55,0 °C"]),
        ]
        for utterance, needles in cases:
            result = controller.run_turn(ctx, utterance)
            self.assertEqual(result["status"], "completed", utterance)
            self.assertEqual(result["action_result"]["status"], "succeeded", utterance)
            for needle in needles:
                self.assertIn(needle, result["text"], utterance)
            self.assertIn("Quelle:", result["text"], utterance)
            self.assertIn(TEST_SOURCE, result["text"], utterance)

    def test_stale_telemetry_is_not_presented_as_current(self):
        stale_core = make_core_snapshot(captured=NOW - timedelta(seconds=10))
        controller, _engine, _activity, _audit, auth, _reg = make_env(
            provider=lambda: make_state_snapshot(stale_core)
        )
        _secret, ctx = issue(auth, "owner")
        result = controller.run_turn(ctx, "Wie stark ist mein PC ausgelastet?")
        self.assertEqual(result["status"], "completed")
        self.assertIn("veraltet", result["text"])
        self.assertNotIn("23,5 %", result["text"])
        self.assertEqual(result["grounding"]["metrics"]["cpu.load"]["state"], "stale")
        self.assertTrue(result["grounding"]["stale"])

    def test_missing_sensor_value_is_marked(self):
        core = make_core_snapshot(omit=("gpu.temp",))
        controller, _engine, _activity, _audit, auth, _reg = make_env(
            provider=lambda: make_state_snapshot(core)
        )
        _secret, ctx = issue(auth, "owner")
        result = controller.run_turn(ctx, "Wie warm ist meine Grafikkarte?")
        self.assertEqual(result["status"], "completed")
        self.assertIn("nicht verfügbar", result["text"])
        self.assertIn("Sensorwert fehlt", result["text"])
        self.assertNotIn("55,0", result["text"])
        self.assertEqual(result["grounding"]["metrics"]["gpu.temp"]["state"], "missing")
        self.assertIsNone(result["grounding"]["metrics"]["gpu.temp"]["value"])

    def test_missing_core_is_reported_without_fabricated_values(self):
        controller, _engine, _activity, _audit, auth, _reg = make_env(
            provider=lambda: make_state_snapshot()
        )
        _secret, ctx = issue(auth, "owner")
        result = controller.run_turn(ctx, "Wie viel Grafikspeicher ist noch frei?")
        self.assertEqual(result["status"], "completed")
        self.assertEqual(result["action_result"]["status"], "succeeded")
        self.assertIn("Core-Telemetrie ist nicht verfügbar", result["text"])
        self.assertNotIn("GiB", result["text"])
        self.assertNotIn("23,5", result["text"])
        self.assertIsNone(result["grounding"]["source"])

    def test_cpu_temperature_remains_unsupported(self):
        controller, _engine, _activity, _audit, auth, _reg = make_env()
        _secret, ctx = issue(auth, "owner")
        result = controller.run_turn(ctx, "Wie warm ist meine CPU?")
        self.assertEqual(result["status"], "completed")
        self.assertIn("nicht unterstützt", result["text"])
        self.assertIn("Core-Vertrag", result["text"])
        self.assertIn("unsupported", result["text"])
        self.assertNotIn("°C", result["text"])

    def test_hallucinated_action_rejected_before_handler(self):
        provider_calls = {"n": 0}

        def provider():
            provider_calls["n"] += 1
            return make_state_snapshot(make_core_snapshot())

        brain = ScriptedBrain(valid_proposal(action_id="shell.exec"))
        controller, _engine, _activity, _audit, auth, _reg = make_env(provider=provider, brain=brain)
        _secret, ctx = issue(auth, "owner")
        result = controller.run_turn(ctx, "Führe einen Befehl aus")
        self.assertEqual(result["status"], "rejected")
        self.assertFalse(result["executed"])
        self.assertIsNone(result["action_result"])
        self.assertEqual(provider_calls["n"], 0)
        self.assertIn("abgelehnt", result["text"])
        self.assertIn("capability_not_available", result["error_code"])
        self.assertEqual(result["activity_events"][-1]["event_type"], "cognitive.rejected")

    def test_manipulated_action_proposal_rejected_before_handler(self):
        provider_calls = {"n": 0}

        def provider():
            provider_calls["n"] += 1
            return make_state_snapshot(make_core_snapshot())

        cases = []
        extra = valid_proposal()
        extra["credential"] = "vpc_deadbeef_claim"
        cases.append(extra)
        extra2 = valid_proposal()
        extra2["role"] = "owner"
        cases.append(extra2)
        params = valid_proposal()
        params["parameters"] = {"focus": "gpu"}
        cases.append(params)
        bad_ver = valid_proposal(version="9.9.9")
        cases.append(bad_ver)
        for proposal in cases:
            brain = ScriptedBrain(proposal)
            controller, _engine, _activity, _audit, auth, _reg = make_env(
                provider=provider, brain=brain
            )
            _secret, ctx = issue(auth, "owner")
            result = controller.run_turn(ctx, "Wie stark ist mein PC ausgelastet?")
            self.assertEqual(result["status"], "rejected", proposal)
            self.assertFalse(result["executed"])
            self.assertIsNone(result["action_result"])
            self.assertIn("abgelehnt", result["text"])
        self.assertEqual(provider_calls["n"], 0)

    def test_unauthorized_principal_is_denied_without_handler(self):
        provider_calls = {"n": 0}

        def provider():
            provider_calls["n"] += 1
            return make_state_snapshot(make_core_snapshot())

        controller, _engine, _activity, _audit, auth, _reg = make_env(provider=provider)
        _secret, ctx = issue(auth, "service", actor="service-account")
        result = controller.run_turn(ctx, "Wie stark ist mein PC ausgelastet?")
        self.assertEqual(result["status"], "rejected")
        self.assertFalse(result["executed"])
        self.assertIsNone(result["action_result"])
        self.assertEqual(provider_calls["n"], 0)
        self.assertIn("abgelehnt", result["text"])
        self.assertEqual(result["status"] != "rejected" and result["executed"], False)

    def test_manifest_integrity_failure_fails_closed(self):
        tmp = Path(tempfile.mkdtemp(prefix="norvak-ca04-integrity-"))
        try:
            ensure_protected_directory(tmp, code="integrity_trust_store_invalid")
            store_path = tmp / "trust-store.v1.json"
            state_path = tmp / "trust-state.v1.json"
            store_path.write_text(json.dumps(copy.deepcopy(STORE_TEMPLATE), indent=2) + "\n", encoding="utf-8")
            bootstrap_trust_state(trust_state_path=state_path, confirm=True)
            manifest = parse_strict_json_bytes(MANIFEST_PATH.read_bytes(), label="manifest")
            manifest["capabilities"][0]["description"] = "tampered"
            tampered = tmp / "manifest.v1.json"
            tampered.write_text(json.dumps(manifest, indent=2) + "\n", encoding="utf-8")
            with self.assertRaises(RegistryError) as ctx:
                build_default_registry(
                    manifest_path=tampered,
                    catalog_path=CATALOG_PATH,
                    envelope_path=ENVELOPE_PATH,
                    trust_store_path=store_path,
                    trust_state_path=state_path,
                    now=NOW,
                    clock=fixed_clock,
                )
            self.assertEqual(ctx.exception.code, "integrity_digest_mismatch")
            self.assertIn("manifest", str(ctx.exception))
        finally:
            shutil.rmtree(tmp, ignore_errors=True)

    def test_brain_receives_only_allowed_capabilities(self):
        brain = RecordingBrain()
        controller, _engine, _activity, _audit, auth, _reg = make_env(brain=brain)
        _secret, ctx = issue(auth, "owner")
        result = controller.run_turn(ctx, "Wie sieht mein Systemstatus aus?")
        self.assertEqual(result["status"], "completed")
        self.assertEqual(len(brain.seen_capabilities), 1)
        cap = brain.seen_capabilities[0]
        self.assertEqual(cap["action_id"], "system.read_status")
        self.assertEqual(cap["action_version"], "0.1.0")
        self.assertEqual(cap["effect_class"], "read_only")
        self.assertEqual(cap["risk_tier"], 0)
        self.assertNotIn("handler", cap)

    def test_unavailable_capability_rejected(self):
        provider_calls = {"n": 0}

        def provider():
            provider_calls["n"] += 1
            return make_state_snapshot(make_core_snapshot())

        reg = make_registry(source_state="unavailable")
        controller, _engine, _activity, _audit, auth, _reg = make_env(provider=provider, registry=reg)
        _secret, ctx = issue(auth, "owner")
        result = controller.run_turn(ctx, "Wie stark ist mein PC ausgelastet?")
        self.assertEqual(result["status"], "rejected")
        self.assertFalse(result["executed"])
        self.assertEqual(provider_calls["n"], 0)
        self.assertIn("nicht verfügbar", result["text"])

    def test_unknown_intent_is_rejected_honestly(self):
        provider_calls = {"n": 0}

        def provider():
            provider_calls["n"] += 1
            return make_state_snapshot(make_core_snapshot())

        controller, _engine, _activity, _audit, auth, _reg = make_env(provider=provider)
        _secret, ctx = issue(auth, "owner")
        result = controller.run_turn(ctx, "Erzähl mir einen Witz")
        self.assertEqual(result["status"], "rejected")
        self.assertFalse(result["executed"])
        self.assertEqual(provider_calls["n"], 0)
        self.assertIn("keine Aktion ausgeführt", result["text"])
        self.assertNotIn("erfolgreich", result["text"])

    def test_failed_action_is_not_reported_as_success(self):
        controller, _engine, _activity, _audit, auth, _reg = make_env(
            provider=lambda: {"present": False, "captured_at_utc": iso(NOW)}
        )
        _secret, ctx = issue(auth, "owner")
        result = controller.run_turn(ctx, "Wie stark ist mein PC ausgelastet?")
        self.assertEqual(result["status"], "failed")
        self.assertTrue(result["executed"])
        self.assertEqual(result["action_result"]["status"], "failed")
        self.assertIn("nicht verfügbar", result["text"])
        self.assertNotIn("erfolgreich", result["text"])
        self.assertNotIn("23,5", result["text"])
        self.assertEqual(result["activity_events"][-1]["event_type"], "cognitive.failed")

    def test_activity_events_do_not_expose_utterance_secrets_or_thoughts(self):
        activity = ActivitySink(clock=fixed_clock)
        audit = AuditLog(MemoryAuditBackend(max_records=500))
        controller, _engine, _activity, _audit, auth, _reg = make_env(activity=activity, audit=audit)
        _secret, ctx = issue(auth, "owner")
        utterance = "Wie stark ist mein PC ausgelastet? geheim vpc_abcdef123456_token"
        result = controller.run_turn(ctx, utterance)
        self.assertEqual(result["status"], "completed")
        raw = json.dumps(activity.events(), ensure_ascii=False)
        for forbidden in ("geheim", "vpc_", "abcdef123456_token", "Bearer ", "reasoning", "chain_of_thought", "memory_content", "prompt"):
            self.assertNotIn(forbidden, raw)
        inspector = ActivityInspector(audit, activity, clock=fixed_clock)
        snap = inspector.snapshot(limit=100, activity_id=activity.events()[0]["activity_id"])
        self.assertTrue(snap["read_only"])
        self.assertTrue(any(e["event_type"].startswith("cognitive.") for e in snap["activity_events"]))
        self.assertNotIn("geheim", json.dumps(snap, ensure_ascii=False))

    def test_proposal_contract_strict_validation(self):
        self.assertEqual(validate_action_proposal(valid_proposal()), [])
        self.assertEqual(validate_action_proposal(valid_proposal(intent="gpu_temperature")), [])
        bad_cases = [
            None,
            [],
            {**valid_proposal(), "extra": True},
            {k: v for k, v in valid_proposal().items() if k != "intent"},
            valid_proposal(intent="shell_exec"),
            valid_proposal(action_id="invalid action"),
            valid_proposal(version="v1"),
            {**valid_proposal(), "parameters": {"x": 1}},
            {**valid_proposal(), "proposal_id": "bad"},
            {**valid_proposal(), "display_summary": ""},
        ]
        for bad in bad_cases:
            self.assertNotEqual(validate_action_proposal(bad), [], bad)


class TestCA04ConversationControllerGuards(unittest.TestCase):
    def test_loop_guard_stops_repeated_identical_action(self):
        provider_calls = {"n": 0}

        def provider():
            provider_calls["n"] += 1
            return make_state_snapshot(make_core_snapshot())

        brain = ScriptedBrain(valid_proposal())
        controller, _engine, _activity, _audit, auth, _reg = make_env(provider=provider, brain=brain)
        _secret, ctx = issue(auth, "owner")
        result = controller.run_turn(ctx, "Endlosschleife")
        self.assertEqual(result["status"], "failed")
        self.assertEqual(result["error_code"], "loop_guard_repeat_limit")
        self.assertIn("Loop Guard", result["text"])
        self.assertIn("repeat_limit", result["text"])
        self.assertEqual(provider_calls["n"], 3)
        self.assertGreaterEqual(len(result["loop_guard"]["retry_counts"]), 1)
        self.assertEqual(result["loop_guard"]["state"], "stopped")
        self.assertEqual(result["activity_events"][-1]["event_type"], "cognitive.failed")
        self.assertFalse(any(e["event_type"] == "cognitive.completed" for e in result["activity_events"]))

    def test_loop_guard_stops_no_progress_without_unbounded_retries(self):
        provider_calls = {"n": 0}

        def provider():
            provider_calls["n"] += 1
            return {"present": False, "captured_at_utc": iso(NOW)}

        brain = ScriptedBrain(valid_proposal())
        controller, _engine, _activity, _audit, auth, _reg = make_env(provider=provider, brain=brain)
        _secret, ctx = issue(auth, "owner")
        result = controller.run_turn(ctx, "Fehlerhafte Wiederholung")
        self.assertEqual(result["status"], "failed")
        self.assertEqual(result["error_code"], "loop_guard_no_progress")
        self.assertEqual(provider_calls["n"], 3)
        self.assertIn("no_progress", result["text"])

    def test_timeout_and_deadline_budget_honest_cancellation(self):
        def slow_provider():
            time.sleep(0.08)
            return make_state_snapshot(make_core_snapshot())

        controller, _engine, _activity, _audit, auth, _reg = make_env(
            provider=slow_provider, max_time_ms=20
        )
        _secret, ctx = issue(auth, "owner")
        result = controller.run_turn(ctx, "Wie stark ist mein PC ausgelastet?")
        self.assertIn(result["status"], ("cancelled", "failed"))
        self.assertNotEqual(result["status"], "completed")
        self.assertIn("Zeit", result["text"])
        self.assertIn("abgebrochen", result["text"])
        self.assertIsNotNone(result["action_result"])
        self.assertIn(result["action_result"]["status"], ("timed_out", "rejected"))
        self.assertFalse(any(e["event_type"] == "cognitive.completed" for e in result["activity_events"]))
        self.assertIn(result["activity_events"][-1]["event_type"], ("cognitive.cancelled", "cognitive.failed"))

    def test_cancellation_event_prevents_handler_start(self):
        provider_calls = {"n": 0}

        def provider():
            provider_calls["n"] += 1
            return make_state_snapshot(make_core_snapshot())

        controller, _engine, _activity, _audit, auth, _reg = make_env(provider=provider)
        _secret, ctx = issue(auth, "owner")
        cancel = threading.Event()
        cancel.set()
        result = controller.run_turn(ctx, "Wie stark ist mein PC ausgelastet?", cancel_event=cancel)
        self.assertEqual(result["status"], "cancelled")
        self.assertFalse(result["executed"])
        self.assertEqual(provider_calls["n"], 0)
        self.assertIn("abgebrochen", result["text"])
        self.assertEqual(result["activity_events"][-1]["event_type"], "cognitive.cancelled")

    def test_controller_rejects_invalid_max_time_ms(self):
        with self.assertRaises(ValueError):
            make_env(max_time_ms=30001)
        with self.assertRaises(ValueError):
            make_env(max_time_ms=0)

    def test_formatter_failure_mapping_never_claims_success(self):
        fmt = GroundedResponseFormatter()
        for code, expected_status in [
            ("permission_denied", "rejected"),
            ("action_timeout", "cancelled"),
            ("adapter_error", "failed"),
        ]:
            out = fmt.format_failure({"status": "failed" if code == "adapter_error" else "denied", "error": {"code": code}})
            self.assertEqual(out["status"], expected_status)
            self.assertNotIn("erfolgreich", out["text"])
            self.assertIn("abgelehnt" if expected_status == "rejected" else ("abgebrochen" if expected_status == "cancelled" else "fehlgeschlagen"), out["text"])


if __name__ == "__main__":
    unittest.main()
