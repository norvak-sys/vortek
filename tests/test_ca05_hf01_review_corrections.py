"""CA05-HF01: gezielte Offline-Regressionstests fuer R01-R04.

Keine Live-Aufrufe (kein Ollama, kein Gateway, kein Mikrofon, kein TTS).
Alle Tests laufen in isolierter Testumgebung mit Test-Registry/Testquelle.
"""

from __future__ import annotations

if __name__ == "__main__":
    import _isolate  # noqa: F401,E402 - direkter Aufruf: Profilisolation
import copy
import json
import sys
import threading
import time
import unittest
from dataclasses import replace
from datetime import datetime, timedelta, timezone
from pathlib import Path
from types import SimpleNamespace

REPO_ROOT = Path(__file__).resolve().parent.parent
if str(REPO_ROOT) not in sys.path:
    sys.path.insert(0, str(REPO_ROOT))
SCRIPTS_DIR = REPO_ROOT / "scripts"
if str(SCRIPTS_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPTS_DIR))

from evolution_platform.vortek.activity import ActivitySink
from evolution_platform.vortek.audit import AuditLog, MemoryAuditBackend
from evolution_platform.vortek.brain_provider import parse_brain_response
from evolution_platform.vortek.core_telemetry import CORE_TELEMETRY_SNAPSHOT_SCHEMA, TEST_SOURCE
from evolution_platform.vortek.engine import ActionEngine
from evolution_platform.vortek.policy import PolicyEngine
from evolution_platform.vortek.presence import PresenceRuntime
from evolution_platform.vortek.principals import TrustedPrincipalService
from evolution_platform.vortek.registry import RegistryConfig, build_default_registry
from evolution_platform.vortek.runtime import InferenceGate, LiveConversationRuntime
import ca05_live_smoke as smoke

NOW = datetime(2026, 12, 20, 10, 15, 0, tzinfo=timezone.utc)
SESSION_ID = "ses_9f8e7d6c5b4a3210"
DEVICE_ID = "local-desktop"
GIB = 1073741824


def iso(dt: datetime) -> str:
    return dt.strftime("%Y-%m-%dT%H:%M:%S.%f")[:-3] + "Z"


def clock_now() -> datetime:
    return NOW


def make_core_snapshot(captured: datetime = NOW) -> dict:
    base = [
        ("cpu.load", 23.5, "percent"),
        ("gpu.load", 41.0, "percent"),
        ("gpu.temp", 55.0, "celsius"),
        ("gpu.memory", 12.0, "percent"),
        ("vram.used", 3 * GIB, "bytes"),
        ("vram.total", 12 * GIB, "bytes"),
        ("ram.used", 10 * GIB, "bytes"),
        ("ram.total", 32 * GIB, "bytes"),
        ("gpu.power", 80.0, "watt"),
        ("gpu.limit", 200.0, "watt"),
    ]
    return {
        "schema": CORE_TELEMETRY_SNAPSHOT_SCHEMA,
        "source": TEST_SOURCE,
        "authorized": True,
        "live": True,
        "captured_at_utc": iso(captured),
        "stale_after_ms": 5000,
        "readings": [
            {
                "id": metric,
                "value": value,
                "unit": unit,
                "state": "Available",
                "age_ms": 50,
                "source": "ca05-hf01-test-adapter",
                "captured_at_utc": iso(captured),
            }
            for metric, value, unit in base
        ],
    }


def make_state_snapshot(captured: datetime = NOW) -> dict:
    return {
        "present": True,
        "captured_at_utc": iso(captured),
        "source_updated_at_utc": iso(captured),
        "state_version": 7,
        "operating_state": {
            "power_profile": "active",
            "connectivity_mode": "hybrid",
            "conversation_state": "idle",
            "device_state": {"gaming_detected": False},
            "overlays": {"diagnostic": False, "maintenance": False, "learning": False},
        },
        "core_telemetry": make_core_snapshot(captured),
    }


