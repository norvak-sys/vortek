"""CA05-HF02: Adaptives Thinking (think=false) und Regression des CA05-Intents.

Offline-Regressionstests ohne Live-Aufrufe (kein Ollama, kein Gateway, kein Mikrofon/TTS).
"""

from __future__ import annotations

if __name__ == "__main__":
    import _isolate  # noqa: F401,E402 - direkter Aufruf: Profilisolation
import sys
import unittest
from pathlib import Path
from unittest.mock import patch

REPO_ROOT = Path(__file__).resolve().parent.parent
if str(REPO_ROOT) not in sys.path:
    sys.path.insert(0, str(REPO_ROOT))
SCRIPTS_DIR = REPO_ROOT / "scripts"
if str(SCRIPTS_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPTS_DIR))

from evolution_platform.resource_coordinator import OllamaClient
from evolution_platform.vortek.brain_provider import (
    BrainProposalInvalidError,
    OllamaLocalBrain,
    parse_brain_response,
)
from evolution_platform.vortek.cognitive import discover_capabilities
from evolution_platform.vortek.runtime import GermanActionRouter
from tests.test_ca05_live_cognitive_runtime import make_env, make_registry
import ca05_live_smoke as smoke

FAILED_CA05_UTTERANCE = "Wie warm ist die Karte, die den Monitor ansteuert?"
VALID_COMPACT = '{"intent": "gpu_temperature", "reason_code": "llm_intent_match"}'
THINKING_TEXT = 'Der Nutzer fragt nach der Temperatur. {"intent": "gpu_temperature", "reason_code": "llm_intent_match"}'


def _caps():
    return discover_capabilities(make_registry(), role="owner")


class ScriptedClient:
    """Fake-Client mit CA05-Signatur (inkl. think/num_ctx), ohne Netzwerk."""

    def __init__(self, response: str):
        self.response = response
        self.calls: list[dict] = []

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
        return True, self.response, None


class TestThinkingTransport(unittest.TestCase):
    def test_generate_text_sends_think_false_num_predict_128_num_ctx_4096_in_body(self):
        captured: list[dict] = []

        def fake_http_json(url, method="GET", payload=None, headers=None, timeout=3.0):
            captured.append(
                {"url": url, "method": method, "payload": payload, "timeout": timeout}
            )
            return 200, {"response": VALID_COMPACT}, None

        caps = _caps()
        with patch("evolution_platform.resource_coordinator._http_json", side_effect=fake_http_json):
            brain = OllamaLocalBrain(
                client=OllamaClient("http://127.0.0.1:11434"),
                timeout_ms=1200,
                num_ctx=4096,
            )
            proposal = brain.propose_context(FAILED_CA05_UTTERANCE, caps, [], {})

        self.assertEqual(len(captured), 1)
        request = captured[0]
        self.assertEqual(request["method"], "POST")
        self.assertTrue(request["url"].endswith("/api/generate"))
        body = request["payload"]
        self.assertEqual(body["model"], "ferrum-qwen:4b")
        self.assertIs(body["think"], False)
        self.assertIs(body["stream"], False)
        self.assertEqual(body["keep_alive"], "30s")
        self.assertEqual(
            body["options"],
            {"temperature": 0, "num_predict": 128, "num_ctx": 4096},
        )
        self.assertEqual(
            brain.last_request_options,
            {"think": False, "temperature": 0, "num_predict": 128, "num_ctx": 4096},
        )
        self.assertEqual(proposal["intent"], "gpu_temperature")
        self.assertEqual(proposal["action_id"], "system.read_status")
        # Genau ein Modellaufruf, keine automatische Reparatur/Retry.
        self.assertEqual(brain.calls, 1)

    def test_default_brain_uses_think_false_and_num_ctx_4096(self):
        captured: list[dict] = []

        def fake_http_json(url, method="GET", payload=None, headers=None, timeout=3.0):
            captured.append(payload)
            return 200, {"response": VALID_COMPACT}, None

        with patch("evolution_platform.resource_coordinator._http_json", side_effect=fake_http_json):
            brain = OllamaLocalBrain(client=OllamaClient("http://127.0.0.1:11434"))
            brain.propose_context(FAILED_CA05_UTTERANCE, _caps(), [], {})

        self.assertIs(brain.think, False)
        self.assertEqual(brain.num_ctx, 4096)
        self.assertIs(captured[0]["think"], False)
        self.assertEqual(captured[0]["options"]["num_ctx"], 4096)
        self.assertEqual(captured[0]["options"]["num_predict"], 128)

    def test_non_bool_think_is_rejected_at_transport_boundary(self):
        client = OllamaClient("http://127.0.0.1:11434")
        with self.assertRaises(ValueError):
            client.generate_text("ferrum-qwen:4b", "x", think="false")
        with self.assertRaises(ValueError):
            OllamaLocalBrain(client=OllamaClient("http://127.0.0.1:11434"), think="no")

    def test_smoke_snapshot_timestamps_lie_in_the_past_and_projection_is_available(self):
        from datetime import datetime, timezone

        from evolution_platform.vortek.core_telemetry import CoreTelemetryAdapter
        from evolution_platform.vortek.contracts import parse_iso_utc

        before = datetime.now(timezone.utc)
        snap = smoke._test_snapshot()
        after = datetime.now(timezone.utc)
        captured = parse_iso_utc(snap["captured_at_utc"])
        self.assertLessEqual(captured, before)
        self.assertLess(captured, after)
        core_captured = parse_iso_utc(snap["core_telemetry"]["captured_at_utc"])
        self.assertLess(core_captured, after)
        for reading in snap["core_telemetry"]["readings"]:
            self.assertLess(parse_iso_utc(reading["captured_at_utc"]), after)
        adapter = CoreTelemetryAdapter(now=after, allow_test_source=True)
        projected = adapter.project(snap["core_telemetry"])
        self.assertTrue(projected["available"])
        self.assertFalse(projected["stale"])
        self.assertIsNone(projected["reason"])
        by_metric = {r["metric"]: r for r in projected["readings"]}
        self.assertEqual(by_metric["gpu.temp"]["state"], "available")
        self.assertEqual(by_metric["gpu.temp"]["value"], 55.0)

    def test_smoke_requires_think_false_num_predict_and_num_ctx_in_brain_options(self):
        source = (SCRIPTS_DIR / "ca05_live_smoke.py").read_text(encoding="utf-8")
        self.assertIn("think=False", source)
        brain = ScriptedClient(VALID_COMPACT)
        brain.calls = 1
        brain.last_request_options = {"think": True, "temperature": 0, "num_predict": 128, "num_ctx": 4096}
        case = next(c for c in smoke.smoke_cases() if c["name"] == "local_brain_gpu_temperature")
        good_result = {
            "status": "completed",
            "route": "local_brain",
            "intent": "gpu_temperature",
            "executed": True,
            "grounded": True,
            "text": "GPU-Temperatur: 55,0 °C",
            "spoken_text": "GPU-Temperatur: 55,0 °C",
            "brain": {"used": True, "model": "ferrum-qwen:4b"},
            "presence_events": [{"state": "listening"}, {"state": "completed"}],
        }
        errors = smoke.verify_result(case, good_result, brain=brain, brain_calls_before=0)
        self.assertTrue(any("think" in e for e in errors))
        brain.last_request_options = {"think": False, "temperature": 0, "num_predict": 128, "num_ctx": 4096}
        self.assertEqual(smoke.verify_result(case, good_result, brain=brain, brain_calls_before=0), [])


