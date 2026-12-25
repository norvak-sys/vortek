if __name__ == "__main__":
    import _isolate  # noqa: F401,E402 - direkter Aufruf: Profilisolation
import os
import subprocess
import sys
import threading
import time
import unittest

from scripts import vortek_r07 as r07

GATEWAY = {"ProcessId": 10, "ParentProcessId": 1, "Name": "ferrum-gateway.exe"}
CHILD = {"ProcessId": 11, "ParentProcessId": 10, "Name": "ferrum-jarvis.exe"}
FOREIGN = {"ProcessId": 12, "ParentProcessId": 99, "Name": "ferrum-jarvis.exe"}


class TestTargetSelection(unittest.TestCase):
    def test_only_the_session_processes_are_targets(self) -> None:
        table = [GATEWAY, CHILD, FOREIGN]
        self.assertEqual(r07.select_target("child-kill", {"gatewayPid": 10}, table), 11)
        self.assertEqual(r07.select_target("gateway-end", {"gatewayPid": 10}, table), 10)

    def test_anything_unclear_is_refused(self) -> None:
        for session, table in (
            ({}, [GATEWAY, CHILD]),                                        # keine PID
            ({"gatewayPid": 12}, [GATEWAY, FOREIGN]),                      # wiederverwendete PID
            ({"gatewayPid": 10}, [GATEWAY, FOREIGN]),                      # nur fremdes Kind
            ({"gatewayPid": 10}, [GATEWAY, CHILD, dict(CHILD, ProcessId=13)]),  # mehrdeutig
        ):
            with self.assertRaises(SystemExit):
                r07.select_target("child-stall", session, table)


@unittest.skipUnless(os.name == "nt", "nur Windows")
class TestStall(unittest.TestCase):
    def test_process_is_frozen_and_resumed(self) -> None:
        code = "import time\nwhile True:\n    print(time.time(), flush=True)\n    time.sleep(0.05)\n"
        # -S und die Basis-exe: kein venv-Starter, dessen Kind weiterlaufen wuerde.
        child = subprocess.Popen([sys._base_executable, "-I", "-S", "-c", code], stdout=subprocess.PIPE, text=True)
        stamps: list[float] = []
        reader = threading.Thread(target=lambda: stamps.extend(float(line) for line in child.stdout), daemon=True)
        reader.start()
        try:
            time.sleep(0.5)
            r07.stall(child.pid, 1.0)
            time.sleep(0.5)
        finally:
            child.kill()
            child.wait()
            reader.join(timeout=5)
            child.stdout.close()
        gaps = [b - a for a, b in zip(stamps, stamps[1:])]
        self.assertGreater(max(gaps), 0.8, "Prozess wurde nicht angehalten")
        self.assertLess(gaps[-1], 0.5, "Prozess wurde nicht fortgesetzt")


if __name__ == "__main__":
    unittest.main()
