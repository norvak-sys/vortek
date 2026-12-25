"""Sprachneutrale Vertragsvalidierung und Zustandsprojektion für evolution.platform.v1.

Validiert sämtliche 11 E06A-Vertragstypen, prüft R09/R10-Sicherheits- und Orthogonalitäts-
Invarianten, berechnet die deterministische Capability-Matrix sowie kompakte
SharedUIState-Projektionen (< 1024 Bytes für Nexus-Kompaktclients).
"""

from __future__ import annotations

import json
import re
import uuid
from datetime import datetime, timezone
from pathlib import Path
from typing import Any

from . import BRAND_SCHEMA, PLATFORM_PROTO, SHARED_UI_SCHEMA

REPO_ROOT = Path(__file__).resolve().parent.parent
CONTRACTS_DIR = REPO_ROOT / "contracts" / "platform"

POWER_PROFILES = ("dormant", "eco", "active", "gaming")
CONNECTIVITY_MODES = ("offline", "local", "hybrid", "online")
CONVERSATION_STATES = (
    "idle",
    "listening",
    "thinking",
    "speaking",
    "follow_up",
    "interrupted",
    "muted",
)
PRESENCE_STATES = (
    "dormant",
    "idle",
    "listening",
    "thinking",
    "speaking",
    "follow_up",
    "interrupted",
    "gaming",
    "offline",
    "attention_required",
)
DEVICE_TYPES = (
    "windows_hud",
    "wallpaper_engine",
    "smartphone_web",
    "smartphone_android",
    "nexus_simulated",
    "nexus_esp32",
)
TRUST_ZONES = ("loopback", "lan", "remote_vpn")
EVENT_TRUST_LEVELS = (
    "host_verified",
    "local_service",
    "paired_device",
    "untrusted_external",
)
EVENT_PRIORITIES = ("critical", "high", "normal", "low")
RUNTIME_MODES = ("live", "demo", "mock", "offline", "degraded")
HEALTH_STATES = ("healthy", "degraded", "down", "conflict")
RUNTIME_KINDS = ("rust_bin", "python_service", "external_service", "web_client")
CAPABILITY_KINDS = ("tool", "skill", "provider", "sensor", "surface", "voice")
PRIVACY_SCOPES = ("local_only", "public_opt_in")
PROVIDER_KINDS = (
    "local_gpu",
    "local_cpu",
    "online_fcc",
    "stt",
    "tts",
    "wake",
    "telemetry",
)
WORKLOAD_KINDS = (
    "gaming",
    "interactive_llm",
    "vision_vlm",
    "background_eval",
    "background_task",
    "voice_tts",
    "agent_build",
)
NETWORK_CLASSES = ("none", "local", "external_opt_in")
LEASE_STATES = ("granted", "preempted", "released", "denied", "expired")

HOST_TRUSTED_SOURCES = frozenset(
    {
        "platform-runtime",
        "resource-coordinator",
        "evolution-memory",
        "ferrum-core",
        "ferrum-jarvis",
        "evolution-gateway",
        "ferrum-voice",
    }
)

FORBIDDEN_BRAND_PATTERNS = (
    re.compile(r"https?://", re.IGNORECASE),
    re.compile(r"wss?://", re.IGNORECASE),
    re.compile(r"\b127\.0\.0\.1\b"),
    re.compile(r"\blocalhost\b", re.IGNORECASE),
    re.compile(r"\bBearer\s+", re.IGNORECASE),
    re.compile(r"[A-Za-z]:\\"),
    re.compile(r"\bferrum\.integration\.v\d+\b", re.IGNORECASE),
    re.compile(r"\bJ04SIG\d\b", re.IGNORECASE),
)

ISO_UTC_RE = re.compile(r"^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(\.\d+)?Z$")


def utc_now_iso() -> str:
    return datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")


def new_id(prefix: str) -> str:
    return f"{prefix}-{uuid.uuid4().hex[:12]}"


def load_json(path: Path) -> dict[str, Any]:
    return json.loads(path.read_text(encoding="utf-8"))


