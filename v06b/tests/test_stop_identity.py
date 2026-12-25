"""HF01/D: the stop path ends exactly the process it has verified.

Every target here is a stand-in this test started itself. Sessions live in a throwaway
FERRUM_RUNTIME_DIR with random free ports, so no real VORTEK/FERRUM process is ever a target.
No microphone, GPU, model or network.
"""

from __future__ import annotations

import ctypes
import json
import os
import shutil
import socket
import subprocess
import sys
import tempfile
import unittest
from datetime import datetime, timedelta, timezone
from pathlib import Path

V06B = Path(__file__).resolve().parents[1]
STOP = V06B / "stop-v06b.ps1"
TREE = V06B / "process-tree.ps1"
SHELL = shutil.which("pwsh")
# The interpreter itself, not a venv launcher: exactly one process per stand-in.
STANDIN = getattr(sys, "_base_executable", sys.executable)

# Loads only the top-level functions of the stop script; its main part and self-test do not run.
PRELUDE = r"""
$ErrorActionPreference = 'Stop'
$ast = [System.Management.Automation.Language.Parser]::ParseFile($env:STOP_SCRIPT, [ref]$null, [ref]$null)
foreach ($f in $ast.FindAll({ param($n) $n -is [System.Management.Automation.Language.FunctionDefinitionAst] }, $false)) {
    if ($f.Parent -is [System.Management.Automation.Language.NamedBlockAst]) { Invoke-Expression $f.Extent.Text }
}
. $env:TREE_SCRIPT
$script:killed = @(); $script:warnings = @(); $script:shutdownFailed = $false
"""


