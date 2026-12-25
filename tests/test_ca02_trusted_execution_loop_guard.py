"""CA02 - Trusted Execution, Loop Guard & Activity Inspector: automatisierte Tests."""

from __future__ import annotations

if __name__ == "__main__":
    import _isolate  # noqa: F401,E402 - direkter Aufruf: Profilisolation
import copy
import dataclasses
import http.client
import json
import os
import stat
import sys
import tempfile
import threading
import time
import unittest
from datetime import datetime, timedelta, timezone
from pathlib import Path
from unittest import mock

REPO_ROOT = Path(__file__).resolve().parent.parent
if str(REPO_ROOT) not in sys.path:
    sys.path.insert(0, str(REPO_ROOT))

from evolution_platform.resource_coordinator import ResourceCoordinator
from evolution_platform.runtime_manager import UnifiedRuntimeManager
from evolution_platform.server import create_platform_server
from evolution_platform.vortek.activity import ActivitySink
from evolution_platform.vortek.audit import (
    AuditError,
    AuditLog,
    JsonlAuditBackend,
    MemoryAuditBackend,
)
from evolution_platform.vortek.contracts import (
    canonical_sha256,
    descriptor_sha256,
    validate_action_descriptor,
    validate_action_result,
    validate_activity_event,
    validate_loop_guard_state,
)
from evolution_platform.vortek.engine import ActionEngine
from evolution_platform.vortek.handlers import make_builtin_handler_specs
from evolution_platform.vortek.registry import load_registry_documents
from evolution_platform.vortek.inspector import ActivityInspector
from evolution_platform.vortek.loop_guard import (
    GuardedActionRunner,
    LoopGuard,
    LoopGuardConfig,
    LoopGuardError,
)
from evolution_platform.vortek.policy import PolicyEngine, PrincipalContext
from evolution_platform.vortek.principals import AuthError, TrustedPrincipalService
from evolution_platform.vortek.registry import (
    CapabilityRegistry,
    RegistryConfig,
    build_default_registry,
)
from evolution_platform.vortek import schema_subset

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


def make_snapshot(captured: datetime = FIXED_NOW, source_updated: datetime | None = FIXED_NOW, **state_overrides):
    state = {
        "power_profile": "active",
        "connectivity_mode": "hybrid",
        "conversation_state": "idle",
        "device_state": {"gaming_detected": False},
        "overlays": {"diagnostic": False, "maintenance": False, "learning": False},
    }
    state.update(state_overrides)
    snap = {
        "present": True,
        "captured_at_utc": captured.strftime("%Y-%m-%dT%H:%M:%S.%f")[:-3] + "Z",
        "state_version": 7,
        "operating_state": state,
    }
    if source_updated is not None:
        snap["source_updated_at_utc"] = source_updated.strftime("%Y-%m-%dT%H:%M:%S.%f")[:-3] + "Z"
    return snap


def make_auth(now_list=None):
    if now_list is None:
        return TrustedPrincipalService(clock=fixed_clock)
    return TrustedPrincipalService(clock=lambda: now_list[0])


def issue(auth, role="owner", actor="owner", session_id=SESSION_ID, device_id=DEVICE_ID, ttl=300):
    return auth.issue_credential(
        actor=actor, role=role, session_id=session_id, device_id=device_id, ttl_seconds=ttl
    )


def make_engine(*, snapshot=None, clock=fixed_clock, registry=None, auth=None, audit=None, **kwargs):
    reg = registry or build_default_registry(integrity_mode="development_unsigned", clock=clock)
    provider = snapshot if callable(snapshot) else (lambda: snapshot if snapshot is not None else make_snapshot())
    return ActionEngine(
        registry=reg,
        policy=PolicyEngine(),
        snapshot_provider=provider,
        clock=clock,
        auth_service=auth,
        audit_log=audit,
        **kwargs,
    )


