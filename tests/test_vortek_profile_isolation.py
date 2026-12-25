"""Test runs must not be able to write into the productive user profile."""
if __name__ == "__main__":
    import _isolate  # noqa: F401,E402 - direkter Aufruf: Profilisolation
import ctypes
import os
import sys
import unittest
from ctypes import wintypes
from pathlib import Path


def _known_folder(csidl: int) -> Path:
    """The real folder as Windows knows it; unaffected by environment variables."""
    buffer = ctypes.create_unicode_buffer(wintypes.MAX_PATH)
    ctypes.windll.shell32.SHGetFolderPathW(None, csidl, None, 0, buffer)
    return Path(buffer.value)


@unittest.skipUnless(sys.platform == "win32", "Windows profile layout")
class TestProfileIsolation(unittest.TestCase):
    def test_every_productive_profile_path_is_redirected(self):
        local, home = _known_folder(0x1C), _known_folder(0x28)
        self.assertTrue(local.is_dir() and home.is_dir())
        productive = [local / "NORVAK", home / ".ferrum"]

        from evolution_platform.vortek import integrity, lifecycle_store
        resolved = [
            lifecycle_store.default_state_dir(),
            integrity.default_trust_dir(),
            Path(os.environ.get("FERRUM_RUNTIME_DIR") or (Path.home() / ".ferrum")),
            Path.home() / ".ferrum",
        ]
        for path in resolved:
            for real in productive:
                self.assertFalse(str(path.resolve()).lower().startswith(str(real).lower()), f"{path} -> {real}")


if __name__ == "__main__":
    unittest.main()
