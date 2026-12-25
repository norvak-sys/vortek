"""Eingebaute, explizit registrierte Handler (CA01/CA02).

Genau eine ausfuehrbare Action: system.read_status. Der Handler liest nur den
allowlist-basierten OperatingState-Snapshot. Keine Telemetrie-Refreshes, keine
Prozess-, GPU-, Memory-, LLM-, STT- oder TTS-Aufrufe.

CA02: Snapshot-Zeitpunkt (captured_at_utc) und tatsaechlicher Quellzeitpunkt
(source_updated_at_utc) werden getrennt ausgewiesen.
"""

from __future__ import annotations

from datetime import datetime, timezone
from typing import Any, Callable

from .adapters import AdapterError, extract_allowlisted_operating_state
from .contracts import descriptor_sha256, parse_iso_utc
from .core_telemetry import CoreTelemetryAdapter


class ActionError(Exception):
    def __init__(self, code: str, message: str, *, retryable: bool = False) -> None:
        super().__init__(f"{code}: {message}")
        self.code = code
        self.message = message[:240]
        self.retryable = retryable


def _make_read_status_handler(
    descriptor: dict[str, Any], *, allow_test_telemetry_source: bool = False
) -> tuple[str, str, str, Callable[..., dict[str, Any]]]:
    action_id = "system.read_status"
    version = str(descriptor["version"])
    dsha = descriptor_sha256(descriptor)

    def invoke(snapshot_provider: Callable[[], Any], now: datetime, max_age_ms: int) -> dict[str, Any]:
        try:
            snapshot = snapshot_provider()
        except Exception as exc:  # Quelle darf keine Details preisgeben
            raise ActionError("state_unavailable", "Operating state source is not available.") from exc
        if not isinstance(snapshot, dict) or snapshot.get("present") is not True:
            raise ActionError("state_unavailable", "Operating state is not present.")
        try:
            captured = parse_iso_utc(snapshot.get("captured_at_utc"))
        except ValueError as exc:
            raise ActionError("state_invalid", "Operating state timestamp is invalid.") from exc
        state_version = snapshot.get("state_version")
        if not isinstance(state_version, int) or isinstance(state_version, bool) or state_version < 1:
            raise ActionError("state_invalid", "Operating state version is invalid.")
        try:
            operating_state = extract_allowlisted_operating_state(snapshot.get("operating_state"))
        except AdapterError as exc:
            code = "state_unavailable" if exc.code == "state_unavailable" else "state_invalid"
            raise ActionError(code, "Operating state is incomplete or has unknown values.") from exc
        age_ms = max(0, int((now - captured).total_seconds() * 1000))
        if age_ms > max_age_ms:
            raise ActionError("state_stale", "Operating state snapshot is older than allowed.")

        source_updated_raw = snapshot.get("source_updated_at_utc")
        source_updated_at_utc: str | None = None
        source_age_ms: int | None = None
        source_available = False
        if source_updated_raw is not None:
            if not isinstance(source_updated_raw, str):
                raise ActionError("state_invalid", "Operating state source timestamp is invalid.")
            try:
                source_dt = parse_iso_utc(source_updated_raw)
            except ValueError as exc:
                raise ActionError("state_invalid", "Operating state source timestamp is invalid.") from exc
            source_updated_at_utc = source_updated_raw
            source_age_ms = max(0, int((now - source_dt).total_seconds() * 1000))
            source_available = True

        result = {
            "checked_at_utc": now.astimezone(timezone.utc).strftime("%Y-%m-%dT%H:%M:%S.%f")[:-3] + "Z",
            "data_source": {
                "component": "platform-runtime",
                "state_key": "operating_state",
                "schema": "evolution.platform.v1",
                "trust": "host_verified",
            },
            "snapshot": {
                "captured_at_utc": snapshot["captured_at_utc"],
                "source_updated_at_utc": source_updated_at_utc,
                "source_timestamp_available": source_available,
                "age_ms": age_ms,
                "source_age_ms": source_age_ms,
                "state_version": state_version,
                "stale": False,
            },
            "operating_state": operating_state,
        }
        # CA04: optionale, autorisierte Core-Telemetrie. Nur wenn der Snapshot
        # das Feld traegt; bestehende Aufrufer ohne Core bleiben unveraendert.
        if "core_telemetry" in snapshot:
            adapter = CoreTelemetryAdapter(
                now=now, allow_test_source=allow_test_telemetry_source
            )
            result["telemetry"] = adapter.project(snapshot.get("core_telemetry"))
        return result

    return action_id, version, dsha, invoke


BUILTIN_HANDLER_FACTORIES = {
    "system.read_status": _make_read_status_handler,
}


def make_builtin_handler_specs(
    descriptors_by_key: dict[tuple[str, str], dict[str, Any]],
    *,
    allow_test_telemetry_source: bool = False,
) -> list[dict[str, Any]]:
    specs: list[dict[str, Any]] = []
    for action_id, factory in BUILTIN_HANDLER_FACTORIES.items():
        candidates = [d for (aid, _ver), d in descriptors_by_key.items() if aid == action_id]
        if len(candidates) != 1:
            continue
        if factory is _make_read_status_handler:
            action_id, version, dsha, invoke = factory(
                candidates[0], allow_test_telemetry_source=allow_test_telemetry_source
            )
        else:
            action_id, version, dsha, invoke = factory(candidates[0])
        specs.append(
            {
                "action_id": action_id,
                "version": version,
                "descriptor_sha256": dsha,
                "handler": invoke,
            }
        )
    return specs
