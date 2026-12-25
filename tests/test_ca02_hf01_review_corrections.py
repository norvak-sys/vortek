"""CA02-HF01 - Independent Review Corrections: deterministische Regressionstests."""

from __future__ import annotations

if __name__ == "__main__":
    import _isolate  # noqa: F401,E402 - direkter Aufruf: Profilisolation
import copy
import dataclasses
import sys
import threading
import time
import unittest
from datetime import datetime, timezone
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parent.parent
if str(REPO_ROOT) not in sys.path:
    sys.path.insert(0, str(REPO_ROOT))

from evolution_platform.vortek.activity import ActivitySink
from evolution_platform.vortek.audit import AuditLog, MemoryAuditBackend
from evolution_platform.vortek.contracts import (
    canonical_sha256,
    descriptor_sha256,
    validate_action_result,
    validate_loop_guard_state,
)
from evolution_platform.vortek.engine import ActionEngine
from evolution_platform.vortek.loop_guard import (
    GuardedActionRunner,
    LoopGuard,
    LoopGuardConfig,
)
from evolution_platform.vortek.policy import PolicyEngine, PrincipalContext
from evolution_platform.vortek.principals import AuthError, TrustedPrincipalService
from evolution_platform.vortek.registry import (
    CapabilityRegistry,
    build_default_registry,
    load_registry_documents,
)

FIXED_NOW = datetime(2026, 12, 20, 10, 15, 0, tzinfo=timezone.utc)
SESSION_ID = "ses_9f8e7d6c5b4a3210"
DEVICE_ID = "local-desktop"


def fixed_clock() -> datetime:
    return FIXED_NOW


def make_request(**overrides):
    doc = {
        "schema": "vortek.action.v1",
        "document_type": "action_request",
        "request_id": "req_1234abcd5678ef90",
        "trace": {
            "trace_id": "tr_a1b2c3d4e5f60718",
            "span_id": "sp_1a2b",
            "correlation_id": "cor_0a1b2c3d4e5f",
            "session_id": SESSION_ID,
            "device_id": DEVICE_ID,
            "cascade_depth": 0,
        },
        "action_id": "system.read_status",
        "action_version": "0.1.0",
        "parameters": {},
        "requester": {
            "actor": "user",
            "component": "cognitive-core",
            "device_id": DEVICE_ID,
        },
        "created_at_utc": "2026-12-20T10:15:00Z",
    }
    doc.update(overrides)
    return doc


def make_snapshot():
    return {
        "present": True,
        "captured_at_utc": "2026-12-20T10:15:00.000Z",
        "source_updated_at_utc": "2026-12-20T10:15:00.000Z",
        "state_version": 7,
        "operating_state": {
            "power_profile": "active",
            "connectivity_mode": "hybrid",
            "conversation_state": "idle",
            "device_state": {"gaming_detected": False},
            "overlays": {"diagnostic": False, "maintenance": False, "learning": False},
        },
    }


def make_auth(**kwargs):
    return TrustedPrincipalService(clock=fixed_clock, **kwargs)


def issue(auth, role="owner"):
    return auth.issue_credential(
        actor="owner", role=role, session_id=SESSION_ID, device_id=DEVICE_ID, ttl_seconds=300
    )


def make_engine(*, snapshot=None, registry=None, auth=None, audit=None, **kwargs):
    reg = registry or build_default_registry(integrity_mode="development_unsigned", clock=fixed_clock)
    provider = snapshot if callable(snapshot) else (lambda: snapshot if snapshot is not None else make_snapshot())
    return ActionEngine(
        registry=reg,
        policy=PolicyEngine(),
        snapshot_provider=provider,
        clock=fixed_clock,
        auth_service=auth,
        audit_log=audit,
        **kwargs,
    )


