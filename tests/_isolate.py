"""Direct execution (`python <file>.py`) bypasses the `tests` package; import it here so the profile is isolated.
A child of a test run keeps the isolated profile it inherited."""
import os
import sys
from pathlib import Path

_root = os.environ.get("FERRUM_TEST_PROFILE_ROOT")
if not (_root and os.environ.get("LOCALAPPDATA", "").startswith(_root)):
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
    import tests  # noqa: F401
