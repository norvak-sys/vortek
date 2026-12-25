"""Seams between CA09, RD03, RTDI-07 and AD04 in the unified release.

SYNTHETIC: fake lifecycle, fake desktop adapter and fixture model. No GPU, microphone or cloud.
"""

from __future__ import annotations

if __name__ == "__main__":
    import _isolate  # noqa: F401,E402 - direkter Aufruf: Profilisolation
import io
import os
import sys
import tempfile
import unittest
from unittest import mock
from pathlib import Path

_REPO_ROOT = Path(__file__).resolve().parents[1]
if str(_REPO_ROOT) not in sys.path:
    sys.path.insert(0, str(_REPO_ROOT))

from evolution_platform.vortek.desktop import make_desktop_bridge_from_env  # noqa: E402
from evolution_platform.vortek.gpu_residency import ResidencyPolicy  # noqa: E402
from evolution_platform.vortek.release import voice_decoder_profile  # noqa: E402
from scripts import vortek_runtime  # noqa: E402
from evolution_platform.vortek.semantic_actions import (  # noqa: E402
    LocalSemanticInterpreter,
    make_semantic_interpreter_from_env,
)
from tests.test_rtdi03_desktop_integration import FakeAdapter  # noqa: E402
from tests.test_ca09_vram import Machine  # noqa: E402
from tests.test_rtdi05_semantic_actions import make_semantic_env, proposal, target_aktion  # noqa: E402

WISH = "Mach bitte die Schaltfläche da unten platt"


class Ticket:
    def __init__(self):
        self.consumed = self.refused = False
        self.outcome = None

    def consume(self):
        self.consumed = True
        return True

    def refuse(self):
        self.refused = True
        self.outcome = "not_sent"


class Lifecycle:
    """CA07 contract as the gate sees it: a call without a marked outcome counts as unconfirmed."""

    def __init__(self):
        self.tickets: list[Ticket] = []
        self.outcomes: list[str | None] = []

    def ready(self):
        return True

    def begin(self):
        self.tickets.append(Ticket())
        return self.tickets[-1]

    def mark(self, outcome):
        if self.tickets[-1].outcome is None:
            self.tickets[-1].outcome = outcome

    def finish(self):
        self.outcomes.append(self.tickets[-1].outcome)

    def on_report(self):
        pass


class Client:
    """Ollama client as far as the transport boundary."""

    def __init__(self, reply):
        self.reply, self.sent = reply, 0

    def generate_text(self, model, prompt, *, authorize=None, **_options):
        if authorize is not None and not authorize():
            return False, None, "dispatch_refused"
        self.sent += 1
        return True, self.reply, None


class SemanticDispatchContract(unittest.TestCase):
    def setUp(self):
        self.adapter = FakeAdapter()
        self.addCleanup(self.adapter.close)

    def env(self, interpreter):
        env = make_semantic_env(self.adapter, None, interpreter=interpreter)
        lifecycle = Lifecycle()
        env["runtime"].inference_gate.attach_lifecycle(lifecycle)
        return env, lifecycle

    def turn(self, env):
        result = env["runtime"].run_turn(env["principal"], WISH)
        gate = env["runtime"].inference_gate
        for _ in range(200):
            if not gate.active_workers:
                break
            import time
            time.sleep(0.01)
        return result

    def test_the_semantic_call_is_authorised_and_reported_as_done(self):
        import json

        client = Client(json.dumps(proposal(action="invoke", target_ref=target_aktion())))
        env, lifecycle = self.env(LocalSemanticInterpreter(model="fixture:1b", client=client))
        self.turn(env)
        self.assertEqual(client.sent, 1)
        self.assertEqual([t.consumed for t in lifecycle.tickets], [True])
        self.assertEqual(lifecycle.outcomes, ["done"])

    def test_an_interpreter_without_authorisation_sends_nothing(self):
        called = []

        class Legacy:
            model, timeout_ms = "fixture:1b", 6000

            def interpret(self, messages):
                called.append(messages)
                return proposal(action="invoke", target_ref=target_aktion())

        env, lifecycle = self.env(Legacy())
        result = self.turn(env)
        self.assertEqual(called, [])
        self.assertFalse(result.get("executed"))
        self.assertEqual(lifecycle.outcomes, ["not_sent"])


class DisabledByDefault(unittest.TestCase):
    def test_nothing_of_rtdi_exists_without_its_settings(self):
        self.assertIsNone(make_desktop_bridge_from_env({}))
        self.assertIsNone(make_semantic_interpreter_from_env({}, client=object(), expected_model="ferrum-qwen:4b"))


