"""CA06-HF01: Lifecycle-Integritaet (Korrelation, Races, Watchdog, gemeinsame
Inferenzzulassung, kontrollierte Voice-Anbindung). Offline, synthetisch.
"""

from __future__ import annotations

if __name__ == "__main__":
    import _isolate  # noqa: F401,E402 - direkter Aufruf: Profilisolation
import inspect
import sys
import threading
import time
import unittest
from pathlib import Path
from types import SimpleNamespace

REPO_ROOT = Path(__file__).resolve().parent.parent
if str(REPO_ROOT) not in sys.path:
    sys.path.insert(0, str(REPO_ROOT))
if str(REPO_ROOT / "scripts") not in sys.path:
    sys.path.insert(0, str(REPO_ROOT / "scripts"))

from evolution_platform.server import PlatformStateStore  # noqa: E402
from evolution_platform.vortek.presence import PresenceRuntime  # noqa: E402
from evolution_platform.vortek.runtime import InferenceGate  # noqa: E402
from evolution_platform.vortek.voice_adapter import VoiceEventAdapter  # noqa: E402

from tests.test_ca05_hf01_review_corrections import StubBrain, clock_now, compact  # noqa: E402
from tests.test_ca06_voice_cognitive_convergence import (  # noqa: E402
    JOKE_Q,
    FakeClock,
    chat_ok,
    vev,
    voice_env,
)


def wait_for(pred, timeout=2.0):
    end = time.monotonic() + timeout
    while time.monotonic() < end:
        if pred():
            return True
        time.sleep(0.005)
    return pred()


def run_async(fn):
    box = {}
    t = threading.Thread(target=lambda: box.update(r=fn()), daemon=True)
    t.start()
    return t, box


