"""Universal Memory Engine (Operation Evolution – E07A + E07B + E07C + E07D).

Persistentes, verschlüsseltes (SQLCipher 4 + Windows DPAPI), bi-temporales Gedächtnis
mit semantischer Retrieval-Intelligenz (verschlüsselte Vektoren + hybrides RRF),
adaptivem Query-Routing, Multi-Fact-Kombination, 7-Flächen Privacy Firewall,
Conflict Resolution, kontrollierter Legacy-Migration und autonomer Extraktion.
"""

from __future__ import annotations

MEMORY_PROTO = "evolution.memory.v1"
MEMORY_VERSION = "0.7.5-e07d-hf02"
MEMORY_SCHEMA_VERSION = 4
DEFAULT_MEMORY_PORT = 19891

__all__ = [
    "MEMORY_PROTO",
    "MEMORY_VERSION",
    "MEMORY_SCHEMA_VERSION",
    "DEFAULT_MEMORY_PORT",
]
