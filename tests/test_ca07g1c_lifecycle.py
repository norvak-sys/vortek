"""CA07-G1-C: Journal, Crash-Konsistenz, Ownership, Downgrade, T4 und Seal."""

from __future__ import annotations

if __name__ == "__main__":
    import _isolate  # noqa: F401,E402 - direkter Aufruf: Profilisolation
import inspect
import json
import subprocess
import sys
import threading
import unittest
import urllib.error
import urllib.request
from types import SimpleNamespace
from unittest import mock

from tests.ca07g1c_support import REPO_ROOT, Crash, Env, offline_runtime, wait_for
from evolution_platform.server import create_platform_server
from evolution_platform.vortek.lifecycle import LifecycleController, LifecycleError
from evolution_platform.vortek.lifecycle_store import LifecycleJournal, LifecycleOwner, StoreError
from evolution_platform.vortek.runtime import InferenceGate


class _Base(unittest.TestCase):
    provisioned = True

    def setUp(self) -> None:
        self.env = Env()
        self.addCleanup(self.env.close)
        self.gw = self.env.gateway
        if self.provisioned:
            self.env.release()

    def refused(self, code_prefix: str, fn) -> None:
        with self.assertRaises(LifecycleError) as ctx:
            fn()
        self.assertTrue(ctx.exception.code.startswith(code_prefix), ctx.exception.code)

    def blocked(self) -> None:
        before = len(self.gw.ask_requests)
        self.gw.mode = "ok"
        self.assertNotEqual(self.env.ask()[0], 200)
        self.assertEqual(len(self.gw.ask_requests), before)

    def make_quarantine(self) -> None:
        self.gw.mode = "eof"
        self.env.ask()
        self.gw.mode = "ok"
        self.assertTrue(self.env.gate.is_quarantined())

    def rebaseline_ready(self) -> None:
        self.assertEqual(self.env.ask()[0], 200)