class TestFailedCA05IntentRegression(unittest.TestCase):
    def test_failed_gpu_temperature_intent_is_router_brain_path(self):
        router = GermanActionRouter()
        caps = [
            {
                "action_id": "system.read_status",
                "action_version": "0.1.0",
                "effect_class": "read_only",
                "risk_tier": 0,
            }
        ]
        self.assertIsNone(router.propose(FAILED_CA05_UTTERANCE, caps, {}))

    def test_valid_brain_proposal_with_think_false_completes_the_intent(self):
        client = ScriptedClient(VALID_COMPACT)
        provider = OllamaLocalBrain(client=client, num_ctx=4096, timeout_ms=1000)
        runtime, _e, _a, _au, _auth, _reg, _p, _s, ctx = make_env(provider=provider)
        result = runtime.run_turn(ctx, FAILED_CA05_UTTERANCE)
        self.assertEqual(result["status"], "completed")
        self.assertEqual(result["route"], "local_brain")
        self.assertEqual(result["intent"], "gpu_temperature")
        self.assertTrue(result["executed"])
        self.assertIn("55,0", result["text"])
        self.assertEqual(len(client.calls), 1)
        self.assertIs(client.calls[0]["think"], False)
        self.assertEqual(client.calls[0]["num_ctx"], 4096)
        self.assertEqual(provider.calls, 1)

    def test_thinking_text_empty_and_incomplete_answers_stay_fail_closed_without_retry(self):
        bad_answers = {
            "thinking_text": THINKING_TEXT,
            "empty": "",
            "whitespace": "   \n",
            "truncated_json": '{"intent": "gpu_temperature", "reason_code": "llm_',
        }
        for label, answer in bad_answers.items():
            with self.subTest(label=label):
                client = ScriptedClient(answer)
                provider = OllamaLocalBrain(client=client, num_ctx=4096, timeout_ms=1000)
                runtime, _e, activity, _au, _auth, _reg, _p, _s, ctx = make_env(provider=provider)
                result = runtime.run_turn(ctx, FAILED_CA05_UTTERANCE)
                self.assertEqual(result["status"], "rejected")
                self.assertEqual(result["error_code"], "proposal_invalid")
                self.assertFalse(result["executed"])
                self.assertEqual(len(client.calls), 1)
                self.assertEqual(provider.calls, 1)
                self.assertIs(client.calls[0]["think"], False)
                self.assertEqual(client.calls[0]["num_ctx"], 4096)
                self.assertFalse(
                    any(str(ev.get("event_type") or "").startswith("action.") for ev in activity.events())
                )

    def test_incomplete_full_proposal_document_stays_invalid(self):
        caps = _caps()
        for raw in (
            '{"schema": "vortek.action-proposal.v1", "document_type": "action_proposal"',
            '{"intent": null, "conversation": true, "extra": ',
            "[]",
            '"nur ein string"',
        ):
            with self.subTest(raw=raw):
                with self.assertRaises(BrainProposalInvalidError):
                    parse_brain_response(raw, caps, utterance=FAILED_CA05_UTTERANCE)


if __name__ == "__main__":
    unittest.main(verbosity=2)
