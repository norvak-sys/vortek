"""CA08-F: die Erkennung protokolliert Konfidenzwerte als Zahlen, ohne Text."""

from __future__ import annotations

import importlib.util
import unittest
from pathlib import Path
from types import SimpleNamespace

SIDECAR = Path(__file__).resolve().parents[2] / "voice-engine" / "sidecars" / "local_voice.py"
spec = importlib.util.spec_from_file_location("local_voice_under_test", SIDECAR)
local_voice = importlib.util.module_from_spec(spec)
spec.loader.exec_module(local_voice)


class Confidence(unittest.TestCase):
    def test_mean_and_minimum_of_the_token_log_probabilities(self):
        result = SimpleNamespace(text="geheimer Satz", ys_log_probs=[-0.1, -0.3, -0.8])
        self.assertEqual({"mean": -0.4, "min": -0.8, "tokens": 3}, local_voice.confidence(result))
        self.assertNotIn("geheim", str(local_voice.confidence(result)))

    def test_missing_values_stay_unknown(self):
        self.assertIsNone(local_voice.confidence(SimpleNamespace(text="x", ys_log_probs=[])))
        self.assertIsNone(local_voice.confidence(SimpleNamespace(text="x")))


if __name__ == "__main__":
    unittest.main()
