"""CA06 admission closure: which refusals release the inference gate, and which never do.

Scripted loopback gateway, real platform store and real InferenceGate. Every negative case
must leave the gate quarantined and keep the follow-up request away from the backend.
"""

from __future__ import annotations

if __name__ == "__main__":
    import _isolate  # noqa: F401,E402 - direkter Aufruf: Profilisolation
import hashlib
import json
import tempfile
import threading
import time
import unittest
from unittest import mock

from evolution_platform import server
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

from tests.ca07g1c_support import offline_runtime
from evolution_platform.server import PlatformStateStore
from evolution_platform.vortek import gateway_strict
from scripts import vortek_runtime as launcher

GW, JV, OTHER = "a" * 32, "b" * 32, "c" * 32
REF = {"gatewayInstanceId": GW, "jarvisInstanceId": JV, "turn": 7, "askSeq": 4}


def admission(**change):
    return ("assistant.state", {"state": "thinking", "phase": "ACCEPTED", "admission": {**REF, **change}})


def refusal(code="jarvis_denied", evidence="rejected_by_child", ref=None, **change):
    return ("assistant.error", {"code": code, "message": "x", "dispatched": True,
                                "dispatchEvidence": evidence, "turnRef": {**REF, **(ref or {})}, **change})


START = ("assistant.state", {"state": "thinking", "turn": 7, "turnRef": REF})
DELTA = ("assistant.delta", {"text": "Hal", "turn": 7, "turnRef": REF})
DONE = ("assistant.done", {"text": "Antwort", "turn": 7, "turnRef": REF})
NORMAL = [admission(), START, DONE]


def follow_up(ask_number):
    """A regular answer for the n-th request of this gateway."""
    ref = {**REF, "turn": 6 + ask_number, "askSeq": 3 + ask_number}
    return [admission(turn=ref["turn"], askSeq=ref["askSeq"]),
            ("assistant.state", {"state": "thinking", "turn": ref["turn"], "turnRef": ref}),
            ("assistant.done", {"text": "Antwort", "turn": ref["turn"], "turnRef": ref})]

# name -> events of the first request
NEGATIVE = {
    "evidence_unknown": [admission(), refusal(evidence="unknown")],
    "provenance_unverified_gateway_stays_unknown": [admission(), refusal(code="privacy_denied", evidence="unknown")],
    "no_admission_reference": [refusal()],
    "foreign_gateway_in_error": [admission(), refusal(ref={"gatewayInstanceId": OTHER})],
    "foreign_jarvis_in_error": [admission(), refusal(ref={"jarvisInstanceId": OTHER})],
    "foreign_gateway_admitted": [admission(gatewayInstanceId=OTHER), refusal(ref={"gatewayInstanceId": OTHER})],
    "foreign_jarvis_admitted": [admission(jarvisInstanceId=OTHER), refusal(ref={"jarvisInstanceId": OTHER})],
    "other_ask_seq": [admission(), refusal(ref={"askSeq": 3})],
    "other_turn": [admission(), refusal(ref={"turn": 8})],
    "ask_seq_never_counted": [admission(askSeq=9), refusal(ref={"askSeq": 9})],
    "boolean_turn": [admission(), refusal(ref={"turn": True})],
    "late_admission": [refusal(), admission()],
    "double_admission": [admission(), admission(), refusal()],
    "duplicate_refusal": [admission(), refusal(), refusal()],
    "refusal_then_done": [admission(), refusal(), DONE],
    "done_then_refusal": [admission(), DONE, refusal()],
    "done_then_done": [admission(), DONE, DONE],
    "refusal_after_start": [admission(), START, refusal()],
    "refusal_after_delta": [admission(), DELTA, refusal()],
    "other_error_code": [admission(), refusal(code="jarvis_error")],
    "not_dispatched_flag_contradicts": [admission(), refusal(dispatched=False)],
    "stream_ends_without_terminal": [admission()],
    # The gateway doubts its own evidence: no proof that nothing started.
    "uncertain_refusal": [admission(), refusal(uncertain=True)],
    "uncertain_privacy_refusal": [admission(), refusal(code="privacy_denied", uncertain=True)],
}
HOLD = gateway_strict._DRAIN_AFTER_CANCEL_S + 1.0   # longer than the read window after a terminal


