"""AD04 release integrity: one signed list of every file a runtime session may execute.

Same publisher key, trust store, Ed25519 + RFC 8785 rules and protected folder as the registry
envelope in `integrity.py`; only the signed document differs. A release folder holds

  release.json      what was assembled: entry points, settings, every file with its SHA-256
  release.sig.json  signature over the canonical release.json
  attestation.v1.json  an independent reviewer's signature over the content (`attestation.py`)
  ...               exactly the listed files, nothing else

Verification is fail-closed: unknown publisher or key, any changed, missing or additional file, a
reparse point, or a release older than the accepted one rejects the whole folder. Nothing here
grants permissions, consent or actions.

Boundary: DPAPI and ACLs protect against other Windows users, not against code already running as
this user. The interpreter, its packages, model weights and Ollama are prerequisites outside the
release.
"""

from __future__ import annotations

import ast
import copy
import hashlib
import json
import os
import re
import stat
from dataclasses import dataclass, field
from datetime import datetime, timezone
from pathlib import Path
from typing import Any, BinaryIO, Callable

from .attestation import (
    ATTESTATION_FILE,
    REGISTRY_SIGNATURE_PATH,
    REVIEWER_STORE_FILE,
    REVIEWER_STORE_SCHEMA,
    candidate_digest,
    check_reviewer_record,
    check_reviewer_store,
    publisher_key_ids,
    verify_attestation,
)
from .integrity import (
    B64URL_RE,
    ENVELOPE_ALG,
    ENVELOPE_CANONICALIZATION,
    KEY_ID_RE,
    MAX_JSON_BYTES,
    PUBLISHER_ID_RE,
    TRUST_STATE_LOCK_FILENAME,
    IntegrityError,
    _dpapi_protect,
    _dpapi_unprotect,
    _trust_state_lock,
    b64url_decode_strict,
    b64url_encode,
    canonicalize_json,
    check_signing_key,
    default_trust_dir,
    ed25519_public_from_seed,
    ed25519_sign_raw,
    ed25519_verify_raw,
    ensure_protected_directory,
    key_id_from_public_key_bytes,
    load_trust_store,
    parse_strict_json_bytes,
    read_bytes_once,
    replace_file_atomic,
    validate_protected_path,
)

RELEASE_SCHEMA = "vortek.release.v2"   # v2: needs an independent attestation
SIGNATURE_SCHEMA = "vortek.release-signature.v1"
SIGNATURE_DOCUMENT_TYPE = "vortek.release-signature"   # domain separation from the registry envelope
STATE_SCHEMA = "vortek.release-state.v2"   # v2: pins the reviewer anchor
RELEASE_FILE = "release.json"
SIGNATURE_FILE = "release.sig.json"
STATE_FILE = "release-state.v1.json"
RESERVED_FILES = (RELEASE_FILE, SIGNATURE_FILE, ATTESTATION_FILE)
STORE_FILE = "trust-store.v1.json"

# tests/fixtures/ad04: its private seed is in the repository. Never acceptable for a release.
TEST_KEY_ID = "kid_fK_5Pq8n8klJZq5mqBmIeTwLrqaRsR5vvjVKPBKAdrI"

_SHA256 = re.compile(r"^[0-9a-f]{64}$")
_TIMESTAMP = re.compile(r"^\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d(\.\d+)?Z$")
_RELEASE_FIELDS = frozenset({"schema", "release_sequence", "release_label", "created_at_utc", "rollback_of",
                             "entry", "settings", "components", "files", "external"})
_SIGNATURE_FIELDS = frozenset({"schema", "document_type", "canonicalization", "alg", "key_id", "publisher_id",
                               "release_sequence", "release_sha256", "issued_at_utc", "signature"})
_ENTRY_FIELDS = frozenset({"platform_root", "gateway_exe", "gateway_config", "jarvis_exe", "voice_root",
                           "registry_signature"})
# No mode and no consent here: cloud consent is given per session by the owner and never stored.
_SETTINGS_FIELDS = frozenset({"identity", "model", "model_digest", "voice_profile", "voice_performance",
                              "vram_model_catalog", "rtdi_adapter_addr", "rtdi_semantic_model",
                              "tts_decoder_profile"})
_DECODER_CATALOG = "v06a_hf02/audio_runtime/model_catalog.py"
_STATE_FIELDS = frozenset({"schema", "publisher_id", "highest_sequence", "accepted_release_sha256",
                           "accepted_envelope_sha256", "accepted_key_id", "updated_at_utc",
                           "reviewer_anchor_sha256"})
