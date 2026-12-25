"""Every test run gets its own user profile.

Importing any `tests.*` module redirects the profile variables to a temporary
directory before product code resolves a path; child processes inherit them.
A direct file run gets the same isolation through `_isolate.py`.
"""
import atexit
import os
import shutil
import tempfile

TEST_PROFILE_ROOT = tempfile.mkdtemp(prefix="vortek-test-profile-")
os.environ["LOCALAPPDATA"] = os.path.join(TEST_PROFILE_ROOT, "local")
os.environ["APPDATA"] = os.path.join(TEST_PROFILE_ROOT, "roaming")
os.environ["FERRUM_RUNTIME_DIR"] = os.path.join(TEST_PROFILE_ROOT, "ferrum")
os.environ["FERRUM_TEST_PROFILE_ROOT"] = TEST_PROFILE_ROOT
os.environ["HOME"] = os.environ["USERPROFILE"] = os.path.join(TEST_PROFILE_ROOT, "home")
for _name in ("LOCALAPPDATA", "APPDATA", "FERRUM_RUNTIME_DIR", "HOME"):
    os.makedirs(os.environ[_name], exist_ok=True)
os.environ.pop("NORVAK_LIFECYCLE_DIR", None)  # an explicit real directory must not leak in
atexit.register(shutil.rmtree, TEST_PROFILE_ROOT, ignore_errors=True)
