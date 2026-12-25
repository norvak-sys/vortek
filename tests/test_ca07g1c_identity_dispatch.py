"""CA07-G1-C: Strict Identity, Dispatch und Cancel (synthetisches Loopback-Gateway)."""

from __future__ import annotations

if __name__ == "__main__":
    import _isolate  # noqa: F401,E402 - direkter Aufruf: Profilisolation
import json
import threading
import unittest
from types import SimpleNamespace

from tests.ca07g1c_support import Env, new_id, wait_for
from evolution_platform.vortek.runtime import LiveConversationRuntime


class _Base(unittest.TestCase):
    provisioned = True

    def setUp(self) -> None:
        self.env = Env()
        self.addCleanup(self.env.close)
        self.gw = self.env.gateway
        if self.provisioned:
            self.env.release()

    def assert_quarantined(self, *reasons: str) -> None:
        self.assertTrue(self.env.gate.is_quarantined())
        for reason in reasons:
            self.assertIn(reason, self.env.reasons())
        before = len(self.gw.ask_requests)
        self.gw.mode = "ok"
        status, _ = self.env.ask()
        self.assertEqual(status, 429)
        self.assertEqual(len(self.gw.ask_requests), before, "gesperrt heisst: nichts senden")

    def assert_open(self) -> None:
        self.assertFalse(self.env.gate.is_quarantined(), self.env.reasons())
        self.assertEqual(self.env.lc.status()["inflight"], 0)


class TestProvisioning(_Base):
    provisioned = False

    def test_h_f06_07_first_start_is_quarantined_until_t4(self) -> None:
        self.assertIn("lifecycle_state_missing", self.env.reasons())
        self.assertEqual(self.env.ask()[0], 429)
        self.assertEqual(self.gw.ask_requests, [])
        self.assertFalse(any(p.exists() for p in self.env.slots()))
        self.env.release()
        self.assertTrue(all(p.exists() for p in self.env.slots()))
        self.assertEqual(self.env.ask()[0], 200)

    def test_g18_platform_probes_never_spawn(self) -> None:
        self.env.release()
        self.env.store.runtime.probe_gateway_and_jarvis()
        self.assertIn("/v1/jarvis/status?probe=1", self.gw.paths)
        self.assertEqual(self.gw.spawns, 0)
        self.assertNotIn("/v1/jarvis/status", self.gw.paths)
        self.assertNotIn("/v1/jarvis/telemetry", self.gw.paths)
        self.assertNotIn("/v1/jarvis/diagnostics", self.gw.paths)


