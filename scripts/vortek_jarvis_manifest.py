"""Build JARVIS and record which sources produced which binary.

The manifest is the provenance record for the independent approval of a reference hash. It is
not a trust source: the launcher only uses the hash fixed in `vortek_runtime.py`, so another
binary with its own matching manifest is not accepted.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import subprocess
import sys
from pathlib import Path


def sha256(path: Path) -> str:
    return hashlib.sha256(path.read_bytes()).hexdigest()


def output(*command: str) -> str:
    return subprocess.run(command, check=True, capture_output=True, text=True).stdout.strip()


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("source", type=Path, help="JARVIS source tree")
    parser.add_argument("target", type=Path, help="cargo target directory")
    args = parser.parse_args()
    source, target = args.source.resolve(), args.target.resolve()

    def sources() -> dict[str, str]:
        # Everything the compiler reads from the tree, including the `include_str!`/`include_bytes!` inputs.
        files = [source / "Cargo.toml", source / "Cargo.lock", *sorted((source / "src").rglob("*.rs")),
                 source / "native/runtime.sha256", source / "config/personality.txt",
                 *sorted((source / "fixtures/c3e1").rglob("*"))]
        return {f.relative_to(source).as_posix(): sha256(f) for f in files if f.is_file()}

    before = sources()
    command = ["cargo", "build", "--release", "--offline", "--locked", "--target-dir", str(target)]
    subprocess.run(command, cwd=source, check=True)
    if sources() != before:
        print("Quellen haben sich waehrend des Builds geaendert: kein Manifest.", file=sys.stderr)
        return 1
    binary = target / "release" / ("ferrum-jarvis.exe" if os.name == "nt" else "ferrum-jarvis")
    try:
        commit = output("git", "-C", str(source), "rev-parse", "HEAD")
        dirty = bool(output("git", "-C", str(source), "status", "--porcelain"))
    except (OSError, subprocess.CalledProcessError):
        commit, dirty = None, None
    manifest = {
        "schema": "vortek.jarvis-build.v1",
        "sha256": sha256(binary),
        "bytes": binary.stat().st_size,
        "commit": commit,
        "uncommitted_changes": dirty,
        "sources": before,
        "rustc": output("rustc", "-vV"),
        "cargo": output("cargo", "-V"),
        "command": command[:-1] + ["<target>"],
        "rustflags": os.environ.get("RUSTFLAGS"),
    }
    path = binary.with_suffix(".manifest.json")
    path.write_text(json.dumps(manifest, indent=2) + "\n", encoding="utf-8")
    print(f"{manifest['sha256']}  {binary}\nManifest: {path}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