class TestJournal(_Base):
    def test_l01_c3_pending_is_durable_before_the_request(self) -> None:
        seen = {}

        def on_ask() -> None:
            body = LifecycleJournal(self.env.state_dir).load()[1]
            seen["inflight"] = body["inflight"]
            seen["clean"] = body["clean"]

        self.gw.on_ask = on_ask
        self.rebaseline_ready()
        self.assertEqual([e["phase"] for e in seen["inflight"]], ["PENDING"])
        self.assertFalse(seen["clean"])

    def test_l02_h_f04_13_no_send_without_durable_pending(self) -> None:
        with mock.patch.object(self.env.lc.journal, "write", side_effect=OSError("disk")):
            self.assertNotEqual(self.env.ask()[0], 200)
        self.assertEqual(self.gw.ask_requests, [])
        self.assertEqual(self.env.lc._inflight, [])

    def test_l03_write_failure_after_send_quarantines(self) -> None:
        real = self.env.lc.journal.write
        state = {"sent": False}
        self.gw.on_ask = lambda: state.update(sent=True)

        def flaky(body):
            if state["sent"]:
                raise OSError("disk")
            return real(body)

        with mock.patch.object(self.env.lc.journal, "write", side_effect=flaky):
            self.env.ask()
        self.assertTrue(self.env.gate.is_quarantined())
        self.assertIn("persist_degraded", self.env.reasons())
        self.blocked()

    def test_c3_report_between_pending_and_send_fences_dispatch(self) -> None:
        self.env.lc.precheck = lambda: (self.env.gate.quarantine("new_uncertainty"), True)[1]
        self.assertNotEqual(self.env.ask()[0], 200)
        self.assertEqual(self.gw.ask_requests, [])
        self.assertEqual(self.env.lc._inflight, [], "nie gesendet")

    def test_h_f04_09_u07_report_between_reservation_and_pending(self) -> None:
        real = self.env.lc.journal.write
        fired = []

        def racing(body):
            real(body)
            if body["inflight"] and not fired:
                fired.append(1)
                self.env.gate.quarantine("race")

        with mock.patch.object(self.env.lc.journal, "write", side_effect=racing):
            self.assertNotEqual(self.env.ask()[0], 200)
        self.assertEqual(self.gw.ask_requests, [])
        self.assertEqual(self.env.lc._inflight, [])

    def test_l05_crash_while_inflight(self) -> None:
        for point in ("accepted", "pending"):
            with self.subTest(point=point):
                env = Env()
                self.addCleanup(env.close)
                env.release()
                self.assertTrue(env.gate.try_acquire())
                if point == "accepted":
                    env.lc.accept({"gw": env.gateway.gw, "jv": "a" * 32, "turn": 1, "ask_seq": 1})
                env.restart(clean=False)
                reasons = env.reasons()
                self.assertIn("unclean_shutdown", reasons)
                self.assertIn("inflight_after_restart", reasons)
                self.assertEqual(env.lc.status()["inflight"], 1)
                self.assertNotEqual(env.ask()[0], 200)

    def test_c5_missing_clean_stop_quarantines_even_when_idle(self) -> None:
        self.rebaseline_ready()
        self.env.restart(clean=False)
        self.assertIn("unclean_shutdown", self.env.reasons())
        self.blocked()

    def test_clean_restart_stays_open_and_epoch_grows(self) -> None:
        self.rebaseline_ready()
        epoch = self.env.gate.quarantine_epoch
        self.env.restart()
        self.rebaseline_ready()
        self.assertGreater(self.env.gate.quarantine_epoch, epoch)
        self.assertIn("lifecycle.clean_stop", self.env.events())

    def test_l09_o06_quarantine_and_ownership_change_never_release(self) -> None:
        self.make_quarantine()
        epoch = self.env.gate.quarantine_epoch
        for clean in (True, False, True):
            self.env.restart(clean=clean)
            self.assertIn("backend_end_unconfirmed", self.env.reasons())
            self.blocked()
        self.assertGreater(self.env.gate.quarantine_epoch, epoch)

    def _damage(self, how: str) -> None:
        a, b = self.env.slots()
        if how == "corrupt_one":
            a.write_bytes(b"kaputt")
        elif how == "missing_one":
            a.unlink()
        elif how == "missing_both":
            a.unlink(), b.unlink()
        elif how == "corrupt_both":
            a.write_bytes(b"x"), b.write_bytes(b"y")
        elif how == "plaintext":
            a.write_bytes(json.dumps({"seq": 99, "body": {}, "checksum": ""}).encode())

    def test_c6_h_f06_01_02_03_damaged_or_missing_slots(self) -> None:
        expected = {
            "corrupt_one": "journal_slot_damaged", "missing_one": "journal_slot_missing",
            "missing_both": "lifecycle_state_missing", "corrupt_both": "journal_slot_damaged",
            "plaintext": "journal_slot_damaged",
        }
        for how, reason in expected.items():
            with self.subTest(how=how):
                env = Env()
                self.addCleanup(env.close)
                env.release()
                env.lc.close()
                self.env, previous = env, self.env
                self._damage(how)
                env.store = env.start()
                self.assertIn(reason, env.reasons())
                before = [p.read_bytes() if p.exists() else None for p in env.slots()]
                self.assertNotEqual(env.ask()[0], 200)
                self.assertEqual(before, [p.read_bytes() if p.exists() else None for p in env.slots()])
                env.release()                      # T4 stellt beide Slots wieder her
                self.assertEqual(env.ask()[0], 200)
                self.env = previous

    def test_c7_equal_sequence_conflicting_content(self) -> None:
        self.env.lc.close()
        journal = LifecycleJournal(self.env.state_dir, owner=SimpleNamespace(held=True))
        body = journal.load()[1]
        other = dict(body, epoch=body["epoch"] + 7)
        journal.publish(journal.prepare(other))
        self.env.store = self.env.start()
        self.assertIn("journal_slot_conflict", self.env.reasons())
        self.blocked()

    def test_r06_newer_schema_is_read_only(self) -> None:
        self.env.lc.close()
        journal = LifecycleJournal(self.env.state_dir, owner=SimpleNamespace(held=True))
        body = journal.load()[1]
        journal.publish(journal.prepare(dict(body, schema_version=2, state_seq=body["state_seq"] + 1)))
        before = [p.read_bytes() for p in self.env.slots()]
        self.env.store = self.env.start()
        self.assertIn("lifecycle_schema_downgrade", self.env.reasons())
        self.refused("lifecycle_schema_downgrade", self.env.release)
        self.env.lc.close()
        self.assertEqual(before, [p.read_bytes() for p in self.env.slots()])

    def test_l08_h_f04_01_06_05_crash_around_rename_old_or_new(self) -> None:
        for point in ("journal.tmp_written", "journal.tmp_synced", "journal.before_rename", "journal.after_rename"):
            with self.subTest(point=point):
                env = Env()
                self.addCleanup(env.close)
                env.release()
                old = env.body()

                def crash():
                    raise Crash()

                env.hook_actions[point] = crash
                with self.assertRaises(Crash):
                    env.gate.try_acquire()
                env.hook_actions.clear()
                status, body = LifecycleJournal(env.state_dir).load()
                self.assertEqual(status, "ok")
                new = point == "journal.after_rename"
                self.assertEqual(body["state_seq"], old["state_seq"] + (1 if new else 0))
                self.assertEqual(env.gateway.ask_requests, [])
                env.restart(clean=False)
                self.assertTrue(env.gate.is_quarantined())
                self.assertEqual(list(env.state_dir.glob("*.tmp")), [], "H-F06-09")

    def test_h_f06_04_readback_mismatch_closes(self) -> None:
        with mock.patch.object(self.env.lc.journal, "verify_published", return_value=False):
            self.assertNotEqual(self.env.ask()[0], 200)
        self.assertEqual(self.gw.ask_requests, [])
        self.assertTrue(self.env.lc.journal_degraded or self.env.gate.is_quarantined())

    def test_o11_external_change_is_detected(self) -> None:
        journal = LifecycleJournal(self.env.state_dir, owner=SimpleNamespace(held=True))
        body = journal.load()[1]
        journal.publish(journal.prepare(dict(body, state_seq=body["state_seq"] + 5)))
        self.assertNotEqual(self.env.ask()[0], 200)
        self.assertIn("lifecycle_state_tampered", self.env.reasons())
        self.assertEqual(self.gw.ask_requests, [])


