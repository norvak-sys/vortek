#!/usr/bin/env python3
"""VORTEK release assembly: approved components in, one signed, installable folder out.

  plan      stage everything from the spec and describe the candidate to be reviewed (no key needed)
  assemble  stage, check the reviewer's attestation, sign with the operator key, verify   --confirm
  verify    check a release folder (signature, sequence, every byte)
  install   copy a verified release to the VORTEK home and make it current         --confirm
  rollback  re-sign an installed older release under a new, higher number          --confirm
  use       point to another installed release (anti-rollback still applies)       --confirm
  list      installed releases and the accepted floor

The spec is untrusted data and approves nothing. What may be signed is decided by the attestation
of a registered reviewer over the staged content (scripts/vortek_review.py). Git components are read
as committed blobs, so uncommitted work is never taken.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import re
import shutil
import subprocess
import sys
from datetime import datetime, timezone
from pathlib import Path

sys.dont_write_bytecode = True   # run from inside a release, this must not add files to it
ROOT = Path(__file__).resolve().parents[1]
for _path in (ROOT, ROOT / "scripts"):
    if str(_path) not in sys.path:
        sys.path.insert(0, str(_path))

from evolution_platform.vortek.integrity import (  # noqa: E402
    DEFAULT_TRUST_STATE_FILENAME,
    DEFAULT_TRUST_STORE_FILENAME,
    ENVELOPE_FILENAME,
    IntegrityError,
    build_signed_envelope,
    forget_accepted_registry,
    parse_strict_json_bytes,
    verify_registry_bundle,
)
from evolution_platform.vortek import attestation as att  # noqa: E402
from evolution_platform.vortek import release as rel  # noqa: E402

SPEC_SCHEMA = "vortek.release-spec.v1"
MANIFEST = "contracts/vortek/manifest.v1.json"
CATALOG = "contracts/vortek/action_catalog.json"
# Signed with the public test key; the release carries the operator's signature instead.
_NEVER_SHIP = (f"contracts/vortek/{ENVELOPE_FILENAME}",)
# Installed once as the trust anchor that checks a release before any of it runs.
BOOTSTRAP_FILES = (
    "evolution_platform/__init__.py",
    "evolution_platform/vortek/__init__.py",
    "evolution_platform/vortek/attestation.py",
    "evolution_platform/vortek/contracts.py",
    "evolution_platform/vortek/integrity.py",
    "evolution_platform/vortek/release.py",
    "evolution_platform/vortek/schema_subset.py",
    "evolution_memory/__init__.py",
    "evolution_memory/crypto.py",
    "scripts/ad04_trust_admin.py",
    "scripts/vortek_release.py",
    "scripts/vortek_review.py",
)
_COMMIT = re.compile(r"^[0-9a-f]{40}$")


def default_home() -> Path:
    return Path(os.environ.get("LOCALAPPDATA", "")) / "NORVAK" / "VORTEK"


def _fail(code: str, detail: str) -> IntegrityError:
    return IntegrityError(code, detail[:200])


def _now() -> str:
    return datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")


def _json_bytes(doc: object) -> bytes:
    return (json.dumps(doc, indent=2, sort_keys=True, ensure_ascii=False) + "\n").encode("utf-8")


def _sha256(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def _write(folder: Path, relative: str, data: bytes) -> None:
    target = folder / rel.check_relative_path(relative)
    target.parent.mkdir(parents=True, exist_ok=True)
    try:
        with open(target, "xb") as handle:   # two components must never claim the same file
            handle.write(data)
    except FileExistsError:
        raise _fail("release_document_invalid", f"two_components_write:{relative}") from None


# ------------------------------------------------------------------ components
def _git(repo: Path, *arguments: str, stdin: bytes | None = None) -> bytes:
    done = subprocess.run(["git", "-C", str(repo), *arguments], input=stdin, capture_output=True)
    if done.returncode:
        raise _fail("release_component_unavailable", f"git {arguments[0]}: {done.stderr.decode(errors='replace')}")
    return done.stdout


def _git_component(folder: Path, component: dict, repo: Path) -> None:
    commit, mapping = component["commit"], component["map"]
    excluded = tuple(component.get("exclude", ()))
    if not _COMMIT.match(commit):
        raise _fail("release_document_invalid", f"commit_must_be_full_sha:{component['name']}")
    listing = _git(repo, "ls-tree", "-r", "-z", "--full-tree", commit, "--", *mapping)
    wanted: list[tuple[str, str]] = []
    matched: set[str] = set()
    for record in filter(None, listing.split(b"\0")):
        meta, path = record.split(b"\t", 1)
        mode, _kind, blob = meta.decode().split()
        source = path.decode("utf-8")
        if mode not in ("100644", "100755"):
            raise _fail("release_reparse_point", f"{component['name']}:{source}")
        prefix = next((p for p in mapping if source == p or source.startswith(p + "/")), None)
        matched.add(prefix or "")
        if prefix is None or any(source == e or source.startswith(e + "/") for e in excluded):
            continue
        destination = mapping[prefix] + source[len(prefix):]
        if not destination.endswith(_NEVER_SHIP):
            wanted.append((blob, destination))
    missing = sorted(set(mapping) - matched)
    if missing:
        raise _fail("release_artifact_missing", f"{component['name']}@{commit[:7]}:{missing[0]}")
    blobs = _git(repo, "cat-file", "--batch", stdin="".join(f"{b}\n" for b, _ in wanted).encode())
    offset = 0
    for _blob, destination in wanted:   # raw committed bytes: no line-ending conversion
        header_end = blobs.index(b"\n", offset)
        size = int(blobs[offset:header_end].split()[2])
        _write(folder, destination, blobs[header_end + 1:header_end + 1 + size])
        offset = header_end + size + 2


def _file_component(folder: Path, component: dict, source: Path) -> None:
    try:
        data = source.read_bytes()
    except OSError:
        raise _fail("release_artifact_missing", f"{component['name']}:{source}") from None
    if _sha256(data) != component["sha256"]:
        raise _fail("release_artifact_modified", f"{component['name']}: nicht der freigegebene Hash")
    _write(folder, component["to"], data)


def _external(spec_item: dict) -> dict:
    root = rel.external_root(spec_item["root"])
    files = []
    try:
        for path in rel.list_tree(root):
            with open(root / path, "rb") as handle:
                digest, size = rel.hash_stream(handle)
            files.append({"path": path, "sha256": digest, "bytes": size})
    except OSError:
        raise _fail("release_artifact_missing", f"external:{spec_item['root']}") from None
    tree = _sha256("".join(f"{f['sha256']}  {f['path']}\n" for f in files).encode("utf-8"))
    if spec_item.get("tree_sha256") not in (None, tree):
        raise _fail("release_artifact_modified", f"external:{spec_item['root']} tree {tree[:16]}")
    return {"root": spec_item["root"], "files": files}


def load_spec(path: Path) -> dict:
    spec = parse_strict_json_bytes(path.read_bytes(), label="spec")
    if not isinstance(spec, dict) or spec.get("schema") != SPEC_SCHEMA:
        raise _fail("release_document_invalid", "spec_schema")
    missing = {"release_label", "components", "entry", "settings"} - set(spec)
    if missing:
        raise _fail("release_document_invalid", f"spec_missing:{sorted(missing)[0]}")
    extra = set(spec) - {"schema", "release_label", "components", "entry", "settings", "external"}
    if extra:   # a spec cannot bring keys, anchors or approvals of its own
        raise _fail("release_document_invalid", f"spec_unknown:{sorted(extra)[0]}")
    for component in spec["components"]:
        kind = component.get("type")
        needed = {"git": {"name", "repo", "commit", "map"},
                  "file": {"name", "source", "commit", "sha256", "to"}}.get(kind)
        # `approval` is an optional note for readers. It has no effect of any kind.
        if (needed is None or not needed <= set(component)
                or set(component) - needed - {"type", "approval", "exclude"}
                or not _COMMIT.match(str(component["commit"]))):
            raise _fail("release_document_invalid", f"spec_component:{component.get('name')}")
    rel.validate_settings(spec["settings"])
    return spec


def stage(spec: dict, folder: Path, workspace: Path) -> tuple[list[dict], list[dict]]:
    """Write all component files into `folder`; returns (components, external) for release.json."""
    components = []
    for component in spec["components"]:
        where = Path(component["repo"] if component["type"] == "git" else component["source"])
        where = where if where.is_absolute() else workspace / where
        if component["type"] == "git":
            _git_component(folder, component, where)
        else:
            _file_component(folder, component, where)
        components.append({"name": component["name"], "commit": component["commit"],
                           "source": component.get("repo") or component.get("source")})
    return components, [_external(item) for item in spec.get("external", [])]


def _check_decoder(spec: dict, folder: Path) -> None:
    """The signed VRAM budget profile and the decoder that ships must say the same."""
    voice = spec["entry"]["voice_root"]
    shipped = rel.voice_decoder_profile(folder / voice) if voice else "cuda_perf"
    if spec["settings"]["tts_decoder_profile"] != shipped:
        raise _fail("release_document_invalid", f"tts_decoder_profile: Voice-Stand liefert {shipped}")


def _file_list(folder: Path) -> list[dict]:
    files = []
    for path in (p for p in rel.list_tree(folder) if p not in rel.RESERVED_FILES):
        data = (folder / path).read_bytes()
        files.append({"path": path, "sha256": _sha256(data), "bytes": len(data)})
    return files


def _document(spec: dict, folder: Path, components: list, external: list, sequence: int,
              created: str, rollback_of: int | None = None) -> dict:
    return {"schema": rel.RELEASE_SCHEMA, "release_sequence": sequence, "release_label": spec["release_label"],
            "created_at_utc": created, "rollback_of": rollback_of, "entry": spec["entry"],
            "settings": spec["settings"], "components": components, "files": _file_list(folder),
            "external": external}


# ------------------------------------------------------------------ registry signature
def _trust_dir(value: Path | None) -> Path:
    return Path(value) if value else Path(os.environ.get("LOCALAPPDATA", "")) / "NORVAK" / "Trust"


def _platform_root(folder: Path, entry: dict) -> Path:
    return folder / entry["platform_root"]


def _registry_error(folder: Path, entry: dict, trust: Path, signature: Path) -> str:
    platform = _platform_root(folder, entry)
    try:
        verify_registry_bundle(manifest_path=platform / MANIFEST, catalog_path=platform / CATALOG,
                               envelope_path=signature, mode="production", commit_state=False,
                               trust_store_path=trust / DEFAULT_TRUST_STORE_FILENAME,
                               trust_state_path=trust / DEFAULT_TRUST_STATE_FILENAME)
    except IntegrityError as exc:
        return exc.code
    return ""


def _sign_registry(folder: Path, entry: dict, seed: bytes, publisher: str) -> None:
    platform = _platform_root(folder, entry)
    documents = [parse_strict_json_bytes((platform / name).read_bytes(), label=name) for name in (MANIFEST, CATALOG)]
    envelope = build_signed_envelope(*documents, private_seed=seed, publisher_id=publisher, issued_at_utc=_now())
    (folder / entry["registry_signature"]).write_bytes(_json_bytes(envelope))


def _registry_signature(folder: Path, entry: dict, trust: Path, seed: bytes, publisher: str,
                        earlier: list[Path]) -> None:
    """Reuse a signature the platform already accepted for these exact documents; sign only a new
    stand. Re-signing unchanged versions would be refused as a replay."""
    target = folder / entry["registry_signature"]
    for candidate in earlier:
        if candidate.is_file():
            shutil.copyfile(candidate, target)
            if not _registry_error(folder, entry, trust, target):
                return
            target.unlink()
    _sign_registry(folder, entry, seed, publisher)
    error = _registry_error(folder, entry, trust, target)
    if error:
        raise _fail(error, "Manifest/Katalog: manifest_version bzw. registry_version erhoehen")


# ------------------------------------------------------------------ signing
def _operator_key(args: argparse.Namespace) -> tuple[bytes, str]:
    from ad04_trust_admin import load_seed   # same key file handling as the registry signature
    seed, publisher, _key_id = load_seed(argparse.Namespace(trust_dir=_trust_dir(args.trust_dir), key=args.key))
    return seed, publisher


def _installed(home: Path) -> dict[int, Path]:
    releases = home / "releases"
    if not releases.is_dir():
        return {}
    return {int(p.name): p for p in releases.iterdir() if p.is_dir() and p.name.isdigit()}


def _next_sequence(trust: Path, home: Path, previous: Path | None) -> int:
    numbers = [rel.read_release_state(trust)["highest_sequence"], *_installed(home)]
    if previous is not None:
        numbers.append(json.loads((previous / rel.RELEASE_FILE).read_bytes())["release_sequence"])
    return max(numbers) + 1


def _finish(staging: Path, out: Path, doc: dict, seed: bytes, publisher: str, trust: Path,
            attestation: bytes) -> None:
    (staging / att.ATTESTATION_FILE).write_bytes(attestation)
    signature = rel.sign_release(doc, private_seed=seed, publisher_id=publisher, issued_at_utc=_now())
    (staging / rel.RELEASE_FILE).write_bytes(_json_bytes(doc))
    (staging / rel.SIGNATURE_FILE).write_bytes(_json_bytes(signature))
    rel.verify_release(staging, trust_dir=trust).close()
    os.rename(staging, out)


def _staging(out: Path) -> Path:
    staging = out.with_name(out.name + ".partial")
    for path in (out, staging):
        if path.exists():
            raise _fail("release_document_invalid", f"already_exists:{path}")
    staging.mkdir(parents=True)
    return staging


# ------------------------------------------------------------------ commands
def plan(args: argparse.Namespace) -> dict:
    spec = load_spec(args.spec)
    staging = _staging(args.out)
    try:
        components, external = stage(spec, staging, args.workspace)
        _check_decoder(spec, staging)
        doc = _document(spec, staging, components, external, args.sequence or 1,
                        args.created_at or "2000-01-01T00:00:00Z")
        (staging / "release.plan.json").write_bytes(_json_bytes(doc))
        # Canonical bytes: two honest builds of the same candidate give the same file and digest.
        (staging / "candidate.v1.json").write_bytes(rel.canonicalize_json(att.candidate_document(doc)))
        os.rename(staging, args.out)
    except BaseException:
        shutil.rmtree(staging, ignore_errors=True)
        raise
    return {"plan": str(args.out / "release.plan.json"), "files": len(doc["files"]),
            "external_files": sum(len(e["files"]) for e in external),
            "candidate": str(args.out / "candidate.v1.json"), "candidate_sha256": att.candidate_digest(doc)}


def assemble(args: argparse.Namespace) -> dict:
    spec = load_spec(args.spec)
    source = getattr(args, "attestation", None)
    if source is None or not Path(source).is_file():
        raise _fail("release_attestation_missing", "assemble --attestation <Datei des Pruefers>")
    attestation = Path(source).read_bytes()
    trust = _trust_dir(args.trust_dir)
    home = args.home
    previous = args.previous or (_installed(home)[max(_installed(home))] if _installed(home) else None)
    staging = _staging(args.out)
    try:
        components, external = stage(spec, staging, args.workspace)
        _check_decoder(spec, staging)
        # Before the publisher key is even read: the publisher alone can never release anything.
        draft = _document(spec, staging, components, external, 1, "2000-01-01T00:00:00Z")
        try:
            approval = parse_strict_json_bytes(attestation, label="attestation")
        except IntegrityError as exc:
            raise _fail("release_attestation_invalid", exc.detail) from None
        rel.check_approval(draft, approval, trust_dir=trust)
        seed, publisher = _operator_key(args)
        name = spec["entry"]["registry_signature"]
        earlier = ([previous / name] if previous else []) + [trust / ENVELOPE_FILENAME]
        _registry_signature(staging, spec["entry"], trust, seed, publisher, earlier)
        sequence = args.sequence or _next_sequence(trust, home, previous)
        doc = _document(spec, staging, components, external, sequence, args.created_at or _now())
        _finish(staging, args.out, doc, seed, publisher, trust, attestation)
    except BaseException:
        shutil.rmtree(staging, ignore_errors=True)
        raise
    return {"release": str(args.out), "release_sequence": sequence, "files": len(doc["files"]),
            "release_sha256": rel.release_digest(doc)}


def verify(args: argparse.Namespace) -> dict:
    with rel.verify_release(args.release, trust_dir=_trust_dir(args.trust_dir)) as checked:
        return {"release_sequence": checked.doc["release_sequence"], "release_label": checked.doc["release_label"],
                "key_id": checked.key_id, "files": len(checked.doc["files"])}


def _copy_release(source: Path, destination: Path, doc: dict, skip: tuple[str, ...] = ()) -> None:
    for item in doc["files"]:
        if item["path"] not in skip:
            target = destination / item["path"]
            target.parent.mkdir(parents=True, exist_ok=True)
            shutil.copyfile(source / item["path"], target)


def _set_current(home: Path, sequence: int) -> None:
    temp = home / "current.json.new"
    temp.write_bytes(_json_bytes({"release": sequence}))
    os.replace(temp, home / "current.json")


def _install_entry(home: Path, source_root: Path, trust: Path | None, update_verifier: bool) -> bool:
    """The verifier and the start files. Existing ones stay unless the owner asks to replace them."""
    bootstrap = home / "bootstrap"
    if (home / "config.json").exists() and not update_verifier:   # config.json is written after the verifier
        return False
    # rollback checks the registry signature, so the verifier needs the contract schemas as well
    schemas = sorted(p.relative_to(source_root).as_posix()
                     for p in (source_root / "contracts/vortek").glob("*.schema.json"))
    for name in (*BOOTSTRAP_FILES, *schemas):
        target = bootstrap / name
        target.parent.mkdir(parents=True, exist_ok=True)
        shutil.copyfile(source_root / name, target)
    shutil.copyfile(source_root / "scripts/vortek_boot.py", bootstrap / "vortek_boot.py")
    (home / "config.json").write_bytes(_json_bytes(
        {"python": sys.executable, "trustDir": str(trust) if trust else None}))
    (home / "vortek.ps1").write_text(
        "# VORTEK: start | stop | status | preflight | verify | list | rollback | use | keys | rotate | retire |\n"
        "# revoke | release | reviewer   (weitere Optionen werden durchgereicht)\n"
        "$config = Get-Content -LiteralPath \"$PSScriptRoot\\config.json\" -Raw | ConvertFrom-Json\n"
        "& $config.python -I -B \"$PSScriptRoot\\bootstrap\\vortek_boot.py\" @args\n"
        "exit $LASTEXITCODE\n", encoding="utf-8")
    for name, command in (("Start VORTEK", "start"), ("Stop VORTEK", "stop"), ("VORTEK Status", "status")):
        (home / f"{name}.cmd").write_text(
            f"@echo off\npwsh -NoProfile -File \"%~dp0vortek.ps1\" {command} %*\npause\n", encoding="ascii",
            newline="\r\n")
    return True


def install(args: argparse.Namespace) -> dict:
    trust = _trust_dir(args.trust_dir)
    home = args.home
    with rel.verify_release(args.release, trust_dir=trust) as checked:
        sequence = checked.doc["release_sequence"]
        destination = home / "releases" / str(sequence)
        if destination.exists():
            if (destination / rel.RELEASE_FILE).read_bytes() != (checked.folder / rel.RELEASE_FILE).read_bytes():
                raise _fail("integrity_replay_denied", f"release {sequence} ist mit anderem Inhalt installiert")
        else:
            staging = _staging(destination)
            try:
                _copy_release(checked.folder, staging, checked.doc)
                for name in rel.RESERVED_FILES:
                    shutil.copyfile(checked.folder / name, staging / name)
                rel.verify_release(staging, trust_dir=trust).close()
                os.rename(staging, destination)
            except BaseException:
                shutil.rmtree(staging, ignore_errors=True)
                raise
        platform = _platform_root(checked.folder, checked.doc["entry"])
        updated = _install_entry(home, platform, args.trust_dir, args.update_verifier)
    rel.verify_release(destination, trust_dir=trust).close()
    _set_current(home, sequence)
    return {"installed": str(destination), "current": sequence, "verifier_written": updated,
            "start": str(home / "Start VORTEK.cmd")}


def rollback(args: argparse.Namespace) -> dict:
    """An authorised way back: the old files, signed again with today's key under a higher number."""
    trust, home = _trust_dir(args.trust_dir), args.home
    installed = _installed(home)
    if args.to not in installed:
        raise _fail("release_artifact_missing", f"release {args.to} ist nicht installiert")
    seed, publisher = _operator_key(args)
    with rel.verify_release(installed[args.to], trust_dir=trust, enforce_sequence=False) as old:
        sequence = _next_sequence(trust, home, None)
        destination = home / "releases" / str(sequence)
        staging = _staging(destination)
        try:
            entry = old.doc["entry"]
            _copy_release(old.folder, staging, old.doc, skip=(entry["registry_signature"],))
            target = staging / entry["registry_signature"]
            shutil.copyfile(old.path("registry_signature"), target)
            error = _registry_error(staging, entry, trust, target)
            if error:
                target.unlink()
                _sign_registry(staging, entry, seed, publisher)
                error = _registry_error(staging, entry, trust, target)
            # Only the version floor may block an authorised rollback; anything else stays an error.
            lower_floor = error in ("integrity_downgrade_denied", "integrity_replay_denied")
            if error and not lower_floor:
                raise _fail(error, "registry")
            doc = dict(old.doc, release_sequence=sequence, rollback_of=args.to, created_at_utc=_now(),
                       files=_file_list(staging))
            # The way back leads only to content a reviewer approved: the old attestation must still fit.
            _finish(staging, destination, doc, seed, publisher, trust,
                    (old.folder / att.ATTESTATION_FILE).read_bytes())
        except BaseException:
            shutil.rmtree(staging, ignore_errors=True)
            raise
    if lower_floor:
        forget_accepted_registry(publisher, trust_state_path=trust / DEFAULT_TRUST_STATE_FILENAME, confirm=True)
    rel.verify_release(destination, trust_dir=trust, commit=True).close()
    _set_current(home, sequence)
    return {"current": sequence, "rollback_of": args.to, "registry_floor_reset": lower_floor}