class StubBrain:
    provider_id = "stub-local-brain"
    model = "ferrum-qwen:4b"

    def __init__(self, result=None, *, delay: float = 0.0, error: Exception | None = None):
        self.result = copy.deepcopy(result)
        self.delay = delay
        self.error = error
        self.calls = 0
        self.seen_contexts: list[dict] = []
        self.started = threading.Event()

    def propose(self, utterance, capabilities, observations):
        return self.propose_context(utterance, capabilities, observations, {})

    def propose_context(self, utterance, capabilities, observations, context):
        self.calls += 1
        self.started.set()
        self.seen_contexts.append(copy.deepcopy(context))
        if self.delay:
            time.sleep(self.delay)
        if self.error is not None:
            raise self.error
        if self.result is None:
            return None
        full_markers = {"schema", "document_type", "proposal_id", "action_id", "action_version", "parameters"}
        if isinstance(self.result, dict) and not (full_markers & set(self.result)):
            return parse_brain_response(json.dumps(self.result), capabilities, utterance=utterance)
        return copy.deepcopy(self.result)


def compact(intent: str) -> dict:
    return {"intent": intent, "reason_code": "llm_intent_match"}


def build_env(
    *,
    clock=None,
    provider=None,
    chat_handler=None,
    presence=None,
    gate=None,
    turn_budget_ms: int = 3000,
    brain_timeout_ms: int = 500,
    ttl_seconds: int = 300,
    issue_principal: bool = True,
):
    clock = clock or clock_now
    auth = TrustedPrincipalService(clock=clock)
    reg = build_default_registry(
        integrity_mode="development_unsigned",
        config=RegistryConfig(source_state="available", allow_test_telemetry_source=True),
        clock=clock,
    )
    activity = ActivitySink(clock=clock)
    audit = AuditLog(MemoryAuditBackend(max_records=500), clock=clock)
    engine = ActionEngine(
        registry=reg,
        policy=PolicyEngine(),
        snapshot_provider=lambda: make_state_snapshot(clock()),
        activity_sink=activity,
        auth_service=auth,
        audit_log=audit,
        clock=clock,
    )
    presence = presence or PresenceRuntime(clock=clock)
    provider = provider or StubBrain(result=None)
    runtime = LiveConversationRuntime(
        engine=engine,
        registry=reg,
        provider=provider,
        chat_handler=chat_handler,
        activity_sink=activity,
        presence=presence,
        clock=clock,
        turn_budget_ms=turn_budget_ms,
        brain_timeout_ms=brain_timeout_ms,
        auth_service=auth,
        inference_gate=gate,
    )
    secret = None
    ctx = None
    if issue_principal:
        secret, ctx = auth.issue_credential(
            actor="owner",
            role="owner",
            session_id=SESSION_ID,
            device_id=DEVICE_ID,
            ttl_seconds=ttl_seconds,
        )
    return SimpleNamespace(
        runtime=runtime,
        engine=engine,
        auth=auth,
        registry=reg,
        activity=activity,
        audit=audit,
        presence=presence,
        provider=provider,
        secret=secret,
        ctx=ctx,
        clock=clock,
    )


