"""CA04: autorisierte Core-Telemetrie (read-only) fuer Vortek.

Der Adapter akzeptiert ausschliesslich einen signierten/als autorisiert
markierten Core-Snapshot. Fehlende, veraltete, ungueltige oder nicht
unterstuetzte Werte werden ausdruecklich gekennzeichnet. Es werden keine
Werte geschaetzt, erfunden oder durch das Modell veraendert.
"""

from __future__ import annotations

import copy
import math
from datetime import datetime
from typing import Any

from .contracts import parse_iso_utc

CORE_TELEMETRY_SNAPSHOT_SCHEMA = "core.telemetry.snapshot.v1"
CORE_TELEMETRY_PROJECTION_SCHEMA = "vortek.core-telemetry.v1"

CORE_TELEMETRY_MAX_AGE_MS = 12000
AUTHORIZED_SOURCES = frozenset({"j04sig2-signed", "core:j04_snapshot"})
TEST_SOURCE = "core-test-adapter"

# Allowlist der Core-Felder aus core/src/data.rs. cpu.temp ist bewusst nicht
# enthalten und bleibt bis zu einer Core-Vertragsaenderung "unsupported".
METRIC_ALLOWLIST: dict[str, dict[str, str]] = {
    "cpu.load": {"label": "CPU-Auslastung", "unit": "percent"},
    "gpu.load": {"label": "GPU-Auslastung", "unit": "percent"},
    "gpu.temp": {"label": "GPU-Temperatur", "unit": "celsius"},
    "gpu.memory": {"label": "GPU-Speicheraktivitaet", "unit": "percent"},
    "vram.used": {"label": "VRAM belegt", "unit": "bytes"},
    "vram.total": {"label": "VRAM gesamt", "unit": "bytes"},
    "ram.used": {"label": "RAM belegt", "unit": "bytes"},
    "ram.total": {"label": "RAM gesamt", "unit": "bytes"},
    "gpu.power": {"label": "GPU-Leistung", "unit": "watt"},
    "gpu.limit": {"label": "GPU-Leistungslimit", "unit": "watt"},
}

UNSUPPORTED_METRICS: dict[str, str] = {
    "cpu.temp": "sensor_not_in_core_contract",
}

GATEWAY_METRIC_MAP: dict[str, tuple[str, str, float]] = {
    "cpuLoadPct": ("cpu.load", "percent", 1.0),
    "gpuLoadPct": ("gpu.load", "percent", 1.0),
    "gpuTempC": ("gpu.temp", "celsius", 1.0),
    "gpuPowerW": ("gpu.power", "watt", 1.0),
    "vramUsedGb": ("vram.used", "bytes", 1073741824.0),
    "vramTotalGb": ("vram.total", "bytes", 1073741824.0),
    "ramUsedGb": ("ram.used", "bytes", 1073741824.0),
    "ramTotalGb": ("ram.total", "bytes", 1073741824.0),
}

GATEWAY_READING_KEY_MAP = {
    "cpu": "cpu.load",
    "gpu": "gpu.load",
    "gpuTemp": "gpu.temp",
    "gpuPower": "gpu.power",
    "vram": "vram.used",
    "vramTotal": "vram.total",
    "ram": "ram.used",
    "ramTotal": "ram.total",
}

_STATE_MAP = {
    "available": "available",
    "fresh": "available",
    "stale": "stale",
    "missing": "missing",
    "unavailable": "unavailable",
    "temporarilyunavailable": "unavailable",
    "initializing": "unavailable",
    "invalid": "invalid",
    "unsupported": "unsupported",
}


def _iso(now: datetime) -> str:
    return now.strftime("%Y-%m-%dT%H:%M:%S.%f")[:-3] + "Z"


def _finite_number(value: Any) -> bool:
    return (
        isinstance(value, (int, float))
        and not isinstance(value, bool)
        and math.isfinite(float(value))
    )


def _range_reason(unit: str, value: float) -> str | None:
    """Plausibilitaetspruefung ohne Clamping."""
    if unit == "percent":
        if value < 0.0 or value > 100.0:
            return "value_out_of_range"
    elif unit in ("bytes", "watt"):
        if value < 0.0:
            return "value_out_of_range"
    return None


def _reading(
    metric: str,
    *,
    value: float | int | None,
    unit: str,
    state: str,
    source: str,
    captured_at_utc: str | None,
    age_ms: int | None,
    reason: str | None,
) -> dict[str, Any]:
    return {
        "metric": metric,
        "label": METRIC_ALLOWLIST[metric]["label"],
        "value": value,
        "unit": unit,
        "state": state,
        "source": source,
        "captured_at_utc": captured_at_utc,
        "age_ms": age_ms,
        "reason": reason,
    }


