"""CA07-G1-C-HF01: Regressionen zu den Findings des unabhaengigen G1-CR-Reviews.

Nur synthetisch: Loopback-Fixtures und Temp-Verzeichnisse.
`test_normal_release_attests_published_state` stammt unveraendert in seinen Assertions aus
Research/CA07-G1-CR/test_release_state_hash.py (Autor: Schnurzel, unabhaengiger Review);
urspruengliche Evidence FAIL: Research/CA07-G1-CR/attestation.log.
"""

from __future__ import annotations

if __name__ == "__main__":
    import _isolate  # noqa: F401,E402 - direkter Aufruf: Profilisolation
import http.client
import json
import tempfile
import threading
import time
import unittest
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from types import SimpleNamespace
from unittest import mock

from tests.ca07g1c_support import Crash, Env, wait_for
from evolution_platform.resource_coordinator import OllamaClient
from evolution_platform.vortek.audit import AuditError
from evolution_platform.vortek.brain_provider import OllamaLocalBrain
from evolution_platform.vortek.lifecycle import DispatchTicket, LifecycleError
from evolution_platform.vortek.lifecycle_store import (
    LifecycleAudit,
    LifecycleJournal,
    state_hash,
    verify_audit_binding,
    verify_sealed_for_legacy,
)
from evolution_platform.vortek.runtime import LiveConversationRuntime

CAPS = [{"capability_id": "c", "version": "1", "action_id": "system.read_status",
         "action_version": "0.1.0", "effect_class": "read_only", "risk_tier": 0}]


class _Base(unittest.TestCase):
    def setUp(self) -> None:
        self.env = Env()
        self.addCleanup(self.env.close)
        self.gw = self.env.gateway
        self.env.release()

    def assert_open(self) -> None:
        self.assertFalse(self.env.gate.is_quarantined(), self.env.reasons())
        self.assertEqual(self.env.lc._inflight, [])

    def ask_direct(self, ticket):
        return self.env.store.ask_jarvis(prompt="x", dispatch=ticket)[0]

    def make_quarantine(self) -> None:
        self.gw.mode = "eof"
        self.env.ask()
        self.gw.mode = "ok"
        self.assertTrue(self.env.gate.is_quarantined())