class TestR01TrustedPrincipalBoundary(unittest.TestCase):
    def test_forged_and_invalid_principals_rejected_before_brain_chat_and_activity(self):
        chat_calls = {"n": 0}

        def chat_handler(utterance, context):
            chat_calls["n"] += 1
            return 200, {"ok": True, "reply": "darf nicht passieren"}

        provider = StubBrain(result=compact("cpu_load"))
        env = build_env(provider=provider, chat_handler=chat_handler)
        forged_credential = replace(env.ctx, credential_id="crd_deadbeefdeadbeef")
        forged_actor = replace(env.ctx, actor="mallory")
        forged_session = replace(env.ctx, session_id="ses_0000000000000000")
        for label, principal in [
            ("none", None),
            ("forged_credential", forged_credential),
            ("forged_actor", forged_actor),
            ("forged_session", forged_session),
        ]:
            with self.subTest(label=label):
                result = env.runtime.run_turn(principal, "Wie warm ist das Ding?")
                self.assertEqual(result["status"], "rejected")
                self.assertFalse(result["executed"])
                self.assertTrue(result.get("error_code"))
                self.assertEqual(provider.calls, 0)
                self.assertEqual(chat_calls["n"], 0)
                self.assertEqual(env.activity.events(), [])

    def test_expired_and_revoked_principals_rejected_before_model(self):
        mutable = {"now": NOW}
        provider = StubBrain(result=compact("cpu_load"))
        env = build_env(clock=lambda: mutable["now"], provider=provider, ttl_seconds=1)
        mutable["now"] = NOW + timedelta(seconds=2)
        expired = env.runtime.run_turn(env.ctx, "Wie warm ist das Ding?")
        self.assertEqual(expired["status"], "rejected")
        self.assertEqual(expired["error_code"], "credential_expired")
        self.assertEqual(provider.calls, 0)
        self.assertEqual(env.activity.events(), [])

        env2 = build_env(provider=provider)
        self.assertTrue(env2.auth.revoke_credential(env2.ctx.credential_id))
        revoked = env2.runtime.run_turn(env2.ctx, "Wie warm ist das Ding?")
        self.assertEqual(revoked["status"], "rejected")
        self.assertEqual(revoked["error_code"], "credential_revoked")
        self.assertEqual(provider.calls, 0)
        self.assertEqual(env2.activity.events(), [])

    def test_missing_auth_service_fails_closed(self):
        env = build_env(provider=StubBrain(result=compact("cpu_load")), issue_principal=False)
        _secret, ctx = env.auth.issue_credential(
            actor="owner", role="owner", session_id=SESSION_ID, device_id=DEVICE_ID, ttl_seconds=300
        )
        env.runtime._auth_service = None
        result = env.runtime.run_turn(ctx, "Wie warm ist das Ding?")
        self.assertEqual(result["status"], "rejected")
        self.assertEqual(result["error_code"], "identity_invalid")
        self.assertEqual(env.activity.events(), [])

    def test_session_context_is_bound_to_verified_identity(self):
        provider = StubBrain(result=compact("cpu_load"))
        env = build_env(provider=provider)
        first = env.runtime.run_turn(
            env.ctx, "Wie warm ist meine Grafikkarte?", session_key="shared-session-key"
        )
        self.assertEqual(first["intent"], "gpu_temperature")
        self.assertEqual(first["route"], "cognitive_fast_path")
        _secret2, ctx2 = env.auth.issue_credential(
            actor="other-user", role="owner", session_id=SESSION_ID, device_id=DEVICE_ID, ttl_seconds=300
        )
        second = env.runtime.run_turn(
            ctx2, "Und wie stark ist sie ausgelastet?", session_key="shared-session-key"
        )
        self.assertEqual(second["route"], "local_brain")
        self.assertEqual(provider.calls, 1)
        self.assertIsNone(provider.seen_contexts[-1]["last_subject"])
        self.assertIsNone(provider.seen_contexts[-1]["last_intent"])
        third = env.runtime.run_turn(
            env.ctx, "Und wie stark ist sie ausgelastet?", session_key="shared-session-key"
        )
        self.assertEqual(third["route"], "cognitive_fast_path")
        self.assertEqual(third["intent"], "gpu_load")


