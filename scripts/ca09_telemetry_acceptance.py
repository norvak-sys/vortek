#!/usr/bin/env python3
"""CA09: Abnahme der Telemetrie-Kette Core -> JARVIS -> Gateway -> Plattform -> Antworttext.

Ohne Modell, GPU, Mikrofon und Ausgabe; der Sprachkanal selbst ist nicht Teil dieser Abnahme. Nur lesend gegenueber Core und Benutzerprofil: die Core-Einstellungen
werden in ein Temp-Profil kopiert, die Plattform laeuft signiert mit einem Wegwerf-Trust-Store im Temp-Ordner.

    python scripts/ca09_telemetry_acceptance.py                    # Export muss laufen
    python scripts/ca09_telemetry_acceptance.py --expect-disabled  # belegt das sichere Verhalten ohne Export

Exit 0 = alle Stufen bestanden, 1 = mindestens eine Stufe nicht, 2 = nicht ausfuehrbar.
"""

from __future__ import annotations

import argparse
import base64
import hashlib
import json
import os
import re
import secrets
import shutil
import socket
import subprocess
import sys
import tempfile
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
sys.path[:0] = [str(ROOT), str(ROOT / "scripts")]

import vortek_runtime  # noqa: E402

EXPORT = Path(r"C:\Program Files (x86)\Steam\steamapps\common\wallpaper_engine\projects\myprojects\Jarvis_Ferrum_J04\data")
SETTINGS = Path("FERRUM LABS") / "Ferrum Core" / "ferrum-rc2.settings"
# (Frage, Gateway-Wert, erlaubte Abweichung): Messwerte aendern sich zwischen Abruf und Antwort.
QUESTIONS = (("Wie warm ist meine Grafikkarte gerade?", "gpuTempC", 5.0),
             ("Wie ausgelastet ist mein Prozessor?", "cpuLoadPct", 100.0),
             ("Wie viel Grafikspeicher ist frei?", "vramTotalGb", 100.0))

_results: list[tuple[str, bool, str]] = []


def check(name: str, ok: bool, note: str = "") -> bool:
    _results.append((name, bool(ok), note))
    print(f"  [{'OK ' if ok else 'NEIN'}] {name}{'  ' + note if note else ''}", flush=True)
    return bool(ok)


def free_port() -> int:
    with socket.socket() as probe:
        probe.bind(("127.0.0.1", 0))
        return probe.getsockname()[1]


def jarvis_running() -> bool:
    listing = subprocess.run(["tasklist", "/FI", "IMAGENAME eq ferrum-jarvis.exe", "/FO", "CSV", "/NH"],
                             capture_output=True, timeout=20).stdout or b""   # OEM-Codepage: Bytes pruefen
    return b"ferrum-jarvis.exe" in listing


def stage_core(expect_disabled: bool) -> None:
    lines = (Path(os.environ["LOCALAPPDATA"]) / SETTINGS).read_text(encoding="ascii").split("\n")
    enabled, pin = lines[3] == "true", lines[4].split(" ")[0]
    if expect_disabled:
        check("core-export-ist-aus", not enabled, "laut Core-Einstellungen")
        return
    if not check("core-export-eingeschaltet", enabled, "Ferrum Core: Einstellungen · Export"):
        return
    first = json.loads((EXPORT / "j04-snapshot.json").read_bytes())
    time.sleep(3)
    second = json.loads((EXPORT / "j04-snapshot.json").read_bytes())
    kid = base64.urlsafe_b64encode(bytes.fromhex(pin)).decode().rstrip("=")
    key = base64.b64decode((EXPORT / "j04-pubkey.b64").read_text(encoding="ascii").strip())
    check("core-anker", second["kid"] == kid and hashlib.sha256(key).hexdigest() == pin, "Schluessel wie gebunden")
    age = int(time.time()) - second["iat"]
    check("core-frisch", age <= 5, f"Alter {age} s, gueltig 5 s")
    check("core-sequenz", second["sid"] == first["sid"] and second["seq"] > first["seq"],
          f"{first['seq']} -> {second['seq']}")


