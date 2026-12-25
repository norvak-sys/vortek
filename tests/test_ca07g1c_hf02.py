"""CA07-G1-C-HF02: Abnahmekriterien A1-B2 (AC01 FINITE_ACCEPTANCE_CRITERIA.md).

B1 laeuft mit einem zweiten echten Prozess. Nur synthetische Fixtures.
"""

from __future__ import annotations

if __name__ == "__main__":
    import _isolate  # noqa: F401,E402 - direkter Aufruf: Profilisolation
import json
import os
import shutil
import subprocess
import sys
import unittest
from pathlib import Path

from evolution_platform.vortek.lifecycle_store import verify_sealed_for_legacy
from tests.ca07g1c_support import Env

ROOT = Path(__file__).resolve().parents[1]

# Zweiter Prozess: protokolliert je Kommando, ob seine Instanz zulassungsfaehig ist.
_PEER = r'''
import json, sys
from pathlib import Path
from evolution_platform.runtime_manager import UnifiedRuntimeManager
from evolution_platform.resource_coordinator import ResourceCoordinator
from evolution_platform.server import PlatformStateStore

mode, state_dir, audit = sys.argv[1:4]
rc = ResourceCoordinator()
store = PlatformStateStore(
    runtime_manager=UnifiedRuntimeManager(resource_coordinator=rc, gateway_port=1, voice_port=1),
    resource_coordinator=rc, identity_mode=mode, lifecycle_dir=Path(state_dir),
    lifecycle_audit_path=Path(audit))
gate = store.inference_gate

def admit():
    ticket = gate.try_acquire()
    if ticket:
        gate.mark_outcome("not_sent")
        gate.release()
    return bool(ticket)

def report():
    owner = store.lifecycle.owner.held if store.lifecycle else getattr(gate, "_mode_owner", None) is not None
    print(json.dumps({"admit": admit(), "owner": owner, "block": gate._hard_block}), flush=True)

report()
for line in sys.stdin:
    if line.strip() == "exit":
        break
    if line.strip() == "crash":
        import os; os._exit(3)
    report()
store.close_lifecycle()
'''


class _Peer:
    def __init__(self, env: Env, mode: str) -> None:
        environment = dict(os.environ, PYTHONDONTWRITEBYTECODE="1")
        environment["PYTHONPATH"] = os.pathsep.join([str(ROOT), environment.get("PYTHONPATH", "")])
        self.proc = subprocess.Popen(
            [sys.executable, "-c", _PEER, mode, str(env.state_dir), str(env.audit_path)],
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, cwd=str(ROOT), env=environment, text=True,
        )
        self.first = self._read()

    def _read(self) -> dict:
        return json.loads(self.proc.stdout.readline())

    def again(self) -> dict:
        self.proc.stdin.write("admit\n")
        self.proc.stdin.flush()
        return self._read()

    def stop(self, command: str = "exit") -> None:
        if self.proc.poll() is None:
            self.proc.stdin.write(command + "\n")
            self.proc.stdin.flush()
        self.proc.wait(timeout=30)
        self.proc.stdin.close()
        self.proc.stdout.close()


def _admit(gate) -> bool:
    ticket = gate.try_acquire()
    if ticket:
        gate.mark_outcome("not_sent")
        gate.release()
    return bool(ticket)


class _Base(unittest.TestCase):
    def setUp(self) -> None:
        self.env = Env()
        self.addCleanup(self.env.close)
        self.env.release()
        self.env.restart()
        self.assertTrue(_admit(self.env.gate))
        self.peers: list[_Peer] = []
        self.addCleanup(lambda: [p.stop() for p in self.peers])

    def peer(self, mode: str) -> _Peer:
        peer = _Peer(self.env, mode)
        self.peers.append(peer)
        return peer

    def fault(self, point: str, *, always: bool = False) -> list:
        state = [True]

        def boom() -> None:
            if state and state[0]:
                if not always:
                    state[0] = False
                state.append(1)
                raise OSError("injected")
        self.env.hook_actions[point] = boom
        return state

    def assert_chain_consistent(self) -> None:
        records = self.env.lc.audit.records()   # prueft die Hash-Kette
        sequences = [r["state_seq"] for r in records
                     if r["record_class"] != "D" and r.get("state_seq") is not None
                     and r["event_type"] not in ("lifecycle.sealed", "lifecycle.release_authorized")]
        self.assertEqual(sequences, sorted(set(sequences)), "S-Sequenz doppelt vergeben")


