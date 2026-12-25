"""Deterministic Loop Guard (CA02 Phase 3).

Drei getrennte Groessen: Erfolg, Neuheit und tatsaechlicher Zielfortschritt.
Erfolg oder Neuheit allein setzen den Fortschrittszaehler nicht zurueck.
Budgets sind global und werden durch Strategiewechsel oder Unterplaene nicht
zurueckgesetzt.

Initiale Obergrenzen: 12 Schritte, 3 aufeinanderfolgende Schritte ohne
verifizierten Fortschritt, 2 Wiederholungen zusaetzlich zum Erstversuch.
"""

from __future__ import annotations

import copy
import hashlib
import math
import time
from dataclasses import dataclass
from datetime import datetime, timezone
from typing import Any, Callable

from . import POLICY_VERSION
from .contracts import validate_loop_guard_state

ACTIVITY_ID_RE_TEXT = "act_"
TRACE_ID_TEXT = "tr_"

STOP_REASONS = (
    "no_progress",
    "repeat_limit",
    "step_limit",
    "time_budget",
    "strategy_limit",
    "unsafe_side_effect",
    "user_cancel",
)


class LoopGuardError(Exception):
    def __init__(self, code: str, detail: str = "") -> None:
        super().__init__(f"{code}:{detail}" if detail else code)
        self.code = code
        self.detail = detail


@dataclass(frozen=True)
class LoopGuardConfig:
    max_steps: int = 12
    max_no_progress: int = 3
    max_retries: int = 2
    max_time_ms: int = 30000
    max_strategy_switches: int = 10
    max_subplan_depth: int = 10

    def __post_init__(self) -> None:
        if not (1 <= self.max_steps <= 100):
            raise LoopGuardError("loop_config_invalid", "max_steps")
        if not (1 <= self.max_no_progress <= 20):
            raise LoopGuardError("loop_config_invalid", "max_no_progress")
        if not (0 <= self.max_retries <= 20):
            raise LoopGuardError("loop_config_invalid", "max_retries")
        if not (1 <= self.max_time_ms <= 600000):
            raise LoopGuardError("loop_config_invalid", "max_time_ms")
        if not (0 <= self.max_strategy_switches <= 10):
            raise LoopGuardError("loop_config_invalid", "max_strategy_switches")
        if not (0 <= self.max_subplan_depth <= 10):
            raise LoopGuardError("loop_config_invalid", "max_subplan_depth")


def _iso(now: datetime) -> str:
    return now.strftime("%Y-%m-%dT%H:%M:%S.%f")[:-3] + "Z"


def _sig_key(value: str) -> str:
    return hashlib.sha256(value.encode("utf-8")).hexdigest()[:16]


