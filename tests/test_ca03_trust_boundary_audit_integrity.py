"""CA03 - Trust Boundary & Audit Integrity Hardening: deterministische Tests."""

from __future__ import annotations

if __name__ == "__main__":
    import _isolate  # noqa: F401,E402 - direkter Aufruf: Profilisolation
import copy
import dataclasses
import errno
import json
import os
import stat
import subprocess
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
    AUDIT_CHAIN_INTEGRITY,
    ZERO_HASH,
    AuditError,
    AuditLog,
    JsonlAuditBackend,
    MemoryAuditBackend,
    verify_audit_chain,
)
from evolution_platform.vortek.contracts import (
    canonical_sha256,
    descriptor_sha256,
    validate_action_result,
    validate_loop_guard_state,
)
from evolution_platform.vortek.engine import ActionEngine
from evolution_platform.vortek.handlers import make_builtin_handler_specs
from evolution_platform.vortek.inspector import ActivityInspector
from evolution_platform.vortek.loop_guard import GuardedActionRunner, LoopGuard, LoopGuardConfig
from evolution_platform.vortek.planner import (
    PLANNER_GLOBAL_LIMITS,
    DeterministicTestPlanner,
    PlannerContractError,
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


def make_request(request_id: str = "req_1234abcd5678ef90", **overrides):
    doc = {
        "schema": "vortek.action.v1",
        "document_type": "action_request",
        "request_id": request_id,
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


def make_snapshot(captured: datetime = FIXED_NOW, state_version: int = 7, **state_overrides):
    state = {
        "power_profile": "active",
        "connectivity_mode": "hybrid",
        "conversation_state": "idle",
        "device_state": {"gaming_detected": False},
        "overlays": {"diagnostic": False, "maintenance": False, "learning": False},
    }
    state.update(state_overrides)
    return {
        "present": True,
        "captured_at_utc": captured.strftime("%Y-%m-%dT%H:%M:%S.%f")[:-3] + "Z",
        "source_updated_at_utc": captured.strftime("%Y-%m-%dT%H:%M:%S.%f")[:-3] + "Z",
        "state_version": state_version,
        "operating_state": state,
    }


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
    policy = kwargs.pop("policy", None) or PolicyEngine()
    return ActionEngine(
        registry=reg,
        policy=policy,
        snapshot_provider=provider,
        clock=clock,
        auth_service=auth,
        audit_log=audit,
        **kwargs,
    )


def make_slow_registry(*, timeout_ms=500, sleep_seconds=0.3, state=None):
    manifest_doc, catalog_doc = load_registry_documents()
    cat = copy.deepcopy(catalog_doc)
    desc = next(d for d in cat["actions"] if d["action_id"] == "system.read_status")
    desc["resource_requirements"]["timeout_ms"] = timeout_ms
    desc["resource_requirements"]["max_runtime_ms"] = 1000
    state = state if state is not None else {"started": 0, "finished": 0, "active": 0}
    lock = threading.Lock()

    def handler(_provider, _now, _max_age):
        with lock:
            state["started"] += 1
            state["active"] += 1
        time.sleep(sleep_seconds)
        with lock:
            state["active"] -= 1
            state["finished"] += 1
        return make_snapshot()

    specs = [{
        "action_id": "system.read_status",
        "version": "0.1.0",
        "descriptor_sha256": descriptor_sha256(desc),
        "handler": handler,
    }]
    return CapabilityRegistry(manifest_doc, cat, handler_specs=specs), state


class _FailingBackend:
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


class _AlwaysFailBackend:
    def append(self, record):
        raise AuditError("audit_write_failed", "always")

    def records(self):
        return []

    def close(self):
        return None


class _SlowOnEventBackend(MemoryAuditBackend):
    """Memory-Backend, das einen bestimmten Event-Typ verzoegert schreibt."""

    def __init__(self, slow_event_type: str, delay_seconds: float, **kwargs) -> None:
        super().__init__(**kwargs)
        self._slow_event_type = slow_event_type
        self._delay_seconds = delay_seconds

    def append_chained(self, record):
        if record.get("event_type") == self._slow_event_type:
            time.sleep(self._delay_seconds)
        return super().append_chained(record)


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


def _start_platform_server():
    def forbidden(*_a, **_k):
        raise AssertionError("probe must not be called")

    rc = ResourceCoordinator(
        ollama=_FakeOllama(), gpu_probe=forbidden, mem_probe=forbidden, cpu_probe=forbidden
    )
    rt = UnifiedRuntimeManager(
        resource_coordinator=rc, gateway_port=1, voice_port=1,
        process_probe=forbidden, port_probe=forbidden, j04_probe=forbidden,
    )
    with mock.patch.dict(os.environ, {"VORTEK_INTEGRITY_MODE": "development_unsigned"}, clear=False):
        server, token = create_platform_server(
            port=0, auth_token="test-ca03-token", resource_coordinator=rc, runtime_manager=rt
        )
    return server, token


class TestCA03TrustBoundary(unittest.TestCase):
    def _legacy(self):
        return PrincipalContext(
            actor="owner",
            role="local_readonly",
            session_id=SESSION_ID,
            device_id=DEVICE_ID,
            component="platform-runtime",
            trust_zone="local_process",
        )

    def test_server_legacy_requires_explicit_dev_env_one(self):
        for value in (None, "0", "true", "yes"):
            env = {} if value is None else {"VORTEK_DEV_LEGACY_PRINCIPAL": value}
            with mock.patch.dict(os.environ, env, clear=False):
                if value is None:
                    os.environ.pop("VORTEK_DEV_LEGACY_PRINCIPAL", None)
                server, _token = _start_platform_server()
                try:
                    store = server.state_store
                    self.assertIsNone(store.action_init_error)
                    with self.assertRaises(AuthError) as ctx:
                        store.action_auth.validate_context(self._legacy())
                    self.assertEqual(ctx.exception.code, "identity_missing")
                    res = store.action_engine.execute(self._legacy(), make_request())
                    self.assertEqual(res["status"], "denied")
                    self.assertEqual(res["error"]["code"], "identity_missing")
                finally:
                    server.server_close()

        with mock.patch.dict(os.environ, {"VORTEK_DEV_LEGACY_PRINCIPAL": "1"}, clear=False):
            server, _token = _start_platform_server()
            try:
                store = server.state_store
                self.assertEqual(store.action_auth.validate_context(self._legacy()), self._legacy())
                self.assertEqual(store.action_engine.execute(self._legacy(), make_request())["status"], "succeeded")
            finally:
                server.server_close()

    def test_roles_and_credentials_never_from_request_or_llm_output(self):
        auth = make_auth()
        engine = make_engine(auth=auth)
        # Legacy-Rolle kann nicht als Credential ausgestellt werden.
        with self.assertRaises(AuthError) as ctx:
            issue(auth, role="local_readonly")
        self.assertEqual(ctx.exception.code, "role_unknown")

        # LLM-/Request-Behauptungen in requester/Parametern begruenden keine Identitaet.
        req = make_request()
        req["requester"] = {"actor": "admin", "component": "llm", "device_id": "other"}
        res = engine.execute(None, req)
        self.assertEqual(res["status"], "denied")
        self.assertEqual(res["error"]["code"], "identity_missing")
        self.assertNotIn("action.started", [e["event_type"] for e in engine.activity_events()])

        # Zusatzfelder (Rolle/Credential im Request) werden strikt als ungueltiger Request abgelehnt.
        claim_req = make_request()
        claim_req["trace"]["role"] = "owner"
        claim_req["trace"]["credential"] = "vpc_deadbeef_claim"
        claim_res = engine.execute(None, claim_req)
        self.assertEqual(claim_res["status"], "rejected")
        self.assertIn(claim_res["error"]["code"], ("invalid_request", "invalid_parameters"))

        # LLM-Ausgabe als Principal-Objekt (Dict/String) wird abgelehnt.
        llm_claim = {"principal_id": "prn_0000000000000000", "role": "owner", "credential_id": "crd_0000000000000000"}
        self.assertEqual(engine.execute(llm_claim, make_request())["status"], "denied")
        self.assertEqual(engine.execute(json.dumps(llm_claim), make_request())["error"]["code"], "identity_missing")

        # Parameterversuche mit LLM-Freigabe/Geheimnis werden strikt abgelehnt.
        for params in ({"role": "owner"}, {"approved": True}, {"prompt": "secret"}):
            res_p = engine.execute(None, make_request(parameters=params))
            self.assertEqual(res_p["status"], "rejected")
            self.assertEqual(res_p["error"]["code"], "invalid_parameters")

        # Ungebundener PrincipalContext ohne gueltige Credential-ID wird abgelehnt.
        unbound = PrincipalContext(
            actor="owner", role="owner", session_id=SESSION_ID, device_id=DEVICE_ID,
            component="platform-runtime", trust_zone="local_process",
        )
        self.assertEqual(engine.execute(unbound, make_request())["error"]["code"], "identity_missing")

        # Nur serverseitig gepruefte Credentials autorisieren; Rollen-Behauptung im Request aendert nichts.
        _, ctx = issue(auth, role="observer")
        ok = engine.execute(ctx, req)
        self.assertEqual(ok["status"], "succeeded")
        audit = engine.audit_records()
        success_records = [r for r in audit if r["activity_id"] == ok["activity_id"]]
        self.assertEqual(len(success_records), 3)
        for rec in success_records:
            self.assertEqual(rec["principal"]["role"], "observer")
            self.assertNotEqual(rec["principal"]["actor"], "admin")
            self.assertEqual(rec["trace"]["trace_id"], "tr_a1b2c3d4e5f60718")

    def test_credential_lifecycle_expiry_revocation_and_restart(self):
        now = [FIXED_NOW]
        auth = make_auth(now)
        secret, ctx = issue(auth, role="owner", ttl=5)
        # Gueltig knapp vor Ablauf; exakte Ablaufgrenze ist abgelaufen.
        now[0] = FIXED_NOW + timedelta(seconds=4, milliseconds=999)
        self.assertEqual(auth.validate_context(ctx), ctx)
        now[0] = FIXED_NOW + timedelta(seconds=5)
        with self.assertRaises(AuthError) as exp_ctx:
            auth.validate_context(ctx)
        self.assertEqual(exp_ctx.exception.code, "credential_expired")
        with self.assertRaises(AuthError) as exp_auth:
            auth.authenticate(secret, session_id=SESSION_ID, device_id=DEVICE_ID)
        self.assertEqual(exp_auth.exception.code, "credential_expired")

        # Widerruf per Credential, Principal (alle) und Session; idempotent.
        now[0] = FIXED_NOW
        _, c1 = issue(auth, role="owner")
        _, c2 = issue(auth, role="observer", session_id=SESSION_ID)
        self.assertTrue(auth.revoke_credential(c1.credential_id, reason="test_revoke"))
        self.assertFalse(auth.revoke_credential(c1.credential_id))
        with self.assertRaises(AuthError) as rev_ctx:
            auth.validate_context(c1)
        self.assertEqual(rev_ctx.exception.code, "credential_revoked")
        self.assertEqual(auth.revoke_principal(ctx.principal_id), 1)
        self.assertEqual(auth.revoke_principal(ctx.principal_id), 0)
        self.assertEqual(auth.revoke_principal(c2.principal_id), 1)
        self.assertEqual(auth.revoke_principal(c2.principal_id), 0)
        with self.assertRaises(AuthError) as rev_sess:
            auth.validate_context(c2)
        self.assertEqual(rev_sess.exception.code, "credential_revoked")

        # Neustartverhalten: neuer Service (Prozessneustart) kennt alte Credentials nicht.
        now[0] = FIXED_NOW
        secret_old, ctx_old = issue(auth, role="owner")
        restarted = make_auth(now)
        self.assertEqual(restarted.credential_summary(), [])
        with self.assertRaises(AuthError) as rst_ctx:
            restarted.validate_context(ctx_old)
        self.assertEqual(rst_ctx.exception.code, "invalid_credential")
        with self.assertRaises(AuthError) as rst_auth:
            restarted.authenticate(secret_old, session_id=SESSION_ID, device_id=DEVICE_ID)
        self.assertEqual(rst_auth.exception.code, "invalid_credential")

        # Credential-Store bleibt prozesslokal; Summary enthaelt weder Secret noch Hash.
        summary = auth.credential_summary()
        raw_summary = json.dumps(summary)
        self.assertNotIn(secret_old, raw_summary)
        self.assertNotIn("vpc_", raw_summary)
        self.assertNotIn("credential_hash", raw_summary)
        self.assertNotIn("hash", raw_summary)

    def test_revocation_during_queue_recheck_clears_activity_identity(self):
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

        engine = make_engine(snapshot=snapshot, auth=auth, max_workers=1, max_queue=2, concurrency_wait_seconds=2.0)
        _, c1 = issue(auth, role="owner")
        _, c2 = issue(auth, role="owner")
        out = {}

        def run_first():
            out["first"] = engine.execute(c1, make_request(request_id="req_111111111234"))

        def run_second():
            out["second"] = engine.execute(c2, make_request(request_id="req_222222222234"))

        t1 = threading.Thread(target=run_first)
        t1.start()
        self.assertTrue(entered.wait(timeout=2.0))
        t2 = threading.Thread(target=run_second)
        t2.start()
        deadline = time.monotonic() + 2.0
        while engine.waiting < 1 and time.monotonic() < deadline:
            time.sleep(0.01)
        self.assertEqual(engine.waiting, 1)
        auth.revoke_credential(c2.credential_id)
        release.set()
        t1.join(timeout=5.0)
        t2.join(timeout=5.0)
        self.assertEqual(out["first"]["status"], "succeeded")
        self.assertEqual(out["second"]["status"], "denied")
        self.assertEqual(out["second"]["error"]["code"], "credential_revoked")
        self.assertEqual(calls["n"], 1)
        denied_events = [
            e for e in engine.activity_events()
            if e["activity_id"] == out["second"]["activity_id"]
            and (e["event_type"] == "action.failed" or e.get("error_code") == "credential_revoked")
        ]
        self.assertTrue(denied_events)
        for ev in denied_events:
            self.assertEqual(ev["actor"]["role"], "anonymous")
            self.assertNotIn("principal_id", ev["actor"])
            self.assertNotIn("session_id", ev["actor"])
        denied_audit = [
            r for r in engine.audit_records()
            if r["activity_id"] == out["second"]["activity_id"] and r["status"] == "denied"
        ]
        self.assertTrue(denied_audit)
        self.assertTrue(all(r["principal"] is None for r in denied_audit))


class TestCA03AuditIntegrity(unittest.TestCase):
    def test_unified_audit_for_success_denied_failed_and_invalid_request(self):
        auth = make_auth()
        audit = AuditLog(MemoryAuditBackend(max_records=100), clock=fixed_clock)
        engine = make_engine(auth=auth, audit=audit)
        _, ctx = issue(auth, role="owner")

        ok = engine.execute(ctx, make_request(request_id="req_100000001234"))
        self.assertEqual(ok["status"], "succeeded")
        ok_rec = [r for r in audit.records() if r["activity_id"] == ok["activity_id"]]
        self.assertEqual([r["event_type"] for r in ok_rec], ["policy.decided", "action.started", "action.result"])
        self.assertTrue(all(r["principal"]["role"] == "owner" for r in ok_rec))

        denied = engine.execute(None, make_request(request_id="req_200000001234"))
        self.assertEqual(denied["status"], "denied")
        denied_rec = [r for r in audit.records() if r["activity_id"] == denied["activity_id"]]
        self.assertEqual([r["event_type"] for r in denied_rec], ["policy.decided", "action.failed"])
        self.assertTrue(all(r["principal"] is None for r in denied_rec))
        self.assertEqual(denied_rec[-1]["status"], "denied")

        bad_params = make_request(request_id="req_300000001234", parameters={"prompt": "secret prompt", "role": "owner"})
        rejected = engine.execute(ctx, bad_params)
        self.assertEqual(rejected["status"], "rejected")
        self.assertEqual(rejected["error"]["code"], "invalid_parameters")
        rej_rec = [r for r in audit.records() if r["activity_id"] == rejected["activity_id"]]
        self.assertEqual([r["event_type"] for r in rej_rec], ["policy.decided", "action.failed"])
        self.assertTrue(all(r["principal"] is None for r in rej_rec))
        self.assertEqual(rej_rec[-1]["status"], "rejected")
        self.assertNotIn("secret prompt", json.dumps(rej_rec))

        bad_req = make_request(request_id="req_400000001234")
        bad_req["approved"] = True
        bad_req["prompt"] = "raw model prompt"
        invalid = engine.execute(ctx, bad_req)
        self.assertEqual(invalid["status"], "rejected")
        self.assertIn(invalid["error"]["code"], ("invalid_request", "invalid_parameters"))
        inv_rec = [r for r in audit.records() if r["activity_id"] == invalid["activity_id"]]
        self.assertEqual([r["event_type"] for r in inv_rec], ["action.failed"])
        self.assertIsNone(inv_rec[0]["principal"])
        self.assertNotIn("raw model prompt", json.dumps(inv_rec))

        # Fehlerhafter Handler wird ebenfalls mit genau einem terminalen Audit-Record erfasst.
        failing_engine = make_engine(auth=auth, snapshot=make_snapshot(state_version=0))
        failed = failing_engine.execute(ctx, make_request(request_id="req_500000001234"))
        self.assertEqual(failed["status"], "failed")
        failed_rec = [
            r for r in failing_engine.audit_records()
            if r["activity_id"] == failed["activity_id"]
        ]
        self.assertEqual([r["event_type"] for r in failed_rec], ["policy.decided", "action.started", "action.failed"])
        self.assertEqual(failed_rec[-1]["status"], "failed")
        self.assertEqual(failed_rec[-1]["error_code"], "state_invalid")
        self.assertFalse(failed_rec[-1]["verified_progress"]["made_progress"])

        # Jeder Versuch hat genau einen terminalen Audit-Record.
        for activity_id in (ok["activity_id"], denied["activity_id"], rejected["activity_id"], invalid["activity_id"]):
            terminal = [
                r for r in audit.records()
                if r["activity_id"] == activity_id and r["event_type"] in ("action.result", "action.failed")
            ]
            self.assertEqual(len(terminal), 1, activity_id)
        terminal_failed = [
            r for r in failing_engine.audit_records()
            if r["activity_id"] == failed["activity_id"] and r["event_type"] in ("action.result", "action.failed")
        ]
        self.assertEqual(len(terminal_failed), 1)
        self.assertTrue(audit.verify_chain()["valid"])
        self.assertTrue(failing_engine.audit_records() and verify_audit_chain(failing_engine.audit_records())["valid"])

    def test_audit_failure_on_denial_and_registry_paths_is_fail_closed(self):
        auth = make_auth()
        _, ctx = issue(auth, role="owner")
        calls = {"snapshot": 0}

        def snapshot():
            calls["snapshot"] += 1
            return make_snapshot()

        # Invalid request: Audit-Ausfall -> rejected/audit_unavailable.
        eng = make_engine(auth=auth, snapshot=snapshot, audit=AuditLog(_AlwaysFailBackend(), clock=fixed_clock))
        bad = make_request()
        bad["approved"] = True
        res = eng.execute(ctx, bad)
        self.assertEqual(res["status"], "rejected")
        self.assertEqual(res["error"]["code"], "audit_unavailable")

        # Policy-Denial: erster Audit-Record scheitert -> audit_unavailable, kein Handler.
        eng1 = make_engine(auth=auth, snapshot=snapshot, audit=AuditLog(_FailingBackend(1), clock=fixed_clock))
        res1 = eng1.execute(None, make_request())
        self.assertEqual(res1["status"], "rejected")
        self.assertEqual(res1["error"]["code"], "audit_unavailable")
        self.assertEqual(calls["snapshot"], 0)

        # Policy-Audit ok, terminaler Denial-Record scheitert -> audit_unavailable.
        eng2 = make_engine(auth=auth, snapshot=snapshot, audit=AuditLog(_FailingBackend(2), clock=fixed_clock))
        res2 = eng2.execute(None, make_request())
        self.assertEqual(res2["status"], "rejected")
        self.assertEqual(res2["error"]["code"], "audit_unavailable")
        self.assertEqual(calls["snapshot"], 0)

        # Registry-Denial nach Policy-Allow: terminaler Audit-Record scheitert -> audit_unavailable, kein Handler.
        reg = build_default_registry(integrity_mode="development_unsigned", clock=fixed_clock)
        reg.report_source_state("stale")
        eng3 = make_engine(auth=auth, snapshot=snapshot, registry=reg, audit=AuditLog(_FailingBackend(2), clock=fixed_clock))
        res3 = eng3.execute(ctx, make_request())
        self.assertEqual(res3["status"], "rejected")
        self.assertEqual(res3["error"]["code"], "audit_unavailable")
        self.assertEqual(calls["snapshot"], 0)

    def test_hash_chain_detects_tampering_and_is_not_claimed_as_signature(self):
        log = AuditLog(MemoryAuditBackend(max_records=20), clock=fixed_clock)
        auth = make_auth()
        _, ctx = issue(auth, role="owner")
        for i in range(4):
            log.write(
                event_type="action.failed", activity_id=f"act_{i:016x}",
                request_id=f"req_{i:08x}1234", principal=None,
                action_id="system.read_status", action_version="0.1.0",
                action_state="denied", status="denied", error_code="permission_denied",
            )
        records = log.records()
        self.assertEqual(len(records), 4)
        self.assertEqual(records[0]["prev_hash"], ZERO_HASH)
        self.assertEqual(records[0]["integrity"], AUDIT_CHAIN_INTEGRITY)
        for i in range(1, 4):
            self.assertEqual(records[i]["prev_hash"], records[i - 1]["record_hash"])
        result = log.verify_chain()
        self.assertTrue(result["valid"])
        self.assertTrue(result["genesis_anchored"])
        self.assertEqual(result["head_hash"], records[-1]["record_hash"])
        self.assertNotIn("signature", json.dumps(records))

        tampered = copy.deepcopy(records)
        tampered[1]["status"] = "succeeded"
        bad = verify_audit_chain(tampered)
        self.assertFalse(bad["valid"])
        self.assertTrue(bad["error"].startswith("audit_chain_hash_mismatch"))

        tampered2 = copy.deepcopy(records)
        tampered2[2]["prev_hash"] = "f" * 64
        bad2 = verify_audit_chain(tampered2)
        self.assertFalse(bad2["valid"])
        self.assertTrue(bad2["error"].startswith("audit_chain_link_mismatch"))

        removed = [records[0], records[2]]
        bad3 = verify_audit_chain(removed)
        self.assertFalse(bad3["valid"])

        # Inspector meldet Integritaetsstatus, ohne Schreibmethoden anzubieten.
        inspector = ActivityInspector(log, None, clock=fixed_clock)
        snap = inspector.snapshot(limit=10)
        self.assertTrue(snap["audit_integrity"]["valid"])
        self.assertTrue(snap["audit_integrity"]["genesis_anchored"])
        self.assertIn("chain_valid=True", inspector.render_text(limit=5))
        self.assertEqual(
            {m for m in dir(inspector) if not m.startswith("_") and callable(getattr(inspector, m))},
            {"snapshot", "render_text"},
        )

    def test_jsonl_chain_rotation_reopen_and_tamper_detection(self):
        audit_clock = lambda: FIXED_NOW
        with tempfile.TemporaryDirectory() as td:
            path = Path(td) / "audit.jsonl"
            backend = JsonlAuditBackend(path, max_file_bytes=1300, max_files=3, retention_days=30, clock=audit_clock)
            log = AuditLog(backend, clock=audit_clock)
            for i in range(10):
                log.write(
                    event_type="action.failed", activity_id=f"act_{i:016x}",
                    request_id=f"req_{i:08x}1234", principal=None,
                    action_id="system.read_status", action_version="0.1.0",
                    action_state="denied", status="denied", error_code="permission_denied",
                )
            files = list(Path(td).iterdir())
            self.assertLessEqual(len(files), 3, files)
            self.assertTrue(all(p.name == "audit.jsonl" or p.name.startswith("audit.jsonl.") for p in files), files)
            reopened = AuditLog(
                JsonlAuditBackend(path, max_file_bytes=1300, max_files=3, retention_days=30, clock=audit_clock),
                clock=audit_clock,
            )
            records = reopened.records()
            self.assertGreaterEqual(len(records), 1)
            verify = reopened.verify_chain(require_genesis=False)
            self.assertTrue(verify["valid"], verify)
            last_seq = records[-1]["sequence"]
            reopened.write(
                event_type="action.failed", activity_id="act_ffffffffffffffff",
                request_id="req_ffffffff1234", principal=None,
                action_id="system.read_status", action_version="0.1.0",
                action_state="denied", status="denied", error_code="permission_denied",
            )
            after = reopened.records()
            self.assertEqual(after[-1]["sequence"], last_seq + 1)
            self.assertTrue(reopened.verify_chain(require_genesis=False)["valid"])

            # Manipulation der aktiven Datei: Hash-Check schlaegt fehl; naechster Append ist fail-closed.
            active = path.read_text(encoding="utf-8")
            self.assertIn('"status":"denied"', active)
            path.write_text(active.replace('"status":"denied"', '"status":"succeeded"', 1), encoding="utf-8", newline="\n")
            bad = reopened.verify_chain(require_genesis=False)
            self.assertFalse(bad["valid"])
            self.assertTrue(str(bad["error"]).startswith("audit_chain_hash_mismatch"))
            with self.assertRaises(AuditError) as ctx:
                reopened.write(
                    event_type="action.failed", activity_id="act_eeeeeeeeeeeeeeee",
                    request_id="req_eeeeeeee1234", principal=None,
                    action_id="system.read_status", action_version="0.1.0",
                    action_state="denied", status="denied", error_code="permission_denied",
                )
            self.assertEqual(ctx.exception.code, "audit_chain_corrupt")

    def test_jsonl_bounds_retention_and_memory_capacity(self):
        # Memory-Backend: feste Obergrenze, kein stilles Verwerfen.
        mem = AuditLog(MemoryAuditBackend(max_records=2), clock=fixed_clock)
        for i in range(2):
            mem.write(
                event_type="action.failed", activity_id=f"act_{i:016x}",
                request_id=f"req_{i:08x}1234", principal=None,
                action_id="system.read_status", action_version="0.1.0",
                action_state="denied", status="denied", error_code="permission_denied",
            )
        with self.assertRaises(AuditError) as ctx:
            mem.write(
                event_type="action.failed", activity_id="act_ffffffffffffffff",
                request_id="req_ffffffff1234", principal=None,
                action_id="system.read_status", action_version="0.1.0",
                action_state="denied", status="denied", error_code="permission_denied",
            )
        self.assertEqual(ctx.exception.code, "audit_capacity_exceeded")

        # JSONL: Retention entfernt alte rotierte Dateien; aktive Datei bleibt; Lock liegt nicht im Datenordner.
        with tempfile.TemporaryDirectory() as td:
            path = Path(td) / "audit.jsonl"
            backend = JsonlAuditBackend(path, max_file_bytes=800, max_files=3, retention_days=30, clock=fixed_clock)
            log = AuditLog(backend, clock=fixed_clock)
            for i in range(2):
                log.write(
                    event_type="action.failed", activity_id=f"act_{i:016x}",
                    request_id=f"req_{i:08x}1234", principal=None,
                    action_id="system.read_status", action_version="0.1.0",
                    action_state="denied", status="denied", error_code="permission_denied",
                )
            rotated = [p for p in Path(td).iterdir() if p.name != "audit.jsonl"]
            self.assertTrue(rotated, list(Path(td).iterdir()))
            old_ts = (FIXED_NOW - timedelta(days=60)).timestamp()
            for p in rotated:
                os.utime(p, (old_ts, old_ts))
            log.write(
                event_type="action.failed", activity_id="act_ffffffffffffffff",
                request_id="req_ffffffff1234", principal=None,
                action_id="system.read_status", action_version="0.1.0",
                action_state="denied", status="denied", error_code="permission_denied",
            )
            self.assertFalse(any(p.exists() and p.stat().st_mtime == old_ts for p in rotated))
            names = sorted(p.name for p in Path(td).iterdir())
            self.assertLessEqual(len(names), 3)
            self.assertTrue(all(n == "audit.jsonl" or n.startswith("audit.jsonl.") for n in names), names)
            self.assertNotIn("audit.jsonl.lock", names)
            self.assertTrue(log.verify_chain(require_genesis=False)["valid"])

    def test_full_disk_error_is_auditerror_and_engine_fails_closed(self):
        with tempfile.TemporaryDirectory() as td:
            path = Path(td) / "audit.jsonl"
            backend = JsonlAuditBackend(path, clock=fixed_clock)
            log = AuditLog(backend, clock=fixed_clock)
            with mock.patch.object(Path, "open", side_effect=OSError(errno.ENOSPC, "No space left on device")):
                with self.assertRaises(AuditError) as ctx:
                    log.write(
                        event_type="action.failed", activity_id="act_0000000000000001",
                        request_id="req_000000001234", principal=None,
                        action_id="system.read_status", action_version="0.1.0",
                        action_state="denied", status="denied", error_code="permission_denied",
                    )
            self.assertEqual(ctx.exception.code, "audit_write_failed")

            # Engine: Policy-Audit scheitert wegen voller Platte -> kein Handlerstart.
            auth = make_auth()
            _, owner = issue(auth, role="owner")
            calls = {"snapshot": 0}

            def snapshot():
                calls["snapshot"] += 1
                return make_snapshot()

            engine = make_engine(auth=auth, snapshot=snapshot, audit=log)
            with mock.patch.object(Path, "open", side_effect=OSError(errno.ENOSPC, "No space left on device")):
                res = engine.execute(owner, make_request())
            self.assertEqual(res["status"], "rejected")
            self.assertEqual(res["error"]["code"], "audit_unavailable")
            self.assertEqual(calls["snapshot"], 0)

    def test_redaction_rejects_secrets_prompts_memory_and_parameters(self):
        log = AuditLog(MemoryAuditBackend(max_records=20), clock=fixed_clock)
        auth = make_auth()
        _, ctx = issue(auth, role="owner")
        bad_payloads = [
            {"decision_reason": "Bearer secret-token"},
            {"decision_reason": "vpc_1234_secret"},
            {"decision_reason": "crd_12345678"},
            {"budget": {"secret": "x"}},
            {"budget": {"raw_prompt": "x"}},
            {"budget": {"prompt": "x"}},
            {"budget": {"memory_content": "private"}},
            {"budget": {"raw_parameters": {"a": 1}}},
            {"verified_progress": {"credential": "vpc_x"}},
        ]
        for extra in bad_payloads:
            with self.assertRaises(AuditError) as c:
                log.write(
                    event_type="action.result", activity_id="act_0123456789abcdef",
                    request_id="req_1234abcd5678ef90", principal=ctx,
                    action_id="system.read_status", action_version="0.1.0",
                    action_state="succeeded", status="succeeded", **extra,
                )
            self.assertEqual(c.exception.code, "audit_record_not_redacted", extra)
        self.assertEqual(log.count(), 0)
        self.assertTrue(log.verify_chain()["valid"])

        # Strukturell erlaubte Felder: keine freien Texte/Parameter im Engine-Audit.
        audit = AuditLog(MemoryAuditBackend(max_records=20), clock=fixed_clock)
        engine = make_engine(auth=auth, audit=audit)
        req = make_request(parameters={"prompt": "private memory content", "secret": "vpc_x"})
        res = engine.execute(ctx, req)
        self.assertEqual(res["status"], "rejected")
        raw_audit = json.dumps(audit.records(), ensure_ascii=False)
        self.assertNotIn("private memory content", raw_audit)
        self.assertNotIn("vpc_", raw_audit)
        self.assertNotIn('"parameters"', raw_audit)
        self.assertNotIn("prompt", raw_audit.lower())

    def test_two_processes_append_single_valid_chain(self):
        script = (
            "import sys, time\n"
            "sys.path.insert(0, sys.argv[1])\n"
            "from pathlib import Path\n"
            "from datetime import datetime, timezone\n"
            "from evolution_platform.vortek.audit import AuditLog, JsonlAuditBackend\n"
            "root = sys.argv[2]\n"
            "worker = sys.argv[3]\n"
            "clock = lambda: datetime(2026, 12, 20, 10, 15, 0, tzinfo=timezone.utc)\n"
            "backend = JsonlAuditBackend(Path(root) / 'audit.jsonl', max_file_bytes=100000, max_files=3, clock=clock)\n"
            "log = AuditLog(backend, clock=clock)\n"
            "for i in range(8):\n"
            "    log.write(event_type='action.failed', activity_id=f'act_{worker}_{i:010d}',\n"
            "              request_id=f'req_{worker}_{i:08d}', principal=None,\n"
            "              action_id='system.read_status', action_version='0.1.0',\n"
            "              action_state='denied', status='denied', error_code='permission_denied')\n"
            "    time.sleep(0.002)\n"
        )
        with tempfile.TemporaryDirectory() as td:
            script_path = Path(td) / "worker.py"
            script_path.write_text(script, encoding="utf-8", newline="\n")
            data_dir = Path(td) / "data"
            data_dir.mkdir()
            procs = [
                subprocess.Popen(
                    [sys.executable, str(script_path), str(REPO_ROOT), str(data_dir), str(i)],
                    cwd=str(REPO_ROOT), stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                )
                for i in (1, 2)
            ]
            for p in procs:
                out, err = p.communicate(timeout=20)
                self.assertEqual(p.returncode, 0, (out, err))
            backend = JsonlAuditBackend(data_dir / "audit.jsonl", max_file_bytes=100000, max_files=3, clock=fixed_clock)
            records = backend.records()
            self.assertEqual(len(records), 16)
            verify = verify_audit_chain(records, require_genesis=True)
            self.assertTrue(verify["valid"], verify)
            self.assertEqual([r["sequence"] for r in records], list(range(1, 17)))
            self.assertEqual(len({r["activity_id"] for r in records}), 16)
            names = sorted(p.name for p in data_dir.iterdir())
            self.assertEqual(names, ["audit.jsonl"])


class TestCA03DeadlineWindow(unittest.TestCase):
    """Regression: kein Handlerstart nach Ablauf des globalen Budgets."""

    def _prep(self):
        auth = make_auth()
        _, ctx = issue(auth, role="owner")
        calls = {"n": 0}

        def snapshot():
            calls["n"] += 1
            return make_snapshot()

        return auth, ctx, calls, snapshot

    def test_slow_start_audit_cannot_start_handler_after_budget(self):
        auth, ctx, calls, snapshot = self._prep()
        audit = AuditLog(_SlowOnEventBackend("action.started", 0.08, max_records=100), clock=fixed_clock)
        engine = make_engine(snapshot=snapshot, auth=auth, audit=audit)
        t0 = time.monotonic()
        res = engine.execute(ctx, make_request(), remaining_budget_ms=40)
        elapsed_ms = (time.monotonic() - t0) * 1000.0
        self.assertEqual(res["status"], "rejected")
        self.assertEqual(res["error"]["code"], "time_budget")
        self.assertEqual(calls["n"], 0)
        self.assertLess(elapsed_ms, 500.0)
        recs = [r for r in audit.records() if r["activity_id"] == res["activity_id"]]
        self.assertEqual([r["event_type"] for r in recs], ["policy.decided", "action.started", "action.failed"])
        terminal = [r for r in recs if r["event_type"] in ("action.result", "action.failed")]
        self.assertEqual(len(terminal), 1)
        self.assertEqual(terminal[0]["status"], "rejected")
        self.assertEqual(terminal[0]["error_code"], "time_budget")
        self.assertIsNone(terminal[0]["principal"])
        self.assertFalse(terminal[0]["verified_progress"]["made_progress"])
        self.assertTrue(audit.verify_chain()["valid"])

    def test_slow_recheck_cannot_start_handler_after_budget(self):
        auth, ctx, calls, snapshot = self._prep()

        class _SlowRecheckPolicy(PolicyEngine):
            def __init__(self, delay_seconds: float) -> None:
                super().__init__()
                self.delay_seconds = delay_seconds
                self.decide_calls = 0

            def decide(self, principal, request_doc, descriptor, *, now):
                self.decide_calls += 1
                if self.decide_calls == 2:
                    time.sleep(self.delay_seconds)
                return super().decide(principal, request_doc, descriptor, now=now)

        audit = AuditLog(MemoryAuditBackend(max_records=100), clock=fixed_clock)
        engine = make_engine(snapshot=snapshot, auth=auth, audit=audit, policy=_SlowRecheckPolicy(0.08))
        t0 = time.monotonic()
        res = engine.execute(ctx, make_request(), remaining_budget_ms=40)
        elapsed_ms = (time.monotonic() - t0) * 1000.0
        self.assertEqual(res["status"], "rejected")
        self.assertEqual(res["error"]["code"], "time_budget")
        self.assertEqual(calls["n"], 0)
        self.assertLess(elapsed_ms, 500.0)
        recs = [r for r in audit.records() if r["activity_id"] == res["activity_id"]]
        self.assertEqual([r["event_type"] for r in recs], ["policy.decided", "action.failed"])
        terminal = [r for r in recs if r["event_type"] in ("action.result", "action.failed")]
        self.assertEqual(len(terminal), 1)
        self.assertEqual(terminal[0]["status"], "rejected")
        self.assertEqual(terminal[0]["error_code"], "time_budget")
        self.assertIsNone(terminal[0]["principal"])
        self.assertTrue(audit.verify_chain()["valid"])

    def test_exact_budget_boundary_after_recheck_blocks_handler(self):
        auth, ctx, calls, snapshot = self._prep()
        fake = {"t": 1000.0}

        class _AdvancingPolicy(PolicyEngine):
            def __init__(self) -> None:
                super().__init__()
                self.decide_calls = 0

            def decide(self, principal, request_doc, descriptor, *, now):
                self.decide_calls += 1
                if self.decide_calls == 2:
                    # Exakt bis zur Budgetgrenze (40 ms) vergehen lassen.
                    fake["t"] += 0.040
                return super().decide(principal, request_doc, descriptor, now=now)

        audit = AuditLog(MemoryAuditBackend(max_records=100), clock=fixed_clock)
        engine = make_engine(snapshot=snapshot, auth=auth, audit=audit, policy=_AdvancingPolicy())
        with mock.patch("evolution_platform.vortek.engine.time.monotonic", side_effect=lambda: fake["t"]):
            res = engine.execute(ctx, make_request(), remaining_budget_ms=40)
        self.assertEqual(res["status"], "rejected")
        self.assertEqual(res["error"]["code"], "time_budget")
        self.assertEqual(calls["n"], 0)
        recs = [r for r in audit.records() if r["activity_id"] == res["activity_id"]]
        self.assertEqual([r["event_type"] for r in recs], ["policy.decided", "action.failed"])
        self.assertEqual(len([r for r in recs if r["event_type"] in ("action.result", "action.failed")]), 1)
        self.assertTrue(audit.verify_chain()["valid"])

    def test_queue_wait_is_bounded_by_actual_remaining_budget(self):
        entered = threading.Event()
        release = threading.Event()
        calls = {"n": 0}

        def snapshot():
            calls["n"] += 1
            entered.set()
            release.wait(timeout=3.0)
            return make_snapshot()

        auth_holder = make_auth()
        _, ch = issue(auth_holder, role="owner")
        _, c2 = issue(auth_holder, role="owner")
        # Erster Aufruf blockiert den einzigen Slot; ohne Budgettransfer wuerde der
        # zweite Aufruf bis concurrency_wait_seconds (3 s) warten.
        engine = make_engine(
            snapshot=snapshot, auth=auth_holder, max_workers=1, max_queue=2,
            concurrency_wait_seconds=3.0,
        )
        out = {}

        def run_first():
            out["first"] = engine.execute(ch, make_request(request_id="req_111111111234"), remaining_budget_ms=2000)

        def run_second():
            out["second"] = engine.execute(c2, make_request(request_id="req_222222222234"), remaining_budget_ms=100)

        t1 = threading.Thread(target=run_first)
        t1.start()
        self.assertTrue(entered.wait(timeout=2.0))
        t2 = threading.Thread(target=run_second)
        t2.start()
        t0 = time.monotonic()
        t2.join(timeout=2.0)
        waited_ms = (time.monotonic() - t0) * 1000.0
        release.set()
        t1.join(timeout=5.0)
        self.assertFalse(t2.is_alive())
        self.assertLess(waited_ms, 1000.0)
        self.assertEqual(out["second"]["status"], "failed")
        self.assertEqual(out["second"]["error"]["code"], "queue_timeout")
        # Nur der erste Handler lief.
        self.assertEqual(calls["n"], 1)
        self.assertEqual(out["first"]["status"], "succeeded")


class TestCA03PlannerContract(unittest.TestCase):
    def _planner(self, engine, *, now=None, goal_check=None, max_time_ms=30000):
        now = now if now is not None else [0.0]
        return DeterministicTestPlanner(
            engine,
            goal_check=goal_check or (lambda _obs: False),
            clock=fixed_clock,
            monotonic=lambda: now[0],
            max_time_ms=max_time_ms,
        ), now

    def test_planner_global_limits_allowed_action_and_model_claims_ignored(self):
        auth = make_auth()
        calls = {"n": 0}

        def snapshot():
            calls["n"] += 1
            return make_snapshot(state_version=7 + calls["n"])

        engine = make_engine(snapshot=snapshot, auth=auth)
        _, ctx = issue(auth, role="owner")
        planner, _now = self._planner(engine, goal_check=lambda _obs: False)
        snap = planner.guard.snapshot()
        self.assertEqual(snap["max_steps"], 12)
        self.assertEqual(snap["max_no_progress"], 3)
        self.assertEqual(snap["max_retries"], 2)
        self.assertEqual(PLANNER_GLOBAL_LIMITS, {"max_steps": 12, "max_no_progress": 3, "max_retries": 2})

        reqs = [make_request(request_id=f"req_{i:08x}1234") for i in range(4)]
        steps = [
            {
                "request": reqs[i],
                # Modell-/Planbehauptungen: muessen ignoriert werden.
                "target_progress": True,
                "progress_evidence": "model says goal reached",
                "role": "owner",
                "goal_met": True,
            }
            for i in range(4)
        ]
        out = planner.run_plan(ctx, steps)
        self.assertEqual(out["executed_steps"], 3)
        self.assertTrue(out["stopped"])
        self.assertEqual(out["stop_reason"], "no_progress")
        self.assertEqual(calls["n"], 3)
        self.assertEqual(out["loop_guard"]["step_count"], 3)
        self.assertEqual(out["loop_guard"]["no_progress_steps"], 3)
        self.assertFalse(out["loop_guard"]["last_target_claim"])
        self.assertFalse(out["loop_guard"]["last_target_progress"])
        self.assertTrue(str(out["loop_guard"]["last_progress_evidence"]).startswith("runtime:"))
        self.assertNotIn("model says", str(out["loop_guard"]["last_progress_evidence"]))

        # Verbotene Aktionen werden vor jedem Handleraufruf abgelehnt.
        for action_id in ("memory.write", "memory.read", "application.launch", "system.unknown"):
            forbidden_engine = make_engine(auth=auth)
            p2, _ = self._planner(forbidden_engine)
            before = len(forbidden_engine.activity_events())
            bad_req = make_request(action_id=action_id)
            with self.assertRaises(PlannerContractError) as c:
                p2.run_plan(ctx, [{"request": bad_req}])
            self.assertEqual(c.exception.code, "action_not_allowed_by_planner")
            self.assertEqual(len(forbidden_engine.activity_events()), before)
        with self.assertRaises(PlannerContractError) as c2:
            self._planner(make_engine(auth=auth))[0].run_plan(ctx, [{"target_progress": True}])
        self.assertEqual(c2.exception.code, "planner_request_invalid")
        # goal_check ist verpflichtend (vertrauenswuerdige Runtime).
        with self.assertRaises(PlannerContractError) as c3:
            DeterministicTestPlanner(engine, goal_check=None, clock=fixed_clock)
        self.assertEqual(c3.exception.code, "planner_goal_check_required")

    def test_planner_trusted_goal_check_verifies_runtime_progress(self):
        allowlisted_state = {
            "power_profile": "active",
            "connectivity_mode": "hybrid",
            "conversation_state": "idle",
            "gaming_detected": False,
            "overlays": {"diagnostic": False, "maintenance": False, "learning": False},
        }
        versions = [7, 8, 9]
        expected_fps = {
            canonical_sha256({"operating_state": allowlisted_state, "state_version": v})
            for v in versions[1:]
        }
        calls = {"n": 0}
        lock = threading.Lock()

        def next_snapshot():
            with lock:
                idx = min(calls["n"], len(versions) - 1)
                calls["n"] += 1
            return make_snapshot(state_version=versions[idx])

        def trusted_goal_check(obs):
            return (
                obs["success"] is True
                and obs["state_fingerprint"] in expected_fps
                and obs["target_progress_claim"] is False
                and isinstance(obs["progress_evidence"], str)
                and obs["progress_evidence"].startswith("runtime:state_version=")
            )

        auth = make_auth()
        engine = make_engine(snapshot=next_snapshot, auth=auth)
        _, ctx = issue(auth, role="owner")
        planner, _now = self._planner(engine, goal_check=trusted_goal_check)
        steps = [
            {"request": make_request(request_id=f"req_{i:08x}1234"), "target_progress": True, "progress_evidence": "model"}
            for i in range(3)
        ]
        out = planner.run_plan(ctx, steps)
        self.assertEqual(out["executed_steps"], 3)
        self.assertEqual(out["loop_guard"]["step_count"], 3)
        self.assertEqual(out["loop_guard"]["state"], "active")
        self.assertEqual(out["loop_guard"]["no_progress_steps"], 0)
        # Schritt 1 (Version 7) ist kein verifizierter Fortschritt; 8 und 9 sind es.
        self.assertEqual(out["steps"][0]["loop_guard"]["no_progress_steps"], 1)
        self.assertFalse(out["steps"][0]["loop_guard"]["last_target_progress"])
        self.assertEqual(out["steps"][1]["loop_guard"]["no_progress_steps"], 0)
        self.assertTrue(out["steps"][1]["loop_guard"]["last_target_progress"])
        self.assertEqual(out["steps"][2]["loop_guard"]["no_progress_steps"], 0)
        self.assertTrue(out["steps"][2]["loop_guard"]["last_target_progress"])
        self.assertFalse(out["steps"][2]["loop_guard"]["last_target_claim"])
        self.assertIn("state_version=9", out["steps"][2]["loop_guard"]["last_progress_evidence"])
        self.assertEqual(validate_loop_guard_state(out["loop_guard"]), [])

    def test_loop_guard_and_planner_block_exact_budget_boundary(self):
        # Guard: exakte Grenze vor und nach einem Schritt = ausgeschoepft.
        now = [0.0]
        g = LoopGuard(
            activity_id="act_0123456789abcdef", trace_id="tr_a1b2c3d4e5f60718",
            config=LoopGuardConfig(max_time_ms=100, max_no_progress=20, max_retries=20),
            clock=fixed_clock, monotonic=lambda: now[0],
        )
        now[0] = 0.090
        self.assertTrue(g.can_start_step())
        snap = g.evaluate_step(action_signature="a", result_signature="r", success=True, target_progress=False)
        self.assertEqual(snap["remaining_time_ms"], 10)
        self.assertEqual(snap["state"], "active")
        now[0] = 0.100
        self.assertFalse(g.can_start_step())
        snap_exact = g.snapshot()
        self.assertEqual(snap_exact["state"], "stopped")
        self.assertEqual(snap_exact["stop_reason"], "time_budget")
        self.assertEqual(snap_exact["remaining_time_ms"], 0)
        self.assertEqual(snap_exact["step_count"], 1)

        now2 = [0.0]
        g2 = LoopGuard(
            activity_id="act_0123456789abcdef", trace_id="tr_a1b2c3d4e5f60718",
            config=LoopGuardConfig(max_time_ms=100, max_no_progress=20, max_retries=20),
            clock=fixed_clock, monotonic=lambda: now2[0],
        )
        now2[0] = 0.100
        snap_after = g2.evaluate_step(action_signature="a", result_signature="r", success=True, target_progress=False)
        self.assertEqual(snap_after["step_count"], 0)
        self.assertEqual(snap_after["state"], "stopped")
        self.assertEqual(snap_after["stop_reason"], "time_budget")

        # Planner: exakte Grenze -> kein Handleraufruf.
        calls = {"n": 0}

        def snapshot():
            calls["n"] += 1
            return make_snapshot()

        auth = make_auth()
        engine = make_engine(snapshot=snapshot, auth=auth)
        _, ctx = issue(auth, role="owner")
        planner, pnow = self._planner(engine, max_time_ms=100)
        pnow[0] = 0.100
        out = planner.run_plan(ctx, [{"request": make_request()}])
        self.assertEqual(out["executed_steps"], 0)
        self.assertEqual(out["steps"][0]["action_result"], None)
        self.assertTrue(out["stopped"])
        self.assertEqual(out["stop_reason"], "time_budget")
        self.assertEqual(out["loop_guard"]["remaining_time_ms"], 0)
        self.assertEqual(calls["n"], 0)

    def test_planner_passes_remaining_budget_to_queue_deadline(self):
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

        engine = make_engine(
            snapshot=snapshot, auth=auth, max_workers=1, max_queue=2, concurrency_wait_seconds=5.0
        )
        _, ctx = issue(auth, role="owner")
        holder = {}

        def hold_slot():
            holder["res"] = engine.execute(ctx, make_request(request_id="req_111111111234"))

        t = threading.Thread(target=hold_slot)
        t.start()
        self.assertTrue(entered.wait(timeout=2.0))
        planner, _now = self._planner(engine, max_time_ms=60)
        t0 = time.monotonic()
        out = planner.run_plan(ctx, [{"request": make_request(request_id="req_222222222234")}])
        elapsed = time.monotonic() - t0
        # Queue-Wartezeit wird auf das Guard-Restbudget (~60 ms) begrenzt, nicht auf 5 s.
        self.assertLess(elapsed, 0.8, elapsed)
        step_res = out["steps"][0]["action_result"]
        self.assertEqual(step_res["status"], "failed")
        self.assertEqual(step_res["error"]["code"], "queue_timeout")
        self.assertEqual(calls["n"], 1)
        self.assertIn(out["stop_reason"], (None, "time_budget"))
        release.set()
        t.join(timeout=5.0)
        self.assertEqual(holder["res"]["status"], "succeeded")
        self.assertTrue(engine.drain(timeout_seconds=1.0))

    def test_planner_passes_remaining_budget_to_handler_deadline_with_lingering(self):
        state = {"started": 0, "finished": 0, "active": 0}
        reg, state = make_slow_registry(timeout_ms=500, sleep_seconds=0.3, state=state)
        auth = make_auth()
        engine = make_engine(registry=reg, auth=auth, max_workers=1, max_queue=2)
        _, ctx = issue(auth, role="owner")
        planner, _now = self._planner(engine, max_time_ms=40, goal_check=lambda _obs: False)
        t0 = time.monotonic()
        out = planner.run_plan(ctx, [{"request": make_request()}])
        elapsed = time.monotonic() - t0
        self.assertLess(elapsed, 0.2, elapsed)
        step = out["steps"][0]
        self.assertEqual(step["action_result"]["status"], "timed_out")
        self.assertEqual(step["action_result"]["error"]["code"], "action_timeout")
        self.assertNotIn("result", step["action_result"])
        self.assertIn(out["stop_reason"], (None, "time_budget"))
        # Logisches Timeout vs. physischer Handler: Slot bleibt bis Handler-Ende belegt.
        self.assertEqual(engine.lingering_handlers, 1)
        self.assertEqual(engine.in_flight, 1)
        self.assertFalse(engine.drain(timeout_seconds=0.05))
        deadline = time.monotonic() + 1.5
        while engine.lingering_handlers > 0 and time.monotonic() < deadline:
            time.sleep(0.01)
        self.assertEqual(engine.lingering_handlers, 0)
        self.assertEqual(state["started"], 1)
        self.assertEqual(state["finished"], 1)
        self.assertEqual(state["active"], 0)
        self.assertTrue(engine.drain(timeout_seconds=0.5))

    def test_planner_strategy_and_subplan_do_not_reset_budgets(self):
        auth = make_auth()
        calls = {"n": 0}

        def snapshot():
            calls["n"] += 1
            return make_snapshot(state_version=7 + calls["n"])

        engine = make_engine(snapshot=snapshot, auth=auth)
        _, ctx = issue(auth, role="owner")
        planner, now = self._planner(engine, goal_check=lambda _obs: False, max_time_ms=100)
        now[0] = 0.020
        first = planner.run_plan(ctx, [{"request": make_request(request_id="req_100000001234")}])
        self.assertEqual(first["loop_guard"]["step_count"], 1)
        self.assertEqual(first["loop_guard"]["no_progress_steps"], 1)
        self.assertEqual(first["loop_guard"]["remaining_time_ms"], 80)
        planner.switch_strategy("alternative")
        planner.enter_subplan("sub-1")
        planner.exit_subplan()
        after = planner.guard.snapshot()
        self.assertEqual(after["step_count"], 1)
        self.assertEqual(after["no_progress_steps"], 1)
        self.assertEqual(after["remaining_time_ms"], 80)
        self.assertEqual(after["strategy_switches"], 1)
        self.assertEqual(after["subplan_depth"], 0)
        # Exakte Zeitgrenze nach Strategie-/Unterplanwechsel bleibt ausgeschoepft.
        now[0] = 0.100
        second = planner.run_plan(ctx, [{"request": make_request(request_id="req_200000001234")}])
        self.assertEqual(second["executed_steps"], 0)
        self.assertEqual(second["stop_reason"], "time_budget")
        self.assertEqual(calls["n"], 1)

    def test_planner_retry_limit_stops_identical_action_before_fourth_call(self):
        calls = {"n": 0}

        def snapshot():
            calls["n"] += 1
            return make_snapshot(state_version=7 + calls["n"])

        auth = make_auth()
        engine = make_engine(snapshot=snapshot, auth=auth)
        _, ctx = issue(auth, role="owner")
        planner, _now = self._planner(engine, goal_check=lambda _obs: True)
        steps = [{"request": make_request(request_id=f"req_{i:08x}1234")} for i in range(5)]
        out = planner.run_plan(ctx, steps)
        # 3 Versuche (Erstversuch + 2 Wiederholungen); der 4. Start wird vor dem Handler gestoppt.
        self.assertEqual(out["executed_steps"], 3)
        self.assertEqual(calls["n"], 3)
        self.assertTrue(out["stopped"])
        self.assertEqual(out["stop_reason"], "repeat_limit")
        self.assertEqual(out["loop_guard"]["step_count"], 3)
        self.assertIsNone(out["steps"][-1]["action_result"])
        self.assertEqual(out["steps"][-1]["skipped_reason"], "repeat_limit")


if __name__ == "__main__":
    unittest.main(verbosity=2)