class TestA1CheckpointRecovery(_Base):
    def _start_with_fault(self, point: str, **kw) -> list:
        state = self.fault(point, **kw)
        self.env.restart()
        self.assertGreater(len(state), 1, "Fehler wurde nicht ausgeloest")
        return state

    def _recovers(self) -> None:
        self.assertTrue(_admit(self.env.gate))
        self.assertFalse(self.env.lc.audit_degraded)
        self.assertFalse(self.env.lc._checkpoint_due)
        self.assertFalse(self.env.gate.is_quarantined(), self.env.reasons())
        self.assert_chain_consistent()
        self.env.restart()
        self.assertTrue(_admit(self.env.gate))
        self.assertFalse(self.env.gate.is_quarantined(), self.env.reasons())

    def test_transient_fault_before_record(self):
        self._start_with_fault("audit.before:lifecycle.checkpoint")
        self._recovers()

    def test_transient_fault_after_record_was_written(self):
        self._start_with_fault("audit.after:lifecycle.checkpoint")
        self._recovers()

    def test_transient_journal_fault_while_rebinding(self):
        """Neubindung scheitert vor der Veroeffentlichung bzw. danach (vor dem Read-back)."""
        for point in ("journal.before_rename", "journal.after_rename"):
            with self.subTest(point=point):
                fired: list = []

                def arm(point=point, fired=fired) -> None:
                    if not fired:
                        def once() -> None:
                            if len(fired) == 1:
                                fired.append(2)
                                raise OSError("injected")
                        fired.append(1)
                        self.env.hook_actions[point] = once

                self.env.hook_actions["audit.after:lifecycle.checkpoint"] = arm
                self.env.restart()
                self.assertEqual(fired, [1, 2], "Journalfehler wurde nicht ausgeloest")
                self.env.hook_actions.clear()
                self._recovers()

    def test_persistent_fault_keeps_admission_closed_then_recovers(self):
        for point in ("audit.before:lifecycle.checkpoint", "audit.after:lifecycle.checkpoint"):
            with self.subTest(point=point):
                self._start_with_fault(point, always=True)
                for _ in range(3):
                    self.env.clock.now += 100
                    self.assertFalse(_admit(self.env.gate))
                    self.assertEqual(self.env.lc.status()["blocked"], "audit_degraded")
                del self.env.hook_actions[point]
                self._recovers()

    def test_quarantine_stays_effective_during_recovery(self):
        self.env.gate.quarantine("synthetic_report")
        self.fault("audit.before:lifecycle.checkpoint")
        self.env.restart()
        for _ in range(3):
            self.assertFalse(_admit(self.env.gate))
        self.assertIn("synthetic_report", self.env.reasons())


class TestA2SealFailureThenAbort(_Base):
    def _seal_fails(self, point: str) -> None:
        self.fault(point)
        with self.assertRaises(Exception) as caught:
            self.env.seal()
        self.assertEqual(getattr(caught.exception, "code", None), "audit_write_failed")
        self.assertFalse(_admit(self.env.gate), "Seal-Fence muss bis seal-abort gelten")
        self.env.op("seal-abort")

    def _check(self, point: str) -> None:
        self._seal_fails(point)
        self.assertTrue(_admit(self.env.gate))
        self.assertFalse(self.env.gate.is_quarantined(), self.env.reasons())
        self.assert_chain_consistent()
        self.env.restart()
        self.assertTrue(_admit(self.env.gate))
        self.assertFalse(self.env.gate.is_quarantined(), self.env.reasons())

    def test_fault_before_record(self):
        self._check("audit.before:lifecycle.sealed")

    def test_fault_after_record(self):
        self._check("audit.after:lifecycle.sealed")

    def test_remaining_quarantine_still_blocks(self):
        self._seal_fails("audit.after:lifecycle.sealed")
        self.env.gate.quarantine("synthetic_report")
        self.assertFalse(_admit(self.env.gate))
        self.assertIn("synthetic_report", self.env.reasons())

    def test_unconfirmed_inflight_is_not_dropped(self):
        ticket = self.env.gate.try_acquire()
        self.assertTrue(ticket)
        self.env.lc.audit_degraded = True
        self.assertTrue(self.env.lc.ready())
        self.assertEqual(len(self.env.lc._last_body["inflight"]), 1)
        self.env.gate.mark_outcome("not_sent")
        self.env.gate.release()