_COMMIT = re.compile(r"^[0-9a-f]{40}$")
_MAX_FILES = 6000


def _fail(code: str, detail: str = "") -> IntegrityError:
    return IntegrityError(code, detail[:200])


def _is_int(value: Any) -> bool:
    return isinstance(value, int) and not isinstance(value, bool)


def check_relative_path(value: Any, detail: str = "path") -> str:
    """A release path: relative, forward slashes, no traversal, nothing Windows would rewrite."""
    if (not isinstance(value, str) or not value or len(value) > 240 or "\\" in value or ":" in value
            or value.startswith("/")
            or any(part in ("", ".", "..") or part != part.rstrip(". ") or any(ord(c) < 32 for c in part)
                   for part in value.split("/"))):
        raise _fail("release_document_invalid", f"{detail}:{value!r}")
    return value


def _check_file_list(items: Any, detail: str) -> list[dict[str, Any]]:
    if not isinstance(items, list) or len(items) > _MAX_FILES:
        raise _fail("release_document_invalid", detail)
    seen: set[str] = set()
    for item in items:
        if not isinstance(item, dict) or set(item) != {"path", "sha256", "bytes"}:
            raise _fail("release_document_invalid", f"{detail}_fields")
        path = check_relative_path(item["path"], detail)
        if path.casefold() in seen:
            raise _fail("release_document_invalid", f"{detail}_duplicate:{path}")
        seen.add(path.casefold())
        if not isinstance(item["sha256"], str) or not _SHA256.match(item["sha256"]):
            raise _fail("release_document_invalid", f"{detail}_sha256:{path}")
        if not _is_int(item["bytes"]) or item["bytes"] < 0:
            raise _fail("release_document_invalid", f"{detail}_bytes:{path}")
    return items


def voice_decoder_profile(voice_root: Path) -> str:
    """The TTS decoder a voice tree really starts, read without executing it. Anything that cannot be
    shown to be the windowed decoder counts as "cuda_perf", which has the larger VRAM budget."""
    try:
        tree = ast.parse((Path(voice_root) / _DECODER_CATALOG).read_text(encoding="utf-8"))
        for node in ast.walk(tree):
            if not isinstance(node, ast.Call):
                continue
            values = {k.arg: k.value for k in node.keywords}
            if "model_id" in values and ast.literal_eval(values["model_id"]) == "qwen17-base":
                options = ast.literal_eval(values["session_options"])
                return "windowed" if options.get("qwen3_tts.stream_decoder") == "windowed" else "cuda_perf"
    except (OSError, ValueError, SyntaxError, KeyError, AttributeError):
        pass
    return "cuda_perf"


def validate_settings(settings: Any) -> None:
    if not isinstance(settings, dict) or set(settings) != _SETTINGS_FIELDS:
        raise _fail("release_document_invalid", "settings_fields")
    if settings["identity"] not in ("legacy", "strict"):
        raise _fail("release_document_invalid", "settings_identity")
    for name in ("model", "voice_profile"):
        if not isinstance(settings[name], str) or not re.match(r"^[A-Za-z0-9._:/-]{1,128}$", settings[name]):
            raise _fail("release_document_invalid", f"settings_{name}")
    if settings["voice_performance"] not in ("quality", "balanced", "gaming", "eco"):
        raise _fail("release_document_invalid", "settings_voice_performance")
    if settings["tts_decoder_profile"] not in ("cuda_perf", "windowed"):
        raise _fail("release_document_invalid", "settings_tts_decoder_profile")
    digest = settings["model_digest"]
    if digest is not None and (not isinstance(digest, str) or not _SHA256.match(digest)):
        raise _fail("release_document_invalid", "settings_model_digest")
    catalog = settings["vram_model_catalog"]
    if catalog is not None and not (isinstance(catalog, dict) and all(
            isinstance(k, str) and k and _is_int(v) and 0 <= v <= 100_000 for k, v in catalog.items())):
        raise _fail("release_document_invalid", "settings_vram_model_catalog")
    for name in ("rtdi_adapter_addr", "rtdi_semantic_model"):
        value = settings[name]
        if value is not None and not (isinstance(value, str) and re.match(r"^[A-Za-z0-9._:/-]{1,128}$", value)):
            raise _fail("release_document_invalid", f"settings_{name}")
    addr = settings["rtdi_adapter_addr"]
    if addr is not None and not re.match(r"^127\.0\.0\.1:\d{1,5}$", addr):
        raise _fail("release_document_invalid", "settings_rtdi_adapter_not_loopback")