class _Gateway:
    def __init__(self) -> None:
        self.plans: list = []
        self.asks = 0
        self.headers: list = []
        self.active = None
        self.strict = False
        self.recoverable = False   # True: the status answers like an idle gateway, so legacy recovery can work
        outer = self

        class Handler(BaseHTTPRequestHandler):
            def log_message(self, *args) -> None:
                return

            def _json(self, data) -> None:
                raw = json.dumps({"data": data}).encode()
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(raw)))
                self.end_headers()
                self.wfile.write(raw)

            def do_GET(self) -> None:
                if self.path.startswith("/v1/capabilities"):
                    self._json({"capabilities": [gateway_strict.CAP_IDENTITY, gateway_strict.CAP_NOSPAWN],
                                "identityMode": "strict", "gatewayInstanceId": GW, "asksStarted": 3 + outer.asks})
                elif self.path.startswith("/v1/diagnostics"):
                    self._json({"uptimeMs": int(time.monotonic() * 1000)})
                else:
                    probe = {"fields": {"active": outer.active, "connected": True, "state": "ready"}} if outer.recoverable else {}
                    self._json({**probe, "active": outer.active, "gatewayInstanceId": GW, "jarvisInstanceId": JV,
                                "identityMode": "strict" if outer.strict else "legacy",
                                "asksStarted": 3 + outer.asks})

            def do_POST(self) -> None:
                self.rfile.read(int(self.headers["Content-Length"]))
                if not self.path.startswith("/v1/jarvis/ask"):   # cancel is not an inference request
                    self._json({"cancelled": True})
                    return
                outer.asks += 1
                outer.headers.append(self.headers.get("X-Ferrum-Admission"))
                events = outer.plans.pop(0) if outer.plans else follow_up(outer.asks)
                self.send_response(200)
                self.send_header("Content-Type", "text/event-stream")
                self.send_header("Connection", "close")
                self.end_headers()
                for kind, data in events:
                    if kind == "hold":   # terminal sent, stream stays open
                        time.sleep(data)
                        continue
                    if kind == "drip":   # keep-alives only, so the socket timeout never fires
                        until = time.monotonic() + data
                        try:
                            while time.monotonic() < until:
                                self.wfile.write(b": keepalive\n\n")
                                self.wfile.flush()
                                time.sleep(0.25)
                        except OSError:
                            break
                        continue
                    self.wfile.write(f"data: {json.dumps({'type': kind, 'data': data})}\n\n".encode())
                    self.wfile.flush()
                self.close_connection = True

        self.server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.server.daemon_threads = True
        threading.Thread(target=self.server.serve_forever, kwargs={"poll_interval": 0.02}, daemon=True).start()

    def close(self) -> None:
        self.server.shutdown()
        self.server.server_close()