class LoopGuard:
    def __init__(
        self,
        *,
        activity_id: str,
        trace_id: str,
        policy_version: str = POLICY_VERSION,
        config: LoopGuardConfig | None = None,
        clock: Callable[[], datetime] | None = None,
        monotonic: Callable[[], float] | None = None,
        goal_check: Callable[[dict[str, Any]], bool] | None = None,
        on_event: Callable[[dict[str, Any]], None] | None = None,
    ) -> None:
        if not isinstance(activity_id, str) or not activity_id.startswith(ACTIVITY_ID_RE_TEXT):
            raise LoopGuardError("loop_invalid_activity_id")
        if not isinstance(trace_id, str) or not trace_id.startswith(TRACE_ID_TEXT):
            raise LoopGuardError("loop_invalid_trace_id")
        self.activity_id = activity_id
        self.trace_id = trace_id
        self.policy_version = policy_version
        self.config = config or LoopGuardConfig()
        self._clock = clock or (lambda: datetime.now(timezone.utc))
        self._monotonic = monotonic or time.monotonic
        self._goal_check = goal_check
        self._on_event = on_event
        self._started_mono = float(self._monotonic())
        self._state = "active"
        self._stop_reason: str | None = None
        self._step_count = 0
        self._no_progress_steps = 0
        self._retry_counts: dict[str, int] = {}
        self._failure_signatures: dict[str, int] = {}
        self._strategy_switches = 0
        self._strategy = "default"
        self._subplans: list[str] = []
        self._elapsed_ms = 0
        self._last_progress_at_utc: str | None = None
        self._updated_at_utc = _iso(self._clock())
        self._last_success: bool | None = None
        self._last_novelty: bool | None = None
        self._last_target_progress: bool | None = None
        self._last_target_claim: bool | None = None
        self._last_progress_evidence: str | None = None
        self._last_action_key: str | None = None
        self._last_result_key: str | None = None
        self._last_state_key: str | None = None
        self._seen_pairs: set[tuple[str, str, str]] = set()
        self._events: list[dict[str, Any]] = []

    # -------------------------------------------------------------- helpers
    def _emit(self, event_type: str, detail: str, **extra: Any) -> None:
        ev = {
            "event_type": event_type,
            "occurred_at_utc": _iso(self._clock()),
            "detail": detail[:240],
        }
        ev.update(extra)
        self._events.append(ev)
        if self._on_event is not None:
            try:
                self._on_event(copy.deepcopy(ev))
            except Exception:
                pass

    @property
    def terminal(self) -> bool:
        return self._state in ("stopped", "completed")

    @property
    def stopped(self) -> bool:
        return self._state == "stopped"

    @property
    def stop_reason(self) -> str | None:
        return self._stop_reason

    def events(self) -> list[dict[str, Any]]:
        return copy.deepcopy(self._events)

    def _now_elapsed(self, elapsed_ms: int | float | None) -> int:
        """Ermittelt die verstrichene Zeit mit der internen monotonen Uhr.

        Die monotone Uhr ist die Autoritaet. Externe elapsed_ms-Werte koennen
        das gemessene Budget nur verkuerzen (hoehere Laufzeit melden), niemals
        verlaengern oder zuruecksetzen. Ein rueckwaerts laufender Clock-Wert
        oder ungueltige Eingaben erhoehen den High-Water-Mark nicht.
        """
        candidate = self._elapsed_ms
        try:
            measured = (float(self._monotonic()) - self._started_mono) * 1000.0
        except Exception:
            measured = 0.0
        if math.isfinite(measured) and measured > 0:
            # Aufrunden ist konservativ: die monotone Uhr darf das Budget nie verlaengern.
            candidate = max(candidate, int(math.ceil(measured)))
        if elapsed_ms is not None and not isinstance(elapsed_ms, bool):
            if isinstance(elapsed_ms, (int, float)) and math.isfinite(float(elapsed_ms)):
                candidate = max(candidate, int(max(0.0, float(elapsed_ms))))
        # Negative/ungueltige Werte und Clock-Rueckschritte senken den Wert nie.
        self._elapsed_ms = max(self._elapsed_ms, candidate)
        return self._elapsed_ms

    def _stop(self, reason: str) -> None:
        if reason not in STOP_REASONS:
            raise LoopGuardError("loop_stop_reason_invalid", reason)
        # Terminale Zustaende sind unveraenderlich; cancel/stop/complete sind idempotent.
        if self.terminal:
            return
        self._state = "stopped"
        self._stop_reason = reason
        self._updated_at_utc = _iso(self._clock())
        self._emit("loop.stopped", f"Loop guard stopped: {reason}.", stop_reason=reason)

    # ------------------------------------------------------------- controls
    def can_start_step(self, *, elapsed_ms: int | None = None, action_signature: str | None = None) -> bool:
        if self.terminal:
            return False
        self._now_elapsed(elapsed_ms)
        # Auch die exakte Budgetgrenze gilt als ausgeschoepft: keine weitere Ausfuehrung.
        if self._elapsed_ms >= self.config.max_time_ms:
            self._stop("time_budget")
            return False
        if self._step_count >= self.config.max_steps:
            self._stop("step_limit")
            return False
        if action_signature is not None:
            key = _sig_key(action_signature)
            if key in self._retry_counts and self._retry_counts[key] >= self.config.max_retries:
                self._stop("repeat_limit")
                return False
        return True

    def evaluate_step(
        self,
        *,
        action_signature: str,
        result_signature: str | None = None,
        state_fingerprint: str | None = None,
        success: bool = False,
        target_progress: bool = False,
        progress_evidence: str | None = None,
        error_signature: str | None = None,
        elapsed_ms: int | float | None = None,
    ) -> dict[str, Any]:
        if not isinstance(action_signature, str) or not action_signature:
            raise LoopGuardError("loop_action_signature_invalid")
        if self.terminal:
            return self.snapshot()
        self._now_elapsed(elapsed_ms)
        self._updated_at_utc = _iso(self._clock())

        if self._elapsed_ms >= self.config.max_time_ms:
            self._stop("time_budget")
            return self.snapshot()

        self._step_count += 1
        if self._step_count > self.config.max_steps:
            self._stop("step_limit")
            return self.snapshot()

        action_key = _sig_key(action_signature)
        prev_retry = self._retry_counts.get(action_key, -1)
        retry_count = 0 if prev_retry < 0 else prev_retry + 1
        # Maximal max_retries Wiederholungen zusaetzlich zum Erstversuch.
        if retry_count > self.config.max_retries:
            self._stop("repeat_limit")
            return self.snapshot()
        self._retry_counts[action_key] = retry_count

        if error_signature:
            err_key = _sig_key(error_signature)
            fcount = self._failure_signatures.get(err_key, 0) + 1
            if fcount > self.config.max_retries + 1:
                self._stop("repeat_limit")
                return self.snapshot()
            self._failure_signatures[err_key] = fcount

        result_key = _sig_key(result_signature) if result_signature is not None else ""
        state_key = _sig_key(state_fingerprint) if state_fingerprint is not None else ""
        unchanged_result = (
            self._last_action_key == action_key
            and self._last_result_key == result_key
            and bool(result_key)
        )
        unchanged_state = bool(state_key) and self._last_state_key == state_key
        pair = (action_key, result_key, state_key)
        novel = pair not in self._seen_pairs
        self._seen_pairs.add(pair)

        if unchanged_result or unchanged_state:
            self._emit(
                "loop.detected",
                "Identical action with unchanged result or state detected.",
                repeated=True,
            )

        self._last_action_key = action_key
        self._last_result_key = result_key
        self._last_state_key = state_key
        self._last_success = bool(success)
        self._last_novelty = bool(novel)
        self._last_target_claim = bool(target_progress)

        # Fortschritt ist nur durch eine deterministische Zielpruefung belegt.
        # Ein Planer-Boolean, Erfolg, Neuheit oder unveraenderte Ergebnisse
        # sind kein Nachweis. Fehlgeschlagene Schritte sind nie Fortschritt.
        observation = {
            "action_signature": action_signature,
            "result_signature": result_signature,
            "state_fingerprint": state_fingerprint,
            "success": bool(success),
            "error_signature": error_signature,
            "target_progress_claim": bool(target_progress),
            "progress_evidence": progress_evidence,
            "unchanged_result": unchanged_result,
            "unchanged_state": unchanged_state,
            "novel": bool(novel),
            "step_count": self._step_count,
        }
        verified_progress = False
        if (
            bool(success)
            and not unchanged_result
            and not unchanged_state
            and self._goal_check is not None
        ):
            try:
                verified_progress = bool(self._goal_check(copy.deepcopy(observation)))
            except Exception:
                verified_progress = False
        self._last_target_progress = bool(verified_progress)
        if isinstance(progress_evidence, str) and progress_evidence.strip():
            self._last_progress_evidence = progress_evidence.strip()[:240]
        else:
            self._last_progress_evidence = None

        if verified_progress:
            self._no_progress_steps = 0
            self._last_progress_at_utc = self._updated_at_utc
        else:
            self._no_progress_steps += 1
            if self._no_progress_steps >= self.config.max_no_progress:
                self._stop("no_progress")
                return self.snapshot()

        # Verbleibendes Budget auch nach dem Schritt pruefen; exakte Grenze = ausgeschoepft.
        self._now_elapsed(elapsed_ms)
        if self._elapsed_ms >= self.config.max_time_ms:
            self._stop("time_budget")
            return self.snapshot()

        if self._state == "active" and self._no_progress_steps >= max(1, self.config.max_no_progress - 1):
            self._state = "warning"
        elif self._state == "warning" and self._no_progress_steps == 0:
            self._state = "active"
        return self.snapshot()

    def switch_strategy(self, strategy_name: str) -> dict[str, Any]:
        if not isinstance(strategy_name, str) or not (1 <= len(strategy_name) <= 80):
            raise LoopGuardError("loop_strategy_invalid")
        if self.terminal:
            return self.snapshot()
        self._strategy_switches += 1
        if self._strategy_switches > self.config.max_strategy_switches:
            self._stop("strategy_limit")
            return self.snapshot()
        self._strategy = strategy_name
        self._state = "recovering"
        self._updated_at_utc = _iso(self._clock())
        self._emit("loop.strategy_changed", f"Strategy changed to {strategy_name}.", strategy=strategy_name)
        return self.snapshot()

    def enter_subplan(self, name: str) -> dict[str, Any]:
        if not isinstance(name, str) or not (1 <= len(name) <= 80):
            raise LoopGuardError("loop_subplan_invalid")
        if self.terminal:
            return self.snapshot()
        if len(self._subplans) >= self.config.max_subplan_depth:
            self._stop("strategy_limit")
            return self.snapshot()
        self._subplans.append(name)
        self._updated_at_utc = _iso(self._clock())
        self._emit("loop.strategy_changed", f"Subplan entered: {name}.", subplan=name)
        return self.snapshot()

    def exit_subplan(self) -> dict[str, Any]:
        if self.terminal:
            return self.snapshot()
        if not self._subplans:
            raise LoopGuardError("loop_subplan_empty")
        self._subplans.pop()
        self._updated_at_utc = _iso(self._clock())
        return self.snapshot()

    def stop(self, reason: str = "user_cancel") -> dict[str, Any]:
        self._stop(reason)
        return self.snapshot()

    def cancel(self) -> dict[str, Any]:
        return self.stop("user_cancel")

    def complete(self) -> dict[str, Any]:
        if self.terminal:
            return self.snapshot()
        self._state = "completed"
        self._updated_at_utc = _iso(self._clock())
        return self.snapshot()

    def snapshot(self) -> dict[str, Any]:
        doc: dict[str, Any] = {
            "schema": "vortek.loop-guard.v1",
            "document_type": "loop_guard_state",
            "activity_id": self.activity_id,
            "trace_id": self.trace_id,
            "state": self._state,
            "step_count": self._step_count,
            "max_steps": self.config.max_steps,
            "no_progress_steps": self._no_progress_steps,
            "max_no_progress": self.config.max_no_progress,
            "retry_counts": dict(self._retry_counts),
            "failure_signatures": dict(self._failure_signatures),
            "updated_at_utc": self._updated_at_utc,
            "policy_version": self.policy_version,
            "strategy_switches": self._strategy_switches,
            "strategy": self._strategy,
            "subplan_depth": len(self._subplans),
            "max_retries": self.config.max_retries,
            "max_time_ms": self.config.max_time_ms,
            "elapsed_ms": self._elapsed_ms,
            "remaining_steps": max(0, self.config.max_steps - self._step_count),
            "remaining_time_ms": max(0, self.config.max_time_ms - self._elapsed_ms),
            "last_success": self._last_success,
            "last_novelty": self._last_novelty,
            "last_target_progress": self._last_target_progress,
            "last_target_claim": self._last_target_claim,
            "last_progress_evidence": self._last_progress_evidence,
        }
        if self._stop_reason is not None:
            doc["stop_reason"] = self._stop_reason
        if self._last_progress_at_utc is not None:
            doc["last_progress_at_utc"] = self._last_progress_at_utc
        errs = validate_loop_guard_state(doc)
        if errs:
            raise LoopGuardError("loop_state_invalid", ";".join(errs[:4]))
        return copy.deepcopy(doc)


