"""Action Engine (CA01/CA02).

Interne API im bestehenden E07D-Prozess, nicht ueber HTTP erreichbar. Genau
eine ausfuehrbare Action: system.read_status.

CA02-Haertung:
- atomare Ausfuehrungsreservierung mit begrenzten Workern und Warteschlange
- deklarierte Deadlines (Queue-Wartezeit und Handler-Timeout, kein harter
  Thread-Abbruch; ein abgelaufener Handler-Thread ist ausdruecklich nicht
  gewaltsam beendet)
- genau ein terminales Ergebnis je Ausfuehrung
- erneute Principal-/Policy-Pruefung unmittelbar vor Ausfuehrung
- getrennte Audit- und UI-Activity-Pfade, Audit-Identitaet aus Principal
"""

from __future__ import annotations

import copy
import hashlib
import json
import math
import queue
import re
import secrets
import threading
import time
from datetime import datetime, timezone
from typing import Any, Callable

from . import SCHEMA_ACTION_V1
from .activity import ActivitySink
from .audit import AuditError, AuditLog
from .contracts import (
    descriptor_sha256,
    parameter_digest,
    utc_after,
    validate_action_request,
    validate_action_result,
    validate_permission_decision,
)
from .handlers import ActionError
from .policy import LEGACY_INTERNAL_ROLE, PolicyEngine, PrincipalContext
from .registry import CapabilityRegistry
from .schema_subset import validate as json_schema_validate

REQUEST_ID_RE = re.compile(r"^req_[0-9a-f]{8,32}$")

ERROR_MESSAGES = {
    "identity_missing": "No trusted server identity is present.",
    "role_unknown": "The local role is not known.",
    "permission_denied": "The local role is not allowed to run this action.",
    "invalid_credential": "The credential is not valid.",
    "credential_expired": "The credential has expired.",
    "credential_revoked": "The credential has been revoked.",
    "session_mismatch": "The credential is not bound to this session.",
    "device_mismatch": "The credential is not bound to this device.",
    "identity_mismatch": "The principal context does not match its credential binding.",
    "action_unknown": "The action is not registered.",
    "action_version_mismatch": "The requested action version is not registered.",
    "invalid_parameters": "The parameters do not match the strict action input schema.",
    "invalid_request": "The action request does not match the contract.",
    "write_action_disabled": "Writing actions are disabled.",
    "system_change_disabled": "System-changing actions are disabled.",
    "unknown_effect_denied": "Actions with unknown effect are denied.",
    "trust_zone_denied": "The identity trust zone is not allowed.",
    "risk_tier_denied": "The risk tier is not allowed for this policy.",
    "action_disabled": "The action is disabled by configuration.",
    "handler_not_installed": "No trusted handler is installed for this action.",
    "descriptor_missing": "No descriptor is available for this action.",
    "sensor_unsupported": "A required sensor is not supported by the contract.",
    "state_unavailable": "The operating state is not available.",
    "state_stale": "The operating state snapshot is stale.",
    "state_invalid": "The operating state snapshot is invalid.",
    "adapter_error": "The action handler failed.",
    "adapter_invalid_output": "The action handler returned output that violates the output schema.",
    "concurrency_limit_exceeded": "The action concurrency limit is reached.",
    "queue_full": "The execution queue is full.",
    "queue_timeout": "The execution queue wait deadline was exceeded.",
    "action_timeout": "The action handler deadline was exceeded.",
    "audit_unavailable": "The audit path is not available; execution was not started.",
    "audit_write_failed": "The audit path rejected the result; no result is returned.",
    "time_budget": "The execution time budget is exhausted.",
    "engine_shutdown": "The action engine is shut down.",
    "policy_internal_error": "The policy decision violated its contract.",
    "user_cancel": "The action was cancelled by the user.",
}


class _GateError(Exception):
    def __init__(self, code: str) -> None:
        super().__init__(code)
        self.code = code


