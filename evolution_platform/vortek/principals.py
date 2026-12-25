"""Trusted Principal Architecture (CA02 Phase 1 / B-01).

Serverseitige Erzeugung und Pruefung von Principal-Identitaeten. Credentials
sind pro Principal getrennt, werden nur als Hash gespeichert, sind widerrufbar
und an Session/Device gebunden. Keine Berechtigung aus Request-Feldern, Trace,
LLM, Voice oder dem geteilten Plattform-Bearer-Token.
"""

from __future__ import annotations

import hashlib
import re
import secrets
from dataclasses import dataclass
from datetime import datetime, timezone
from typing import Any

from .contracts import utc_after
from .policy import (
    LEGACY_INTERNAL_ROLE,
    PrincipalContext,
    TRUSTED_ROLES,
)

CREDENTIAL_PREFIX = "vpc_"
CREDENTIAL_ID_RE = re.compile(r"^crd_[0-9a-f]{8,32}$")
PRINCIPAL_ID_RE = re.compile(r"^prn_[0-9a-f]{8,32}$")
SESSION_ID_RE = re.compile(r"^ses_[0-9a-f]{8,32}$")
ROLE_RE = re.compile(r"^[a-z][a-z0-9_]{2,31}$")


class AuthError(Exception):
    def __init__(self, code: str, detail: str = "") -> None:
        super().__init__(f"{code}:{detail}" if detail else code)
        self.code = code
        self.detail = detail


@dataclass
class _CredentialRecord:
    credential_id: str
    principal_id: str
    actor: str
    role: str
    session_id: str
    device_id: str
    component: str
    trust_zone: str
    credential_hash: str
    issued_at_utc: str
    expires_at_utc: str
    revoked_at_utc: str | None = None
    revoke_reason: str | None = None


def _iso(now: datetime) -> str:
    return now.strftime("%Y-%m-%dT%H:%M:%S.%f")[:-3] + "Z"


def _hash_secret(secret: str) -> str:
    return hashlib.sha256(secret.encode("utf-8")).hexdigest()