# ------------------------------------------------------------------ F01
class TestDispatchAuthorization(_Base):
    def test_second_logical_caller_cannot_use_the_admission(self) -> None:
        a = self.env.gate.try_acquire()
        self.assertTrue(a)
        self.assertFalse(self.env.gate.try_acquire())
        self.assertEqual(self.env.store.ask_jarvis(prompt="fremd")[0], 503)
        self.env.store.ask_jarvis(prompt="   ")   # fremde Leereingabe markiert nichts
        self.assertIsNone(a.outcome)
        self.assertEqual(a.state, "open")
        self.assertEqual(self.gw.ask_requests, [])
        self.assertEqual(self.ask_direct(a), 200)
        self.env.gate.release()
        self.assert_open()

    def test_stale_ticket_neither_sends_nor_touches_the_next_admission(self) -> None:
        a = self.env.gate.try_acquire()
        self.assertEqual(self.ask_direct(a), 200)
        self.env.gate.release()
        b = self.env.gate.try_acquire()
        self.assertFalse(a.consume())
        self.assertFalse(a.refuse())
        self.assertEqual(self.ask_direct(a), 503)
        self.assertEqual((b.state, b.outcome), ("open", None))
        self.assertEqual(len(self.gw.ask_requests), 1)
        self.assertEqual(self.ask_direct(b), 200)
        self.env.gate.release()
        self.assert_open()

    def test_self_made_ticket_is_never_granted(self) -> None:
        real = self.env.gate.try_acquire()
        forged = DispatchTicket(self.env.lc, {}, real.epoch)
        self.assertFalse(forged.consume(), "fremdes_ticket_autorisiert")
        self.assertEqual(self.ask_direct(forged), 503)
        self.assertEqual((real.state, self.gw.ask_requests), ("open", []))
        self.assertEqual(self.ask_direct(real), 200)
        self.env.gate.release()

    def test_reuse_sends_at_most_once(self) -> None:
        ticket = self.env.gate.try_acquire()
        self.assertEqual(self.ask_direct(ticket), 200)
        self.assertEqual(self.ask_direct(ticket), 503)
        self.assertEqual(len(self.gw.ask_requests), 1)
        self.env.gate.release()
        self.assert_open()

    def test_concurrent_consumers_get_exactly_one_grant(self) -> None:
        for _ in range(5):
            ticket = self.env.gate.try_acquire()
            barrier, grants = threading.Barrier(8), []

            def use():
                barrier.wait()
                grants.append(ticket.consume())

            threads = [threading.Thread(target=use) for _ in range(8)]
            for thread in threads:
                thread.start()
            for thread in threads:
                thread.join(5)
            self.assertEqual(sorted(grants), [False] * 7 + [True])
            self.env.gate.mark_outcome("done")
            self.env.gate.release()

    def test_epoch_change_voids_the_authorization(self) -> None:
        ticket = self.env.gate.try_acquire()
        self.env.gate.quarantine("synthetic_uncertainty")
        self.assertFalse(ticket.consume())
        self.assertEqual(self.ask_direct(ticket), 503)
        self.env.gate.release()
        self.assertEqual(self.gw.ask_requests, [])
        self.assertEqual(self.env.lc._inflight, [], "positiv nicht gesendet")
        self.assertEqual(self.env.reasons(), ["synthetic_uncertainty"])

    def _at_connect(self, action):
        real, port, done = http.client.HTTPConnection.connect, self.gw.port, []

        def connect(conn):
            real(conn)
            if conn.port == port and threading.current_thread().name == "vortek-gw-strict" and not done:
                done.append(1)
                action()

        return mock.patch.object(http.client.HTTPConnection, "connect", connect)

    def test_report_at_the_transport_boundary_stops_the_send(self) -> None:
        with self._at_connect(lambda: self.env.gate.quarantine("late_report")):
            status, _ = self.env.ask()
        self.assertEqual(self.gw.ask_requests, [])
        self.assertEqual(status, 503)
        self.assertEqual(self.env.lc._inflight, [])
        self.assertEqual(self.env.reasons(), ["late_report"])

    def test_cancel_at_the_transport_boundary_is_positive_non_dispatch(self) -> None:
        cancel = threading.Event()
        with self._at_connect(cancel.set):
            self.env.ask(cancel_event=cancel)
        self.assertEqual(self.gw.ask_requests, [])
        self.assert_open()


# ------------------------------------------------------------------ F02
class _Ollama:
    def __init__(self) -> None:
        self.requests: list[dict] = []
        self.status = 200
        outer = self

        class Handler(BaseHTTPRequestHandler):
            def log_message(self, *args) -> None:
                return

            def do_POST(self) -> None:
                outer.requests.append(json.loads(self.rfile.read(int(self.headers["Content-Length"]))))
                raw = json.dumps({"response": '{"intent": null}'}).encode()
                self.send_response(outer.status)
                self.send_header("Content-Length", str(len(raw)))
                self.end_headers()
                self.wfile.write(raw)

        self.server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.server.daemon_threads = True
        self.port = self.server.server_port
        threading.Thread(target=self.server.serve_forever, kwargs={"poll_interval": 0.02}, daemon=True).start()

    def close(self) -> None:
        self.server.shutdown()
        self.server.server_close()


