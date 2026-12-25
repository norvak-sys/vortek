#!/usr/bin/env python3
"""AD04-I01 offline signing tool (isolated test material only).

Signs manifest + action catalog with an Ed25519 private seed from a file
outside the repository structure. Never prints or copies the private seed.

Usage:
  python scripts/ad04_sign.py --seed-file <path> --publisher-id norvak-local \
      --issued-at 2026-12-20T12:00:00Z \
      --manifest contracts/vortek/manifest.v1.json \
      --catalog contracts/vortek/action_catalog.json \
      --envelope-out contracts/vortek/signature.envelope.v1.json
"""

from __future__ import annotations

import argparse
import json
import re
import sys
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[1]
if str(REPO_ROOT) not in sys.path:
    sys.path.insert(0, str(REPO_ROOT))

from evolution_platform.vortek.integrity import (
    IntegrityError,
    build_signed_envelope,
    envelope_sha256,
    parse_strict_json_bytes,
)

SEED_HEX_RE = re.compile(r"^[0-9a-fA-F]{64}$")


def _read_seed(path: Path) -> bytes:
    text = path.read_text(encoding="utf-8").strip()
    if not SEED_HEX_RE.match(text):
        raise SystemExit("seed file must contain exactly 64 hex characters (32-byte Ed25519 seed)")
    return bytes.fromhex(text)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="AD04-I01 offline signer (test material only)")
    parser.add_argument("--seed-file", required=True, type=Path)
    parser.add_argument("--publisher-id", required=True)
    parser.add_argument("--issued-at", required=True)
    parser.add_argument("--manifest", type=Path, default=REPO_ROOT / "contracts" / "vortek" / "manifest.v1.json")
    parser.add_argument("--catalog", type=Path, default=REPO_ROOT / "contracts" / "vortek" / "action_catalog.json")
    parser.add_argument(
        "--envelope-out",
        type=Path,
        default=REPO_ROOT / "contracts" / "vortek" / "vortek.signature-envelope.v1.json",
    )
    args = parser.parse_args(argv)

    try:
        seed = _read_seed(args.seed_file)
        manifest_doc = parse_strict_json_bytes(args.manifest.read_bytes(), label="manifest")
        catalog_doc = parse_strict_json_bytes(args.catalog.read_bytes(), label="catalog")
        envelope = build_signed_envelope(
            manifest_doc,
            catalog_doc,
            private_seed=seed,
            publisher_id=args.publisher_id,
            issued_at_utc=args.issued_at,
        )
    except IntegrityError as exc:
        print(f"ERROR {exc.code}: {exc.detail}", file=sys.stderr)
        return 1
    except Exception as exc:
        print(f"ERROR {type(exc).__name__}: {exc}", file=sys.stderr)
        return 1

    out = args.envelope_out
    out.parent.mkdir(parents=True, exist_ok=True)
    out.write_text(json.dumps(envelope, indent=2, ensure_ascii=False) + "\n", encoding="utf-8", newline="\n")
    print(
        json.dumps(
            {
                "envelope_path": str(out),
                "envelope_sha256": envelope_sha256(envelope),
                "key_id": envelope["key_id"],
                "publisher_id": envelope["publisher_id"],
                "manifest_version": envelope["manifest_version"],
                "catalog_version": envelope["catalog_version"],
                "manifest_sha256": envelope["manifest_sha256"],
                "catalog_sha256": envelope["catalog_sha256"],
            },
            indent=2,
        )
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