class TestAuditBinding(_Base):
    def setUp(self) -> None:
        super().setUp()
        self.rebaseline_ready()

    def _reopen(self):
        self.env.store = self.env.start()

    def test_h_f01_01_diagnostic_entries_are_quiet(self) -> None:
        for _ in range(3):
            self.env.restart()
        self.assertFalse(self.env.gate.is_quarantined(), self.env.reasons())

    def test_r01_h_f01_02_journal_rollback_is_stale(self) -> None:
        self.env.lc.close()
        old = [p.read_bytes() for p in self.env.slots()]
        self._reopen()
        self.make_quarantine()
        self.env.lc.close()
        for path, raw in zip(self.env.slots(), old):
            path.write_bytes(raw)
        self._reopen()
        self.assertIn("lifecycle_state_stale", self.env.reasons())
        self.blocked()

    def test_r02_h_f01_04_truncated_audit(self) -> None:
        self.env.restart()                 # Start-Checkpoint: Bindungsziel liegt hinter Zeile 1
        self.env.lc.close()
        lines = self.env.audit_path.read_bytes().splitlines(keepends=True)
        self.env.audit_path.write_bytes(lines[0])
        self._reopen()
        self.assertIn("audit_truncated", self.env.reasons())
        self.blocked()

    def test_r04_missing_audit(self) -> None:
        self.env.lc.close()
        self.env.audit_path.unlink()
        self._reopen()
        self.assertIn("audit_missing", self.env.reasons())

    def test_r03_c2_h_f01_10_torn_tail_repaired_and_quarantined(self) -> None:
        self.env.lc.close()
        with open(self.env.audit_path, "ab") as fh:
            fh.write(b'{"schema": "vortek.lifecy')
        self._reopen()
        self.assertIn("audit_tail_repaired", self.env.reasons())
        self.assertTrue(list(self.env.audit_path.parent.glob("*.torn.1")))
        self.assertIn("lifecycle.audit_tail_repaired", self.env.events())
        self.blocked()

    def test_r03_h_f01_11_corrupt_chain_blocks_t4(self) -> None:
        self.env.lc.close()
        lines = self.env.audit_path.read_bytes().splitlines(keepends=True)
        lines[0] = b"kaputt\n"
        self.env.audit_path.write_bytes(b"".join(lines))
        self._reopen()
        self.assertIn("audit_unavailable", self.env.reasons())
        self.refused("audit_unavailable", self.env.release)

    def test_h_f01_03_14_newer_or_unknown_state_entry_is_stale(self) -> None:
        for event in ("lifecycle.restrictive", "lifecycle.something_new"):
            with self.subTest(event=event):
                env = Env()
                self.addCleanup(env.close)
                env.release()
                env.lc._append(event, state_seq=env.lc._seq + 50, state_hash="0" * 64, epoch=1)
                env.restart()
                self.assertIn("lifecycle_state_stale", env.reasons())

    def test_h_f01_08_09_19_audit_failure_keeps_restrictive_state(self) -> None:
        from evolution_platform.vortek.audit import AuditError

        with mock.patch.object(self.env.lc.audit, "append", side_effect=AuditError("audit_write_failed")):
            self.env.gate.quarantine("x")
        body = self.env.body()
        self.assertIsNotNone(body["quarantine"], "Journal zuerst")
        self.assertEqual(len(body["unaudited"]), 1)
        self.assertTrue(self.env.lc.audit_degraded)
        self.env.restart()
        self.assertEqual(self.env.body()["unaudited"], [])
        self.assertIn("lifecycle.recovered_s_record", self.env.events())
        self.blocked()

    def test_r05_no_durable_audit(self) -> None:
        env = Env(durable_audit=False)
        self.addCleanup(env.close)
        self.assertIn("audit_not_durable", env.reasons())
        self.refused("audit_not_durable", env.release)

    def test_h_f01_13_unsafe_retention_configuration(self) -> None:
        for options in ({"max_files": 2}, {"retention_days": 7}):
            with self.subTest(options=options):
                self.env.restart(audit_options=options)
                self.assertIn("audit_config_unsafe", self.env.reasons())

    def test_c1_h_f01_12_rotation_keeps_binding(self) -> None:
        self.env.restart(audit_options={"max_file_bytes": 4096, "max_files": 3})
        for _ in range(25):
            self.env.restart(audit_options={"max_file_bytes": 4096, "max_files": 3})
        self.assertTrue(list(self.env.audit_path.parent.glob("lifecycle.jsonl.1")))
        self.assertFalse(self.env.gate.is_quarantined(), self.env.reasons())
        self.rebaseline_ready()
        for _ in range(8):
            self.make_quarantine()
            self.env.release()
        self.env.restart(audit_options={"max_file_bytes": 4096, "max_files": 3})
        self.assertFalse(self.env.gate.is_quarantined(), self.env.reasons())
        self.rebaseline_ready()

    def test_r14_h_f01_15_release_without_attestation(self) -> None:
        self.env.lc.close()
        journal = LifecycleJournal(self.env.state_dir, owner=SimpleNamespace(held=True))
        body = journal.load()[1]
        forged = dict(body, state_seq=body["state_seq"] + 1,
                      last_release=dict(body["last_release"], audit_hash="f" * 64))
        forged["audit_binding"] = body["audit_binding"]
        journal.publish(journal.prepare(forged))
        self._reopen()
        self.assertIn("lifecycle_release_unattested", self.env.reasons())
        self.blocked()

    def test_r14_attestation_check_in_isolation(self) -> None:
        lc = self.env.lc
        records, body = self.env.records(), self.env.body()
        self.assertIsNone(lc._verify_binding(body, records))
        forged = dict(body, last_release=dict(body["last_release"], digest="0" * 64))
        self.assertEqual(lc._verify_binding(forged, records), "lifecycle_release_unattested")


