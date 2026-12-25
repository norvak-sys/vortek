"""Policy Foundation (CA02): Default Deny, explizite Rollen-Allowlists.

Die Policy liest Autorisierung ausschliesslich aus einem vertrauenswuerdigen
PrincipalContext, den der Servercode erzeugt und die Auth-Schicht prueft.
Felder aus ActionRequest (requester/trace) werden nie als Autorisierung genutzt.

CA02-Rollen: owner, observer, service, anonymous. Keine Vererbung, keine
Wildcards. `local_readonly` bleibt als interner CA01-Kompatibilitaetskontext
bestehen und ist nur fuer den internen Server-/Testpfad vorgesehen.
"""

from __future__ import annotations

import secrets
from dataclasses import dataclass
from datetime import datetime, timezone
from typing import Any

from . import POLICY_VERSION
from .contracts import utc_after

POLICY_DECISION_TTL_SECONDS = 5

TRUSTED_ROLES = ("owner", "observer", "service", "anonymous", "lifecycle_operator")
LEGACY_INTERNAL_ROLE = "local_readonly"

# Explizite Rollen -> erlaubte Actions. Unbekannte Rollen sind verboten.
# Keine Vererbung, keine Wildcards, keine pauschalen Owner-Rechte.
ROLE_ALLOWED_ACTIONS: dict[str, frozenset[str]] = {
    "owner": frozenset({"system.read_status"}),
    "observer": frozenset({"system.read_status"}),
    "service": frozenset(),
    "anonymous": frozenset(),
    "lifecycle_operator": frozenset(),  # CA07-G1-C: nur T4/Seal, keine Actions
    "local_readonly": frozenset({"system.read_status"}),
}


@dataclass(frozen=True)
class PrincipalContext:
    actor: str
    role: str
    session_id: str
    device_id: str
    component: str
    trust_zone: str
    principal_id: str = ""
    credential_id: str = ""
    auth_method: str = "internal_context"
    issued_at_utc: str | None = None
    expires_at_utc: str | None = None


class PolicyEngine:
    def __init__(self, profile: str = "default_deny", policy_version: str = POLICY_VERSION) -> None:
        self.profile = profile
        self.policy_version = policy_version
        self._now = lambda: datetime.now(timezone.utc)

    def allowed_actions(self, role: str) -> frozenset[str]:
        return ROLE_ALLOWED_ACTIONS.get(role, frozenset())

    def roles_for_action(self, action_id: str) -> list[str]:
        return sorted(role for role, actions in ROLE_ALLOWED_ACTIONS.items() if action_id in actions)

    def decide(
        self,
        principal: Any,
        request_doc: dict[str, Any],
        descriptor: dict[str, Any] | None,
        *,
        now: datetime | None = None,
    ) -> dict[str, Any]:
        at = now or self._now()
        decision_id = "dec_" + secrets.token_hex(8)
        request_id = request_doc.get("request_id") if isinstance(request_doc, dict) else None
        if not isinstance(request_id, str):
            request_id = "req_" + "0" * 16
        action_id = request_doc.get("action_id") if isinstance(request_doc, dict) else None
        action_version = request_doc.get("action_version") if isinstance(request_doc, dict) else None
        parameters = request_doc.get("parameters") if isinstance(request_doc, dict) else None

        base: dict[str, Any] = {
            "schema": "vortek.permission.v1",
            "document_type": "permission_decision",
            "decision_id": decision_id,
            "request_id": request_id,
            "policy_version": self.policy_version,
            "decided_at_utc": utc_after(at, 0),
        }

        def deny(code: str) -> dict[str, Any]:
            return {**base, "decision": "deny", "reason_codes": [code]}

        if not isinstance(principal, PrincipalContext):
            return deny("identity_missing")
        if not principal.role or principal.role not in ROLE_ALLOWED_ACTIONS:
            return deny("role_unknown")
        if descriptor is None or not isinstance(action_id, str):
            return deny("action_unknown")
        if action_id != descriptor.get("action_id"):
            return deny("action_unknown")
        if not isinstance(parameters, dict) or parameters != {}:
            return deny("invalid_parameters")
        if action_id != request_doc.get("action_id"):
            return deny("action_unknown")
        if action_version != descriptor.get("version"):
            return deny("action_version_mismatch")
        effect_class = descriptor.get("effect_class")
        if effect_class == "read_only":
            pass
        elif effect_class == "write":
            return deny("write_action_disabled")
        elif effect_class == "system_change":
            return deny("system_change_disabled")
        else:
            return deny("unknown_effect_denied")
        if descriptor.get("risk_tier") != 0:
            return deny("risk_tier_denied")
        if action_id not in ROLE_ALLOWED_ACTIONS[principal.role]:
            return deny("permission_denied")
        if principal.trust_zone != "local_process":
            return deny("trust_zone_denied")

        return {
            **base,
            "decision": "allow",
            "reason_codes": ["role_allowed", "read_only_allowlisted"],
            "expires_at_utc": utc_after(at, POLICY_DECISION_TTL_SECONDS),
            "obligations": ["local_only", "single_use", "audit_required"],
        }
