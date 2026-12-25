"""Vortek CA01-Vertragsvalidierung.

Trennt Schema-Version (Schema-ID mit Major-Suffix, z. B. vortek.action.v1),
Manifest-Version (manifest_version, SemVer) und Protokollversion
(compatibility.protocols[].version, SemVer). Semantische Pruefungen, die
JSON-Schema nicht ausdruecken kann, stehen hier.
"""

from __future__ import annotations

import hashlib
import json
import re
from datetime import datetime, timezone
from pathlib import Path
from typing import Any

from . import (
    SCHEMA_ACTION_V1,
    SCHEMA_ACTIVITY_V1,
    SCHEMA_LOOP_GUARD_V1,
    SCHEMA_MANIFEST_V1,
    SCHEMA_PERMISSION_V1,
    SUPPORTED_PROTOCOL_VERSIONS,
)
from .schema_subset import validate as json_schema_validate

VORTEK_CONTRACTS_DIR = Path(__file__).resolve().parents[2] / "contracts" / "vortek"

SEMVER_RE = re.compile(r"^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)(-[0-9A-Za-z.-]+)?$")
ISO_UTC_RE = re.compile(r"^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(\.\d{1,6})?Z$")
SHA256_RE = re.compile(r"^[a-f0-9]{64}$")
ACTION_ID_RE = re.compile(r"^[a-z][a-z0-9_]*(\.[a-z][a-z0-9_]*)+$")

SCHEMA_FILES = {
    SCHEMA_MANIFEST_V1: "vortek.manifest.v1.schema.json",
    SCHEMA_ACTION_V1 + ":descriptor": "vortek.action-descriptor.v1.schema.json",
    SCHEMA_ACTION_V1 + ":request": "vortek.action-request.v1.schema.json",
    SCHEMA_ACTION_V1 + ":result": "vortek.action-result.v1.schema.json",
    SCHEMA_PERMISSION_V1 + ":request": "vortek.permission-request.v1.schema.json",
    SCHEMA_PERMISSION_V1 + ":decision": "vortek.permission-decision.v1.schema.json",
    SCHEMA_ACTIVITY_V1: "vortek.activity-event.v1.schema.json",
    SCHEMA_LOOP_GUARD_V1: "vortek.loop-guard.v1.schema.json",
}

_SCHEMA_CACHE: dict[str, dict[str, Any]] = {}


def utc_now_ms() -> str:
    return datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%S.%f")[:-3] + "Z"


def parse_iso_utc(value: str) -> datetime:
    if not isinstance(value, str) or not ISO_UTC_RE.match(value):
        raise ValueError("invalid_iso8601_utc")
    return datetime.strptime(value, "%Y-%m-%dT%H:%M:%S.%fZ" if "." in value else "%Y-%m-%dT%H:%M:%SZ").replace(
        tzinfo=timezone.utc
    )


def utc_after(now: datetime, seconds: float) -> str:
    return datetime.fromtimestamp(now.timestamp() + seconds, tz=timezone.utc).strftime(
        "%Y-%m-%dT%H:%M:%S.%f"
    )[:-3] + "Z"


def now_utc() -> datetime:
    return datetime.now(timezone.utc)


def canonical_json_bytes(obj: Any) -> bytes:
    return json.dumps(obj, sort_keys=True, separators=(",", ":"), ensure_ascii=False).encode("utf-8")


def canonical_sha256(obj: Any) -> str:
    return hashlib.sha256(canonical_json_bytes(obj)).hexdigest()


def descriptor_sha256(descriptor: dict[str, Any]) -> str:
    return canonical_sha256(descriptor)


def parameter_digest(parameters: dict[str, Any]) -> str:
    return canonical_sha256(parameters)


def load_schema(key: str) -> dict[str, Any]:
    if key not in _SCHEMA_CACHE:
        name = SCHEMA_FILES[key]
        _SCHEMA_CACHE[key] = json.loads((VORTEK_CONTRACTS_DIR / name).read_text(encoding="utf-8"))
    return _SCHEMA_CACHE[key]


def validate_against_schema(instance: Any, schema_key: str) -> list[str]:
    return json_schema_validate(instance, load_schema(schema_key))


def parse_semver(version: Any) -> tuple[int, int, int, str] | None:
    if not isinstance(version, str):
        return None
    m = SEMVER_RE.match(version)
    if not m:
        return None
    return int(m.group(1)), int(m.group(2)), int(m.group(3)), (m.group(4) or "")


def protocol_version_compatible(protocol: str, version: str) -> tuple[bool, str | None]:
    """Prueft eine benoetigte Protokollversion gegen die Runtime-Unterstuetzung."""
    supported = SUPPORTED_PROTOCOL_VERSIONS.get(protocol)
    if supported is None:
        return False, "protocol_unknown"
    req = parse_semver(version)
    sup = parse_semver(supported)
    if req is None or sup is None:
        return False, "protocol_version_invalid"
    if req[0] == 0 or sup[0] == 0:
        ok = req[:3] == sup[:3]
    else:
        ok = req[0] == sup[0] and req[1] <= sup[1]
    return (True, None) if ok else (False, "protocol_version_incompatible")


