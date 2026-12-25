#!/usr/bin/env python3
"""Keys and attestations of the independent release reviewer, and their registration by the owner.

Reviewer (not the implementer, not the publisher):
  keygen   --key <file> --reviewer-id <id> --confirm      own key, encrypted with a passphrase
  show     --candidate <candidate.v1.json>                what would be approved, and its digest
  approve  --candidate <file> --expect <digest> --key <file> --verdict APPROVED|REJECTED
           [--report <file>] --out <attestation.v1.json> --confirm

Owner:
  register --record <file>.public.json --fingerprint <spki_sha256> --confirm
  revoke   --key-id <kid> --confirm
  list

`keygen` and `approve` ask for the passphrase on a console. It is never taken from an argument, a
file or the environment, so no script that lacks it can approve anything.
"""

from __future__ import annotations

import argparse
import getpass
import hashlib
import json
import os
import sys
from datetime import datetime, timezone
from pathlib import Path
from typing import Callable

sys.dont_write_bytecode = True   # may run from inside a release
ROOT = Path(__file__).resolve().parents[1]
if str(ROOT) not in sys.path:
    sys.path.insert(0, str(ROOT))

from evolution_platform.vortek import attestation as att  # noqa: E402
from evolution_platform.vortek import release as rel  # noqa: E402
from evolution_platform.vortek.integrity import (  # noqa: E402
    IntegrityError,
    canonicalize_json,
    ed25519_public_from_seed,
    load_trust_store,
    parse_strict_json_bytes,
)

MIN_PASSPHRASE = 12


def _console(prompt: str) -> str:
    if not sys.stdin or not sys.stdin.isatty():
        raise IntegrityError("release_reviewer_invalid", "passphrase_needs_a_console")
    return getpass.getpass(prompt)


PROMPT: Callable[[str], str] = _console


def _fail(detail: str) -> IntegrityError:
    return IntegrityError("release_reviewer_invalid", detail[:200])


def _write_new(path: Path, data: bytes) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    try:
        with open(path, "xb") as handle:   # nie ueberschreiben
            handle.write(data)
            handle.flush()
            os.fsync(handle.fileno())
    except FileExistsError:
        raise _fail(f"already_exists:{path}") from None


def _json_bytes(doc: dict) -> bytes:
    return (json.dumps(doc, indent=2, sort_keys=True) + "\n").encode("utf-8")


def _record_path(key: Path) -> Path:
    return key.with_name(key.name + ".public.json")


def _read_json(path: Path, label: str) -> dict:
    try:
        return parse_strict_json_bytes(path.read_bytes(), label=label)
    except OSError:
        raise _fail(f"{label}_unreadable") from None


def keygen(args: argparse.Namespace) -> dict:
    from cryptography.hazmat.primitives.asymmetric.ed25519 import Ed25519PrivateKey
    from cryptography.hazmat.primitives.serialization import BestAvailableEncryption, Encoding, PrivateFormat

    for path in (args.key, _record_path(args.key)):
        if path.exists():
            raise _fail(f"already_exists:{path}")
    first = PROMPT("Neue Passphrase des Pruefschluessels: ")
    if len(first) < MIN_PASSPHRASE:
        raise _fail(f"passphrase_shorter_than_{MIN_PASSPHRASE}")
    if PROMPT("Passphrase wiederholen: ") != first:
        raise _fail("passphrases_differ")
    seed = os.urandom(32)
    record = att.reviewer_record(ed25519_public_from_seed(seed), args.reviewer_id)
    att.check_reviewer_record(record)
    pem = Ed25519PrivateKey.from_private_bytes(seed).private_bytes(
        Encoding.PEM, PrivateFormat.PKCS8, BestAvailableEncryption(first.encode("utf-8")))
    _write_new(args.key, pem)
    _write_new(_record_path(args.key), _json_bytes(record))
    return {"reviewer_id": args.reviewer_id, "key_id": record["key_id"], "fingerprint": record["spki_sha256"],
            "record": str(_record_path(args.key)),
            "next": "Datei .public.json und Fingerabdruck getrennt voneinander an den Owner geben"}


def _candidate(path: Path) -> tuple[dict, str]:
    """The candidate exactly in its canonical form; anything else is not what `plan` wrote."""
    raw = path.read_bytes()
    doc = parse_strict_json_bytes(raw, label="candidate")
    if (not isinstance(doc, dict) or doc.get("schema") != att.CANDIDATE_SCHEMA
            or doc.get("approval_contract") != att.APPROVAL_CONTRACT or canonicalize_json(doc) != raw):
        raise _fail("not_a_canonical_candidate_of_this_contract")
    return doc, hashlib.sha256(raw).hexdigest()


def show(args: argparse.Namespace) -> dict:
    doc, digest = _candidate(args.candidate)
    return {"candidate_sha256": digest, "approval_contract": doc["approval_contract"],
            "components": doc["components"], "settings": doc["settings"], "entry": doc["entry"],
            "files": len(doc["files"]), "external": [{"root": e["root"], "files": len(e["files"])}
                                                     for e in doc["external"]]}