def load_brand_config(path: Path | None = None) -> dict[str, Any]:
    target = path or (CONTRACTS_DIR / "brand.v1.json")
    if target.exists():
        data = load_json(target)
        errs = validate_brand_config(data)
        if not errs:
            return data
    # Sicherer eingebetteter Fallback gemäß B01 (offline, neutral)
    return {
        "schema": BRAND_SCHEMA,
        "version": "0.1.0-fallback",
        "brand": {
            "id": "fallback-neutral",
            "display_name": "EVOLUTION",
            "short_name": "EVO",
            "organization": "Personal AI Platform",
            "colors": {
                "background": "#0b0d10",
                "surface": "#14181f",
                "accent": "#ff6b1a",
                "on_surface": "#eef2f7",
            },
        },
        "products": {"assistant": {"display_name": "Assistent", "short_name": "AI"}},
        "texts": {
            "assistant_intro": "Bereit.",
            "gaming_headline": "Gaming-Modus aktiv · KI-VRAM frei",
            "offline_headline": "Offline · Lokal & deterministisch",
            "idle_headline": "Bereit",
        },
    }


def load_technical_identity(path: Path | None = None) -> dict[str, Any]:
    target = path or (CONTRACTS_DIR / "technical-identity.v1.json")
    return load_json(target)


def _check_iso(val: Any, field: str, errs: list[str]) -> None:
    if not isinstance(val, str) or not ISO_UTC_RE.match(val):
        errs.append(f"{field}_invalid_iso8601_utc")


def _check_str(
    val: Any, field: str, errs: list[str], min_len: int = 1, max_len: int = 256
) -> None:
    if not isinstance(val, str) or len(val) < min_len or len(val) > max_len:
        errs.append(f"{field}_invalid_string")


def validate_trace_context(obj: Any) -> list[str]:
    errs: list[str] = []
    if not isinstance(obj, dict):
        return ["trace_context_not_object"]
    for req in ("trace_id", "span_id", "correlation_id", "session_id", "device_id", "cascade_depth"):
        if req not in obj:
            errs.append(f"missing_{req}")
    if errs:
        return errs
    _check_str(obj["trace_id"], "trace_id", errs, 8, 64)
    _check_str(obj["span_id"], "span_id", errs, 4, 64)
    _check_str(obj["correlation_id"], "correlation_id", errs, 4, 64)
    _check_str(obj["session_id"], "session_id", errs, 4, 64)
    _check_str(obj["device_id"], "device_id", errs, 3, 64)
    depth = obj["cascade_depth"]
    if not isinstance(depth, int) or isinstance(depth, bool) or not (0 <= depth <= 3):
        errs.append("cascade_depth_out_of_range")
    return errs


def validate_session_ref(obj: Any) -> list[str]:
    errs: list[str] = []
    if not isinstance(obj, dict):
        return ["session_ref_not_object"]
    for req in ("session_id", "created_at_utc", "active_device_id", "channel", "turn_count"):
        if req not in obj:
            errs.append(f"missing_{req}")
    if errs:
        return errs
    _check_str(obj["session_id"], "session_id", errs, 4, 64)
    _check_iso(obj["created_at_utc"], "created_at_utc", errs)
    _check_str(obj["active_device_id"], "active_device_id", errs, 3, 64)
    if obj["channel"] not in ("text", "voice", "hud", "client_sim", "system"):
        errs.append("invalid_channel")
    if not isinstance(obj["turn_count"], int) or obj["turn_count"] < 0:
        errs.append("invalid_turn_count")
    return errs


