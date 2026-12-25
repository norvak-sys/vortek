"""Explizite Adapter zwischen bestehenden E07D-Plattformwerten und Vortek-Wire-Vertrag.

Keine Heuristik, keine stillen Defaults: unbekannte Werte, IDs oder Praefixe
werden mit stabilem Fehlercode abgelehnt.
"""

from __future__ import annotations

import re
from typing import Any

from ..contracts import (
    CONNECTIVITY_MODES,
    CONVERSATION_STATES,
    POWER_PROFILES,
    TRUST_ZONES,
)

PLATFORM_TRACE_PREFIXES = {
    "trace_id": ("trc-", "tr_"),
    "span_id": ("spn-", "sp_"),
    "session_id": ("ses-", "ses_"),
}


class AdapterError(Exception):
    def __init__(self, code: str, detail: str = "") -> None:
        super().__init__(f"{code}:{detail}" if detail else code)
        self.code = code


def _hex_part(value: Any, length_min: int, length_max: int, field: str) -> str:
    if not isinstance(value, str):
        raise AdapterError("trace_adapter_invalid", f"{field}_not_string")
    out = value
    for old_prefix, _new_prefix in PLATFORM_TRACE_PREFIXES.values():
        if out.startswith(old_prefix):
            out = out[len(old_prefix):]
            break
    if not re.fullmatch(rf"[0-9a-f]{{{length_min},{length_max}}}", out):
        raise AdapterError("trace_adapter_invalid", f"{field}_not_hex")
    return out


def adapt_platform_trace(platform_trace: Any) -> dict[str, Any]:
    """Bildet einen evolution.platform.v1 TraceContext auf den Vortek-Wire-Trace ab."""
    if not isinstance(platform_trace, dict):
        raise AdapterError("trace_adapter_invalid", "not_object")
    required = ("trace_id", "span_id", "correlation_id", "session_id", "device_id", "cascade_depth")
    for key in required:
        if key not in platform_trace:
            raise AdapterError("trace_adapter_invalid", f"missing_{key}")
    trace_hex = _hex_part(platform_trace["trace_id"], 8, 32, "trace_id")
    span_hex = _hex_part(platform_trace["span_id"], 4, 16, "span_id")
    session_hex = _hex_part(platform_trace["session_id"], 8, 32, "session_id")
    # Plattform setzt correlation_id = trace_id; Vortek verlangt cor_<hex>.
    _hex_part(platform_trace["correlation_id"], 8, 32, "correlation_id")
    device_id = platform_trace["device_id"]
    if not isinstance(device_id, str) or not (1 <= len(device_id) <= 80):
        raise AdapterError("trace_adapter_invalid", "device_id_invalid")
    depth = platform_trace["cascade_depth"]
    if not isinstance(depth, int) or isinstance(depth, bool) or not (0 <= depth <= 3):
        raise AdapterError("trace_adapter_invalid", "cascade_depth_invalid")
    return {
        "trace_id": f"tr_{trace_hex}",
        "span_id": f"sp_{span_hex}",
        "correlation_id": f"cor_{trace_hex}",
        "session_id": f"ses_{session_hex}",
        "device_id": device_id,
        "cascade_depth": depth,
    }


def adapt_power_profile(value: Any) -> str:
    if value not in POWER_PROFILES:
        raise AdapterError("state_value_unknown", "power_profile")
    return str(value)


def adapt_connectivity_mode(value: Any) -> str:
    if value not in CONNECTIVITY_MODES:
        raise AdapterError("state_value_unknown", "connectivity_mode")
    return str(value)


def adapt_conversation_state(value: Any) -> str:
    if value not in CONVERSATION_STATES:
        raise AdapterError("state_value_unknown", "conversation_state")
    return str(value)


def adapt_platform_trust_zone(trust_zone: Any) -> str:
    """Mappt die Platform-Trust-Zone eines authentifizierten lokalen Aufrufers."""
    if trust_zone not in TRUST_ZONES:
        raise AdapterError("state_value_unknown", "trust_zone")
    if trust_zone == "loopback":
        return "local_process"
    return "remote_device"


def extract_allowlisted_operating_state(operating_state: Any) -> dict[str, Any]:
    """Projiziert OperatingState auf die in CA01 erlaubten, nicht freien Felder."""
    if not isinstance(operating_state, dict):
        raise AdapterError("state_unavailable", "operating_state_missing")
    try:
        power = adapt_power_profile(operating_state.get("power_profile"))
        conn = adapt_connectivity_mode(operating_state.get("connectivity_mode"))
        conv = adapt_conversation_state(operating_state.get("conversation_state"))
    except AdapterError:
        raise
    device_state = operating_state.get("device_state")
    if not isinstance(device_state, dict) or not isinstance(device_state.get("gaming_detected"), bool):
        raise AdapterError("state_unavailable", "device_state_missing")
    overlays = operating_state.get("overlays")
    if not isinstance(overlays, dict):
        raise AdapterError("state_unavailable", "overlays_missing")
    clean_overlays: dict[str, bool] = {}
    for key in ("diagnostic", "maintenance", "learning"):
        if not isinstance(overlays.get(key), bool):
            raise AdapterError("state_unavailable", f"overlay_{key}_missing")
        clean_overlays[key] = overlays[key]
    return {
        "power_profile": power,
        "connectivity_mode": conn,
        "conversation_state": conv,
        "gaming_detected": device_state["gaming_detected"],
        "overlays": clean_overlays,
    }
