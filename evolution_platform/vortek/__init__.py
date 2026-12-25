"""Vortek Manifest & Action Foundation (CA01/CA02).

Interne Plattform-Bibliothek auf der Python-Standardbibliothek. Keine neuen
Abhaengigkeiten, keine dynamischen Plugins, keine Shell-Ausfuehrung und keine
oeffentliche Execute-Route.
"""

from __future__ import annotations

RUNTIME_VERSION = "0.1.0"
POLICY_VERSION = "0.1.0"

SCHEMA_MANIFEST_V1 = "vortek.manifest.v1"
SCHEMA_ACTION_V1 = "vortek.action.v1"
SCHEMA_ACTION_REGISTRY_V1 = "vortek.action-registry.v1"
SCHEMA_PERMISSION_V1 = "vortek.permission.v1"
SCHEMA_ACTIVITY_V1 = "vortek.activity-event.v1"
SCHEMA_LOOP_GUARD_V1 = "vortek.loop-guard.v1"

PROTOCOL_ACTION_V1 = "vortek.action.v1"
PROTOCOL_PERMISSION_V1 = "vortek.permission.v1"
PROTOCOL_ACTIVITY_V1 = "vortek.activity-event.v1"
PROTOCOL_LOOP_GUARD_V1 = "vortek.loop-guard.v1"

# Protokollversionen, die diese Runtime versteht. Exakte Version fuer 0.x;
# Major.Minor muss fuer 1.x passen.
SUPPORTED_PROTOCOL_VERSIONS = {
    "evolution.platform.v1": "1.0.0",
    "ferrum.integration.v1": "1.0.0",
    "evolution.memory.v1": "1.4.0",
    "vortek.action.v1": "0.1.0",
    "vortek.permission.v1": "0.1.0",
    "vortek.activity-event.v1": "0.1.0",
    "vortek.loop-guard.v1": "0.1.0",
}

EFFECT_CLASSES = ("read_only", "write", "system_change", "unknown")
EXECUTABLE_EFFECT_CLASSES = frozenset({"read_only"})
WRITE_EFFECT_CLASSES = frozenset({"write", "system_change", "unknown"})

AVAILABILITY_STATES = (
    "available",
    "initializing",
    "unsupported",
    "unavailable",
    "disabled",
    "denied",
    "stale",
)