def validate_device_profile(obj: Any) -> list[str]:
    errs: list[str] = []
    if not isinstance(obj, dict):
        return ["device_profile_not_object"]
    for req in (
        "device_id",
        "device_type",
        "display_name",
        "trust_zone",
        "max_risk_tier",
        "capabilities",
        "connected",
    ):
        if req not in obj:
            errs.append(f"missing_{req}")
    if errs:
        return errs
    _check_str(obj["device_id"], "device_id", errs, 3, 64)
    if obj["device_type"] not in DEVICE_TYPES:
        errs.append("invalid_device_type")
    _check_str(obj["display_name"], "display_name", errs, 1, 64)
    if obj["trust_zone"] not in TRUST_ZONES:
        errs.append("invalid_trust_zone")
    tier = obj["max_risk_tier"]
    if not isinstance(tier, int) or isinstance(tier, bool) or not (0 <= tier <= 3):
        errs.append("invalid_max_risk_tier")
    else:
        # R09/R10-Sicherheitsinvariante: Remote- oder Nexus-Geräte dürfen niemals Tier 3 erhalten.
        if (
            obj["trust_zone"] == "remote_vpn"
            or str(obj["device_type"]).startswith("nexus_")
            or obj["device_type"] == "wallpaper_engine"
        ) and tier > 2:
            errs.append("device_risk_tier_exceeded")
    if not isinstance(obj["capabilities"], list) or not all(
        isinstance(c, str) for c in obj["capabilities"]
    ):
        errs.append("invalid_capabilities")
    if not isinstance(obj["connected"], bool):
        errs.append("invalid_connected")
    if "last_seen_utc" in obj and obj["last_seen_utc"] is not None:
        _check_iso(obj["last_seen_utc"], "last_seen_utc", errs)
    return errs


def validate_component_descriptor(obj: Any) -> list[str]:
    errs: list[str] = []
    if not isinstance(obj, dict):
        return ["component_descriptor_not_object"]
    for req in ("component_id", "version", "role", "runtime_kind", "protocol", "mode", "health"):
        if req not in obj:
            errs.append(f"missing_{req}")
    if errs:
        return errs
    _check_str(obj["component_id"], "component_id", errs, 2, 64)
    _check_str(obj["version"], "version", errs, 1, 32)
    _check_str(obj["role"], "role", errs, 2, 64)
    if obj["runtime_kind"] not in RUNTIME_KINDS:
        errs.append("invalid_runtime_kind")
    _check_str(obj["protocol"], "protocol", errs, 2, 64)
    if obj["mode"] not in RUNTIME_MODES:
        errs.append("invalid_mode")
    if obj["health"] not in HEALTH_STATES:
        errs.append("invalid_health")
    if "port" in obj and obj["port"] is not None:
        if not isinstance(obj["port"], int) or not (1 <= obj["port"] <= 65535):
            errs.append("invalid_port")
    return errs


def derive_event_trust(source_component: str) -> str:
    """R06/R10-Invariante: Trust-Level wird aus authentifizierter Quelle abgeleitet, nie aus Payload."""
    if source_component in HOST_TRUSTED_SOURCES:
        return "host_verified"
    if source_component.startswith("local.") or source_component in ("ollama-cuda", "fcc-proxy"):
        return "local_service"
    if source_component.startswith("device."):
        return "paired_device"
    return "untrusted_external"


def validate_event_envelope(obj: Any) -> list[str]:
    errs: list[str] = []
    if not isinstance(obj, dict):
        return ["event_envelope_not_object"]
    for req in (
        "schema",
        "schema_version",
        "event_id",
        "event_type",
        "occurred_at_utc",
        "source_component",
        "trust_level",
        "priority",
        "persist",
        "trace",
        "payload",
    ):
        if req not in obj:
            errs.append(f"missing_{req}")
    if errs:
        return errs
    if obj["schema"] != PLATFORM_PROTO:
        errs.append("invalid_schema")
    if obj["schema_version"] != 1:
        errs.append("invalid_schema_version")
    _check_str(obj["event_id"], "event_id", errs, 8, 64)
    _check_str(obj["event_type"], "event_type", errs, 3, 64)
    _check_iso(obj["occurred_at_utc"], "occurred_at_utc", errs)
    if "expires_at_utc" in obj and obj["expires_at_utc"] is not None:
        _check_iso(obj["expires_at_utc"], "expires_at_utc", errs)
    _check_str(obj["source_component"], "source_component", errs, 2, 64)
    if obj["trust_level"] not in EVENT_TRUST_LEVELS:
        errs.append("invalid_trust_level")
    if obj["priority"] not in EVENT_PRIORITIES:
        errs.append("invalid_priority")
    if not isinstance(obj["persist"], bool):
        errs.append("invalid_persist")
    errs.extend(validate_trace_context(obj["trace"]))
    if not isinstance(obj["payload"], dict):
        errs.append("payload_not_object")
    return errs