class TestR02BoundedInferenceLifecycle(unittest.TestCase):
    def test_inference_gate_defaults_to_one_and_validates_bounds(self):
        gate = InferenceGate()
        self.assertEqual(gate.max_workers, 1)
        self.assertEqual(gate.active_workers, 0)
        for bad in (0, 5, -1, True, "1"):
            with self.assertRaises(ValueError):
                InferenceGate(max_workers=bad)
        env = build_env()
        self.assertEqual(env.runtime.inference_gate.max_workers, 1)
        self.assertTrue(gate.try_acquire())
        self.assertFalse(gate.try_acquire())
        self.assertTrue(gate.is_busy())
        self.assertEqual(gate.active_workers, 1)
        gate.release()
        self.assertEqual(gate.active_workers, 0)

    def test_second_inference_is_rejected_quickly_while_first_worker_is_active(self):
        provider = StubBrain(result=compact("cpu_load"), delay=0.3)
        env = build_env(provider=provider, brain_timeout_ms=2000, turn_budget_ms=2000)
        box = {}

        def run_first():
            box["first"] = env.runtime.run_turn(env.ctx, "Wie warm ist das Ding?")

        thread = threading.Thread(target=run_first, daemon=True)
        thread.start()
        self.assertTrue(provider.started.wait(timeout=0.5))
        time.sleep(0.03)
        t0 = time.monotonic()
        second = env.runtime.run_turn(env.ctx, "Wie warm ist das Ding?")
        elapsed = time.monotonic() - t0
        self.assertLess(elapsed, 0.2)
        self.assertEqual(second["status"], "failed")
        self.assertEqual(second["error_code"], "inference_busy")
        self.assertFalse(second["executed"])
        self.assertIn("beschäftigt", second["text"])
        self.assertEqual(provider.calls, 1)
        self.assertEqual(env.runtime.inference_gate.active_workers, 1)
        thread.join(timeout=1.0)
        self.assertFalse(thread.is_alive())
        self.assertEqual(box["first"]["status"], "completed")
        self.assertEqual(env.runtime.inference_gate.active_workers, 0)

    def test_slot_is_released_only_when_worker_actually_ends(self):
        provider = StubBrain(result=compact("cpu_load"), delay=0.25)
        gate = InferenceGate(max_workers=1)
        env = build_env(provider=provider, gate=gate, brain_timeout_ms=60, turn_budget_ms=1000)
        first = env.runtime.run_turn(env.ctx, "Wie warm ist das Ding?")
        self.assertEqual(first["status"], "cancelled")
        self.assertEqual(first["error_code"], "brain_timeout")
        # Worker laeuft nach Timeout weiter: Slot bleibt belegt.
        self.assertEqual(gate.active_workers, 1)
        second = env.runtime.run_turn(env.ctx, "Wie warm ist das Ding?")
        self.assertEqual(second["status"], "failed")
        self.assertEqual(second["error_code"], "inference_busy")
        self.assertEqual(provider.calls, 1)
        deadline = time.monotonic() + 1.0
        while gate.active_workers and time.monotonic() < deadline:
            time.sleep(0.01)
        self.assertEqual(gate.active_workers, 0)
        third = env.runtime.run_turn(env.ctx, "Wie warm ist das Ding?")
        # Neuer Worker wird zugelassen (danach wieder Timeout wegen delay), kein Busy mehr.
        self.assertNotEqual(third.get("error_code"), "inference_busy")
        self.assertEqual(provider.calls, 2)
        deadline = time.monotonic() + 1.0
        while gate.active_workers and time.monotonic() < deadline:
            time.sleep(0.01)
        self.assertEqual(gate.active_workers, 0)

    def test_gate_is_shared_between_local_brain_and_conversation_brain(self):
        chat_started = threading.Event()

        def slow_chat(utterance, context):
            chat_started.set()
            time.sleep(0.25)
            return 200, {"ok": True, "reply": "zu spaet"}

        gate = InferenceGate(max_workers=1)
        env = build_env(chat_handler=slow_chat, provider=StubBrain(result=compact("cpu_load")), gate=gate)
        box = {}

        def run_chat():
            box["chat"] = env.runtime.run_turn(env.ctx, "Erzähl mir einen Witz")

        thread = threading.Thread(target=run_chat, daemon=True)
        thread.start()
        self.assertTrue(chat_started.wait(timeout=0.5))
        t0 = time.monotonic()
        brain_busy = env.runtime.run_turn(env.ctx, "Wie warm ist das Ding?")
        self.assertLess(time.monotonic() - t0, 0.2)
        self.assertEqual(brain_busy["status"], "failed")
        self.assertEqual(brain_busy["error_code"], "inference_busy")
        self.assertEqual(brain_busy["route"], "local_brain")
        self.assertEqual(env.provider.calls, 0)
        thread.join(timeout=1.0)
        self.assertEqual(box["chat"]["status"], "completed")

        # Umgekehrt: blockierter Brain-Worker blockiert die normale Konversation.
        brain_provider = StubBrain(result=compact("cpu_load"), delay=0.25)
        chat_calls = {"n": 0}

        def fast_chat(utterance, context):
            chat_calls["n"] += 1
            return 200, {"ok": True, "reply": "ok"}

        env2 = build_env(
            chat_handler=fast_chat,
            provider=brain_provider,
            gate=InferenceGate(max_workers=1),
            brain_timeout_ms=2000,
        )
        thread2 = threading.Thread(
            target=lambda: env2.runtime.run_turn(env2.ctx, "Wie warm ist das Ding?"),
            daemon=True,
        )
        thread2.start()
        self.assertTrue(brain_provider.started.wait(timeout=0.5))
        time.sleep(0.03)
        t0 = time.monotonic()
        chat_busy = env2.runtime.run_turn(env2.ctx, "Erzähl mir einen Witz")
        self.assertLess(time.monotonic() - t0, 0.2)
        self.assertEqual(chat_busy["status"], "failed")
        self.assertEqual(chat_busy["error_code"], "inference_busy")
        self.assertEqual(chat_busy["route"], "conversation_brain")
        self.assertEqual(chat_calls["n"], 0)
        thread2.join(timeout=1.0)

    def test_no_automatic_retry_on_error_or_busy(self):
        env = build_env(provider=StubBrain(error=RuntimeError("down")))
        result = env.runtime.run_turn(env.ctx, "Wie warm ist das Ding?")
        self.assertEqual(result["status"], "failed")
        self.assertEqual(env.provider.calls, 1)
        self.assertEqual(env.runtime.inference_gate.active_workers, 0)