def _unavailable_projection(
    reason: str,
    *,
    source: str = "none",
    captured_at_utc: str | None = None,
    age_ms: int | None = None,
) -> dict[str, Any]:
    readings = [
        _reading(
            metric,
            value=None,
            unit=spec["unit"],
            state="unavailable",
            source=source,
            captured_at_utc=captured_at_utc,
            age_ms=age_ms,
            reason=reason,
        )
        for metric, spec in METRIC_ALLOWLIST.items()
    ]
    unsupported = [
        {
            "metric": metric,
            "label": "CPU-Temperatur",
            "state": "unsupported",
            "source": "core/src/data.rs",
            "reason": why,
        }
        for metric, why in UNSUPPORTED_METRICS.items()
    ]
    return {
        "schema": CORE_TELEMETRY_PROJECTION_SCHEMA,
        "available": False,
        "source": source,
        "captured_at_utc": captured_at_utc,
        "age_ms": age_ms,
        "stale": False,
        "reason": reason,
        "readings": readings,
        "unsupported": unsupported,
    }


def _parse_gateway_ms(value: Any) -> str | None:
    if isinstance(value, bool) or not isinstance(value, int) or value <= 0:
        return None
    from datetime import timezone

    dt = datetime.fromtimestamp(value / 1000.0, tz=timezone.utc)
    return _iso(dt)


def core_snapshot_from_gateway_telemetry(
    gw_telemetry: Any, *, now: datetime
) -> dict[str, Any] | None:
    """Uebersetzt einen signierten Gateway/J04-Snapshot in den Core-Vertrag.

    Nur `trust == "j04sig2-signed"` und `live == True` werden akzeptiert.
    Alles andere liefert None (fail-closed, keine Ersatzwerte).
    """
    if not isinstance(gw_telemetry, dict):
        return None
    if gw_telemetry.get("trust") != "j04sig2-signed" or gw_telemetry.get("live") is not True:
        return None
    observed_ms = gw_telemetry.get("observedAt")
    captured = _parse_gateway_ms(observed_ms)
    if captured is None:
        return None
    # Gateway-Zeitsemantik: observedAt ist der Snapshot-Zeitpunkt. Ein in der
    # Zukunft liegender Zeitstempel wird fail-closed verworfen (nie auf 0 geklemmt).
    from datetime import timezone as _tz
    captured_dt = datetime.fromtimestamp(observed_ms / 1000.0, tz=_tz.utc)
    now_utc = now if now.tzinfo is not None else now.replace(tzinfo=_tz.utc)
    if captured_dt > now_utc.astimezone(_tz.utc):
        return None
    values = gw_telemetry.get("values")
    if not isinstance(values, dict):
        values = {}
    raw_readings = gw_telemetry.get("readings")
    if not isinstance(raw_readings, dict):
        raw_readings = {}
    readings: list[dict[str, Any]] = []
    for gw_key, (metric, unit, factor) in GATEWAY_METRIC_MAP.items():
        raw_key = next((k for k, m in GATEWAY_READING_KEY_MAP.items() if m == metric), None)
        raw_entry = raw_readings.get(raw_key) if raw_key else None
        raw_state = "missing"
        raw_age = None
        if isinstance(raw_entry, dict):
            raw_state = str(raw_entry.get("state") or "invalid").lower()
            age_candidate = raw_entry.get("ageMs")
            if isinstance(age_candidate, int) and not isinstance(age_candidate, bool) and age_candidate >= 0:
                raw_age = age_candidate
        if metric == "vram.used" and "vramUsedGb" in values:
            metric_value = values.get("vramUsedGb")
        else:
            metric_value = values.get(gw_key)
        if raw_state == "fresh" and _finite_number(metric_value):
            value = float(metric_value) * factor
            state = "Available"
        elif raw_state in ("stale", "missing", "invalid"):
            value = None
            state = raw_state.capitalize()
        else:
            value = None
            state = "Missing"
        readings.append(
            {
                "id": metric,
                "value": value,
                "unit": unit,
                "state": state,
                "age_ms": raw_age,
                "source": "ferrum-core/j04sig2",
                "captured_at_utc": captured,
            }
        )
    stale_after = gw_telemetry.get("staleAfterMs")
    if not isinstance(stale_after, int) or isinstance(stale_after, bool) or stale_after <= 0:
        stale_after = 5000
    return {
        "schema": CORE_TELEMETRY_SNAPSHOT_SCHEMA,
        "source": "j04sig2-signed",
        "authorized": True,
        "live": True,
        "captured_at_utc": captured,
        "stale_after_ms": stale_after,
        "readings": readings,
    }


