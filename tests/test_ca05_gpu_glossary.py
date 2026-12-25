"""CA05 Final Acceptance: deutsche GPU-/Hardware-Bezeichnungen und Brain-Delegation.

Offline-Regressionstests ohne Live-Aufrufe (kein Ollama, kein Gateway, kein Mikrofon/TTS).
"""

from __future__ import annotations

if __name__ == "__main__":
    import _isolate  # noqa: F401,E402 - direkter Aufruf: Profilisolation
import sys
import unittest
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parent.parent
if str(REPO_ROOT) not in sys.path:
    sys.path.insert(0, str(REPO_ROOT))

from evolution_platform.vortek.brain_provider import OllamaLocalBrain
from evolution_platform.vortek.cognitive import (
    AMBIGUOUS_HARDWARE_TERMS,
    CPU_SUBJECT_TERMS,
    GPU_SUBJECT_TERMS,
    RAM_SUBJECT_TERMS,
    VRAM_SUBJECT_TERMS,
    DeterministicGermanBrain,
    detect_hardware_subjects,
    has_ambiguous_hardware_term,
)
from evolution_platform.vortek.runtime import GermanActionRouter, LiveConversationRuntime
from tests.test_ca05_live_cognitive_runtime import (
    FakeBrain,
    compact_proposal,
    make_env,
)


def _fast_intent(utterance: str) -> str | None:
    router = GermanActionRouter()
    proposal = router.propose(utterance, [{"action_id": "system.read_status", "action_version": "0.1.0", "effect_class": "read_only", "risk_tier": 0}], {})
    return proposal[0]["intent"] if proposal else None


class TestCentralHardwareGlossary(unittest.TestCase):
    def test_gpu_terms_are_detected_without_substring_false_positives(self):
        for term in ("Bildschirmkarte", "Grafikkarte", "Graka", "Graphikkarte", "GPU", "Nvidia-Karte", "GeForce", "RTX", "Radeon", "AMD-Karte"):
            with self.subTest(term=term):
                subjects = detect_hardware_subjects(f"Was macht meine {term}?")
                self.assertIn("gpu", subjects)
        # "Karte" allein bleibt mehrdeutig; "Bildschirmkarte" darf nicht als "karte" gelten.
        self.assertTrue(has_ambiguous_hardware_term("Wie warm ist die Karte?"))
        self.assertFalse(has_ambiguous_hardware_term("Wie warm ist die Bildschirmkarte?"))
        self.assertEqual(detect_hardware_subjects("Wie warm ist die Karte?"), set())

    def test_cpu_ram_vram_terms_are_central(self):
        self.assertIn("cpu", detect_hardware_subjects("Wie warm ist der Prozessor?"))
        self.assertIn("cpu", detect_hardware_subjects("Intel CPU Temperatur"))
        self.assertIn("ram", detect_hardware_subjects("Wie viel Arbeitsspeicher ist frei?"))
        self.assertIn("ram", detect_hardware_subjects("RAM Auslastung"))
        self.assertIn("vram", detect_hardware_subjects("Wie viel Grafikspeicher ist frei?"))
        self.assertIn("vram", detect_hardware_subjects("VRAM frei"))
        self.assertTrue(GPU_SUBJECT_TERMS and CPU_SUBJECT_TERMS and RAM_SUBJECT_TERMS and VRAM_SUBJECT_TERMS)
        self.assertTrue(AMBIGUOUS_HARDWARE_TERMS)

    def test_deterministic_brain_recognizes_german_gpu_temperature_and_load(self):
        brain = DeterministicGermanBrain()
        for term in ("Bildschirmkarte", "Grafikkarte", "Graka", "Graphikkarte", "GPU", "Nvidia-Karte", "GeForce", "RTX", "Radeon", "AMD-Karte"):
            with self.subTest(term=term):
                self.assertEqual(brain.classify(f"Wie warm ist meine {term}?"), "gpu_temperature")
                self.assertEqual(brain.classify(f"Wie stark ist meine {term} ausgelastet?"), "gpu_load")
        self.assertEqual(brain.classify("Wie viel Arbeitsspeicher ist noch frei?"), "ram_free")
        self.assertEqual(brain.classify("Wie viel RAM ist noch frei?"), "ram_free")
        self.assertEqual(brain.classify("Wie viel Grafikspeicher ist noch frei?"), "vram_free")