class TestCA02PrincipalArchitecture(unittest.TestCase):
    def test_valid_owner_and_observer_credentials_execute_read_status(self):
        auth = make_auth()
        engine = make_engine(auth=auth)
        for role in ("owner", "observer"):
            secret, ctx = issue(auth, role=role)
            authed = auth.authenticate(secret, session_id=SESSION_ID, device_id=DEVICE_ID)
            self.assertEqual(authed, ctx)
            self.assertEqual(authed.role, role)
            res = engine.execute(authed, make_request())
            self.assertEqual(validate_action_result(res), [])
            self.assertEqual(res["status"], "succeeded", res)
            self.assertEqual(res["resource_usage"]["model_calls"], 0)

    def test_missing_invalid_expired_revoked_credentials_are_denied(self):
        now = [FIXED_NOW]
        auth = make_auth(now)
        self.assertEqual(make_engine(auth=auth).execute(None, make_request())["error"]["code"], "identity_missing")
        for bad in ("", "Bearer shared-token", "vpc_bad_format", "vpc_00000000_deadbeef"):
            with self.assertRaises(AuthError) as ctx:
                auth.authenticate(bad, session_id=SESSION_ID, device_id=DEVICE_ID)
            self.assertIn(ctx.exception.code, ("identity_missing", "invalid_credential"))

        engine = make_engine(auth=auth, clock=lambda: now[0])
        secret_exp, ctx_exp = issue(auth, role="owner", ttl=5)
        now[0] = FIXED_NOW + timedelta(seconds=6)
        res_exp = engine.execute(ctx_exp, make_request())
        self.assertEqual(res_exp["status"], "denied")
        self.assertEqual(res_exp["error"]["code"], "credential_expired")

        now[0] = FIXED_NOW
        secret_rev, ctx_rev = issue(auth, role="owner")
        self.assertTrue(auth.revoke_credential(ctx_rev.credential_id))
        res_rev = engine.execute(ctx_rev, make_request())
        self.assertEqual(res_rev["status"], "denied")
        self.assertEqual(res_rev["error"]["code"], "credential_revoked")
        with self.assertRaises(AuthError) as ctx2:
            auth.authenticate(secret_rev, session_id=SESSION_ID, device_id=DEVICE_ID)
        self.assertEqual(ctx2.exception.code, "credential_revoked")

        # Widerruf ueber Session und Principal
        _, ctx_s = issue(auth, role="owner")
        self.assertGreaterEqual(auth.revoke_session(SESSION_ID), 1)
        self.assertEqual(engine.execute(ctx_s, make_request())["error"]["code"], "credential_revoked")

    def test_session_and_device_binding_and_manipulated_roles_denied(self):
        auth = make_auth()
        secret, ctx = issue(auth, role="observer")
        with self.assertRaises(AuthError) as c1:
            auth.authenticate(secret, session_id="ses_0000000000000000", device_id=DEVICE_ID)
        self.assertEqual(c1.exception.code, "session_mismatch")
        with self.assertRaises(AuthError) as c2:
            auth.authenticate(secret, session_id=SESSION_ID, device_id="other-device")
        self.assertEqual(c2.exception.code, "device_mismatch")

        engine = make_engine(auth=auth)
        tampered = dataclasses.replace(ctx, role="owner")
        res = engine.execute(tampered, make_request())
        self.assertEqual(res["status"], "denied")
        self.assertEqual(res["error"]["code"], "identity_mismatch")
        tampered2 = dataclasses.replace(ctx, session_id="ses_1111111111111111")
        res2 = engine.execute(tampered2, make_request())
        self.assertEqual(res2["error"]["code"], "identity_mismatch")
        # Kein Handler-Start
        self.assertNotIn("action.started", [e["event_type"] for e in engine.activity_events()])

    def test_service_anonymous_and_requester_claims(self):
        auth = make_auth()
        engine = make_engine(auth=auth)
        _, service_ctx = issue(auth, role="service", actor="svc-telemetry")
        res_s = engine.execute(service_ctx, make_request())
        self.assertEqual(res_s["status"], "denied")
        self.assertEqual(res_s["error"]["code"], "permission_denied")
        _, anon_ctx = issue(auth, role="anonymous")
        res_a = engine.execute(anon_ctx, make_request())
        self.assertEqual(res_a["status"], "denied")
        self.assertEqual(res_a["error"]["code"], "permission_denied")

        _, owner_ctx = issue(auth, role="owner")
        req = make_request()
        req["requester"] = {"actor": "admin", "component": "llm", "device_id": "other"}
        req["trace"]["session_id"] = "ses_ffffffffffffffff"
        req["trace"]["device_id"] = "spoofed-device"
        res = engine.execute(owner_ctx, req)
        self.assertEqual(res["status"], "succeeded")
        audit = engine.audit_records()
        owner_success = [r for r in audit if r["principal"] is not None and r["status"] in ("allow", "running", "succeeded")]
        self.assertEqual(len(owner_success), 3)
        for rec in owner_success:
            self.assertEqual(rec["principal"]["role"], "owner")
            self.assertEqual(rec["principal"]["session_id"], SESSION_ID)
            self.assertEqual(rec["principal"]["device_id"], DEVICE_ID)
            self.assertNotEqual(rec["principal"]["actor"], "admin")
            # Trace bleibt reine Korrelation und traegt keine Principal-Bindung.
            self.assertEqual(rec["trace"]["trace_id"], "tr_a1b2c3d4e5f60718")
            self.assertNotIn("session_id", rec["trace"])
            self.assertNotIn("device_id", rec["trace"])
        # Abgelehnte Aufrufe mit ungeprueftem/ungueltigem Principal erhalten keine Audit-Identitaet.
        for rec in audit:
            if rec["status"] == "denied":
                self.assertIsNone(rec["principal"])
        evs = [
            e for e in engine.activity_events()
            if e["event_type"] == "policy.decided" and e["activity_id"] == res["activity_id"]
        ]
        self.assertEqual(evs[0]["actor"]["role"], "owner")
        self.assertEqual(evs[0]["actor"]["session_id"], SESSION_ID)
        self.assertEqual(evs[0]["actor"]["principal_id"], owner_ctx.principal_id)
        self.assertEqual(validate_activity_event(evs[0]), [])

    def test_credentials_are_hashed_and_summary_is_redacted(self):
        auth = make_auth()
        secret, ctx = issue(auth, role="owner")
        summary = auth.credential_summary()
        self.assertEqual(len(summary), 1)
        self.assertEqual(summary[0]["credential_id"], ctx.credential_id)
        self.assertNotIn(secret, json.dumps(summary))
        self.assertNotIn("hash", json.dumps(summary))
        self.assertNotIn("vpc_", json.dumps(summary))