def make_slow_registry(timeout_ms=20, sleep_seconds=0.25, counter=None):
    manifest_doc, catalog_doc = load_registry_documents()
    cat = copy.deepcopy(catalog_doc)
    desc = next(d for d in cat["actions"] if d["action_id"] == "system.read_status")
    desc["resource_requirements"]["timeout_ms"] = timeout_ms
    desc["resource_requirements"]["max_runtime_ms"] = 1000
    lock = threading.Lock()
    state = counter if counter is not None else {"active": 0, "max_active": 0, "started": 0}

    def slow_handler(_provider, _now, _max_age):
        with lock:
            state["active"] += 1
            state["started"] += 1
            state["max_active"] = max(state["max_active"], state["active"])
        time.sleep(sleep_seconds)
        with lock:
            state["active"] -= 1
        return make_snapshot()

    specs = [{
        "action_id": "system.read_status",
        "version": "0.1.0",
        "descriptor_sha256": descriptor_sha256(desc),
        "handler": slow_handler,
    }]
    return CapabilityRegistry(manifest_doc, cat, handler_specs=specs), state


class TestHF01WorkerLifetime(unittest.TestCase):
    def test_r01_worker_slot_held_until_handler_ends_no_limit_overflow(self):
        counter = {"active": 0, "max_active": 0, "started": 0}
        reg, state = make_slow_registry(timeout_ms=20, sleep_seconds=0.25, counter=counter)
        auth = make_auth()
        engine = make_engine(registry=reg, auth=auth, max_workers=1, max_queue=4, concurrency_wait_seconds=2.0)
        _, ctx = issue(auth, role="owner")
        statuses = []
        for i in range(3):
            res = engine.execute(ctx, make_request(request_id=f"req_{i:08x}1234"))
            statuses.append(res["status"])
        self.assertEqual(statuses, ["timed_out", "timed_out", "timed_out"])
        self.assertEqual(state["started"], 3)
        self.assertEqual(state["max_active"], 1, "physisches Worker-Limit darf nicht ueberschritten werden")
        self.assertEqual(engine.lingering_handlers, 1)
        self.assertEqual(engine.in_flight, 1)
        self.assertFalse(engine.drain(timeout_seconds=0.05))
        deadline = time.monotonic() + 1.5
        while engine.lingering_handlers > 0 and time.monotonic() < deadline:
            time.sleep(0.01)
        self.assertEqual(engine.lingering_handlers, 0)
        self.assertEqual(engine.in_flight, 0)
        self.assertTrue(engine.drain(timeout_seconds=0.5))
        self.assertEqual(state["active"], 0)

    def test_r01_queue_timeout_does_not_start_second_handler_while_lingering(self):
        counter = {"active": 0, "max_active": 0, "started": 0}
        reg, state = make_slow_registry(timeout_ms=20, sleep_seconds=0.25, counter=counter)
        auth = make_auth()
        engine = make_engine(registry=reg, auth=auth, max_workers=1, max_queue=4, concurrency_wait_seconds=0.05)
        _, ctx = issue(auth, role="owner")
        first = engine.execute(ctx, make_request(request_id="req_111111111234"))
        self.assertEqual(first["status"], "timed_out")
        self.assertEqual(engine.lingering_handlers, 1)
        second = engine.execute(ctx, make_request(request_id="req_222222222234"))
        self.assertEqual(second["status"], "failed")
        self.assertEqual(second["error"]["code"], "queue_timeout")
        self.assertEqual(state["started"], 1)
        self.assertEqual(state["max_active"], 1)
        self.assertFalse(engine.drain(timeout_seconds=0.05))
        deadline = time.monotonic() + 1.0
        while engine.lingering_handlers > 0 and time.monotonic() < deadline:
            time.sleep(0.01)
        self.assertTrue(engine.drain(timeout_seconds=0.5))

    def test_r01_drain_waits_for_lingering_handler_and_then_succeeds(self):
        counter = {"active": 0, "max_active": 0, "started": 0}
        reg, _state = make_slow_registry(timeout_ms=20, sleep_seconds=0.2, counter=counter)
        auth = make_auth()
        engine = make_engine(registry=reg, auth=auth, max_workers=1, max_queue=2)
        _, ctx = issue(auth, role="owner")
        res = engine.execute(ctx, make_request())
        self.assertEqual(res["status"], "timed_out")
        t0 = time.monotonic()
        self.assertTrue(engine.drain(timeout_seconds=1.0))
        elapsed = time.monotonic() - t0
        self.assertGreaterEqual(elapsed, 0.1)
        self.assertEqual(engine.lingering_handlers, 0)
        self.assertEqual(engine.in_flight, 0)