class TestRouterDelegation(unittest.TestCase):
    def test_explicit_gpu_terms_use_fast_path_without_brain(self):
        for term in ("Bildschirmkarte", "Grafikkarte", "Graka", "Graphikkarte", "GPU", "Nvidia-Karte", "GeForce", "RTX", "Radeon", "AMD-Karte"):
            with self.subTest(term=term):
                provider = FakeBrain(result=compact_proposal("cpu_load"))
                runtime, _e, _a, _au, _auth, _reg, _p, _s, ctx = make_env(provider=provider)
                result = runtime.run_turn(ctx, f"Wie warm ist meine {term}?")
                self.assertEqual(result["status"], "completed")
                self.assertEqual(result["route"], "cognitive_fast_path")
                self.assertEqual(result["intent"], "gpu_temperature")
                self.assertIn("55,0", result["text"])
                self.assertEqual(provider.calls, 0)

    def test_explicit_gpu_load_fast_path(self):
        runtime, _e, _a, _au, _auth, _reg, _p, _s, ctx = make_env()
        result = runtime.run_turn(ctx, "Wie stark ist meine Graka ausgelastet?")
        self.assertEqual(result["route"], "cognitive_fast_path")
        self.assertEqual(result["intent"], "gpu_load")
        self.assertIn("41,0", result["text"])

    def test_explicit_subject_wins_over_previous_context(self):
        provider = FakeBrain(result=compact_proposal("cpu_load"))
        runtime, _e, _a, _au, _auth, _reg, _p, _s, ctx = make_env(provider=provider)
        first = runtime.run_turn(ctx, "Wie hoch ist die CPU-Auslastung?")
        self.assertEqual(first["intent"], "cpu_load")
        second = runtime.run_turn(ctx, "Wie warm ist die Bildschirmkarte?")
        self.assertEqual(second["route"], "cognitive_fast_path")
        self.assertEqual(second["intent"], "gpu_temperature")
        self.assertIn("55,0", second["text"])
        self.assertEqual(provider.calls, 0)

    def test_ambiguous_terms_delegate_to_brain_instead_of_last_subject(self):
        for utterance in (
            "Wie warm ist der Lüfter?",
            "Wie warm ist das Ding?",
            "Wie warm ist die Karte?",
            "Wie warm ist der Kühler?",
            "Wie warm ist das Gerät?",
        ):
            with self.subTest(utterance=utterance):
                provider = FakeBrain(result=compact_proposal("gpu_temperature"))
                runtime, _e, _a, _au, _auth, _reg, _p, _s, ctx = make_env(provider=provider)
                first = runtime.run_turn(ctx, "Wie hoch ist die CPU-Auslastung?")
                self.assertEqual(first["intent"], "cpu_load")
                result = runtime.run_turn(ctx, utterance)
                self.assertEqual(result["route"], "local_brain")
                self.assertEqual(result["status"], "completed")
                self.assertEqual(result["intent"], "gpu_temperature")
                self.assertTrue(result["brain"]["used"])
                self.assertEqual(provider.calls, 1)
                self.assertEqual(provider.seen_contexts[-1]["last_subject"], "cpu")

    def test_unknown_hardware_term_without_context_reference_goes_to_brain(self):
        provider = FakeBrain(result=compact_proposal("gpu_temperature"))
        runtime, _e, _a, _au, _auth, _reg, _p, _s, ctx = make_env(provider=provider)
        runtime.run_turn(ctx, "Wie warm ist meine Grafikkarte?")
        result = runtime.run_turn(ctx, "Wie warm ist die Bildröhre?")
        self.assertEqual(result["route"], "local_brain")
        self.assertEqual(provider.calls, 1)
        self.assertEqual(result["intent"], "gpu_temperature")
        self.assertEqual(result["route"], "local_brain")

    def test_pronoun_followup_still_uses_previous_subject_fast_path(self):
        provider = FakeBrain(result=compact_proposal("cpu_load"))
        runtime, _e, _a, _au, _auth, _reg, _p, _s, ctx = make_env(provider=provider)
        runtime.run_turn(ctx, "Wie warm ist meine Grafikkarte?")
        second = runtime.run_turn(ctx, "Und wie stark ist sie ausgelastet?")
        self.assertEqual(second["route"], "cognitive_fast_path")
        self.assertEqual(second["intent"], "gpu_load")
        self.assertEqual(provider.calls, 0)

    def test_classify_and_router_are_consistent_for_ambiguous_and_explicit(self):
        self.assertIsNone(_fast_intent("Wie warm ist die Karte?"))
        self.assertEqual(_fast_intent("Wie warm ist die Bildschirmkarte?"), "gpu_temperature")
        self.assertEqual(_fast_intent("Wie warm ist die Nvidia-Karte?"), "gpu_temperature")
        self.assertIsNone(_fast_intent("Wie warm ist der Lüfter?"))