def start_time(process: subprocess.Popen) -> str:
    created, unused = ctypes.c_ulonglong(), ctypes.c_ulonglong()
    ok = ctypes.windll.kernel32.GetProcessTimes(
        int(process._handle), ctypes.byref(created), ctypes.byref(unused), ctypes.byref(unused), ctypes.byref(unused))
    assert ok
    moment = datetime(1601, 1, 1, tzinfo=timezone.utc) + timedelta(microseconds=created.value // 10)
    return moment.strftime("%Y-%m-%dT%H:%M:%S.%fZ")


def free_port() -> int:
    with socket.socket() as probe:
        probe.bind(("127.0.0.1", 0))
        return probe.getsockname()[1]


@unittest.skipUnless(os.name == "nt" and SHELL, "Windows with pwsh")
class StopIdentity(unittest.TestCase):
    def setUp(self) -> None:
        self.base = Path(tempfile.mkdtemp(prefix="stop-identity-"))
        (self.base / "v06b").mkdir()
        self.session = self.base / "v06b" / "session.json"
        self.config = str(self.base / "voice-test.toml")
        self.processes: list[subprocess.Popen] = []

    def tearDown(self) -> None:
        for process in self.processes:
            if process.poll() is None:
                process.kill()
            process.wait(10)
        shutil.rmtree(self.base, ignore_errors=True)

    def standin(self, *markers: str) -> subprocess.Popen:
        process = subprocess.Popen([STANDIN, "-I", "-c", "import time; time.sleep(120)", *markers],
                                   creationflags=subprocess.CREATE_NO_WINDOW)
        self.processes.append(process)
        return process

    def engine(self) -> subprocess.Popen:
        return self.standin(self.config, str(self.base))

    def run_stop(self, **fields) -> subprocess.CompletedProcess:
        document = {"version": "v06b", "workRoot": str(self.base), "config": self.config,
                    "audioCppPort": free_port(), **fields}
        self.session.write_text(json.dumps(document), encoding="utf-8")
        env = dict(os.environ, FERRUM_RUNTIME_DIR=str(self.base))
        return subprocess.run([SHELL, "-NoProfile", "-File", str(STOP)], env=env, capture_output=True, text=True,
                              timeout=90)

    def report(self) -> list[dict]:
        return json.loads((self.base / "v06b" / "session.shutdown-failure.json").read_text(encoding="utf-8"))["targets"]

    def assert_survives(self, done: subprocess.CompletedProcess, process: subprocess.Popen) -> None:
        self.assertEqual(done.returncode, 1, done.stdout + done.stderr)
        self.assertIsNone(process.poll(), "a process that was not verified must not be ended")
        self.assertTrue(self.session.is_file(), "the session stays for diagnosis")

    # ---- the whole script
    def test_the_verified_process_is_stopped(self) -> None:
        engine = self.engine()
        done = self.run_stop(enginePid=engine.pid, engineStartUtc=start_time(engine))
        self.assertEqual(done.returncode, 0, done.stdout + done.stderr)
        self.assertIsNotNone(engine.wait(10))
        self.assertFalse(self.session.exists())

    def test_a_reused_pid_is_left_alone(self) -> None:
        other = self.engine()   # same number and markers, but not created when the session says
        done = self.run_stop(enginePid=other.pid, engineStartUtc="2020-01-01T00:00:00.000000Z")
        self.assert_survives(done, other)
        self.assertEqual(self.report()[0]["action"], "identity-mismatch")

    def test_wrong_markers_are_left_alone(self) -> None:
        other = self.standin("something-else")
        done = self.run_stop(enginePid=other.pid, engineStartUtc=start_time(other))
        self.assert_survives(done, other)

    def test_missing_ownership_is_left_alone(self) -> None:
        other = self.engine()
        self.assert_survives(self.run_stop(enginePid=other.pid), other)

    def test_an_already_ended_process_is_not_an_error(self) -> None:
        engine = self.engine()
        started = start_time(engine)
        engine.kill()
        engine.wait(10)
        done = self.run_stop(enginePid=engine.pid, engineStartUtc=started)
        self.assertEqual(done.returncode, 0, done.stdout + done.stderr)
        self.assertFalse(self.session.exists())

    def test_recorded_sidecars_need_their_own_identity(self) -> None:
        ours = self.standin(str(self.base), "sidecars")
        reused = self.standin(str(self.base), "sidecars")
        done = self.run_stop(sidecars=[{"pid": ours.pid, "startedUtc": start_time(ours)},
                                       {"pid": reused.pid, "startedUtc": "2020-01-01T00:00:00.000000Z"}])
        self.assertEqual(done.returncode, 0, done.stdout + done.stderr)
        self.assertIsNotNone(ours.wait(10))
        self.assertIsNone(reused.poll())
        foreign = self.standin("no-markers")
        self.assert_survives(self.run_stop(sidecars=[{"pid": foreign.pid, "startedUtc": start_time(foreign)}]), foreign)

    # ---- the handle between check and stop
    def harness(self, body: str, **ids: int) -> dict:
        script = self.base / "harness.ps1"
        script.write_text(PRELUDE + body + "\n'RESULT ' + ($out | ConvertTo-Json -Compress)\n", encoding="utf-8")
        env = dict(os.environ, STOP_SCRIPT=str(STOP), TREE_SCRIPT=str(TREE),
                   **{name: str(value) for name, value in ids.items()})
        done = subprocess.run([SHELL, "-NoProfile", "-File", str(script)], env=env, capture_output=True, text=True,
                              timeout=90)
        lines = [line for line in done.stdout.splitlines() if line.startswith("RESULT ")]
        self.assertEqual(len(lines), 1, done.stdout + done.stderr)
        return json.loads(lines[0][7:])

    def test_the_stop_hits_the_verified_handle_not_whatever_the_number_means_now(self) -> None:
        verified, other = self.engine(), self.engine()
        out = self.harness("""
$info = Get-ProcessIdentity ([int]$env:A)
$info.ProcessId = [int]$env:B          # as if the number had passed to another process meanwhile
$out = @{ stopped = (Stop-VerifiedProcess $info 'engine') }""", A=verified.pid, B=other.pid)
        self.assertTrue(out["stopped"])
        self.assertIsNotNone(verified.wait(10))
        self.assertIsNone(other.poll())

    def test_process_gone_between_check_and_stop(self) -> None:
        verified = self.engine()
        out = self.harness("""
$info = Get-ProcessIdentity ([int]$env:A)
$info.Pinned.Kill(); $null = $info.Pinned.WaitForExit(5000)
$stopped = Stop-VerifiedProcess $info 'engine'
$out = @{ stopped = $stopped; killed = @($script:killed).Count; failed = $script:shutdownFailed
          again = (Get-ProcessIdentity ([int]$env:A)) -eq $null }""", A=verified.pid)
        self.assertEqual(out, {"stopped": True, "killed": 0, "failed": False, "again": True})

    def test_no_handle_means_no_stop(self) -> None:
        other = self.engine()
        out = self.harness("""
$info = Get-ProcessIdentity ([int]$env:A)
$info.Pinned = $null
$stopped = Stop-VerifiedProcess $info 'engine'
$system = Get-ProcessIdentity 4          # the System process: exists, cannot be opened, is only read
$out = @{ stopped = $stopped; failed = $script:shutdownFailed; systemPinned = [bool]$system.Pinned
          systemMatches = (Test-ProcessIdentity $system '2020-01-01T00:00:00Z' @()) }""", A=other.pid)
        self.assertEqual(out, {"stopped": False, "failed": True, "systemPinned": False, "systemMatches": False})
        self.assertIsNone(other.poll())

    def test_own_tree_cleanup_checks_each_child_again(self) -> None:
        root, stranger = self.engine(), self.engine()
        self.harness("""
function Get-DescendantProcesses { param($RootProcessId, $RootStartUtc, $All)
    [pscustomobject]@{ ProcessId = [int]$env:B; Depth = 1; CreationDate = [datetime]'2020-01-01T00:00:00Z' } }
Stop-OwnProcessTree ([System.Diagnostics.Process]::GetProcessById([int]$env:A))
$out = @{ done = $true }""", A=root.pid, B=stranger.pid)
        self.assertIsNotNone(root.wait(10))
        self.assertIsNone(stranger.poll(), "a child whose creation time differs is another process")

    def test_no_stop_by_number_is_left(self) -> None:
        for script in (STOP, TREE):
            with self.subTest(script=script.name):
                out = self.harness("""
$found = [System.Management.Automation.Language.Parser]::ParseFile($env:CHECK, [ref]$null, [ref]$null)
$names = @($found.FindAll({ param($n) $n -is [System.Management.Automation.Language.CommandAst] }, $true) |
    ForEach-Object { $_.GetCommandName() })
$out = @{ byNumber = @($names | Where-Object { $_ -in 'Stop-Process', 'taskkill', 'taskkill.exe', 'kill' }).Count }""",
                                   CHECK=script)
                self.assertEqual(out["byNumber"], 0)


if __name__ == "__main__":
    unittest.main()