def validate_release_document(doc: Any) -> None:
    if not isinstance(doc, dict) or set(doc) != _RELEASE_FIELDS or doc["schema"] != RELEASE_SCHEMA:
        raise _fail("release_document_invalid", "release_fields")
    if not _is_int(doc["release_sequence"]) or doc["release_sequence"] < 1:
        raise _fail("release_document_invalid", "release_sequence")
    rollback = doc["rollback_of"]
    if rollback is not None and not (_is_int(rollback) and 1 <= rollback < doc["release_sequence"]):
        raise _fail("release_document_invalid", "rollback_of")
    if not isinstance(doc["release_label"], str) or not 1 <= len(doc["release_label"]) <= 80:
        raise _fail("release_document_invalid", "release_label")
    if not isinstance(doc["created_at_utc"], str) or not _TIMESTAMP.match(doc["created_at_utc"]):
        raise _fail("release_document_invalid", "created_at_utc")
    validate_settings(doc["settings"])
    components = doc["components"]
    if not isinstance(components, list) or not all(
            isinstance(c, dict) and set(c) == {"name", "source", "commit"}
            and all(isinstance(c[k], str) for k in ("name", "source", "commit"))
            and _COMMIT.match(c["commit"]) for c in components) \
            or len({c["name"] for c in components}) != len(components):
        raise _fail("release_document_invalid", "components")
    files = _check_file_list(doc["files"], "files")
    paths = {item["path"] for item in files}
    if {p.casefold() for p in paths} & set(RESERVED_FILES):
        raise _fail("release_document_invalid", "files_reserved_name")
    entry = doc["entry"]
    if not isinstance(entry, dict) or set(entry) != _ENTRY_FIELDS:
        raise _fail("release_document_invalid", "entry_fields")
    if entry["registry_signature"] != REGISTRY_SIGNATURE_PATH:   # it is outside the approved content
        raise _fail("release_document_invalid", "entry_registry_signature")
    for name in ("gateway_exe", "gateway_config", "jarvis_exe", "registry_signature"):
        if entry[name] not in paths:
            raise _fail("release_artifact_missing", f"entry_{name}:{entry[name]}")
    for name, needed in (("platform_root", "scripts/vortek_runtime.py"),
                         ("voice_root", "voice-engine/target/release/ferrum-voice.exe")):
        root = entry[name]
        if root is None and name == "voice_root":
            continue
        check_relative_path(root, f"entry_{name}")
        if f"{root}/{needed}" not in paths:
            raise _fail("release_artifact_missing", f"entry_{name}:{root}/{needed}")
    external = doc["external"]
    if not isinstance(external, list):
        raise _fail("release_document_invalid", "external")
    for item in external:
        if not isinstance(item, dict) or set(item) != {"root", "files"} or not isinstance(item["root"], str):
            raise _fail("release_document_invalid", "external_fields")
        if not (item["root"].startswith("~/") or Path(item["root"]).is_absolute()):
            raise _fail("release_document_invalid", "external_root_relative")
        _check_file_list(item["files"], "external_files")


def validate_signature_document(doc: Any) -> None:
    code = "release_signature_invalid"
    if not isinstance(doc, dict) or set(doc) != _SIGNATURE_FIELDS:
        raise _fail(code, "fields")
    if (doc["schema"] != SIGNATURE_SCHEMA or doc["document_type"] != SIGNATURE_DOCUMENT_TYPE
            or doc["canonicalization"] != ENVELOPE_CANONICALIZATION or doc["alg"] != ENVELOPE_ALG):
        raise _fail(code, "constants")
    if not isinstance(doc["key_id"], str) or not KEY_ID_RE.match(doc["key_id"]):
        raise _fail(code, "key_id")
    if not isinstance(doc["publisher_id"], str) or not PUBLISHER_ID_RE.match(doc["publisher_id"]):
        raise _fail(code, "publisher_id")
    if not _is_int(doc["release_sequence"]) or not isinstance(doc["release_sha256"], str) \
            or not _SHA256.match(doc["release_sha256"]):
        raise _fail(code, "release_binding")
    if not isinstance(doc["issued_at_utc"], str) or not _TIMESTAMP.match(doc["issued_at_utc"]):
        raise _fail(code, "issued_at_utc")
    if not isinstance(doc["signature"], str) or not B64URL_RE.match(doc["signature"]):
        raise _fail(code, "signature")