def validate_action_descriptor(doc: Any) -> list[str]:
    if not isinstance(doc, dict):
        return ["descriptor_not_object"]
    schema = doc.get("schema")
    if isinstance(schema, str) and schema.startswith("vortek.action.") and schema != SCHEMA_ACTION_V1:
        return [f"descriptor_schema_unsupported:{schema}"]
    errs = validate_against_schema(doc, SCHEMA_ACTION_V1 + ":descriptor")
    if errs:
        return errs
    if parse_semver(doc["version"]) is None:
        errs.append("descriptor_invalid_version")
    if doc["effect_class"] not in ("read_only", "write", "system_change", "unknown"):
        errs.append("descriptor_invalid_effect_class")
    return errs


def validate_action_request(doc: Any) -> list[str]:
    if not isinstance(doc, dict):
        return ["request_not_object"]
    schema = doc.get("schema")
    if isinstance(schema, str) and schema.startswith("vortek.action.") and schema != SCHEMA_ACTION_V1:
        return [f"request_schema_unsupported:{schema}"]
    return validate_against_schema(doc, SCHEMA_ACTION_V1 + ":request")


def validate_action_result(doc: Any) -> list[str]:
    if not isinstance(doc, dict):
        return ["result_not_object"]
    schema = doc.get("schema")
    if isinstance(schema, str) and schema.startswith("vortek.action.") and schema != SCHEMA_ACTION_V1:
        return [f"result_schema_unsupported:{schema}"]
    return validate_against_schema(doc, SCHEMA_ACTION_V1 + ":result")


def validate_permission_request(doc: Any) -> list[str]:
    if not isinstance(doc, dict):
        return ["permission_request_not_object"]
    return validate_against_schema(doc, SCHEMA_PERMISSION_V1 + ":request")


def validate_permission_decision(doc: Any) -> list[str]:
    if not isinstance(doc, dict):
        return ["permission_decision_not_object"]
    return validate_against_schema(doc, SCHEMA_PERMISSION_V1 + ":decision")


def validate_activity_event(doc: Any) -> list[str]:
    if not isinstance(doc, dict):
        return ["activity_event_not_object"]
    return validate_against_schema(doc, SCHEMA_ACTIVITY_V1)


def validate_loop_guard_state(doc: Any) -> list[str]:
    if not isinstance(doc, dict):
        return ["loop_guard_not_object"]
    schema = doc.get("schema")
    if isinstance(schema, str) and schema.startswith("vortek.loop-guard.") and schema != SCHEMA_LOOP_GUARD_V1:
        return [f"loop_guard_schema_unsupported:{schema}"]
    return validate_against_schema(doc, SCHEMA_LOOP_GUARD_V1)


def manifest_semantic_errors(doc: dict[str, Any]) -> list[str]:
    """Semantische Manifestpruefung (Schemafehler werden vorher geprueft)."""
    errs: list[str] = []
    if parse_semver(doc.get("manifest_version")) is None:
        errs.append("manifest_invalid_version")

    protocols = doc.get("compatibility", {}).get("protocols", [])
    seen_protocols: set[str] = set()
    for proto in protocols:
        name = proto.get("name")
        if name in seen_protocols:
            errs.append(f"duplicate_protocol:{name}")
        seen_protocols.add(name)
        ok, reason = protocol_version_compatible(str(name), str(proto.get("version")))
        if not ok:
            errs.append(f"{reason}:{name}")

    caps = doc.get("capabilities", [])
    seen_caps: set[str] = set()
    for cap in caps:
        cid = cap.get("capability_id")
        if cid in seen_caps:
            errs.append(f"duplicate_capability:{cid}")
        seen_caps.add(cid)

    providers = doc.get("providers", [])
    seen_providers: set[str] = set()
    for prov in providers:
        pid = prov.get("provider_id")
        if pid in seen_providers:
            errs.append(f"duplicate_provider:{pid}")
        seen_providers.add(pid)
        if prov.get("kind") == "external" and prov.get("external_data_transfer_allowed") is True:
            errs.append(f"external_provider_transfer_not_allowed:{pid}")

    for ref_name in ("policy_ref", "loop_guard_ref"):
        ref = doc.get(ref_name)
        if isinstance(ref, dict):
            ok, reason = protocol_version_compatible(str(ref.get("protocol")), str(ref.get("version")))
            if not ok:
                errs.append(f"{reason}:{ref_name}")
    activity_ref = doc.get("activity_ref")
    if isinstance(activity_ref, dict):
        ok, reason = protocol_version_compatible(str(activity_ref.get("protocol")), str(activity_ref.get("version")))
        if not ok:
            errs.append(f"{reason}:activity_ref")
    return errs


def validate_manifest(doc: Any) -> list[str]:
    if not isinstance(doc, dict):
        return ["manifest_not_object"]
    schema = doc.get("schema")
    if isinstance(schema, str) and schema.startswith("vortek.manifest.") and schema != SCHEMA_MANIFEST_V1:
        return [f"manifest_schema_unsupported:{schema}"]
    errs = validate_against_schema(doc, SCHEMA_MANIFEST_V1)
    if errs:
        return errs
    return manifest_semantic_errors(doc)