class TestT4(_Base):
    def setUp(self) -> None:
        super().setUp()
        self.make_quarantine()

    def challenge(self, purpose="release"):
        return self.env.op("challenge", {"purpose": purpose})

    def submit(self, ch, **over):
        return self.env.op("release", {**{k: ch[k] for k in ("challengeId", "epoch", "digest")}, **over})

    def test_p24_release_audits_first_and_is_single_use(self) -> None:
        ch = self.challenge()
        self.assertIn("kein T3", ch["note"])
        self.env.hooks.clear()
        self.assertTrue(self.submit(ch)["released"])
        order = [h for h in self.env.hooks if h.startswith(("audit.after:lifecycle.release_authorized",
                                                              "journal.tmp_synced", "journal.before_rename",
                                                              "t4.", "audit.after:lifecycle.release_completed"))]
        self.assertEqual(order[:4], ["audit.after:lifecycle.release_authorized", "journal.tmp_synced",
                                     "t4.before_commit", "t4.after_commit"])
        record = [r for r in self.env.records() if r["event_type"] == "lifecycle.release_authorized"][-1]
        for key in ("principal_id", "digest", "epoch", "old_witness", "new_witness", "covered_inflight"):
            self.assertIn(key, record)
        self.assertNotIn("actor_secret", record)
        self.refused("challenge_unknown", lambda: self.submit(ch))
        self.rebaseline_ready()

    def test_p25_wrong_epoch_digest_expired(self) -> None:
        for over in ({"epoch": 10 ** 9}, {"digest": "0" * 64}):
            self.refused("state_changed", lambda: self.submit(self.challenge(), **over))
        ch = self.challenge()
        self.env.clock.now += 120
        self.refused("challenge_expired", lambda: self.submit(ch))
        self.blocked()

    def test_report_after_challenge_voids_it(self) -> None:
        ch = self.challenge()
        self.env.gate.quarantine("new")
        self.refused("state_changed", lambda: self.submit(ch))
        self.blocked()

    def test_c06_h_f04_03_report_before_commit_aborts(self) -> None:
        self.env.hook_actions["t4.before_commit"] = lambda: self.env.gate.quarantine("late")
        self.refused("state_changed", lambda: self.submit(self.challenge()))
        self.env.hook_actions.clear()
        self.assertIn("late", self.env.reasons())
        self.assertIsNotNone(self.env.body()["quarantine"])
        self.assertIn("lifecycle.release_aborted", self.env.events())
        self.assertEqual(list(self.env.state_dir.glob("*.tmp")), [])
        self.blocked()

    def test_h_f04_05_06_parallel_report_from_other_thread(self) -> None:
        threads = []

        def report() -> None:
            thread = threading.Thread(target=self.env.gate.quarantine, args=("parallel",), daemon=True)
            threads.append(thread)
            thread.start()
            self.assertTrue(wait_for(lambda: "parallel" in self.env.reasons()))

        self.env.hook_actions["t4.after_commit"] = report
        self.submit(self.challenge())
        threads[0].join(5)
        self.assertEqual(self.env.reasons(), ["parallel"])
        self.assertIsNotNone(self.env.body()["quarantine"])
        self.blocked()

    def test_c14_audit_failure_never_releases(self) -> None:
        from evolution_platform.vortek.audit import AuditError

        ch = self.challenge()
        with mock.patch.object(self.env.lc.audit, "append", side_effect=AuditError("audit_write_failed")):
            self.refused("audit_write_failed", lambda: self.submit(ch))
        self.assertIsNotNone(self.env.body()["quarantine"])
        self.blocked()

    def test_journal_failure_never_releases(self) -> None:
        for method in ("prepare", "publish"):
            with self.subTest(method=method):
                self.env.lc.journal_degraded = False
                ch = self.challenge()
                with mock.patch.object(self.env.lc.journal, method, side_effect=OSError("disk")):
                    self.refused("journal_degraded", lambda: self.submit(ch))
                self.assertTrue(self.env.gate.is_quarantined())
                self.assertIsNotNone(self.env.body()["quarantine"])
                self.blocked()

    def test_c01_to_c5_crash_points(self) -> None:
        before = ("audit.before:lifecycle.release_authorized", "audit.after:lifecycle.release_authorized",
                  "journal.tmp_written", "journal.tmp_synced", "t4.before_commit")
        for point in before + ("t4.after_commit",):
            with self.subTest(point=point):
                env = Env()
                self.addCleanup(env.close)
                env.release()
                env.gateway.mode = "eof"
                env.ask()
                env.gateway.mode = "ok"
                ch = env.op("challenge")

                def crash():
                    raise Crash()

                env.hook_actions[point] = crash
                with self.assertRaises(Crash):
                    env.op("release", {k: ch[k] for k in ("challengeId", "epoch", "digest")})
                env.hook_actions.clear()
                env.restart(clean=False)
                self.assertTrue(env.gate.is_quarantined(), "ohne clean_stop nie IDLE")
                body = env.body()
                if point == "t4.after_commit":
                    self.assertNotIn("backend_end_unconfirmed", env.reasons(), "Commit sichtbar")
                else:
                    self.assertIn("backend_end_unconfirmed", env.reasons())
                    self.assertEqual(len(body["inflight"]), 1)

    def test_c2_h_f01_05_06_repeated_orphans(self) -> None:
        for _ in range(3):
            ch = self.challenge()
            with mock.patch.object(self.env.lc.journal, "prepare", side_effect=OSError("disk")):
                self.refused("journal_degraded", lambda: self.submit(ch))
        self.env.restart()
        self.assertNotIn("lifecycle_state_stale", self.env.reasons())
        self.assertIn("lifecycle.release_orphaned", self.env.events())
        self.blocked()
        self.env.release()
        self.env.restart()
        self.rebaseline_ready()

    def test_release_refused_while_inference_runs_or_witness_changed(self) -> None:
        ch = self.challenge()
        self.env.gate._active_workers = 1
        self.refused("inference_active", lambda: self.submit(ch))
        self.env.gate._active_workers = 0
        ch = self.challenge()
        self.gw.asks += 1
        self.refused("witness_changed", lambda: self.submit(ch))
        self.gw.down = True
        self.refused("witness_unavailable", self.challenge)

    def test_h_f02_13_only_t4_rebaselines(self) -> None:
        self.gw.restart_gateway()
        self.env.release()
        self.assertEqual(self.env.body()["witness"]["gw"], self.gw.gw)
        self.rebaseline_ready()

    def test_controller_requires_operator_principal(self) -> None:
        auth = self.env.store.action_auth
        _, owner = auth.issue_credential(actor="o", role="owner", session_id="ses_" + "a" * 16, device_id="d")
        for principal in (None, owner, {"role": "lifecycle_operator"}):
            self.refused("operator_required", lambda: self.env.lc.challenge(principal))
            self.refused("operator_required", lambda: self.env.lc.release(principal, "x", 1, "y"))

    def test_challenge_bound_to_principal_and_purpose(self) -> None:
        ch = self.challenge()
        self.env.store._operator_principal_id = "prn_" + "b" * 16
        self.refused("challenge_mismatch", lambda: self.submit(ch))
        ch = self.challenge("release")
        self.refused("challenge_mismatch", lambda: self.env.op("seal", {"challengeId": ch["challengeId"],
                                                                      "targetVersion": "x"}))


