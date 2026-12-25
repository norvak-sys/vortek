#!/usr/bin/env python3
"""AD04-I01 offline verification tool.

Verifies manifest + action catalog against the signature envelope, the
operator-configured trust store and the DPAPI-protected trust state.

Default mode is production (fail-closed). `--mode development_unsigned`
must be requested explicitly. Use --no-state-update for a read-only check
(no trust-state write on accepted stands).

Exit codes: 0 verified, 1 rejected (stable error code printed as JSON).
"""

from __future__ import annotations

import argparse
import json
import sys
from datetime import datetime, timezone
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[1]
if str(REPO_ROOT) not in sys.path:
    sys.path.insert(0, str(REPO_ROOT))

from evolution_platform.vortek.integrity import IntegrityError, verify_registry_bundle


def _parse_now(value: str | None) -> datetime | None:
    if value is None:
        return None
    from evolution_platform.vortek.contracts import parse_iso_utc

    return parse_iso_utc(value)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="AD04-I01 offline verifier")
    parser.add_argument("--mode", default=None, help="production (default) or development_unsigned")
    parser.add_argument("--manifest", type=Path, default=None)
    parser.add_argument("--catalog", type=Path, default=None)
    parser.add_argument("--envelope", type=Path, default=None)
    parser.add_argument("--trust-store", type=Path, default=None)
    parser.add_argument("--trust-state", type=Path, default=None)
    parser.add_argument("--now", default=None, help="override clock (ISO UTC, tests only)")
    parser.add_argument("--no-state-update", action="store_true")
    args = parser.parse_args(argv)

    try:
        bundle = verify_registry_bundle(
            manifest_path=args.manifest,
            catalog_path=args.catalog,
            envelope_path=args.envelope,
            mode=args.mode,
            trust_store_path=args.trust_store,
            trust_state_path=args.trust_state,
            now=_parse_now(args.now),
            commit_state=not args.no_state_update,
        )
    except IntegrityError as exc:
        print(json.dumps({"ok": False, "error_code": exc.code, "detail": exc.detail}, indent=2))
        return 1
    except Exception as exc:
        print(json.dumps({"ok": False, "error_code": "integrity_verify_failed", "detail": str(exc)[:160]}, indent=2))
        return 1

    print(json.dumps({"ok": True, **bundle.summary()}, indent=2, default=str))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