class TestRefusalAdmission(unittest.TestCase):
    identity = "legacy"

    def run_first(self, events, timeout_s=5.0):
        gateway = _Gateway()
        self.addCleanup(gateway.close)
        gateway.plans = [events]
        gateway.strict = self.identity == "strict"
        gateway.recoverable = getattr(self, "recoverable", False)
        folder = tempfile.TemporaryDirectory(ignore_cleanup_errors=True)
        self.addCleanup(folder.cleanup)
        rc, rt = offline_runtime(gateway.server.server_port)
        store = PlatformStateStore(resource_coordinator=rc, runtime_manager=rt, identity_mode=self.identity,
                                   lifecycle_dir=Path(folder.name) / "State",
                                   lifecycle_audit_path=Path(folder.name) / "Audit" / "l.jsonl")
        if gateway.strict:   # first start is quarantined; operator release as in the product
            ch = store.lifecycle_operator_action("challenge", {"purpose": "release"})
            store.lifecycle_operator_action("release", {k: ch[k] for k in ("challengeId", "epoch", "digest")})
            self.assertFalse(store.inference_gate.is_quarantined())
        first = self.ask(store, "x", timeout_s)
        second = self.ask(store, "y", timeout_s)
        return store, gateway, first, second

    text_path = False

    def ask(self, store, prompt, timeout_s=5.0):
        cancel = {} if self.text_path else {"cancel_event": threading.Event()}
        return store.ask_jarvis_gated(prompt=prompt, timeout_s=timeout_s, **cancel)

    def test_proven_refusal_releases_both_codes(self) -> None:
        for code in ("jarvis_denied", "privacy_denied"):
            with self.subTest(code):
                store, gateway, first, second = self.run_first([admission(), refusal(code=code)])
                self.assertEqual(first[1].get("detail"), code, first)
                # Die Ablehnung durch JARVIS ist eine eigene Antwort, kein "Gateway nicht erreichbar".
                self.assertEqual((first[0], first[1].get("error")), (403, code))
                self.assertFalse(store.inference_gate.is_quarantined())
                self.assertEqual((second[0], gateway.asks), (200, 2))
                self.assertEqual(gateway.headers, ["1", "1"])

    def test_pre_inference_telemetry_fault_releases_gate(self) -> None:
        if self.identity == "strict":
            self.skipTest("Strict-Pfad bleibt absichtlich streng; RD03-Fix nur im Legacy-Stream")
        # RD03: reiner JARVIS-Telemetriefehler (kein Start, kein Delta, keine Turn-ID,
        # Fehlerreferenz == belegte Admission, retryable) beweist: kein Modellaufruf.
        events = [admission(), refusal(code="telemetry_unavailable", evidence="unknown", retryable=True)]
        store, gateway, first, second = self.run_first(events)
        self.assertNotEqual(first[0], 200, first)
        self.assertFalse(store.inference_gate.is_quarantined())
        self.assertEqual((second[0], gateway.asks), (200, 2))

    def test_telemetry_fault_without_pre_inference_proof_stays_quarantined(self) -> None:
        cases = {
            "after_start": [admission(), START, refusal(code="telemetry_unavailable", evidence="unknown", retryable=True)],
            "after_delta": [admission(), DELTA, refusal(code="telemetry_unavailable", evidence="unknown", retryable=True)],
            "no_admission": [refusal(code="telemetry_unavailable", evidence="unknown", retryable=True)],
            "not_retryable": [admission(), refusal(code="telemetry_unavailable", evidence="unknown", retryable=False)],
            "uncertain": [admission(), refusal(code="telemetry_unavailable", evidence="unknown", retryable=True, uncertain=True)],
            "wrong_ref": [admission(), refusal(code="telemetry_unavailable", evidence="unknown", retryable=True, ref={"turn": 8})],
            "wrong_evidence": [admission(), refusal(code="telemetry_unavailable", evidence="rejected_by_child", retryable=True)],
            "missing_dispatched": [admission(), ("assistant.error", {"code": "telemetry_unavailable", "message": "x",
                                                                  "dispatchEvidence": "unknown", "turnRef": REF, "retryable": True})],
            "missing_evidence": [admission(), ("assistant.error", {"code": "telemetry_unavailable", "message": "x",
                                                                  "dispatched": True, "turnRef": REF, "retryable": True})],
            "missing_ref": [admission(), ("assistant.error", {"code": "telemetry_unavailable", "message": "x",
                                                             "dispatched": True, "dispatchEvidence": "unknown", "retryable": True})],
        }
        for name, events in cases.items():
            with self.subTest(name):
                store, gateway, _first, second = self.run_first(events)
                self.assertTrue(store.inference_gate.is_quarantined(), name)
                self.assertEqual(gateway.asks, 1, f"{name}: follow-up reached the backend")
                self.assertNotEqual(second[0], 200, name)

    def test_every_doubtful_outcome_stays_quarantined(self) -> None:
        for name, events in NEGATIVE.items():
            with self.subTest(name):
                store, gateway, _first, second = self.run_first(events)
                self.assertTrue(store.inference_gate.is_quarantined(), name)
                self.assertEqual(gateway.asks, 1, f"{name}: follow-up reached the backend")
                self.assertNotEqual(second[0], 200, name)

    def test_started_inference_without_confirmed_end_stays_quarantined(self) -> None:
        gateway_error = ("assistant.error", {"code": "jarvis_error", "message": "x", "turn": 7})
        original = _Gateway.__init__

        def still_active(this):
            original(this)
            this.active = 7

        _Gateway.__init__ = still_active
        self.addCleanup(setattr, _Gateway, "__init__", original)
        store, gateway, _first, _second = self.run_first([admission(), START, gateway_error])
        self.assertTrue(store.inference_gate.is_quarantined())
        self.assertEqual(gateway.asks, 1)


