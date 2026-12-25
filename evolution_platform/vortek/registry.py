"""Manifest & Capability Registry (CA01-B) im bestehenden E07D-Prozess.

Deklaration (Manifest), installierter Handler, Konfiguration, Quellzustand und
Berechtigung werden getrennt fuehrt. Handler stammen ausschliesslich aus
vertrauenswuerdigem Code (BUILTIN_HANDLER_FACTORIES). Keine dynamischen Plugins,
keine Shell-Ausfuehrung. Schreibende Actions bleiben grundsaetzlich deaktiviert.
"""

from __future__ import annotations

import copy
import json
import threading
from dataclasses import dataclass
from datetime import datetime, timezone
from pathlib import Path
from typing import Any, Callable

from . import AVAILABILITY_STATES, RUNTIME_VERSION, SCHEMA_ACTION_REGISTRY_V1
from .contracts import (
    VORTEK_CONTRACTS_DIR,
    descriptor_sha256,
    parse_semver,
    validate_action_descriptor,
    validate_manifest,
)
from .handlers import make_builtin_handler_specs
from .integrity import (
    INTEGRITY_STATUS_UNVERIFIED,
    IntegrityError,
    VerifiedBundle,
    parse_strict_json_bytes,
    verify_registry_bundle,
)
from .policy import ROLE_ALLOWED_ACTIONS

DEFAULT_MANIFEST_PATH = VORTEK_CONTRACTS_DIR / "manifest.v1.json"
DEFAULT_CATALOG_PATH = VORTEK_CONTRACTS_DIR / "action_catalog.json"

# Tatsaechliche Core-Feldnamen aus core/src/data.rs (CA01: cpu.temp existiert nicht).
SENSOR_SUPPORT: dict[str, dict[str, Any]] = {
    "gpu.temp": {
        "state": "supported",
        "core_field": "gpu.temp",
        "source": "core/src/data.rs",
        "unit": "C",
    },
    "cpu.temp": {
        "state": "unsupported",
        "reason": "sensor_not_in_core_contract",
        "core_field": None,
        "source": "core/src/data.rs",
    },
}

SOURCE_STATES = ("available", "initializing", "stale", "unavailable")


class RegistryError(Exception):
    def __init__(self, code: str, detail: str = "") -> None:
        super().__init__(f"{code}:{detail}" if detail else code)
        self.code = code


@dataclass(frozen=True)
class RegistryConfig:
    enabled_actions: frozenset[str] = frozenset({"system.read_status"})
    source_state: str = "available"  # initializing | available | stale | unavailable
    max_snapshot_age_ms: int = 2000
    # Nur isolierte Tests: akzeptiert den expliziten Core-Testadapter als
    # Telemetriequelle. Produktion bleibt auf j04sig2-signed begrenzt.
    allow_test_telemetry_source: bool = False


def _clock_iso(clock: Callable[[], datetime]) -> str:
    return clock().strftime("%Y-%m-%dT%H:%M:%S.%f")[:-3] + "Z"