def use(args: argparse.Namespace) -> dict:
    if args.to not in _installed(args.home):
        raise _fail("release_artifact_missing", f"release {args.to} ist nicht installiert")
    _set_current(args.home, args.to)
    return {"current": args.to, "note": "Aeltere Releases als das angenommene starten nicht; dafuer `rollback`."}


def listing(args: argparse.Namespace) -> dict:
    current = None
    if (args.home / "current.json").is_file():
        current = json.loads((args.home / "current.json").read_bytes())["release"]
    state = rel.read_release_state(_trust_dir(args.trust_dir))
    releases = []
    for sequence, folder in sorted(_installed(args.home).items()):
        doc = json.loads((folder / rel.RELEASE_FILE).read_bytes())
        releases.append({"release": sequence, "label": doc["release_label"], "rollback_of": doc["rollback_of"]})
    return {"current": current, "accepted_floor": state["highest_sequence"], "installed": releases}


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = parser.add_subparsers(dest="command", required=True)
    for name in ("plan", "assemble", "verify", "install", "rollback", "use", "list"):
        command = sub.add_parser(name)
        command.add_argument("--trust-dir", type=Path)
        command.add_argument("--home", type=Path, default=default_home())
        if name in ("plan", "assemble"):
            command.add_argument("--spec", type=Path, required=True)
            command.add_argument("--out", type=Path, required=True)
            command.add_argument("--workspace", type=Path, default=ROOT.parents[1],
                                 help="Basis fuer relative Pfade der Spezifikation")
            command.add_argument("--sequence", type=int)
            command.add_argument("--created-at", help="fuer einen byte-gleichen Nachbau")
        if name == "assemble":
            command.add_argument("--previous", type=Path)
            command.add_argument("--attestation", type=Path, help="signierte Freigabe des Pruefers")
        if name in ("assemble", "rollback"):
            command.add_argument("--key", type=Path)
        if name in ("verify", "install"):
            command.add_argument("--release", type=Path, required=True)
        if name in ("rollback", "use"):
            command.add_argument("--to", type=int, required=True)
        if name == "install":
            command.add_argument("--update-verifier", action="store_true")
        if name in ("assemble", "install", "rollback", "use"):
            command.add_argument("--confirm", action="store_true", help="ausdrueckliche Betreiberbestaetigung")
    return parser


def main(argv: list[str] | None = None) -> int:
    args = build_parser().parse_args(argv)
    handlers = {"plan": plan, "assemble": assemble, "verify": verify, "install": install, "rollback": rollback,
                "use": use, "list": listing}
    try:
        if not getattr(args, "confirm", True):
            raise _fail("integrity_bootstrap_required", "--confirm fehlt")
        if getattr(args, "out", None):
            args.out = args.out.resolve()
        args.home = args.home.resolve()
        result = handlers[args.command](args)
    except IntegrityError as exc:
        print(json.dumps({"ok": False, "error_code": exc.code, "detail": exc.detail,
                          "meaning": rel.DIAGNOSIS.get(exc.code)}, indent=2, ensure_ascii=False))
        return 1
    except (OSError, ValueError, KeyError) as exc:
        print(json.dumps({"ok": False, "error_code": "release_failed", "detail": f"{type(exc).__name__}: {exc}"},
                         indent=2, ensure_ascii=False))
        return 1
    print(json.dumps({"ok": True, **result}, indent=2, ensure_ascii=False))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
