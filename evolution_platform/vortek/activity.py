"""Activity Foundation (CA01-E).

Erzeugt korrelierte, schema-validierte Activity-Ereignisse mit Request-, Trace-
und Action-Referenz. Haelt sie nur in einem begrenzten In-Memory-Ringpuffer.
Das ist ein UI-/Beobachtungsstrom und KEIN dauerhaftes Auditarchiv.
"""

from __future__ import annotations

import copy
import secrets
import threading
from collections import deque
from datetime import datetime, timezone
from typing import Any

from . import SCHEMA_ACTIVITY_V1
from .contracts import validate_activity_event

MAX_SUMMARY_LEN = 240


class ActivitySink:
    def __init__(self, max_events: int = 200, clock=None) -> None:
        self._clock = clock or (lambda: datetime.now(timezone.utc))
        self._lock = threading.Lock()
        self._events: deque[dict[str, Any]] = deque(maxlen=max_events)
        self._dropped = 0

    def _now_iso(self) -> str:
        return self._clock().strftime("%Y-%m-%dT%H:%M:%S.%f")[:-3] + "Z"

    def emit(
        self,
        *,
        activity_id: str,
        request_id: str,
        event_type: str,
        trace: dict[str, Any],
        actor: dict[str, Any],
        action: dict[str, Any],
        summary: str,
        visibility: str = "user",
        result_summary: str | None = None,
        error_code: str | None = None,
        duration_ms: int | None = None,
        progress: dict[str, Any] | None = None,
    ) -> dict[str, Any]:
        doc: dict[str, Any] = {
            "schema": SCHEMA_ACTIVITY_V1,
            "event_id": "evt_" + secrets.token_hex(8),
            "occurred_at_utc": self._now_iso(),
            "activity_id": activity_id,
            "request_id": request_id,
            "event_type": event_type,
            "actor": dict(actor),
            "trace": {k: trace[k] for k in ("trace_id", "span_id", "correlation_id")},
            "visibility": visibility,
            "summary": summary[:MAX_SUMMARY_LEN],
            "action": dict(action),
            "redaction_applied": True,
        }
        if result_summary is not None:
            doc["result_summary"] = result_summary[:MAX_SUMMARY_LEN]
        if error_code is not None:
            doc["error_code"] = error_code
        if duration_ms is not None:
            doc["duration_ms"] = max(0, int(duration_ms))
        if progress is not None:
            doc["progress"] = dict(progress)
        errs = validate_activity_event(doc)
        if errs:
            raise ValueError("invalid_activity_event:" + ";".join(errs))
        with self._lock:
            if len(self._events) == self._events.maxlen:
                self._dropped += 1
            self._events.append(doc)
        return copy.deepcopy(doc)

    def events(self) -> list[dict[str, Any]]:
        with self._lock:
            return copy.deepcopy(list(self._events))

    def dropped_count(self) -> int:
        with self._lock:
            return self._dropped