class ActionEngine:
    def __init__(
        self,
        *,
        registry: CapabilityRegistry,
        policy: PolicyEngine,
        snapshot_provider: Callable[[], Any],
        activity_sink: ActivitySink | None = None,
        clock: Callable[[], datetime] | None = None,
        concurrency_wait_seconds: float = 1.0,
        auth_service: Any | None = None,
        audit_log: AuditLog | None = None,
        max_workers: int = 4,
        max_queue: int = 16,
        allow_legacy_internal: bool = False,
    ) -> None:
        self._registry = registry
        self._policy = policy
        self._snapshot_provider = snapshot_provider
        self._activity = activity_sink or ActivitySink(clock=clock)
        self._audit = audit_log or AuditLog(clock=clock)
        self._clock = clock or (lambda: datetime.now(timezone.utc))
        self._concurrency_wait_seconds = max(0.0, float(concurrency_wait_seconds))
        self._auth = auth_service
        self._allow_legacy_internal = bool(allow_legacy_internal)
        self._max_workers = max(1, int(max_workers))
        self._max_queue = max(0, int(max_queue))
        self._state_lock = threading.Lock()
        self._gate_cond = threading.Condition(self._state_lock)
        self._closed = False
        self._in_flight = 0
        self._active_total = 0
        self._waiting = 0
        self._lingering = 0
        self._active_by_action: dict[str, int] = {}

    # -------------------------------------------------------------- properties
    @property
    def closed(self) -> bool:
        with self._state_lock:
            return self._closed

    @property
    def in_flight(self) -> int:
        with self._state_lock:
            return self._in_flight

    @property
    def waiting(self) -> int:
        with self._state_lock:
            return self._waiting

    @property
    def lingering_handlers(self) -> int:
        """Laufende Handler, deren logisches Ergebnis bereits timed_out ist."""
        with self._state_lock:
            return self._lingering

    def activity_events(self) -> list[dict[str, Any]]:
        return self._activity.events()

    def audit_records(self, limit: int | None = None) -> list[dict[str, Any]]:
        return self._audit.records(limit=limit)

    def close(self) -> None:
        with self._gate_cond:
            self._closed = True
            self._gate_cond.notify_all()

    def drain(self, timeout_seconds: float | None = None) -> bool:
        """Wartet auf das Ende laufender Reservierungen (kein harter Abbruch)."""
        with self._gate_cond:
            if timeout_seconds is None:
                while self._active_total > 0:
                    self._gate_cond.wait(0.05)
                return True
            deadline = time.monotonic() + max(0.0, timeout_seconds)
            while self._active_total > 0:
                remaining = deadline - time.monotonic()
                if remaining <= 0:
                    return False
                self._gate_cond.wait(remaining)
            return True

    # ----------------------------------------------------------------- helpers
    def _now_iso(self, now: datetime) -> str:
        return now.astimezone(timezone.utc).strftime("%Y-%m-%dT%H:%M:%S.%f")[:-3] + "Z"

    def _extract_request_id(self, request_doc: Any) -> str:
        if isinstance(request_doc, dict):
            rid = request_doc.get("request_id")
            if isinstance(rid, str) and REQUEST_ID_RE.match(rid):
                return rid
        raw = json.dumps(request_doc, sort_keys=True, separators=(",", ":"), default=str, ensure_ascii=False)
        return "req_" + hashlib.sha256(raw.encode("utf-8")).hexdigest()[:16]

    def _acquire_slot(self, action_id: str, action_limit: int, timeout_seconds: float) -> None:
        deadline = time.monotonic() + max(0.0, timeout_seconds)
        limit = max(1, int(action_limit))

        def available() -> bool:
            return (
                self._active_total < self._max_workers
                and self._active_by_action.get(action_id, 0) < limit
            )

        with self._gate_cond:
            if self._closed:
                raise _GateError("engine_shutdown")
            if not available():
                if self._waiting >= self._max_queue:
                    raise _GateError("queue_full")
                self._waiting += 1
                try:
                    while not available():
                        if self._closed:
                            raise _GateError("engine_shutdown")
                        remaining = deadline - time.monotonic()
                        if remaining <= 0:
                            raise _GateError("queue_timeout")
                        self._gate_cond.wait(remaining)
                    if self._closed:
                        raise _GateError("engine_shutdown")
                finally:
                    self._waiting -= 1
            # Atomare Reservierung unter demselben Lock wie close().
            self._active_total += 1
            self._active_by_action[action_id] = self._active_by_action.get(action_id, 0) + 1
            self._in_flight += 1

    def _release_slot(self, action_id: str) -> None:
        with self._gate_cond:
            self._active_total = max(0, self._active_total - 1)
            cur = self._active_by_action.get(action_id, 0)
            if cur <= 1:
                self._active_by_action.pop(action_id, None)
            else:
                self._active_by_action[action_id] = cur - 1
            self._in_flight = max(0, self._in_flight - 1)
            self._gate_cond.notify_all()

    def _change_lingering(self, delta: int) -> None:
        with self._gate_cond:
            self._lingering = max(0, self._lingering + delta)
            self._gate_cond.notify_all()

    def _invoke_with_timeout(
        self,
        handler: Callable[..., Any],
        args: tuple[Any, ...],
        timeout_seconds: float,
        *,
        on_handler_end: Callable[[], None] | None = None,
        cancel_event: threading.Event | None = None,
    ) -> tuple[str, Any, bool]:
        """Fuehrt den Handler in einem Daemon-Thread mit Deadline aus.

        Rueckgabe: (kind, value, handler_still_running). Bei Ablauf wird
        timed_out geliefert. Der Thread wird nicht gewaltsam beendet; sein
        spaeteres Ergebnis wird ignoriert. Der Worker-Slot wird erst ueber
        on_handler_end freigegeben, wenn der Handler-Thread tatsaechlich endet.
        """
        if timeout_seconds <= 0:
            return "timeout", None, False
        if isinstance(cancel_event, threading.Event) and cancel_event.is_set():
            return "cancelled", None, False
        outcome: "queue.Queue[tuple[str, Any]]" = queue.Queue(maxsize=1)
        exit_state = {"done": False, "lingering": False}
        exit_lock = threading.Lock()

        def finish() -> None:
            with exit_lock:
                exit_state["done"] = True
                was_lingering = exit_state["lingering"]
            if was_lingering:
                self._change_lingering(-1)
            if on_handler_end is not None:
                on_handler_end()

        def runner() -> None:
            try:
                value = handler(*args)
                try:
                    outcome.put_nowait(("ok", value))
                except queue.Full:
                    pass
            except BaseException as exc:  # noqa: BLE001 - an Aufrufer melden
                try:
                    outcome.put_nowait(("error", exc))
                except queue.Full:
                    pass
            finally:
                finish()

        t = threading.Thread(target=runner, name="vortek-action-handler", daemon=True)
        t.start()
        deadline = time.monotonic() + max(0.0, timeout_seconds)
        while t.is_alive():
            if isinstance(cancel_event, threading.Event) and cancel_event.is_set():
                break
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                break
            t.join(min(0.01, remaining))
        with exit_lock:
            if not exit_state["done"]:
                exit_state["lingering"] = True
                self._change_lingering(1)
                mark_lingering = True
            else:
                mark_lingering = False
        if mark_lingering:
            if isinstance(cancel_event, threading.Event) and cancel_event.is_set():
                return "cancelled", None, True
            return "timeout", None, True
        try:
            kind, value = outcome.get_nowait()
            return kind, value, False
        except queue.Empty:
            return "error", RuntimeError("handler_without_result"), False

    def _audit_principal_ok(self, principal: Any) -> bool:
        if not isinstance(principal, PrincipalContext):
            return False
        if self._auth is not None:
            return bool(getattr(principal, "credential_id", ""))
        return (
            self._allow_legacy_internal
            and principal.role == LEGACY_INTERNAL_ROLE
            and not principal.credential_id
            and principal.trust_zone == "local_process"
            and principal.component == "platform-runtime"
            and principal.auth_method == "internal_context"
        )

    def _required_audit(self, **kwargs: Any) -> bool:
        """Schreibt einen Audit-Record; False bedeutet deterministisch Audit-Ausfall."""
        try:
            self._audit.write(**kwargs)
            return True
        except AuditError:
            return False

    def _audit_meta_from_request(self, request_doc: Any) -> tuple[str, str, dict[str, Any]]:
        aid = "unknown"
        version = "0.0.0"
        trace: dict[str, Any] = {}
        if isinstance(request_doc, dict):
            raw_aid = request_doc.get("action_id")
            if (
                isinstance(raw_aid, str)
                and len(raw_aid) <= 80
                and re.match(r"^[a-z][a-z0-9_]*(\.[a-z][a-z0-9_]*)+$", raw_aid)
            ):
                aid = raw_aid
            raw_ver = request_doc.get("action_version")
            if isinstance(raw_ver, str) and re.match(r"^\d+\.\d+\.\d+$", raw_ver):
                version = raw_ver
            raw_trace = request_doc.get("trace")
            if isinstance(raw_trace, dict):
                for key in ("trace_id", "span_id", "correlation_id"):
                    val = raw_trace.get(key)
                    if isinstance(val, str) and len(val) <= 64:
                        trace[key] = val
        return aid, version, trace

    def _emit(
        self,
        *,
        activity_id: str,
        request_id: str,
        event_type: str,
        trace: dict[str, Any],
        actor_principal: Any,
        action_id: str | None,
        action_version: str | None,
        state: str,
        summary: str,
        result_summary: str | None = None,
        error_code: str | None = None,
        duration_ms: int | None = None,
        progress: dict[str, Any] | None = None,
    ) -> dict[str, Any]:
        # Actor-Identitaet ausschliesslich aus dem vertrauenswuerdigen Principal.
        actor: dict[str, Any] = {"component": "action-engine"}
        if isinstance(actor_principal, PrincipalContext):
            if isinstance(actor_principal.session_id, str) and actor_principal.session_id:
                actor["session_id"] = actor_principal.session_id
            if isinstance(actor_principal.device_id, str) and actor_principal.device_id:
                actor["device_id"] = actor_principal.device_id
            if actor_principal.principal_id:
                actor["principal_id"] = actor_principal.principal_id
            if actor_principal.role:
                actor["role"] = actor_principal.role
        else:
            # Kein Principal: Trace-IDs bleiben reine Korrelation, nie Identitaet.
            actor["role"] = "anonymous"
        action: dict[str, Any] = {
            "action_id": action_id or "unknown",
            "action_version": action_version or "0.0.0",
            "state": state,
        }
        return self._activity.emit(
            activity_id=activity_id,
            request_id=request_id,
            event_type=event_type,
            trace=trace,
            actor=actor,
            action=action,
            summary=summary,
            result_summary=result_summary,
            error_code=error_code,
            duration_ms=duration_ms,
            progress=progress,
        )

    def _build_result(
        self,
        *,
        request_id: str,
        activity_id: str,
        status: str,
        now: datetime,
        event_ids: list[str],
        result: dict[str, Any] | None = None,
        error_code: str | None = None,
        message: str | None = None,
        retryable: bool = False,
        duration_ms: int = 0,
        made_progress: bool | None = None,
    ) -> dict[str, Any]:
        doc: dict[str, Any] = {
            "schema": SCHEMA_ACTION_V1,
            "document_type": "action_result",
            "request_id": request_id,
            "activity_id": activity_id,
            "status": status,
            "completed_at_utc": self._now_iso(now),
            "resource_usage": {"duration_ms": max(0, int(duration_ms)), "model_calls": 0},
        }
        if status == "succeeded":
            doc["result"] = result
        else:
            code = error_code or "adapter_error"
            doc["error"] = {
                "code": code,
                "message": (message or ERROR_MESSAGES.get(code, "The action failed."))[:240],
                "retryable": bool(retryable),
            }
        if event_ids:
            doc["activity_event_ids"] = event_ids
        if made_progress is not None:
            doc["progress"] = {"made_progress": bool(made_progress)}
        errs = validate_action_result(doc)
        if errs:
            raise ValueError("internal_result_contract_violation:" + ";".join(errs))
        return doc

    # ----------------------------------------------------------------- execute
    def execute(
        self,
        principal: Any,
        request_doc: Any,
        *,
        remaining_budget_ms: int | None = None,
        activity_id: str | None = None,
        on_handler_start: Callable[[], None] | None = None,
        cancel_event: threading.Event | None = None,
    ) -> dict[str, Any]:
        now = self._clock()
        if remaining_budget_ms is not None:
            if isinstance(remaining_budget_ms, bool) or not isinstance(remaining_budget_ms, int) or remaining_budget_ms < 0:
                raise ValueError("remaining_budget_ms_invalid")
        budget_started = time.monotonic()
        # Monotone absolute Deadline: Restbudget wird aus einer festen Deadline
        # abgeleitet und nie aus einem frueheren Zwischenwert fortgeschrieben.
        deadline_mono: float | None = None
        if remaining_budget_ms is not None:
            deadline_mono = budget_started + remaining_budget_ms / 1000.0

        def _budget_remaining_ms() -> int | None:
            """Verbleibendes Budget gegen die monotone Deadline; <= 0 = ausgeschoepft."""
            if deadline_mono is None:
                return None
            elapsed_ms = int(math.ceil((time.monotonic() - budget_started) * 1000.0))
            return remaining_budget_ms - elapsed_ms

        if activity_id is None:
            activity_id = "act_" + secrets.token_hex(8)
        elif not isinstance(activity_id, str) or not re.fullmatch(r"act_[0-9a-f]{8,32}", activity_id):
            raise ValueError("activity_id_invalid")
        request_id = self._extract_request_id(request_doc)
        event_ids: list[str] = []
        activity_principal: Any = None

        if self.closed:
            baid, bver, btr = self._audit_meta_from_request(request_doc)
            audited = self._required_audit(
                event_type="action.failed", activity_id=activity_id, request_id=request_id,
                principal=None, action_id=baid, action_version=bver,
                action_state="rejected", status="rejected", trace=btr,
                error_code="engine_shutdown", verified_progress={"made_progress": False},
            )
            return self._build_result(
                request_id=request_id,
                activity_id=activity_id,
                status="rejected",
                now=now,
                event_ids=[],
                error_code="engine_shutdown" if audited else "audit_unavailable",
            )

        # 1) Request-Vertrag (strikt, keine unbekannten Felder/Schema-Konstrukte)
        env_errs = validate_action_request(request_doc)
        if env_errs:
            code = "invalid_request"
            if isinstance(request_doc, dict):
                probe = copy.deepcopy(request_doc)
                probe["parameters"] = {}
                if not validate_action_request(probe):
                    code = "invalid_parameters"
            baid, bver, _btr = self._audit_meta_from_request(request_doc)
            # Audit ist auch fuer ungueltige Requests Pflicht; keine Parameter/Rohtexte.
            audited = self._required_audit(
                event_type="action.failed", activity_id=activity_id, request_id=request_id,
                principal=None, action_id=baid, action_version=bver,
                action_state="rejected", status="rejected", trace={},
                error_code=code, verified_progress={"made_progress": False},
            )
            return self._build_result(
                request_id=request_id,
                activity_id=activity_id,
                status="rejected",
                now=now,
                event_ids=[],
                error_code=code if audited else "audit_unavailable",
            )

        trace = request_doc["trace"]
        action_id = request_doc["action_id"]
        action_version = request_doc["action_version"]

        def emit(event_type: str, state: str, summary: str, **kwargs: Any) -> dict[str, Any]:
            ev = self._emit(
                activity_id=activity_id,
                request_id=request_id,
                event_type=event_type,
                trace=trace,
                actor_principal=activity_principal,
                action_id=action_id,
                action_version=action_version,
                state=state,
                summary=summary,
                **kwargs,
            )
            event_ids.append(ev["event_id"])
            return ev

        def gate_failure(
            *, status: str, code: str, action_state: str, policy_state: str,
            policy_summary: str, fail_summary: str,
        ) -> dict[str, Any]:
            """Einheitlicher Audit-/Activity-Pfad fuer Denials/Rejections vor Ausfuehrung."""
            emit("policy.decided", policy_state, policy_summary, error_code=code)
            if not self._required_audit(
                event_type="policy.decided", activity_id=activity_id, request_id=request_id,
                principal=None, action_id=action_id, action_version=action_version,
                action_state=policy_state, status=status, trace=trace, decision_reason=code,
            ):
                emit("action.failed", "rejected", "Action rejected: audit unavailable.", error_code="audit_unavailable")
                return self._build_result(
                    request_id=request_id, activity_id=activity_id, status="rejected",
                    now=self._clock(), event_ids=event_ids, error_code="audit_unavailable",
                )
            if not self._required_audit(
                event_type="action.failed", activity_id=activity_id, request_id=request_id,
                principal=None, action_id=action_id, action_version=action_version,
                action_state=action_state, status=status, trace=trace, error_code=code,
                verified_progress={"made_progress": False},
            ):
                emit("action.failed", "rejected", "Action rejected: audit unavailable.", error_code="audit_unavailable")
                return self._build_result(
                    request_id=request_id, activity_id=activity_id, status="rejected",
                    now=self._clock(), event_ids=event_ids, error_code="audit_unavailable",
                )
            emit(
                "action.failed", action_state, fail_summary,
                result_summary=f"Result status: {status}.", error_code=code,
            )
            return self._build_result(
                request_id=request_id, activity_id=activity_id, status=status,
                now=self._clock(), event_ids=event_ids, error_code=code, made_progress=False,
            )

        # Budget ist schon vor jeglicher Ausfuehrung ausgeschoepft (inkl. exakter 0-Grenze).
        if remaining_budget_ms is not None and remaining_budget_ms <= 0:
            audited = self._required_audit(
                event_type="action.failed", activity_id=activity_id, request_id=request_id,
                principal=None, action_id=action_id, action_version=action_version,
                action_state="rejected", status="rejected", trace=trace,
                error_code="time_budget", verified_progress={"made_progress": False},
            )
            if not audited:
                emit("action.failed", "rejected", "Action rejected: audit unavailable.", error_code="audit_unavailable")
                return self._build_result(
                    request_id=request_id, activity_id=activity_id, status="rejected",
                    now=self._clock(), event_ids=event_ids, error_code="audit_unavailable",
                )
            emit(
                "action.failed", "rejected", "Action rejected: time budget exhausted.",
                result_summary="Result status: rejected.", error_code="time_budget",
            )
            return self._build_result(
                request_id=request_id, activity_id=activity_id, status="rejected",
                now=self._clock(), event_ids=event_ids, error_code="time_budget", made_progress=False,
            )

        # 2) Deskriptor / Version
        desc_entry = self._registry.get_descriptor(action_id, action_version)
        if desc_entry is None:
            code = "action_version_mismatch" if self._registry.action_known(action_id) else "action_unknown"
            return gate_failure(
                status="denied", code=code, action_state="denied", policy_state="denied",
                policy_summary=f"Policy decision: deny ({code}).",
                fail_summary=f"Action ended with status denied: {code}.",
            )
        descriptor = desc_entry["descriptor"]

        # 3) Parameter strikt gegen das deklarierte Eingabeschema (inkl. Schema-Check)
        param_errs = json_schema_validate(request_doc["parameters"], descriptor["input_schema"])
        if param_errs:
            return gate_failure(
                status="rejected", code="invalid_parameters", action_state="rejected", policy_state="rejected",
                policy_summary="Policy decision: not evaluated; parameters are invalid.",
                fail_summary="Action ended with status rejected: invalid_parameters.",
            )

        # 4) Policy (nur vertrauenswuerdiger Serverkontext, nie Request-Felder)
        decision = self._policy.decide(principal, request_doc, descriptor, now=now)
        dec_errs = validate_permission_decision(decision)
        if dec_errs:
            return gate_failure(
                status="denied", code="policy_internal_error", action_state="denied", policy_state="denied",
                policy_summary="Policy decision: deny (policy_internal_error).",
                fail_summary="Action ended with status denied: policy_internal_error.",
            )
        reason = decision["reason_codes"][0]
        if decision["decision"] != "allow":
            return gate_failure(
                status="denied", code=reason, action_state="denied", policy_state="denied",
                policy_summary=f"Policy decision: deny ({reason}).",
                fail_summary=f"Action ended with status denied: {reason}.",
            )

        # 4b) Principal-Identitaet serverseitig pruefen (B-01)
        audit_principal: PrincipalContext | None = None
        auth_code: str | None = None
        now_check = self._clock()
        if self._auth is not None:
            try:
                self._auth.validate_context(principal, now=now_check)
                audit_principal = principal
                activity_principal = audit_principal
            except Exception as exc:  # AuthError oder unerwarteter Fehler -> Default Deny
                auth_code = str(getattr(exc, "code", "identity_missing"))
        else:
            if self._audit_principal_ok(principal):
                audit_principal = principal
                activity_principal = audit_principal
            else:
                auth_code = "identity_missing"

        if auth_code is not None:
            return gate_failure(
                status="denied", code=auth_code, action_state="denied", policy_state="denied",
                policy_summary=f"Policy decision: deny ({auth_code}).",
                fail_summary=f"Action ended with status denied: {auth_code}.",
            )

        # Audit der Policy-Entscheidung ist fuer die Ausfuehrung Pflicht.
        try:
            self._audit.write(
                event_type="policy.decided", activity_id=activity_id, request_id=request_id,
                principal=audit_principal, action_id=action_id, action_version=action_version,
                action_state="authorized", status="allow", trace=trace,
                decision_reason=reason,
            )
        except AuditError:
            emit("action.failed", "rejected", "Action rejected: audit unavailable.", error_code="audit_unavailable")
            return self._build_result(
                request_id=request_id, activity_id=activity_id, status="rejected",
                now=self._clock(), event_ids=event_ids, error_code="audit_unavailable",
            )
        emit("policy.decided", "authorized", "Policy decision: allow (role_allowed).")

        # 5) Registry-Freigabe (Handler installiert, Konfiguration, Wirkungsklasse)
        role = getattr(principal, "role", None)

        def deny_or_fail(
            status: str, code: str, state: str, *, retryable: bool = False,
            message: str | None = None,
        ) -> dict[str, Any]:
            # Denials/Rejections tragen keine Audit-Identitaet; erst gepruefte
            # Ausfuehrungsfehler duerfen den verifizierten Principal tragen.
            rec_principal = None if status in ("denied", "rejected") else audit_principal
            if not self._required_audit(
                event_type="action.failed", activity_id=activity_id, request_id=request_id,
                principal=rec_principal, action_id=action_id, action_version=action_version,
                action_state=state, status=status, trace=trace, error_code=code,
                verified_progress={"made_progress": False},
            ):
                emit("action.failed", "rejected", "Action rejected: audit unavailable.", error_code="audit_unavailable")
                return self._build_result(
                    request_id=request_id, activity_id=activity_id, status="rejected",
                    now=self._clock(), event_ids=event_ids, error_code="audit_unavailable",
                    made_progress=False,
                )
            emit(
                "action.failed", state, f"Action ended with status {status}: {code}.",
                result_summary=f"Result status: {status}.", error_code=code,
            )
            return self._build_result(
                request_id=request_id, activity_id=activity_id, status=status,
                now=self._clock(), event_ids=event_ids, error_code=code,
                retryable=retryable, message=message, made_progress=False,
            )

        view = self._registry.execution_view(action_id, action_version, role=role)
        if view["state"] != "available":
            code = str(view["reason"] or "action_disabled")
            status = "denied" if view["state"] in ("disabled", "denied", "unsupported") else "failed"
            return deny_or_fail(status, code, "denied" if status == "denied" else "failed")
        handler_entry = self._registry.get_handler(action_id, action_version)
        if handler_entry is None:
            return deny_or_fail("failed", "handler_not_installed", "failed")

        # 6) Atomare Ausfuehrungsreservierung (Worker + Warteschlange + Action-Limit)
        concurrency_limit = int(descriptor["resource_requirements"].get("concurrency_limit", 1))
        queue_wait_seconds = self._concurrency_wait_seconds
        if deadline_mono is not None:
            # Queue-Wartezeit auf tatsaechlich verbleibendes Budget begrenzen.
            queue_left_ms = _budget_remaining_ms()
            if queue_left_ms <= 0:
                return deny_or_fail("rejected", "time_budget", "rejected")
            queue_wait_seconds = min(queue_wait_seconds, queue_left_ms / 1000.0)
        try:
            self._acquire_slot(action_id, concurrency_limit, queue_wait_seconds)
        except _GateError as exc:
            status = "rejected" if exc.code == "engine_shutdown" else "failed"
            return deny_or_fail(status, exc.code, "rejected" if status == "rejected" else "failed")

        slot_lock = threading.Lock()
        slot_state = {"released": False}

        def release_slot_once() -> None:
            with slot_lock:
                if slot_state["released"]:
                    return
                slot_state["released"] = True
            self._release_slot(action_id)

        slot_owned_by_thread = False
        try:
            if self.closed:
                return deny_or_fail("rejected", "engine_shutdown", "rejected")

            budget_left_ms: int | None = None
            if deadline_mono is not None:
                budget_left_ms = _budget_remaining_ms()
                if budget_left_ms <= 0:
                    return deny_or_fail("rejected", "time_budget", "rejected")

            # 6b) Erneute Pruefung von Identitaet und Berechtigung unmittelbar vor Ausfuehrung
            now_pre = self._clock()
            if self._auth is not None:
                try:
                    self._auth.validate_context(principal, now=now_pre)
                except Exception as exc:
                    code = str(getattr(exc, "code", "identity_missing"))
                    activity_principal = None
                    audit_principal = None
                    return gate_failure(
                        status="denied", code=code, action_state="denied", policy_state="denied",
                        policy_summary=f"Policy decision: deny ({code}).",
                        fail_summary=f"Action ended with status denied: {code}.",
                    )
            recheck = self._policy.decide(principal, request_doc, descriptor, now=now_pre)
            if validate_permission_decision(recheck) or recheck["decision"] != "allow":
                code = (
                    recheck["reason_codes"][0]
                    if isinstance(recheck, dict) and recheck.get("reason_codes")
                    else "policy_internal_error"
                )
                activity_principal = None
                audit_principal = None
                return gate_failure(
                    status="denied", code=code, action_state="denied", policy_state="denied",
                    policy_summary=f"Policy decision: deny ({code}).",
                    fail_summary=f"Action ended with status denied: {code}.",
                )

            # Budget auch nach dem Recheck (moegliche langsame Auth-/Policy-Pruefung) pruefen.
            if deadline_mono is not None:
                budget_left_ms = _budget_remaining_ms()
                if budget_left_ms <= 0:
                    return deny_or_fail("rejected", "time_budget", "rejected")

            # 6c) Audit-Start vor jeder Wirkung
            if isinstance(cancel_event, threading.Event) and cancel_event.is_set():
                return deny_or_fail("cancelled", "user_cancel", "cancelled")
            try:
                self._audit.write(
                    event_type="action.started", activity_id=activity_id, request_id=request_id,
                    principal=audit_principal, action_id=action_id, action_version=action_version,
                    action_state="running", status="running", trace=trace,
                )
            except AuditError:
                emit("action.failed", "rejected", "Action rejected: audit unavailable.", error_code="audit_unavailable")
                return self._build_result(
                    request_id=request_id, activity_id=activity_id, status="rejected",
                    now=self._clock(), event_ids=event_ids, error_code="audit_unavailable",
                )

            t0 = time.perf_counter()
            max_age_ms = self._registry.max_age_ms_for(action_id, action_version)
            rr = descriptor["resource_requirements"]
            timeout_ms = int(rr.get("timeout_ms", 1000))
            max_runtime_ms = int(rr.get("max_runtime_ms", timeout_ms))
            timeout_ms = max(1, min(timeout_ms, max_runtime_ms))
            req_timeout = request_doc.get("timeout_ms")
            if isinstance(req_timeout, int) and not isinstance(req_timeout, bool) and req_timeout > 0:
                timeout_ms = min(timeout_ms, req_timeout)
            if deadline_mono is not None:
                # Restbudget unmittelbar vor Handlerstart erneut gegen die absolute
                # Deadline pruefen; ein langsames Start-Audit darf keinen Handlerstart
                # nach Budgetablauf ermoeglichen.
                budget_left_ms = _budget_remaining_ms()
                if budget_left_ms <= 0:
                    return deny_or_fail("rejected", "time_budget", "rejected")
                # Verbleibendes Guard-Budget begrenzt zusaetzlich die Handler-Deadline.
                timeout_ms = min(timeout_ms, max(1, budget_left_ms))

            # Autoritativer Startzeitpunkt: action.started wird erst unmittelbar
            # vor dem tatsaechlichen Handlerstart emittiert (nach allen Policy-,
            # Principal- und Budgetpruefungen).
            emit("action.started", "running", "Action started.")
            if on_handler_start is not None:
                try:
                    on_handler_start()
                except Exception:
                    pass

            outcome_kind, outcome_value, handler_still_running = self._invoke_with_timeout(
                handler_entry["handler"],
                (self._snapshot_provider, self._clock(), max_age_ms),
                timeout_ms / 1000.0,
                on_handler_end=release_slot_once,
                cancel_event=cancel_event,
            )
            slot_owned_by_thread = bool(handler_still_running)
            duration_ms = int(round((time.perf_counter() - t0) * 1000))

            status = "failed"
            final_state = "failed"
            error_code: str | None = None
            error_message: str | None = None
            retryable = False
            output: dict[str, Any] | None = None
            made_progress = False
            audit_event = "action.failed"

            if outcome_kind == "ok":
                output = outcome_value
                if json_schema_validate(output, descriptor["output_schema"]):
                    error_code = "adapter_invalid_output"
                    error_message = ERROR_MESSAGES[error_code]
                else:
                    status = "succeeded"
                    final_state = "succeeded"
                    audit_event = "action.result"
            elif outcome_kind == "timeout":
                status = "timed_out"
                final_state = "timed_out"
                error_code = "action_timeout"
                error_message = ERROR_MESSAGES[error_code]
            elif outcome_kind == "cancelled":
                status = "cancelled"
                final_state = "cancelled"
                error_code = "user_cancel"
                error_message = ERROR_MESSAGES[error_code]
            else:
                exc = outcome_value
                if isinstance(exc, ActionError):
                    error_code = exc.code
                    error_message = exc.message
                    retryable = exc.retryable
                else:
                    error_code = "adapter_error"
                    error_message = ERROR_MESSAGES[error_code]

            # Audit-Ergebnis ist Pflicht. Bei Auditfehler wird kein Ergebnis
            # ausgeliefert; stattdessen genau ein terminales Fehlerergebnis.
            try:
                self._audit.write(
                    event_type=audit_event, activity_id=activity_id, request_id=request_id,
                    principal=audit_principal, action_id=action_id, action_version=action_version,
                    action_state=final_state, status=status, trace=trace,
                    duration_ms=duration_ms, error_code=error_code,
                    verified_progress={
                        "made_progress": made_progress,
                        "objective": action_id,
                    },
                )
            except AuditError:
                emit(
                    "action.failed", "failed", "Action failed: audit_write_failed.",
                    result_summary="Result status: failed.", error_code="audit_write_failed",
                    duration_ms=duration_ms,
                )
                return self._build_result(
                    request_id=request_id, activity_id=activity_id, status="failed",
                    now=self._clock(), event_ids=event_ids, error_code="audit_write_failed",
                    duration_ms=duration_ms, made_progress=False,
                )

            if status == "succeeded":
                emit(
                    "action.result", "succeeded",
                    "Action read status snapshot and returned a bounded result.",
                    result_summary="Result status: succeeded.",
                    duration_ms=duration_ms, progress={"made_progress": False},
                )
                return self._build_result(
                    request_id=request_id, activity_id=activity_id, status="succeeded",
                    now=self._clock(), event_ids=event_ids, result=output,
                    duration_ms=duration_ms, made_progress=False,
                )

            emit(
                "action.failed", final_state, f"Action failed: {error_code}.",
                result_summary=f"Result status: {status}.", error_code=error_code,
                duration_ms=duration_ms,
            )
            return self._build_result(
                request_id=request_id, activity_id=activity_id, status=status,
                now=self._clock(), event_ids=event_ids, error_code=error_code,
                message=error_message, retryable=retryable, duration_ms=duration_ms,
                made_progress=False,
            )
        finally:
            if not slot_owned_by_thread:
                release_slot_once()
