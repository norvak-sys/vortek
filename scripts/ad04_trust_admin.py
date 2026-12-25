#!/usr/bin/env python3
"""AD04-I01 explicit operator trust-state bootstrap tool.

Bootstrap is never automatic. It requires --confirm and refuses to overwrite
an existing trust state. The trust directory receives a restrictive Windows
ACL (current user, SYSTEM, Administrators; no inheritance). The trust state
itself is protected with Windows DPAPI (CurrentUser).

Usage:
  python scripts/ad04_trust_admin.py init --confirm          # eigener Schluessel, Store, Umschlag, State
  python scripts/ad04_trust_admin.py sign --confirm          # nach Aenderung an Manifest oder Katalog
  python scripts/ad04_trust_admin.py bootstrap --trust-state <path> --confirm

  python scripts/ad04_trust_admin.py keys                    # Schluessel und Status (keine Geheimnisse)
  python scripts/ad04_trust_admin.py rotate --confirm        # neuen Schluessel anlegen, alter bleibt aktiv
  python scripts/ad04_trust_admin.py retire --key-id <kid> --confirm    # nach dem ersten Release des neuen
  python scripts/ad04_trust_admin.py revoke --key-id <kid> --reason <text> --confirm   # bei Verdacht sofort

`init` erzeugt den produktiven Ed25519-Schluessel auf diesem Rechner. Er liegt nur DPAPI-geschuetzt
(Windows-Benutzer) vor und wird nie ausgegeben. Mit --key laesst er sich auf einen eigenen Datentraeger
legen. Nichts wird ueberschrieben.
"""

from __future__ import annotations

import argparse
import json
import os
import sys
from datetime import datetime, timezone
from pathlib import Path

sys.dont_write_bytecode = True   # may run from inside a release
REPO_ROOT = Path(__file__).resolve().parents[1]
if str(REPO_ROOT) not in sys.path:
    sys.path.insert(0, str(REPO_ROOT))

from evolution_memory.crypto import dpapi_protect, dpapi_unprotect
from evolution_platform.vortek.integrity import (
    DEFAULT_TRUST_STATE_FILENAME,
    DEFAULT_TRUST_STORE_FILENAME,
    ENVELOPE_FILENAME,
    IntegrityError,
    b64url_encode,
    bootstrap_trust_state,
    build_signed_envelope,
    default_trust_dir,
    ed25519_public_from_seed,
    ensure_protected_directory,
    key_id_from_public_key_bytes,
    load_trust_store,
    parse_strict_json_bytes,
    replace_file_atomic,
    spki_sha256_from_public_key_bytes,
    validate_protected_path,
    validate_trust_store_doc,
    verify_registry_bundle,
)
from evolution_platform.vortek.release import STATE_FILE as RELEASE_STATE_FILE, bootstrap_release_state

KEY_FILENAME = "signing-key.v1.dpapi"
KEY_ENTROPY = b"vortek.ad04.signing-key.v1"
KEY_LIFETIME_YEARS = 2


def _paths(args: argparse.Namespace) -> dict[str, Path]:
    folder = args.trust_dir or default_trust_dir()
    wanted = {
        "key": args.key or folder / KEY_FILENAME,
        "store": folder / DEFAULT_TRUST_STORE_FILENAME,
        "state": folder / DEFAULT_TRUST_STATE_FILENAME,
        "release_state": folder / RELEASE_STATE_FILE,
        "envelope": folder / ENVELOPE_FILENAME,
    }
    return {name: validate_protected_path(path, code="integrity_trust_store_invalid", label=name)
            for name, path in wanted.items()}


def _envelope(seed: bytes, publisher: str, issued: str) -> dict:
    documents = [parse_strict_json_bytes((REPO_ROOT / "contracts" / "vortek" / name).read_bytes(), label=name)
                 for name in ("manifest.v1.json", "action_catalog.json")]
    return build_signed_envelope(*documents, private_seed=seed, publisher_id=publisher, issued_at_utc=issued)


def _key_record(public: bytes, now: datetime) -> dict:
    return {
        "key_id": key_id_from_public_key_bytes(public), "alg": "Ed25519",
        "public_key": b64url_encode(public), "spki_sha256": spki_sha256_from_public_key_bytes(public),
        "status": "active", "not_before_utc": now.strftime("%Y-%m-%dT%H:%M:%SZ"),
        "not_after_utc": now.replace(year=now.year + KEY_LIFETIME_YEARS, day=min(now.day, 28)).strftime(
            "%Y-%m-%dT%H:%M:%SZ"),
        "revoked_at_utc": None, "revoked_reason": None, "successor_key_id": None}