def spoken(store, text: str, turn_id: str) -> str:
    """Derselbe Turn-Pfad wie `/v1/jarvis/ask`, ohne dessen Sprachkanal-Pruefung: hier laeuft keine
    Voice-Engine, die Ereignisse liefern koennte. Ueber HTTP bleibt der Sprachweg dabei gesperrt."""
    secret, session_id, device_id = store._voice_channel_credential()
    result = store.handle_voice_turn(secret, session_id, device_id, turn_id, text)
    return str(result.get("text") or result.get("error_code") or "")


def stage_chain(args: argparse.Namespace, temp: Path) -> None:
    run_dir, profile, trust = temp / "run", temp / "profile", temp / "trust"
    run_dir.mkdir()
    (profile / SETTINGS).parent.mkdir(parents=True)
    drop = ("FERRUM_", "VORTEK_", "NVIDIA_", "NORVAK_", "EVOLUTION_")
    base = {k: v for k, v in os.environ.items() if not k.startswith(drop)}
    base.update(LOCALAPPDATA=str(profile), HTTPS_PROXY="http://127.0.0.1:9", PYTHONPATH=str(ROOT))
    admin = subprocess.run(
        [sys.executable, str(ROOT / "scripts" / "ad04_trust_admin.py"), "init", "--confirm",
         "--trust-dir", str(trust), "--publisher-id", "ca09-acceptance"],
        capture_output=True, text=True, env=base, timeout=60)
    if not check("wegwerf-trust-store", admin.returncode == 0, "nur fuer diesen Lauf"):
        return
    # JARVIS legt sein Temp-Profil selbst an; danach die Kopie der Core-Einstellungen dazu.
    subprocess.run([str(args.jarvis_exe), "--evolution"], input="", capture_output=True, env=base, text=True,
                   timeout=30)
    (profile / SETTINGS).parent.mkdir(parents=True, exist_ok=True)
    shutil.copy2(Path(os.environ["LOCALAPPDATA"]) / SETTINGS, profile / SETTINGS)

    gateway_port = free_port()
    gateway_token, channel = secrets.token_urlsafe(32), secrets.token_urlsafe(32)
    gateway_env = dict(
        base, FERRUM_GATEWAY_BIND="127.0.0.1", FERRUM_GATEWAY_PORT=str(gateway_port),
        FERRUM_GATEWAY_TOKEN=gateway_token,
        FERRUM_GATEWAY_ALLOWED_ORIGIN=f"http://127.0.0.1:{gateway_port}",
        FERRUM_GATEWAY_AUDIT_LOG=(run_dir / "gateway-audit.jsonl").as_posix(),
        FERRUM_GATEWAY_USAGE_FILE=str(run_dir / "gateway-usage.json"),
        FERRUM_JARVIS_ENABLED="1", FERRUM_JARVIS_BIN=str(args.jarvis_exe), FERRUM_JARVIS_IDENTITY_MODE="legacy",
        FERRUM_JARVIS_PERSONAL="0", FERRUM_JARVIS_ALLOW_FCC="0",
        FERRUM_BRAIN_ENTRY=secrets.token_hex(32), FERRUM_BRAIN_LAB="5", FERRUM_BRAIN_MEMORY_WRITE="0",
        FERRUM_GPU_ENABLED="0")
    platform_env = dict(
        base, EVOLUTION_PLATFORM_TOKEN=secrets.token_urlsafe(32), FERRUM_GATEWAY_TOKEN=gateway_token,
        NORVAK_VOICE_CHANNEL_TOKEN=channel, VORTEK_LOCAL_MODEL=args.model, VORTEK_AUDIT_PATH=str(run_dir / "audit.jsonl"),
        VORTEK_TRUST_STORE_PATH=str(trust / "trust-store.v1.json"),
        VORTEK_TRUST_STATE_PATH=str(trust / "trust-state.v1.json"),
        VORTEK_SIGNATURE_ENVELOPE_PATH=str(trust / "vortek.signature-envelope.v1.json"))

    config, error = vortek_runtime.render_gateway_config(args.gateway_config, args.model, args.ollama_url, run_dir)
    if not check("gateway-konfiguration", not error, error):
        return
    processes, server = [], None
    try:
        gateway_url = f"http://127.0.0.1:{gateway_port}"
        processes.append(vortek_runtime._spawn([str(args.gateway_exe), "--config", str(config)], gateway_env,
                                               run_dir, run_dir / "gateway.log"))
        if not check("gateway-bereit",
                     vortek_runtime._wait_health(gateway_url + "/health", processes[-1], gateway_token, 20)):
            return
        _code, body = vortek_runtime._request(gateway_url + "/v1/jarvis/telemetry", gateway_token, timeout=10)
        data = body.get("data") or {}
        values = data.get("values") or {}
        if args.expect_disabled:
            check("gateway-ohne-messwerte", data.get("live") is not True and not values,
                  str(data.get("code") or data.get("trust") or body.get("error") or "")[:60])
        else:
            check("jarvis-verifiziert", data.get("trust") == "j04sig2-signed", str(data.get("trust")))
            check("gateway-live", data.get("live") is True and bool(values), f"{len(values)} Werte")

        os.environ.clear()
        os.environ.update(platform_env)
        from evolution_platform.server import create_platform_server

        server, _token = create_platform_server(port=0, auth_token=platform_env["EVOLUTION_PLATFORM_TOKEN"],
                                                voice_channel_token=platform_env["NORVAK_VOICE_CHANNEL_TOKEN"])
        store = server.state_store
        store.runtime.gateway_port, store.runtime.gateway_token = gateway_port, gateway_token
        if not check("plattform-signiert", store.action_init_error is None
                     and store.action_registry.integrity_status == "signed_verified",
                     str(store.action_init_error or store.action_registry.integrity_status)):
            return
        for index, (question, metric, tolerance) in enumerate(QUESTIONS):
            _code, body = vortek_runtime._request(gateway_url + "/v1/jarvis/telemetry", gateway_token, timeout=10)
            expected = ((body.get("data") or {}).get("values") or {}).get(metric)
            answer = spoken(store, question, f"ca09-{index}")
            numbers = [float(n.replace(",", ".")) for n in re.findall(r"\d+(?:[.,]\d+)?", answer)]
            if args.expect_disabled:
                check(f"antwort-{metric}", "nicht verfügbar" in answer and not numbers, answer[:120])
            else:
                check(f"antwort-{metric}", expected is not None
                      and any(abs(n - float(expected)) <= tolerance for n in numbers),
                      f"Gateway {expected}; „{answer[:120]}“")
    finally:
        if server is not None:
            server.server_close()
        for process in reversed(processes):   # nur selbst gestartete Prozesse samt JARVIS-Kind
            subprocess.run(["taskkill", "/PID", str(process.pid), "/T", "/F"], capture_output=True, timeout=30)
            process.wait(timeout=30)