class TestEarlyCorrelationAndCancel(unittest.TestCase):
    def test_h01_mapping_exists_from_turn_creation_during_planning(self):
        entered, release = threading.Event(), threading.Event()
        calls = []

        def slow_chat(utterance, context):
            calls.append(utterance)
            entered.set()
            release.wait(2.0)
            return 200, {"ok": True, "reply": "spaet"}

        env = voice_env(chat_handler=slow_chat, turn_budget_ms=5000)
        t, box = run_async(lambda: env.coordinator.handle_voice_turn(env.ctx, "v1", JOKE_Q))
        self.assertTrue(entered.wait(1.0))
        self.assertEqual(env.adapter.mapped_turns(), 1)  # vor Rueckgabe der Runtime
        env.adapter.handle_event(vev("voice.barge_in", "v1", phase="detected"))
        t.join(1.5)
        release.set()
        self.assertEqual(box["r"]["status"], "cancelled")
        self.assertEqual(box["r"]["error_code"], "user_cancel")
        self.assertEqual(env.adapter.mapped_turns(), 0)  # Zuordnung freigegeben
        self.assertEqual(env.presence.snapshot()["state"], "cancelled")

    def test_h02_cancel_during_inference_via_voice_event(self):
        provider = StubBrain(result=compact("cpu_load"), delay=0.4)
        env = voice_env(provider=provider, turn_budget_ms=3000, brain_timeout_ms=2000)
        t0 = time.monotonic()
        t, box = run_async(lambda: env.coordinator.handle_voice_turn(env.ctx, "v1", "Wie warm ist das Ding?"))
        self.assertTrue(provider.started.wait(1.0))
        env.adapter.handle_event(vev("voice.turn", "v1", phase="cancelled"))
        t.join(1.0)
        self.assertLess(time.monotonic() - t0, 0.35)  # kehrt vor Worker-Ende zurueck
        self.assertEqual(box["r"]["status"], "cancelled")
        self.assertFalse(box["r"]["executed"])
        self.assertEqual(env.activity.events(), [])
        self.assertTrue(wait_for(lambda: env.runtime.inference_gate.active_workers == 0))

    def test_h03_cancel_in_awaiting_audio_and_in_playback(self):
        env = voice_env()
        for phase_before in ("awaiting", "speaking"):
            out = env.coordinator.handle_voice_turn(env.ctx, "vp", JOKE_Q)
            self.assertEqual(out["phase"], "awaiting_audio")
            if phase_before == "speaking":
                env.adapter.handle_event(vev("voice.playback", "vp", phase="started"))
                self.assertEqual(env.presence.snapshot()["state"], "speaking")
            ev = env.adapter.handle_event(vev("voice.barge_in", "vp", phase="detected"))
            self.assertEqual(ev["state"], "cancelled")
            self.assertEqual(env.presence.snapshot()["state"], "cancelled")
            self.assertEqual(env.adapter.mapped_turns(), 0)

    def test_h04_cancel_before_registration_is_not_lost(self):
        called = []
        env = voice_env(chat_handler=lambda u, c: called.append(u) or (200, {"ok": True, "reply": "x"}))
        # Voice meldet Barge-in fuer einen Turn, den die Runtime noch nicht kennt.
        self.assertIsNone(env.adapter.handle_event(vev("voice.barge_in", "v1", phase="detected")))
        out = env.coordinator.handle_voice_turn(env.ctx, "v1", JOKE_Q)
        self.assertEqual(out["status"], "cancelled")
        self.assertEqual(out["error_code"], "user_cancel")
        self.assertEqual(called, [])  # kein Handler/Chat gestartet
        self.assertEqual(env.adapter.mapped_turns(), 0)

    def test_h05_cancel_vs_text_ready_race_is_atomic(self):
        for i in range(150):
            presence = PresenceRuntime(clock=clock_now)
            adapter = VoiceEventAdapter(presence)
            cancel = threading.Event()
            presence.begin_turn("turn_r")
            adapter.register_turn("vr", "turn_r", cancel)
            start = threading.Barrier(2)

            def canceller():
                start.wait()
                adapter.handle_event(vev("voice.barge_in", "vr", phase="detected"))

            th = threading.Thread(target=canceller, daemon=True)
            th.start()
            start.wait()
            presence.mark_text_ready("turn_r", cancel_event=cancel)
            th.join(1.0)
            self.assertEqual(presence.snapshot()["state"], "cancelled", f"iteration {i}")
            self.assertTrue(cancel.is_set())
            self.assertTrue(presence._watchdog is None)  # Timer freigegeben
            presence.close()

    def test_h05b_cancel_before_phase_switch_deterministic(self):
        presence = PresenceRuntime(clock=clock_now)
        adapter = VoiceEventAdapter(presence)
        cancel = threading.Event()
        presence.begin_turn("turn_d")
        presence.mark_thinking("turn_d")
        adapter.register_turn("vd", "turn_d", cancel)
        # Barge-in waehrend Inferenz: audio_cancelled ist noch nicht zulaessig ...
        self.assertIsNone(adapter.handle_event(vev("voice.barge_in", "vd", phase="detected")))
        self.assertTrue(cancel.is_set())
        # ... der anschliessende Phasenwechsel darf den Cancel nicht verlieren.
        ev = presence.mark_text_ready("turn_d", cancel_event=cancel)
        self.assertEqual((ev["state"], ev["error_code"]), ("cancelled", "user_cancel"))
        self.assertIsNone(presence._watchdog)

    def test_h06_supersede_and_late_events(self):
        env = voice_env()
        a = env.coordinator.handle_voice_turn(env.ctx, "vA", JOKE_Q)
        self.assertEqual(env.adapter.mapped_turns(), 1)
        b = env.coordinator.handle_voice_turn(env.ctx, "vB", JOKE_Q)
        env.adapter.handle_event(vev("voice.playback", "vB", phase="started"))
        for phase in ("started", "ended"):
            self.assertIsNone(env.adapter.handle_event(vev("voice.playback", "vA", phase=phase)))
        self.assertEqual(env.adapter.mapped_turns(), 1)  # A freigegeben, B bleibt
        self.assertEqual(env.adapter.dropped["inactive_turn"], 2 - 1)  # erstes Event gibt A frei
        snap = env.presence.snapshot()
        self.assertEqual((snap["turn_id"], snap["state"]), (b["turn_id"], "speaking"))
        self.assertNotEqual(a["turn_id"], b["turn_id"])


class TestWatchdogLifecycle(unittest.TestCase):
    def test_h07_watchdog_fires_without_any_external_call(self):
        events = []
        presence = PresenceRuntime(clock=clock_now, audio_start_timeout_ms=100, on_event=events.append)
        presence.begin_turn("turn_w")
        presence.mark_text_ready("turn_w")
        self.assertTrue(wait_for(lambda: any(e["state"] == "cancelled" for e in events), 1.5))
        ev = [e for e in events if e["state"] == "cancelled"][-1]
        self.assertEqual((ev["error_code"], ev["turn_id"]), ("audio_timeout", "turn_w"))
        self.assertIsNone(presence._watchdog)

    def test_h08_playback_limit_and_timer_release(self):
        presence = PresenceRuntime(clock=clock_now, audio_start_timeout_ms=5000, audio_max_playback_ms=100)
        presence.begin_turn("turn_p")
        presence.mark_text_ready("turn_p")
        presence.audio_started("turn_p")
        self.assertTrue(wait_for(lambda: presence.snapshot()["state"] == "cancelled", 1.5))
        self.assertEqual(presence.snapshot()["error_code"], "audio_timeout")
        # Normaler Ablauf gibt den Timer frei; Schleife wachst nicht an Threads.
        before = threading.active_count()
        for i in range(30):
            tid = f"turn_{i}"
            presence.begin_turn(tid)
            presence.mark_text_ready(tid)
            presence.audio_started(tid)
            presence.audio_ended(tid)
            self.assertIsNone(presence._watchdog)
        self.assertLessEqual(threading.active_count(), before + 1)
        presence.begin_turn("turn_c")
        presence.mark_text_ready("turn_c")
        presence.close()
        self.assertIsNone(presence._watchdog)

    def test_h09_stale_timer_cannot_cancel_a_newer_turn(self):
        presence = PresenceRuntime(clock=clock_now, audio_start_timeout_ms=100, audio_max_playback_ms=60000)
        presence.begin_turn("turn_1")
        presence.mark_text_ready("turn_1")
        presence.begin_turn("turn_2")  # supersedet turn_1, Timer abgeloest
        presence.mark_text_ready("turn_2")
        presence.audio_started("turn_2")  # Wiedergabe laeuft: Frist 60 s
        time.sleep(0.35)
        self.assertEqual(presence.snapshot()["state"], "speaking")
        presence.close()


