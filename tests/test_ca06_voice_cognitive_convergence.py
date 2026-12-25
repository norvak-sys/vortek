"""CA06: Offline-Regressionstests fuer Voice & Cognitive Convergence.

Alle Tests sind SYNTHETISCH: Fake-Clock/-Monotonic, Fake-Brain, Fake-Ollama-
Client, synthetische Voice-Events. Kein Ollama, kein Gateway, kein Mikrofon,
kein TTS, keine GPU. Die Nummern T01..T17 entsprechen dem Testplan in
Research/CA06/CA06_INTEGRATION_DESIGN.md (Abschnitt 4).
"""

from __future__ import annotations

if __name__ == "__main__":
    import _isolate  # noqa: F401,E402 - direkter Aufruf: Profilisolation
import json
import sys
import threading
import time
import unittest
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parent.parent
if str(REPO_ROOT) not in sys.path:
    sys.path.insert(0, str(REPO_ROOT))
if str(REPO_ROOT / "scripts") not in sys.path:
    sys.path.insert(0, str(REPO_ROOT / "scripts"))

from evolution_platform.vortek.brain_provider import (  # noqa: E402
    BrainTimeoutError,
    OllamaLocalBrain,
)
from evolution_platform.vortek.cognitive import discover_capabilities  # noqa: E402
from evolution_platform.vortek.inference_policy import (  # noqa: E402
    InferencePolicy,
    action_proposal_policy,
    conversation_policy,
)
from evolution_platform.vortek.presence import PresenceRuntime  # noqa: E402
from evolution_platform.vortek.runtime import ConversationBridge  # noqa: E402
from evolution_platform.vortek.voice_adapter import (  # noqa: E402
    VoiceEventAdapter,
    VoiceTurnCoordinator,
)

from tests.test_ca05_hf01_review_corrections import (  # noqa: E402
    StubBrain,
    build_env,
    clock_now,
    compact,
)

CPU_Q = "Wie hoch ist die CPU-Auslastung?"
JOKE_Q = "Erzähl mir einen Witz"


def chat_ok(utterance, context):
    return 200, {"ok": True, "reply": "Ein Witz.", "spoken_reply": "Ein Witz gesprochen."}


def voice_env(**kw):
    kw.setdefault("chat_handler", chat_ok)
    env = build_env(**kw)
    env.adapter = VoiceEventAdapter(env.presence)
    env.bridge = ConversationBridge(env.runtime)
    env.coordinator = VoiceTurnCoordinator(env.bridge, env.adapter)
    return env


def vev(etype, turn_id, **data):
    return {"proto": "ferrum.voice.v1", "type": etype, "seq": 1, "ts_ms": 0, "data": dict(turnId=turn_id, **data)}


def states(result):
    return [e["state"] for e in result["presence_events"]]


class FakeClock:
    def __init__(self):
        self.t = 1000.0

    def __call__(self):
        return self.t


class FakeOllama:
    """Fake fuer den lokalen Client: zeichnet Aufrufe auf, kein Netzwerk."""

    def __init__(self, *, loaded=None, response=None, raise_timeout=False):
        self.loaded = loaded
        self.response = response if response is not None else json.dumps(compact("cpu_load"))
        self.raise_timeout = raise_timeout
        self.generate_calls: list[dict] = []
        self.last_request_options = None

    def list_loaded(self):
        if self.loaded is None:
            return False, [], "unavailable"
        return True, [{"name": n} for n in self.loaded], None

    def generate_text(self, model, prompt, *, timeout=6.0, keep_alive="30s", num_ctx=None, think=None):
        self.generate_calls.append({"timeout": timeout, "think": think, "num_ctx": num_ctx})
        self.last_request_options = {"think": think, "temperature": 0, "num_predict": 128, "num_ctx": num_ctx}
        if self.raise_timeout:
            raise TimeoutError("timed out")
        return True, self.response, None