class TestHF01LoopClock(unittest.TestCase):
    def _guard(self, **kwargs):
        return LoopGuard(
            activity_id="act_0123456789abcdef",
            trace_id="tr_a1b2c3d4e5f60718",
            clock=fixed_clock,
            **kwargs,
        )

    def test_r02_monotonic_clock_blocks_elapsed_zero_bypass(self):
        now = [100.0]
        g = self._guard(config=LoopGuardConfig(max_time_ms=5), monotonic=lambda: now[0])
        now[0] = 100.020
        self.assertFalse(g.can_start_step(elapsed_ms=0))
        snap = g.snapshot()
        self.assertEqual(snap["state"], "stopped")
        self.assertEqual(snap["stop_reason"], "time_budget")
        self.assertGreaterEqual(snap["elapsed_ms"], 20)
        self.assertEqual(snap["remaining_time_ms"], 0)
        self.assertEqual(validate_loop_guard_state(snap), [])

    def test_r02_external_elapsed_cannot_extend_or_rewind_budget(self):
        now = [100.0]
        g = self._guard(config=LoopGuardConfig(max_time_ms=100, max_no_progress=20), monotonic=lambda: now[0])
        now[0] = 100.050
        snap = g.evaluate_step(
            action_signature="a", result_signature="r", target_progress=False, elapsed_ms=0
        )
        self.assertEqual(snap["elapsed_ms"], 50)
        self.assertEqual(snap["remaining_time_ms"], 50)
        # Negative/kleine externe Werte duerfen das Budget nicht verlaengern.
        snap2 = g.evaluate_step(
            action_signature="b", result_signature="r2", target_progress=False, elapsed_ms=-1000
        )
        self.assertGreaterEqual(snap2["elapsed_ms"], 50)
        self.assertEqual(snap2["remaining_time_ms"], 50)
        now[0] = 100.200
        self.assertFalse(g.can_start_step(elapsed_ms=0))
        self.assertEqual(g.snapshot()["stop_reason"], "time_budget")

    def test_r02_remaining_budget_checked_after_step(self):
        values = [0.0, 0.001, 0.020]
        idx = [0]

        def mono():
            value = values[min(idx[0], len(values) - 1)]
            idx[0] += 1
            return value

        g = self._guard(config=LoopGuardConfig(max_time_ms=10, max_no_progress=20), monotonic=mono)
        snap = g.evaluate_step(
            action_signature="a", result_signature="r", target_progress=False, elapsed_ms=0
        )
        self.assertEqual(snap["step_count"], 1)
        self.assertEqual(snap["state"], "stopped")
        self.assertEqual(snap["stop_reason"], "time_budget")
        self.assertGreaterEqual(snap["elapsed_ms"], 20)
        self.assertEqual(snap["remaining_time_ms"], 0)

    def test_r02_clock_anomaly_backwards_and_invalid_values_do_not_extend(self):
        now = [100.0]
        g = self._guard(config=LoopGuardConfig(max_time_ms=100, max_no_progress=20), monotonic=lambda: now[0])
        now[0] = 100.050
        g.evaluate_step(action_signature="a", result_signature="r", target_progress=False, elapsed_ms=0)
        now[0] = 99.0  # Clock springt rueckwaerts
        snap = g.evaluate_step(
            action_signature="b", result_signature="r2", target_progress=False, elapsed_ms=float("nan")
        )
        self.assertGreaterEqual(snap["elapsed_ms"], 50)
        self.assertEqual(snap["state"], "active")
        snap2 = g.evaluate_step(
            action_signature="c", result_signature="r3", target_progress=False, elapsed_ms="invalid"
        )
        self.assertGreaterEqual(snap2["elapsed_ms"], 50)
        self.assertTrue(g.can_start_step(elapsed_ms=0))
        now[0] = 100.200
        self.assertFalse(g.can_start_step(elapsed_ms=0))
        self.assertEqual(g.snapshot()["stop_reason"], "time_budget")