class TestBrainTransportFence(_Base):
    def setUp(self) -> None:
        super().setUp()
        self.ollama = _Ollama()
        self.addCleanup(self.ollama.close)
        self.brain = OllamaLocalBrain(client=OllamaClient(f"http://127.0.0.1:{self.ollama.port}"),
                                      base_url=f"http://127.0.0.1:{self.ollama.port}", timeout_ms=3000)
        self.runtime = SimpleNamespace(_inference_gate=self.env.gate, _monotonic=time.monotonic,
                                       _provider=self.brain)
        self.cancel = threading.Event()

    def call(self, times: int = 1):
        def fn(dispatch):
            args = ("Wie warm ist es?", CAPS, [], {})
            for _ in range(times - 1):
                LiveConversationRuntime._call_provider(self.runtime, "propose_context", args, dispatch, self.cancel)
            return LiveConversationRuntime._call_provider(
                self.runtime, "propose_context", args, dispatch, self.cancel)

        try:
            LiveConversationRuntime._guarded_call(
                self.runtime, fn, cancel_event=self.cancel, deadline_mono=time.monotonic() + 5,
                label="brain", pass_dispatch=True)
            result = None
        except Exception as exc:  # noqa: BLE001
            result = type(exc).__name__
        self.assertTrue(wait_for(lambda: self.env.gate.active_workers == 0))
        return result

    def _paused_at_connect(self, during):
        real, port = http.client.HTTPConnection.connect, self.ollama.port
        reached, resume, box = threading.Event(), threading.Event(), []

        def connect(conn):
            real(conn)
            if conn.port == port:
                reached.set()
                resume.wait(5)

        with mock.patch.object(http.client.HTTPConnection, "connect", connect):
            thread = threading.Thread(target=lambda: box.append(self.call()))
            thread.start()
            try:
                self.assertTrue(reached.wait(5))
                during()
            finally:
                resume.set()
                thread.join(8)
        self.assertFalse(thread.is_alive())
        self.assertTrue(wait_for(lambda: self.env.gate.active_workers == 0))
        return box[0]

    def test_admitted_call_sends_exactly_once(self) -> None:
        self.assertIsNone(self.call())
        self.assertEqual(len(self.ollama.requests), 1)
        self.assert_open()

    def test_report_between_admission_and_send_stops_the_brain(self) -> None:
        self._paused_at_connect(lambda: self.env.gate.quarantine("late_report"))
        self.assertEqual(self.ollama.requests, [])
        self.assertEqual(self.env.reasons(), ["late_report"])
        self.assertEqual(self.env.lc._inflight, [], "nie gesendet")

    def test_cancel_before_send_is_positive_non_dispatch(self) -> None:
        self._paused_at_connect(self.cancel.set)
        self.assertEqual(self.ollama.requests, [])
        self.assert_open()

    def test_second_send_on_one_admission_is_refused(self) -> None:
        self.call(times=2)
        self.assertEqual(len(self.ollama.requests), 1)

    def test_provider_without_authorization_support_is_not_called(self) -> None:
        calls = []
        self.runtime._provider = SimpleNamespace(propose_context=lambda u, c, o, x: calls.append(1))
        result = self.call()
        self.assertEqual(calls, [])
        self.assertEqual(result, "RuntimeError")
        self.assert_open()

    def test_client_without_authorization_support_is_not_called(self) -> None:
        calls = []
        self.brain._client = SimpleNamespace(
            generate_text=lambda model, prompt, *, timeout, keep_alive, think, num_ctx=None: calls.append(1))
        result = self.call()
        self.assertEqual(calls, [])
        self.assertEqual(result, "BrainUnavailableError")

    def test_sent_but_failed_call_stays_unconfirmed(self) -> None:
        self.ollama.status = 500
        self.call()
        self.assertEqual(len(self.ollama.requests), 1)
        self.assertEqual(self.env.reasons(), ["backend_end_unconfirmed"])

    def _chat(self, handler):
        runtime = SimpleNamespace(_inference_gate=self.env.gate, _monotonic=time.monotonic,
                                  _chat_handler=handler)
        abort = threading.Event()
        try:
            return LiveConversationRuntime._guarded_call(
                runtime,
                lambda d: LiveConversationRuntime._invoke_chat_handler(runtime, "Hallo", {}, abort, d),
                cancel_event=None, deadline_mono=time.monotonic() + 5, label="chat",
                abort_event=abort, pass_dispatch=True)
        finally:
            self.assertTrue(wait_for(lambda: self.env.gate.active_workers == 0))

    def test_conversation_handler_receives_the_authorization(self) -> None:
        self.assertEqual(self._chat(self.env.store._conversation_chat_handler)[0], 200)
        self.assertEqual(len(self.gw.ask_requests), 1)
        self.assert_open()

    def test_conversation_handler_without_authorization_is_not_called(self) -> None:
        calls = []
        with self.assertRaises(RuntimeError):
            self._chat(lambda utterance, context: calls.append(1))
        self.assertEqual(calls, [])
        self.assert_open()