def load_seed(args: argparse.Namespace) -> tuple[bytes, str, str]:
    """(Seed, Herausgeber, Schluessel-ID) des lokalen Signierschluessels. Er muss im Store aktiv sein."""
    paths = _paths(args)
    seed = bytes(dpapi_unprotect(paths["key"].read_bytes(), entropy=KEY_ENTROPY))
    key_id = key_id_from_public_key_bytes(ed25519_public_from_seed(seed))
    publisher = next((p["publisher_id"] for p in load_trust_store(paths["store"])["publishers"]
                      if p["status"] == "active"
                      for k in p["keys"] if k["key_id"] == key_id and k["status"] == "active"), None)
    if publisher is None:
        raise IntegrityError("integrity_key_unknown", "signing_key_not_active_in_store")
    return seed, publisher, key_id


def _write_new(path: Path, data: bytes) -> None:
    with open(path, "xb") as handle:   # nie ueberschreiben
        handle.write(data)
        handle.flush()
        os.fsync(handle.fileno())


def _json_bytes(doc: dict) -> bytes:
    return (json.dumps(doc, indent=2) + "\n").encode("utf-8")


def init(args: argparse.Namespace) -> dict:
    paths = _paths(args)
    present = sorted(name for name, path in paths.items() if path.exists())
    if present:
        raise IntegrityError("integrity_trust_store_invalid", "already_present:" + ",".join(present))
    for folder in {paths["store"].parent, paths["key"].parent}:
        ensure_protected_directory(folder)
    now = datetime.now(timezone.utc).replace(microsecond=0)
    issued = now.strftime("%Y-%m-%dT%H:%M:%SZ")
    seed = os.urandom(32)
    public = ed25519_public_from_seed(seed)
    store = {
        "schema": "vortek.trust-store.v1", "store_generation": 1, "updated_at_utc": issued,
        "publishers": [{"publisher_id": args.publisher_id, "status": "active",
                        "keys": [_key_record(public, now)]}],
    }
    validate_trust_store_doc(store)
    envelope = _envelope(seed, args.publisher_id, issued)
    created: list[Path] = []
    try:
        for name, data in (("key", dpapi_protect(seed, entropy=KEY_ENTROPY)), ("store", _json_bytes(store)),
                           ("envelope", _json_bytes(envelope))):
            _write_new(paths[name], data)
            created.append(paths[name])
        bootstrap_trust_state(trust_state_path=paths["state"], confirm=True)
        created.append(paths["state"])
        bootstrap_release_state(paths["release_state"].parent, confirm=True)
        created.append(paths["release_state"])
        verify_registry_bundle(envelope_path=paths["envelope"], mode="production", commit_state=False,
                               trust_store_path=paths["store"], trust_state_path=paths["state"])
    except BaseException:
        for path in created:   # nur was dieser Lauf selbst angelegt hat
            path.unlink(missing_ok=True)
        raise
    return {"publisher_id": args.publisher_id, "key_id": envelope["key_id"],
            "spki_sha256": spki_sha256_from_public_key_bytes(public), "trust_dir": str(paths["store"].parent)}