def main(argv: list[str] | None = None) -> int:
    defaults = vortek_runtime.build_parser().parse_args(["preflight"])
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--expect-disabled", action="store_true")
    parser.add_argument("--gateway-exe", type=Path, default=defaults.gateway_exe)
    parser.add_argument("--jarvis-exe", type=Path, default=defaults.jarvis_exe)
    parser.add_argument("--gateway-config", type=Path, default=defaults.gateway_config)
    args = parser.parse_args(argv)
    args.model, args.ollama_url = defaults.model, defaults.ollama_url
    if not args.gateway_exe.is_file() or not args.jarvis_exe.is_file():
        print("Gateway- oder JARVIS-Programm fehlt.")
        return 2
    if jarvis_running():
        print("JARVIS laeuft bereits (anderer Lauf). Erst beenden; dieses Skript beendet nichts Fremdes.")
        return 2
    print(f"JARVIS: {hashlib.sha256(args.jarvis_exe.read_bytes()).hexdigest()[:16]}…")
    with tempfile.TemporaryDirectory(prefix="vortek-ca09-telemetry-", ignore_cleanup_errors=True) as temp:
        stage_core(args.expect_disabled)
        stage_chain(args, Path(temp))
    failed = [name for name, ok, _ in _results if not ok]
    print(f"\nERGEBNIS: {len(_results) - len(failed)}/{len(_results)} bestanden" +
          (f"; offen: {', '.join(failed)}" if failed else ""))
    return 1 if failed else 0


if __name__ == "__main__":
    raise SystemExit(main())