class TestCA02ExecutionSafety(unittest.TestCase):
    def test_bounded_workers_and_queue_full(self):
        auth = make_auth()
        entered = threading.Event()
        release = threading.Event()
        calls = {"n": 0}

        def snapshot():
            calls["n"] += 1
            if calls["n"] == 1:
                entered.set()
                release.wait(timeout=3.0)
            return make_snapshot()

        engine = make_engine(snapshot=snapshot, auth=auth, max_workers=1, max_queue=1, concurrency_wait_seconds=2.0)
        _, ctx = issue(auth, role="owner")
        results = {}

        def run(key, rid):
            results[key] = engine.execute(ctx, make_request(request_id=rid))

        t1 = threading.Thread(target=run, args=("one", "req_100000001234"))
        t1.start()
        self.assertTrue(entered.wait(timeout=2.0))
        t2 = threading.Thread(target=run, args=("two", "req_200000001234"))
        t2.start()
        # Warten bis zweiter Aufruf in der Warteschlange ist
        deadline = time.monotonic() + 2.0
        while engine.waiting < 1 and time.monotonic() < deadline:
            time.sleep(0.01)
        self.assertEqual(engine.waiting, 1)
        res3 = engine.execute(ctx, make_request(request_id="req_300000001234"))
        self.assertEqual(res3["status"], "failed")
        self.assertEqual(res3["error"]["code"], "queue_full")
        release.set()
        t1.join(timeout=5.0)
        t2.join(timeout=5.0)
        self.assertEqual(results["one"]["status"], "succeeded")
        self.assertEqual(results["two"]["status"], "succeeded")
        self.assertEqual(engine.in_flight, 0)
        self.assertEqual(engine.waiting, 0)

    def test_shutdown_race_has_one_terminal_result_and_no_leak(self):
        auth = make_auth()
        entered = threading.Event()
        release = threading.Event()

        def snapshot():
            entered.set()
            release.wait(timeout=3.0)
            return make_snapshot()

        engine = make_engine(snapshot=snapshot, auth=auth, max_workers=2, max_queue=2)
        _, ctx = issue(auth, role="owner")
        out = {}

        def run():
            out["res"] = engine.execute(ctx, make_request())

        t = threading.Thread(target=run)
        t.start()
        self.assertTrue(entered.wait(timeout=2.0))
        engine.close()
        self.assertTrue(engine.closed)
        # Neuer Aufruf nach close wird sofort abgelehnt
        res_new = engine.execute(ctx, make_request(request_id="req_aaaaaaaa1234"))
        self.assertEqual(res_new["status"], "rejected")
        self.assertEqual(res_new["error"]["code"], "engine_shutdown")
        release.set()
        t.join(timeout=5.0)
        self.assertEqual(out["res"]["status"], "succeeded", out)
        self.assertEqual(validate_action_result(out["res"]), [])
        self.assertEqual(engine.in_flight, 0)
        self.assertTrue(engine.drain(timeout_seconds=1.0))
        # Genau ein terminales Activity-Ergebnis
        terminal_events = [
            e for e in engine.activity_events()
            if e["activity_id"] == out["res"]["activity_id"] and e["event_type"] in ("action.result", "action.failed")
        ]
        self.assertEqual(len(terminal_events), 1)

    def test_handler_deadline_returns_timed_out_without_hard_abort_claim(self):
        auth = make_auth()
        manifest_doc, catalog_doc = load_registry_documents()
        cat = copy.deepcopy(catalog_doc)
        desc = next(d for d in cat["actions"] if d["action_id"] == "system.read_status")
        desc["resource_requirements"]["timeout_ms"] = 50
        desc["resource_requirements"]["max_runtime_ms"] = 1000

        def slow_handler(_provider, _now, _max_age):
            time.sleep(0.25)
            return {}

        specs = [{
            "action_id": "system.read_status",
            "version": "0.1.0",
            "descriptor_sha256": descriptor_sha256(desc),
            "handler": slow_handler,
        }]
        reg = CapabilityRegistry(manifest_doc, cat, handler_specs=specs)
        engine = make_engine(registry=reg, auth=auth)
        _, ctx = issue(auth, role="owner")
        t0 = time.monotonic()
        res = engine.execute(ctx, make_request())
        elapsed = time.monotonic() - t0
        self.assertLess(elapsed, 0.22)
        self.assertEqual(res["status"], "timed_out")
        self.assertEqual(res["error"]["code"], "action_timeout")
        self.assertEqual(validate_action_result(res), [])
        self.assertNotIn("result", res)
        # HF01: logisches Timeout, aber physischer Handler laeuft weiter; Slot bleibt belegt.
        self.assertEqual(engine.in_flight, 1)
        self.assertEqual(engine.lingering_handlers, 1)
        self.assertFalse(engine.drain(timeout_seconds=0.05))
        deadline = time.monotonic() + 1.0
        while engine.lingering_handlers > 0 and time.monotonic() < deadline:
            time.sleep(0.01)
        self.assertEqual(engine.lingering_handlers, 0)
        self.assertTrue(engine.drain(timeout_seconds=0.5))
        terminals = [
            e for e in engine.activity_events()
            if e["activity_id"] == res["activity_id"] and e["event_type"] in ("action.result", "action.failed")
        ]
        self.assertEqual(len(terminals), 1)
        self.assertEqual(terminals[0]["action"]["state"], "timed_out")

    def test_permission_is_rechecked_immediately_before_execution(self):
        auth = make_auth()
        snapshot_entered = threading.Event()
        snapshot_release = threading.Event()
        calls = {"n": 0}

        def snapshot():
            calls["n"] += 1
            if calls["n"] == 1:
                snapshot_entered.set()
                snapshot_release.wait(timeout=3.0)
            return make_snapshot()

        engine = make_engine(snapshot=snapshot, auth=auth, max_workers=1, max_queue=2, concurrency_wait_seconds=2.0)
        _, ctx1 = issue(auth, role="owner")
        _, ctx2 = issue(auth, role="owner")
        out = {}

        def first():
            out["first"] = engine.execute(ctx1, make_request(request_id="req_111111111234"))

        def second():
            out["second"] = engine.execute(ctx2, make_request(request_id="req_222222222234"))

        t1 = threading.Thread(target=first)
        t1.start()
        self.assertTrue(snapshot_entered.wait(timeout=2.0))
        t2 = threading.Thread(target=second)
        t2.start()
        deadline = time.monotonic() + 2.0
        while engine.waiting < 1 and time.monotonic() < deadline:
            time.sleep(0.01)
        self.assertEqual(engine.waiting, 1)
        auth.revoke_credential(ctx2.credential_id)
        snapshot_release.set()
        t1.join(timeout=5.0)
        t2.join(timeout=5.0)
        self.assertEqual(out["first"]["status"], "succeeded")
        self.assertEqual(out["second"]["status"], "denied")
        self.assertEqual(out["second"]["error"]["code"], "credential_revoked")
        self.assertEqual(calls["n"], 1)
        self.assertEqual(engine.in_flight, 0)

    def test_source_snapshot_time_is_distinct_from_source_update_time(self):
        auth = make_auth()
        captured = FIXED_NOW
        source = FIXED_NOW - timedelta(seconds=4)
        engine = make_engine(snapshot=make_snapshot(captured=captured, source_updated=source), auth=auth)
        _, ctx = issue(auth, role="owner")
        res = engine.execute(ctx, make_request())
        self.assertEqual(res["status"], "succeeded")
        snap = res["result"]["snapshot"]
        self.assertTrue(snap["source_timestamp_available"])
        self.assertEqual(snap["captured_at_utc"], "2026-12-20T10:15:00.000Z")
        self.assertEqual(snap["source_updated_at_utc"], "2026-12-20T10:14:56.000Z")
        self.assertEqual(snap["age_ms"], 0)
        self.assertEqual(snap["source_age_ms"], 4000)

        # Ohne Quellzeitpunkt bleibt dieser ausdruecklich als nicht verfuegbar markiert.
        engine2 = make_engine(snapshot=make_snapshot(captured=captured, source_updated=None), auth=auth)
        res2 = engine2.execute(ctx, make_request())
        snap2 = res2["result"]["snapshot"]
        self.assertFalse(snap2["source_timestamp_available"])
        self.assertIsNone(snap2["source_updated_at_utc"])
        self.assertIsNone(snap2["source_age_ms"])

    def test_unknown_or_unsupported_schema_constructs_fail_closed(self):
        errs = schema_subset.validate({}, {"type": "object", "oneOf": [{"type": "object"}]})
        self.assertTrue(any("unsupported_schema_keyword:oneOf" in e for e in errs), errs)
        errs2 = schema_subset.validate({}, {"type": "object", "properties": {"x": {"type": "string", "patternProperties": {}}}})
        self.assertTrue(any("unsupported_schema_keyword:patternProperties" in e for e in errs2), errs2)
        self.assertEqual(schema_subset.validate({}, "not-a-schema")[0], "#: schema_not_object")

        auth = make_auth()
        manifest_doc, catalog_doc = load_registry_documents()
        cat = copy.deepcopy(catalog_doc)
        desc = next(d for d in cat["actions"] if d["action_id"] == "system.read_status")
        desc["input_schema"] = {
            "type": "object",
            "additionalProperties": False,
            "properties": {},
            "maxProperties": 0,
            "oneOf": [{"type": "object"}],
        }
        reg = CapabilityRegistry(
            manifest_doc, cat,
            handler_specs=make_builtin_handler_specs({(d["action_id"], d["version"]): d for d in cat["actions"]}),
        )
        engine = make_engine(registry=reg, auth=auth)
        _, ctx = issue(auth, role="owner")
        res = engine.execute(ctx, make_request())
        self.assertEqual(res["status"], "rejected")
        self.assertEqual(res["error"]["code"], "invalid_parameters")
        self.assertNotIn("action.started", [e["event_type"] for e in engine.activity_events()])

    def test_write_actions_remain_locked(self):
        auth = make_auth()
        engine = make_engine(auth=auth)
        reg = build_default_registry(integrity_mode="development_unsigned", clock=fixed_clock)
        self.assertFalse(reg.summary()["writes_enabled"])
        _, ctx = issue(auth, role="owner")
        policy = PolicyEngine()
        for cid in ("memory.write", "application.launch"):
            view = reg.capability_view(cid, role="owner")
            self.assertNotEqual(view["state"], "available")
            desc = reg.get_descriptor(cid, "0.1.0")["descriptor"]
            decision = policy.decide(ctx, make_request(action_id=cid), desc, now=FIXED_NOW)
            self.assertEqual(decision["decision"], "deny")
            self.assertNotIn("role_allowed", decision["reason_codes"])
        # Auch ueber die Engine wird keine Schreibaktion gestartet.
        for cid in ("memory.write", "application.launch"):
            res = engine.execute(ctx, make_request(action_id=cid))
            self.assertEqual(res["status"], "rejected")
            self.assertEqual(res["error"]["code"], "invalid_parameters")
            self.assertNotIn("action.started", [e["event_type"] for e in engine.activity_events()])