class TestR03TruthfulPresence(unittest.TestCase):
    def test_voice_output_alone_never_emits_speaking(self):
        def chat_handler(utterance, context):
            return 200, {"ok": True, "reply": "Hallo.", "spoken_reply": "Hallo gesprochen."}

        env = build_env(provider=StubBrain(result=compact("cpu_load")), chat_handler=chat_handler)
        action_result = env.runtime.run_turn(env.ctx, "Wie hoch ist die CPU-Auslastung?", voice_output=True)
        states = [ev["state"] for ev in action_result["presence_events"]]
        self.assertNotIn("speaking", states)
        self.assertEqual(states[-1], "completed")
        chat_result = env.runtime.run_turn(env.ctx, "Erzähl mir einen Witz", voice_output=True)
        chat_states = [ev["state"] for ev in chat_result["presence_events"]]
        self.assertNotIn("speaking", chat_states)
        self.assertEqual(chat_states[-1], "completed")

    def test_actual_audio_boundary_start_end_cancel(self):
        presence = PresenceRuntime(clock=clock_now)
        presence.begin_turn("turn_audio_1")
        presence.mark_thinking("turn_audio_1")
        started = presence.audio_started("turn_audio_1", activity_id="act_0123456789abcdef")
        self.assertIsNotNone(started)
        self.assertEqual(started["state"], "speaking")
        self.assertEqual(started["source_event_type"], "voice.audio.started")
        ended = presence.audio_ended("turn_audio_1", activity_id="act_0123456789abcdef")
        self.assertIsNotNone(ended)
        self.assertEqual(ended["state"], "completed")
        self.assertEqual(ended["source_event_type"], "voice.audio.ended")

        presence.begin_turn("turn_audio_2")
        presence.mark_thinking("turn_audio_2")
        self.assertIsNotNone(presence.audio_started("turn_audio_2"))
        cancelled = presence.audio_cancelled("turn_audio_2", activity_id="act_aaaaaaaaaaaaaaaa")
        self.assertIsNotNone(cancelled)
        self.assertEqual(cancelled["state"], "cancelled")
        self.assertEqual(cancelled["source_event_type"], "voice.audio.cancelled")
        self.assertIsNone(presence.audio_ended("turn_audio_2"))
        self.assertEqual(presence.snapshot()["state"], "cancelled")

    def test_audio_events_without_speaking_and_late_events_are_ignored(self):
        presence = PresenceRuntime(clock=clock_now)
        presence.begin_turn("turn_old")
        presence.mark_thinking("turn_old")
        # Audio-Ende/Abbruch ohne tatsaechlichen Audio-Start ist ungueltig.
        self.assertIsNone(presence.audio_ended("turn_old"))
        self.assertIsNone(presence.audio_cancelled("turn_old"))
        self.assertEqual(presence.snapshot()["state"], "thinking")
        # Auch finish_turn(voice_output=True) ist ohne Audio-Event kein speaking.
        presence.finish_turn("turn_old", status="completed", voice_output=True)
        self.assertNotIn("speaking", [ev["state"] for ev in presence.events()])
        self.assertEqual(presence.snapshot()["state"], "completed")
        # Bereits abgeschlossener Turn darf nicht durch spaete Audio-Events
        # oder einen spaeten Abschluss ueberschrieben werden.
        self.assertIsNone(presence.audio_started("turn_old"))
        self.assertIsNone(
            presence.observe_event({"event_type": "voice.audio.started"}, turn_id="turn_old")
        )
        self.assertEqual(presence.finish_turn("turn_old", status="completed"), [])
        self.assertEqual(presence.snapshot()["state"], "completed")

        # Neuer Turn: alte Ereignisse duerfen den neueren/abgeschlossenen Turn nicht ueberschreiben.
        presence.begin_turn("turn_new")
        presence.finish_turn("turn_new", status="completed")
        self.assertIsNone(presence.audio_started("turn_old"))
        self.assertIsNone(presence.audio_ended("turn_old"))
        self.assertIsNone(presence.audio_cancelled("turn_old"))
        self.assertEqual(presence.finish_turn("turn_old", status="cancelled"), [])
        self.assertIsNone(
            presence.observe_event({"event_type": "cognitive.thinking"}, turn_id="turn_old")
        )
        snap = presence.snapshot()
        self.assertEqual(snap["state"], "completed")
        self.assertEqual(snap["turn_id"], "turn_new")
        self.assertEqual(sum(1 for ev in presence.events() if ev["state"] == "completed"), 2)

    def test_observe_event_maps_actual_audio_events_and_ignores_old_voice_events(self):
        presence = PresenceRuntime(clock=clock_now)
        presence.begin_turn("turn_obs")
        self.assertIsNone(
            presence.observe_event({"event_type": "voice.speaking"}, turn_id="turn_obs")
        )
        self.assertEqual(presence.snapshot()["state"], "listening")
        started = presence.observe_event(
            {"event_type": "voice.audio.started", "activity_id": "act_0123456789abcdef"},
            turn_id="turn_obs",
        )
        self.assertEqual(started["state"], "speaking")
        ended = presence.observe_event(
            {"event_type": "voice.audio.ended", "activity_id": "act_0123456789abcdef"},
            turn_id="turn_obs",
        )
        self.assertEqual(ended["state"], "completed")


