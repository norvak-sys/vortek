"""AD04 - Signed Manifest & Action Catalog Integrity.

Bindet Manifest und Action-Katalog gemeinsam ueber ein versioniertes
Signatur-Envelope (`vortek.signature-envelope.v1`), Ed25519, SHA-256 und
RFC-8785 (JCS). Vertrauensanker liegen ausschliesslich in einem Trust-Store
ausserhalb des Repositorys, der Anti-Rollback-Zustand in einem separaten,
DPAPI-geschuetzten Trust-State im selben geschuetzten Verzeichnis.

Betriebsmodi:
- `production` (Default, fail-closed): vollstaendige Signatur-, Trust-Store-,
  Trust-State- und Schema-/Semantikpruefung.
- `development_unsigned`: nur explizit, sichtbar (`development_unsigned`),
  keine Signaturpruefung, aber gleiche strikte JSON-/Schema-/Semantikpruefung.

Kryptografie wird nicht selbst implementiert: Ed25519 kommt aus `cryptography`,
JCS aus `rfc8785` (beide lazy importiert, damit der Development-Modus und die
Baseline-Tests ohne die Krypto-Pakete laufen koennen). Fehlt ein Paket im
Produktionsmodus, wird fail-closed abgelehnt.

DPAPI/ACL schuetzen gegen andere Windows-Nutzer, nicht gegen beliebigen Code
desselben Windows-Nutzers.
"""

from __future__ import annotations

import base64
import contextlib
import copy
import hashlib
import json
import os
import subprocess
import threading
import time
from dataclasses import dataclass
from datetime import datetime, timezone
from pathlib import Path
from typing import Any, Callable, Iterator

from . import RUNTIME_VERSION, SCHEMA_ACTION_REGISTRY_V1
from .contracts import (
    ISO_UTC_RE,
    SHA256_RE,
    SEMVER_RE,
    VORTEK_CONTRACTS_DIR,
    parse_iso_utc,
    parse_semver,
    validate_action_descriptor,
    validate_manifest,
)

SCHEMA_ENVELOPE_V1 = "vortek.signature-envelope.v1"
SCHEMA_TRUST_STORE_V1 = "vortek.trust-store.v1"
SCHEMA_TRUST_STATE_V1 = "vortek.trust-state.v1"
ENVELOPE_DOCUMENT_TYPE = "vortek.manifest-catalog-signature"
ENVELOPE_CANONICALIZATION = "rfc8785"
ENVELOPE_ALG = "Ed25519"
ENVELOPE_FILENAME = "vortek.signature-envelope.v1.json"
DEFAULT_ENVELOPE_PATH = VORTEK_CONTRACTS_DIR / ENVELOPE_FILENAME
DEFAULT_TRUST_STORE_FILENAME = "trust-store.v1.json"
DEFAULT_TRUST_STATE_FILENAME = "trust-state.v1.json"
TRUST_STATE_DPAPI_ENTROPY = b"vortek.ad04.trust-state.v1"
TRUST_STATE_LOCK_FILENAME = "trust-state.v1.lock"

INTEGRITY_MODE_PRODUCTION = "production"
INTEGRITY_MODE_DEVELOPMENT_UNSIGNED = "development_unsigned"
INTEGRITY_MODES = (INTEGRITY_MODE_PRODUCTION, INTEGRITY_MODE_DEVELOPMENT_UNSIGNED)
ENV_INTEGRITY_MODE = "VORTEK_INTEGRITY_MODE"
ENV_TRUST_STORE_PATH = "VORTEK_TRUST_STORE_PATH"
ENV_TRUST_STATE_PATH = "VORTEK_TRUST_STATE_PATH"
ENV_ENVELOPE_PATH = "VORTEK_SIGNATURE_ENVELOPE_PATH"

INTEGRITY_STATUS_SIGNED = "signed_verified"
INTEGRITY_STATUS_DEV_UNSIGNED = "development_unsigned"
INTEGRITY_STATUS_UNVERIFIED = "unverified"

MAX_JSON_BYTES = 2_000_000
MAX_JSON_DEPTH = 64
MAX_JSON_NODES = 250_000
LOCK_TIMEOUT_SECONDS = 5.0

PUBLISHER_ID_RE = __import__("re").compile(r"^[a-z][a-z0-9-]{1,47}$")
PRERELEASE_IDENTIFIER_RE = __import__("re").compile(r"^[0-9A-Za-z-]+$")
KEY_ID_RE = __import__("re").compile(r"^kid_[A-Za-z0-9_-]{43}$")
B64URL_RE = __import__("re").compile(r"^[A-Za-z0-9_-]*$")
ED25519_SPKI_PREFIX = bytes.fromhex("302a300506032b6570032100")

ENVELOPE_FIELDS = frozenset(
    {
        "schema",
        "document_type",
        "canonicalization",
        "alg",
        "key_id",
        "publisher_id",
        "manifest_version",
        "catalog_version",
        "manifest_sha256",
        "catalog_sha256",
        "issued_at_utc",
        "signature",
    }
)
TRUST_STORE_FIELDS = frozenset({"schema", "store_generation", "updated_at_utc", "publishers"})
PUBLISHER_FIELDS = frozenset({"publisher_id", "status", "keys"})
TRUST_KEY_FIELDS = frozenset(
    {
        "key_id",
        "alg",
        "public_key",
        "spki_sha256",
        "status",
        "not_before_utc",
        "not_after_utc",
        "revoked_at_utc",
        "revoked_reason",
        "successor_key_id",
    }
)
TRUST_STATE_FIELDS = frozenset({"schema", "publishers"})
TRUST_STATE_PUBLISHER_FIELDS = frozenset(
    {
        "highest_manifest_version",
        "highest_catalog_version",
        "accepted_manifest_sha256",
        "accepted_catalog_sha256",
        "accepted_envelope_sha256",
        "accepted_key_id",
        "generation",
        "updated_at_utc",
        "last_verified_at_utc",
    }
)
KEY_STATUS_VALUES = ("active", "retired", "revoked")
ENTITY_STATUS_VALUES = ("active", "retired", "revoked")

_PATH_LOCKS: dict[str, threading.Lock] = {}
_PATH_LOCKS_GUARD = threading.Lock()
_REPO_ROOT = Path(__file__).resolve().parents[2]


class IntegrityError(Exception):
    def __init__(self, code: str, detail: str = "") -> None:
        super().__init__(f"{code}:{detail}" if detail else code)
        self.code = code
        self.detail = detail


@dataclass(frozen=True)
class VerifiedBundle:
    manifest_doc: dict[str, Any]
    catalog_doc: dict[str, Any]
    integrity_status: str
    mode: str
    publisher_id: str | None = None
    key_id: str | None = None
    manifest_version: str = ""
    catalog_version: str = ""
    manifest_sha256: str | None = None
    catalog_sha256: str | None = None
    envelope_sha256: str | None = None
    issued_at_utc: str | None = None
    trust_state_generation: int | None = None
    trust_state_updated: bool = False
    trust_state_idempotent: bool = False

    def summary(self) -> dict[str, Any]:
        return {
            "status": self.integrity_status,
            "mode": self.mode,
            "publisher_id": self.publisher_id,
            "key_id": self.key_id,
            "manifest_version": self.manifest_version,
            "catalog_version": self.catalog_version,
            "manifest_sha256": self.manifest_sha256,
            "catalog_sha256": self.catalog_sha256,
            "envelope_sha256": self.envelope_sha256,
            "issued_at_utc": self.issued_at_utc,
            "trust_state_generation": self.trust_state_generation,
            "trust_state_updated": self.trust_state_updated,
            "trust_state_idempotent": self.trust_state_idempotent,
        }


# --------------------------------------------------------------------- utils
def _iso(now: datetime) -> str:
    return now.astimezone(timezone.utc).strftime("%Y-%m-%dT%H:%M:%S.%f")[:-3] + "Z"