class TestCA02LoopGuard(unittest.TestCase):
    def _guard(self, **cfg):
        return LoopGuard(
            activity_id="act_0123456789abcdef",
            trace_id="tr_a1b2c3d4e5f60718",
            config=LoopGuardConfig(**cfg),
            clock=fixed_clock,
        )

    def test_defaults_and_state_schema(self):
        g = self._guard()
        snap = g.snapshot()
        self.assertEqual(snap["max_steps"], 12)
        self.assertEqual(snap["max_no_progress"], 3)
        self.assertEqual(snap["max_retries"], 2)
        self.assertEqual(snap["state"], "active")
        self.assertEqual(validate_loop_guard_state(snap), [])
        with self.assertRaises(LoopGuardError):
            LoopGuardConfig(max_steps=0)
        with self.assertRaises(LoopGuardError):
            LoopGuard(activity_id="bad", trace_id="tr_a1b2c3d4")

    def test_step_limit_12_and_terminal_state(self):
        g = self._guard(max_no_progress=20, max_retries=20)
        for i in range(12):
            self.assertTrue(g.can_start_step(), i)
            g.evaluate_step(action_signature=f"action-{i}", result_signature=f"r-{i}", target_progress=True)
        self.assertEqual(g.snapshot()["step_count"], 12)
        self.assertFalse(g.can_start_step())
        snap = g.snapshot()
        self.assertEqual(snap["state"], "stopped")
        self.assertEqual(snap["stop_reason"], "step_limit")
        self.assertEqual(snap["remaining_steps"], 0)
        self.assertEqual(validate_loop_guard_state(snap), [])
        # Idempotent: weiterer Aufruf erzeugt kein zweites Ergebnis
        self.assertEqual(g.evaluate_step(action_signature="x")["state"], "stopped")

    def test_no_progress_counts_success_and_novelty_not_as_progress(self):
        g = self._guard(max_no_progress=3, max_retries=20)
        for i in range(2):
            snap = g.evaluate_step(
                action_signature=f"action-{i}", result_signature=f"r-{i}",
                success=True, target_progress=False,
            )
            self.assertEqual(snap["state"], "warning" if i == 1 else "active")
            self.assertTrue(snap["last_success"])
            self.assertTrue(snap["last_novelty"])
            self.assertEqual(snap["no_progress_steps"], i + 1)
        snap = g.evaluate_step(
            action_signature="action-2", result_signature="r-2",
            success=True, target_progress=False,
        )
        self.assertEqual(snap["state"], "stopped")
        self.assertEqual(snap["stop_reason"], "no_progress")
        self.assertEqual(snap["no_progress_steps"], 3)
        self.assertEqual(validate_loop_guard_state(snap), [])

    def test_retry_limit_allows_two_retries_after_first_attempt(self):
        g = self._guard(max_no_progress=20, max_retries=2)
        for i in range(3):
            snap = g.evaluate_step(
                action_signature="same-action", result_signature=f"r-{i}", target_progress=True
            )
            self.assertNotEqual(snap["state"], "stopped", i)
        self.assertFalse(g.can_start_step(action_signature="same-action"))
        snap = g.snapshot()
        self.assertEqual(snap["stop_reason"], "repeat_limit")
        self.assertEqual(snap["step_count"], 3)

    def test_identical_action_and_unchanged_result_detected(self):
        g = self._guard(max_no_progress=20, max_retries=20)
        for i in range(3):
            snap = g.evaluate_step(
                action_signature="read-file", result_signature="same-content",
                state_fingerprint="same-state", success=True, target_progress=False,
            )
            self.assertGreaterEqual(snap["retry_counts"].get(next(iter(snap["retry_counts"])), 0), i)
        self.assertTrue(any(e["event_type"] == "loop.detected" for e in g.events()))
        self.assertGreaterEqual(snap["no_progress_steps"], 3)

    def test_failure_signatures_repeat_limit(self):
        g = self._guard(max_no_progress=20, max_retries=2)
        for i in range(3):
            snap = g.evaluate_step(
                action_signature=f"different-action-{i}", result_signature="fail",
                success=False, target_progress=False, error_signature="same-error",
            )
            self.assertNotEqual(snap["state"], "stopped", i)
        snap = g.evaluate_step(
            action_signature="different-action-9", result_signature="fail",
            success=False, target_progress=False, error_signature="same-error",
        )
        self.assertEqual(snap["state"], "stopped")
        self.assertEqual(snap["stop_reason"], "repeat_limit")

    def test_strategy_switch_and_subplan_do_not_reset_budgets(self):
        g = self._guard(max_no_progress=3, max_retries=20, max_strategy_switches=10)
        g.evaluate_step(action_signature="a1", result_signature="r1", target_progress=False)
        before = g.snapshot()
        g.switch_strategy("alternative")
        after_switch = g.snapshot()
        self.assertEqual(after_switch["step_count"], before["step_count"])
        self.assertEqual(after_switch["no_progress_steps"], before["no_progress_steps"])
        self.assertEqual(after_switch["remaining_steps"], before["remaining_steps"])
        self.assertEqual(after_switch["strategy_switches"], 1)
        self.assertEqual(after_switch["strategy"], "alternative")
        g.enter_subplan("sub-1")
        during = g.snapshot()
        self.assertEqual(during["subplan_depth"], 1)
        self.assertEqual(during["step_count"], before["step_count"])
        self.assertEqual(during["no_progress_steps"], before["no_progress_steps"])
        snap = g.evaluate_step(action_signature="a2", result_signature="r2", target_progress=False)
        self.assertEqual(snap["no_progress_steps"], 2)
        self.assertEqual(snap["step_count"], 2)
        snap2 = g.evaluate_step(action_signature="a3", result_signature="r3", target_progress=False)
        self.assertEqual(snap2["stop_reason"], "no_progress")
        self.assertTrue(any(e["event_type"] == "loop.strategy_changed" for e in g.events()))
        self.assertTrue(any(e["event_type"] == "loop.stopped" for e in g.events()))
        self.assertEqual(validate_loop_guard_state(snap2), [])

    def test_time_budget_and_remaining_time(self):
        g = self._guard(max_time_ms=100, max_no_progress=20, max_retries=20)
        snap = g.evaluate_step(
            action_signature="a", result_signature="r", target_progress=True, elapsed_ms=50
        )
        self.assertEqual(snap["remaining_time_ms"], 50)
        snap2 = g.evaluate_step(
            action_signature="b", result_signature="r2", target_progress=True, elapsed_ms=101
        )
        self.assertEqual(snap2["state"], "stopped")
        self.assertEqual(snap2["stop_reason"], "time_budget")
        self.assertEqual(snap2["remaining_time_ms"], 0)
        self.assertEqual(validate_loop_guard_state(snap2), [])

    def test_guarded_runner_stops_repeated_reading_without_extra_calls(self):
        calls = {"n": 0}

        def snapshot():
            calls["n"] += 1
            return make_snapshot()

        auth = make_auth()
        engine = make_engine(snapshot=snapshot, auth=auth)
        _, ctx = issue(auth, role="owner")
        g = LoopGuard(
            activity_id="act_abcdef0123456789",
            trace_id="tr_a1b2c3d4e5f60718",
            config=LoopGuardConfig(max_no_progress=3, max_retries=20),
            clock=fixed_clock,
        )
        runner = GuardedActionRunner(engine, g)
        for i in range(3):
            out = runner.run_step(
                ctx, make_request(request_id=f"req_{i:08x}1234"), target_progress=False
            )
            self.assertEqual(out["action_result"]["status"], "succeeded")
        self.assertEqual(out["loop_guard"]["stop_reason"], "no_progress")
        out4 = runner.run_step(ctx, make_request(request_id="req_ffffffff1234"), target_progress=False)
        self.assertIsNone(out4["action_result"])
        self.assertTrue(out4["stopped"])
        self.assertEqual(calls["n"], 3)


