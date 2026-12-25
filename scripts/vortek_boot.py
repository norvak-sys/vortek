"""Installed entry point: check the current release, then run its own launcher.

This file and the modules next to it are copied once into <VORTEK home>\\bootstrap. They are the
trust anchor together with the trust store: nothing of a release runs before it passed here.
The verified files stay locked against changes for as long as the launcher runs.
"""

from __future__ import annotations

import json
import os
import subprocess
import sys
from pathlib import Path

sys.dont_write_bytecode = True
BOOTSTRAP = Path(__file__).resolve().parent
sys.path.insert(0, str(BOOTSTRAP))   # started with -I: nothing else is added

from evolution_platform.vortek.integrity import IntegrityError  # noqa: E402
from evolution_platform.vortek.release import diagnose, verify_release  # noqa: E402

COMMANDS = ("start", "stop", "status", "preflight", "verify", "release")
# Handled by the installed tools themselves, so they work even when the current release is damaged.
RELEASE_TOOL = ("list", "rollback", "use")
KEY_TOOL = ("keys", "rotate", "retire", "revoke")
REVIEW_TOOL = "reviewer"   # reviewer list | register | revoke


def _option(arguments: list[str], name: str) -> str | None:
    for index, value in enumerate(arguments):
        if value == name and index + 1 < len(arguments):
            return arguments[index + 1]
        if value.startswith(name + "="):
            return value.split("=", 1)[1]
    return None


def _report_stop(arguments: list[str]) -> None:
    """Stopping works even when the release is rejected; nothing from it is executed for that."""
    run_dir = Path(_option(arguments, "--run-dir")
                   or Path(os.environ.get("LOCALAPPDATA", "")) / "NORVAK" / "Runtime")
    if (run_dir / "session.json").is_file():
        (run_dir / "stop.request").write_text("stop", encoding="utf-8")
        print("Stopp an die laufende Sitzung gemeldet.")


def _tool(home: Path, command: str, extra: list[str]) -> int:
    try:
        trust = json.loads((home / "config.json").read_text(encoding="utf-8")).get("trustDir")
    except (OSError, ValueError, AttributeError):
        print(f"Installation unvollstaendig: config.json unter {home}")
        return 1
    sys.path.insert(0, str(BOOTSTRAP / "scripts"))
    arguments = [command, *extra, *(["--trust-dir", trust] if trust else [])]
    if command == REVIEW_TOOL:
        import vortek_review
        return vortek_review.main(arguments[1:])
    if command in RELEASE_TOOL:
        import vortek_release
        return vortek_release.main([*arguments, "--home", str(home)])
    import ad04_trust_admin
    return ad04_trust_admin.main(arguments)


def main(argv: list[str]) -> int:
    known = COMMANDS + RELEASE_TOOL + KEY_TOOL + (REVIEW_TOOL,)
    if not argv or argv[0] not in known:
        print("Aufruf: vortek " + " | ".join(known))
        return 2
    command, extra = argv[0], argv[1:]
    if any(a.split("=", 1)[0] in ("--release", "--trust-dir") for a in extra):
        print("--release und --trust-dir legt die Installation fest.")
        return 2
    home = BOOTSTRAP.parent
    if command in RELEASE_TOOL + KEY_TOOL + (REVIEW_TOOL,):
        return _tool(home, command, extra)
    try:
        config = json.loads((home / "config.json").read_text(encoding="utf-8"))
        sequence = int(json.loads((home / "current.json").read_text(encoding="utf-8"))["release"])
    except (OSError, ValueError, KeyError, TypeError):
        print(f"Installation unvollstaendig: config.json/current.json unter {home}")
        return 1
    folder = home / "releases" / str(sequence)
    try:
        release = verify_release(folder, trust_dir=config.get("trustDir"), pin=True)
    except IntegrityError as exc:
        print(f"Release {sequence} abgelehnt: {diagnose(exc)}")
        if command == "stop":
            _report_stop(extra)
        return 1
    with release:
        if command == "verify":
            doc = release.doc
            print(f"Release {sequence} ({doc['release_label']}) ist echt: {len(doc['files'])} Dateien, "
                  f"Schluessel {release.key_id[:16]}...")
            return 0
        env = {k: v for k, v in os.environ.items() if not k.upper().startswith("PYTHON")}
        env["PYTHONDONTWRITEBYTECODE"] = "1"
        launcher = release.path("platform_root") / "scripts" / "vortek_runtime.py"
        arguments = [config["python"], "-B", "-s", "-P", str(launcher), command, "--release", str(folder), *extra]
        if config.get("trustDir"):
            arguments += ["--trust-dir", config["trustDir"]]
        child = subprocess.Popen(arguments, env=env, cwd=str(home))
        while True:
            try:
                return child.wait()
            except KeyboardInterrupt:   # Ctrl+C reaches the launcher too; let it shut down in order
                continue


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
