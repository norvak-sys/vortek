"""Independent release approval: a reviewer's signature over exactly what will run.

The publisher signature says who assembled a release. This says that somebody with a different key
checked it. A release without it is refused at assembly, install, rollback and every signed start.

  candidate    canonical description of a release: source commits, every file, external trees, entry
               points and settings. It leaves out what changes when the same content is signed again
               (number, time, label) and the signatures themselves, so nothing refers to itself.
  attestation  the reviewer's Ed25519 signature over the SHA-256 of that description, with a verdict
  anchor       reviewer-trust.v1.json in the trust folder; `release.py` pins its hash in the
               DPAPI-protected release state

Nothing inside a release, a spec or an attestation can add or replace an anchor.

Boundary: whoever controls the owner's Windows account can change the anchor and its pin. The two keys
are only as separate as the places they are kept in.
"""

from __future__ import annotations

import hashlib
import re
from typing import Any

from .integrity import (
    B64URL_RE,
    ENVELOPE_ALG,
    ENVELOPE_CANONICALIZATION,
    KEY_ID_RE,
    PUBLISHER_ID_RE,
    IntegrityError,
    b64url_decode_strict,
    b64url_encode,
    canonicalize_json,
    ed25519_public_from_seed,
    ed25519_sign_raw,
    ed25519_verify_raw,
    key_id_from_public_key_bytes,
    spki_sha256_from_public_key_bytes,
)

APPROVAL_CONTRACT = "1.0.0"
CANDIDATE_SCHEMA = "vortek.release-candidate.v1"
ATTESTATION_SCHEMA = "vortek.release-attestation.v1"
ATTESTATION_DOCUMENT_TYPE = "vortek.release-attestation"   # domain separation from the release signature
REVIEWER_KEY_SCHEMA = "vortek.reviewer-key.v1"
REVIEWER_STORE_SCHEMA = "vortek.reviewer-trust.v1"
REVIEWER_ROLE = "release-reviewer"
ATTESTATION_FILE = "attestation.v1.json"
REVIEWER_STORE_FILE = "reviewer-trust.v1.json"
REGISTRY_SIGNATURE_PATH = "registry.sig.json"   # the only file of a release outside the candidate
VERDICTS = ("APPROVED", "REJECTED")

_SHA256 = re.compile(r"^[0-9a-f]{64}$")
_TIMESTAMP = re.compile(r"^\d{4}-\d\d-\d\dT\d\d:\d\d:\d\dZ$")
_ATTESTATION_FIELDS = frozenset({"schema", "document_type", "canonicalization", "alg", "approval_contract",
                                 "candidate_sha256", "verdict", "role", "reviewer_id", "key_id",
                                 "reviewed_at_utc", "report_sha256", "signature"})
_KEY_FIELDS = frozenset({"reviewer_id", "role", "key_id", "public_key", "spki_sha256"})


def _fail(code: str, detail: str = "") -> IntegrityError:
    return IntegrityError(code, detail[:200])


# ------------------------------------------------------------------ candidate
def candidate_document(release: dict[str, Any]) -> dict[str, Any]:
    """What a reviewer approves, derived only from a release document."""
    by_path = lambda item: item["path"]  # noqa: E731
    return {
        "schema": CANDIDATE_SCHEMA,
        "approval_contract": APPROVAL_CONTRACT,
        "release_schema": release["schema"],
        "components": sorted(({"name": c["name"], "commit": c["commit"]} for c in release["components"]),
                             key=lambda c: c["name"]),
        "entry": release["entry"],
        "settings": release["settings"],
        "files": sorted((f for f in release["files"] if f["path"] != REGISTRY_SIGNATURE_PATH), key=by_path),
        "external": sorted(({"root": e["root"], "files": sorted(e["files"], key=by_path)}
                            for e in release["external"]), key=lambda e: e["root"]),
    }


def candidate_digest(release: dict[str, Any]) -> str:
    return hashlib.sha256(canonicalize_json(candidate_document(release))).hexdigest()


# ------------------------------------------------------------------ reviewer keys
def reviewer_record(public: bytes, reviewer_id: str) -> dict[str, str]:
    """The public half of a reviewer key; what the owner registers."""
    return {"reviewer_id": reviewer_id, "role": REVIEWER_ROLE,
            "key_id": key_id_from_public_key_bytes(public), "public_key": b64url_encode(public),
            "spki_sha256": spki_sha256_from_public_key_bytes(public)}


def check_reviewer_record(record: Any) -> bytes:
    """The raw public key of a record whose names all belong to that key."""
    code = "release_reviewer_invalid"
    if not isinstance(record, dict) or set(record) != _KEY_FIELDS or record["role"] != REVIEWER_ROLE:
        raise _fail(code, "fields")
    if not isinstance(record["reviewer_id"], str) or not PUBLISHER_ID_RE.match(record["reviewer_id"]):
        raise _fail(code, "reviewer_id")
    try:
        public = b64url_decode_strict(record["public_key"], expected_len=32)
    except (ValueError, TypeError):
        raise _fail(code, "public_key") from None
    if record != reviewer_record(public, record["reviewer_id"]):
        raise _fail(code, "key_does_not_match_its_names")
    return public