class _CountingFailBackend:
    def __init__(self, fail_on: int) -> None:
        self.fail_on = fail_on
        self.calls = 0
        self.records_list = []

    def append(self, record):
        self.calls += 1
        if self.calls == self.fail_on:
            raise AuditError("audit_write_failed", "synthetic_failure")
        self.records_list.append(copy.deepcopy(record))

    def records(self):
        return copy.deepcopy(self.records_list)

    def close(self):
        return None


class TestCA02AuditAndInspector(unittest.TestCase):
    def test_ui_buffer_overflow_does_not_affect_audit_path(self):
        auth = make_auth()
        sink = ActivitySink(max_events=1, clock=fixed_clock)
        audit = AuditLog(MemoryAuditBackend(max_records=100), clock=fixed_clock)
        engine = ActionEngine(
            registry=build_default_registry(integrity_mode="development_unsigned", clock=fixed_clock),
            policy=PolicyEngine(),
            snapshot_provider=lambda: make_snapshot(),
            activity_sink=sink,
            audit_log=audit,
            auth_service=auth,
            clock=fixed_clock,
        )
        _, ctx = issue(auth, role="owner")
        r1 = engine.execute(ctx, make_request(request_id="req_111111111234"))
        r2 = engine.execute(ctx, make_request(request_id="req_222222222234"))
        self.assertEqual(r1["status"], "succeeded")
        self.assertEqual(r2["status"], "succeeded")
        self.assertEqual(len(sink.events()), 1)
        self.assertGreaterEqual(sink.dropped_count(), 1)
        records = audit.records()
        self.assertEqual(len(records), 6)
        self.assertEqual({r["activity_id"] for r in records}, {r1["activity_id"], r2["activity_id"]})
        self.assertTrue(all(r["redacted"] for r in records))
        self.assertTrue(all(r["principal"]["role"] == "owner" for r in records))
        raw = json.dumps(records)
        self.assertNotIn("token", raw.lower())
        self.assertNotIn("parameters", raw)
        self.assertNotIn("vpc_", raw)

    def test_audit_failure_blocks_execution_and_suppresses_result(self):
        auth = make_auth()
        calls = {"snapshot": 0}

        def snapshot():
            calls["snapshot"] += 1
            return make_snapshot()

        # Fehler schon beim Policy-Audit -> Ausfuehrung startet nicht.
        fail_first = AuditLog(_CountingFailBackend(fail_on=1), clock=fixed_clock)
        engine = make_engine(snapshot=snapshot, auth=auth, audit=fail_first)
        _, ctx = issue(auth, role="owner")
        res = engine.execute(ctx, make_request())
        self.assertEqual(res["status"], "rejected")
        self.assertEqual(res["error"]["code"], "audit_unavailable")
        self.assertEqual(calls["snapshot"], 0)

        # Policy+Start erlaubt, Ergebnis-Audit scheitert -> kein Ergebnis ausgeliefert.
        fail_third = AuditLog(_CountingFailBackend(fail_on=3), clock=fixed_clock)
        engine2 = make_engine(snapshot=snapshot, auth=auth, audit=fail_third)
        res2 = engine2.execute(ctx, make_request())
        self.assertEqual(res2["status"], "failed")
        self.assertEqual(res2["error"]["code"], "audit_write_failed")
        self.assertNotIn("result", res2)
        self.assertEqual(validate_action_result(res2), [])
        terminals = [
            e for e in engine2.activity_events()
            if e["activity_id"] == res2["activity_id"] and e["event_type"] in ("action.result", "action.failed")
        ]
        self.assertEqual(len(terminals), 1)

    def test_jsonl_audit_is_durable_bounded_and_redacted(self):
        auth = make_auth()
        with tempfile.TemporaryDirectory() as td:
            path = Path(td) / "audit.jsonl"
            backend = JsonlAuditBackend(path, max_file_bytes=1400, max_files=2, retention_days=30, clock=fixed_clock)
            log = AuditLog(backend, clock=fixed_clock)
            _, ctx = issue(auth, role="observer")
            for i in range(4):
                log.write(
                    event_type="action.result",
                    activity_id=f"act_{i:016x}",
                    request_id=f"req_{i:08x}1234",
                    principal=ctx,
                    action_id="system.read_status",
                    action_version="0.1.0",
                    action_state="succeeded",
                    status="succeeded",
                    trace=make_request()["trace"],
                    duration_ms=1,
                    verified_progress={"made_progress": True, "objective": "system.read_status"},
                )
            files = sorted(p.name for p in Path(td).iterdir())
            self.assertLessEqual(len(files), 2, files)
            self.assertTrue(path.exists())
            # Neuer Prozess/neue Instanz liest die verbliebenen Datensaetze.
            reopened = AuditLog(JsonlAuditBackend(path, max_file_bytes=1400, max_files=2, clock=fixed_clock), clock=fixed_clock)
            records = reopened.records()
            self.assertGreaterEqual(len(records), 1)
            for rec in records:
                self.assertEqual(rec["principal"]["role"], "observer")
                self.assertTrue(rec["redacted"])
            raw = path.read_text(encoding="utf-8")
            self.assertNotIn("token", raw.lower())
            self.assertNotIn("parameters", raw)
            self.assertNotIn("vpc_", raw)

    def test_inspector_is_read_only_and_uses_synthetic_data(self):
        auth = make_auth()
        audit = AuditLog(MemoryAuditBackend(max_records=20), clock=fixed_clock)
        sink = ActivitySink(max_events=10, clock=fixed_clock)
        engine = ActionEngine(
            registry=build_default_registry(integrity_mode="development_unsigned", clock=fixed_clock),
            policy=PolicyEngine(),
            snapshot_provider=lambda: make_snapshot(),
            activity_sink=sink,
            audit_log=audit,
            auth_service=auth,
            clock=fixed_clock,
        )
        _, ctx = issue(auth, role="owner")
        r1 = engine.execute(ctx, make_request(request_id="req_111111111234"))
        r2 = engine.execute(ctx, make_request(request_id="req_222222222234"))
        inspector = ActivityInspector(audit, sink, clock=fixed_clock)
        snap = inspector.snapshot(limit=100)
        self.assertEqual(snap["schema"], "vortek.inspector.v1")
        self.assertTrue(snap["read_only"])
        self.assertEqual(snap["counts"]["audit_total"], 6)
        self.assertEqual(snap["counts"]["ui_total"], 6)
        self.assertEqual(len(snap["audit_records"]), 6)
        public_methods = {m for m in dir(inspector) if not m.startswith("_") and callable(getattr(inspector, m))}
        self.assertEqual(public_methods, {"snapshot", "render_text"})
        # Kopie: Veraenderung der Ansicht aendert den Audit-Store nicht
        snap["audit_records"][0]["status"] = "tampered"
        self.assertNotEqual(audit.records()[0]["status"], "tampered")
        filtered = inspector.snapshot(limit=10, activity_id=r1["activity_id"])
        self.assertEqual(filtered["counts"]["audit_total"], 3)
        self.assertTrue(all(r["activity_id"] == r1["activity_id"] for r in filtered["audit_records"]))
        text = inspector.render_text(limit=10)
        self.assertIn("read-only", text)
        self.assertNotIn("vpc_", text)
        self.assertNotIn("token", text.lower())

    def test_audit_rejects_unredacted_fields(self):
        log = AuditLog(MemoryAuditBackend(max_records=5), clock=fixed_clock)
        _, ctx = issue(make_auth(), role="owner")
        with self.assertRaises(AuditError) as c:
            log.write(
                event_type="action.result", activity_id="act_0123456789abcdef",
                request_id="req_1234abcd5678ef90", principal=ctx,
                action_id="system.read_status", action_version="0.1.0",
                action_state="succeeded", status="succeeded", decision_reason="Bearer secret",
            )
        self.assertEqual(c.exception.code, "audit_record_not_redacted")