class TrustedPrincipalService:
    """In-Memory-Credential-Store des vertrauenswuerdigen Servercodes.

    Es werden keine Klartext-Credentials gespeichert. Der Servercode ist die
    einzige Stelle, die Credentials ausgibt und Principal-Kontexte erzeugt.
    """

    def __init__(self, *, clock=None, allow_legacy_internal: bool = False) -> None:
        self._clock = clock or (lambda: datetime.now(timezone.utc))
        self._allow_legacy_internal = bool(allow_legacy_internal)
        self._records: dict[str, _CredentialRecord] = {}
        self._lock = None
        import threading

        self._lock = threading.Lock()

    # ---------------------------------------------------------------- issue
    def issue_credential(
        self,
        *,
        actor: str,
        role: str,
        session_id: str,
        device_id: str,
        component: str = "platform-runtime",
        trust_zone: str = "local_process",
        ttl_seconds: int = 300,
        principal_id: str | None = None,
    ) -> tuple[str, PrincipalContext]:
        if role not in TRUSTED_ROLES:
            raise AuthError("role_unknown", str(role))
        if not isinstance(actor, str) or not (1 <= len(actor) <= 64):
            raise AuthError("principal_invalid", "actor")
        if not isinstance(session_id, str) or not SESSION_ID_RE.match(session_id):
            raise AuthError("session_invalid", "session_id")
        if not isinstance(device_id, str) or not (1 <= len(device_id) <= 80):
            raise AuthError("device_invalid", "device_id")
        if not isinstance(component, str) or not (1 <= len(component) <= 80):
            raise AuthError("component_invalid", "component")
        if trust_zone not in ("local_process", "remote_device"):
            raise AuthError("trust_zone_invalid", str(trust_zone))
        if not isinstance(ttl_seconds, int) or isinstance(ttl_seconds, bool) or not (1 <= ttl_seconds <= 86400):
            raise AuthError("ttl_invalid", str(ttl_seconds))

        now = self._clock()
        pid = principal_id or ("prn_" + secrets.token_hex(8))
        if not PRINCIPAL_ID_RE.match(pid):
            raise AuthError("principal_invalid", pid)
        cid = "crd_" + secrets.token_hex(8)
        secret = CREDENTIAL_PREFIX + cid[4:] + "_" + secrets.token_urlsafe(24)
        issued = _iso(now)
        expires = utc_after(now, ttl_seconds)
        record = _CredentialRecord(
            credential_id=cid,
            principal_id=pid,
            actor=actor,
            role=role,
            session_id=session_id,
            device_id=device_id,
            component=component,
            trust_zone=trust_zone,
            credential_hash=_hash_secret(secret),
            issued_at_utc=issued,
            expires_at_utc=expires,
        )
        with self._lock:
            self._records[cid] = record
        ctx = PrincipalContext(
            actor=actor,
            role=role,
            session_id=session_id,
            device_id=device_id,
            component=component,
            trust_zone=trust_zone,
            principal_id=pid,
            credential_id=cid,
            auth_method="server_credential",
            issued_at_utc=issued,
            expires_at_utc=expires,
        )
        return secret, ctx

    # -------------------------------------------------------------- revoke
    def revoke_credential(self, credential_id: str, *, reason: str = "revoked") -> bool:
        with self._lock:
            rec = self._records.get(credential_id)
            if rec is None or rec.revoked_at_utc is not None:
                return False
            rec.revoked_at_utc = _iso(self._clock())
            rec.revoke_reason = str(reason)[:80]
            return True

    def revoke_principal(self, principal_id: str, *, reason: str = "principal_revoked") -> int:
        count = 0
        with self._lock:
            for rec in self._records.values():
                if rec.principal_id == principal_id and rec.revoked_at_utc is None:
                    rec.revoked_at_utc = _iso(self._clock())
                    rec.revoke_reason = str(reason)[:80]
                    count += 1
        return count

    def revoke_session(self, session_id: str, *, reason: str = "session_revoked") -> int:
        count = 0
        with self._lock:
            for rec in self._records.values():
                if rec.session_id == session_id and rec.revoked_at_utc is None:
                    rec.revoked_at_utc = _iso(self._clock())
                    rec.revoke_reason = str(reason)[:80]
                    count += 1
        return count

    # ---------------------------------------------------------- authenticate
    def _check_record(self, rec: _CredentialRecord, now: datetime) -> None:
        if rec.revoked_at_utc is not None:
            raise AuthError("credential_revoked", rec.revoke_reason or "revoked")
        try:
            exp = datetime.strptime(rec.expires_at_utc, "%Y-%m-%dT%H:%M:%S.%fZ").replace(tzinfo=timezone.utc)
        except ValueError as exc:
            raise AuthError("credential_invalid", "expiry_format") from exc
        if now >= exp:
            raise AuthError("credential_expired", rec.credential_id)

    def authenticate(
        self,
        credential_secret: Any,
        *,
        session_id: Any,
        device_id: Any,
        now: datetime | None = None,
    ) -> PrincipalContext:
        """Prueft ein Credential und liefert den serverseitigen Principal."""
        if not isinstance(credential_secret, str) or not credential_secret:
            raise AuthError("identity_missing", "credential_missing")
        if not credential_secret.startswith(CREDENTIAL_PREFIX):
            raise AuthError("invalid_credential", "prefix")
        rest = credential_secret[len(CREDENTIAL_PREFIX):]
        if "_" not in rest:
            raise AuthError("invalid_credential", "format")
        cid_part, _secret_part = rest.split("_", 1)
        cid = "crd_" + cid_part
        if not CREDENTIAL_ID_RE.match(cid):
            raise AuthError("invalid_credential", "id")
        with self._lock:
            rec = self._records.get(cid)
            if rec is None:
                raise AuthError("invalid_credential", "unknown")
            if not secrets.compare_digest(_hash_secret(credential_secret), rec.credential_hash):
                raise AuthError("invalid_credential", "hash")
            at = now or self._clock()
            self._check_record(rec, at)
            if session_id != rec.session_id:
                raise AuthError("session_mismatch", "session")
            if device_id != rec.device_id:
                raise AuthError("device_mismatch", "device")
            if rec.role not in TRUSTED_ROLES:
                raise AuthError("role_unknown", rec.role)
            return PrincipalContext(
                actor=rec.actor,
                role=rec.role,
                session_id=rec.session_id,
                device_id=rec.device_id,
                component=rec.component,
                trust_zone=rec.trust_zone,
                principal_id=rec.principal_id,
                credential_id=rec.credential_id,
                auth_method="server_credential",
                issued_at_utc=rec.issued_at_utc,
                expires_at_utc=rec.expires_at_utc,
            )

    # --------------------------------------------------------------- verify
    def validate_context(self, principal: Any, *, now: datetime | None = None) -> PrincipalContext:
        """Prueft einen Principal-Kontext unmittelbar vor der Nutzung."""
        if not isinstance(principal, PrincipalContext):
            raise AuthError("identity_missing", "not_principal")
        at = now or self._clock()
        if (
            self._allow_legacy_internal
            and principal.role == LEGACY_INTERNAL_ROLE
            and not principal.credential_id
            and principal.trust_zone == "local_process"
            and principal.component == "platform-runtime"
            and principal.auth_method == "internal_context"
        ):
            # CA01-Kompatibilitaet nur bei expliziter Entwicklungs-/Testkonfiguration; nie HTTP.
            return principal
        if not principal.credential_id or not CREDENTIAL_ID_RE.match(principal.credential_id):
            raise AuthError("identity_missing", "credential_not_bound")
        with self._lock:
            rec = self._records.get(principal.credential_id)
            if rec is None:
                raise AuthError("invalid_credential", "unknown")
            self._check_record(rec, at)
            if (
                principal.principal_id != rec.principal_id
                or principal.role != rec.role
                or principal.actor != rec.actor
                or principal.session_id != rec.session_id
                or principal.device_id != rec.device_id
                or principal.component != rec.component
                or principal.trust_zone != rec.trust_zone
                or principal.auth_method != "server_credential"
            ):
                raise AuthError("identity_mismatch", "principal_binding")
            if principal.expires_at_utc != rec.expires_at_utc:
                raise AuthError("identity_mismatch", "expiry_binding")
            return principal

    # --------------------------------------------------------------- views
    def credential_summary(self) -> list[dict[str, Any]]:
        """Redigierte Uebersicht ohne Hashes, Secrets oder Credential-Werte."""
        with self._lock:
            return [
                {
                    "credential_id": rec.credential_id,
                    "principal_id": rec.principal_id,
                    "role": rec.role,
                    "session_id": rec.session_id,
                    "device_id": rec.device_id,
                    "component": rec.component,
                    "trust_zone": rec.trust_zone,
                    "issued_at_utc": rec.issued_at_utc,
                    "expires_at_utc": rec.expires_at_utc,
                    "revoked": rec.revoked_at_utc is not None,
                }
                for rec in sorted(self._records.values(), key=lambda r: r.credential_id)
            ]