def validate_operating_state(obj: Any) -> list[str]:
    errs: list[str] = []
    if not isinstance(obj, dict):
        return ["operating_state_not_object"]
    for req in (
        "power_profile",
        "connectivity_mode",
        "conversation_state",
        "background_activity",
        "device_state",
        "overlays",
    ):
        if req not in obj:
            errs.append(f"missing_{req}")
    if errs:
        return errs
    if obj["power_profile"] not in POWER_PROFILES:
        errs.append("invalid_power_profile")
    if obj["connectivity_mode"] not in CONNECTIVITY_MODES:
        errs.append("invalid_connectivity_mode")
    if obj["conversation_state"] not in CONVERSATION_STATES:
        errs.append("invalid_conversation_state")
    bg = obj["background_activity"]
    if not isinstance(bg, dict):
        errs.append("background_activity_not_object")
    else:
        for k in (
            "active_tasks",
            "active_agents",
            "active_leases",
            "eval_running",
            "vision_active",
            "proactivity_paused",
        ):
            if k not in bg:
                errs.append(f"missing_bg_{k}")
    ds = obj["device_state"]
    if not isinstance(ds, dict):
        errs.append("device_state_not_object")
    else:
        for k in (
            "active_device_id",
            "connected_devices",
            "host_reachable",
            "gaming_detected",
            "quiet_hours",
        ):
            if k not in ds:
                errs.append(f"missing_device_state_{k}")
    ov = obj["overlays"]
    if not isinstance(ov, dict):
        errs.append("overlays_not_object")
    else:
        for k in ("diagnostic", "maintenance", "learning"):
            if k not in ov or not isinstance(ov[k], bool):
                errs.append(f"invalid_overlay_{k}")
        # R10-Verbindliche Invariante: GAMING überstimmt/verbietet LEARNING
        if obj["power_profile"] == "gaming" and ov.get("learning") is True:
            errs.append("gaming_forbids_learning")
    return errs


def project_presence(operating_state: dict[str, Any], attention_required: bool = False) -> str:
    """Projiziert den 5-dimensionalen orthogonalen OperatingState auf die 10 UI-Präsenzformen."""
    conv = operating_state.get("conversation_state", "idle")
    power = operating_state.get("power_profile", "active")
    conn = operating_state.get("connectivity_mode", "hybrid")
    if conv in ("interrupted", "speaking", "thinking", "listening", "follow_up"):
        return conv
    if attention_required:
        return "attention_required"
    if power == "gaming":
        return "gaming"
    if conn == "offline":
        return "offline"
    if power == "dormant":
        return "dormant"
    return "idle"


def capability_matrix(operating_state: dict[str, Any]) -> dict[str, Any]:
    """Verbindliche Capability-/Freigaberegeln für die orthogonale Kombination aus Power & Connectivity."""
    power = operating_state.get("power_profile", "active")
    conn = operating_state.get("connectivity_mode", "hybrid")
    overlays = operating_state.get("overlays", {})
    maintenance = bool(overlays.get("maintenance", False))

    local_gpu_allowed = power == "active" and not maintenance
    online_allowed = conn in ("hybrid", "online") and not maintenance
    background_gpu_allowed = power == "active" and not maintenance
    voice_fast_path_allowed = not maintenance
    learning_allowed = power == "active" and not maintenance

    return {
        "local_gpu_llm": local_gpu_allowed,
        "local_cpu_fallback": power in ("active", "eco") and not maintenance,
        "online_providers": online_allowed,
        "deterministic_telemetry": True,
        "voice_fast_path": voice_fast_path_allowed,
        "background_gpu_workloads": background_gpu_allowed,
        "learning_overlay_allowed": learning_allowed,
        "gaming_zero_vram_enforced": power == "gaming",
        "offline_hard_boundary": conn == "offline",
    }