class GuardedActionRunner:
    """Fuehrt Action-Schritte unter einem gemeinsamen Loop Guard aus.

    Die Ausfuehrung selbst bleibt die bestehende Action Engine. Nach jedem
    Schritt wird das Ergebnis deterministisch bewertet. Ein gestoppter Guard
    verhindert jeden weiteren Schritt.
    """

    def __init__(self, engine: Any, guard: LoopGuard) -> None:
        self._engine = engine
        self._guard = guard
        self._start = None

    def run_step(
        self,
        principal: Any,
        request_doc: dict[str, Any],
        *,
        target_progress: bool = False,
        elapsed_ms: int | None = None,
        activity_id: str | None = None,
        on_handler_start: Any | None = None,
        cancel_event: Any | None = None,
    ) -> dict[str, Any]:
        from .contracts import canonical_sha256

        action_sig = "|".join(
            [
                str(request_doc.get("action_id")),
                str(request_doc.get("action_version")),
                canonical_sha256(request_doc.get("parameters") or {}),
            ]
        )
        if not self._guard.can_start_step(elapsed_ms=elapsed_ms, action_signature=action_sig):
            return {
                "action_result": None,
                "loop_guard": self._guard.snapshot(),
                "stopped": True,
                "skipped_reason": self._guard.stop_reason or "loop_guard_terminal",
            }
        # Verbleibendes Guard-Budget an Queue- und Handler-Deadline weitergeben.
        remaining_budget_ms = int(self._guard.snapshot()["remaining_time_ms"])
        if remaining_budget_ms <= 0:
            self._guard.stop("time_budget")
            return {
                "action_result": None,
                "loop_guard": self._guard.snapshot(),
                "stopped": True,
                "skipped_reason": "time_budget",
            }
        result = self._engine.execute(
            principal,
            request_doc,
            remaining_budget_ms=remaining_budget_ms,
            activity_id=activity_id,
            on_handler_start=on_handler_start,
            cancel_event=cancel_event,
        )
        result_sig = canonical_sha256(
            {
                "status": result.get("status"),
                "result": result.get("result"),
                "error": result.get("error"),
            }
        )
        state_fp = None
        progress_evidence = None
        if result.get("status") == "succeeded" and isinstance(result.get("result"), dict):
            state_fp = canonical_sha256(
                {
                    "operating_state": result["result"].get("operating_state"),
                    "state_version": result["result"].get("snapshot", {}).get("state_version"),
                }
            )
            # Evidenz stammt ausschliesslich aus dem vertrauenswuerdigen Runtime-Ergebnis.
            progress_evidence = (
                f"runtime:state_version={result['result'].get('snapshot', {}).get('state_version')};"
                f"state_fp={state_fp[:16]}"
            )
        err_sig = None
        if isinstance(result.get("error"), dict):
            err_sig = str(result["error"].get("code") or "error")
        snap = self._guard.evaluate_step(
            action_signature=action_sig,
            result_signature=result_sig,
            state_fingerprint=state_fp,
            success=result.get("status") == "succeeded",
            target_progress=target_progress,
            progress_evidence=progress_evidence,
            error_signature=err_sig,
            elapsed_ms=elapsed_ms,
        )
        return {
            "action_result": result,
            "loop_guard": snap,
            "stopped": snap["state"] == "stopped",
            "skipped_reason": snap.get("stop_reason"),
        }