class CapabilityRegistry:
    def __init__(
        self,
        manifest_doc: dict[str, Any],
        catalog_doc: dict[str, Any],
        *,
        config: RegistryConfig | None = None,
        handler_specs: list[dict[str, Any]] | None = None,
        clock: Callable[[], datetime] | None = None,
        allow_builtin_handlers: bool = True,
    ) -> None:
        self._clock = clock or (lambda: datetime.now(timezone.utc))
        self._lock = threading.Lock()
        self._config = config or RegistryConfig()

        # --- Manifest ---
        if not isinstance(manifest_doc, dict):
            raise RegistryError("manifest_invalid", "not_object")
        errs = validate_manifest(manifest_doc)
        if errs:
            raise RegistryError(errs[0].split(":", 1)[0], ";".join(errs[:4]))
        min_runner = parse_semver(manifest_doc["compatibility"]["min_runner_version"])
        runtime = parse_semver(RUNTIME_VERSION)
        if min_runner is None or runtime is None or min_runner > runtime:
            raise RegistryError("manifest_runtime_incompatible", manifest_doc["compatibility"]["min_runner_version"])
        self._manifest = copy.deepcopy(manifest_doc)
        self.manifest_version = str(manifest_doc["manifest_version"])

        # --- Deskriptor-Katalog (vertrauenswuerdige lokale Datei) ---
        if not isinstance(catalog_doc, dict):
            raise RegistryError("descriptor_catalog_invalid", "not_object")
        cat_schema = catalog_doc.get("schema")
        if isinstance(cat_schema, str) and cat_schema.startswith("vortek.action-registry.") and cat_schema != SCHEMA_ACTION_REGISTRY_V1:
            raise RegistryError("descriptor_catalog_schema_unsupported", str(cat_schema))
        if cat_schema != SCHEMA_ACTION_REGISTRY_V1:
            raise RegistryError("descriptor_catalog_invalid", "schema")
        actions = catalog_doc.get("actions")
        if not isinstance(actions, list) or not actions:
            raise RegistryError("descriptor_catalog_invalid", "actions")
        self._descriptors: dict[tuple[str, str], dict[str, Any]] = {}
        self._descriptor_hashes: dict[tuple[str, str], str] = {}
        for desc in actions:
            derrs = validate_action_descriptor(desc)
            if derrs:
                raise RegistryError(derrs[0].split(":", 1)[0], ";".join(derrs[:4]))
            key = (desc["action_id"], desc["version"])
            if key in self._descriptors:
                raise RegistryError("descriptor_duplicate", f"{key[0]}@{key[1]}")
            self._descriptors[key] = copy.deepcopy(desc)
            self._descriptor_hashes[key] = descriptor_sha256(desc)

        # --- Manifest-zu-Deskriptor-Konsistenz ---
        self._capabilities: dict[str, dict[str, Any]] = {}
        for cap in manifest_doc["capabilities"]:
            cid = cap["capability_id"]
            if cid in self._capabilities:
                raise RegistryError("manifest_duplicate_id", cid)
            ref = cap.get("action_ref")
            if isinstance(ref, dict):
                key = (ref["action_id"], ref["version"])
                if key not in self._descriptors:
                    raise RegistryError("capability_action_ref_unknown", f"{cid}:{key[0]}@{key[1]}")
                if cap["risk_tier"] != self._descriptors[key]["risk_tier"]:
                    raise RegistryError("risk_tier_mismatch", cid)
            self._capabilities[cid] = copy.deepcopy(cap)

        # --- Handler-Registrierung (nur explizit uebergebene oder eingebaute) ---
        specs = handler_specs
        if specs is None and allow_builtin_handlers:
            specs = make_builtin_handler_specs(
                self._descriptors,
                allow_test_telemetry_source=self._config.allow_test_telemetry_source,
            )
        self._handlers: dict[tuple[str, str], dict[str, Any]] = {}
        for spec in specs or []:
            if not isinstance(spec, dict):
                raise RegistryError("handler_ref_invalid", "not_object")
            action_id = spec.get("action_id")
            version = spec.get("version")
            dsha = spec.get("descriptor_sha256")
            handler = spec.get("handler")
            if not isinstance(action_id, str) or not isinstance(version, str) or not callable(handler):
                raise RegistryError("handler_ref_invalid", "missing_fields")
            key = (action_id, version)
            if key not in self._descriptors:
                raise RegistryError("handler_ref_invalid", f"unknown_action:{action_id}@{version}")
            if dsha != self._descriptor_hashes[key]:
                raise RegistryError("handler_ref_invalid", f"descriptor_hash_mismatch:{action_id}@{version}")
            if key in self._handlers:
                raise RegistryError("handler_ref_invalid", f"duplicate_handler:{action_id}@{version}")
            self._handlers[key] = {"action_id": action_id, "version": version, "descriptor_sha256": dsha, "handler": handler}

        # --- Konfiguration ---
        if not isinstance(self._config.enabled_actions, frozenset) or not all(
            isinstance(a, str) for a in self._config.enabled_actions
        ):
            raise RegistryError("config_invalid", "enabled_actions")
        known_action_ids = {aid for aid, _ in self._descriptors}
        for aid in self._config.enabled_actions:
            if aid not in known_action_ids:
                raise RegistryError("config_action_unknown", aid)
        if self._config.source_state not in SOURCE_STATES:
            raise RegistryError("config_invalid", "source_state")
        if not isinstance(self._config.max_snapshot_age_ms, int) or self._config.max_snapshot_age_ms < 1:
            raise RegistryError("config_invalid", "max_snapshot_age_ms")
        if not isinstance(self._config.allow_test_telemetry_source, bool):
            raise RegistryError("config_invalid", "allow_test_telemetry_source")
        self._source_state = self._config.source_state
        # Schreibende Actions sind in CA01 unveraenderlich deaktiviert.
        self._writes_enabled = False
        # AD04: Integritaetsstatus ist sichtbar; direkte Konstruktion (Tests)
        # bleibt "unverified", build_default_registry setzt den verifizierten Status.
        self.integrity_status = INTEGRITY_STATUS_UNVERIFIED
        self.integrity_info: dict[str, Any] = {
            "status": INTEGRITY_STATUS_UNVERIFIED,
            "mode": None,
        }

    # ------------------------------------------------------------------ lookup
    def get_descriptor(self, action_id: str, version: str | None = None) -> dict[str, Any] | None:
        if version is not None:
            key = (action_id, version)
            if key not in self._descriptors:
                return None
            return {
                "descriptor": copy.deepcopy(self._descriptors[key]),
                "sha256": self._descriptor_hashes[key],
            }
        matches = [k for k in self._descriptors if k[0] == action_id]
        if len(matches) != 1:
            return None
        key = matches[0]
        return {"descriptor": copy.deepcopy(self._descriptors[key]), "sha256": self._descriptor_hashes[key]}

    def action_known(self, action_id: str) -> bool:
        return any(aid == action_id for aid, _ in self._descriptors)

    def get_handler(self, action_id: str, version: str) -> dict[str, Any] | None:
        spec = self._handlers.get((action_id, version))
        return dict(spec) if spec else None

    def installed_handlers(self) -> list[dict[str, str]]:
        return [
            {
                "action_id": spec["action_id"],
                "version": spec["version"],
                "descriptor_sha256": spec["descriptor_sha256"],
            }
            for _key, spec in sorted(self._handlers.items())
        ]

    def report_source_state(self, state: str) -> None:
        if state not in SOURCE_STATES:
            raise RegistryError("config_invalid", "source_state")
        with self._lock:
            self._source_state = state

    def sensor_support(self) -> dict[str, dict[str, Any]]:
        return copy.deepcopy(SENSOR_SUPPORT)

    def max_age_ms_for(self, action_id: str, version: str | None = None) -> int:
        cap = self._capabilities.get(action_id)
        cap_age = self._config.max_snapshot_age_ms
        if cap and isinstance(cap.get("runtime_availability"), dict):
            limit = cap["runtime_availability"].get("max_age_ms")
            if isinstance(limit, int) and limit > 0:
                cap_age = min(cap_age, limit)
        return cap_age

    # -------------------------------------------------------------------- views
    def _view_locked(self, capability_id: str, role: str | None) -> dict[str, Any]:
        cap = self._capabilities[capability_id]
        ref = cap.get("action_ref") if isinstance(cap.get("action_ref"), dict) else {}
        action_id = ref.get("action_id")
        version = ref.get("version")
        key = (action_id, version)
        desc_entry = self._descriptors.get(key)
        effect_class = desc_entry["effect_class"] if desc_entry else "unknown"
        handler_installed = key in self._handlers
        configured = capability_id in self._config.enabled_actions
        allowed_roles = sorted(
            r for r, actions in ROLE_ALLOWED_ACTIONS.items() if action_id in actions
        )
        unsupported_sensors = sorted(
            p["ref"]
            for p in cap.get("prerequisites", [])
            if p.get("type") == "sensor" and SENSOR_SUPPORT.get(p.get("ref"), {}).get("state") == "unsupported"
        )
        required_unsupported = any(
            p.get("type") == "sensor"
            and p.get("required") is True
            and SENSOR_SUPPORT.get(p.get("ref"), {}).get("state") == "unsupported"
            for p in cap.get("prerequisites", [])
        )

        if self._source_state == "initializing":
            state, reason = "initializing", "source_initializing"
        elif self._source_state == "stale":
            state, reason = "stale", "state_stale"
        elif self._source_state == "unavailable":
            state, reason = "unavailable", "source_unavailable"
        elif required_unsupported:
            state, reason = "unsupported", "sensor_unsupported"
        elif desc_entry is None:
            state, reason = "unavailable", "descriptor_missing"
        elif not handler_installed:
            state, reason = "unavailable", "handler_not_installed"
        elif not configured:
            state, reason = "disabled", "action_disabled"
        elif effect_class != "read_only":
            disable_reason = {
                "write": "write_action_disabled",
                "system_change": "system_change_action_disabled",
                "unknown": "unknown_effect_disabled",
            }.get(effect_class, "action_disabled")
            state, reason = "disabled", disable_reason
        elif not allowed_roles:
            state, reason = "denied", "no_role_allowed"
        elif role is not None and role not in allowed_roles:
            state, reason = "denied", "permission_denied"
        else:
            state, reason = "available", None
        assert state in AVAILABILITY_STATES
        return {
            "capability_id": capability_id,
            "version": cap["version"],
            "action_id": action_id,
            "action_version": version,
            "effect_class": effect_class,
            "risk_tier": cap["risk_tier"],
            "declared": True,
            "compatible": True,
            "installed_handler": handler_installed,
            "configured": configured,
            "permission": {
                "policy_ready": True,
                "policy_profile": "default_deny",
                "allowed_roles": allowed_roles,
                "role_checked": role,
            },
            "available": state == "available",
            "state": state,
            "reason": reason,
            "unsupported_sensors": unsupported_sensors,
            "checked_at_utc": _clock_iso(self._clock),
        }

    def capability_view(self, capability_id: str, role: str | None = None) -> dict[str, Any]:
        if capability_id not in self._capabilities:
            raise RegistryError("capability_unknown", capability_id)
        with self._lock:
            return self._view_locked(capability_id, role)

    def all_views(self, role: str | None = None) -> list[dict[str, Any]]:
        with self._lock:
            return [self._view_locked(cid, role) for cid in sorted(self._capabilities)]

    def execution_view(self, action_id: str, version: str, role: str | None = None) -> dict[str, Any]:
        view = self.capability_view(action_id, role=role)
        if view["action_version"] != version:
            return {
                **view,
                "available": False,
                "state": "unavailable",
                "reason": "action_version_mismatch",
            }
        return view

    def summary(self) -> dict[str, Any]:
        return {
            "runtime_version": RUNTIME_VERSION,
            "schema": self._manifest["schema"],
            "manifest_version": self.manifest_version,
            "profile": self._manifest.get("policy_ref", {}).get("profile"),
            "integrity": copy.deepcopy(self.integrity_info),
            "installed_handlers": self.installed_handlers(),
            "writes_enabled": self._writes_enabled,
            "capabilities": self.all_views(),
            "sensors": self.sensor_support(),
        }