def validate_shared_ui_state(obj: Any) -> list[str]:
    errs: list[str] = []
    if not isinstance(obj, dict):
        return ["shared_ui_state_not_object"]
    for req in (
        "schema",
        "state_version",
        "updated_at_utc",
        "presence",
        "operating_state",
        "active_device_id",
        "headline",
        "active_tasks_count",
        "pending_approvals_count",
        "mic_muted",
        "host_reachable",
    ):
        if req not in obj:
            errs.append(f"missing_{req}")
    if errs:
        return errs
    if obj["schema"] != SHARED_UI_SCHEMA:
        errs.append("invalid_schema")
    if not isinstance(obj["state_version"], int) or obj["state_version"] < 1:
        errs.append("invalid_state_version")
    _check_iso(obj["updated_at_utc"], "updated_at_utc", errs)
    if obj["presence"] not in PRESENCE_STATES:
        errs.append("invalid_presence")
    errs.extend(validate_operating_state(obj["operating_state"]))
    _check_str(obj["active_device_id"], "active_device_id", errs, 3, 64)
    if not isinstance(obj["headline"], str) or not obj["headline"]:
        errs.append("invalid_headline")
    elif len(obj["headline"]) > 48:
        errs.append("headline_too_long")
    if not isinstance(obj["active_tasks_count"], int) or obj["active_tasks_count"] < 0:
        errs.append("invalid_active_tasks_count")
    if not isinstance(obj["pending_approvals_count"], int) or obj["pending_approvals_count"] < 0:
        errs.append("invalid_pending_approvals_count")
    if not isinstance(obj["mic_muted"], bool):
        errs.append("invalid_mic_muted")
    if not isinstance(obj["host_reachable"], bool):
        errs.append("invalid_host_reachable")
    return errs


def compact_nexus_projection(shared_ui_state: dict[str, Any]) -> dict[str, Any]:
    """Kompakte Geräte-Projektion für Nexus/Wallpaper (< 1024 Bytes, keine privaten Volltexte)."""
    compact = {
        "schema": shared_ui_state["schema"],
        "state_version": shared_ui_state["state_version"],
        "updated_at_utc": shared_ui_state["updated_at_utc"],
        "presence": shared_ui_state["presence"],
        "power": shared_ui_state["operating_state"]["power_profile"],
        "conn": shared_ui_state["operating_state"]["connectivity_mode"],
        "conv": shared_ui_state["operating_state"]["conversation_state"],
        "active_device_id": shared_ui_state["active_device_id"],
        "headline": shared_ui_state["headline"][:48],
        "telemetry": shared_ui_state.get("telemetry_brief"),
        "tasks": shared_ui_state["active_tasks_count"],
        "approvals": shared_ui_state["pending_approvals_count"],
        "mic_muted": shared_ui_state["mic_muted"],
        "host_reachable": shared_ui_state["host_reachable"],
    }
    return compact


def validate_capability_descriptor(obj: Any) -> list[str]:
    errs: list[str] = []
    if not isinstance(obj, dict):
        return ["capability_descriptor_not_object"]
    for req in (
        "capability_id",
        "component_id",
        "version",
        "kind",
        "risk_tier",
        "offline_capable",
        "gaming_allowed",
        "privacy_scope",
    ):
        if req not in obj:
            errs.append(f"missing_{req}")
    if errs:
        return errs
    _check_str(obj["capability_id"], "capability_id", errs, 3, 96)
    _check_str(obj["component_id"], "component_id", errs, 2, 64)
    _check_str(obj["version"], "version", errs, 1, 32)
    if obj["kind"] not in CAPABILITY_KINDS:
        errs.append("invalid_kind")
    if not isinstance(obj["risk_tier"], int) or not (0 <= obj["risk_tier"] <= 3):
        errs.append("invalid_risk_tier")
    if not isinstance(obj["offline_capable"], bool):
        errs.append("invalid_offline_capable")
    if not isinstance(obj["gaming_allowed"], bool):
        errs.append("invalid_gaming_allowed")
    if obj["privacy_scope"] not in PRIVACY_SCOPES:
        errs.append("invalid_privacy_scope")
    return errs


def validate_provider_status(obj: Any) -> list[str]:
    errs: list[str] = []
    if not isinstance(obj, dict):
        return ["provider_status_not_object"]
    for req in ("provider_id", "kind", "available", "loaded", "warm", "vram_mb", "ram_mb", "budget"):
        if req not in obj:
            errs.append(f"missing_{req}")
    if errs:
        return errs
    _check_str(obj["provider_id"], "provider_id", errs, 2, 64)
    if obj["kind"] not in PROVIDER_KINDS:
        errs.append("invalid_provider_kind")
    for b in ("available", "loaded", "warm"):
        if not isinstance(obj[b], bool):
            errs.append(f"invalid_{b}")
    for n in ("vram_mb", "ram_mb"):
        if not isinstance(obj[n], int) or obj[n] < 0:
            errs.append(f"invalid_{n}")
    bud = obj["budget"]
    if not isinstance(bud, dict):
        errs.append("budget_not_object")
    else:
        for req in ("used_requests", "used_tokens", "cost_eur_est", "hard_stopped"):
            if req not in bud:
                errs.append(f"missing_budget_{req}")
    return errs