def release_digest(doc: dict[str, Any]) -> str:
    return hashlib.sha256(canonicalize_json(doc)).hexdigest()


def sign_release(doc: dict[str, Any], *, private_seed: bytes, publisher_id: str, issued_at_utc: str) -> dict[str, Any]:
    validate_release_document(doc)
    signature = {
        "schema": SIGNATURE_SCHEMA, "document_type": SIGNATURE_DOCUMENT_TYPE,
        "canonicalization": ENVELOPE_CANONICALIZATION, "alg": ENVELOPE_ALG,
        "key_id": key_id_from_public_key_bytes(ed25519_public_from_seed(private_seed)),
        "publisher_id": publisher_id, "release_sequence": doc["release_sequence"],
        "release_sha256": release_digest(doc), "issued_at_utc": issued_at_utc,
    }
    signature["signature"] = b64url_encode(ed25519_sign_raw(private_seed, canonicalize_json(signature)))
    validate_signature_document(signature)
    return signature


# ------------------------------------------------------------------ files
def _open_pinned(path: Path) -> BinaryIO:
    """Read handle that denies others write and delete while it is open: the bytes checked are the
    bytes a later process loads."""
    if os.name != "nt":
        return open(path, "rb")
    import ctypes
    import msvcrt
    from ctypes import wintypes

    create = ctypes.WinDLL("kernel32", use_last_error=True).CreateFileW
    create.restype = wintypes.HANDLE
    create.argtypes = [wintypes.LPCWSTR, wintypes.DWORD, wintypes.DWORD, wintypes.LPVOID, wintypes.DWORD,
                       wintypes.DWORD, wintypes.HANDLE]
    handle = create(str(path), 0x80000000, 0x1, None, 3, 0x80, None)   # GENERIC_READ, FILE_SHARE_READ, OPEN_EXISTING
    if handle == wintypes.HANDLE(-1).value:
        raise OSError(ctypes.get_last_error(), "open_failed", str(path))
    return os.fdopen(msvcrt.open_osfhandle(handle, os.O_RDONLY | os.O_BINARY), "rb")


def hash_stream(handle: BinaryIO) -> tuple[str, int]:
    digest, size = hashlib.sha256(), 0
    while chunk := handle.read(1 << 20):
        digest.update(chunk)
        size += len(chunk)
    return digest.hexdigest(), size


def _is_reparse(info: os.stat_result) -> bool:
    return stat.S_ISLNK(info.st_mode) or bool(getattr(info, "st_file_attributes", 0) & 0x400)


def list_tree(root: Path) -> list[str]:
    """Every file below `root`, forward slashes. Links and junctions are refused, not followed."""
    found: list[str] = []
    pending = [root]
    while pending:
        folder = pending.pop()
        with os.scandir(folder) as entries:
            for entry in entries:
                info = entry.stat(follow_symlinks=False)
                relative = Path(entry.path).relative_to(root).as_posix()
                if _is_reparse(info):
                    raise _fail("release_reparse_point", relative)
                if stat.S_ISDIR(info.st_mode):
                    pending.append(Path(entry.path))
                else:
                    found.append(relative)
                    if len(found) > _MAX_FILES:
                        raise _fail("release_artifact_unexpected", "too_many_files")
    return sorted(found)


def _verify_tree(root: Path, expected: list[dict[str, Any]], pins: list[BinaryIO] | None,
                 reserved: tuple[str, ...] = (), label: str = "") -> None:
    try:
        if _is_reparse(os.lstat(root)):
            raise _fail("release_reparse_point", label or str(root))
        present = list_tree(root)
    except OSError:
        raise _fail("release_artifact_missing", label or str(root)) from None
    wanted = {item["path"]: item for item in expected}
    unexpected = sorted(set(present) - set(wanted) - set(reserved))
    if unexpected:
        raise _fail("release_artifact_unexpected", f"{label}{unexpected[0]} (+{len(unexpected) - 1})")
    missing = sorted(set(wanted) - set(present))
    if missing:
        raise _fail("release_artifact_missing", f"{label}{missing[0]} (+{len(missing) - 1})")
    for path, item in sorted(wanted.items()):
        try:
            handle = _open_pinned(root / path)
        except OSError:
            raise _fail("release_artifact_unreadable", f"{label}{path}") from None
        try:
            digest, size = hash_stream(handle)
        finally:
            if pins is None:
                handle.close()
            else:
                pins.append(handle)
        if size != item["bytes"] or digest != item["sha256"]:
            raise _fail("release_artifact_modified", f"{label}{path}")