def _sha256_hex(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def _is_int(value: Any) -> bool:
    return isinstance(value, int) and not isinstance(value, bool)


def _require_timestamp(value: Any, detail: str, code: str) -> datetime:
    if not isinstance(value, str) or not ISO_UTC_RE.match(value):
        raise IntegrityError(code, detail)
    try:
        return parse_iso_utc(value)
    except Exception:
        raise IntegrityError(code, detail)


def _parse_ts(value: Any) -> datetime | None:
    if not isinstance(value, str) or not ISO_UTC_RE.match(value):
        return None
    try:
        return parse_iso_utc(value)
    except Exception:
        return None


def _semver_key(value: str) -> tuple[int, int, int, int, tuple[tuple[int, Any], ...]]:
    """Strikter SemVer-2.0.0-Schluessel fuer Anti-Rollback-Vergleiche.

    Prerelease-Identifier: numerische Identifier werden numerisch verglichen,
    alphanumerische ASCII-lexikografisch, numerisch < alphanumerisch; ein
    kuerzeres Identifier-Praefix ist niedriger. Release > jedes Prerelease.
    Ungueltige Formen (leere Identifier, fuehrende Nullen bei numerischen
    Identifiern, ungueltige Zeichen) werden fail-closed abgelehnt.
    """
    parsed = parse_semver(value)
    if parsed is None:
        raise IntegrityError("integrity_document_invalid", f"invalid_semver:{str(value)[:40]}")
    major, minor, patch, pre_raw = parsed
    if pre_raw == "":
        return (major, minor, patch, 1, ())
    if not pre_raw.startswith("-"):
        raise IntegrityError("integrity_document_invalid", f"invalid_semver:{str(value)[:40]}")
    pre = pre_raw[1:]
    if not pre:
        raise IntegrityError("integrity_document_invalid", f"invalid_semver:{str(value)[:40]}")
    identifiers: list[tuple[int, Any]] = []
    for ident in pre.split("."):
        if not ident or not PRERELEASE_IDENTIFIER_RE.match(ident):
            raise IntegrityError("integrity_document_invalid", f"invalid_semver:{str(value)[:40]}")
        if ident.isdigit():
            if len(ident) > 1 and ident[0] == "0":
                raise IntegrityError("integrity_document_invalid", f"invalid_semver:{str(value)[:40]}")
            identifiers.append((0, int(ident)))
        else:
            identifiers.append((1, ident))
    return (major, minor, patch, 0, tuple(identifiers))


def _check_runtime_compatibility(manifest_doc: dict[str, Any]) -> None:
    """Prueft die Manifest-Kompatibilitaet mit der aktuellen Runtime.

    Muss vor jedem verbindlichen Trust-State-Commit laufen, damit ein
    signierter, aber nicht initialisierbarer Stand die Anti-Rollback-Generation
    nicht erhoeht.
    """
    compat = manifest_doc.get("compatibility")
    min_runner = compat.get("min_runner_version") if isinstance(compat, dict) else None
    if parse_semver(min_runner) is None:
        raise IntegrityError("integrity_document_invalid", "manifest_min_runner_version")
    if parse_semver(RUNTIME_VERSION) is None:
        raise IntegrityError("integrity_document_invalid", "runtime_version_invalid")
    if _semver_key(min_runner) > _semver_key(RUNTIME_VERSION):
        raise IntegrityError("integrity_runtime_incompatible", str(min_runner)[:40])


def b64url_encode(data: bytes) -> str:
    return base64.urlsafe_b64encode(data).decode("ascii").rstrip("=")


def b64url_decode_strict(text: Any, *, expected_len: int | None = None) -> bytes:
    if not isinstance(text, str) or not B64URL_RE.match(text) or "=" in text:
        raise ValueError("b64url_invalid")
    padded = text + "=" * ((4 - len(text) % 4) % 4)
    try:
        raw = base64.urlsafe_b64decode(padded.encode("ascii"))
    except Exception as exc:
        raise ValueError("b64url_invalid") from exc
    if b64url_encode(raw) != text:
        raise ValueError("b64url_noncanonical")
    if expected_len is not None and len(raw) != expected_len:
        raise ValueError("b64url_length_invalid")
    return raw


# --------------------------------------------------------------- strict JSON
def _reject_constant(value: str) -> Any:
    raise IntegrityError("integrity_document_invalid", f"non_finite_number:{value[:16]}")


def _pairs_no_duplicates(pairs: list[tuple[str, Any]]) -> dict[str, Any]:
    out: dict[str, Any] = {}
    for key, value in pairs:
        if key in out:
            raise IntegrityError("integrity_noncanonical_input", f"duplicate_key:{str(key)[:40]}")
        out[key] = value
    return out


def _check_depth_and_nodes(obj: Any, label: str) -> None:
    nodes = 0
    stack: list[tuple[Any, int]] = [(obj, 1)]
    while stack:
        current, depth = stack.pop()
        nodes += 1
        if nodes > MAX_JSON_NODES:
            raise IntegrityError("integrity_document_invalid", f"{label}_too_many_nodes")
        if depth > MAX_JSON_DEPTH:
            raise IntegrityError("integrity_document_invalid", f"{label}_too_deep")
        if isinstance(current, dict):
            for key, value in current.items():
                if isinstance(key, str) and "\ud800" <= key <= "\udfff":
                    raise IntegrityError("integrity_document_invalid", f"{label}_lone_surrogate")
                stack.append((value, depth + 1))
        elif isinstance(current, list):
            for item in current:
                stack.append((item, depth + 1))
        elif isinstance(current, str):
            for ch in current:
                if "\ud800" <= ch <= "\udfff":
                    raise IntegrityError("integrity_document_invalid", f"{label}_lone_surrogate")


def parse_strict_json_bytes(raw: bytes, *, label: str = "document") -> Any:
    if not isinstance(raw, (bytes, bytearray)):
        raise IntegrityError("integrity_document_invalid", f"{label}_not_bytes")
    if len(raw) > MAX_JSON_BYTES:
        raise IntegrityError("integrity_document_invalid", f"{label}_too_large")
    if raw.startswith(b"\xef\xbb\xbf"):
        raise IntegrityError("integrity_noncanonical_input", f"{label}_bom")
    try:
        text = raw.decode("utf-8")
    except UnicodeDecodeError:
        raise IntegrityError("integrity_document_invalid", f"{label}_not_utf8")
    try:
        obj = json.loads(text, object_pairs_hook=_pairs_no_duplicates, parse_constant=_reject_constant)
    except IntegrityError:
        raise
    except Exception:
        raise IntegrityError("integrity_document_invalid", f"{label}_json_invalid")
    _check_depth_and_nodes(obj, label)
    return obj


def read_bytes_once(path: Path, *, code: str, label: str, max_bytes: int = MAX_JSON_BYTES) -> bytes:
    try:
        p = Path(path)
        if os.path.islink(p):
            raise IntegrityError(code, f"{label}_symlink")
        size = p.stat().st_size
        if size > max_bytes:
            raise IntegrityError(code, f"{label}_too_large")
        raw = p.read_bytes()
    except IntegrityError:
        raise
    except OSError:
        raise IntegrityError(code, f"{label}_unreadable")
    if len(raw) > max_bytes:
        raise IntegrityError(code, f"{label}_too_large")
    return raw


def load_strict_json_file(path: Path, *, code: str, label: str) -> Any:
    raw = read_bytes_once(Path(path), code=code, label=label)
    try:
        return parse_strict_json_bytes(raw, label=label)
    except IntegrityError as exc:
        raise IntegrityError(code, f"{label}:{exc.detail}") from exc


# ------------------------------------------------------------------- JCS/hash
def canonicalize_json(obj: Any) -> bytes:
    try:
        import rfc8785
    except Exception:
        raise IntegrityError("integrity_provider_unavailable", "rfc8785")
    try:
        return rfc8785.dumps(obj)
    except IntegrityError:
        raise
    except Exception:
        raise IntegrityError("integrity_document_invalid", "canonicalization_failed")


def manifest_without_integrity(manifest_doc: dict[str, Any]) -> dict[str, Any]:
    return {k: v for k, v in manifest_doc.items() if k != "integrity"}


def manifest_sha256(manifest_doc: dict[str, Any]) -> str:
    return _sha256_hex(canonicalize_json(manifest_without_integrity(manifest_doc)))


def catalog_sha256(catalog_doc: dict[str, Any]) -> str:
    return _sha256_hex(canonicalize_json(catalog_doc))


def envelope_sha256(envelope_doc: dict[str, Any]) -> str:
    return _sha256_hex(canonicalize_json(envelope_doc))


def envelope_signing_bytes(envelope_doc: dict[str, Any]) -> bytes:
    return canonicalize_json({k: v for k, v in envelope_doc.items() if k != "signature"})


# ------------------------------------------------------------------- Ed25519
def _ed25519_module():
    try:
        from cryptography.exceptions import InvalidSignature
        from cryptography.hazmat.primitives.asymmetric.ed25519 import (
            Ed25519PrivateKey,
            Ed25519PublicKey,
        )
        from cryptography.hazmat.primitives.serialization import Encoding, PublicFormat
    except Exception:
        raise IntegrityError("integrity_provider_unavailable", "cryptography")
    return Ed25519PrivateKey, Ed25519PublicKey, InvalidSignature, Encoding, PublicFormat


def ed25519_public_from_seed(seed: bytes) -> bytes:
    Ed25519PrivateKey, _Pub, _Invalid, Encoding, PublicFormat = _ed25519_module()
    if not isinstance(seed, (bytes, bytearray)) or len(seed) != 32:
        raise IntegrityError("integrity_document_invalid", "seed_length")
    key = Ed25519PrivateKey.from_private_bytes(bytes(seed))
    return key.public_key().public_bytes(Encoding.Raw, PublicFormat.Raw)


def ed25519_sign_raw(seed: bytes, message: bytes) -> bytes:
    Ed25519PrivateKey, _Pub, _Invalid, _Enc, _PF = _ed25519_module()
    if not isinstance(seed, (bytes, bytearray)) or len(seed) != 32:
        raise IntegrityError("integrity_document_invalid", "seed_length")
    key = Ed25519PrivateKey.from_private_bytes(bytes(seed))
    return key.sign(bytes(message))


def ed25519_verify_raw(public_key_raw: bytes, message: bytes, signature: bytes) -> bool:
    _Priv, Ed25519PublicKey, InvalidSignature, _Enc, _PF = _ed25519_module()
    if len(public_key_raw) != 32 or len(signature) != 64:
        return False
    try:
        Ed25519PublicKey.from_public_bytes(bytes(public_key_raw)).verify(bytes(signature), bytes(message))
        return True
    except InvalidSignature:
        return False
    except Exception:
        return False


def public_key_spki_der(public_key_raw: bytes) -> bytes:
    if not isinstance(public_key_raw, (bytes, bytearray)) or len(public_key_raw) != 32:
        raise IntegrityError("integrity_document_invalid", "public_key_length")
    _Priv, Ed25519PublicKey, _Invalid, Encoding, PublicFormat = _ed25519_module()
    key = Ed25519PublicKey.from_public_bytes(bytes(public_key_raw))
    return key.public_bytes(Encoding.DER, PublicFormat.SubjectPublicKeyInfo)


def key_id_from_public_key_bytes(public_key_raw: bytes) -> str:
    spki = public_key_spki_der(public_key_raw)
    return "kid_" + b64url_encode(hashlib.sha256(spki).digest())


def spki_sha256_from_public_key_bytes(public_key_raw: bytes) -> str:
    return _sha256_hex(public_key_spki_der(public_key_raw))


# ---------------------------------------------------------- document checks
def _check_manifest_integrity_block(manifest_doc: dict[str, Any]) -> None:
    block = manifest_doc.get("integrity")
    if not isinstance(block, dict):
        raise IntegrityError("integrity_document_invalid", "manifest_integrity_missing")
    if set(block.keys()) != {"canonicalization", "signature_alg", "signature_ref"}:
        raise IntegrityError("integrity_document_invalid", "manifest_integrity_fields")
    if block.get("canonicalization") != ENVELOPE_CANONICALIZATION:
        raise IntegrityError("integrity_document_invalid", "manifest_integrity_canonicalization")
    if block.get("signature_alg") != ENVELOPE_ALG:
        raise IntegrityError("integrity_document_invalid", "manifest_integrity_alg")
    # Der integrity-Block ist rein deklarativ; die Envelope-Referenz muss auf den
    # festen, vom Betreiber konfigurierten Dateinamen zeigen und wird nie als
    # Pfadquelle benutzt. Jede Abweichung wird abgelehnt (kein Vertrauenseinfluss).
    if block.get("signature_ref") != ENVELOPE_FILENAME:
        raise IntegrityError("integrity_document_invalid", "manifest_integrity_ref")


def validate_registry_documents(manifest_doc: Any, catalog_doc: Any) -> None:
    """Vollstaendige Schema-/Semantikpruefung von Manifest und Katalog."""
    if not isinstance(manifest_doc, dict):
        raise IntegrityError("integrity_document_invalid", "manifest_not_object")
    errs = validate_manifest(manifest_doc)
    if errs:
        raise IntegrityError("integrity_document_invalid", f"manifest:{errs[0][:120]}")
    # Strikte SemVer-Form (inkl. Prerelease-Identifier) validieren; ungueltige
    # Formen fail-closed ablehnen.
    _semver_key(manifest_doc.get("manifest_version"))
    _check_manifest_integrity_block(manifest_doc)

    if not isinstance(catalog_doc, dict):
        raise IntegrityError("integrity_document_invalid", "catalog_not_object")
    if catalog_doc.get("schema") != SCHEMA_ACTION_REGISTRY_V1:
        raise IntegrityError("integrity_document_invalid", "catalog_schema")
    if parse_semver(catalog_doc.get("registry_version")) is None:
        raise IntegrityError("integrity_document_invalid", "catalog_registry_version")
    _semver_key(catalog_doc.get("registry_version"))
    actions = catalog_doc.get("actions")
    if not isinstance(actions, list) or not actions:
        raise IntegrityError("integrity_document_invalid", "catalog_actions")
    descriptors: dict[tuple[str, str], dict[str, Any]] = {}
    for desc in actions:
        derrs = validate_action_descriptor(desc)
        if derrs:
            raise IntegrityError("integrity_document_invalid", f"catalog:{derrs[0][:120]}")
        key = (desc["action_id"], desc["version"])
        if key in descriptors:
            raise IntegrityError("integrity_document_invalid", f"catalog_duplicate:{key[0]}@{key[1]}")
        descriptors[key] = desc
    capabilities: set[str] = set()
    for cap in manifest_doc["capabilities"]:
        cid = cap["capability_id"]
        if cid in capabilities:
            raise IntegrityError("integrity_document_invalid", f"manifest_duplicate_capability:{cid}")
        capabilities.add(cid)
        ref = cap.get("action_ref")
        if isinstance(ref, dict):
            key = (ref["action_id"], ref["version"])
            if key not in descriptors:
                raise IntegrityError("integrity_document_invalid", f"capability_action_ref_unknown:{cid}")
            if cap["risk_tier"] != descriptors[key]["risk_tier"]:
                raise IntegrityError("integrity_document_invalid", f"risk_tier_mismatch:{cid}")


def validate_envelope_document(envelope_doc: Any) -> None:
    code = "integrity_envelope_invalid"
    if not isinstance(envelope_doc, dict):
        raise IntegrityError(code, "not_object")
    if set(envelope_doc.keys()) != ENVELOPE_FIELDS:
        raise IntegrityError(code, "fields")
    if envelope_doc.get("schema") != SCHEMA_ENVELOPE_V1:
        raise IntegrityError(code, "schema")
    if envelope_doc.get("document_type") != ENVELOPE_DOCUMENT_TYPE:
        raise IntegrityError(code, "document_type")
    if envelope_doc.get("canonicalization") != ENVELOPE_CANONICALIZATION:
        raise IntegrityError(code, "canonicalization")
    if envelope_doc.get("alg") != ENVELOPE_ALG:
        raise IntegrityError(code, "alg")
    if not isinstance(envelope_doc.get("key_id"), str) or not KEY_ID_RE.match(envelope_doc["key_id"]):
        raise IntegrityError(code, "key_id")
    if not isinstance(envelope_doc.get("publisher_id"), str) or not PUBLISHER_ID_RE.match(envelope_doc["publisher_id"]):
        raise IntegrityError(code, "publisher_id")
    for field in ("manifest_version", "catalog_version"):
        value = envelope_doc.get(field)
        if not isinstance(value, str) or parse_semver(value) is None:
            raise IntegrityError(code, field)
        try:
            _semver_key(value)
        except IntegrityError:
            raise IntegrityError(code, field)
    for field in ("manifest_sha256", "catalog_sha256"):
        value = envelope_doc.get(field)
        if not isinstance(value, str) or not SHA256_RE.match(value):
            raise IntegrityError(code, field)
    if _parse_ts(envelope_doc.get("issued_at_utc")) is None:
        raise IntegrityError(code, "issued_at_utc")
    try:
        b64url_decode_strict(envelope_doc.get("signature"), expected_len=64)
    except ValueError:
        raise IntegrityError(code, "signature")


# ------------------------------------------------------------------ envelope
def build_signed_envelope(
    manifest_doc: dict[str, Any],
    catalog_doc: dict[str, Any],
    *,
    private_seed: bytes,
    publisher_id: str,
    issued_at_utc: str,
    public_key_raw: bytes | None = None,
) -> dict[str, Any]:
    """Erzeugt ein signiertes Envelope v1 (offline; kein privater Schluessel im Repo)."""
    validate_registry_documents(manifest_doc, catalog_doc)
    if not isinstance(publisher_id, str) or not PUBLISHER_ID_RE.match(publisher_id):
        raise IntegrityError("integrity_envelope_invalid", "publisher_id")
    if _parse_ts(issued_at_utc) is None:
        raise IntegrityError("integrity_envelope_invalid", "issued_at_utc")
    if not isinstance(private_seed, (bytes, bytearray)) or len(private_seed) != 32:
        raise IntegrityError("integrity_envelope_invalid", "private_seed_length")
    pub = bytes(public_key_raw) if public_key_raw is not None else ed25519_public_from_seed(bytes(private_seed))
    envelope = {
        "schema": SCHEMA_ENVELOPE_V1,
        "document_type": ENVELOPE_DOCUMENT_TYPE,
        "canonicalization": ENVELOPE_CANONICALIZATION,
        "alg": ENVELOPE_ALG,
        "key_id": key_id_from_public_key_bytes(pub),
        "publisher_id": publisher_id,
        "manifest_version": manifest_doc["manifest_version"],
        "catalog_version": catalog_doc["registry_version"],
        "manifest_sha256": manifest_sha256(manifest_doc),
        "catalog_sha256": catalog_sha256(catalog_doc),
        "issued_at_utc": issued_at_utc,
    }
    signature = ed25519_sign_raw(bytes(private_seed), canonicalize_json(envelope))
    envelope["signature"] = b64url_encode(signature)
    validate_envelope_document(envelope)
    return envelope


# ------------------------------------------------------------------ paths
def _is_within(path: Path, root: Path) -> bool:
    try:
        path.relative_to(root)
        return True
    except ValueError:
        return False


def _is_reparse_or_symlink(path: Path) -> bool:
    try:
        if path.is_symlink():
            return True
        st = path.stat()
        attrs = getattr(st, "st_file_attributes", 0)
        return bool(attrs & 0x400)  # FILE_ATTRIBUTE_REPARSE_POINT
    except OSError:
        return False


def validate_protected_path(path: Path | str, *, code: str, label: str) -> Path:
    if not isinstance(path, (str, os.PathLike)) or str(path) == "":
        raise IntegrityError(code, f"{label}_path_empty")
    p = Path(path)
    if not p.is_absolute():
        raise IntegrityError(code, f"{label}_path_relative")
    resolved = p.resolve(strict=False)
    if _is_within(resolved, _REPO_ROOT):
        raise IntegrityError(code, f"{label}_path_in_repo")
    try:
        unc_repo = _REPO_ROOT
        if resolved == unc_repo:
            raise IntegrityError(code, f"{label}_path_in_repo")
    except Exception:
        pass
    check = p
    seen = 0
    while seen < 64:
        if _is_reparse_or_symlink(check):
            raise IntegrityError(code, f"{label}_path_symlink")
        if check.parent == check:
            break
        check = check.parent
        seen += 1
    return resolved


def default_trust_dir(*, code: str = "integrity_trust_store_invalid") -> Path:
    base = os.environ.get("LOCALAPPDATA")
    if not base:
        raise IntegrityError(code, "localappdata_missing")
    return Path(base) / "NORVAK" / "Trust"


def _resolve_store_path(explicit: Path | str | None) -> Path:
    if explicit is not None:
        return validate_protected_path(explicit, code="integrity_trust_store_invalid", label="trust_store")
    env = os.environ.get(ENV_TRUST_STORE_PATH)
    if env:
        return validate_protected_path(env, code="integrity_trust_store_invalid", label="trust_store")
    return validate_protected_path(
        default_trust_dir(code="integrity_trust_store_invalid") / DEFAULT_TRUST_STORE_FILENAME,
        code="integrity_trust_store_invalid",
        label="trust_store",
    )


def _resolve_state_path(explicit: Path | str | None) -> Path:
    if explicit is not None:
        return validate_protected_path(explicit, code="integrity_trust_state_invalid", label="trust_state")
    env = os.environ.get(ENV_TRUST_STATE_PATH)
    if env:
        return validate_protected_path(env, code="integrity_trust_state_invalid", label="trust_state")
    return validate_protected_path(
        default_trust_dir(code="integrity_trust_state_invalid") / DEFAULT_TRUST_STATE_FILENAME,
        code="integrity_trust_state_invalid",
        label="trust_state",
    )


def resolve_envelope_path(explicit: Path | str | None) -> Path:
    if explicit is not None:
        p = Path(explicit)
        if not p.is_absolute():
            resolved = (VORTEK_CONTRACTS_DIR / p).resolve(strict=False) if p.parts and p.parts[0] != ".." else p.resolve(strict=False)
            return resolved
        return p
    # Betreiber-Umschlag (mit eigenem Schluessel signiert), wie Store und State ausserhalb des Repos.
    # Der eingecheckte Umschlag ist mit dem Testschluessel signiert und gilt nur ohne diese Angabe.
    env = os.environ.get(ENV_ENVELOPE_PATH)
    if env:
        return validate_protected_path(env, code="integrity_envelope_invalid", label="envelope")
    return DEFAULT_ENVELOPE_PATH


# -------------------------------------------------------------- ACL / locks
def _current_user_principal() -> str | None:
    user = os.environ.get("USERNAME") or os.environ.get("USER")
    if not user:
        return None
    domain = os.environ.get("USERDOMAIN")
    return f"{domain}\\{user}" if domain else user


def ensure_protected_directory(directory: Path, *, code: str = "integrity_trust_store_invalid") -> None:
    """Legt das geschuetzte Verzeichnis an und setzt eine restriktive Windows-ACL.

    ACL: nur aktueller Nutzer, SYSTEM und Administratoren; keine Vererbung.
    Auf Nicht-Windows-Systemen ist dies ein No-op (AD04 ist Windows-only).
    """
    try:
        directory.mkdir(parents=True, exist_ok=True)
    except OSError:
        raise IntegrityError(code, "trust_dir_create_failed")
    if os.name != "nt":
        return
    principal = _current_user_principal()
    if not principal:
        raise IntegrityError(code, "acl_user_unknown")
    user_spec = f"{principal}:(OI)(CI)F"
    args = [
        "icacls",
        str(directory),
        "/inheritance:r",
        "/grant:r",
        user_spec,
        "*S-1-5-18:(OI)(CI)F",
        "*S-1-5-32-544:(OI)(CI)F",
    ]
    try:
        proc = subprocess.run(args, capture_output=True, text=True, timeout=30)
    except Exception:
        raise IntegrityError(code, "acl_apply_failed")
    if proc.returncode != 0:
        raise IntegrityError(code, "acl_apply_failed")


def _thread_lock_for(key: str) -> threading.Lock:
    with _PATH_LOCKS_GUARD:
        lock = _PATH_LOCKS.get(key)
        if lock is None:
            lock = threading.Lock()
            _PATH_LOCKS[key] = lock
        return lock


@contextlib.contextmanager
def _trust_state_lock(lock_path: Path) -> Iterator[None]:
    """Prozessuebergreifender (und Thread-)Lock fuer Trust-State Read-Compare-Write."""
    code = "integrity_trust_state_invalid"
    try:
        fh = open(lock_path, "a+b")
    except OSError:
        raise IntegrityError(code, "lock_open_failed")
    lock = _thread_lock_for(str(lock_path))
    with lock:
        try:
            fh.seek(0, os.SEEK_END)
            if fh.tell() == 0:
                fh.write(b"0")
                fh.flush()
            if os.name == "nt":
                import msvcrt

                fh.seek(0)
                deadline = time.monotonic() + LOCK_TIMEOUT_SECONDS
                while True:
                    try:
                        msvcrt.locking(fh.fileno(), msvcrt.LK_NBLCK, 1)
                        break
                    except OSError:
                        if time.monotonic() >= deadline:
                            raise IntegrityError(code, "lock_timeout")
                        time.sleep(0.005)
                try:
                    yield
                finally:
                    fh.seek(0)
                    try:
                        msvcrt.locking(fh.fileno(), msvcrt.LK_UNLCK, 1)
                    except OSError:
                        pass
            else:
                import fcntl

                fcntl.flock(fh.fileno(), fcntl.LOCK_EX)
                try:
                    yield
                finally:
                    fcntl.flock(fh.fileno(), fcntl.LOCK_UN)
        finally:
            fh.close()


# ------------------------------------------------------------------- DPAPI
def _dpapi_protect(data: bytes) -> bytes:
    try:
        from evolution_memory.crypto import dpapi_protect
    except Exception:
        raise IntegrityError("integrity_trust_state_invalid", "dpapi_unavailable")
    try:
        return dpapi_protect(data, entropy=TRUST_STATE_DPAPI_ENTROPY)
    except Exception:
        raise IntegrityError("integrity_trust_state_invalid", "dpapi_protect_failed")


def _dpapi_unprotect(data: bytes) -> bytes:
    try:
        from evolution_memory.crypto import dpapi_unprotect
    except Exception:
        raise IntegrityError("integrity_trust_state_invalid", "dpapi_unavailable")
    try:
        raw = dpapi_unprotect(data, entropy=TRUST_STATE_DPAPI_ENTROPY)
    except Exception:
        raise IntegrityError("integrity_trust_state_invalid", "dpapi_unprotect_failed")
    try:
        return bytes(raw)
    finally:
        for i in range(len(raw)):
            raw[i] = 0


# -------------------------------------------------------------- trust store
def validate_trust_store_doc(doc: Any) -> None:
    code = "integrity_trust_store_invalid"
    if not isinstance(doc, dict) or set(doc.keys()) != TRUST_STORE_FIELDS:
        raise IntegrityError(code, "store_fields")
    if doc.get("schema") != SCHEMA_TRUST_STORE_V1:
        raise IntegrityError(code, "store_schema")
    if not _is_int(doc.get("store_generation")) or doc["store_generation"] < 1:
        raise IntegrityError(code, "store_generation")
    if _parse_ts(doc.get("updated_at_utc")) is None:
        raise IntegrityError(code, "store_updated_at")
    publishers = doc.get("publishers")
    if not isinstance(publishers, list) or not publishers:
        raise IntegrityError(code, "publishers")
    seen_publishers: set[str] = set()
    for pub in publishers:
        if not isinstance(pub, dict) or set(pub.keys()) != PUBLISHER_FIELDS:
            raise IntegrityError(code, "publisher_fields")
        pid = pub.get("publisher_id")
        if not isinstance(pid, str) or not PUBLISHER_ID_RE.match(pid):
            raise IntegrityError(code, "publisher_id")
        if pid in seen_publishers:
            raise IntegrityError(code, "publisher_duplicate")
        seen_publishers.add(pid)
        if pub.get("status") not in ENTITY_STATUS_VALUES:
            raise IntegrityError(code, "publisher_status")
        keys = pub.get("keys")
        if not isinstance(keys, list) or not keys:
            raise IntegrityError(code, "keys")
        seen_keys: set[str] = set()
        for key in keys:
            if not isinstance(key, dict) or set(key.keys()) != TRUST_KEY_FIELDS:
                raise IntegrityError(code, "key_fields")
            if key.get("alg") != ENVELOPE_ALG:
                raise IntegrityError(code, "key_alg")
            try:
                pub_raw = b64url_decode_strict(key.get("public_key"), expected_len=32)
            except ValueError:
                raise IntegrityError(code, "key_public_key")
            try:
                expected_key_id = key_id_from_public_key_bytes(pub_raw)
                expected_spki = spki_sha256_from_public_key_bytes(pub_raw)
            except IntegrityError:
                raise IntegrityError(code, "key_public_key")
            if key.get("key_id") != expected_key_id:
                raise IntegrityError(code, "key_id_mismatch")
            if key.get("spki_sha256") != expected_spki:
                raise IntegrityError(code, "spki_sha256_mismatch")
            if expected_key_id in seen_keys:
                raise IntegrityError(code, "key_duplicate")
            seen_keys.add(expected_key_id)
            if key.get("status") not in KEY_STATUS_VALUES:
                raise IntegrityError(code, "key_status")
            nb = _parse_ts(key.get("not_before_utc"))
            na = _parse_ts(key.get("not_after_utc"))
            if nb is None or na is None or na <= nb:
                raise IntegrityError(code, "key_validity_window")
            if key.get("revoked_at_utc") is not None and _parse_ts(key.get("revoked_at_utc")) is None:
                raise IntegrityError(code, "key_revoked_at")
            if key.get("revoked_reason") is not None and not isinstance(key.get("revoked_reason"), str):
                raise IntegrityError(code, "key_revoked_reason")
            succ = key.get("successor_key_id")
            if succ is not None and (not isinstance(succ, str) or not KEY_ID_RE.match(succ)):
                raise IntegrityError(code, "key_successor")


def load_trust_store(path: Path) -> dict[str, Any]:
    raw = read_bytes_once(path, code="integrity_trust_store_invalid", label="trust_store")
    try:
        doc = parse_strict_json_bytes(raw, label="trust_store")
    except IntegrityError as exc:
        raise IntegrityError("integrity_trust_store_invalid", f"json:{exc.detail}") from exc
    validate_trust_store_doc(doc)
    return doc


def _lookup_trust_key(store: dict[str, Any], publisher_id: str, key_id: str) -> tuple[dict[str, Any], dict[str, Any]]:
    pub = next((p for p in store["publishers"] if p["publisher_id"] == publisher_id), None)
    if pub is None:
        raise IntegrityError("integrity_publisher_unknown", publisher_id[:48])
    key = next((k for k in pub["keys"] if k["key_id"] == key_id), None)
    if key is None:
        raise IntegrityError("integrity_key_unknown", key_id[:64])
    return pub, key


def check_signing_key(store: dict[str, Any], publisher_id: str, key_id: str,
                      now: datetime) -> tuple[dict[str, Any], dict[str, Any], bytes]:
    """Herausgeber und Schluessel aus dem Trust-Store: bekannt, nicht widerrufen, zeitlich gueltig.
    `retired` prueft der Aufrufer (nur fuer exakt den schon angenommenen Stand zulaessig)."""
    publisher_entry, key_entry = _lookup_trust_key(store, publisher_id, key_id)
    # Status/time checks (fail-closed) before expensive signature check.
    if publisher_entry["status"] == "revoked":
        raise IntegrityError("integrity_key_revoked", "publisher_revoked")
    if key_entry["status"] == "revoked":
        raise IntegrityError("integrity_key_revoked", "key_revoked")
    if now < parse_iso_utc(key_entry["not_before_utc"]):
        raise IntegrityError("integrity_key_not_yet_valid", key_id[:64])
    if now >= parse_iso_utc(key_entry["not_after_utc"]):
        raise IntegrityError("integrity_key_expired", key_id[:64])
    # Recompute key id from the stored public key (defence in depth).
    pub_raw = b64url_decode_strict(key_entry["public_key"], expected_len=32)
    if key_id_from_public_key_bytes(pub_raw) != key_id:
        raise IntegrityError("integrity_trust_store_invalid", "key_id_recompute_mismatch")
    return publisher_entry, key_entry, pub_raw


# -------------------------------------------------------------- trust state
def _empty_trust_state_doc() -> dict[str, Any]:
    return {"schema": SCHEMA_TRUST_STATE_V1, "publishers": {}}


def validate_trust_state_doc(doc: Any) -> None:
    code = "integrity_trust_state_invalid"
    if not isinstance(doc, dict) or set(doc.keys()) != TRUST_STATE_FIELDS:
        raise IntegrityError(code, "state_fields")
    if doc.get("schema") != SCHEMA_TRUST_STATE_V1:
        raise IntegrityError(code, "state_schema")
    publishers = doc.get("publishers")
    if not isinstance(publishers, dict):
        raise IntegrityError(code, "state_publishers")
    for pid, entry in publishers.items():
        if not isinstance(pid, str) or not PUBLISHER_ID_RE.match(pid):
            raise IntegrityError(code, "state_publisher_id")
        if not isinstance(entry, dict) or set(entry.keys()) != TRUST_STATE_PUBLISHER_FIELDS:
            raise IntegrityError(code, "state_publisher_fields")
        for field in ("highest_manifest_version", "highest_catalog_version"):
            if parse_semver(entry.get(field)) is None:
                raise IntegrityError(code, f"state_{field}")
            try:
                _semver_key(entry.get(field))
            except IntegrityError:
                raise IntegrityError(code, f"state_{field}")
        for field in ("accepted_manifest_sha256", "accepted_catalog_sha256", "accepted_envelope_sha256"):
            value = entry.get(field)
            if not isinstance(value, str) or not SHA256_RE.match(value):
                raise IntegrityError(code, f"state_{field}")
        if not isinstance(entry.get("accepted_key_id"), str) or not KEY_ID_RE.match(entry["accepted_key_id"]):
            raise IntegrityError(code, "state_accepted_key_id")
        if not _is_int(entry.get("generation")) or entry["generation"] < 1:
            raise IntegrityError(code, "state_generation")
        if _parse_ts(entry.get("updated_at_utc")) is None:
            raise IntegrityError(code, "state_updated_at")
        if _parse_ts(entry.get("last_verified_at_utc")) is None:
            raise IntegrityError(code, "state_last_verified_at")


def _read_trust_state(
    path: Path,
    *,
    unprotect: Callable[[bytes], bytes],
) -> dict[str, Any] | None:
    if not path.exists():
        return None
    if os.path.islink(path):
        raise IntegrityError("integrity_trust_state_invalid", "state_symlink")
    try:
        size = path.stat().st_size
        if size > MAX_JSON_BYTES:
            raise IntegrityError("integrity_trust_state_invalid", "state_too_large")
        blob = path.read_bytes()
    except IntegrityError:
        raise
    except OSError:
        raise IntegrityError("integrity_trust_state_invalid", "state_unreadable")
    if not blob:
        raise IntegrityError("integrity_trust_state_invalid", "state_empty")
    try:
        raw = unprotect(blob)
    except IntegrityError:
        raise
    except Exception:
        raise IntegrityError("integrity_trust_state_invalid", "state_dpapi_failed")
    try:
        doc = parse_strict_json_bytes(raw, label="trust_state")
    except IntegrityError as exc:
        raise IntegrityError("integrity_trust_state_invalid", f"state_json:{exc.detail}") from exc
    validate_trust_state_doc(doc)
    return doc


def _restore_trust_state_blob(path: Path, blob: bytes) -> None:
    tmp = path.with_name(f"{path.name}.rollback.{os.getpid()}.{threading.get_ident()}")
    try:
        with open(tmp, "wb") as fh:
            fh.write(blob)
            fh.flush()
            os.fsync(fh.fileno())
        os.replace(tmp, path)
    except OSError:
        try:
            if tmp.exists():
                tmp.unlink()
        except OSError:
            pass
        raise IntegrityError("integrity_trust_state_invalid", "state_rollback_failed")


def _write_trust_state_atomic(
    path: Path,
    doc: dict[str, Any],
    *,
    protect: Callable[[bytes], bytes],
) -> None:
    code = "integrity_trust_state_invalid"
    validate_trust_state_doc(doc)
    raw = json.dumps(doc, sort_keys=True, separators=(",", ":"), ensure_ascii=False).encode("utf-8")
    try:
        blob = protect(raw)
    except IntegrityError:
        raise
    except Exception:
        raise IntegrityError(code, "state_dpapi_failed")
    replace_file_atomic(path, blob, code=code, detail="state_write_failed")


def replace_file_atomic(path: Path, blob: bytes, *, code: str, detail: str) -> None:
    tmp = path.with_name(f"{path.name}.tmp.{os.getpid()}.{threading.get_ident()}")
    try:
        with open(tmp, "wb") as fh:
            fh.write(blob)
            fh.flush()
            os.fsync(fh.fileno())
        os.replace(tmp, path)
    except OSError:
        try:
            if tmp.exists():
                tmp.unlink()
        except OSError:
            pass
        raise IntegrityError(code, detail)


def bootstrap_trust_state(
    *,
    trust_state_path: Path | str | None = None,
    confirm: bool = False,
    now: datetime | None = None,
    protect: Callable[[bytes], bytes] | None = None,
    create_directory: bool = True,
) -> dict[str, Any]:
    """Expliziter Betreiber-Bootstrap des Trust-States. Kein Automatismus."""
    if confirm is not True:
        raise IntegrityError("integrity_bootstrap_required", "explicit_confirmation_required")
    path = _resolve_state_path(trust_state_path)
    if create_directory:
        ensure_protected_directory(path.parent, code="integrity_trust_state_invalid")
    if not path.parent.exists():
        raise IntegrityError("integrity_trust_state_invalid", "trust_dir_missing")
    protector = protect or _dpapi_protect
    with _trust_state_lock(path.parent / TRUST_STATE_LOCK_FILENAME):
        if path.exists():
            raise IntegrityError("integrity_trust_state_invalid", "already_bootstrapped")
        doc = _empty_trust_state_doc()
        validate_trust_state_doc(doc)
        _write_trust_state_atomic(path, doc, protect=protector)
        return doc


def forget_accepted_registry(publisher_id: str, *, trust_state_path: Path | str | None = None,
                             confirm: bool = False) -> bool:
    """Ausdruecklicher Betreiberschritt fuer einen signierten Rollback: die Versionsuntergrenze eines
    Herausgebers verwerfen, damit der naechste Stand dieses Schluessels wieder als neu angenommen wird.
    Ohne Bestaetigung passiert nichts; die normale Verifikation ruft dies nie auf."""
    if confirm is not True:
        raise IntegrityError("integrity_bootstrap_required", "explicit_confirmation_required")
    path = _resolve_state_path(trust_state_path)
    if not path.exists():
        raise IntegrityError("integrity_bootstrap_required", "trust_state_missing")
    with _trust_state_lock(path.parent / TRUST_STATE_LOCK_FILENAME):
        doc = _read_trust_state(path, unprotect=_dpapi_unprotect)
        if doc is None or publisher_id not in doc["publishers"]:
            return False
        del doc["publishers"][publisher_id]
        _write_trust_state_atomic(path, doc, protect=_dpapi_protect)
        return True


# --------------------------------------------------------------- mode/audit
def unsigned_development() -> bool:
    return os.environ.get(ENV_INTEGRITY_MODE) == INTEGRITY_MODE_DEVELOPMENT_UNSIGNED


def resolve_integrity_mode(mode: str | None = None) -> str:
    if mode is None:
        value = os.environ.get(ENV_INTEGRITY_MODE)
        if value is None or value == "":
            value = INTEGRITY_MODE_PRODUCTION
    else:
        value = mode
    if value not in INTEGRITY_MODES:
        raise IntegrityError("integrity_mode_invalid", str(value)[:48])
    return value


def _audit_write(
    audit_log: Any,
    *,
    decision: str,
    reason_code: str | None,
    mode: str,
    publisher_id: str | None = None,
    key_id: str | None = None,
    manifest_version: str | None = None,
    catalog_version: str | None = None,
    manifest_digest: str | None = None,
    catalog_digest: str | None = None,
    envelope_digest: str | None = None,
    integrity_status: str | None = None,
    signature_verified: bool | None = None,
    trust_state_committed: bool | None = None,
) -> None:
    if audit_log is None:
        return
    audit_log.write_integrity_decision(
        decision=decision,
        reason_code=reason_code,
        mode=mode,
        publisher_id=publisher_id,
        key_id=key_id,
        manifest_version=manifest_version,
        catalog_version=catalog_version,
        manifest_sha256=manifest_digest,
        catalog_sha256=catalog_digest,
        envelope_sha256=envelope_digest,
        integrity_status=integrity_status,
        signature_verified=signature_verified,
        trust_state_committed=trust_state_committed,
    )


# ------------------------------------------------------------------ verifier
def _read_registry_docs(manifest_path: Path | None, catalog_path: Path | None) -> tuple[dict[str, Any], dict[str, Any]]:
    mpath = Path(manifest_path) if manifest_path is not None else (VORTEK_CONTRACTS_DIR / "manifest.v1.json")
    cpath = Path(catalog_path) if catalog_path is not None else (VORTEK_CONTRACTS_DIR / "action_catalog.json")
    try:
        manifest_raw = read_bytes_once(mpath, code="integrity_document_invalid", label="manifest")
    except IntegrityError as exc:
        raise IntegrityError("integrity_document_invalid", f"manifest:{exc.detail}") from exc
    try:
        catalog_raw = read_bytes_once(cpath, code="integrity_document_invalid", label="catalog")
    except IntegrityError as exc:
        raise IntegrityError("integrity_document_invalid", f"catalog:{exc.detail}") from exc
    try:
        manifest_doc = parse_strict_json_bytes(manifest_raw, label="manifest")
        catalog_doc = parse_strict_json_bytes(catalog_raw, label="catalog")
    except IntegrityError as exc:
        raise IntegrityError(exc.code, f"{exc.detail}") from exc
    return manifest_doc, catalog_doc


def _read_envelope(envelope_path: Path) -> dict[str, Any]:
    try:
        raw = read_bytes_once(envelope_path, code="integrity_envelope_invalid", label="envelope")
    except IntegrityError as exc:
        raise IntegrityError("integrity_envelope_invalid", exc.detail) from exc
    try:
        doc = parse_strict_json_bytes(raw, label="envelope")
    except IntegrityError as exc:
        raise IntegrityError("integrity_envelope_invalid", f"json:{exc.detail}") from exc
    validate_envelope_document(doc)
    return doc


def verify_registry_bundle(
    *,
    manifest_path: Path | str | None = None,
    catalog_path: Path | str | None = None,
    envelope_path: Path | str | None = None,
    mode: str | None = None,
    trust_store_path: Path | str | None = None,
    trust_state_path: Path | str | None = None,
    now: datetime | None = None,
    audit_log: Any = None,
    commit_state: bool = True,
    protect: Callable[[bytes], bytes] | None = None,
    unprotect: Callable[[bytes], bytes] | None = None,
    apply_acl_on_bootstrap: bool = True,
    precommit_validator: Callable[[dict[str, Any], dict[str, Any]], None] | None = None,
) -> VerifiedBundle:
    """Verifiziert Manifest + Katalog einmalig und liefert die Speicherkopie.

    Keine Datei wird nach der Verifikation erneut gelesen (kein TOCTOU).
    Die Trust-State-Pruefung und das Update laufen unter demselben
    prozessuebergreifenden Lock (Read-Compare-Write).
    """
    resolved_mode = "unknown"
    try:
        resolved_mode = resolve_integrity_mode(mode)
        return _verify_impl(
            manifest_path=manifest_path,
            catalog_path=catalog_path,
            envelope_path=envelope_path,
            mode=resolved_mode,
            trust_store_path=trust_store_path,
            trust_state_path=trust_state_path,
            now=now,
            audit_log=audit_log,
            commit_state=commit_state,
            protect=protect,
            unprotect=unprotect,
            apply_acl_on_bootstrap=apply_acl_on_bootstrap,
            precommit_validator=precommit_validator,
        )
    except IntegrityError as exc:
        if audit_log is not None and not getattr(exc, "_audit_written", False):
            try:
                _audit_write(
                    audit_log,
                    decision="rejected",
                    reason_code=exc.code,
                    mode=resolved_mode,
                    integrity_status="rejected",
                    signature_verified=getattr(exc, "_signature_verified", None),
                    trust_state_committed=False,
                )
            except Exception:
                pass
        raise


def _verify_impl(
    *,
    manifest_path: Path | str | None,
    catalog_path: Path | str | None,
    envelope_path: Path | str | None,
    mode: str,
    trust_store_path: Path | str | None,
    trust_state_path: Path | str | None,
    now: datetime | None,
    audit_log: Any,
    commit_state: bool,
    protect: Callable[[bytes], bytes] | None,
    unprotect: Callable[[bytes], bytes] | None,
    apply_acl_on_bootstrap: bool,
    precommit_validator: Callable[[dict[str, Any], dict[str, Any]], None] | None = None,
) -> VerifiedBundle:
    manifest_doc, catalog_doc = _read_registry_docs(
        Path(manifest_path) if manifest_path is not None else None,
        Path(catalog_path) if catalog_path is not None else None,
    )

    if mode == INTEGRITY_MODE_DEVELOPMENT_UNSIGNED:
        validate_registry_documents(manifest_doc, catalog_doc)
        try:
            _audit_write(
                audit_log,
                decision="accepted",
                reason_code=None,
                mode=mode,
                manifest_version=str(manifest_doc.get("manifest_version", "")),
                catalog_version=str(catalog_doc.get("registry_version", "")),
                integrity_status=INTEGRITY_STATUS_DEV_UNSIGNED,
            )
        except Exception:
            raise IntegrityError("integrity_audit_failed", "audit_write_failed")
        return VerifiedBundle(
            manifest_doc=copy.deepcopy(manifest_doc),
            catalog_doc=copy.deepcopy(catalog_doc),
            integrity_status=INTEGRITY_STATUS_DEV_UNSIGNED,
            mode=mode,
            manifest_version=str(manifest_doc.get("manifest_version", "")),
            catalog_version=str(catalog_doc.get("registry_version", "")),
        )

    clock_now = now or datetime.now(timezone.utc)
    if clock_now.tzinfo is None:
        clock_now = clock_now.replace(tzinfo=timezone.utc)
    else:
        clock_now = clock_now.astimezone(timezone.utc)

    # Envelope comes from the fixed operator-configured path, never from the
    # manifest integrity block. Read once into memory.
    env_path = resolve_envelope_path(envelope_path)
    envelope_doc = _read_envelope(env_path)
    env_digest = envelope_sha256(envelope_doc)
    env_publisher = envelope_doc["publisher_id"]
    env_key_id = envelope_doc["key_id"]
    env_manifest_version = envelope_doc["manifest_version"]
    env_catalog_version = envelope_doc["catalog_version"]

    # Digests and versions: bind manifest (without integrity) and catalog.
    try:
        computed_manifest = manifest_sha256(manifest_doc)
        computed_catalog = catalog_sha256(catalog_doc)
    except IntegrityError:
        raise
    if envelope_doc["manifest_sha256"] != computed_manifest:
        raise IntegrityError("integrity_digest_mismatch", "manifest")
    if envelope_doc["catalog_sha256"] != computed_catalog:
        raise IntegrityError("integrity_digest_mismatch", "catalog")
    if manifest_doc.get("manifest_version") != env_manifest_version:
        raise IntegrityError("integrity_version_mismatch", "manifest_version")
    if catalog_doc.get("registry_version") != env_catalog_version:
        raise IntegrityError("integrity_version_mismatch", "catalog_version")

    # Full schema/semantics before any Trust-State update.
    validate_registry_documents(manifest_doc, catalog_doc)

    store_path = _resolve_store_path(trust_store_path)
    state_path = _resolve_state_path(trust_state_path)

    # Missing state directory/file -> explicit bootstrap required (fail-closed).
    if not state_path.parent.exists() or not state_path.exists():
        raise IntegrityError("integrity_bootstrap_required", "trust_state_missing")

    protector = protect or _dpapi_protect
    unprotector = unprotect or _dpapi_unprotect

    with _trust_state_lock(state_path.parent / TRUST_STATE_LOCK_FILENAME):
        state_doc = _read_trust_state(state_path, unprotect=unprotector)
        if state_doc is None:
            raise IntegrityError("integrity_bootstrap_required", "trust_state_missing")
        store_doc = load_trust_store(store_path)
        publisher_entry, key_entry, pub_raw = check_signing_key(store_doc, env_publisher, env_key_id, clock_now)

        # Ed25519 signature over JCS(envelope without signature).
        try:
            signature_raw = b64url_decode_strict(envelope_doc["signature"], expected_len=64)
        except ValueError:
            raise IntegrityError("integrity_envelope_invalid", "signature")
        if not ed25519_verify_raw(pub_raw, envelope_signing_bytes(envelope_doc), signature_raw):
            raise IntegrityError("integrity_signature_invalid", env_key_id[:64])

        # Signatur gueltig, aber noch keine verbindliche Annahme. Runtime-
        # Kompatibilitaet und Registry-Initialisierbarkeit pruefen, BEVOR der
        # Trust State verglichen/fortgeschrieben wird (Anti-Rollback-Schutz:
        # ein nicht initialisierbarer Stand darf die Generation nicht erhoehen).
        try:
            _check_runtime_compatibility(manifest_doc)
            if precommit_validator is not None:
                precommit_validator(copy.deepcopy(manifest_doc), copy.deepcopy(catalog_doc))
        except IntegrityError as exc:
            try:
                _audit_write(
                    audit_log,
                    decision="rejected",
                    reason_code=exc.code,
                    mode=mode,
                    publisher_id=env_publisher,
                    key_id=env_key_id,
                    manifest_version=env_manifest_version,
                    catalog_version=env_catalog_version,
                    manifest_digest=computed_manifest,
                    catalog_digest=computed_catalog,
                    envelope_digest=env_digest,
                    integrity_status=INTEGRITY_STATUS_SIGNED,
                    signature_verified=True,
                    trust_state_committed=False,
                )
            except Exception:
                pass
            exc._audit_written = True
            raise

        # Trust-state compare (Read under the same cross-process lock).
        entry = state_doc["publishers"].get(env_publisher)
        exact_same = False
        if entry is not None:
            if _semver_key(env_manifest_version) < _semver_key(entry["highest_manifest_version"]) or _semver_key(
                env_catalog_version
            ) < _semver_key(entry["highest_catalog_version"]):
                raise IntegrityError("integrity_downgrade_denied", "version_lower")
            exact_same = (
                env_manifest_version == entry["highest_manifest_version"]
                and env_catalog_version == entry["highest_catalog_version"]
                and computed_manifest == entry["accepted_manifest_sha256"]
                and computed_catalog == entry["accepted_catalog_sha256"]
                and env_digest == entry["accepted_envelope_sha256"]
                and env_key_id == entry["accepted_key_id"]
            )
            if not exact_same:
                if env_manifest_version == entry["highest_manifest_version"] and computed_manifest != entry[
                    "accepted_manifest_sha256"
                ]:
                    raise IntegrityError("integrity_replay_denied", "manifest_same_version")
                if env_catalog_version == entry["highest_catalog_version"] and computed_catalog != entry[
                    "accepted_catalog_sha256"
                ]:
                    raise IntegrityError("integrity_replay_denied", "catalog_same_version")
                if (
                    env_manifest_version == entry["highest_manifest_version"]
                    and env_catalog_version == entry["highest_catalog_version"]
                ):
                    raise IntegrityError("integrity_replay_denied", "same_version_other_stand")

        # Retired keys/publishers are acceptable only for re-verifying the exact
        # same accepted stand (rotation transition); never for a new stand.
        if publisher_entry["status"] == "retired" and not exact_same:
            raise IntegrityError("integrity_key_retired", "publisher_retired")
        if key_entry["status"] == "retired" and not exact_same:
            raise IntegrityError("integrity_key_retired", "key_retired")

        # Build next state; generation unchanged on idempotent re-accept.
        now_iso = _iso(clock_now)
        new_state = copy.deepcopy(state_doc)
        prev_generation = 0
        if entry is not None:
            prev_generation = int(entry["generation"])
        if exact_same:
            new_state["publishers"][env_publisher]["last_verified_at_utc"] = now_iso
            generation = prev_generation
            updated = False
            idempotent = True
        else:
            generation = prev_generation + 1
            new_state["publishers"][env_publisher] = {
                "highest_manifest_version": env_manifest_version,
                "highest_catalog_version": env_catalog_version,
                "accepted_manifest_sha256": computed_manifest,
                "accepted_catalog_sha256": computed_catalog,
                "accepted_envelope_sha256": env_digest,
                "accepted_key_id": env_key_id,
                "generation": generation,
                "updated_at_utc": now_iso,
                "last_verified_at_utc": now_iso,
            }
            updated = True
            idempotent = False

        # Verbindlicher Trust-State-Commit VOR dem Acceptance-Audit, damit ein
        # fehlgeschlagener State-Write keinen irrefuehrenden Acceptance-Status
        # hinterlaesst. Bei Audit-Ausfall wird der vorherige State-Blob unter
        # demselben Lock atomar wiederhergestellt (Audit bleibt fail-closed).
        committed = bool(commit_state and (updated or idempotent))
        prior_blob: bytes | None = None
        if committed:
            try:
                prior_blob = state_path.read_bytes()
            except OSError:
                raise IntegrityError("integrity_trust_state_invalid", "state_read_failed")
            try:
                _write_trust_state_atomic(state_path, new_state, protect=protector)
            except IntegrityError as exc:
                exc._signature_verified = True
                raise
        try:
            _audit_write(
                audit_log,
                decision="accepted",
                reason_code=None,
                mode=mode,
                publisher_id=env_publisher,
                key_id=env_key_id,
                manifest_version=env_manifest_version,
                catalog_version=env_catalog_version,
                manifest_digest=computed_manifest,
                catalog_digest=computed_catalog,
                envelope_digest=env_digest,
                integrity_status=INTEGRITY_STATUS_SIGNED,
                signature_verified=True,
                trust_state_committed=committed,
            )
        except Exception:
            if committed and prior_blob is not None:
                _restore_trust_state_blob(state_path, prior_blob)
            raise IntegrityError("integrity_audit_failed", "audit_write_failed")

        return VerifiedBundle(
            manifest_doc=copy.deepcopy(manifest_doc),
            catalog_doc=copy.deepcopy(catalog_doc),
            integrity_status=INTEGRITY_STATUS_SIGNED,
            mode=mode,
            publisher_id=env_publisher,
            key_id=env_key_id,
            manifest_version=env_manifest_version,
            catalog_version=env_catalog_version,
            manifest_sha256=computed_manifest,
            catalog_sha256=computed_catalog,
            envelope_sha256=env_digest,
            issued_at_utc=envelope_doc["issued_at_utc"],
            trust_state_generation=generation,
            trust_state_updated=bool(commit_state),
            trust_state_idempotent=idempotent,
        )


__all__ = [
    "SCHEMA_ENVELOPE_V1",
    "SCHEMA_TRUST_STORE_V1",
    "SCHEMA_TRUST_STATE_V1",
    "ENVELOPE_DOCUMENT_TYPE",
    "ENVELOPE_CANONICALIZATION",
    "ENVELOPE_ALG",
    "ENVELOPE_FILENAME",
    "DEFAULT_ENVELOPE_PATH",
    "DEFAULT_TRUST_STORE_FILENAME",
    "DEFAULT_TRUST_STATE_FILENAME",
    "ENV_INTEGRITY_MODE",
    "ENV_TRUST_STORE_PATH",
    "ENV_TRUST_STATE_PATH",
    "INTEGRITY_MODE_PRODUCTION",
    "INTEGRITY_MODE_DEVELOPMENT_UNSIGNED",
    "INTEGRITY_STATUS_SIGNED",
    "INTEGRITY_STATUS_DEV_UNSIGNED",
    "IntegrityError",
    "VerifiedBundle",
    "parse_strict_json_bytes",
    "load_strict_json_file",
    "canonicalize_json",
    "manifest_without_integrity",
    "manifest_sha256",
    "catalog_sha256",
    "envelope_sha256",
    "envelope_signing_bytes",
    "b64url_encode",
    "b64url_decode_strict",
    "key_id_from_public_key_bytes",
    "spki_sha256_from_public_key_bytes",
    "ed25519_public_from_seed",
    "ed25519_sign_raw",
    "ed25519_verify_raw",
    "build_signed_envelope",
    "validate_registry_documents",
    "validate_envelope_document",
    "validate_trust_store_doc",
    "validate_trust_state_doc",
    "load_trust_store",
    "validate_protected_path",
    "resolve_envelope_path",
    "ensure_protected_directory",
    "bootstrap_trust_state",
    "resolve_integrity_mode",
    "verify_registry_bundle",
]