# ------------------------------------------------------------------ F03
def _rewrite_latest(env: Env, change) -> None:
    """Aendert den juengsten Slot bei gleicher Sequenz (gueltige Pruefsumme, gleicher Schutz)."""
    journal = LifecycleJournal(env.state_dir, owner=SimpleNamespace(held=True))
    body = journal.load()[1]
    change(body)
    journal.active = "B" if journal.active == "A" else "A"   # prepare trifft den juengsten Slot
    journal.publish(journal.prepare(body))


class TestLegacyAttestation(_Base):
    def setUp(self) -> None:
        super().setUp()
        self.assertEqual(self.env.ask()[0], 200)

    def seal_and_close(self) -> None:
        self.assertTrue(self.env.seal()["attested"])
        self.env.lc.close()

    def legacy_open(self, **kwargs) -> bool:
        gate = self.env.start(mode="legacy", **kwargs).inference_gate
        admitted = bool(gate.try_acquire())
        if admitted:
            gate.release()
        return admitted

    def check(self):
        return verify_sealed_for_legacy(self.env.state_dir, self.env.audit_path)

    def test_attested_seal_opens_legacy(self) -> None:
        self.seal_and_close()
        self.assertIsNone(self.check())
        self.assertTrue(self.legacy_open())

    def test_missing_audit_blocks(self) -> None:
        self.seal_and_close()
        self.env.audit_path.unlink()
        self.assertEqual(self.check(), "audit_missing")
        self.assertFalse(self.legacy_open())

    def test_no_configured_audit_blocks(self) -> None:
        self.seal_and_close()
        self.env.audit_path = None
        with mock.patch.dict("os.environ", {}, clear=False) as environ:
            environ.pop("VORTEK_AUDIT_PATH", None)
            self.assertFalse(self.legacy_open())

    def test_truncated_audit_blocks(self) -> None:
        self.seal_and_close()
        lines = self.env.audit_path.read_bytes().splitlines(keepends=True)
        cut = next(i for i, line in enumerate(lines) if b'"lifecycle.sealed"' in line)
        self.env.audit_path.write_bytes(b"".join(lines[:cut]))
        self.assertEqual(self.check(), "audit_truncated")
        self.assertFalse(self.legacy_open())

    def test_deviating_target_version_blocks(self) -> None:
        self.seal_and_close()
        _rewrite_latest(self.env, lambda b: b["sealed"].update(target_version="fremd"))
        self.assertIsNotNone(self.check())
        self.assertFalse(self.legacy_open())

    def test_foreign_attestation_reference_blocks(self) -> None:
        self.seal_and_close()
        _rewrite_latest(self.env, lambda b: b["sealed"].update(audit_hash="f" * 64))
        self.assertEqual(self.check(), "lifecycle_seal_unattested")
        self.assertFalse(self.legacy_open())

    def test_outdated_seal_blocks(self) -> None:
        self.seal_and_close()
        old = [path.read_bytes() for path in self.env.slots()]
        self.env.store = self.env.start()
        self.env.release()
        self.env.lc.close()
        for path, raw in zip(self.env.slots(), old):
            path.write_bytes(raw)
        self.assertIsNotNone(self.check())
        self.assertFalse(self.legacy_open())

    def test_validator_is_read_only(self) -> None:
        self.seal_and_close()
        with self.env.audit_path.open("ab") as fh:
            fh.write(b'{"torn')
        before = self.env.audit_path.read_bytes()
        self.assertEqual(self.check(), "audit_invalid")
        self.assertEqual(self.env.audit_path.read_bytes(), before)


