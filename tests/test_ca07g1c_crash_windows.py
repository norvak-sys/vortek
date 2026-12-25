"""CA07-G1-C: ergaenzende Faelle aus der HF03-Matrix (Fenster um den T4-Commit, Seal, Orphans)."""

from __future__ import annotations

if __name__ == "__main__":
    import _isolate  # noqa: F401,E402 - direkter Aufruf: Profilisolation
import threading
import unittest
from unittest import mock

from tests.ca07g1c_support import Crash, Env


class TestCrashWindows(unittest.TestCase):
    def setUp(self) -> None:
        self.env = Env()
        self.addCleanup(self.env.close)
        self.env.release()

    def _quarantine_and_challenge(self) -> dict:
        self.env.gateway.mode = "eof"
        self.env.ask()
        self.env.gateway.mode = "ok"
        ch = self.env.op("challenge")
        return {k: ch[k] for k in ("challengeId", "epoch", "digest")}

    def _die_before_persisting_report(self, point: str) -> None:
        def hook() -> None:
            self.env.lc.on_report = lambda: None      # Prozessende vor L1d
            self.env.gate.quarantine("late_report")
            raise Crash()

        body = self._quarantine_and_challenge()
        self.env.hook_actions[point] = hook
        with self.assertRaises(Crash):
            self.env.op("release", body)
        self.env.hook_actions.clear()
        self.env.restart(clean=False)

    def test_h_f01_07_orphan_from_the_future_is_stale(self) -> None:
        seq = self.env.lc._seq
        self.env.lc._append("lifecycle.release_authorized", prev_state_seq=seq + 9, state_seq=seq + 10,
                            state_hash="0" * 64, epoch=1)
        self.env.restart()
        self.assertIn("lifecycle_state_stale", self.env.reasons())

    def test_h_f04_04_report_before_commit_and_process_death(self) -> None:
        self._die_before_persisting_report("t4.before_commit")
        self.assertIn("backend_end_unconfirmed", self.env.reasons())
        self.assertNotEqual(self.env.ask()[0], 200)

    def test_h_f04_07_window_ua_is_still_closed_by_missing_clean_stop(self) -> None:
        self._die_before_persisting_report("t4.after_commit")
        self.assertNotIn("late_report", self.env.reasons(), "die Meldung selbst geht verloren (U-A)")
        self.assertIn("unclean_shutdown", self.env.reasons())
        self.assertNotEqual(self.env.ask()[0], 200)

    def test_h_f04_08_restrictive_write_fails_after_commit(self) -> None:
        broken = mock.patch.object(self.env.lc.journal, "write", side_effect=OSError("disk"))
        self.addCleanup(mock.patch.stopall)

        def hook() -> None:
            broken.start()
            self.env.gate.quarantine("late_report")

        body = self._quarantine_and_challenge()
        self.env.hook_actions["t4.after_commit"] = hook
        self.env.op("release", body)
        self.env.hook_actions.clear()
        self.assertTrue(self.env.lc.journal_degraded)
        self.assertFalse(self.env.gate.try_acquire())
        broken.stop()

    def test_h_f04_10_parallel_reports(self) -> None:
        epoch = self.env.gate.quarantine_epoch
        threads = [threading.Thread(target=self.env.gate.quarantine, args=(f"r{i}",)) for i in range(6)]
        for thread in threads:
            thread.start()
        for thread in threads:
            thread.join(10)
        self.assertEqual(self.env.gate.quarantine_epoch, epoch + 6)
        persisted = self.env.body()
        self.assertEqual(persisted["epoch"], epoch + 6)
        self.assertEqual({r["reason"] for r in persisted["quarantine"]["reports"]}, {f"r{i}" for i in range(6)})

    def test_h_f05_07_death_between_seal_and_clean_stop(self) -> None:
        self.assertTrue(self.env.seal()["attested"])
        self.env.restart(clean=False)
        self.assertIsNotNone(self.env.body()["sealed"])
        self.assertIn("rollback_return", self.env.reasons())
        self.assertNotIn("lifecycle_state_stale", self.env.reasons())


if __name__ == "__main__":
    unittest.main()