class TestHF01VerifiedProgress(unittest.TestCase):
    def _guard(self, **kwargs):
        return LoopGuard(
            activity_id="act_0123456789abcdef",
            trace_id="tr_a1b2c3d4e5f60718",
            clock=fixed_clock,
            **kwargs,
        )

    def test_r03_failed_claim_without_evidence_does_not_reset_progress(self):
        g = self._guard(config=LoopGuardConfig(max_no_progress=3, max_retries=20))
        for i in range(2):
            g.evaluate_step(
                action_signature=f"a{i}", result_signature=f"r{i}",
                success=False, target_progress=False,
            )
        snap = g.evaluate_step(
            action_signature="a2", result_signature="r2",
            success=False, target_progress=True, progress_evidence="planner says done",
        )
        self.assertEqual(snap["no_progress_steps"], 3)
        self.assertEqual(snap["state"], "stopped")
        self.assertEqual(snap["stop_reason"], "no_progress")
        self.assertTrue(snap["last_target_claim"])
        self.assertFalse(snap["last_target_progress"])
        self.assertFalse(snap["last_success"])
        self.assertEqual(snap["last_progress_evidence"], "planner says done")
        self.assertEqual(validate_loop_guard_state(snap), [])

    def test_r03_unchanged_result_cannot_reset_progress_even_with_goal_check(self):
        g = self._guard(
            config=LoopGuardConfig(max_no_progress=3, max_retries=20),
            goal_check=lambda _obs: True,
        )
        first = g.evaluate_step(
            action_signature="same-action", result_signature="same-result",
            state_fingerprint="same-state", success=True,
            target_progress=True, progress_evidence="unchanged",
        )
        self.assertTrue(first["last_target_progress"])
        for _ in range(3):
            snap = g.evaluate_step(
                action_signature="same-action", result_signature="same-result",
                state_fingerprint="same-state", success=True,
                target_progress=True, progress_evidence="unchanged",
            )
            self.assertFalse(snap["last_target_progress"])
        self.assertEqual(snap["no_progress_steps"], 3)
        self.assertEqual(snap["state"], "stopped")
        self.assertEqual(snap["stop_reason"], "no_progress")

    def test_r03_deterministic_goal_check_verifies_progress(self):
        g = self._guard(
            config=LoopGuardConfig(max_no_progress=3, max_retries=20),
            goal_check=lambda obs: (
                obs["success"]
                and obs["state_fingerprint"] == "target-state"
                and obs["progress_evidence"] == "state_version=8"
            ),
        )
        for i in range(2):
            g.evaluate_step(
                action_signature=f"a{i}", result_signature=f"r{i}",
                success=True, target_progress=False,
            )
        self.assertEqual(g.snapshot()["no_progress_steps"], 2)
        snap = g.evaluate_step(
            action_signature="a2", result_signature="r2",
            state_fingerprint="target-state", success=True,
            target_progress=True, progress_evidence="state_version=8",
        )
        self.assertEqual(snap["no_progress_steps"], 0)
        self.assertTrue(snap["last_target_progress"])
        self.assertTrue(snap["last_target_claim"])
        self.assertTrue(snap["last_success"])
        self.assertEqual(snap["last_progress_evidence"], "state_version=8")
        self.assertEqual(snap["state"], "active")
        # Fehlgeschlagener Schritt mit passender Evidenz bleibt Nicht-Fortschritt.
        snap2 = g.evaluate_step(
            action_signature="a3", result_signature="r3",
            state_fingerprint="target-state", success=False,
            target_progress=True, progress_evidence="state_version=8",
        )
        self.assertEqual(snap2["no_progress_steps"], 1)
        self.assertFalse(snap2["last_target_progress"])

    def test_r03_goal_check_exception_fails_closed(self):
        def broken(_obs):
            raise RuntimeError("goal check failed")

        g = self._guard(
            config=LoopGuardConfig(max_no_progress=3, max_retries=20),
            goal_check=broken,
        )
        snap = g.evaluate_step(
            action_signature="a", result_signature="r",
            state_fingerprint="s", success=True, target_progress=True,
        )
        self.assertEqual(snap["no_progress_steps"], 1)
        self.assertFalse(snap["last_target_progress"])
        self.assertEqual(snap["state"], "active")

    def test_r03_engine_does_not_mark_unverified_progress(self):
        auth = make_auth()
        audit = AuditLog(MemoryAuditBackend(), clock=fixed_clock)
        sink = ActivitySink(max_events=20, clock=fixed_clock)
        engine = ActionEngine(
            registry=build_default_registry(integrity_mode="development_unsigned", clock=fixed_clock),
            policy=PolicyEngine(),
            snapshot_provider=make_snapshot,
            activity_sink=sink,
            audit_log=audit,
            auth_service=auth,
            clock=fixed_clock,
        )
        _, ctx = issue(auth, role="owner")
        res = engine.execute(ctx, make_request())
        self.assertEqual(res["status"], "succeeded")
        self.assertEqual(validate_action_result(res), [])
        self.assertFalse(res["progress"]["made_progress"])
        result_events = [e for e in sink.events() if e["event_type"] == "action.result"]
        self.assertEqual(len(result_events), 1)
        self.assertFalse(result_events[0]["progress"]["made_progress"])
        last = audit.records()[-1]
        self.assertEqual(last["event_type"], "action.result")
        self.assertFalse(last["verified_progress"]["made_progress"])

    def test_r03_guarded_runner_verifies_progress_with_goal_check(self):
        base = make_snapshot()
        allowlisted_state = {
            "power_profile": "active",
            "connectivity_mode": "hybrid",
            "conversation_state": "idle",
            "gaming_detected": False,
            "overlays": {"diagnostic": False, "maintenance": False, "learning": False},
        }
        expected_fps = set()
        versions = [7, 8, 9]
        for ver in versions:
            expected_fps.add(canonical_sha256({"operating_state": allowlisted_state, "state_version": ver}))
        calls = {"n": 0}
        lock = threading.Lock()

        def next_snapshot():
            with lock:
                idx = min(calls["n"], len(versions) - 1)
                calls["n"] += 1
            snap = copy.deepcopy(base)
            snap["state_version"] = versions[idx]
            return snap

        auth = make_auth()
        engine = make_engine(snapshot=next_snapshot, auth=auth)
        _, ctx = issue(auth, role="owner")
        g = LoopGuard(
            activity_id="act_abcdef0123456789",
            trace_id="tr_a1b2c3d4e5f60718",
            config=LoopGuardConfig(max_no_progress=3, max_retries=20),
            clock=fixed_clock,
            goal_check=lambda obs: obs["success"] and obs["state_fingerprint"] in expected_fps,
        )
        runner = GuardedActionRunner(engine, g)
        for i in range(3):
            out = runner.run_step(
                ctx, make_request(request_id=f"req_{i:08x}1234"), target_progress=True
            )
            self.assertEqual(out["action_result"]["status"], "succeeded")
            self.assertFalse(out["action_result"]["progress"]["made_progress"])
            self.assertEqual(out["loop_guard"]["no_progress_steps"], 0)
            self.assertTrue(out["loop_guard"]["last_target_progress"])
        self.assertEqual(out["loop_guard"]["step_count"], 3)
        self.assertEqual(out["loop_guard"]["state"], "active")