def external_root(value: str) -> Path:
    return Path.home() / value[2:] if value.startswith("~/") else Path(value)


# ------------------------------------------------------------------ state
def _trust_paths(trust_dir: Path | str | None) -> tuple[Path, Path]:
    folder = Path(trust_dir) if trust_dir is not None else default_trust_dir()
    store = validate_protected_path(folder / STORE_FILE, code="integrity_trust_store_invalid", label="trust_store")
    state = validate_protected_path(folder / STATE_FILE, code="integrity_trust_state_invalid", label="release_state")
    return store, state


def _validate_state(doc: Any) -> None:
    code = "integrity_trust_state_invalid"
    if not isinstance(doc, dict) or set(doc) != _STATE_FIELDS or doc["schema"] != STATE_SCHEMA:
        raise _fail(code, "release_state_fields")
    if not _is_int(doc["highest_sequence"]) or doc["highest_sequence"] < 0:
        raise _fail(code, "release_state_sequence")


def read_release_state(trust_dir: Path | str | None = None) -> dict[str, Any]:
    """The accepted release floor. Missing or damaged means fail closed, never a fresh start."""
    _store, path = _trust_paths(trust_dir)
    if not path.exists():
        raise _fail("integrity_bootstrap_required", "release_state_missing")
    blob = read_bytes_once(path, code="integrity_trust_state_invalid", label="release_state")
    try:
        doc = parse_strict_json_bytes(_dpapi_unprotect(blob), label="release_state")
    except IntegrityError as exc:
        raise _fail("integrity_trust_state_invalid", f"release_state:{exc.detail}") from None
    _validate_state(doc)
    return doc


def _write_state(path: Path, doc: dict[str, Any]) -> None:
    _validate_state(doc)
    raw = json.dumps(doc, sort_keys=True, separators=(",", ":")).encode("utf-8")
    replace_file_atomic(path, _dpapi_protect(raw), code="integrity_trust_state_invalid",
                        detail="release_state_write_failed")


def bootstrap_release_state(trust_dir: Path | str | None = None, *, confirm: bool = False) -> None:
    if confirm is not True:
        raise _fail("integrity_bootstrap_required", "explicit_confirmation_required")
    _store, path = _trust_paths(trust_dir)
    ensure_protected_directory(path.parent, code="integrity_trust_state_invalid")
    with _trust_state_lock(path.parent / TRUST_STATE_LOCK_FILENAME):
        if path.exists():
            raise _fail("integrity_trust_state_invalid", "release_state_already_bootstrapped")
        _write_state(path, {"schema": STATE_SCHEMA, "publisher_id": None, "highest_sequence": 0,
                            "accepted_release_sha256": None, "accepted_envelope_sha256": None,
                            "accepted_key_id": None, "updated_at_utc": None, "reviewer_anchor_sha256": None})


# ------------------------------------------------------------------ reviewer anchor
def _anchor_digest(store: dict[str, Any]) -> str:
    return hashlib.sha256(canonicalize_json(store)).hexdigest()


def read_reviewers(trust_dir: Path | str | None = None,
                   state: dict[str, Any] | None = None) -> dict[str, Any]:
    """The registered reviewers, only if the file still is the one the owner registered."""
    store_path, state_path = _trust_paths(trust_dir)
    pinned = (state or read_release_state(state_path.parent))["reviewer_anchor_sha256"]
    path = store_path.parent / REVIEWER_STORE_FILE
    if pinned is None:
        if path.exists():
            raise _fail("release_reviewer_anchor_changed", "a_reviewer_file_that_was_never_registered")
        raise _fail("release_reviewer_unknown", "no_reviewer_registered")
    if not path.is_file():
        raise _fail("release_reviewer_anchor_changed", "reviewer_file_missing")
    store = _load_json(path, "release_reviewer_invalid", "reviewers")
    if _anchor_digest(store) != pinned:
        raise _fail("release_reviewer_anchor_changed", "reviewer_file_was_replaced_or_edited")
    check_reviewer_store(store)
    return store


