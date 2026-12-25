"""CA09/RD02: die 1024-MiB-Reserve und der Spitzenbedarf der Sprachausgabe.

SYNTHETISCH: GPU, Ollama und Sprachserver sind nachgebildet. Die Zahlen folgen der CA08-Live-Messung
(Grundlast 1800, LLM 3300, TTS 3370 resident, beim Sprechen bis rund 970 mehr); es wird nichts gemessen.
"""

from __future__ import annotations

if __name__ == "__main__":
    import _isolate  # noqa: F401,E402 - direkter Aufruf: Profilisolation
import sys
import unittest
from pathlib import Path
from unittest import mock

REPO_ROOT = Path(__file__).resolve().parent.parent
if str(REPO_ROOT) not in sys.path:
    sys.path.insert(0, str(REPO_ROOT))

from evolution_platform.resource_coordinator import ResourceCoordinator  # noqa: E402
from evolution_platform.vortek.gpu_residency import ResidencyPolicy  # noqa: E402
from scripts import vortek_runtime  # noqa: E402
from tests.vortek.test_gpu_residency import FakeOllama, FakeTtsPort, playback_event  # noqa: E402

TOTAL, BASELINE, LLM_MB, TTS_RESIDENT, TTS_PEAK = 10240, 1800, 3300, 3370, 970
MODEL = "ferrum-qwen:4b"


class Machine:
    def __init__(self, *, baseline=BASELINE, loaded=True, tts_mb=0, **policy):
        self.baseline, self.tts_mb, self.speaking = baseline, tts_mb, False
        self.ollama = FakeOllama(
            [{"name": MODEL, "size_mb": LLM_MB, "vram_mb": LLM_MB, "gpu_pct": 100.0}] if loaded else [])
        self.port = FakeTtsPort(self)

        def probe():
            used = int(self.baseline + sum(m["vram_mb"] for m in self.ollama.loaded) + self.tts_mb
                       + (TTS_PEAK if self.speaking else 0))
            return {"available": True, "name": "Mock", "vram_total_mb": TOTAL, "vram_used_mb": used,
                    "vram_free_mb": TOTAL - used, "compute_processes": []}

        self.rc = ResourceCoordinator(
            ollama=self.ollama, gpu_probe=probe, cpu_probe=lambda: 5.0,
            mem_probe=lambda: {"total_mb": 32768, "available_mb": 20000, "used_mb": 12768, "load_pct": 39},
            residency_policy=ResidencyPolicy(**policy), tts_residency_port=self.port,
            default_gpu_model=MODEL)
        self.res = self.rc.residency
        if loaded:
            self.res._owned_ollama.add(MODEL)   # wie nach einem zugelassenen Turn

    def speak(self):
        """Eine Antwort: TTS zulassen, laden, sprechen. Liefert den freien Speicher an der Spitze."""
        granted = self.res.ensure_tts_vram(reason="test", voice_turn_id="v1")
        self.tts_mb = TTS_RESIDENT
        self.res.note_tts_event(playback_event("started"))
        self.speaking = True
        lowest = self.rc._gpu_probe()["vram_free_mb"]
        self.res.note_tts_event(playback_event("ended"))
        self.speaking = False
        return granted, lowest


class Accepted(unittest.TestCase):
    """Ohne den Schalter: Verhalten wie abgenommen, die Verletzung wird sichtbar."""

    def test_the_measured_situation_is_reproduced_and_reported(self):
        machine = Machine()
        granted, lowest = machine.speak()
        self.assertTrue(granted["ok"])
        self.assertEqual(800, lowest)                       # unter der Reserve, wie live beobachtet
        report = machine.res.snapshot()["reserve"]
        self.assertEqual((1024, False, False), (report["reserve_mb"], report["enforced_in_admission"],
                                                report["guaranteed"]))
        self.assertEqual(800, report["observed"]["min_free_mb"])
        self.assertGreater(report["observed"]["below_reserve"], 0)

    def test_the_estimate_says_when_the_configuration_cannot_hold_the_reserve(self):
        report = Machine(tts_mb=0).res.snapshot()["reserve"]
        self.assertEqual((1800, False), (report["other_used_mb"], report["fits_by_estimate"]))
        self.assertTrue(Machine(baseline=900).res.snapshot()["reserve"]["fits_by_estimate"])


class Enforced(unittest.TestCase):
    def test_the_own_model_is_unloaded_before_the_voice_would_cross_the_reserve(self):
        machine = Machine(enforce_peak_reserve=True)
        granted, lowest = machine.speak()
        self.assertTrue(granted["ok"])
        self.assertEqual([], machine.ollama.loaded)
        self.assertGreaterEqual(lowest, 1024)

    def test_a_resident_voice_is_not_waved_through_without_room_to_speak(self):
        machine = Machine(enforce_peak_reserve=True, loaded=False)
        machine.speak()
        machine.ollama.loaded = [{"name": MODEL, "size_mb": LLM_MB, "vram_mb": LLM_MB, "gpu_pct": 100.0}]
        machine.res._owned_ollama.add(MODEL)                  # wie nach einem zugelassenen Turn
        granted, lowest = machine.speak()
        self.assertTrue(granted["ok"])
        self.assertEqual([], machine.ollama.loaded)
        self.assertGreaterEqual(lowest, 1024)

    def test_the_model_is_not_loaded_beside_a_voice_that_still_has_to_grow(self):
        for enforce, kept in ((False, TTS_RESIDENT), (True, 0)):
            with self.subTest(enforce=enforce):
                machine = Machine(baseline=1600, loaded=False, enforce_peak_reserve=enforce)
                machine.speak()
                decision = machine.res.begin_inference("t1", MODEL)
                self.assertTrue(decision["granted"], decision)
                self.assertEqual(kept, machine.tts_mb)     # streng: erst die Stimme entladen

    def test_a_small_desktop_baseline_keeps_both_loaded(self):
        machine = Machine(baseline=100, enforce_peak_reserve=True)
        granted, lowest = machine.speak()
        self.assertTrue(granted["ok"])
        self.assertEqual(1, len(machine.ollama.loaded))
        self.assertGreaterEqual(lowest, 1024)

    def test_it_is_opt_in_and_validated(self):
        self.assertFalse(ResidencyPolicy.from_env({}).enforce_peak_reserve)
        self.assertTrue(ResidencyPolicy.from_env({"VORTEK_VRAM_ENFORCE_PEAK_RESERVE": "1"}).enforce_peak_reserve)
        with self.assertRaises(ValueError):
            ResidencyPolicy.from_env({"VORTEK_VRAM_TTS_HEADROOM_MB": "-1"})


class StartupNote(unittest.TestCase):
    def test_the_launcher_says_when_the_reserve_cannot_be_held(self):
        with mock.patch.dict("os.environ", {}, clear=True):
            self.assertEqual(0, vortek_runtime._reserve_shortfall(MODEL, TOTAL - 900))
            self.assertEqual(684, vortek_runtime._reserve_shortfall(MODEL, TOTAL - BASELINE))
            self.assertEqual(0, vortek_runtime._reserve_shortfall("unbekannt:1b", 100))


if __name__ == "__main__":
    unittest.main()