class TestCA06Lifecycle(unittest.TestCase):
    def test_t01_text_ready_is_not_terminal_and_not_speaking(self):
        env = voice_env(provider=StubBrain(result=compact("cpu_load")))
        for utterance in (CPU_Q, JOKE_Q):
            out = env.bridge.handle_turn(env.ctx, utterance, voice_output=True, await_audio=True)
            self.assertEqual(out["status"], "completed")
            self.assertEqual(out["phase"], "awaiting_audio")
            self.assertEqual(out["presence_events"][-1]["state"], "awaiting_audio")
            self.assertNotIn("speaking", [e["state"] for e in out["presence_events"]])
            snap = env.presence.snapshot()
            self.assertTrue(snap["active_turn"])
            self.assertEqual(snap["effective_state"], "awaiting_audio")
            env.presence.audio_cancelled(out["turn_id"])  # naechster Turn sauber

    def test_t02_audio_started_then_ended_gives_single_terminal(self):
        env = voice_env()
        out = env.coordinator.handle_voice_turn(env.ctx, "v1", JOKE_Q)
        self.assertEqual(out["phase"], "awaiting_audio")
        self.assertEqual(env.adapter.mapped_turns(), 1)
        ev = env.adapter.handle_event(vev("voice.playback", "v1", phase="started"))
        self.assertEqual(ev["state"], "speaking")
        self.assertEqual(ev["source_event_type"], "voice.audio.started")
        ev = env.adapter.handle_event(vev("voice.playback", "v1", phase="ended"))
        self.assertEqual(ev["state"], "completed")
        terminal = [e for e in env.presence.events() if e["turn_id"] == out["turn_id"] and e["state"] == "completed"]
        self.assertEqual(len(terminal), 1)
        self.assertEqual(env.adapter.mapped_turns(), 0)

    def test_t03_without_voice_output_or_await_flag_behaviour_is_unchanged(self):
        env = voice_env()
        text_only = env.runtime.run_turn(env.ctx, JOKE_Q, voice_output=False, await_audio=True)
        self.assertEqual(text_only["phase"], "final")
        self.assertEqual(states(text_only)[-1], "completed")
        self.assertNotIn("speaking", states(text_only))
        legacy = env.runtime.run_turn(env.ctx, JOKE_Q, voice_output=True)
        self.assertEqual(legacy["phase"], "final")
        self.assertEqual(states(legacy)[-1], "completed")

    def test_t04_audio_watchdog_start_and_playback_limits(self):
        mono = FakeClock()
        presence = PresenceRuntime(clock=clock_now, monotonic=mono, audio_start_timeout_ms=5000, audio_max_playback_ms=120000)
        presence.begin_turn("turn_a")
        presence.mark_text_ready("turn_a")
        mono.t += 4.0
        self.assertIsNone(presence.expire_stalled())
        mono.t += 2.0
        ev = presence.expire_stalled()
        self.assertEqual((ev["state"], ev["error_code"]), ("cancelled", "audio_timeout"))
        self.assertIsNone(presence.audio_started("turn_a"))  # spaeter Start wird verworfen
        presence.begin_turn("turn_b")
        presence.mark_text_ready("turn_b")
        self.assertEqual(presence.audio_started("turn_b")["state"], "speaking")
        mono.t += 121.0
        ev = presence.expire_stalled()
        self.assertEqual((ev["state"], ev["error_code"]), ("cancelled", "audio_timeout"))
        self.assertNotIn("speaking", [e["state"] for e in presence.events() if e["turn_id"] == "turn_a"])

    def test_t05_regression_audio_start_after_text_completion_is_accepted(self):
        env = voice_env()
        out = env.runtime.run_turn(env.ctx, JOKE_Q, voice_output=True, await_audio=True)
        self.assertEqual(env.presence.audio_started(out["turn_id"])["state"], "speaking")
        # Gegenprobe: ein fertig abgeschlossener (CA05-)Turn akzeptiert kein spaetes Audio.
        done = env.runtime.run_turn(env.ctx, JOKE_Q, voice_output=True)
        self.assertIsNone(env.presence.audio_started(done["turn_id"]))