def validate_resource_lease(obj: Any) -> list[str]:
    errs: list[str] = []
    if not isinstance(obj, dict):
        return ["resource_lease_not_object"]
    for req in (
        "lease_id",
        "fencing_token",
        "holder_component",
        "workload_kind",
        "priority",
        "cpu_threads",
        "ram_mb",
        "vram_mb",
        "network_class",
        "max_cost_eur",
        "ttl_sec",
        "preemptible",
        "state",
        "granted_at_utc",
        "expires_at_utc",
    ):
        if req not in obj:
            errs.append(f"missing_{req}")
    if errs:
        return errs
    _check_str(obj["lease_id"], "lease_id", errs, 6, 64)
    if not isinstance(obj["fencing_token"], int) or obj["fencing_token"] < 1:
        errs.append("invalid_fencing_token")
    _check_str(obj["holder_component"], "holder_component", errs, 2, 64)
    if obj["workload_kind"] not in WORKLOAD_KINDS:
        errs.append("invalid_workload_kind")
    if not isinstance(obj["priority"], int) or not (0 <= obj["priority"] <= 4):
        errs.append("invalid_priority")
    if obj["network_class"] not in NETWORK_CLASSES:
        errs.append("invalid_network_class")
    if obj["state"] not in LEASE_STATES:
        errs.append("invalid_lease_state")
    if not isinstance(obj["preemptible"], bool):
        errs.append("invalid_preemptible")
    _check_iso(obj["granted_at_utc"], "granted_at_utc", errs)
    _check_iso(obj["expires_at_utc"], "expires_at_utc", errs)
    return errs


def _walk_strings(val: Any) -> list[str]:
    if isinstance(val, str):
        return [val]
    if isinstance(val, list):
        out: list[str] = []
        for item in val:
            out.extend(_walk_strings(item))
        return out
    if isinstance(val, dict):
        out = []
        for item in val.values():
            out.extend(_walk_strings(item))
        return out
    return []


def validate_brand_config(obj: Any) -> list[str]:
    errs: list[str] = []
    if not isinstance(obj, dict):
        return ["brand_config_not_object"]
    for req in ("schema", "brand", "products", "texts"):
        if req not in obj:
            errs.append(f"missing_{req}")
    if errs:
        return errs
    if obj["schema"] != BRAND_SCHEMA:
        errs.append("invalid_brand_schema")
    brand = obj["brand"]
    if not isinstance(brand, dict):
        errs.append("brand_not_object")
    else:
        for req in ("id", "display_name", "short_name", "organization", "colors"):
            if req not in brand:
                errs.append(f"missing_brand_{req}")
    # B01-Invariante: keine URLs, Ports, Pfade, Secrets oder Vertrags-IDs im Brand-Manifest
    for s in _walk_strings(obj):
        if any(pat.search(s) for pat in FORBIDDEN_BRAND_PATTERNS):
            errs.append("brand_forbidden_technical_content")
            break
    return errs


VALIDATORS = {
    "TraceContext": validate_trace_context,
    "SessionRef": validate_session_ref,
    "DeviceProfile": validate_device_profile,
    "ComponentDescriptor": validate_component_descriptor,
    "EventEnvelope": validate_event_envelope,
    "OperatingState": validate_operating_state,
    "SharedUIState": validate_shared_ui_state,
    "CapabilityDescriptor": validate_capability_descriptor,
    "ProviderStatus": validate_provider_status,
    "ResourceLease": validate_resource_lease,
    "BrandConfig": validate_brand_config,
}


def validate_contract_type(type_name: str, obj: Any) -> list[str]:
    fn = VALIDATORS.get(type_name)
    if fn is None:
        return [f"unknown_contract_type:{type_name}"]
    return fn(obj)
