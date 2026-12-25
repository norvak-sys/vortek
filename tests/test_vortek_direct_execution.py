"""Auch ein direkter Dateiaufruf (`python tests/x.py`) darf das echte Benutzerprofil nie verwenden."""
import os
import subprocess
import sys
import unittest
from pathlib import Path

TESTS = Path(__file__).resolve().parent
MARKER = "import _isolate  # noqa: F401,E402 - direkter Aufruf: Profilisolation"


def runnable():
    return [p for p in sorted(TESTS.rglob("*.py")) if 'if __name__ == "__main__":' in p.read_text(encoding="utf-8-sig")]


class TestDirectExecution(unittest.TestCase):
    def test_every_runnable_test_file_isolates_the_profile_first(self):
        files = runnable()
        self.assertTrue(files)
        missing = []
        for path in files:
            text = path.read_text(encoding="utf-8-sig")
            marker = text.find(MARKER)
            imports = [i for i in (text.find("\nfrom evolution_platform"), text.find("\nimport evolution_platform")) if i >= 0]
            if marker < 0 or (imports and marker > min(imports)):
                missing.append(str(path.relative_to(TESTS)))
        self.assertEqual(missing, [])

    def test_isolate_module_redirects_the_profile_without_the_package(self):
        env = dict(os.environ, PYTHONDONTWRITEBYTECODE="1")
        env.pop("FERRUM_TEST_PROFILE_ROOT", None)
        for folder in (TESTS, TESTS / "vortek"):
            with self.subTest(folder.name):
                code = ("import os, sys; sys.path.insert(0, sys.argv[1]); before = os.environ.get('LOCALAPPDATA'); "
                        "import _isolate; print(os.environ.get('LOCALAPPDATA') != before and "
                        "'FERRUM_TEST_PROFILE_ROOT' in os.environ)")
                out = subprocess.run([sys.executable, "-c", code, str(folder)], env=env, capture_output=True,
                                     text=True, timeout=60)
                self.assertEqual(out.stdout.strip(), "True", out.stderr[-600:])

    def test_child_of_a_test_run_keeps_the_inherited_profile(self):
        import tests  # noqa: F401 - isolates this process

        code = ("import os, sys; sys.path.insert(0, sys.argv[1]); before = os.environ['LOCALAPPDATA']; "
                "import _isolate; print(os.environ['LOCALAPPDATA'] == before)")
        out = subprocess.run([sys.executable, "-c", code, str(TESTS)], capture_output=True, text=True, timeout=60,
                             env=dict(os.environ, PYTHONDONTWRITEBYTECODE="1"))
        self.assertEqual(out.stdout.strip(), "True", out.stderr[-600:])

if __name__ == "__main__":
    import _isolate  # noqa: F401,E402 - direkter Aufruf: Profilisolation
    unittest.main()