class TestCA06CancelAndLate(unittest.TestCase):
    def test_t06_audio_cancel_in_speaking_then_next_turn_starts(self):
        env = voice_env()
        cancel = threading.Event()
        out = env.coordinator.handle_voice_turn(env.ctx, "v1", JOKE_Q, cancel_event=cancel)
        env.adapter.handle_event(vev("voice.playback", "v1", phase="started"))
        ev = env.adapter.handle_event(vev("voice.barge_in", "v1", phase="detected", latencyMs=120))
        self.assertEqual(ev["state"], "cancelled")
        self.assertTrue(cancel.is_set())
        nxt = env.coordinator.handle_voice_turn(env.ctx, "v2", JOKE_Q)
        self.assertEqual(nxt["phase"], "awaiting_audio")
        self.assertNotEqual(nxt["turn_id"], out["turn_id"])

    def test_t07_late_audio_events_of_old_turn_do_not_touch_new_turn(self):
        env = voice_env()
        a = env.coordinator.handle_voice_turn(env.ctx, "vA", JOKE_Q)
        b = env.coordinator.handle_voice_turn(env.ctx, "vB", JOKE_Q)  # begin_turn supersedet A
        sup = [e for e in env.presence.events() if e["turn_id"] == a["turn_id"] and e["state"] == "cancelled"]
        self.assertEqual(sup[-1]["error_code"], "superseded")
        for phase in ("started", "ended", "cancelled"):
            self.assertIsNone(env.adapter.handle_event(vev("voice.playback", "vA", phase=phase)))
        snap = env.presence.snapshot()
        self.assertEqual((snap["turn_id"], snap["state"]), (b["turn_id"], "awaiting_audio"))

    def test_t08_late_brain_result_discarded_and_gate_busy_without_retry(self):
        provider = StubBrain(result=compact("cpu_load"), delay=0.35)
        env = voice_env(provider=provider, turn_budget_ms=3000, brain_timeout_ms=2000)
        cancel = threading.Event()
        box = {}
        t = threading.Thread(target=lambda: box.update(r=env.runtime.run_turn(env.ctx, "Wie warm ist das Ding?", cancel_event=cancel)), daemon=True)
        t.start()
        self.assertTrue(provider.started.wait(1.0))
        cancel.set()
        t.join(1.0)
        self.assertEqual(box["r"]["status"], "cancelled")
        self.assertEqual(box["r"]["error_code"], "user_cancel")
        self.assertEqual(env.runtime.inference_gate.active_workers, 1)  # Worker laeuft noch
        busy = env.runtime.run_turn(env.ctx, "Wie warm ist das Ding?")
        self.assertEqual(busy["error_code"], "inference_busy")
        self.assertEqual(provider.calls, 1)
        deadline = time.monotonic() + 2.0
        while env.runtime.inference_gate.active_workers and time.monotonic() < deadline:
            time.sleep(0.01)
        self.assertEqual(env.runtime.inference_gate.active_workers, 0)
        self.assertEqual(provider.calls, 1)  # kein Retry

    def test_t09_barge_in_before_text_ready_no_handler_start(self):
        provider = StubBrain(result=compact("cpu_load"), delay=0.3)
        env = voice_env(provider=provider, turn_budget_ms=3000, brain_timeout_ms=2000)
        cancel = threading.Event()
        box = {}
        t = threading.Thread(
            target=lambda: box.update(r=env.coordinator.handle_voice_turn(env.ctx, "v1", "Wie warm ist das Ding?", cancel_event=cancel)),
            daemon=True,
        )
        t.start()
        self.assertTrue(provider.started.wait(1.0))
        env.adapter.handle_event(vev("voice.barge_in", "v1", phase="detected"))  # noch nicht registriert: verworfen
        cancel.set()  # Voice-Seite setzt das eigene Cancel-Event (gleiches Objekt)
        t.join(1.0)
        r = box["r"]
        self.assertEqual(r["status"], "cancelled")
        self.assertFalse(r["executed"])
        self.assertEqual(env.activity.events(), [])
        self.assertEqual(env.adapter.mapped_turns(), 0)  # nur bei awaiting_audio registriert

    def test_t10_unknown_or_expired_correlation_is_dropped(self):
        mono = FakeClock()
        presence = PresenceRuntime(clock=clock_now)
        adapter = VoiceEventAdapter(presence, mapping_ttl_s=10.0, monotonic=mono)
        presence.begin_turn("turn_x")
        presence.mark_text_ready("turn_x")
        before = len(presence.events())
        self.assertIsNone(adapter.handle_event(vev("voice.playback", "nope", phase="started")))
        adapter.register_turn("vx", "turn_x")
        mono.t += 11.0
        self.assertIsNone(adapter.handle_event(vev("voice.playback", "vx", phase="started")))
        self.assertEqual(len(presence.events()), before)
        self.assertEqual(adapter.dropped["unknown_turn"], 2)
        self.assertIsNone(adapter.handle_event({"proto": "other", "type": "voice.playback", "data": {}}))
        self.assertEqual(adapter.dropped["invalid"], 1)


