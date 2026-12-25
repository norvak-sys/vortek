"""Spezifikation und isolierte Referenzlogik fuer Freigabe-Challenges (CA01).

CA01 implementiert KEINE produktive Schreibfreigabe. Dieses Modul beschreibt
und testet nur Digest-Bindung, Ablauf, Einmaligkeit und atomaren Verbrauch.
Es ist nicht an die Action Engine oder an HTTP-Routen angeschlossen.
"""

from __future__ import annotations

import secrets
import threading
from datetime import datetime, timezone
from typing import Any

from .contracts import canonical_sha256, parameter_digest, parse_iso_utc, utc_after

CHALLENGE_TTL_SECONDS = 120
BINDING_FIELDS = (
    "action_id",
    "action_version",
    "descriptor_sha256",
    "parameter_digest",
    "session_id",
    "device_id",
    "manifest_version",
    "policy_version",
    "expires_at_utc",
)


def compute_binding_digest(
    *,
    action_id: str,
    action_version: str,
    descriptor_sha256: str,
    parameters: dict[str, Any],
    session_id: str,
    device_id: str,
    manifest_version: str,
    policy_version: str,
    expires_at_utc: str,
) -> str:
    """SHA-256 ueber kanonisches JSON aller gebundenen Freigabefelder."""
    bound = {
        "action_id": action_id,
        "action_version": action_version,
        "descriptor_sha256": descriptor_sha256,
        "parameter_digest": parameter_digest(parameters),
        "session_id": session_id,
        "device_id": device_id,
        "manifest_version": manifest_version,
        "policy_version": policy_version,
        "expires_at_utc": expires_at_utc,
    }
    return canonical_sha256(bound)


class ApprovalChallengeStore:
    """In-Memory-Referenz fuer einmalige Challenges. Nicht produktiv verdrahtet."""

    def __init__(self, clock=None) -> None:
        self._clock = clock or (lambda: datetime.now(timezone.utc))
        self._lock = threading.Lock()
        self._challenges: dict[str, dict[str, Any]] = {}

    def issue(
        self,
        *,
        action_id: str,
        action_version: str,
        descriptor_sha256: str,
        parameters: dict[str, Any],
        session_id: str,
        device_id: str,
        manifest_version: str,
        policy_version: str,
        allowed_approver: str = "local_user",
        ttl_seconds: int = CHALLENGE_TTL_SECONDS,
    ) -> dict[str, Any]:
        now = self._clock()
        expires_at = utc_after(now, ttl_seconds)
        challenge_id = "chl_" + secrets.token_hex(8)
        binding = compute_binding_digest(
            action_id=action_id,
            action_version=action_version,
            descriptor_sha256=descriptor_sha256,
            parameters=parameters,
            session_id=session_id,
            device_id=device_id,
            manifest_version=manifest_version,
            policy_version=policy_version,
            expires_at_utc=expires_at,
        )
        challenge = {
            "challenge_id": challenge_id,
            "binding_digest": binding,
            "expires_at_utc": expires_at,
            "allowed_approver": allowed_approver,
            "single_use": True,
            "max_uses": 1,
        }
        with self._lock:
            self._challenges[challenge_id] = {
                **challenge,
                "consumed_at_utc": None,
                "session_id": session_id,
                "device_id": device_id,
                "action_id": action_id,
                "action_version": action_version,
                "descriptor_sha256": descriptor_sha256,
                "parameter_digest": parameter_digest(parameters),
                "policy_version": policy_version,
            }
        return dict(challenge)

    def consume(self, challenge_id: str, binding_digest: str) -> dict[str, Any]:
        """Atomarer Einmalverbrauch. Zweiter Aufruf liefert approval_reused."""
        now = self._clock()
        with self._lock:
            entry = self._challenges.get(challenge_id)
            if entry is None:
                return {"ok": False, "error": "approval_unknown"}
            if entry["consumed_at_utc"] is not None:
                return {"ok": False, "error": "approval_reused"}
            if now >= parse_iso_utc(entry["expires_at_utc"]):
                return {"ok": False, "error": "approval_expired"}
            if not secrets.compare_digest(entry["binding_digest"], binding_digest):
                return {"ok": False, "error": "approval_binding_mismatch"}
            entry["consumed_at_utc"] = now.strftime("%Y-%m-%dT%H:%M:%S.%f")[:-3] + "Z"
            return {"ok": True, "challenge_id": challenge_id, "consumed_at_utc": entry["consumed_at_utc"]}

    def invalidate_all(self) -> int:
        """Neustart-Semantik: ungenutzte Challenges werden ungueltig."""
        with self._lock:
            count = len(self._challenges)
            self._challenges.clear()
            return count
