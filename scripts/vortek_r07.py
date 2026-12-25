"""R07-10: kontrollierte Fehlerfaelle gegen die laufende VORTEK-Sitzung (nur Windows).

Trifft ausschliesslich Prozesse, die zur eingetragenen Sitzung gehoeren: das Gateway mit der
PID aus session.json und dessen direktes JARVIS-Kind. Passt etwas nicht, passiert nichts.

    child-kill    JARVIS-Kind beenden (Absturz)
    child-stall   JARVIS-Kind 30 s anhalten (echtes 25-s-Zeitlimit), danach fortsetzen
    gateway-end   Gateway beenden (der Launcher muss die ganze Sitzung abbauen)
"""
from __future__ import annotations

import argparse
import ctypes
import json
import os
import signal
import subprocess
import time
from pathlib import Path

GATEWAY_NAME, CHILD_NAME = "ferrum-gateway.exe", "ferrum-jarvis.exe"
STALL_SECONDS = 30
_SUSPEND_RESUME = 0x0800  # PROCESS_SUSPEND_RESUME


def process_table() -> list[dict]:
    script = ("Get-CimInstance Win32_Process | Select-Object ProcessId,ParentProcessId,Name | ConvertTo-Json -Compress")
    out = subprocess.run(["pwsh", "-NoProfile", "-NonInteractive", "-Command", script],
                         capture_output=True, text=True, timeout=60, check=True).stdout
    return json.loads(out)


def select_target(case: str, session: dict, table: list[dict]) -> int:
    gateway_pid = session.get("gatewayPid")
    gateway = [p for p in table if p["ProcessId"] == gateway_pid]
    if not gateway or gateway[0]["Name"].lower() != GATEWAY_NAME:
        raise SystemExit("Das eingetragene Gateway laeuft nicht; nichts unternommen.")
    if case == "gateway-end":
        return gateway_pid
    children = [p for p in table if p["ParentProcessId"] == gateway_pid and p["Name"].lower() == CHILD_NAME]
    if len(children) != 1:
        raise SystemExit(f"Erwartet genau ein JARVIS-Kind, gefunden: {len(children)}. Nichts unternommen.")
    return children[0]["ProcessId"]


def stall(pid: int, seconds: float) -> None:
    kernel32, ntdll = ctypes.WinDLL("kernel32", use_last_error=True), ctypes.WinDLL("ntdll")
    kernel32.OpenProcess.restype = ctypes.c_void_p
    handle = kernel32.OpenProcess(_SUSPEND_RESUME, False, pid)
    if not handle:
        raise SystemExit(f"Prozess {pid} nicht zugaenglich (Fehler {ctypes.get_last_error()}).")
    handle = ctypes.c_void_p(handle)
    try:
        if ntdll.NtSuspendProcess(handle) != 0:
            raise SystemExit(f"Anhalten von {pid} fehlgeschlagen.")
        try:
            time.sleep(seconds)
        finally:  # auch bei Strg+C fortsetzen
            ntdll.NtResumeProcess(handle)
    finally:
        kernel32.CloseHandle(handle)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("case", choices=("child-kill", "child-stall", "gateway-end"))
    parser.add_argument("--run-dir", type=Path,
                        default=Path(os.environ.get("LOCALAPPDATA", "")) / "NORVAK" / "Runtime")
    parser.add_argument("--confirm", action="store_true", help="ohne diesen Schalter wird nur das Ziel angezeigt")
    args = parser.parse_args(argv)
    state = args.run_dir / "session.json"
    if not state.is_file():
        raise SystemExit("Keine eingetragene Sitzung.")
    pid = select_target(args.case, json.loads(state.read_text(encoding="utf-8")), process_table())
    print(f"{args.case}: Ziel PID {pid}")
    if not args.confirm:
        print("Nur Anzeige. Zum Ausfuehren --confirm anhaengen.")
        return 0
    if args.case == "child-stall":
        print(f"Halte {pid} fuer {STALL_SECONDS} s an ...")
        stall(pid, STALL_SECONDS)
        print("Fortgesetzt.")
    else:
        os.kill(pid, signal.SIGTERM)  # Windows: TerminateProcess
        print("Beendet.")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
