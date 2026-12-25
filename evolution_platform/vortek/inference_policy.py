"""CA06 Schritt 1: aufgabenabhaengige Inferenz-Policy (RD09-A).

Reine Daten- und Validierungsschicht. Kein Supervisor, kein eigener Gate, keine
Prozesssteuerung: der bestehende `InferenceGate` (runtime.py) bleibt der einzige
Zugang zur lokalen Inferenz. Die Policy beschreibt pro Anfrage, welche
Thinking-/Token-/Zeitgrenzen gelten, und macht sie im Ergebnis sichtbar.

Herkunft der Werte (siehe Research/RD09-A, CA05-HF02_CA06_REQUIREMENTS):
  - cold_start_ms 25000: CA05-Vorgabe (maximal 25 s), gemessen 2,5-17,5 s.
  - action_proposal inference_ms 6000: unveraenderter CA05-Wert. 3000 ms ist nur
    ein Kandidat (RD09-A: max. 500 ms, N=1) und wird NICHT als Default gesetzt.
  - conversation inference_ms 25000: unveraenderter Wert des Gespraechspfads
    (`ask_jarvis(timeout_s=25.0)`); nicht neu gemessen.
  - progress_*: nur dokumentiert; ohne Streaming-Transport nicht erzwingbar
    (`progress_enforced=False`).
"""

from __future__ import annotations

from dataclasses import dataclass, field
from typing import Any

TASK_ACTION_PROPOSAL = "action_proposal"
TASK_INTENT_JSON = "intent_json"
TASK_CONVERSATION = "conversation"
TASKS = (TASK_ACTION_PROPOSAL, TASK_INTENT_JSON, TASK_CONVERSATION)

ERROR_COLD_START_TIMEOUT = "cold_start_timeout"
ERROR_INFERENCE_TIMEOUT = "inference_timeout"
ERROR_PROGRESS_TIMEOUT = "progress_timeout"
ERROR_TIME_LIMIT_DEADLINE = "time_limit_deadline"
TIMEOUT_CLASSES = (
    ERROR_COLD_START_TIMEOUT,
    ERROR_INFERENCE_TIMEOUT,
    ERROR_PROGRESS_TIMEOUT,
    ERROR_TIME_LIMIT_DEADLINE,
)

PHASE_COLD = "cold"
PHASE_WARM = "warm"
PHASE_UNKNOWN = "unknown"


def _int_in(value: Any, lo: int, hi: int, code: str) -> int:
    if isinstance(value, bool) or not isinstance(value, int) or not (lo <= value <= hi):
        raise ValueError(code)
    return value


@dataclass(frozen=True)
class InferencePolicy:
    task: str
    think: bool
    num_predict: int
    num_ctx: int | None
    cold_start_ms: int
    inference_ms: int
    progress_ms: int = 8000
    progress_thinking_ms: int = 20000
    progress_enforced: bool = False
    origin: dict[str, str] = field(default_factory=dict)

    def __post_init__(self) -> None:
        if self.task not in TASKS:
            raise ValueError("inference_policy_task_invalid")
        if not isinstance(self.think, bool):
            raise ValueError("inference_policy_think_invalid")
        _int_in(self.num_predict, 1, 4096, "inference_policy_num_predict_invalid")
        if self.num_ctx is not None:
            _int_in(self.num_ctx, 256, 32768, "inference_policy_num_ctx_invalid")
        _int_in(self.cold_start_ms, 1000, 120000, "inference_policy_cold_start_invalid")
        _int_in(self.inference_ms, 50, 120000, "inference_policy_inference_invalid")
        _int_in(self.progress_ms, 500, 60000, "inference_policy_progress_invalid")
        _int_in(self.progress_thinking_ms, 500, 60000, "inference_policy_progress_thinking_invalid")

    def timeout_for_phase(self, phase: str) -> tuple[int, str]:
        """Liefert (Limit in ms, Fehlerklasse bei Ueberschreitung)."""
        if phase == PHASE_COLD:
            return self.cold_start_ms, ERROR_COLD_START_TIMEOUT
        return self.inference_ms, ERROR_INFERENCE_TIMEOUT

    def as_dict(self) -> dict[str, Any]:
        return {
            "task": self.task,
            "think": self.think,
            "num_predict": self.num_predict,
            "num_ctx": self.num_ctx,
            "cold_start_ms": self.cold_start_ms,
            "inference_ms": self.inference_ms,
            "progress_ms": self.progress_ms,
            "progress_thinking_ms": self.progress_thinking_ms,
            "progress_enforced": self.progress_enforced,
            "origin": dict(self.origin),
        }


_ACTION_ORIGIN = {
    "cold_start_ms": "CA05-Vorgabe (max. 25 s)",
    "inference_ms": "CA05-Wert 6000 ms; 3000 ms nur Kandidat (RD09-A, N=1)",
    "think": "RD09-A: think=false fuer strukturierte Proposals",
    "num_predict": "CA05-HF02",
}


def action_proposal_policy(*, inference_ms: int = 6000, num_ctx: int | None = 4096, think: bool = False) -> InferencePolicy:
    return InferencePolicy(
        task=TASK_ACTION_PROPOSAL,
        think=think,
        num_predict=128,
        num_ctx=num_ctx,
        cold_start_ms=25000,
        inference_ms=inference_ms,
        origin=dict(_ACTION_ORIGIN),
    )


def intent_json_policy(*, inference_ms: int = 6000, num_ctx: int | None = 4096) -> InferencePolicy:
    return InferencePolicy(
        task=TASK_INTENT_JSON,
        think=False,
        num_predict=128,
        num_ctx=num_ctx,
        cold_start_ms=25000,
        inference_ms=inference_ms,
        origin=dict(_ACTION_ORIGIN),
    )


def conversation_policy(*, inference_ms: int = 25000) -> InferencePolicy:
    """Freie Konversation: Thinking/Token-Limits liegen beim Gateway und sind
    hier nur dokumentiert (nicht erzwungen); erzwungen wird das Zeitlimit."""
    return InferencePolicy(
        task=TASK_CONVERSATION,
        think=False,
        num_predict=512,
        num_ctx=None,
        cold_start_ms=25000,
        inference_ms=inference_ms,
        origin={
            "inference_ms": "unveraenderter Gespraechspfad-Wert (ask_jarvis 25 s), nicht neu gemessen",
            "think": "Gateway-gesteuert, hier nur dokumentiert",
            "num_predict": "Gateway-gesteuert, hier nur dokumentiert",
        },
    )


def policy_for_task(task: str) -> InferencePolicy:
    if task == TASK_ACTION_PROPOSAL:
        return action_proposal_policy()
    if task == TASK_INTENT_JSON:
        return intent_json_policy()
    if task == TASK_CONVERSATION:
        return conversation_policy()
    raise ValueError("inference_policy_task_invalid")