# ------------------------------------------------------------------ F04
class TestStateAttestation(_Base):
    def test_normal_release_attests_published_state(self) -> None:
        self.make_quarantine()
        snapshots = []
        self.env.hook_actions["t4.after_commit"] = lambda: snapshots.append(self.env.body())
        self.assertTrue(self.env.release()["released"])
        self.assertEqual(len(snapshots), 1)
        body = snapshots[0]
        record = next(r for r in self.env.records() if r["record_hash"] == body["last_release"]["audit_hash"])
        self.assertEqual(body["state_seq"], record["state_seq"])
        self.assertEqual(state_hash(body), record["state_hash"])

    def test_seal_attests_published_state(self) -> None:
        self.env.seal()
        body = self.env.body()
        record = next(r for r in self.env.records() if r["record_hash"] == body["sealed"]["audit_hash"])
        self.assertEqual((body["state_seq"], state_hash(body)), (record["state_seq"], record["state_hash"]))

    def test_published_state_differing_from_attestation_quarantines(self) -> None:
        self.env.lc.close()
        self.env.store = self.env.start()   # sauberer Ausgangsstand
        self.make_quarantine()
        self.env.release()
        self.env.lc.abandon()
        _rewrite_latest(self.env, lambda b: b["witness"].update(ask_seq_last=b["witness"]["ask_seq_last"] + 1))
        self.env.clock.now += 10
        self.env.store = self.env.start()
        self.assertIn("audit_state_mismatch", self.env.reasons())


# ------------------------------------------------------------------ F06
def _fake(records, event, state_seq, prev, digest_="0" * 64):
    return {"event_type": event, "record_class": "S", "state_seq": state_seq, "prev_state_seq": prev,
            "state_hash": digest_, "record_hash": f"{len(records):064d}", "sequence": 10_000 + len(records)}


class TestAuditSuffix(_Base):
    def suffix(self, *specs) -> str | None:
        body, records = self.env.body(), self.env.records()
        for event, offset, prev_offset in specs:
            seq = body["state_seq"]
            records.append(_fake(records, event, seq + offset, seq + prev_offset,
                                 state_hash(body) if offset == 0 else "0" * 64))
        return verify_audit_binding(body, records)[0]

    def test_equal_state_sequence_is_stale(self) -> None:
        self.assertEqual(self.suffix(("lifecycle.restrictive", 0, 0)), "lifecycle_state_stale")

    def test_non_increasing_suffix_is_stale(self) -> None:
        self.env.restart()
        self.env.lc.journal.write(dict(self.env.body(), state_seq=self.env.body()["state_seq"] + 3))
        body, records = self.env.body(), self.env.records()
        base = body["audit_binding"]["state_seq"]
        records += [_fake(records, "lifecycle.restrictive", base + 1, base)]
        records += [_fake(records, "lifecycle.restrictive", base + 1, base)]
        self.assertEqual(verify_audit_binding(body, records)[0], "lifecycle_state_stale")

    def test_any_number_of_superseded_orphans_and_one_current(self) -> None:
        old = [("lifecycle.release_authorized", 0, -1)] * 5
        self.assertIsNone(self.suffix(*old, ("lifecycle.release_authorized", 1, 0)))

    def test_two_current_orphans_conflict(self) -> None:
        one = ("lifecycle.release_authorized", 1, 0)
        self.assertEqual(self.suffix(one, one), "lifecycle_orphan_conflict")

    def test_three_aborted_authorizations_stay_closed_without_false_alarm(self) -> None:
        self.make_quarantine()
        real = self.env.lc.journal.prepare

        def fail_candidate(body):   # nur der Freigabekandidat scheitert, nicht der Betrieb
            if body["quarantine"] is None:
                raise OSError("disk")
            return real(body)

        for _ in range(3):
            challenge = self.env.op("challenge", {"purpose": "release"})
            with mock.patch.object(self.env.lc.journal, "prepare", side_effect=fail_candidate):
                with self.assertRaises(LifecycleError):
                    self.env.op("release", {k: challenge[k] for k in ("challengeId", "epoch", "digest")})
        authorized = [r["prev_state_seq"] for r in self.env.records()[-12:]
                      if r["event_type"] == "lifecycle.release_authorized"][-3:]
        self.assertEqual(len(set(authorized)), 3, "jede Autorisierung hat einen eigenen Ausgangsstand")
        self.env.lc.abandon()
        self.env.clock.now += 10
        self.env.store = self.env.start()
        for reason in ("lifecycle_state_stale", "lifecycle_orphan_conflict", "audit_state_mismatch"):
            self.assertNotIn(reason, self.env.reasons())
        self.assertTrue(self.env.gate.is_quarantined())

    def test_append_that_writes_and_then_fails_leaves_one_current_orphan(self) -> None:
        self.make_quarantine()
        real = self.env.lc.audit.append

        def write_then_fail(event_type, **fields):
            stored = real(event_type, **fields)
            if event_type == "lifecycle.release_authorized":
                raise AuditError("audit_write_failed")
            return stored

        for _ in range(3):
            challenge = self.env.op("challenge", {"purpose": "release"})
            with mock.patch.object(self.env.lc.audit, "append", side_effect=write_then_fail):
                with self.assertRaises(LifecycleError):
                    self.env.op("release", {k: challenge[k] for k in ("challengeId", "epoch", "digest")})
        authorized = [r["prev_state_seq"] for r in self.env.records()
                      if r["event_type"] == "lifecycle.release_authorized"][-3:]
        self.assertEqual(len(set(authorized)), 3, "autorisierung_nicht_ueberholt")
        self.env.lc.abandon()
        self.env.clock.now += 10
        self.env.store = self.env.start()
        self.assertNotIn("lifecycle_orphan_conflict", self.env.reasons())
        self.assertNotIn("lifecycle_state_stale", self.env.reasons())
        self.env.release()

    def test_state_bearing_sequences_grow_strictly_across_normal_operation(self) -> None:
        for _ in range(3):
            self.env.restart()
            self.make_quarantine()
            self.env.release()
        self.env.seal()
        records = self.env.records()
        seqs = [r["state_seq"] for r in records if r["record_class"] == "S"]
        self.assertEqual(seqs, sorted(set(seqs)))