def _load_seed(key: Path, passphrase: str) -> bytes:
    from cryptography.hazmat.primitives.serialization import (Encoding, NoEncryption, PrivateFormat,
                                                              load_pem_private_key)
    try:
        private = load_pem_private_key(key.read_bytes(), password=passphrase.encode("utf-8"))
        return private.private_bytes(Encoding.Raw, PrivateFormat.Raw, NoEncryption())
    except (OSError, ValueError, TypeError):
        raise _fail("key_unreadable_or_wrong_passphrase") from None


def approve(args: argparse.Namespace) -> dict:
    _doc, digest = _candidate(args.candidate)
    if args.expect != digest:   # the reviewer states which candidate they built and checked themselves
        raise IntegrityError("release_attestation_candidate_mismatch", f"file is {digest}")
    record = _read_json(_record_path(args.key), "record")
    att.check_reviewer_record(record)
    seed = _load_seed(args.key, PROMPT("Passphrase des Pruefschluessels: "))
    if att.reviewer_record(ed25519_public_from_seed(seed), record["reviewer_id"]) != record:
        raise _fail("record_belongs_to_another_key")
    report = hashlib.sha256(args.report.read_bytes()).hexdigest() if args.report else None
    document = att.sign_attestation(digest, private_seed=seed, reviewer_id=record["reviewer_id"],
                                    verdict=args.verdict, report_sha256=report,
                                    reviewed_at_utc=datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"))
    _write_new(args.out, _json_bytes(document))
    return {"attestation": str(args.out), "verdict": args.verdict, "candidate_sha256": digest,
            "key_id": document["key_id"]}


def _trust(args: argparse.Namespace) -> Path:
    return args.trust_dir or Path(os.environ.get("LOCALAPPDATA", "")) / "NORVAK" / "Trust"


def register(args: argparse.Namespace) -> dict:
    record = _read_json(args.record, "record")
    rel.register_reviewer(record, fingerprint=args.fingerprint, trust_dir=_trust(args))
    return {"registered": record["reviewer_id"], "key_id": record["key_id"]}


def revoke(args: argparse.Namespace) -> dict:
    rel.revoke_reviewer(args.key_id, trust_dir=_trust(args))
    return {"key_id": args.key_id, "status": "revoked",
            "note": "Releases mit dieser Freigabe starten ab jetzt nicht mehr."}


def reviewers(args: argparse.Namespace) -> dict:
    trust = _trust(args)
    state = rel.read_release_state(trust)
    if state["reviewer_anchor_sha256"] is None:
        return {"reviewers": []}
    publishers = att.publisher_key_ids(load_trust_store(trust / rel.STORE_FILE))
    return {"reviewers": [{"reviewer_id": r["reviewer_id"], "key_id": r["key_id"], "status": r["status"],
                           "fingerprint": r["spki_sha256"], "also_a_publisher_key": r["key_id"] in publishers}
                          for r in rel.read_reviewers(trust, state)["reviewers"]]}


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = parser.add_subparsers(dest="command", required=True)
    for name in ("keygen", "show", "approve", "register", "revoke", "list"):
        command = sub.add_parser(name)
        command.add_argument("--trust-dir", type=Path)
        if name in ("keygen", "approve"):
            command.add_argument("--key", type=Path, required=True)
        if name in ("show", "approve"):
            command.add_argument("--candidate", type=Path, required=True)
        if name == "keygen":
            command.add_argument("--reviewer-id", required=True)
        if name == "approve":
            command.add_argument("--expect", required=True)
            command.add_argument("--verdict", choices=att.VERDICTS, required=True)
            command.add_argument("--report", type=Path)
            command.add_argument("--out", type=Path, required=True)
        if name == "register":
            command.add_argument("--record", type=Path, required=True)
            command.add_argument("--fingerprint", required=True)
        if name == "revoke":
            command.add_argument("--key-id", required=True)
        if name in ("keygen", "approve", "register", "revoke"):
            command.add_argument("--confirm", action="store_true", help="ausdrueckliche Bestaetigung")
    return parser


def main(argv: list[str] | None = None) -> int:
    args = build_parser().parse_args(argv)
    handlers = {"keygen": keygen, "show": show, "approve": approve, "register": register, "revoke": revoke,
                "list": reviewers}
    try:
        if not getattr(args, "confirm", True):
            raise IntegrityError("integrity_bootstrap_required", "explicit_confirmation_required")
        result = handlers[args.command](args)
    except IntegrityError as exc:
        print(json.dumps({"ok": False, "error_code": exc.code, "detail": exc.detail}, indent=2))
        return 1
    except OSError as exc:
        print(json.dumps({"ok": False, "error_code": "release_reviewer_invalid",
                          "detail": type(exc).__name__}, indent=2))
        return 1
    print(json.dumps({"ok": True, **result}, indent=2))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