def _change_reviewers(trust_dir: Path | str | None, change: Callable[[dict, dict], None]) -> None:
    store_path, state_path = _trust_paths(trust_dir)
    with _trust_state_lock(state_path.parent / TRUST_STATE_LOCK_FILENAME):
        state = read_release_state(state_path.parent)
        path = store_path.parent / REVIEWER_STORE_FILE
        if state["reviewer_anchor_sha256"] is None and not path.exists():
            store = {"schema": REVIEWER_STORE_SCHEMA, "reviewers": []}
        else:
            store = read_reviewers(state_path.parent, state)
        change(store, load_trust_store(store_path))
        check_reviewer_store(store)
        replace_file_atomic(path, (json.dumps(store, indent=2, sort_keys=True) + "\n").encode("utf-8"),
                            code="release_reviewer_invalid", detail="reviewer_write_failed")
        _write_state(state_path, dict(state, reviewer_anchor_sha256=_anchor_digest(store)))


def register_reviewer(record: dict[str, Any], *, fingerprint: str,
                      trust_dir: Path | str | None = None) -> None:
    """Owner action. `fingerprint` is what the reviewer told the owner by another way than the file."""
    check_reviewer_record(record)
    if fingerprint != record["spki_sha256"]:
        raise _fail("release_reviewer_invalid", "fingerprint_does_not_match_the_key_file")

    def add(store: dict, publishers: dict) -> None:
        if record["key_id"] == TEST_KEY_ID:
            raise _fail("release_test_key", "reviewer")
        if record["key_id"] in publisher_key_ids(publishers):
            raise _fail("release_reviewer_not_independent", "reviewer_key_is_a_publisher_key")
        if any(r["key_id"] == record["key_id"] for r in store["reviewers"]):
            raise _fail("release_reviewer_invalid", "already_registered_or_revoked")
        store["reviewers"].append(dict(record, status="active"))

    _change_reviewers(trust_dir, add)


def revoke_reviewer(key_id: str, *, trust_dir: Path | str | None = None) -> None:
    def revoke(store: dict, _publishers: dict) -> None:
        entry = next((r for r in store["reviewers"] if r["key_id"] == key_id), None)
        if entry is None:
            raise _fail("release_reviewer_unknown", key_id)
        entry["status"] = "revoked"

    _change_reviewers(trust_dir, revoke)


def check_approval(release_doc: dict[str, Any], attestation: Any, *,
                   trust_dir: Path | str | None = None, state: dict[str, Any] | None = None) -> str:
    """The reviewer's key id, if this exact content was approved; fail closed otherwise."""
    store_path, _state = _trust_paths(trust_dir)
    entry = verify_attestation(attestation, candidate_digest(release_doc),
                               reviewers=read_reviewers(trust_dir, state),
                               publisher_store=load_trust_store(store_path))
    return entry["key_id"]


# ------------------------------------------------------------------ verify
@dataclass
class VerifiedRelease:
    folder: Path
    doc: dict[str, Any]
    publisher_id: str
    key_id: str
    release_sha256: str = ""
    envelope_sha256: str = ""
    pins: list[BinaryIO] = field(default_factory=list)

    def path(self, entry: str) -> Path | None:
        value = self.doc["entry"][entry]
        return None if value is None else self.folder / value

    def sha256_of(self, entry: str) -> str:
        wanted = self.doc["entry"][entry]
        return next(item["sha256"] for item in self.doc["files"] if item["path"] == wanted)

    def close(self) -> None:
        for handle in self.pins:
            handle.close()
        self.pins.clear()

    def __enter__(self) -> "VerifiedRelease":
        return self

    def __exit__(self, *_exc: object) -> None:
        self.close()


def _load_json(path: Path, code: str, label: str) -> Any:
    raw = read_bytes_once(path, code=code, label=label, max_bytes=MAX_JSON_BYTES)
    try:
        return parse_strict_json_bytes(raw, label=label)
    except IntegrityError as exc:
        raise _fail(code, f"{label}:{exc.detail}") from None