class TestStrictIdentity(_Base):
    def test_p01_normal_turn(self) -> None:
        status, res = self.env.ask()
        self.assertEqual((status, res["ok"]), (200, True))
        self.assert_open()
        self.assertEqual(self.env.body()["witness"], {"gw": self.gw.gw, "jv": self.gw.jv, "ask_seq_last": 1})
        self.assertEqual(self.env.ask()[0], 200)

    def test_p01_chunked_http11_stream_as_sent_by_axum(self) -> None:
        self.gw.chunked = True
        status, res = self.env.ask()
        self.assertEqual(status, 200, res)
        self.assert_open()

    def test_p07_missing_identity_no_legacy_fallback(self) -> None:
        self.gw.mode = "no_ids"
        self.assertNotEqual(self.env.ask()[0], 200)
        self.assert_quarantined("backend_end_unconfirmed")

    def test_p08_invalid_identity_values(self) -> None:
        cases = [
            {"gatewayInstanceId": "A" * 32}, {"gatewayInstanceId": "a" * 31}, {"gatewayInstanceId": None},
            {"jarvisInstanceId": None}, {"jarvisInstanceId": 7}, {"jarvisInstanceId": ["a" * 32]},
            {"turn": True}, {"turn": 0}, {"turn": 2 ** 32}, {"askSeq": "1"}, {"askSeq": 1.0},
        ]
        for case in cases:
            with self.subTest(case=case):
                env = Env()
                self.addCleanup(env.close)
                env.release()
                env.gateway.mode = "ref:" + json.dumps(case)
                self.assertNotEqual(env.ask()[0], 200)
                self.assertIn("backend_end_unconfirmed", env.reasons())

    def test_p09_conflicting_identity_in_stream(self) -> None:
        self.gw.mode = "conflict"
        self.assertNotEqual(self.env.ask()[0], 200)
        self.assert_quarantined("backend_end_unconfirmed")

    def test_h_f02_16_foreign_gateway_id_in_late_event(self) -> None:
        self.gw.mode = "late_foreign"
        self.assertNotEqual(self.env.ask()[0], 200)
        self.assert_quarantined("backend_end_unconfirmed")

    def test_h_f02_07_ask_seq_jump_is_foreign_inference(self) -> None:
        self.gw.mode = "skip_seq"
        self.assertNotEqual(self.env.ask()[0], 200)
        self.assert_quarantined("foreign_inference_suspected")

    def test_r08_foreign_asks_before_dispatch(self) -> None:
        self.gw.asks += 1
        self.assertEqual(self.env.ask()[0], 503)
        self.assertEqual(self.gw.ask_requests, [])
        self.assert_quarantined("foreign_inference_suspected")

    def test_r09_unchanged_witness_is_quiet(self) -> None:
        self.env.restart()
        self.assertEqual(self.env.ask()[0], 200)
        self.assert_open()

    def test_p10_downgrade_to_legacy_mode(self) -> None:
        self.gw.identity_mode = "legacy"
        self.assertEqual(self.env.ask()[0], 503)
        self.assertEqual(self.gw.ask_requests, [])
        self.gw.identity_mode = "strict"
        self.assert_quarantined("identity_downgrade_detected")

    def test_p11_h_f02_12_capability_missing(self) -> None:
        for caps in ([], ["identity.v1"], ["probe.nospawn"]):
            with self.subTest(caps=caps):
                env = Env()
                self.addCleanup(env.close)
                env.release()
                env.gateway.capabilities = caps
                self.assertEqual(env.ask()[0], 503)
                self.assertIn("identity_unsupported", env.reasons())
                self.assertEqual(env.gateway.ask_requests, [])

    def test_identity_mode_field_must_be_explicit_strict(self) -> None:
        for value in ("<absent>", "STRICT", True):
            with self.subTest(value=value):
                env = Env()
                self.addCleanup(env.close)
                env.release()
                env.gateway.caps_patch = {"identityMode": value}
                self.assertEqual(env.ask()[0], 503)
                self.assertIn("identity_invalid", env.reasons())

    def test_status_and_capabilities_ids_must_agree(self) -> None:
        self.gw.probe_patch = {"gatewayInstanceId": new_id()}
        self.assertEqual(self.env.ask()[0], 503)
        self.gw.probe_patch = {}
        self.assert_quarantined("identity_conflict")

    def test_h_f02_03_04_malformed_witness(self) -> None:
        for value in ("<absent>", -1, True, 1.5, "0"):
            with self.subTest(value=value):
                env = Env()
                self.addCleanup(env.close)
                env.release()
                env.gateway.probe_patch = {"asksStarted": value}
                self.assertEqual(env.ask()[0], 503)
                self.assertIn("witness_malformed", env.reasons())

    def test_config_identity_mode_is_validated(self) -> None:
        with self.assertRaises(ValueError):
            self.env.start(mode="auto")


class TestWitnessAfterRestart(_Base):
    def setUp(self) -> None:
        super().setUp()
        self.assertEqual(self.env.ask()[0], 200)

    def _restart_and_ask(self) -> int:
        self.env.restart()
        return self.env.ask()[0]

    def test_p05_h_f02_01_14_gateway_restart(self) -> None:
        self.gw.restart_gateway()
        self.assertEqual(self._restart_and_ask(), 429)
        self.assert_quarantined("witness_discontinuity")

    def test_p06_h_f02_11_jarvis_restart(self) -> None:
        self.gw.jv = new_id()
        self.assertEqual(self._restart_and_ask(), 429)
        self.assert_quarantined("witness_discontinuity_jarvis")

    def test_h_f02_06_regressed_counter(self) -> None:
        self.gw.asks = 0
        self.assertEqual(self._restart_and_ask(), 429)
        self.assert_quarantined("witness_regressed")

    def test_h_f02_02_r11_unreachable_is_pending_not_time_opened(self) -> None:
        self.gw.down = True
        self.assertEqual(self._restart_and_ask(), 429)
        self.assertFalse(self.env.gate.is_quarantined())
        self.assertTrue(self.env.lc.witness_pending)
        self.env.clock.now += 86_400
        self.assertEqual(self.env.ask()[0], 429)
        self.gw.down = False
        self.env.clock.now += 5
        self.assertEqual(self.env.ask()[0], 200)

    def test_h_f02_05_witness_missing(self) -> None:
        lc = self.env.lc
        lc.witness = None
        lc._persist(clean=False)
        self.env.restart(clean=False)
        self.assertIn("witness_missing", self.env.reasons())