class TestR04SmokeHarness(unittest.TestCase):
    def test_script_is_prepared_with_truthful_checks_and_hard_limit(self):
        source = (SCRIPTS_DIR / "ca05_live_smoke.py").read_text(encoding="utf-8")
        for needle in [
            "ferrum-qwen:4b",
            "SYNTHETISCHE TEST-TELEMETRIE",
            "keine echten Sensoren",
            "MAX_SECONDS_HARD = 300",
            "threading.Timer",
            "os._exit(EXIT_TIMEOUT)",
            "normal_conversation",
            "cancellation_before_turn",
            "requires_brain_call",
            "def verify_result",
            "def check_prerequisites",
        ]:
            self.assertIn(needle, source)
        self.assertEqual(smoke.validate_limits(300), 300)
        for bad in (0, 301, -1, True, "300", None):
            self.assertIsNone(smoke.validate_limits(bad))
        snap = smoke._test_snapshot()
        self.assertEqual(snap["core_telemetry"]["source"], TEST_SOURCE)
        self.assertTrue(
            all("synthetic" in r["source"] for r in snap["core_telemetry"]["readings"])
        )
        self.assertIn("SYNTHETISCHE", smoke.SYNTHETIC_TELEMETRY_LABEL)

    def test_main_rejects_missing_approval_and_invalid_limit_without_live_call(self):
        self.assertEqual(smoke.main([]), smoke.EXIT_USAGE)
        self.assertEqual(smoke.main(["--confirm-live", "--max-seconds", "301"]), smoke.EXIT_USAGE)
        self.assertEqual(smoke.main(["--confirm-live", "--max-seconds", "0"]), smoke.EXIT_USAGE)

    def test_prerequisite_check_requires_token_and_model_without_download(self):
        class Client:
            def __init__(self, ok=True, models=None):
                self.ok = ok
                self.models = models or []
                self.calls = 0

            def list_installed(self):
                self.calls += 1
                return self.ok, self.models, None if self.ok else "ollama_unreachable"

        ok, reason = smoke.check_prerequisites(Client(), smoke.MODEL_NAME, gateway_token="")
        self.assertFalse(ok)
        self.assertIn("FERRUM_GATEWAY_TOKEN", reason)
        ok, reason = smoke.check_prerequisites(
            Client(ok=False), smoke.MODEL_NAME, gateway_token="local-token"
        )
        self.assertFalse(ok)
        self.assertIn("Ollama nicht erreichbar", reason)
        client = Client(models=[{"name": "other:1b"}])
        ok, reason = smoke.check_prerequisites(client, smoke.MODEL_NAME, gateway_token="local-token")
        self.assertFalse(ok)
        self.assertIn("nicht vorhanden", reason)
        self.assertEqual(client.calls, 1)
        ok, _reason = smoke.check_prerequisites(
            Client(models=[{"name": "ferrum-qwen:4b"}]), smoke.MODEL_NAME, gateway_token="local-token"
        )
        self.assertTrue(ok)

    def test_verify_result_checks_routes_text_presence_and_real_brain_call(self):
        brain = SimpleNamespace(
            calls=0,
            last_request_options={"think": False, "temperature": 0, "num_predict": 128, "num_ctx": 4096},
        )
        case = next(c for c in smoke.smoke_cases() if c["name"] == "local_brain_gpu_temperature")
        good = {
            "status": "completed",
            "route": "local_brain",
            "intent": "gpu_temperature",
            "executed": True,
            "grounded": True,
            "text": "Die Bildschirmkarte ist 55,0 °C warm.",
            "spoken_text": "Die Bildschirmkarte ist 55,0 °C warm.",
            "brain": {"used": True, "model": "ferrum-qwen:4b"},
            "presence_events": [
                {"state": "listening"},
                {"state": "thinking"},
                {"state": "completed"},
            ],
        }
        brain.calls = 1
        errors = smoke.verify_result(case, good, brain=brain, brain_calls_before=0)
        self.assertEqual(errors, [])
        bad = copy.deepcopy(good)
        bad["status"] = "failed"
        bad["text"] = "keine Temperatur"
        bad["presence_events"].append({"state": "speaking"})
        brain.calls = 0
        errors = smoke.verify_result(case, bad, brain=brain, brain_calls_before=0)
        self.assertGreaterEqual(len(errors), 4)
        self.assertTrue(any("speaking" in e for e in errors))
        self.assertTrue(any("Brain-Aufruf" in e for e in errors))

        cancel_case = next(c for c in smoke.smoke_cases() if c["name"] == "cancellation_before_turn")
        cancelled = {
            "status": "cancelled",
            "route": "action_engine",
            "error_code": "user_cancel",
            "executed": False,
            "text": "Die Anfrage wurde abgebrochen. Es wurde keine Aktion ausgeführt.",
            "presence_events": [
                {"state": "listening"},
                {"state": "cancelled"},
            ],
            "activity_events": [],
        }
        self.assertEqual(smoke.verify_result(cancel_case, cancelled), [])
        cancelled["executed"] = True
        self.assertTrue(smoke.verify_result(cancel_case, cancelled))

    def test_run_smoke_enforces_timeout_unexpected_and_cancel_exit_codes(self):
        state = {"t": 0.0, "calls": []}

        class FakeRuntime:
            def __init__(self, result, advance=0.0):
                self.result = result
                self.advance = advance

            def run_turn(self, principal, utterance, **kwargs):
                state["calls"].append(utterance)
                state["t"] += self.advance
                return copy.deepcopy(self.result)

        clock = lambda: state["t"]
        case_ok = {
            "name": "ok",
            "query": "Wie hoch ist die CPU-Auslastung?",
            "expect": {
                "status": "completed",
                "route": "cognitive_fast_path",
                "presence_last": "completed",
                "presence_no_speaking": True,
            },
        }
        good = {
            "status": "completed",
            "route": "cognitive_fast_path",
            "executed": True,
            "text": "ok",
            "spoken_text": "ok",
            "presence_events": [{"state": "listening"}, {"state": "completed"}],
        }
        code, summary = smoke.run_smoke(
            FakeRuntime(good, advance=0.1), None, [case_ok], max_seconds=300, clock=clock, emit=lambda _m: None
        )
        self.assertEqual(code, smoke.EXIT_OK)
        self.assertEqual(summary[0]["status"], "passed")

        state["t"] = 0.0
        state["calls"].clear()
        code, summary = smoke.run_smoke(
            FakeRuntime(good, advance=301.0),
            None,
            [case_ok, {**case_ok, "name": "second", "query": "zweite"}],
            max_seconds=300,
            clock=clock,
            emit=lambda _m: None,
        )
        self.assertEqual(code, smoke.EXIT_TIMEOUT)
        self.assertEqual(len(state["calls"]), 1)

        state["t"] = 0.0
        bad = copy.deepcopy(good)
        bad["status"] = "failed"
        code, summary = smoke.run_smoke(
            FakeRuntime(bad), None, [case_ok], max_seconds=300, clock=clock, emit=lambda _m: None
        )
        self.assertEqual(code, smoke.EXIT_UNEXPECTED)
        self.assertTrue(summary[0]["errors"])

        cancel_case = {
            "name": "cancel",
            "query": "Wie hoch ist die CPU-Auslastung?",
            "cancel_before": True,
            "expect": {
                "status": "cancelled",
                "route": "action_engine",
                "error_code": "user_cancel",
                "executed": False,
                "presence_last": "cancelled",
                "presence_no_speaking": True,
            },
        }
        code, _summary = smoke.run_smoke(
            FakeRuntime(good), None, [cancel_case], max_seconds=300, clock=clock, emit=lambda _m: None
        )
        self.assertEqual(code, smoke.EXIT_CANCEL)

    def test_run_smoke_requires_actual_brain_call_for_local_brain_case(self):
        brain = SimpleNamespace(
            calls=0,
            last_request_options={"think": False, "temperature": 0, "num_predict": 128, "num_ctx": 4096},
        )
        state = {"calls": []}

        class FakeRuntime:
            def run_turn(self, principal, utterance, **kwargs):
                state["calls"].append(utterance)
                brain.calls += 1
                return {
                    "status": "completed",
                    "route": "local_brain",
                    "intent": "gpu_temperature",
                    "executed": True,
                    "grounded": True,
                    "text": "55,0 °C",
                    "spoken_text": "55,0 °C",
                    "brain": {"used": True, "model": "ferrum-qwen:4b"},
                    "presence_events": [{"state": "listening"}, {"state": "completed"}],
                }

        case = next(c for c in smoke.smoke_cases() if c["name"] == "local_brain_gpu_temperature")
        code, summary = smoke.run_smoke(
            FakeRuntime(), None, [case], max_seconds=300, brain=brain, clock=lambda: 0.0, emit=lambda _m: None
        )
        self.assertEqual(code, smoke.EXIT_OK)
        self.assertEqual(brain.calls, 1)
        self.assertEqual(summary[0]["status"], "passed")


if __name__ == "__main__":
    unittest.main(verbosity=2)