def verify_release(folder: Path | str, *, trust_dir: Path | str | None = None, commit: bool = False,
                   pin: bool = False, enforce_sequence: bool = True,
                   now: datetime | None = None,
                   log: Callable[[str], None] | None = None) -> VerifiedRelease:
    """Signature, anti-rollback and every byte. `commit` records the release as the new floor, only
    after everything passed. `pin` keeps the files locked against change until `close()`.
    `enforce_sequence=False` is for reading an older release as the source of a signed rollback."""
    folder = Path(folder).resolve()
    doc = _load_json(folder / RELEASE_FILE, "release_document_invalid", "release")
    signature = _load_json(folder / SIGNATURE_FILE, "release_signature_invalid", "signature")
    validate_release_document(doc)
    validate_signature_document(signature)
    digest = release_digest(doc)
    if signature["release_sha256"] != digest or signature["release_sequence"] != doc["release_sequence"]:
        raise _fail("release_signature_invalid", "release_binding_mismatch")

    store_path, state_path = _trust_paths(trust_dir)
    if not state_path.exists():
        raise _fail("integrity_bootstrap_required", "release_state_missing")
    clock = (now or datetime.now(timezone.utc)).astimezone(timezone.utc)
    pins: list[BinaryIO] = []
    try:
        with _trust_state_lock(state_path.parent / TRUST_STATE_LOCK_FILENAME):
            state = read_release_state(state_path.parent)
            store = load_trust_store(store_path)
            if any(k["key_id"] == TEST_KEY_ID for p in store["publishers"] for k in p["keys"]):
                raise _fail("release_test_key", "trust_store_contains_the_public_test_key")
            publisher, key, public = check_signing_key(store, signature["publisher_id"], signature["key_id"], clock)
            unsigned = {k: v for k, v in signature.items() if k != "signature"}
            try:
                raw = b64url_decode_strict(signature["signature"], expected_len=64)
            except ValueError:
                raise _fail("release_signature_invalid", "signature_encoding") from None
            if not ed25519_verify_raw(public, canonicalize_json(unsigned), raw):
                raise _fail("integrity_signature_invalid", signature["key_id"])

            envelope_digest = hashlib.sha256(canonicalize_json(signature)).hexdigest()
            sequence = doc["release_sequence"]
            exact_same = (sequence == state["highest_sequence"] and digest == state["accepted_release_sha256"]
                          and envelope_digest == state["accepted_envelope_sha256"])
            if enforce_sequence:
                if sequence < state["highest_sequence"]:
                    raise _fail("integrity_downgrade_denied",
                                f"release {sequence} < accepted {state['highest_sequence']}")
                if sequence == state["highest_sequence"] and not exact_same:
                    raise _fail("integrity_replay_denied", f"release {sequence}: same number, other content")
                if "retired" in (publisher["status"], key["status"]) and not exact_same:
                    raise _fail("integrity_key_retired", signature["key_id"])

            if not (folder / ATTESTATION_FILE).is_file():
                raise _fail("release_attestation_missing", ATTESTATION_FILE)
            check_approval(doc, _load_json(folder / ATTESTATION_FILE, "release_attestation_invalid", "attestation"),
                           trust_dir=state_path.parent, state=state)
            _verify_tree(folder, doc["files"], pins if pin else None, reserved=RESERVED_FILES)
            for item in doc["external"]:
                _verify_tree(external_root(item["root"]), item["files"], pins if pin else None,
                             label=f"{item['root']}/")

    except BaseException:
        for handle in pins:
            handle.close()
        raise
    verified = VerifiedRelease(folder=folder, doc=copy.deepcopy(doc), publisher_id=signature["publisher_id"],
                               key_id=signature["key_id"], release_sha256=digest,
                               envelope_sha256=envelope_digest, pins=pins)
    if commit and enforce_sequence:
        try:
            accept_release(verified, trust_dir=trust_dir, now=clock, log=log)
        except BaseException:
            verified.close()
            raise
    return verified


def accept_release(release: VerifiedRelease, *, trust_dir: Path | str | None = None,
                   now: datetime | None = None, log: Callable[[str], None] | None = None) -> None:
    """Record an already verified release as the new floor. The floor is re-read under the lock."""
    _store, state_path = _trust_paths(trust_dir)
    sequence = release.doc["release_sequence"]
    with _trust_state_lock(state_path.parent / TRUST_STATE_LOCK_FILENAME):
        state = read_release_state(state_path.parent)
        if (sequence == state["highest_sequence"] and release.release_sha256 == state["accepted_release_sha256"]
                and release.envelope_sha256 == state["accepted_envelope_sha256"]):
            return
        if sequence <= state["highest_sequence"]:
            raise _fail("integrity_downgrade_denied",
                        f"release {sequence} <= accepted {state['highest_sequence']}")
        clock = (now or datetime.now(timezone.utc)).astimezone(timezone.utc)
        _write_state(state_path, {
            "schema": STATE_SCHEMA, "publisher_id": release.publisher_id, "highest_sequence": sequence,
            "accepted_release_sha256": release.release_sha256, "accepted_envelope_sha256": release.envelope_sha256,
            "accepted_key_id": release.key_id, "updated_at_utc": clock.strftime("%Y-%m-%dT%H:%M:%SZ"),
            "reviewer_anchor_sha256": state["reviewer_anchor_sha256"],
        })
    if log:
        log(f"Release {sequence} angenommen; aeltere Releases werden ab jetzt abgelehnt.")