def sign(args: argparse.Namespace) -> dict:
    paths = _paths(args)
    seed, publisher, key_id = load_seed(args)
    envelope = _envelope(seed, publisher, datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"))
    temp = paths["envelope"].with_suffix(".new")
    temp.unlink(missing_ok=True)
    _write_new(temp, _json_bytes(envelope))
    try:
        verify_registry_bundle(envelope_path=temp, mode="production", commit_state=False,
                               trust_store_path=paths["store"], trust_state_path=paths["state"])
        os.replace(temp, paths["envelope"])
    finally:
        temp.unlink(missing_ok=True)
    return {"publisher_id": publisher, "key_id": key_id, "envelope": str(paths["envelope"])}


def _store_write(paths: dict[str, Path], store: dict) -> None:
    store["store_generation"] += 1
    store["updated_at_utc"] = datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")
    validate_trust_store_doc(store)
    replace_file_atomic(paths["store"], _json_bytes(store), code="integrity_trust_store_invalid",
                        detail="store_write_failed")


def _find_key(store: dict, key_id: str) -> tuple[dict, dict]:
    for publisher in store["publishers"]:
        for key in publisher["keys"]:
            if key["key_id"] == key_id:
                return publisher, key
    raise IntegrityError("integrity_key_unknown", key_id[:64])


def keys(args: argparse.Namespace) -> dict:
    store = load_trust_store(_paths(args)["store"])
    return {"keys": [{"publisher_id": p["publisher_id"], "key_id": k["key_id"], "status": k["status"],
                      "not_after_utc": k["not_after_utc"], "successor_key_id": k["successor_key_id"],
                      "spki_sha256": k["spki_sha256"]} for p in store["publishers"] for k in p["keys"]]}


def rotate(args: argparse.Namespace) -> dict:
    """Neuer Schluessel an derselben Stelle. Die alte Schluesseldatei bleibt unter eigenem Namen liegen."""
    paths = _paths(args)
    _seed, publisher_id, old_id = load_seed(args)
    store = load_trust_store(paths["store"])
    publisher, old = _find_key(store, old_id)
    seed = os.urandom(32)
    now = datetime.now(timezone.utc).replace(microsecond=0)
    record = _key_record(ed25519_public_from_seed(seed), now)
    publisher["keys"].append(record)
    old["successor_key_id"] = record["key_id"]
    kept = paths["key"].with_name(f"signing-key.{old_id[4:16]}.previous.dpapi")
    if kept.exists():
        raise IntegrityError("integrity_trust_store_invalid", "previous_key_file_exists")
    os.rename(paths["key"], kept)
    try:
        _write_new(paths["key"], dpapi_protect(seed, entropy=KEY_ENTROPY))
        _store_write(paths, store)
    except BaseException:
        paths["key"].unlink(missing_ok=True)
        os.rename(kept, paths["key"])
        raise
    return {"publisher_id": publisher_id, "new_key_id": record["key_id"], "old_key_id": old_id,
            "old_key_file": str(kept), "next": "Release neu bauen, starten, dann `retire` fuer den alten Schluessel"}


def retire(args: argparse.Namespace) -> dict:
    paths = _paths(args)
    store = load_trust_store(paths["store"])
    publisher, key = _find_key(store, args.key_id)
    if key["status"] != "active":
        raise IntegrityError("integrity_key_retired", "not_active")
    if not any(k is not key and k["status"] == "active" for k in publisher["keys"]):
        raise IntegrityError("integrity_key_unknown", "last_active_key_rotate_first")
    key["status"] = "retired"
    _store_write(paths, store)
    return {"key_id": args.key_id, "status": "retired"}


def revoke(args: argparse.Namespace) -> dict:
    paths = _paths(args)
    store = load_trust_store(paths["store"])
    _publisher, key = _find_key(store, args.key_id)
    key.update(status="revoked", revoked_reason=args.reason,
               revoked_at_utc=datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"))
    _store_write(paths, store)
    return {"key_id": args.key_id, "status": "revoked",
            "note": "Alles mit diesem Schluessel Signierte wird ab dem naechsten Start abgelehnt."}


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="AD04-I01 trust-state operator tool")
    sub = parser.add_subparsers(dest="command", required=True)
    boot = sub.add_parser("bootstrap", help="explicit initial trust-state bootstrap")
    boot.add_argument("--trust-state", type=Path, default=None)
    boot.add_argument("--confirm", action="store_true", help="explicit operator confirmation")
    for name, help_text in (("init", "create key, trust store, envelope and state"),
                            ("sign", "re-sign manifest and catalog with the operator key"),
                            ("keys", "list keys and their status"),
                            ("rotate", "create a successor key"),
                            ("retire", "old key only for the already accepted stand"),
                            ("revoke", "reject everything signed with this key")):
        command = sub.add_parser(name, help=help_text)
        command.add_argument("--trust-dir", type=Path, default=None)
        command.add_argument("--key", type=Path, default=None)
        command.add_argument("--publisher-id", default="norvak-owner")
        command.add_argument("--confirm", action="store_true", help="explicit operator confirmation")
        if name in ("retire", "revoke"):
            command.add_argument("--key-id", required=True)
        if name == "revoke":
            command.add_argument("--reason", required=True)
    args = parser.parse_args(argv)

    handlers = {"init": init, "sign": sign, "keys": keys, "rotate": rotate, "retire": retire, "revoke": revoke}
    if args.command in handlers:
        try:
            if args.command != "keys" and not args.confirm:
                raise IntegrityError("integrity_bootstrap_required", "explicit_confirmation_required")
            result = handlers[args.command](args)
        except IntegrityError as exc:
            print(json.dumps({"ok": False, "error_code": exc.code, "detail": exc.detail}, indent=2))
            return 1
        except OSError as exc:
            print(json.dumps({"ok": False, "error_code": "integrity_trust_store_invalid",
                              "detail": type(exc).__name__}, indent=2))
            return 1
        print(json.dumps({"ok": True, **result}, indent=2))
        return 0

    if args.command == "bootstrap":
        try:
            doc = bootstrap_trust_state(trust_state_path=args.trust_state, confirm=args.confirm)
        except IntegrityError as exc:
            print(json.dumps({"ok": False, "error_code": exc.code, "detail": exc.detail}, indent=2))
            return 1
        print(json.dumps({"ok": True, "bootstrapped": True, "schema": doc["schema"]}, indent=2))
        return 0
    return 2


if __name__ == "__main__":
    raise SystemExit(main())