class TestRefusalAdmissionStrict(TestRefusalAdmission):
    identity = "strict"

    def test_terminal_without_observed_stream_end_is_unknown(self) -> None:
        for name, terminal in (("done", DONE), ("refusal", refusal())):
            with self.subTest(name):
                events = [admission(), terminal, ("hold", HOLD)]
                store, gateway, first, second = self.run_first(events)
                self.assertNotEqual(first[0], 200, first)
                self.assertTrue(store.inference_gate.is_quarantined())
                self.assertEqual(gateway.asks, 1, "follow-up reached the backend")
                self.assertNotEqual(second[0], 200)

    def test_stream_end_inside_the_window_still_releases(self) -> None:
        for name, terminal in (("done", DONE), ("refusal", refusal())):
            with self.subTest(name):
                store, gateway, _first, second = self.run_first([admission(), terminal, ("hold", 0.5)])
                self.assertFalse(store.inference_gate.is_quarantined())
                self.assertEqual((second[0], gateway.asks), (200, 2))


class TestLegacyStreamEnd(unittest.TestCase):
    """Legacy counts a stored `assistant.done` only if the stream was seen to end."""

    identity = "legacy"
    recoverable = True   # quarantine must hold even against an idle gateway
    run_first = TestRefusalAdmission.run_first
    ask = TestRefusalAdmission.ask
    text_path = False

    def observe(self, events, timeout_s):
        seen: list = []
        real = server._gateway_stream_ask

        def spy(*args, **kwargs):
            seen.append(args[-1])
            return real(*args, **kwargs)

        with mock.patch.object(server, "_gateway_stream_ask", spy):
            store, gateway, first, second = self.run_first(events, timeout_s)
        return store, gateway, first, second, seen[0]

    def assert_unconfirmed(self, events, timeout_s, cause):
        store, gateway, first, second, tele = self.observe(events, timeout_s)
        self.assertEqual(tele["backend_end_confirmed"], False, (cause, tele))
        self.assertEqual(tele["backend_state"], "stream_end_unobserved", tele)
        self.assertTrue(store.inference_gate.is_quarantined(), cause)
        self.assertEqual(gateway.asks, 1, f"{cause}: follow-up reached the backend")
        self.assertNotEqual(first[0], 200, first)
        self.assertNotEqual(second[0], 200, second)

    def test_done_then_silent_open_stream_is_unconfirmed(self) -> None:
        # transport_exc: the socket read times out while the stream stays open
        self.assert_unconfirmed([admission(), DONE, ("hold", 3.0)], 1.0, "transport_exc")

    def test_done_then_stream_open_until_hard_cap_is_unconfirmed(self) -> None:
        # stream_hard_cap: keep-alives prevent the socket timeout, the hard cap (30 s + timeout) ends it
        self.assert_unconfirmed([admission(), DONE, ("drip", 34.0)], 1.0, "stream_hard_cap")

    def test_done_then_regular_end_releases(self) -> None:
        store, gateway, first, second, tele = self.observe([admission(), DONE], 1.0)
        self.assertEqual((tele["backend_end_confirmed"], tele["backend_state"]), (True, "done_received"))
        self.assertFalse(store.inference_gate.is_quarantined())
        self.assertEqual((first[0], second[0], gateway.asks), (200, 200, 2))


# A terminal contradiction, or a refusal ("no model was called") after start or delta.
CONTRADICTIONS = {
    **{name: NEGATIVE[name] for name in (
        "done_then_done", "done_then_refusal", "refusal_then_done", "refusal_after_start", "refusal_after_delta")},
    "claimed_privacy_refusal_after_start": [admission(), START, refusal(code="privacy_denied")],
    "denied_after_start_without_claim": [admission(), START, refusal(evidence="unknown")],
}