class TestDispatchEvidence(_Base):
    def test_p13_a18_attested_not_sent_keeps_open(self) -> None:
        for consumed in (0, 1):
            with self.subTest(consumed=consumed):
                self.gw.consume_on_reject = consumed
                self.gw.mode = "error:{}"
                self.assertNotEqual(self.env.ask()[0], 200)
                self.assert_open()
                self.gw.consume_on_reject = 0
                self.gw.mode = "ok"
                self.assertEqual(self.env.ask()[0], 200)

    def test_attested_not_sent_as_http_error(self) -> None:
        self.gw.mode = "http_429:not_sent"
        self.assertEqual(self.env.ask()[0], 503)
        self.assert_open()

    def test_not_sent_with_two_consumed_sequences_is_foreign(self) -> None:
        self.gw.consume_on_reject = 2
        self.gw.mode = "error:{}"
        self.env.ask()
        self.assert_quarantined("foreign_inference_suspected")

    def test_p14_a17_contradictory_or_missing_evidence(self) -> None:
        cases = [
            'error:{"dispatched":true}', 'error:{"dispatched":"<absent>"}',
            'error:{"dispatchEvidence":"<absent>"}', 'error:{"dispatchEvidence":"maybe"}',
            'error:{"dispatchEvidence":"rejected_by_child"}', 'error:{"turnRef":"<absent>"}',
            "http_503:none", "http_401:unknown", "error_unknown", "rejected_by_child", "error_late_not_sent",
        ]
        for mode in cases:
            with self.subTest(mode=mode):
                env = Env()
                self.addCleanup(env.close)
                env.release()
                env.gateway.mode = mode
                self.assertNotEqual(env.ask()[0], 200)
                self.assertIn("backend_end_unconfirmed", env.reasons())

    def test_a19_transport_and_stream_failures(self) -> None:
        for mode in ("drop_before_response", "eof", "malformed", "unknown_event"):
            with self.subTest(mode=mode):
                env = Env()
                self.addCleanup(env.close)
                env.release()
                env.gateway.mode = mode
                self.assertNotEqual(env.ask()[0], 200)
                self.assertIn("backend_end_unconfirmed", env.reasons())
                self.assertEqual(len(env.gateway.ask_requests), 1, "kein Retry")

    def test_connect_failure_is_not_sent(self) -> None:
        self.env.lc.precheck = lambda: True
        self.env.store.runtime.gateway_port = 1
        self.assertNotEqual(self.env.ask()[0], 200)
        self.assert_open()

    def test_smalltalk_without_turn_ref(self) -> None:
        self.gw.mode = "smalltalk"
        status, _ = self.env.ask("Hallo")
        self.assertEqual(status, 200)
        self.assert_open()
        self.assertEqual(self.env.body()["witness"]["ask_seq_last"], 0)

    def test_empty_prompt_and_pre_cancel_are_not_sent(self) -> None:
        self.assertEqual(self.env.ask("   ")[0], 400)
        cancelled = threading.Event()
        cancelled.set()
        self.env.ask(cancel_event=cancelled)
        self.assert_open()
        self.assertEqual(self.gw.ask_requests, [])

    def test_ungated_ask_is_refused(self) -> None:
        status, _ = self.env.store.ask_jarvis(prompt="x")
        self.assertEqual(status, 503)
        self.assertEqual(self.gw.ask_requests, [])