class TestCA06Policy(unittest.TestCase):
    def test_t11_policy_per_task_visible_and_request_options(self):
        client = FakeOllama()
        brain = OllamaLocalBrain(client=client)
        env = voice_env(provider=brain, brain_timeout_ms=500)
        out = env.runtime.run_turn(env.ctx, "Wie warm ist das Ding?")
        self.assertEqual(out["brain"]["policy"]["task"], "action_proposal")
        self.assertIs(out["brain"]["policy"]["think"], False)
        self.assertEqual(out["brain"]["policy"]["num_predict"], 128)
        self.assertEqual(client.last_request_options, {"think": False, "temperature": 0, "num_predict": 128, "num_ctx": 4096})
        chat = env.runtime.run_turn(env.ctx, JOKE_Q)
        self.assertEqual(chat["brain"]["conversation_policy"]["task"], "conversation")
        self.assertEqual(chat["brain"]["conversation_policy"]["inference_ms"], 25000)
        self.assertFalse(action_proposal_policy().progress_enforced)  # Progress nur dokumentiert
        with self.assertRaises(ValueError):
            InferencePolicy(task="x", think=False, num_predict=1, num_ctx=None, cold_start_ms=1000, inference_ms=100)

    def test_t12_cold_warm_unknown_have_separate_limits_and_classes_no_retry(self):
        cases = (
            (dict(loaded=[]), True, 25.0, "cold_start_timeout"),
            (dict(loaded=["ferrum-qwen:4b"]), True, 6.0, "inference_timeout"),
            (dict(loaded=None), True, 6.0, "inference_timeout"),
            (dict(loaded=[]), False, 6.0, "inference_timeout"),  # Probe aus (CA05-Standard)
        )
        for kw, probe, expected_timeout, expected_class in cases:
            client = FakeOllama(raise_timeout=True, **kw)
            brain = OllamaLocalBrain(client=client, probe_cold_start=probe)
            with self.assertRaises(BrainTimeoutError) as cm:
                brain.propose_context("Wie warm ist das Ding?", discover_capabilities(build_env().registry, role="owner"), [], {})
            self.assertEqual(cm.exception.timeout_class, expected_class)
            self.assertEqual(client.generate_calls[0]["timeout"], expected_timeout)
            self.assertEqual(len(client.generate_calls), 1)
            self.assertEqual(brain.last_timeout_class, expected_class)
        env = voice_env(provider=OllamaLocalBrain(client=FakeOllama(loaded=[], raise_timeout=True), probe_cold_start=True))
        out = env.runtime.run_turn(env.ctx, "Wie warm ist das Ding?")
        self.assertEqual(out["error_code"], "brain_timeout")
        self.assertEqual(out["brain"]["timeout_class"], "cold_start_timeout")
        self.assertEqual(out["brain"]["phase"], "cold")

    def test_t13_timeout_does_not_release_slot_before_worker_end(self):
        provider = StubBrain(result=compact("cpu_load"), delay=0.4)
        env = voice_env(provider=provider, turn_budget_ms=3000, brain_timeout_ms=100)
        out = env.runtime.run_turn(env.ctx, "Wie warm ist das Ding?")
        self.assertEqual(out["error_code"], "brain_timeout")
        self.assertEqual(out["brain"]["timeout_class"], "time_limit_deadline")
        self.assertEqual(env.runtime.inference_gate.active_workers, 1)
        deadline = time.monotonic() + 2.0
        while env.runtime.inference_gate.active_workers and time.monotonic() < deadline:
            time.sleep(0.01)
        self.assertEqual(env.runtime.inference_gate.active_workers, 0)
        self.assertEqual(provider.calls, 1)

    def test_t14_thinking_empty_truncated_output_stays_fail_closed(self):
        for raw in ("<think>ich ueberlege</think>", "", '{"intent": "cpu_l'):
            client = FakeOllama(response=raw)
            env = voice_env(provider=OllamaLocalBrain(client=client))
            out = env.runtime.run_turn(env.ctx, "Wie warm ist das Ding?")
            self.assertEqual(out["status"], "rejected", raw)
            self.assertEqual(out["error_code"], "proposal_invalid")
            self.assertFalse(out["executed"])
            self.assertEqual(len(client.generate_calls), 1)  # keine Reparatur/Retry