def backend_error(code, **change):
    return ("assistant.error", {"code": code, "message": "x", "turn": 7, **change})


class TestLegacyContradictionRecovery(unittest.TestCase):
    """A contradiction stays locked even if the gateway answers like an idle one."""

    identity = "legacy"
    recoverable = True
    text_path = False
    run_first = TestRefusalAdmission.run_first
    ask = TestRefusalAdmission.ask

    def test_idle_gateway_never_releases_a_contradiction(self) -> None:
        for name, events in CONTRADICTIONS.items():
            with self.subTest(name):
                store, gateway, first, second = self.run_first(events)
                gate = store.inference_gate
                self.assertTrue(gate.is_quarantined(), name)
                self.assertEqual(gateway.asks, 1, f"{name}: follow-up reached the backend")
                self.assertNotEqual(first[0], 200, first)
                self.assertNotEqual(second[0], 200, second)
                epoch = gate.quarantine_epoch
                time.sleep(gate.RECOVERY_MIN_INTERVAL_S + 0.1)   # the next attempt may probe again
                third = self.ask(store, "z")
                self.assertNotEqual(third[0], 200, third)
                self.assertEqual((gate.is_quarantined(), gate.quarantine_epoch, gate.recoveries, gateway.asks),
                                 (True, epoch, 0, 1), name)

    def test_missing_stream_end_stays_locked(self) -> None:
        store, gateway, first, _second = self.run_first([admission(), DONE, ("hold", 3.0)], 1.0)
        self.assertTrue(store.inference_gate.is_quarantined())
        self.assertEqual(gateway.asks, 1, "follow-up reached the backend")
        self.assertNotEqual(first[0], 200, first)

    def test_regular_backend_errors_after_start_stay_recoverable(self) -> None:
        # `privacy_denied` may follow start (provider pre-check) as long as it does not claim "no inference".
        for name, error in (("jarvis_error", backend_error("jarvis_error")),
                            ("privacy_denied", backend_error("privacy_denied", dispatchEvidence="unknown"))):
            with self.subTest(name):
                store, gateway, _first, second = self.run_first([admission(), START, error])
                self.assertFalse(store.inference_gate.is_quarantined(), name)
                self.assertEqual((second[0], gateway.asks), (200, 2), second)

    def test_regular_answer_and_proven_refusal_release(self) -> None:
        for name, events, first_status in (("done", [admission(), START, DONE], 200),
                                           ("refusal", [admission(), refusal()], 403)):
            with self.subTest(name):
                store, gateway, first, second = self.run_first(events)
                self.assertFalse(store.inference_gate.is_quarantined(), name)
                self.assertEqual((first[0], second[0], gateway.asks), (first_status, 200, 2))


class TestLegacyTextPathRecovery(TestLegacyContradictionRecovery):
    """The same invariants for the text route, which passes no cancel event."""

    text_path = True


class TestJarvisReference(unittest.TestCase):
    """The expected hash comes from the integration state, never from files next to the binary."""

    def foreign_pair(self) -> Path:
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        binary = Path(folder.name) / "ferrum-jarvis.exe"
        binary.write_bytes(b"built from other sources")
        manifest = {"schema": "vortek.jarvis-build.v1", "sha256": hashlib.sha256(binary.read_bytes()).hexdigest()}
        binary.with_suffix(".manifest.json").write_text(json.dumps(manifest), encoding="utf-8")
        return binary

    def test_matching_foreign_pair_is_not_adopted(self) -> None:
        binary = self.foreign_pair()
        with mock.patch.object(launcher, "JARVIS_REFERENCE_SHA256", "1" * 64):
            self.assertEqual(launcher._jarvis_reference_env(binary), {"FERRUM_JARVIS_SHA256": "1" * 64})

    def test_missing_reference_disables_the_evidence(self) -> None:
        with mock.patch.object(launcher, "JARVIS_REFERENCE_SHA256", None):
            self.assertEqual(launcher._jarvis_reference_env(self.foreign_pair()), {})


if __name__ == "__main__":
    unittest.main()
