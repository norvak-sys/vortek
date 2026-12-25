#!/usr/bin/env python3
"""Download pinned FERRUM Voice Engine model files (V01 and V03).

- Uses only official public HTTPS URLs (GitHub releases / Hugging Face assets).
- No login, no API key, no paid service.
- Stores weights outside the repository (V01: ~/.ferrum/models/v01, V03: ~/.ferrum/models/v03).
- Verifies every archive/file with SHA-256 from the selected manifest.

Usage:
  python voice-engine/scripts/fetch-models.py
  python voice-engine/scripts/fetch-models.py --only stt-de tts-de
  python voice-engine/scripts/fetch-models.py --dir D:\\ferrum-models\\v01
  python voice-engine/scripts/fetch-models.py --verify-only
  python voice-engine/scripts/fetch-models.py --manifest voice-engine/models/manifest-v03.json
  python voice-engine/scripts/fetch-models.py --manifest voice-engine/models/manifest-v03.json --verify-only
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import pathlib
import shutil
import sys
import tarfile
import time
import urllib.request

ROOT = pathlib.Path(__file__).resolve().parent.parent
MANIFEST = ROOT / "models" / "manifest.json"


def default_dir() -> pathlib.Path:
    env = os.environ.get("FERRUM_MODELS_DIR")
    if env:
        return pathlib.Path(env).expanduser()
    return pathlib.Path.home() / ".ferrum" / "models" / "v01"


def sha256_file(path: pathlib.Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        for chunk in iter(lambda: handle.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def download(url: str, dest: pathlib.Path) -> None:
    part = dest.with_suffix(dest.suffix + ".part")
    if part.exists():
        part.unlink()
    request = urllib.request.Request(url, headers={"User-Agent": "FERRUM-Voice-Model-Fetch/1.0"})
    with urllib.request.urlopen(request, timeout=60) as response, part.open("wb") as out:
        total = int(response.headers.get("Content-Length") or 0)
        done = 0
        last = time.monotonic()
        while True:
            chunk = response.read(1024 * 256)
            if not chunk:
                break
            out.write(chunk)
            done += len(chunk)
            if time.monotonic() - last > 2.0:
                if total:
                    print(f"    {done / 1048576:.1f}/{total / 1048576:.1f} MiB", flush=True)
                else:
                    print(f"    {done / 1048576:.1f} MiB", flush=True)
                last = time.monotonic()
    part.replace(dest)


def safe_extract(archive: pathlib.Path, target: pathlib.Path) -> None:
    target.mkdir(parents=True, exist_ok=True)
    resolved_target = target.resolve()
    with tarfile.open(archive, "r:bz2") as tar:
        members = tar.getmembers()
        for member in members:
            if member.issym() or member.islnk() or member.isdev() or member.isfifo():
                raise RuntimeError(f"unsicherer Archiveintrag abgelehnt: {member.name}")
            member_path = (target / member.name).resolve()
            if member_path != resolved_target and resolved_target not in member_path.parents:
                raise RuntimeError(f"Pfad ausserhalb des Zielordners abgelehnt: {member.name}")
        tar.extractall(target, members=members)


def marker_for(model: dict, actual_sha: str) -> dict:
    return {
        "id": model["id"],
        "name": model["name"],
        "version": model["version"],
        "url": model["url"],
        "sha256": actual_sha,
        "target": model["target"],
        "license_code": model["license_code"],
        "license_model": model["license_model"],
        "fetched_at": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
    }


def target_ready(model: dict, target: pathlib.Path) -> bool:
    if model["kind"] == "file":
        return target.is_file() and sha256_file(target) == model["sha256"]
    marker = target / "_ready.json"
    if not marker.is_file():
        return False
    try:
        data = json.loads(marker.read_text(encoding="utf-8"))
    except Exception:
        return False
    if data.get("sha256") != model["sha256"]:
        return False
    if model["id"] == "stt-de":
        return any(target.rglob("tokens.txt")) and any(target.rglob("encoder*.onnx"))
    if model["id"] == "tts-de":
        return any(target.rglob("*.onnx")) and any(target.rglob("*.onnx.json"))
    return True


def fetch(model: dict, base: pathlib.Path, verify_only: bool) -> bool:
    target = base / model["target"]
    cache = base / "cache"
    cache.mkdir(parents=True, exist_ok=True)
    if target_ready(model, target):
        print(f"[ok]   {model['id']}: bereits vorhanden und geprueft ({target})")
        return True
    if verify_only:
        print(f"[fail] {model['id']}: nicht vorhanden oder Pruefsumme/Marker passt nicht ({target})")
        return False

    archive_suffix = ".tar.bz2" if model["kind"] == "archive-tar-bz2" else ""
    archive = cache / (model["id"] + archive_suffix)
    if not archive.is_file() or sha256_file(archive) != model["sha256"]:
        print(f"[load] {model['id']}: {model['name']} ({model['archive_bytes'] / 1048576:.1f} MiB)")
        print(f"       {model['url']}")
        download(model["url"], archive)
    actual = sha256_file(archive)
    if actual != model["sha256"]:
        raise RuntimeError(
            f"SHA-256 stimmt nicht fuer {model['id']}: erwartet {model['sha256']}, erhalten {actual}"
        )
    print(f"[hash] {model['id']}: SHA-256 ok ({actual[:16]}...)")

    if model["kind"] == "archive-tar-bz2":
        if target.exists():
            shutil.rmtree(target)
        safe_extract(archive, target)
    else:
        target.parent.mkdir(parents=True, exist_ok=True)
        shutil.copyfile(archive, target)
    if model["kind"] == "archive-tar-bz2":
        (target / "_ready.json").write_text(
            json.dumps(marker_for(model, actual), ensure_ascii=False, indent=2) + "\n", encoding="utf-8"
        )
    print(f"[done] {model['id']} -> {target}")
    return True


def resolve_manifest(value: str | None) -> pathlib.Path:
    if not value:
        return MANIFEST
    path = pathlib.Path(value)
    if not path.is_absolute():
        candidate = pathlib.Path.cwd() / path
        if candidate.is_file():
            return candidate.resolve()
        candidate = ROOT / path
        if candidate.is_file():
            return candidate.resolve()
        candidate = ROOT.parent / path
        if candidate.is_file():
            return candidate.resolve()
    return path.resolve()


def main() -> int:
    parser = argparse.ArgumentParser(description="FERRUM Voice Engine Modell-Download (gepinnt, kein Login)")
    parser.add_argument("--manifest", default=None, help="Manifest-Datei (Standard: models/manifest.json; V03: models/manifest-v03.json)")
    parser.add_argument("--dir", default=None, help="Zielordner ausserhalb des Repos (Standard aus Manifest bzw. FERRUM_MODELS_DIR)")
    parser.add_argument("--only", nargs="*", default=None, help="nur diese Modell-IDs laden")
    parser.add_argument("--verify-only", action="store_true", help="nur vorhandene Modelle pruefen")
    args = parser.parse_args()

    manifest_path = resolve_manifest(args.manifest)
    if not manifest_path.is_file():
        print(f"FEHLER: Manifest nicht gefunden: {manifest_path}", file=sys.stderr)
        return 2
    manifest = json.loads(manifest_path.read_text(encoding="utf-8"))
    if args.dir:
        target_dir = pathlib.Path(args.dir).expanduser()
    elif os.environ.get("FERRUM_MODELS_DIR") and not args.manifest:
        target_dir = default_dir()
    elif manifest.get("default_dir"):
        target_dir = pathlib.Path(manifest["default_dir"]).expanduser()
    else:
        target_dir = default_dir()
    base = target_dir.resolve()
    repo = ROOT.parent.resolve()
    if base == repo or repo in base.parents:
        print("FEHLER: Modellordner darf nicht im Repository liegen.", file=sys.stderr)
        return 2
    base.mkdir(parents=True, exist_ok=True)
    selected = manifest["models"]
    if args.only:
        wanted = set(args.only)
        selected = [m for m in selected if m["id"] in wanted]
        missing = wanted - {m["id"] for m in selected}
        if missing:
            print(f"FEHLER: unbekannte Modell-IDs: {', '.join(sorted(missing))}", file=sys.stderr)
            return 2

    ok = True
    for model in selected:
        try:
            ok = fetch(model, base, args.verify_only) and ok
        except Exception as exc:  # noqa: BLE001 - CLI report
            print(f"[fail] {model['id']}: {exc}", file=sys.stderr)
            ok = False
    print(f"\nModellordner: {base}")
    return 0 if ok else 1


if __name__ == "__main__":
    raise SystemExit(main())