# ------------------------------------------------------------------ C-1
class TestCheckpointRebinding(_Base):
    def due(self) -> None:
        self.env.lc._checkpoint_due = True

    def admit(self) -> bool:
        ticket = self.env.gate.try_acquire()
        if ticket:
            self.env.gate.mark_outcome("not_sent")
            self.env.gate.release()
        return bool(ticket)

    def test_successful_checkpoint_clears_the_marker_and_rebinds(self) -> None:
        self.due()
        self.assertTrue(self.admit())
        self.assertFalse(self.env.lc._checkpoint_due)
        last = [r for r in self.env.records() if r["event_type"] == "lifecycle.checkpoint"][-1]
        self.assertEqual(self.env.body()["audit_binding"]["record_hash"], last["record_hash"])

    def test_checkpoint_after_release_gets_its_own_sequence(self) -> None:
        self.due()
        self.assertTrue(self.admit())
        seqs = [r["state_seq"] for r in self.env.records() if r["record_class"] == "S"]
        self.assertEqual(seqs, sorted(set(seqs)))

    def test_failed_checkpoint_append_stays_due_and_closed(self) -> None:
        self.due()
        with mock.patch.object(self.env.lc.audit, "append", side_effect=AuditError("x")):
            self.assertFalse(self.admit())
        self.assertTrue(self.env.lc._checkpoint_due)

    def test_failed_rebinding_is_not_a_successful_checkpoint(self) -> None:
        journal = self.env.lc.journal
        real, before = journal.write, self.env.body()["audit_binding"]

        def fail_rebinding(body):
            if body["audit_binding"] != before:
                raise OSError("disk")
            real(body)

        self.due()
        with mock.patch.object(journal, "write", side_effect=fail_rebinding):
            self.assertFalse(self.admit())
            self.assertTrue(self.env.lc._checkpoint_due)
            self.assertEqual(self.env.body()["audit_binding"], before)
        self.assertTrue(self.admit(), self.env.reasons())
        self.assertFalse(self.env.lc._checkpoint_due)
        self.assertNotEqual(self.env.body()["audit_binding"], before)

    def test_crash_at_every_persistence_boundary_raises_no_false_alarm(self) -> None:
        points = ("journal.tmp_written", "journal.before_rename", "journal.after_rename",
                  "audit.before:lifecycle.checkpoint", "audit.after:lifecycle.checkpoint")
        for point in points:
            for occurrence in (1, 2, 3):
                env = Env()
                self.addCleanup(env.close)
                env.release()
                seen = []

                def crash():
                    seen.append(1)
                    if len(seen) == occurrence:
                        raise Crash()

                env.lc._checkpoint_due = True
                env.hook_actions[point] = crash
                try:
                    env.lc._flush_checkpoint()
                except Crash:
                    pass
                env.hook_actions.clear()
                with self.subTest(point=point, occurrence=occurrence):
                    env.restart(clean=False)
                    bad = [r for r in env.reasons() if r != "unclean_shutdown"]
                    self.assertEqual(bad, [])
                    env.release()
                    env.restart()
                    self.assertFalse(env.gate.is_quarantined(), env.reasons())