class TestB1Exclusive(_Base):
    def test_strict_first_sealed_and_running_blocks_legacy(self):
        self.env.seal()
        legacy = self.peer("legacy")
        self.assertEqual(legacy.first, {"admit": False, "owner": False, "block": "lifecycle_owned_by_other"})
        self.env.release()   # Operatorfreigabe beim Owner
        self.assertTrue(_admit(self.env.gate))
        self.assertFalse(legacy.again()["admit"])

    def test_legacy_first_blocks_strict(self):
        self.env.seal()
        self.env.store.close_lifecycle()
        legacy = self.peer("legacy")
        self.assertEqual(legacy.first, {"admit": True, "owner": True, "block": None})
        strict = self.peer("strict")
        self.assertFalse(strict.first["admit"])
        self.assertFalse(strict.first["owner"])
        self.assertTrue(legacy.again()["admit"])
        self.assertFalse(strict.again()["admit"])

    def test_legacy_first_without_journal_blocks_strict(self):
        fresh = Env()
        self.addCleanup(fresh.close)
        fresh.store.close_lifecycle()
        for name in fresh.state_dir.glob("*"):
            name.unlink()
        self.env = fresh
        legacy = self.peer("legacy")
        self.assertTrue(legacy.first["admit"])
        strict = self.peer("strict")
        self.assertFalse(strict.first["owner"])
        self.assertFalse(strict.first["admit"])


class TestB2Handover(_Base):
    def test_seal_legacy_strict_round_trip(self):
        self.env.seal()
        self.env.store.close_lifecycle()
        legacy = self.peer("legacy")
        self.assertTrue(legacy.first["admit"])
        legacy.stop()
        self.env.store = self.env.start()
        self.assertTrue(self.env.lc.owner.held)
        self.assertIn("rollback_return", self.env.reasons())
        self.assertFalse(_admit(self.env.gate))

    def test_unsealed_journal_keeps_legacy_closed_and_frees_lock(self):
        self.env.store.close_lifecycle()
        legacy = self.peer("legacy")
        self.assertEqual(
            legacy.first, {"admit": False, "owner": False, "block": "lifecycle_downgrade_requires_seal"}
        )
        self.env.store = self.env.start()   # Sperre trotz laufendem Legacy-Prozess frei
        self.assertTrue(self.env.lc.owner.held)

    def test_inconsistent_seal_keeps_legacy_closed(self):
        self.env.seal()
        self.env.store.close_lifecycle()
        self.env.audit_path.unlink()
        legacy = self.peer("legacy")
        self.assertEqual(legacy.first["block"], "lifecycle_downgrade_requires_seal")

    def test_process_end_releases_lock(self):
        self.env.seal()
        self.env.store.close_lifecycle()
        legacy = self.peer("legacy")
        self.assertTrue(legacy.first["owner"])
        legacy.stop("crash")
        self.env.store = self.env.start()
        self.assertTrue(self.env.lc.owner.held)

    def test_close_waits_for_running_inference(self):
        self.env.seal()
        self.env.store.close_lifecycle()
        store = self.env.start(mode="legacy")
        self.assertTrue(store.inference_gate.try_acquire())
        store.close_lifecycle()
        self.assertFalse(store.inference_gate.try_acquire())
        blocked = self.peer("strict")
        self.assertFalse(blocked.first["owner"], "Sperre waehrend laufender Inferenz abgegeben")
        store.inference_gate.release()
        self.assertTrue(self.peer("strict").first["owner"])

    def test_failed_server_start_releases_lock(self):
        from evolution_platform.server import create_platform_server

        self.env.seal()
        self.env.store.close_lifecycle()
        with self.assertRaises(ValueError):
            create_platform_server(
                port=0, auth_token="a" * 40, voice_token="v" * 40, voice_channel_token="v" * 40,
                identity_mode="legacy", lifecycle_dir=self.env.state_dir,
                lifecycle_audit_path=self.env.audit_path,
            )
        self.assertTrue(self.peer("strict").first["owner"])


# Versiegelt in einem eigenen Prozess und beendet ihn hart, ohne geordneten Stopp.
_SEAL_AND_DIE = r'''
import json, os
from tests.ca07g1c_support import Env
env = Env()
env.release()
env.seal()
env.gateway.close()
print(json.dumps([str(env.dir), str(env.state_dir), str(env.audit_path)]), flush=True)
os._exit(3)
'''