def _strict_read_documents(
    manifest_path: Path | None, catalog_path: Path | None
) -> tuple[dict[str, Any], dict[str, Any]]:
    """Strikter JSON-Loader (Duplikat-, Groessen-, Tiefenpruefung) einmalig."""
    mpath = Path(manifest_path) if manifest_path is not None else DEFAULT_MANIFEST_PATH
    cpath = Path(catalog_path) if catalog_path is not None else DEFAULT_CATALOG_PATH
    try:
        manifest_raw = mpath.read_bytes()
    except Exception as exc:
        raise RegistryError("manifest_invalid_json", str(exc)[:120]) from exc
    try:
        manifest_doc = parse_strict_json_bytes(manifest_raw, label="manifest")
    except IntegrityError as exc:
        raise RegistryError("manifest_invalid_json", exc.detail[:120]) from exc
    try:
        catalog_raw = cpath.read_bytes()
    except Exception as exc:
        raise RegistryError("descriptor_catalog_invalid_json", str(exc)[:120]) from exc
    try:
        catalog_doc = parse_strict_json_bytes(catalog_raw, label="catalog")
    except IntegrityError as exc:
        raise RegistryError("descriptor_catalog_invalid_json", exc.detail[:120]) from exc
    return manifest_doc, catalog_doc