def check_reviewer_store(store: Any) -> None:
    code = "release_reviewer_invalid"
    if (not isinstance(store, dict) or set(store) != {"schema", "reviewers"}
            or store["schema"] != REVIEWER_STORE_SCHEMA or not isinstance(store["reviewers"], list)):
        raise _fail(code, "store_fields")
    seen: set[str] = set()
    for entry in store["reviewers"]:
        if not isinstance(entry, dict) or entry.get("status") not in ("active", "revoked"):
            raise _fail(code, "store_entry")
        check_reviewer_record({k: v for k, v in entry.items() if k != "status"})
        if entry["key_id"] in seen:
            raise _fail(code, "duplicate_key")
        seen.add(entry["key_id"])


def publisher_key_ids(publisher_store: dict[str, Any]) -> set[str]:
    """Every key the publisher side has, whatever its status: none of them may approve."""
    return {key_id_from_public_key_bytes(b64url_decode_strict(k["public_key"], expected_len=32))
            for p in publisher_store["publishers"] for k in p["keys"]}


# ------------------------------------------------------------------ attestation
def sign_attestation(candidate_sha256: str, *, private_seed: bytes, reviewer_id: str, verdict: str,
                     reviewed_at_utc: str, report_sha256: str | None = None) -> dict[str, Any]:
    public = ed25519_public_from_seed(private_seed)
    document = {
        "schema": ATTESTATION_SCHEMA, "document_type": ATTESTATION_DOCUMENT_TYPE,
        "canonicalization": ENVELOPE_CANONICALIZATION, "alg": ENVELOPE_ALG,
        "approval_contract": APPROVAL_CONTRACT, "candidate_sha256": candidate_sha256, "verdict": verdict,
        "role": REVIEWER_ROLE, "reviewer_id": reviewer_id, "key_id": key_id_from_public_key_bytes(public),
        "reviewed_at_utc": reviewed_at_utc, "report_sha256": report_sha256,
    }
    document["signature"] = b64url_encode(ed25519_sign_raw(private_seed, canonicalize_json(document)))
    check_attestation_form(document)
    return document


def check_attestation_form(doc: Any) -> None:
    code = "release_attestation_invalid"
    if not isinstance(doc, dict) or set(doc) != _ATTESTATION_FIELDS:
        raise _fail(code, "fields")
    if (doc["schema"] != ATTESTATION_SCHEMA or doc["document_type"] != ATTESTATION_DOCUMENT_TYPE
            or doc["canonicalization"] != ENVELOPE_CANONICALIZATION or doc["alg"] != ENVELOPE_ALG):
        raise _fail(code, "constants")
    if doc["approval_contract"] != APPROVAL_CONTRACT:
        raise _fail(code, "approval_contract")
    if doc["role"] != REVIEWER_ROLE or doc["verdict"] not in VERDICTS:
        raise _fail(code, "role_or_verdict")
    if not isinstance(doc["candidate_sha256"], str) or not _SHA256.match(doc["candidate_sha256"]):
        raise _fail(code, "candidate_sha256")
    if not isinstance(doc["key_id"], str) or not KEY_ID_RE.match(doc["key_id"]):
        raise _fail(code, "key_id")
    if not isinstance(doc["reviewer_id"], str) or not PUBLISHER_ID_RE.match(doc["reviewer_id"]):
        raise _fail(code, "reviewer_id")
    if not isinstance(doc["reviewed_at_utc"], str) or not _TIMESTAMP.match(doc["reviewed_at_utc"]):
        raise _fail(code, "reviewed_at_utc")
    report = doc["report_sha256"]
    if report is not None and not (isinstance(report, str) and _SHA256.match(report)):
        raise _fail(code, "report_sha256")
    if not isinstance(doc["signature"], str) or not B64URL_RE.match(doc["signature"]):
        raise _fail(code, "signature")


def verify_attestation(doc: Any, candidate_sha256: str, *, reviewers: dict[str, Any],
                       publisher_store: dict[str, Any]) -> dict[str, Any]:
    """`reviewers` must already be the pinned anchor. Returns the reviewer entry."""
    check_attestation_form(doc)
    entry = next((r for r in reviewers["reviewers"] if r["key_id"] == doc["key_id"]), None)
    if entry is None or entry["reviewer_id"] != doc["reviewer_id"]:
        raise _fail("release_reviewer_unknown", doc["key_id"])
    if entry["key_id"] in publisher_key_ids(publisher_store):
        raise _fail("release_reviewer_not_independent", "reviewer_key_is_a_publisher_key")
    if entry["status"] != "active":
        raise _fail("release_reviewer_revoked", entry["key_id"])
    unsigned = {k: v for k, v in doc.items() if k != "signature"}
    try:
        signature = b64url_decode_strict(doc["signature"], expected_len=64)
    except ValueError:
        raise _fail("release_attestation_invalid", "signature_encoding") from None
    public = b64url_decode_strict(entry["public_key"], expected_len=32)
    if not ed25519_verify_raw(public, canonicalize_json(unsigned), signature):
        raise _fail("release_attestation_invalid", "signature")
    if doc["candidate_sha256"] != candidate_sha256:
        raise _fail("release_attestation_candidate_mismatch",
                    f"approved {doc['candidate_sha256'][:16]}, this is {candidate_sha256[:16]}")
    if doc["verdict"] != "APPROVED":
        raise _fail("release_attestation_rejected", doc["reviewer_id"])
    return entry