class TestOwnership(_Base):
    def test_o01_o02_o03_o04_o14_second_instance(self) -> None:
        self.make_quarantine()
        files = sorted(p for p in self.env.dir.rglob("*") if p.is_file() and not p.name.endswith(".lock"))
        before = {p: p.read_bytes() for p in files}
        second = self.env.start()
        self.assertEqual(second.lifecycle.status()["role"], "not_owner")
        self.assertFalse(second.inference_gate.try_acquire())
        self.assertNotEqual(second.ask_jarvis_gated(prompt="x")[0], 200)
        for action, body in (("challenge", {}), ("release", {}), ("seal", {})):
            with self.assertRaises(LifecycleError):
                second.lifecycle_operator_action(action, body)
        second.close_lifecycle()
        after = sorted(p for p in self.env.dir.rglob("*") if p.is_file() and not p.name.endswith(".lock"))
        self.assertEqual(before, {p: p.read_bytes() for p in after})
        self.assertTrue(self.env.lc.owner.held)

    def test_o05_o07_o08_separate_process_holds_lock_until_killed(self) -> None:
        self.env.lc.close()
        code = (
            "import sys,time; from pathlib import Path; "
            "from evolution_platform.vortek.lifecycle_store import LifecycleOwner; "
            "o=LifecycleOwner(Path(sys.argv[1])); print(o.acquire(), flush=True); time.sleep(60)"
        )
        child = subprocess.Popen([sys.executable, "-c", code, str(self.env.state_dir)],
                                 stdout=subprocess.PIPE, text=True, cwd=str(REPO_ROOT))
        try:
            self.assertEqual(child.stdout.readline().strip(), "True")
            mine = LifecycleOwner(self.env.state_dir)
            self.assertFalse(mine.acquire(), "sofort, kein Warten")
        finally:
            child.kill()                         # nur der selbst gestartete Testprozess
            child.wait(10)
            child.stdout.close()
        self.assertTrue(wait_for(mine.acquire))
        mine.release()

    def test_o12_lock_file_replaced(self) -> None:
        with mock.patch.object(self.env.lc.owner, "still_valid", return_value=False):
            self.assertFalse(self.env.gate.try_acquire())
        self.assertIn("lifecycle_lock_lost", self.env.reasons())
        self.blocked()

    def test_o13_single_worker_only(self) -> None:
        with self.assertRaises(ValueError):
            LifecycleController(InferenceGate(max_workers=2), state_dir=self.env.state_dir,
                                audit_path=None, probe=dict)

    def test_o09_state_dir_inside_repo_or_relative_is_refused(self) -> None:
        for bad in (REPO_ROOT / "tests" / "g1c-state", "relative-state"):
            with self.subTest(bad=str(bad)):
                previous, self.env.state_dir = self.env.state_dir, bad
                store = self.env.start()
                self.env.state_dir = previous
                self.assertIsNone(store.lifecycle)
                self.assertFalse(store.inference_gate.try_acquire())
                self.assertFalse((REPO_ROOT / "tests" / "g1c-state").exists())

    def test_l12_exactly_one_gate(self) -> None:
        self.assertIs(self.env.lc.gate, self.env.gate)
        with self.assertRaises(ValueError):
            self.env.gate.attach_lifecycle(object())


    def test_o10_journal_cannot_be_written_without_ownership(self) -> None:
        reader = LifecycleJournal(self.env.state_dir)
        body = reader.load()[1]
        before = [p.read_bytes() for p in self.env.slots()]
        for owner in (None, LifecycleOwner(self.env.state_dir)):
            reader.owner = owner
            with self.assertRaises(StoreError):
                reader.write(dict(body, state_seq=body["state_seq"] + 1, quarantine=None))
        self.assertEqual(before, [p.read_bytes() for p in self.env.slots()])