class TestSmokeContextOption(unittest.TestCase):
    def test_smoke_uses_num_ctx_4096_per_request_and_is_visible_in_log(self):
        scripts_dir = REPO_ROOT / "scripts"
        if str(scripts_dir) not in sys.path:
            sys.path.insert(0, str(scripts_dir))
        import ca05_live_smoke as smoke

        self.assertEqual(smoke.CONTEXT_SIZE, 4096)
        source = (scripts_dir / "ca05_live_smoke.py").read_text(encoding="utf-8")
        self.assertIn("num_ctx=CONTEXT_SIZE", source)
        self.assertIn("MODELL-OPTIONEN", source)
        case = next(c for c in smoke.smoke_cases() if c["name"] == "local_brain_gpu_temperature")
        self.assertIn("Karte", case["query"])
        self.assertNotIn("Bildschirmkarte", case["query"])

    def test_brain_passes_num_ctx_4096_in_request_options(self):
        recorded = {}

        class Client:
            def generate_text(self, model, prompt, *, timeout=6.0, keep_alive="30s", num_ctx=None, think=None):
                recorded["num_ctx"] = num_ctx
                recorded["think"] = think
                return True, '{"intent": "gpu_temperature"}', None

        brain = OllamaLocalBrain(client=Client(), num_ctx=4096)
        caps = [
            {
                "capability_id": "cap_system_read",
                "version": "0.1.0",
                "action_id": "system.read_status",
                "action_version": "0.1.0",
                "effect_class": "read_only",
                "risk_tier": 0,
            }
        ]
        proposal = brain.propose_context("Wie warm ist die Karte?", caps, [], {})
        self.assertEqual(recorded["num_ctx"], 4096)
        self.assertIs(recorded["think"], False)
        self.assertEqual(proposal["intent"], "gpu_temperature")
        with self.assertRaises(ValueError):
            OllamaLocalBrain(client=Client(), num_ctx=128)

    def test_smoke_preload_requires_ps_readiness_and_bounded_cold_start(self):
        scripts_dir = REPO_ROOT / "scripts"
        if str(scripts_dir) not in sys.path:
            sys.path.insert(0, str(scripts_dir))
        import ca05_live_smoke as smoke

        class LoadedClient:
            def __init__(self, ok=True, loaded=None):
                self.ok = ok
                self.loaded = loaded if loaded is not None else [{"name": "ferrum-qwen:4b"}]
                self.calls = []

            def generate_text(self, model, prompt, *, timeout=6.0, keep_alive="30s", num_ctx=None, think=None):
                self.calls.append(
                    {
                        "model": model,
                        "timeout": timeout,
                        "keep_alive": keep_alive,
                        "num_ctx": num_ctx,
                        "think": think,
                    }
                )
                return self.ok, "OK", None if self.ok else "timeout"

            def list_loaded(self):
                return True, self.loaded, None

        state = {"t": 0.0}

        def clock():
            return state["t"]

        client = LoadedClient()
        ok, info = smoke.preload_model(client, clock=clock, emit=lambda _m: None)
        self.assertTrue(ok)
        self.assertTrue(info["ready"])
        self.assertEqual(client.calls[0]["num_ctx"], 4096)
        self.assertIs(client.calls[0]["think"], False)
        self.assertEqual(client.calls[0]["timeout"], 25.0)
        self.assertEqual(client.calls[0]["model"], "ferrum-qwen:4b")

        # Ohne Modell in /api/ps gilt die Bereitschaft nicht als nachgewiesen.
        ok2, info2 = smoke.preload_model(LoadedClient(loaded=[]), clock=clock, emit=lambda _m: None)
        self.assertFalse(ok2)
        self.assertFalse(info2["ready"])
        # Kaltstart ueber 25 s wird nicht akzeptiert.
        def slow_clock():
            slow_clock.t += 26.0
            return slow_clock.t

        slow_clock.t = 0.0
        ok3, info3 = smoke.preload_model(LoadedClient(), clock=slow_clock, emit=lambda _m: None)
        self.assertFalse(ok3)
        self.assertEqual(info3["error"], "cold_start_exceeded")

    def test_smoke_marks_missing_gateway_case_blocked_and_evaluates_others(self):
        scripts_dir = REPO_ROOT / "scripts"
        if str(scripts_dir) not in sys.path:
            sys.path.insert(0, str(scripts_dir))
        import ca05_live_smoke as smoke

        class FakeRuntime:
            def __init__(self, results):
                self.results = list(results)
                self.calls = 0

            def run_turn(self, principal, utterance, **kwargs):
                result = self.results[self.calls]
                self.calls += 1
                return result

        good = {
            "status": "completed",
            "route": "cognitive_fast_path",
            "intent": "cpu_load",
            "executed": True,
            "grounded": True,
            "text": "CPU-Auslastung: 23,5 %",
            "spoken_text": "CPU-Auslastung: 23,5 %",
            "presence_events": [{"state": "listening"}, {"state": "completed"}],
        }
        blocked = {
            "status": "failed",
            "route": "conversation_brain",
            "intent": None,
            "executed": False,
            "grounded": True,
            "text": "Der bestehende Gespraechspfad ist derzeit nicht erreichbar.",
            "spoken_text": "Der bestehende Gespraechspfad ist derzeit nicht erreichbar.",
            "error_code": "conversation_unavailable",
            "presence_events": [{"state": "listening"}, {"state": "error"}],
        }
        cancel_case = {
            "name": "cancellation_before_turn",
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
        cancelled = {
            "status": "cancelled",
            "route": "action_engine",
            "error_code": "user_cancel",
            "executed": False,
            "text": "Die Anfrage wurde abgebrochen. Es wurde keine Aktion ausgefuehrt.",
            "presence_events": [{"state": "listening"}, {"state": "cancelled"}],
            "activity_events": [],
        }
        cases = [
            {
                "name": "cpu_load_fast_path",
                "query": "Wie hoch ist die CPU-Auslastung?",
                "expect": {
                    "status": "completed",
                    "route": "cognitive_fast_path",
                    "intent": "cpu_load",
                    "executed": True,
                    "grounded": True,
                    "text_contains": ["23,5"],
                    "spoken_equals_text": True,
                    "presence_last": "completed",
                    "presence_no_speaking": True,
                },
            },
            {
                "name": "normal_conversation",
                "query": "Erzähl mir einen Witz",
                "prerequisite_on_error": "conversation_unavailable",
                "expect": {"status": "completed"},
            },
            cancel_case,
        ]
        emitted = []
        runtime = FakeRuntime([good, blocked, cancelled])
        code, summary = smoke.run_smoke(
            runtime,
            None,
            cases,
            max_seconds=300,
            clock=lambda: 0.0,
            emit=emitted.append,
        )
        self.assertEqual(code, smoke.EXIT_BLOCKED)
        self.assertEqual(runtime.calls, 3)
        self.assertEqual([item["status"] for item in summary], ["passed", "blocked", "passed"])
        self.assertTrue(any("BLOCKED" in line for line in emitted))


if __name__ == "__main__":
    unittest.main(verbosity=2)