# ------------------------------------------------------------------ diagnosis
DIAGNOSIS = {
    "release_document_invalid": "release.json ist beschaedigt oder hat eine unbekannte Form. Release neu installieren.",
    "release_signature_invalid": "release.sig.json passt nicht zu release.json. Release wurde veraendert.",
    "release_artifact_missing": "Eine Datei des Releases fehlt. Release neu installieren.",
    "release_artifact_modified": "Eine Datei wurde seit dem Signieren veraendert. Nicht starten; neu installieren.",
    "release_artifact_unexpected": "Im Release liegt eine Datei, die nicht signiert ist. Nicht starten; Herkunft klaeren.",
    "release_artifact_unreadable": "Eine Datei ist nicht lesbar (anderes Programm haelt sie zum Schreiben offen?).",
    "release_reparse_point": "Im Release liegt ein Link oder eine Junction. Nicht zulaessig.",
    "release_test_key": "Der Trust Store vertraut dem oeffentlichen Testschluessel. Eintrag entfernen.",
    "release_attestation_missing": "Keine Freigabe eines unabhaengigen Pruefers. Ohne sie startet nichts.",
    "release_attestation_invalid": "Die Freigabe ist beschaedigt oder nicht vom Pruefer signiert.",
    "release_attestation_candidate_mismatch": "Die Freigabe gehoert zu einem anderen Inhalt. Neu pruefen lassen.",
    "release_attestation_rejected": "Der Pruefer hat diesen Stand abgelehnt.",
    "release_reviewer_unknown": "Der Pruefer ist nicht registriert.",
    "release_reviewer_revoked": "Die Freigabe stammt von einem gesperrten Pruefschluessel.",
    "release_reviewer_not_independent": "Der Pruefschluessel ist ein Herausgeberschluessel. Das ist keine Freigabe.",
    "release_reviewer_anchor_changed": "Die Pruefer-Datei wurde ausgetauscht oder geaendert. Herkunft klaeren.",
    "release_reviewer_invalid": "Die Angaben zum Pruefer sind ungueltig.",
    "integrity_signature_invalid": "Die Signatur ist ungueltig.",
    "integrity_publisher_unknown": "Der Herausgeber steht nicht im Trust Store.",
    "integrity_key_unknown": "Der Signaturschluessel steht nicht im Trust Store.",
    "integrity_key_revoked": "Der Signaturschluessel wurde widerrufen.",
    "integrity_key_retired": "Der Signaturschluessel ist ausgemustert; er gilt nur noch fuer den schon angenommenen Stand.",
    "integrity_key_expired": "Der Signaturschluessel ist abgelaufen: rotieren und neu signieren.",
    "integrity_key_not_yet_valid": "Der Signaturschluessel gilt noch nicht. Systemzeit pruefen.",
    "integrity_downgrade_denied": "Aelterer Stand als schon angenommen. Zurueck geht es nur mit `rollback`.",
    "integrity_replay_denied": "Gleiche Versionsnummer, anderer Inhalt. Neu bauen mit hoeherer Nummer.",
    "integrity_bootstrap_required": "Kein Vertrauensstand: Der Owner fuehrt einmalig `ad04_trust_admin.py init --confirm` aus.",
    "integrity_trust_store_invalid": "Trust Store fehlt oder ist beschaedigt.",
    "integrity_trust_state_invalid": "Vertrauensstand ist beschaedigt oder gehoert zu einem anderen Windows-Konto.",
    "integrity_provider_unavailable": "Python-Pakete `cryptography`/`rfc8785` fehlen.",
}


def diagnose(error: IntegrityError) -> str:
    hint = DIAGNOSIS.get(error.code, "Pruefung fehlgeschlagen.")
    return f"{hint} [{error.code}{': ' + error.detail if error.detail else ''}]"