class _FakeOllama:
    def list_installed(self):
        return True, [], None

    def list_loaded(self):
        return True, [], None

    def unload_model(self, model):
        return True

    def unload_all(self):
        return []

    def warm_model(self, model, keep_alive="2m"):
        return True, 0.0, None


class TestCA02PlatformIntegration(unittest.TestCase):
    def setUp(self):
        def forbidden(*_a, **_k):
            raise AssertionError("probe must not be called by system.read_status")

        rc = ResourceCoordinator(
            ollama=_FakeOllama(), gpu_probe=forbidden, mem_probe=forbidden, cpu_probe=forbidden
        )
        rt = UnifiedRuntimeManager(
            resource_coordinator=rc, gateway_port=1, voice_port=1,
            process_probe=forbidden, port_probe=forbidden, j04_probe=forbidden,
        )
        with mock.patch.dict(os.environ, {"VORTEK_INTEGRITY_MODE": "development_unsigned"}, clear=False):
            self.server, self.token = create_platform_server(
                port=0, auth_token="test-ca02-token", resource_coordinator=rc, runtime_manager=rt
            )
        self.port = self.server.server_port
        self.thread = threading.Thread(target=self.server.serve_forever, kwargs={"poll_interval": 0.1}, daemon=True)
        self.thread.start()

    def tearDown(self):
        self.server.shutdown()
        self.server.server_close()
        self.thread.join(timeout=2.0)

    def _req(self, method, path, headers=None, body=None):
        conn = http.client.HTTPConnection("127.0.0.1", self.port, timeout=5)
        hdrs = {"Host": f"127.0.0.1:{self.port}"}
        if headers:
            hdrs.update(headers)
        raw = None
        if body is not None:
            raw = json.dumps(body).encode("utf-8")
            hdrs["Content-Type"] = "application/json"
        conn.request(method, path, body=raw, headers=hdrs)
        resp = conn.getresponse()
        data = resp.read().decode("utf-8", errors="replace")
        conn.close()
        return resp.status, data

    def test_server_uses_trusted_principal_audit_inspector_and_no_public_route(self):
        store = self.server.state_store
        self.assertIsNotNone(store.action_engine)
        self.assertIsNotNone(store.action_auth)
        self.assertIsNotNone(store.action_audit)
        self.assertIsNotNone(store.action_inspector)
        self.assertIsNone(store.action_init_error)

        secret, ctx = issue(store.action_auth, role="owner")
        self.assertTrue(secret.startswith("vpc_"))
        authed = store.action_auth.authenticate(secret, session_id=SESSION_ID, device_id=DEVICE_ID)
        auth_hdr = {"Authorization": f"Bearer {self.token}"}
        st, _ = self._req("POST", "/v1/platform/operating-state", headers=auth_hdr, body={"power_profile": "eco"})
        self.assertEqual(st, 200)
        res = store.action_engine.execute(authed, make_request())
        self.assertEqual(res["status"], "succeeded", res)
        snap = res["result"]["snapshot"]
        self.assertTrue(snap["source_timestamp_available"])
        self.assertIsNotNone(snap["source_updated_at_utc"])
        self.assertEqual(res["result"]["operating_state"]["power_profile"], "eco")
        audit = store.action_audit.records()
        self.assertTrue(all(r["principal"]["role"] == "owner" for r in audit))
        insp = store.action_inspector.snapshot(limit=10)
        self.assertTrue(insp["read_only"])
        self.assertGreaterEqual(insp["counts"]["audit_total"], 3)

        # Keine neue oeffentliche Execute-Route; geteiltes Bearer-Token bleibt wirkungslos fuer Actions.
        st404, body404 = self._req("POST", "/v1/platform/actions/execute", headers=auth_hdr, body=make_request())
        self.assertEqual(st404, 404)
        self.assertEqual(json.loads(body404)["error"], "not_found")
        st401, _ = self._req("POST", "/v1/platform/actions/execute", body=make_request())
        self.assertEqual(st401, 401)


if __name__ == "__main__":
    unittest.main(verbosity=2)