class TestSealAndDowngrade(_Base):
    def setUp(self) -> None:
        super().setUp()
        self.rebaseline_ready()

    def legacy(self):
        self.env.lc.close()
        return self.env.start(mode="legacy")

    def test_legacy_over_unsealed_journal_is_blocked(self) -> None:
        store = self.legacy()
        self.assertFalse(store.inference_gate.try_acquire())

    def test_r12_h_f05_07_08_seal_legacy_return(self) -> None:
        self.assertTrue(self.env.seal()["attested"])
        self.blocked()
        store = self.legacy()
        self.assertTrue(store.inference_gate.try_acquire())
        store.inference_gate.release()
        store.close_lifecycle()   # geordnete Uebergabe: Legacy beendet, dann Strict
        self.env.store = self.env.start()
        self.assertIn("rollback_return", self.env.reasons())
        self.blocked()
        self.env.release()
        self.assertIsNone(self.env.body()["sealed"])
        self.rebaseline_ready()

    def test_h_f05_03_seal_needs_released_state(self) -> None:
        self.make_quarantine()
        self.refused("seal_requires_released_state", self.env.seal)

    def test_h_f05_04_11_fence_and_abort(self) -> None:
        self.assertTrue(self.env.gate.try_acquire())
        self.assertEqual(self.env.seal()["pending"], "inference_active")
        self.env.gate.mark_outcome("not_sent")
        self.env.gate.release()
        self.blocked()
        self.env.op("seal-abort")
        self.rebaseline_ready()

    def test_h_f05_05_06_r13_seal_failures_do_not_seal(self) -> None:
        from evolution_platform.vortek.audit import AuditError

        with mock.patch.object(self.env.lc.audit, "append", side_effect=AuditError("x")):
            self.refused("audit_write_failed", self.env.seal)
        self.env.op("seal-abort")
        with mock.patch.object(self.env.lc.journal, "verify_published", return_value=False):
            self.refused("journal_degraded", self.env.seal)
        self.assertFalse(self.env.lc.status()["sealed"])
        self.blocked()

    def test_h_f02_15_residual_legacy_run_with_matching_counter_is_invisible(self) -> None:
        """Restrisiko: ein direkt gestartetes Alt-Binary ohne Ask am Gateway hinterlaesst keine Spur."""
        self.env.restart()
        self.rebaseline_ready()

    def test_h_f05_10_no_offline_editor(self) -> None:
        import evolution_platform.cli as cli

        source = inspect.getsource(cli)
        for name in ("LifecycleJournal", "lifecycle_store", "release_quarantine"):
            self.assertNotIn(name, source)