class TestHF01TerminalState(unittest.TestCase):
    def _guard(self):
        return LoopGuard(
            activity_id="act_0123456789abcdef",
            trace_id="tr_a1b2c3d4e5f60718",
            clock=fixed_clock,
        )

    def test_r04_completed_is_immutable_and_cancel_idempotent(self):
        g = self._guard()
        self.assertEqual(g.complete()["state"], "completed")
        snap = g.cancel()
        self.assertEqual(snap["state"], "completed")
        self.assertNotIn("stop_reason", snap)
        self.assertEqual(g.stop("user_cancel")["state"], "completed")
        self.assertEqual(g.complete()["state"], "completed")
        self.assertFalse(any(e["event_type"] == "loop.stopped" for e in g.events()))
        self.assertEqual(validate_loop_guard_state(g.snapshot()), [])

    def test_r04_stopped_is_immutable_and_complete_idempotent(self):
        g = self._guard()
        snap = g.cancel()
        self.assertEqual(snap["state"], "stopped")
        self.assertEqual(snap["stop_reason"], "user_cancel")
        self.assertEqual(g.complete()["state"], "stopped")
        self.assertEqual(g.cancel()["state"], "stopped")
        self.assertEqual(g.stop("step_limit")["stop_reason"], "user_cancel")
        stopped_events = [e for e in g.events() if e["event_type"] == "loop.stopped"]
        self.assertEqual(len(stopped_events), 1)
        self.assertEqual(validate_loop_guard_state(g.snapshot()), [])

    def test_r04_completed_exit_subplan_and_controls_are_noop(self):
        g = self._guard()
        g.enter_subplan("sub-1")
        self.assertEqual(g.complete()["state"], "completed")
        snap = g.exit_subplan()
        self.assertEqual(snap["state"], "completed")
        self.assertEqual(snap["subplan_depth"], 1)
        self.assertEqual(g.switch_strategy("other")["state"], "completed")
        self.assertEqual(g.enter_subplan("sub-2")["subplan_depth"], 1)
        self.assertEqual(validate_loop_guard_state(g.snapshot()), [])