class CoreTelemetryAdapter:
    """Validiert und projiziert Core-Telemetrie read-only und fail-closed."""

    def __init__(
        self,
        *,
        now: datetime,
        max_age_ms: int = CORE_TELEMETRY_MAX_AGE_MS,
        allow_test_source: bool = False,
    ) -> None:
        if not isinstance(max_age_ms, int) or isinstance(max_age_ms, bool) or max_age_ms < 1:
            raise ValueError("core_telemetry_max_age_invalid")
        self._now = now
        self._max_age_ms = max_age_ms
        self._allow_test_source = bool(allow_test_source)

    def _source_allowed(self, source: Any) -> bool:
        if not isinstance(source, str):
            return False
        if source in AUTHORIZED_SOURCES:
            return True
        return self._allow_test_source and source == TEST_SOURCE

    def project(self, snapshot: Any) -> dict[str, Any]:
        if snapshot is None:
            return _unavailable_projection("core_telemetry_unavailable")
        if not isinstance(snapshot, dict):
            return _unavailable_projection("core_telemetry_invalid")
        if snapshot.get("schema") != CORE_TELEMETRY_SNAPSHOT_SCHEMA:
            return _unavailable_projection("core_telemetry_invalid")
        source = snapshot.get("source")
        if not self._source_allowed(source):
            return _unavailable_projection("core_telemetry_unauthorized")
        if snapshot.get("authorized") is not True:
            return _unavailable_projection("core_telemetry_unauthorized", source=str(source))
        if snapshot.get("live") is not True:
            return _unavailable_projection("core_telemetry_unavailable", source=str(source))
        try:
            captured = parse_iso_utc(snapshot.get("captured_at_utc"))
        except ValueError:
            return _unavailable_projection("core_telemetry_invalid", source=str(source))
        captured_iso = snapshot["captured_at_utc"]
        delta_seconds = (self._now - captured).total_seconds()
        if delta_seconds < 0:
            # Zukunfts-Zeitstempel ist ungueltig; nicht auf 0 ms klemmen.
            return _unavailable_projection(
                "core_telemetry_timestamp_future",
                source=str(source),
                captured_at_utc=captured_iso,
                age_ms=None,
            )
        age_ms = int(delta_seconds * 1000)
        stale_after = snapshot.get("stale_after_ms")
        limit = self._max_age_ms
        if isinstance(stale_after, int) and not isinstance(stale_after, bool) and stale_after > 0:
            limit = min(limit, stale_after)
        global_stale = age_ms > limit

        raw_readings = snapshot.get("readings")
        if not isinstance(raw_readings, list):
            return _unavailable_projection(
                "core_telemetry_invalid", source=str(source), captured_at_utc=captured_iso, age_ms=age_ms
            )
        by_metric: dict[str, dict[str, Any]] = {}
        for item in raw_readings:
            if not isinstance(item, dict):
                continue
            metric = item.get("id")
            if metric not in METRIC_ALLOWLIST or metric in by_metric:
                continue
            by_metric[metric] = item

        readings: list[dict[str, Any]] = []
        for metric, spec in METRIC_ALLOWLIST.items():
            item = by_metric.get(metric)
            if item is None:
                readings.append(
                    _reading(
                        metric,
                        value=None,
                        unit=spec["unit"],
                        state="missing",
                        source=str(source),
                        captured_at_utc=captured_iso,
                        age_ms=age_ms,
                        reason="sensor_missing",
                    )
                )
                continue
            raw_state = str(item.get("state") or "invalid").strip().lower()
            state = _STATE_MAP.get(raw_state, "invalid")
            value = item.get("value")
            unit = item.get("unit")
            reason: str | None = None
            if unit != spec["unit"]:
                state = "invalid"
                reason = "unit_mismatch"
            elif state == "available":
                if not _finite_number(value):
                    state = "invalid"
                    reason = "value_invalid"
                else:
                    range_reason = _range_reason(spec["unit"], float(value))
                    if range_reason is not None:
                        state = "invalid"
                        reason = range_reason

            # Effektives Sensoralter: Gateway-Semantik = Snapshot-Alter plus
            # im Snapshot mitgeliefertes reading-ageMs (das Alter wird lokal
            # fortgeschrieben). Einzelne alte Messwerte werden auch bei frischem
            # Snapshot verworfen; niemals Clamping auf 0.
            item_age_raw = item.get("age_ms")
            item_age: int | None
            if item_age_raw is None:
                item_age = 0
            elif isinstance(item_age_raw, int) and not isinstance(item_age_raw, bool) and item_age_raw >= 0:
                item_age = item_age_raw
            else:
                item_age = None
            age_invalid_reason: str | None = None
            if item_age is None:
                age_invalid_reason = "age_invalid"
            item_captured_dt: datetime | None = None
            item_captured_raw = item.get("captured_at_utc")
            if item_captured_raw is not None:
                try:
                    item_captured_dt = parse_iso_utc(item_captured_raw)
                except (ValueError, TypeError):
                    age_invalid_reason = age_invalid_reason or "captured_at_invalid"
                    item_captured_dt = None
                else:
                    if item_captured_dt > self._now:
                        age_invalid_reason = age_invalid_reason or "captured_at_future"

            reading_age: int | None
            if item_age is not None:
                reading_age = age_ms + item_age
                if item_captured_dt is not None and item_captured_dt <= self._now:
                    captured_age = int((self._now - item_captured_dt).total_seconds() * 1000)
                    reading_age = max(reading_age, captured_age)
            else:
                reading_age = None

            if age_invalid_reason is not None and state in ("available", "stale"):
                state = "invalid"
                reason = age_invalid_reason
            elif state == "available" and reading_age is not None and reading_age > limit:
                state = "stale"
                reason = "telemetry_stale"
            elif global_stale and state in ("available", "missing"):
                state = "stale"
                reason = "telemetry_stale"
            elif state == "missing":
                reason = "sensor_missing"
            elif state == "stale":
                reason = "telemetry_stale"
            elif state == "unavailable":
                reason = "sensor_unavailable"
            elif state == "invalid":
                reason = reason or "value_invalid"
            elif state == "unsupported":
                reason = "sensor_unsupported"

            reading_source = item.get("source")
            if not isinstance(reading_source, str) or not (1 <= len(reading_source) <= 80):
                reading_source = str(source)
            readings.append(
                _reading(
                    metric,
                    # Ungueltige, veraltete oder fehlende Werte tragen nie einen
                    # Messwert (kein Clamping, keine Ersatzzahl).
                    value=value if state == "available" and _finite_number(value) else None,
                    unit=spec["unit"],
                    state=state,
                    source=reading_source,
                    captured_at_utc=captured_iso,
                    age_ms=reading_age,
                    reason=reason,
                )
            )

        # Speicherkonsistenz: used <= total und total > 0, sonst beide ungueltig.
        by_output = {r["metric"]: r for r in readings}
        for used_metric, total_metric in (("ram.used", "ram.total"), ("vram.used", "vram.total")):
            used_reading = by_output.get(used_metric)
            total_reading = by_output.get(total_metric)
            if (
                isinstance(used_reading, dict)
                and isinstance(total_reading, dict)
                and used_reading.get("state") == "available"
                and total_reading.get("state") == "available"
            ):
                used_value = float(used_reading["value"])
                total_value = float(total_reading["value"])
                if total_value <= 0.0 or used_value > total_value:
                    for target in (used_reading, total_reading):
                        target["state"] = "invalid"
                        target["value"] = None
                        target["reason"] = "memory_inconsistent"

        unsupported = [
            {
                "metric": "cpu.temp",
                "label": "CPU-Temperatur",
                "state": "unsupported",
                "source": "core/src/data.rs",
                "reason": UNSUPPORTED_METRICS["cpu.temp"],
            }
        ]
        return {
            "schema": CORE_TELEMETRY_PROJECTION_SCHEMA,
            "available": True,
            "source": str(source),
            "captured_at_utc": captured_iso,
            "age_ms": age_ms,
            "stale": bool(global_stale),
            "reason": "telemetry_stale" if global_stale else None,
            "readings": readings,
            "unsupported": unsupported,
        }


def reading_map(telemetry: dict[str, Any] | None) -> dict[str, dict[str, Any]]:
    if not isinstance(telemetry, dict):
        return {}
    out: dict[str, dict[str, Any]] = {}
    for item in telemetry.get("readings") or []:
        if isinstance(item, dict) and isinstance(item.get("metric"), str):
            out[item["metric"]] = copy.deepcopy(item)
    return out