class TestOperatorHttp(_Base):
    OPERATOR = "operator-token-0123456789abcdef"

    def setUp(self) -> None:
        super().setUp()
        self.env.lc.close()
        rc, rt = offline_runtime(self.gw.port)
        import os

        with mock.patch.dict(os.environ, {"VORTEK_AUDIT_PATH": ""}):
            self.server, self.token = create_platform_server(
                port=0, auth_token="platform-token-0123456789abcdef",
                voice_channel_token="voice-token-0123456789abcdefgh",
                resource_coordinator=rc, runtime_manager=rt, identity_mode="strict",
                lifecycle_dir=self.env.state_dir, lifecycle_audit_path=self.env.audit_path,
                lifecycle_operator_token=self.OPERATOR,
            )
        threading.Thread(target=self.server.serve_forever, kwargs={"poll_interval": 0.02}, daemon=True).start()
        self.addCleanup(self.server.server_close)
        self.addCleanup(self.server.shutdown)

    def call(self, path: str, token: str | None, body: dict | None = None):
        headers = {"Content-Type": "application/json"}
        if token:
            headers["Authorization"] = f"Bearer {token}"
        req = urllib.request.Request(
            f"http://127.0.0.1:{self.server.server_port}{path}", headers=headers,
            data=None if body is None else json.dumps(body).encode())
        try:
            with urllib.request.urlopen(req, timeout=5) as resp:
                return resp.status, json.loads(resp.read())
        except urllib.error.HTTPError as exc:
            return exc.code, json.loads(exc.read() or b"{}")

    def test_p27_h_f05_01_02_only_operator_token(self) -> None:
        self.server.state_store.inference_gate.quarantine("x")
        for token in (None, self.token, "voice-token-0123456789abcdefgh", "wrong" * 8):
            for path, body in (("/v1/lifecycle/status", None), ("/v1/lifecycle/challenge", {}),
                               ("/v1/lifecycle/release", {}), ("/v1/lifecycle/seal", {})):
                self.assertEqual(self.call(path, token, body)[0], 401, (path, token))
        status, ch = self.call("/v1/lifecycle/challenge", self.OPERATOR, {})
        self.assertEqual(status, 200, ch)
        status, res = self.call("/v1/lifecycle/release", self.OPERATOR,
                                {k: ch[k] for k in ("challengeId", "epoch", "digest")})
        self.assertEqual((status, res["released"]), (200, True))
        status, res = self.call("/v1/lifecycle/release", self.OPERATOR,
                                {k: ch[k] for k in ("challengeId", "epoch", "digest")})
        self.assertEqual((status, res["error"]), (409, "challenge_unknown"))

    def test_weak_or_shared_operator_token_is_rejected(self) -> None:
        for bad in ("short", "platform-token-0123456789abcdef"):
            with self.assertRaises(ValueError):
                create_platform_server(port=0, auth_token="platform-token-0123456789abcdef",
                                       resource_coordinator=offline_runtime(1)[0],
                                       runtime_manager=offline_runtime(1)[1],
                                       lifecycle_operator_token=bad)


if __name__ == "__main__":
    unittest.main()