class TestCA06Security(unittest.TestCase):
    def test_t15_no_principal_fail_closed_nothing_registered(self):
        provider = StubBrain(result=compact("cpu_load"))
        called = []
        env = voice_env(provider=provider, chat_handler=lambda u, c: called.append(u) or (200, {"ok": True, "reply": "x"}))
        out = env.coordinator.handle_voice_turn(None, "v1", CPU_Q)
        self.assertEqual(out["error_code"], "identity_missing")
        self.assertEqual((provider.calls, called), (0, []))
        self.assertEqual(env.adapter.mapped_turns(), 0)
        self.assertFalse(out["executed"])

    def test_t16_voice_events_cannot_authorize_or_fake_playback(self):
        env = voice_env()
        for attr in ("_engine", "_registry", "_auth_service", "engine", "registry", "policy", "auth"):
            self.assertFalse(hasattr(env.adapter, attr), attr)
        out = env.coordinator.handle_voice_turn(env.ctx, "v1", JOKE_Q)
        before = len(env.presence.events())
        # Synthese-/Zustandsereignisse sind keine Wiedergabe.
        for etype in ("voice.tts", "voice.state", "voice.audio", "voice.metrics"):
            self.assertIsNone(env.adapter.handle_event(vev(etype, "v1", state="speaking", phase="started")))
        self.assertEqual(len(env.presence.events()), before)
        self.assertNotIn("speaking", [e["state"] for e in env.presence.events() if e["turn_id"] == out["turn_id"]])
        # Rate-Limit: Runtime wird nicht mehr aufgerufen.
        calls = []
        coord = VoiceTurnCoordinator(
            type("B", (), {"handle_turn": lambda s, *a, **k: calls.append(1) or {"phase": "final", "turn_id": "t"}})(),
            env.adapter,
            max_turns=2,
        )
        results = [coord.handle_voice_turn(env.ctx, f"r{i}", "x") for i in range(3)]
        self.assertEqual(results[2]["error_code"], "rate_limited")
        self.assertEqual(len(calls), 2)

    def test_t17_default_bridge_contract_unchanged(self):
        env = voice_env()
        out = env.bridge.handle_turn(env.ctx, CPU_Q, voice_output=True)
        self.assertEqual(out["schema"], "vortek.conversation-bridge.v1")
        self.assertEqual(out["phase"], "final")
        self.assertEqual(
            [e["state"] for e in out["presence_events"]],
            ["listening", "thinking", "executing", "thinking", "completed"],
        )
        self.assertTrue(out["grounded"])
        self.assertTrue(out["executed"])
        self.assertEqual(conversation_policy().inference_ms, 25000)


if __name__ == "__main__":
    unittest.main()