class TestSharedInferenceAndVoiceEntry(unittest.TestCase):
    def test_h10_http_ask_path_uses_the_same_gate(self):
        gate = InferenceGate(1)
        ran = []
        ns = SimpleNamespace(inference_gate=gate, ask_jarvis=lambda **k: ran.append(k) or (200, {"ok": True}))
        self.assertTrue(gate.try_acquire())  # z. B. laufender Runtime-Worker
        status, body = PlatformStateStore.ask_jarvis_gated(ns, prompt="hi")
        self.assertEqual((status, body["error"]), (429, "inference_busy"))
        self.assertEqual(ran, [])
        gate.release()
        self.assertEqual(PlatformStateStore.ask_jarvis_gated(ns, prompt="hi")[0], 200)
        self.assertEqual(gate.active_workers, 0)
        ns.ask_jarvis = lambda **k: (_ for _ in ()).throw(RuntimeError("boom"))
        with self.assertRaises(RuntimeError):
            PlatformStateStore.ask_jarvis_gated(ns, prompt="hi")
        self.assertEqual(gate.active_workers, 0)  # Slot auch bei Fehler frei

    def test_h11_store_wires_one_gate_and_gated_http_route(self):
        init_src = inspect.getsource(PlatformStateStore.__init__)
        self.assertEqual(init_src.count("InferenceGate("), 1)  # keine zweite Instanz
        self.assertIn("inference_gate=self.inference_gate", init_src)
        import evolution_platform.server as server_mod

        src = inspect.getsource(server_mod)
        self.assertIn("store.ask_jarvis_gated(", src)
        self.assertNotIn("store.ask_jarvis(", src)

    def test_h12_voice_entry_requires_credential_rate_limit_before_auth(self):
        env = voice_env()
        coord = env.coordinator
        coord._auth = env.auth
        coord._max_turns = 3
        secret, ctx = env.auth.issue_credential(
            actor="owner", role="owner", session_id="ses_aaaaaaaaaaaaaaaa", device_id="local-desktop", ttl_seconds=300
        )
        ok = coord.handle_voice_turn_with_credential(secret, "ses_aaaaaaaaaaaaaaaa", "local-desktop", "v1", JOKE_Q)
        self.assertEqual(ok["phase"], "awaiting_audio")
        bad = coord.handle_voice_turn_with_credential("nope", "ses_aaaaaaaaaaaaaaaa", "local-desktop", "v2", JOKE_Q)
        self.assertIn(bad["error_code"], ("invalid_credential", "identity_missing"))
        self.assertFalse(bad.get("executed", False))
        self.assertEqual(env.adapter.mapped_turns(), 1)  # nur der gueltige Turn
        wrong = coord.handle_voice_turn_with_credential(secret, "ses_bbbbbbbbbbbbbbbb", "local-desktop", "v3", JOKE_Q)
        self.assertEqual(wrong["error_code"], "session_mismatch")
        limited = coord.handle_voice_turn_with_credential("nope", "x", "y", "v4", JOKE_Q)
        self.assertEqual(limited["error_code"], "rate_limited")  # Raten greift auch bei Fehlversuchen
        del ctx

    def test_h13_playback_contract_validation(self):
        env = voice_env()
        env.coordinator.handle_voice_turn(env.ctx, "v1", JOKE_Q)
        before = len(env.presence.events())
        for bad in (
            vev("voice.playback", "v1", phase="bogus"),
            vev("voice.playback", "v1"),
            {"proto": "ferrum.voice.v1", "type": "voice.playback", "data": "x"},
            vev("voice.playback", "x" * 500, phase="started"),
        ):
            self.assertIsNone(env.adapter.handle_event(bad))
        self.assertEqual(len(env.presence.events()), before)
        good = env.adapter.handle_event(vev("voice.playback", "v1", phase="started", segment=0))
        self.assertEqual(good["state"], "speaking")


if __name__ == "__main__":
    unittest.main()