class TestCancel(_Base):
    def _ask_and_cancel(self):
        cancel = threading.Event()
        box: dict = {}
        self.gw.mode = "slow"
        thread = threading.Thread(target=lambda: box.update(r=self.env.ask(cancel_event=cancel)), daemon=True)
        thread.start()
        self.assertTrue(wait_for(lambda: self.env.lc._inflight and self.env.lc._inflight[0]["turn_ref"]))
        cancel.set()
        thread.join(8)
        self.assertFalse(thread.is_alive())
        return box["r"]

    def test_p02_cancel_sends_full_triple_and_t2_never_releases(self) -> None:
        self._ask_and_cancel()
        self.assertEqual(
            self.gw.cancel_requests,
            [{"target": 1, "gatewayInstanceId": self.gw.gw, "jarvisInstanceId": self.gw.jv}],
        )
        self.assertEqual(self.env.lc.status()["inflight"], 1)
        self.assert_quarantined("backend_end_unconfirmed")

    def test_p21_p23_neither_idle_status_nor_time_releases(self) -> None:
        self._ask_and_cancel()
        self.env.clock.now += 86_400
        self.assertFalse(self.env.gate.try_acquire())
        with self.assertRaises(RuntimeError):
            self.env.gate.clear_quarantine()
        self.assert_quarantined("backend_end_unconfirmed")

    def test_p03_retries_only_on_transport_failure_same_triple(self) -> None:
        self.gw.cancel_mode = "drop"
        self._ask_and_cancel()
        self.assertEqual(len(self.gw.cancel_requests), 3)
        self.assertEqual(len({json.dumps(c, sort_keys=True) for c in self.gw.cancel_requests}), 1)

    def test_ack_timeout_is_not_retried_and_not_a_release(self) -> None:
        self.gw.cancel_mode = "ack_timeout"
        self._ask_and_cancel()
        self.assertEqual(len(self.gw.cancel_requests), 1)
        self.assert_quarantined("backend_end_unconfirmed")

    def test_p04_gateway_restart_between_retries(self) -> None:
        self.gw.cancel_mode = "restart_then_drop"
        first = self.gw.gw
        self._ask_and_cancel()
        self.assertEqual(len(self.gw.cancel_requests), 2)
        self.assertEqual({c["gatewayInstanceId"] for c in self.gw.cancel_requests}, {first})
        self.assert_quarantined("backend_end_unconfirmed")


class TestGateLayer(_Base):
    def test_p21_m06_gate_itself_never_recovers_on_t2(self) -> None:
        self.env.gate.set_recovery_probe(lambda reports: True)   # "status idle" sagt ja
        self.env.gate.quarantine("backend_end_unconfirmed")
        self.env.clock.now += 86_400
        self.assertFalse(self.env.gate._try_recover())
        self.assertTrue(self.env.gate.is_quarantined())


class TestBrainPath(_Base):
    """Direkter Ollama-Pfad: dasselbe Gate, `done` nur bei regulaerer Antwort."""

    def _guarded(self, fn) -> None:
        import time

        # Die Aktionsschicht braucht einen AD04-Trust-State; der Zulassungspfad selbst nicht.
        runtime = SimpleNamespace(_inference_gate=self.env.gate, _monotonic=time.monotonic)
        calls = []
        try:
            LiveConversationRuntime._guarded_call(
                runtime, lambda: (calls.append(1), fn())[1], cancel_event=None,
                deadline_mono=time.monotonic() + 3, label="brain")
        except Exception:  # noqa: BLE001
            pass
        self.assertTrue(wait_for(lambda: calls), "Brain-Aufruf wurde nicht zugelassen")
        self.assertTrue(wait_for(lambda: self.env.gate.active_workers == 0))

    def test_success_and_complete_but_invalid_answer_are_done(self) -> None:
        from evolution_platform.vortek.brain_provider import BrainProposalInvalidError

        self._guarded(lambda: {"ok": True})
        self.assert_open()

        def invalid():
            raise BrainProposalInvalidError("x")

        self._guarded(invalid)
        self.assert_open()

    def test_timeout_is_unconfirmed(self) -> None:
        from evolution_platform.vortek.brain_provider import BrainTimeoutError

        def slow():
            raise BrainTimeoutError("t")

        self._guarded(slow)
        self.assert_quarantined("backend_end_unconfirmed")


if __name__ == "__main__":
    unittest.main()