# ------------------------------------------------------- F05: gezielte Nachweise
class TestTargetedInvariants(_Base):
    def test_changed_jarvis_instance_stops_before_the_send(self) -> None:
        self.assertEqual(self.env.ask()[0], 200)
        sent = len(self.gw.ask_requests)
        self.gw.jv = "f" * 32
        self.env.ask()
        self.assertEqual(len(self.gw.ask_requests), sent, "ask_trotz_gewechselter_jarvis_instanz")

    def test_consumed_challenge_is_unknown(self) -> None:
        self.make_quarantine()
        ch = self.env.op("challenge", {"purpose": "release"})
        good = {k: ch[k] for k in ("challengeId", "epoch", "digest")}
        with self.assertRaises(LifecycleError):
            self.env.op("release", dict(good, digest="0" * 64))   # verbraucht die Challenge
        try:
            self.env.op("release", good)
            code = "released"
        except LifecycleError as exc:
            code = exc.code
        self.assertEqual(code, "challenge_unknown", "challenge_wiederverwendbar")

    def test_seal_without_a_valid_challenge_does_not_seal(self) -> None:
        try:
            self.env.op("seal", {"challengeId": "0" * 32, "targetVersion": "x"})
        except LifecycleError:
            pass
        self.assertFalse(self.env.lc.status()["sealed"], "seal_ohne_challenge")


# ------------------------------------------------------------------ F07
class TestDaclAssertion(unittest.TestCase):
    def test_integrity_label_is_ignored_and_inherited_dacl_is_still_found(self) -> None:
        import subprocess

        from tests.test_ad04_signed_manifest_catalog_integrity import inherited_dacl_aces

        def icacls(*args):
            subprocess.run(["icacls", *args], capture_output=True, check=True, timeout=30)

        with tempfile.TemporaryDirectory() as base:
            base = Path(base)
            # Do not rely on the ACL of the runner's temp folder: add one inheritable entry here.
            icacls(str(base), "/grant", "*S-1-5-32-545:(OI)(CI)RX")
            inherited = base / "inherited"
            inherited.mkdir()
            self.assertTrue(inherited_dacl_aces(inherited))
            parent = base / "labelled"
            parent.mkdir()
            icacls(str(parent), "/setintegritylevel", "(OI)(CI)M")
            child = parent / "child"
            child.mkdir()
            icacls(str(child), "/inheritance:r", "/grant:r", "*S-1-3-4:(OI)(CI)F")
            self.assertEqual(inherited_dacl_aces(child), [])
            icacls(str(child), "/inheritance:e")
            self.assertTrue(inherited_dacl_aces(child))
            with self.assertRaises(AssertionError):
                inherited_dacl_aces(base / "fehlt")


if __name__ == "__main__":
    unittest.main()