class TestHF01AdditionalCorrections(unittest.TestCase):
    def _legacy_principal(self):
        return PrincipalContext(
            actor="owner",
            role="local_readonly",
            session_id=SESSION_ID,
            device_id=DEVICE_ID,
            component="platform-runtime",
            trust_zone="local_process",
        )

    def test_legacy_principal_requires_explicit_dev_config(self):
        legacy = self._legacy_principal()
        auth_default = make_auth()
        with self.assertRaises(AuthError) as ctx:
            auth_default.validate_context(legacy)
        self.assertEqual(ctx.exception.code, "identity_missing")
        engine_default = make_engine(auth=auth_default)
        res = engine_default.execute(legacy, make_request())
        self.assertEqual(res["status"], "denied")
        self.assertEqual(res["error"]["code"], "identity_missing")
        self.assertNotIn("action.started", [e["event_type"] for e in engine_default.activity_events()])

        # Auch ohne AuthService ist Legacy ohne explizite Konfiguration gesperrt.
        engine_no_auth = make_engine()
        res2 = engine_no_auth.execute(legacy, make_request())
        self.assertEqual(res2["status"], "denied")
        self.assertEqual(res2["error"]["code"], "identity_missing")

        # Explizite Testkonfiguration erlaubt den Legacy-Kontext.
        engine_dev = make_engine(allow_legacy_internal=True)
        self.assertEqual(engine_dev.execute(legacy, make_request())["status"], "succeeded")
        auth_dev = make_auth(allow_legacy_internal=True)
        self.assertEqual(auth_dev.validate_context(legacy), legacy)
        engine_auth_dev = make_engine(auth=auth_dev, allow_legacy_internal=True)
        self.assertEqual(engine_auth_dev.execute(legacy, make_request())["status"], "succeeded")

    def test_unverified_principal_is_not_emitted_as_activity_identity(self):
        auth = make_auth()
        engine = make_engine(auth=auth)
        _, owner_ctx = issue(auth, role="owner")
        forged = dataclasses.replace(owner_ctx, credential_id="crd_deadbeefdeadbeef")
        res = engine.execute(forged, make_request())
        self.assertEqual(res["status"], "denied")
        self.assertEqual(res["error"]["code"], "invalid_credential")
        events = [e for e in engine.activity_events() if e["activity_id"] == res["activity_id"]]
        self.assertTrue(events)
        for ev in events:
            self.assertEqual(ev["actor"]["role"], "anonymous")
            self.assertNotIn("principal_id", ev["actor"])
            self.assertNotIn("session_id", ev["actor"])
            self.assertNotIn("device_id", ev["actor"])
        denied_audit = [r for r in engine.audit_records() if r["activity_id"] == res["activity_id"]]
        self.assertTrue(denied_audit)
        self.assertTrue(all(r["principal"] is None for r in denied_audit))

        # Erfolgreicher, gepruefter Principal erscheint dagegen mit Identitaet.
        ok = engine.execute(owner_ctx, make_request(request_id="req_222222222234"))
        self.assertEqual(ok["status"], "succeeded")
        ok_events = [
            e for e in engine.activity_events()
            if e["activity_id"] == ok["activity_id"] and e["event_type"] == "policy.decided"
        ]
        self.assertEqual(ok_events[0]["actor"]["principal_id"], owner_ctx.principal_id)
        self.assertEqual(ok_events[0]["actor"]["role"], "owner")


if __name__ == "__main__":
    unittest.main(verbosity=2)