class ResourceProfile(unittest.TestCase):
    """RD03 handover: 2600 MiB only together with the windowed decoder."""

    def test_the_shipped_voice_tree_uses_the_windowed_decoder(self):
        self.assertEqual(voice_decoder_profile(_REPO_ROOT), "windowed")

    def test_budgets_and_reserve(self):
        for env, budget in (({}, 4000), ({"VORTEK_VRAM_TTS_DECODER_PROFILE": "windowed"}, 2600),
                            ({"VORTEK_VRAM_TTS_DECODER_PROFILE": "cuda_perf"}, 4000),
                            ({"VORTEK_VRAM_TTS_DECODER_PROFILE": "something"}, 4000)):
            policy = ResidencyPolicy.from_env(env)
            self.assertEqual(policy.tts_admission_budget_mb("qwen3-tts-1.7b"), budget, env)
            self.assertEqual(policy.safety_reserve_mb, 1024)

    def test_the_budget_follows_the_decoder_that_is_really_started(self):
        with tempfile.TemporaryDirectory() as folder:
            old = Path(folder) / "v06a_hf02/audio_runtime/model_catalog.py"
            old.parent.mkdir(parents=True)
            old.write_text('add(ModelDescriptor(model_id="qwen17-base",\n'
                           '    session_options={"qwen3_tts.perf_mode": "cuda_perf"}))\n', encoding="utf-8")
            old_tree = Path(folder)
            self.assertEqual(voice_decoder_profile(old_tree), "cuda_perf")
            self.assertEqual(vortek_runtime.decoder_budget_profile(old_tree, "windowed"), "cuda_perf")
        self.assertEqual(vortek_runtime.decoder_budget_profile(_REPO_ROOT, None), "windowed")
        self.assertEqual(vortek_runtime.decoder_budget_profile(_REPO_ROOT, "cuda_perf+windowed"), "windowed")
        self.assertEqual(vortek_runtime.decoder_budget_profile(_REPO_ROOT, "cuda_perf"), "cuda_perf")
        self.assertEqual(vortek_runtime.decoder_budget_profile(Path("nowhere"), None), "cuda_perf")

    def test_admission_decisions_can_be_followed_in_the_log_without_secrets(self):
        for switch, expected in (("", 0), ("1", 1)):
            with mock.patch.dict(os.environ, {"VORTEK_RESIDENCY_LOG": switch}):
                res = Machine(tts_mb=0).res
            stream = io.StringIO()
            with mock.patch.object(sys, "stderr", stream):
                res._record("tts_reservation_denied", free_mb=900, token="s3cret", text="Gespraech")
            self.assertEqual(stream.getvalue().count("[residency] "), expected)
            self.assertNotIn("s3cret", stream.getvalue())
            self.assertNotIn("Gespraech", stream.getvalue())

    def test_the_start_message_uses_the_same_estimate_as_the_diagnostics(self):
        with mock.patch.dict(os.environ, {}, clear=True):
            careful = vortek_runtime._reserve_shortfall("ferrum-qwen:4b", 7000, "cuda_perf")
            windowed = vortek_runtime._reserve_shortfall("ferrum-qwen:4b", 7000, "windowed")
        self.assertEqual(careful - windowed, (3600 + 1000) - 2600)

    def test_the_diagnostic_estimate_uses_the_windowed_peak(self):
        estimates = {}
        for profile in ("cuda_perf", "windowed"):
            report = Machine(tts_mb=0, tts_decoder_profile=profile).res.snapshot()["reserve"]
            estimates[profile] = report["max_other_used_mb"]
        self.assertEqual(estimates["windowed"] - estimates["cuda_perf"], (3600 + 1000) - 2600)


class ConversationHistory(unittest.TestCase):
    def test_a_desktop_turn_counts_as_the_first_question(self):
        adapter = FakeAdapter()
        self.addCleanup(adapter.close)
        env = make_semantic_env(adapter, lambda messages: proposal(action="invoke", target_ref=target_aktion()))
        first = env["runtime"].run_turn(env["principal"], WISH)
        self.assertEqual(first["status"], "completed", first.get("text"))
        remembered = [c.get("first_question") for c in env["runtime"]._sessions.values()]
        self.assertEqual(remembered, [WISH])


if __name__ == "__main__":
    unittest.main()
