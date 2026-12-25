"""Internal read-only Activity Inspector view (CA02 Phase 4).

Bereitet eine lesende Ansicht ueber Audit- und UI-Activity-Daten vor. Kein
HTTP-Endpunkt, keine Schreibmethoden, keine Secrets, keine Rohtranskripte.
"""

from __future__ import annotations

import copy
from datetime import datetime, timezone
from typing import Any

SCHEMA_INSPECTOR_V1 = "vortek.inspector.v1"


class ActivityInspector:
    def __init__(self, audit_log: Any, activity_sink: Any | None = None, *, max_items: int = 200, clock=None) -> None:
        if not isinstance(max_items, int) or not (1 <= max_items <= 1000):
            raise ValueError("inspector_max_items_invalid")
        self._audit_log = audit_log
        self._activity_sink = activity_sink
        self._max_items = max_items
        self._clock = clock or (lambda: datetime.now(timezone.utc))

    def snapshot(self, *, limit: int = 100, activity_id: str | None = None) -> dict[str, Any]:
        """Lesende Momentaufnahme. Gibt ausschliesslich Kopien zurueck."""
        if not isinstance(limit, int) or isinstance(limit, bool) or limit < 1:
            raise ValueError("inspector_limit_invalid")
        take = min(limit, self._max_items)
        audit_records = self._audit_log.records()
        if activity_id is not None:
            audit_records = [r for r in audit_records if r.get("activity_id") == activity_id]
        audit_total = len(audit_records)
        audit_view = copy.deepcopy(audit_records[-take:])

        ui_events: list[dict[str, Any]] = []
        dropped = 0
        if self._activity_sink is not None:
            ui_events = self._activity_sink.events()
            dropped = self._activity_sink.dropped_count()
            if activity_id is not None:
                ui_events = [e for e in ui_events if e.get("activity_id") == activity_id]
        ui_total = len(ui_events)
        ui_view = copy.deepcopy(ui_events[-take:])

        audit_integrity = self._audit_log.verify_chain(require_genesis=False)
        return {
            "schema": SCHEMA_INSPECTOR_V1,
            "read_only": True,
            "generated_at_utc": self._clock().strftime("%Y-%m-%dT%H:%M:%S.%f")[:-3] + "Z",
            "limit": take,
            "counts": {
                "audit_total": audit_total,
                "audit_shown": len(audit_view),
                "ui_total": ui_total,
                "ui_shown": len(ui_view),
                "ui_dropped": dropped,
            },
            "audit_integrity": audit_integrity,
            "audit_records": audit_view,
            "activity_events": ui_view,
        }

    def render_text(self, *, limit: int = 20, activity_id: str | None = None) -> str:
        snap = self.snapshot(limit=limit, activity_id=activity_id)
        integrity = snap.get("audit_integrity") or {}
        lines = [
            "Vortek Activity Inspector (read-only)",
            f"audit={snap['counts']['audit_total']} ui={snap['counts']['ui_total']} dropped={snap['counts']['ui_dropped']} chain_valid={integrity.get('valid')}",
        ]
        for rec in snap["audit_records"]:
            principal = rec.get("principal") or {}
            lines.append(
                f"{rec.get('occurred_at_utc')} {rec.get('event_type')} "
                f"activity={rec.get('activity_id')} status={rec.get('status')} "
                f"role={principal.get('role')} principal={principal.get('principal_id')}"
            )
            if rec.get("error_code"):
                lines.append(f"  error={rec['error_code']} duration_ms={rec.get('duration_ms')}")
        return "\n".join(lines)[:4000]
