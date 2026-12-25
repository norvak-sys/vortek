"""Deterministic Test Planner Contract (CA03 Phase 3).

Der Planer ist absichtlich kein LLM-/Modell-Planer. Er fuehrt eine feste,
deterministische Liste von Testschritten aus und nutzt dafuer verpflichtend
den `GuardedActionRunner` (und damit die bestehende Action Engine und den
globalen Loop Guard).

Invarianten:
- Ausschliesslich `system.read_status` (Version 0.1.0) ist ausfuehrbar.
- Globale Grenzen sind fest: 12 Schritte, 3 Schritte ohne verifizierten
  Fortschritt, 2 Wiederholungen zusaetzlich zum Erstversuch.
- Modell-/Planbehauptungen (`target_progress`, `progress_evidence`, Rollen,
  `goal_met` usw.) werden ignoriert. Zielpruefung (`goal_check`), Fingerprints
  und Fortschrittsnachweise kommen aus der vertrauenswuerdigen Runtime.
- Keine Ausfuehrung bei ausgeschoepftem Zeitbudget, auch nicht an der exakten
  Grenze.
- Verbleibendes Budget wird an die Engine (Queue- und Handler-Deadline)
  uebergeben.
- Strategiewechsel und Unterplaene setzen keine Budgets zurueck.
"""

from __future__ import annotations

import copy
from typing import Any, Callable

from .loop_guard import GuardedActionRunner, LoopGuard, LoopGuardConfig

PLANNER_ALLOWED_ACTIONS = frozenset({"system.read_status"})
PLANNER_ALLOWED_VERSION = "0.1.0"
PLANNER_GLOBAL_LIMITS = {
    "max_steps": 12,
    "max_no_progress": 3,
    "max_retries": 2,
}


class PlannerContractError(Exception):
    def __init__(self, code: str, detail: str = "") -> None:
        super().__init__(f"{code}:{detail}" if detail else code)
        self.code = code
        self.detail = detail


class DeterministicTestPlanner:
    """Fester Testplaner mit verpflichtendem GuardedActionRunner."""

    def __init__(
        self,
        engine: Any,
        *,
        goal_check: Callable[[dict[str, Any]], bool],
        clock=None,
        monotonic=None,
        max_time_ms: int = 30000,
        activity_id: str = "act_0000000000000000",
        trace_id: str = "tr_0000000000000000",
    ) -> None:
        if not callable(goal_check):
            raise PlannerContractError("planner_goal_check_required")
        try:
            config = LoopGuardConfig(max_time_ms=max_time_ms)
        except Exception as exc:
            raise PlannerContractError("planner_config_invalid", str(exc)) from exc
        self._guard = LoopGuard(
            activity_id=activity_id,
            trace_id=trace_id,
            config=config,
            clock=clock,
            monotonic=monotonic,
            goal_check=goal_check,
        )
        self._runner = GuardedActionRunner(engine, self._guard)

    @property
    def guard(self) -> LoopGuard:
        return self._guard

    @property
    def runner(self) -> GuardedActionRunner:
        return self._runner

    def switch_strategy(self, strategy_name: str) -> dict[str, Any]:
        return self._guard.switch_strategy(strategy_name)

    def enter_subplan(self, name: str) -> dict[str, Any]:
        return self._guard.enter_subplan(name)

    def exit_subplan(self) -> dict[str, Any]:
        return self._guard.exit_subplan()

    def _validate_plan(self, steps: Any) -> list[dict[str, Any]]:
        if not isinstance(steps, list):
            raise PlannerContractError("planner_plan_invalid", "steps_not_list")
        validated: list[dict[str, Any]] = []
        for idx, step in enumerate(steps):
            if not isinstance(step, dict):
                raise PlannerContractError("planner_step_invalid", str(idx))
            req = step.get("request")
            if not isinstance(req, dict):
                raise PlannerContractError("planner_request_invalid", str(idx))
            action_id = req.get("action_id")
            action_version = req.get("action_version")
            if action_id not in PLANNER_ALLOWED_ACTIONS:
                raise PlannerContractError("action_not_allowed_by_planner", f"{idx}:{action_id}")
            if action_version != PLANNER_ALLOWED_VERSION:
                raise PlannerContractError("action_version_not_allowed_by_planner", f"{idx}:{action_version}")
            validated.append(req)
        return validated

    def run_plan(self, principal: Any, steps: list[dict[str, Any]]) -> dict[str, Any]:
        """Validiert den gesamten Plan vorab und fuehrt ihn ueber den Runner aus.

        Zusatzfelder in einem Schritt (z. B. `target_progress`, `progress_evidence`,
        `role`, `goal_met`) werden bewusst nicht ausgewertet.
        """
        requests = self._validate_plan(steps)
        results: list[dict[str, Any]] = []
        for idx, req in enumerate(requests):
            out = self._runner.run_step(
                principal,
                copy.deepcopy(req),
                target_progress=False,
                elapsed_ms=None,
            )
            results.append(
                {
                    "index": idx,
                    "action_result": out.get("action_result"),
                    "loop_guard": out.get("loop_guard"),
                    "stopped": bool(out.get("stopped")),
                    "skipped_reason": out.get("skipped_reason"),
                }
            )
            if out.get("stopped"):
                break
        snap = self._guard.snapshot()
        executed = sum(1 for r in results if r.get("action_result") is not None)
        return {
            "schema": "vortek.planner-run.v1",
            "executed_steps": executed,
            "planned_steps": len(requests),
            "stopped": snap["state"] == "stopped",
            "stop_reason": snap.get("stop_reason"),
            "loop_guard": snap,
            "steps": results,
        }