class TestClosureStrictDrain(_Base):
    def test_close_with_active_worker_keeps_owner_until_finalized(self):
        gate, lc = self.env.gate, self.env.lc
        self.assertTrue(gate.try_acquire())
        self.env.store.close_lifecycle()
        self.assertTrue(lc.owner.held, "Strict-Sperre waehrend aktivem Worker abgegeben")
        self.assertFalse(gate.try_acquire(), "Admission waehrend des Schliessens")
        self.assertEqual(self.peer("legacy").first["block"], "lifecycle_owned_by_other")
        self.assertFalse(self.peer("strict").first["owner"])
        self.assertNotEqual(self.env.events()[-1] if lc.audit else "", "lifecycle.clean_stop")

        gate.mark_outcome("done")
        gate.release()
        self.assertFalse(lc.owner.held)
        body = lc.journal.load()[1]
        self.assertTrue(body["clean"])
        self.assertEqual(body["inflight"], [])
        self.assertEqual(lc.audit.records()[-1]["event_type"], "lifecycle.clean_stop")
        self.env.store = self.env.start()
        self.assertTrue(_admit(self.env.gate), self.env.reasons())

    def test_unconfirmed_worker_end_releases_owner_without_clean_stop(self):
        gate, lc = self.env.gate, self.env.lc
        self.assertTrue(gate.try_acquire())
        self.env.store.close_lifecycle()
        gate.release()   # kein Ergebnis: Backend-Ende unbestaetigt
        self.assertFalse(lc.owner.held)
        self.assertFalse(lc.journal.load()[1]["clean"])
        self.env.store = self.env.start()
        self.assertFalse(_admit(self.env.gate))
        self.assertIn("backend_end_unconfirmed", self.env.reasons())

    def test_idle_close_releases_owner_immediately_and_is_repeatable(self):
        lc = self.env.lc
        self.env.store.close_lifecycle()
        self.env.store.close_lifecycle()
        self.assertFalse(lc.owner.held)
        self.assertEqual(lc.audit.records()[-1]["event_type"], "lifecycle.clean_stop")


class TestClosureHandover(_Base):
    def _legacy_block(self) -> str | None:
        return self.peer("legacy").first["block"]

    def test_attested_seal_before_stop_is_not_a_handover(self):
        self.env.seal()
        self.assertEqual(
            verify_sealed_for_legacy(self.env.state_dir, self.env.audit_path), "journal_not_stopped"
        )

    def test_process_loss_between_seal_and_stop_keeps_legacy_closed(self):
        environment = dict(os.environ, PYTHONDONTWRITEBYTECODE="1")
        environment["PYTHONPATH"] = os.pathsep.join([str(ROOT), environment.get("PYTHONPATH", "")])
        done = subprocess.run(
            [sys.executable, "-c", _SEAL_AND_DIE], cwd=str(ROOT), env=environment,
            capture_output=True, text=True, timeout=60,
        )
        self.assertEqual(done.returncode, 3, done.stderr)
        base, state_dir, audit_path = json.loads(done.stdout.splitlines()[-1])
        self.addCleanup(shutil.rmtree, base, True)
        self.env.store.close_lifecycle()
        self.env.state_dir, self.env.audit_path = Path(state_dir), Path(audit_path)
        self.assertEqual(self._legacy_block(), "lifecycle_downgrade_requires_seal")
        strict = self.peer("strict")   # Journal bleibt fuer Strict gueltig
        self.assertTrue(strict.first["owner"])
        self.assertFalse(strict.first["admit"])

    def test_missing_clean_stop_record_keeps_legacy_closed(self):
        self.env.seal()
        self.fault("audit.before:lifecycle.clean_stop")
        self.env.store.close_lifecycle()
        self.assertEqual(
            verify_sealed_for_legacy(self.env.state_dir, self.env.audit_path), "clean_stop_missing"
        )
        self.assertEqual(self._legacy_block(), "lifecycle_downgrade_requires_seal")

    def test_orderly_handover_is_admitted(self):
        self.env.seal()
        self.env.store.close_lifecycle()
        self.assertIsNone(verify_sealed_for_legacy(self.env.state_dir, self.env.audit_path))
        self.assertTrue(self.peer("legacy").first["admit"])


if __name__ == "__main__":
    unittest.main()