def load_registry_documents(
    manifest_path: Path | None = None, catalog_path: Path | None = None
) -> tuple[dict[str, Any], dict[str, Any]]:
    return _strict_read_documents(manifest_path, catalog_path)


def load_registry_bundle(
    *,
    manifest_path: Path | None = None,
    catalog_path: Path | None = None,
    envelope_path: Path | str | None = None,
    integrity_mode: str | None = None,
    trust_store_path: Path | str | None = None,
    trust_state_path: Path | str | None = None,
    now: datetime | None = None,
    audit_log: Any = None,
    commit_state: bool = True,
    precommit_validator: Callable[[dict[str, Any], dict[str, Any]], None] | None = None,
) -> VerifiedBundle:
    """AD04: verifiziert Manifest + Katalog und liefert die Speicherkopie."""
    try:
        return verify_registry_bundle(
            manifest_path=manifest_path,
            catalog_path=catalog_path,
            envelope_path=envelope_path,
            mode=integrity_mode,
            trust_store_path=trust_store_path,
            trust_state_path=trust_state_path,
            now=now,
            audit_log=audit_log,
            commit_state=commit_state,
            precommit_validator=precommit_validator,
        )
    except IntegrityError as exc:
        raise RegistryError(exc.code, exc.detail) from exc


def build_default_registry(
    *,
    clock: Callable[[], datetime] | None = None,
    max_snapshot_age_ms: int = 2000,
    config: RegistryConfig | None = None,
    manifest_path: Path | None = None,
    catalog_path: Path | None = None,
    envelope_path: Path | str | None = None,
    integrity_mode: str | None = None,
    trust_store_path: Path | str | None = None,
    trust_state_path: Path | str | None = None,
    now: datetime | None = None,
    audit_log: Any = None,
    integrity_commit_state: bool = True,
) -> CapabilityRegistry:
    """Standard ist der Produktionsmodus (fail-closed).

    `development_unsigned` muss explizit uebergeben oder per
    VORTEK_INTEGRITY_MODE gesetzt werden; es gibt keinen stillen Rueckfall.
    """
    cfg = config or RegistryConfig(max_snapshot_age_ms=max_snapshot_age_ms)

    def _precommit_registry_check(manifest_doc: dict[str, Any], catalog_doc: dict[str, Any]) -> None:
        """Prueft die vollstaendige Registry-Initialisierung vor dem
        verbindlichen Trust-State-Commit (alle Init-Fehler, nicht nur die
        Runtime-Version, duerfen die Anti-Rollback-Generation nicht erhoehen)."""
        try:
            CapabilityRegistry(manifest_doc, catalog_doc, config=cfg, clock=clock)
        except RegistryError as exc:
            if exc.code == "manifest_runtime_incompatible":
                raise IntegrityError("integrity_runtime_incompatible", str(exc)[:120]) from exc
            raise IntegrityError("integrity_registry_init_failed", str(exc)[:120]) from exc

    try:
        bundle = load_registry_bundle(
            manifest_path=manifest_path,
            catalog_path=catalog_path,
            envelope_path=envelope_path,
            integrity_mode=integrity_mode,
            trust_store_path=trust_store_path,
            trust_state_path=trust_state_path,
            now=now,
            audit_log=audit_log,
            commit_state=integrity_commit_state,
            precommit_validator=_precommit_registry_check,
        )
    except RegistryError:
        raise
    # Verifizierte Speicherkopie direkt an die Registry; kein erneutes Lesen.
    reg = CapabilityRegistry(bundle.manifest_doc, bundle.catalog_doc, config=cfg, clock=clock)
    reg.integrity_status = bundle.integrity_status
    reg.integrity_info = bundle.summary()
    return reg
