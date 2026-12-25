"""VORTEK GPU-Residency: offline unit/integration tests (no real GPU/TTS/Ollama/cloud).

Covers the measured RTX 3080 scenario (10,240 MiB total, baseline 1,671 MiB,
qwen3:8b 5,527 MiB, Qwen3-TTS 1.7B 3,600 MiB), demand-driven Ollama unload only
after confirmed inference end, managed/owned-only unload, TTS-active blocking,
explicit opt-in smaller LLM / CPU offload, HYBRID VRAM criterion without cloud,
runtime hooks (cancel/worker end), and HTTP diagnostics.
"""

from __future__ import annotations

if __name__ == "__main__":
    import _isolate  # noqa: F401,E402 - direkter Aufruf: Profilisolation
import http.client
import json
import os
import sys
import threading
import time
import os
import unittest
from unittest import mock
from evolution_platform.server import create_platform_server
from pathlib import Path
from unittest import mock

REPO_ROOT = Path(__file__).resolve().parent.parent.parent
if str(REPO_ROOT) not in sys.path:
    sys.path.insert(0, str(REPO_ROOT))

from evolution_platform.resource_coordinator import OllamaClient, ResourceCoordinator
from evolution_platform.runtime_manager import UnifiedRuntimeManager
from evolution_platform.server import create_platform_server
from evolution_platform.vortek.brain_provider import OllamaLocalBrain
from evolution_platform.vortek.gpu_residency import (
    DEFAULT_MODEL_VRAM_MB,
    HttpVoiceTtsPort,
    ResidencyPolicy,
    TtsResidencyPort,
)
from tests.test_ca05_hf01_review_corrections import StubBrain, build_env
from tests.test_ca06_voice_cognitive_convergence import JOKE_Q


TOTAL_VRAM = 10240
BASELINE_USED = 1671
Q3_VRAM = 5527
TTS_17_VRAM = 4000  # RD03 cuda_perf admission budget (profile-aware)


class FakeOllama:
    """Deterministic Ollama mock; supports loaded VRAM and unload calls."""

    def __init__(self, initial_loaded=None):
        self.installed = [
            {"name": "qwen3:8b", "size_mb": 5200.0},
            {"name": "gemma2:9b", "size_mb": 5400.0},
            {"name": "ferrum-qwen:4b", "size_mb": 3000.0},
        ]
        self.loaded = [dict(m) for m in (initial_loaded or [])]
        self.unload_calls: list[str] = []
        self.unload_all_calls = 0
        self.warm_calls: list[str] = []
        self.fail_unload = False

    def list_installed(self):
        return True, list(self.installed), None

    def list_loaded(self):
        return True, [dict(m) for m in self.loaded], None

    def unload_model(self, model):
        self.unload_calls.append(model)
        if self.fail_unload:
            return False
        self.loaded = [m for m in self.loaded if m["name"] != model]
        return True

    def unload_all(self):
        self.unload_all_calls += 1
        names = [m["name"] for m in self.loaded]
        self.loaded = []
        return names

    def warm_model(self, model, keep_alive="2m"):
        self.warm_calls.append(model)
        vram = self._vram_for(model)
        self.loaded = [{"name": model, "size_mb": vram, "vram_mb": vram, "gpu_pct": 100.0}]
        return True, 42.5, None

    @staticmethod
    def _vram_for(model):
        if "8b" in model:
            return float(Q3_VRAM)
        if "4b" in model:
            return 3500.0
        if "9b" in model:
            return 6800.0
        return 1000.0


class FakeTtsPort:
    def __init__(self, fixture):
        self.fixture = fixture
        self.unload_calls: list[str] = []
        self.supported = True
        self.fail = False
        self.playback = {"available": False}
        self.playback_calls = 0

    def status(self):
        return {"available": True, "unload_supported": self.supported}

    def playback_status(self):
        self.playback_calls += 1
        return dict(self.playback)

    def unload(self, reason):
        self.unload_calls.append(reason)
        if self.fail:
            return {"ok": False, "supported": True, "error": "tts_unload_failed"}
        self.fixture.tts_mb = 0
        return {"ok": True, "supported": True, "reason": reason, "unloaded": True}


class Fixture:
    def __init__(self, initial_loaded=None, *, tts_mb=0, policy=None, port=True, real_tts_port=None):
        self.ollama = FakeOllama(initial_loaded)
        self.tts_mb = tts_mb
        self.port = FakeTtsPort(self) if port else (real_tts_port or TtsResidencyPort())
        self.gpu_calls = 0

        def gpu_probe():
            self.gpu_calls += 1
            ai_vram = int(sum(float(m.get("vram_mb", 0)) for m in self.ollama.loaded))
            used = BASELINE_USED + ai_vram + int(self.tts_mb)
            return {
                "available": True,
                "name": "NVIDIA GeForce RTX 3080 (Mock)",
                "vram_total_mb": TOTAL_VRAM,
                "vram_used_mb": used,
                "vram_free_mb": TOTAL_VRAM - used,
                "temp_c": 45,
                "utilization_pct": 10,
                "compute_processes": [],
            }

        self.rc = ResourceCoordinator(
            ollama=self.ollama,
            gpu_probe=gpu_probe,
            mem_probe=lambda: {"total_mb": 32768, "available_mb": 20000, "used_mb": 12768, "load_pct": 39},
            cpu_probe=lambda: 9.0,
            residency_policy=policy or ResidencyPolicy(),
            tts_residency_port=self.port,
        )
        self.res = self.rc.residency


def loaded_qwen():
    return [{"name": "qwen3:8b", "size_mb": Q3_VRAM, "vram_mb": Q3_VRAM, "gpu_pct": 100.0}]


def playback_event(phase, turn_id="v1"):
    return {
        "proto": "ferrum.voice.v1",
        "type": "voice.playback",
        "data": {"turnId": turn_id, "phase": phase},
    }


def barge_event(phase="detected", turn_id="v1"):
    return {
        "proto": "ferrum.voice.v1",
        "type": "voice.barge_in",
        "data": {"turnId": turn_id, "phase": phase},
    }


def error_event(turn_id=None):
    data = {"reason": "test_error"}
    if turn_id is not None:
        data["turnId"] = turn_id
    return {
        "proto": "ferrum.voice.v1",
        "type": "voice.error",
        "data": data,
    }


class TestVramBudgetAndDemandUnload(unittest.TestCase):
    def test_measured_budget_reserve_and_dynamic_values(self):
        f = Fixture(loaded_qwen())
        b = f.res.vram_budget()
        self.assertEqual(b["total_mb"], 10240)
        self.assertEqual(b["used_mb"], 7198)
        self.assertEqual(b["free_mb"], 3042)
        self.assertEqual(b["safety_reserve_mb"], 1024)
        self.assertEqual(b["usable_free_mb"], 2018)
        # Preloaded but not yet admitted by VORTEK => not owned yet.
        self.assertEqual(b["owned_ollama_vram_mb"], 0)
        self.assertEqual(b["non_ollama_used_mb"], BASELINE_USED + Q3_VRAM)
        self.assertEqual(b["tts_resident_mb"], 0)
        self.assertTrue(f.res.begin_inference("own1")["granted"])
        b_owned = f.res.vram_budget()
        self.assertEqual(b_owned["owned_ollama_vram_mb"], Q3_VRAM)
        self.assertEqual(b_owned["non_ollama_used_mb"], BASELINE_USED)
        self.assertEqual(b_owned["dynamic_capacity_mb"], TOTAL_VRAM - BASELINE_USED - 1024)
        f.res.end_inference("own1")

        f2 = Fixture()
        b2 = f2.res.vram_budget()
        self.assertEqual(b2["free_mb"], TOTAL_VRAM - BASELINE_USED)
        self.assertEqual(b2["usable_free_mb"], TOTAL_VRAM - BASELINE_USED - 1024)
        self.assertGreaterEqual(b2["usable_free_mb"], TTS_17_VRAM)

        # Configurable reserve changes the usable budget.
        p = ResidencyPolicy(safety_reserve_mb=512)
        f3 = Fixture(policy=p)
        self.assertEqual(f3.res.vram_budget()["safety_reserve_mb"], 512)
        self.assertEqual(f3.res.vram_budget()["usable_free_mb"], TOTAL_VRAM - BASELINE_USED - 512)

    def test_confirmed_inference_end_unloads_ollama_and_reserves_tts(self):
        f = Fixture(loaded_qwen())
        start = f.res.begin_inference("t1", voice_output=True)
        self.assertTrue(start["granted"], start)
        self.assertTrue(start["already_resident"])
        self.assertEqual(start["model"], "qwen3:8b")
        self.assertEqual(start["required_mb"], Q3_VRAM)
        self.assertEqual(f.ollama.unload_calls, [])

        end = f.res.end_inference("t1", expect_tts=True)
        self.assertTrue(end["ok"], end)
        self.assertTrue(end["lease_released"])
        self.assertEqual(f.ollama.unload_calls, ["qwen3:8b"])
        self.assertEqual(f.ollama.loaded, [])
        self.assertEqual(end["tts"]["ok"], True)
        snap = f.res.snapshot()
        self.assertEqual(snap["tts"]["state"], "reserved")
        self.assertEqual(snap["tts"]["model"], "qwen3-tts-1.7b")
        self.assertEqual(snap["tts"]["required_mb"], TTS_17_VRAM)
        decisions = [d["decision"] for d in snap["decisions"]]
        self.assertIn("ollama_unload_for_tts", decisions)
        self.assertIn("tts_reservation_granted", decisions)
        self.assertIn("tts_admitted_after_ollama_unload", decisions)
        # Real measured free after unload: 10,240 - 1,671 = 8,569 -> usable 7,545.
        budget = snap["budget"]
        self.assertEqual(budget["free_mb"], TOTAL_VRAM - BASELINE_USED)
        self.assertEqual(budget["usable_free_mb"], TOTAL_VRAM - BASELINE_USED - 1024)

        # TTS playback events release the reservation lease, keep model resident.
        f.res.note_tts_event(playback_event("started"))
        self.assertEqual(f.res.snapshot()["tts"]["state"], "active")
        # The reservation lease stays active during playback (peak VRAM) and is
        # released when playback ends.
        self.assertTrue(f.res.snapshot()["tts"]["lease_present"])
        f.res.note_tts_event(playback_event("ended"))
        tts = f.res.snapshot()["tts"]
        self.assertEqual(tts["state"], "idle_resident")
        self.assertFalse(tts["lease_present"])
        self.assertTrue(tts["resident"])
        self.assertEqual(f.rc.active_leases(), [])

    def test_no_tts_keeps_model_loaded_and_second_turn_reuses_it(self):
        f = Fixture(loaded_qwen())
        a = f.res.begin_inference("a", voice_output=False)
        self.assertTrue(a["granted"])
        end = f.res.end_inference("a", expect_tts=False)
        self.assertTrue(end["ok"])
        self.assertIsNone(end["tts"])
        self.assertEqual(f.ollama.unload_calls, [])
        self.assertEqual(len(f.ollama.loaded), 1)

        b = f.res.begin_inference("b", voice_output=False)
        self.assertTrue(b["granted"])
        self.assertTrue(b["already_resident"])
        self.assertEqual(f.ollama.warm_calls, [])
        self.assertEqual(len(f.res.snapshot()["llm"]["loaded_ollama_models"]), 1)

    def test_tts_without_llm_loaded_does_not_unload_anything(self):
        f = Fixture()
        res = f.res.ensure_tts_vram()
        self.assertTrue(res["ok"], res)
        self.assertEqual(f.ollama.unload_calls, [])
        self.assertEqual(f.res.snapshot()["tts"]["state"], "reserved")

    def test_foreign_and_unowned_models_are_never_unloaded(self):
        f = Fixture(
            [
                {"name": "qwen3:8b", "size_mb": Q3_VRAM, "vram_mb": Q3_VRAM, "gpu_pct": 100.0},
                {"name": "foreign-custom:7b", "size_mb": 1000.0, "vram_mb": 1000.0, "gpu_pct": 100.0},
            ]
        )
        start = f.res.begin_inference("t1", voice_output=True)
        self.assertTrue(start["granted"], start)
        end = f.res.end_inference("t1", expect_tts=True)
        self.assertTrue(end["ok"], end)
        self.assertEqual(f.ollama.unload_calls, ["qwen3:8b"])
        names = [m["name"] for m in f.ollama.loaded]
        self.assertEqual(names, ["foreign-custom:7b"])
        self.assertEqual(f.res.snapshot()["tts"]["state"], "reserved")

    def test_loaded_managed_model_not_owned_is_not_unloaded(self):
        f = Fixture(
            [
                {"name": "qwen3:8b", "size_mb": Q3_VRAM, "vram_mb": Q3_VRAM, "gpu_pct": 100.0},
                {"name": "gemma2:9b", "size_mb": 800.0, "vram_mb": 800.0, "gpu_pct": 100.0},
            ]
        )
        # qwen3:8b is preloaded but only becomes owned after begin_inference.
        self.assertTrue(f.res.begin_inference("t1", voice_output=True)["granted"])
        end = f.res.end_inference("t1", expect_tts=True)
        self.assertTrue(end["ok"], end)
        self.assertEqual(f.ollama.unload_calls, ["qwen3:8b"])
        self.assertIn("gemma2:9b", [m["name"] for m in f.ollama.loaded])

    def test_insufficient_vram_denies_tts_without_silent_fallback(self):
        # 3,900 MiB foreign on top of baseline leaves 4,669 raw / 3,645 usable < 3,600? fits.
        # Use 4,000 MiB foreign: free 4,569, usable 3,545 < 3,600 -> must deny honestly.
        f = Fixture(
            [
                {"name": "foreign:1", "size_mb": 4000.0, "vram_mb": 4000.0, "gpu_pct": 100.0},
            ]
        )
        res = f.res.ensure_tts_vram()
        self.assertFalse(res["ok"])
        self.assertEqual(res["error"], "tts_vram_insufficient_no_silent_voice_fallback")
        self.assertEqual(f.ollama.unload_calls, [])
        self.assertEqual(f.res.snapshot()["tts"]["state"], "unloaded")
        self.assertFalse(f.res.snapshot()["invariants"]["silent_voice_quality_fallback"])

    def test_unload_failure_is_reported_not_hidden(self):
        f = Fixture(loaded_qwen())
        f.ollama.fail_unload = True
        self.assertTrue(f.res.begin_inference("t1", voice_output=True)["granted"])
        end = f.res.end_inference("t1", expect_tts=True)
        self.assertFalse(end["ok"])
        self.assertEqual(end["error"], "tts_vram_insufficient_no_silent_voice_fallback")
        self.assertEqual(f.res.snapshot()["tts"]["state"], "unloaded")
        self.assertEqual(f.res.snapshot()["tts"]["resident"], False)


class TestTtsCoordinationAndBargeIn(unittest.TestCase):
    def test_tts_active_blocks_llm_start_even_with_free_vram(self):
        f = Fixture()
        self.assertTrue(f.res.ensure_tts_vram()["ok"])
        denied = f.res.begin_inference("t1", voice_output=False)
        self.assertFalse(denied["granted"])
        self.assertEqual(denied["error"], "tts_playback_active")
        f.res.note_tts_event(playback_event("started"))
        denied2 = f.res.begin_inference("t2", voice_output=False)
        self.assertFalse(denied2["granted"])
        self.assertEqual(denied2["error"], "tts_playback_active")
        # Barge-in only observed while active; no foreign interruption.
        f.res.note_tts_event(barge_event("detected"))
        self.assertEqual(f.res.snapshot()["tts"]["state"], "active")
        f.res.note_tts_event(playback_event("cancelled"))
        self.assertEqual(f.res.snapshot()["tts"]["state"], "idle_resident")
        self.assertEqual(f.res.snapshot()["llm"]["active_count"], 0)

    def test_missing_playback_end_recovers_from_idle_voice_status_without_unload(self):
        clock = {"t": 100.0}
        policy = ResidencyPolicy(tts_status_recovery_sec=5)
        f = Fixture(policy=policy)
        f.res._clock = lambda: clock["t"]
        self.assertTrue(f.res.ensure_tts_vram(voice_turn_id="t-voice")["ok"])
        f.tts_mb = TTS_17_VRAM
        f.res.note_tts_event(playback_event("started", turn_id="t-voice"))
        self.assertEqual(f.res.snapshot()["tts"]["state"], "active")
        f.port.playback = {"available": True, "active": False, "state": "idle", "turn_id": None, "tts_busy": False, "playback_active": False}
        # Before grace: no premature release, honest lifecycle reason.
        clock["t"] += 2.0
        denied = f.res.begin_inference("t1", model="qwen3:8b")
        self.assertFalse(denied["granted"])
        self.assertEqual(denied["error"], "tts_playback_active")
        self.assertEqual(f.res.snapshot()["tts"]["state"], "active")
        # After grace with voice engine idle: release lease only, no unload yet.
        clock["t"] += 4.0
        recovered = f.res._recover_stale_tts_locked("test_recovery")
        self.assertTrue(recovered)
        snap = f.res.snapshot()["tts"]
        self.assertEqual(snap["state"], "idle_resident")
        self.assertFalse(snap["lease_present"])
        self.assertEqual(f.rc.active_leases(), [])
        self.assertEqual(f.port.unload_calls, [])
        self.assertEqual(f.ollama.unload_calls, [])
        self.assertEqual(f.res.snapshot()["counters"]["tts_events"], 1)

    def test_recovery_keeps_blocking_during_synthesis_or_voice_status_unavailable(self):
        clock = {"t": 100.0}
        policy = ResidencyPolicy(tts_status_recovery_sec=5)
        f = Fixture(policy=policy)
        f.res._clock = lambda: clock["t"]
        self.assertTrue(f.res.ensure_tts_vram(voice_turn_id="t-synth")["ok"])
        clock["t"] += 60.0
        # Voice status unavailable: fail closed, reservation remains for TTL/events.
        denied = f.res.begin_inference("t1", model="qwen3:8b")
        self.assertEqual(denied["error"], "tts_playback_active")
        self.assertEqual(f.res.snapshot()["tts"]["state"], "reserved")
        # Voice server reports active synthesis/turn: never release or unload.
        f.port.playback = {"available": True, "active": True, "state": "thinking", "turn_id": "t-synth", "tts_busy": True, "playback_active": False}
        denied2 = f.res.begin_inference("t2", model="qwen3:8b")
        self.assertEqual(denied2["error"], "tts_playback_active")
        self.assertEqual(f.res.snapshot()["tts"]["state"], "reserved")
        self.assertEqual(f.port.unload_calls, [])
        self.assertEqual(f.ollama.unload_calls, [])
        # Active inference also forbids recovery/release.
        f.res._active["llm-active"] = {"model": "qwen3:8b", "required_mb": Q3_VRAM, "lease_id": None}
        self.assertFalse(f.res._recover_stale_tts_locked("test"))
        self.assertEqual(f.res.snapshot()["tts"]["state"], "reserved")

    def test_recovery_release_failure_keeps_lease_and_state(self):
        clock = {"t": 100.0}
        policy = ResidencyPolicy(tts_status_recovery_sec=5)
        f = Fixture(policy=policy)
        f.res._clock = lambda: clock["t"]
        self.assertTrue(f.res.ensure_tts_vram(voice_turn_id="t-rel")["ok"])
        f.tts_mb = TTS_17_VRAM
        f.res.note_tts_event(playback_event("started", turn_id="t-rel"))
        f.port.playback = {"available": True, "active": False, "state": "idle", "turn_id": None, "tts_busy": False, "playback_active": False}
        clock["t"] += 10.0
        f.rc.release_lease = lambda *a, **k: {"ok": False, "error": "release_backend_unavailable"}
        self.assertFalse(f.res._recover_stale_tts_locked("test_release_fail"))
        snap = f.res.snapshot()["tts"]
        self.assertEqual(snap["state"], "active")
        self.assertTrue(snap["lease_present"])
        self.assertEqual(len(f.rc.active_leases()), 1)
        decisions = [d["decision"] for d in f.res.snapshot()["decisions"]]
        self.assertIn("tts_lifecycle_recovery_release_failed", decisions)
        self.assertNotIn("tts_lifecycle_recovered_idle", decisions)

    def test_recovery_lease_not_found_frees_reserved_state(self):
        clock = {"t": 100.0}
        policy = ResidencyPolicy(tts_status_recovery_sec=5)
        f = Fixture(policy=policy, tts_mb=0)
        f.res._clock = lambda: clock["t"]
        self.assertTrue(f.res.ensure_tts_vram(voice_turn_id="t-gone")["ok"])
        clock["t"] += 10.0
        f.port.playback = {"available": True, "active": False, "state": "idle", "turn_id": None, "tts_busy": False, "playback_active": False}
        # Simulate RC TTL cleanup / archive: release_lease returns lease_not_found.
        with f.rc._lock:
            f.rc._leases.clear()
        self.assertTrue(f.res._recover_stale_tts_locked("test_lease_gone"))
        snap = f.res.snapshot()["tts"]
        self.assertEqual(snap["state"], "unloaded")
        self.assertFalse(snap["resident"])
        self.assertFalse(snap["lease_present"])
        self.assertEqual(f.rc.active_leases(), [])
        decisions = [d["decision"] for d in f.res.snapshot()["decisions"]]
        self.assertIn("tts_lifecycle_recovery_lease_already_gone", decisions)
        self.assertIn("tts_lifecycle_recovered_idle", decisions)

    def test_active_recovery_after_ttl_with_lease_gone_is_not_permanently_blocked(self):
        clock = {"t": 100.0}
        policy = ResidencyPolicy(tts_status_recovery_sec=5)
        f = Fixture(policy=policy)
        f.res._clock = lambda: clock["t"]
        self.assertTrue(f.res.ensure_tts_vram(voice_turn_id="t-long")["ok"])
        f.tts_mb = TTS_17_VRAM
        f.res.note_tts_event(playback_event("started", turn_id="t-long"))
        # Playback lasts longer than the 180 s reservation TTL and voice is still speaking.
        clock["t"] += 200.0
        f.port.playback = {"available": True, "active": True, "state": "speaking", "turn_id": "t-long", "tts_busy": False, "playback_active": True}
        denied = f.res.begin_inference("t-1", model="qwen3:8b")
        self.assertFalse(denied["granted"])
        self.assertEqual(denied["error"], "tts_playback_active")
        self.assertEqual(f.res.snapshot()["tts"]["state"], "active")
        self.assertEqual(f.port.unload_calls, [])
        # RC lease expired/archived while playback was long; voice is now idle.
        with f.rc._lock:
            f.rc._leases.clear()
        f.port.playback = {"available": True, "active": False, "state": "idle", "turn_id": None, "tts_busy": False, "playback_active": False}
        admitted = f.res.begin_inference("t-2", model="qwen3:8b")
        self.assertTrue(admitted["granted"], admitted)
        snap = f.res.snapshot()
        decisions = [d["decision"] for d in snap["decisions"]]
        self.assertIn("tts_lifecycle_recovery_lease_already_gone", decisions)
        self.assertIn("tts_lifecycle_recovered_idle", decisions)
        self.assertFalse(snap["tts"]["lease_present"])
        self.assertEqual(f.port.unload_calls, ["llm_needs_vram"])
        self.assertEqual(f.ollama.unload_calls, [])

    def test_event_release_ignores_lease_not_found_for_barge_and_turn(self):
        f = Fixture()
        self.assertTrue(f.res.ensure_tts_vram(voice_turn_id="t-barge")["ok"])
        f.res.note_tts_event(playback_event("started", turn_id="t-barge"))
        with f.rc._lock:
            f.rc._leases.clear()
        f.res.note_tts_event(barge_event("preempted", turn_id="t-barge"))
        snap = f.res.snapshot()["tts"]
        self.assertEqual(snap["state"], "idle_resident")
        self.assertFalse(snap["lease_present"])
        self.assertEqual(f.port.unload_calls, [])
        decisions = [d["decision"] for d in f.res.snapshot()["decisions"]]
        self.assertIn("tts_barge_in_preempted_lease_already_gone", decisions)
        self.assertIn("tts_barge_in_preempted", decisions)
        g = Fixture()
        self.assertTrue(g.res.ensure_tts_vram(voice_turn_id="t-turn")["ok"])
        g.res.note_tts_event(playback_event("started", turn_id="t-turn"))
        with g.rc._lock:
            g.rc._leases.clear()
        g.res.note_tts_event(
            {
                "proto": "ferrum.voice.v1",
                "type": "voice.turn",
                "data": {"phase": "cancelled", "turnId": "t-turn"},
            }
        )
        snap_g = g.res.snapshot()["tts"]
        self.assertEqual(snap_g["state"], "idle_resident")
        self.assertFalse(snap_g["lease_present"])
        decisions_g = [d["decision"] for d in g.res.snapshot()["decisions"]]
        self.assertIn("tts_turn_cancelled_lease_already_gone", decisions_g)
        self.assertIn("tts_turn_cancelled", decisions_g)
        # Reserved path uses cancel_tts_reservation; lease_not_found also frees it cleanly.
        r = Fixture()
        self.assertTrue(r.res.ensure_tts_vram(voice_turn_id="t-res")["ok"])
        with r.rc._lock:
            r.rc._leases.clear()
        r.res.note_tts_event(barge_event("preempted", turn_id="t-res"))
        snap_r = r.res.snapshot()["tts"]
        self.assertEqual(snap_r["state"], "unloaded")
        self.assertFalse(snap_r["lease_present"])
        self.assertEqual(r.port.unload_calls, [])

    def test_recovery_probe_stale_when_state_changes_before_evaluation(self):
        clock = {"t": 100.0}
        policy = ResidencyPolicy(tts_status_recovery_sec=5)
        f = Fixture(policy=policy)
        f.res._clock = lambda: clock["t"]
        self.assertTrue(f.res.ensure_tts_vram(voice_turn_id="t-stale")["ok"])
        clock["t"] += 10.0
        f.port.playback = {"available": True, "active": False, "state": "idle", "turn_id": None, "tts_busy": False, "playback_active": False}
        probe = f.res._probe_tts_status_for_recovery()
        self.assertIsNotNone(probe)
        f.res.note_tts_event(playback_event("started", turn_id="t-stale"))
        clock["t"] += 10.0
        self.assertFalse(f.res._recover_stale_tts_locked("test_stale", probe_result=probe))
        snap = f.res.snapshot()["tts"]
        self.assertEqual(snap["state"], "active")
        self.assertTrue(snap["lease_present"])
        decisions = [d["decision"] for d in f.res.snapshot()["decisions"]]
        self.assertIn("tts_lifecycle_recovery_probe_stale", decisions)
        self.assertNotIn("tts_lifecycle_recovered_idle", decisions)

    def test_recovery_probe_stale_when_reservation_reused_for_new_turn(self):
        clock = {"t": 100.0}
        policy = ResidencyPolicy(tts_status_recovery_sec=5)
        f = Fixture(policy=policy)
        f.res._clock = lambda: clock["t"]
        self.assertTrue(f.res.ensure_tts_vram(voice_turn_id="turn-A")["ok"])
        clock["t"] += 10.0
        f.port.playback = {"available": True, "active": False, "state": "idle", "turn_id": None, "tts_busy": False, "playback_active": False}
        probe_a = f.res._probe_tts_status_for_recovery()
        self.assertIsNotNone(probe_a)
        # While probe A is in flight the voice reports active, so B reuses the
        # reservation instead of recovering it and updates voice_turn_id.
        f.port.playback = {"available": True, "active": True, "state": "speaking", "turn_id": "turn-A", "tts_busy": False, "playback_active": True}
        reused = f.res.ensure_tts_vram(voice_turn_id="turn-B")
        self.assertTrue(reused["ok"], reused)
        self.assertTrue(reused.get("already_reserved"))
        self.assertEqual(f.res.snapshot()["tts"]["voice_turn_id"], "turn-B")
        # Old idle probe for turn A must not release the reused reservation of B.
        self.assertFalse(f.res._recover_stale_tts_locked("test_race", probe_result=probe_a))
        snap = f.res.snapshot()["tts"]
        self.assertEqual(snap["state"], "reserved")
        self.assertEqual(snap["voice_turn_id"], "turn-B")
        self.assertTrue(snap["lease_present"])
        self.assertEqual(len(f.rc.active_leases()), 1)
        decisions = [d["decision"] for d in f.res.snapshot()["decisions"]]
        self.assertIn("tts_lifecycle_recovery_probe_stale", decisions)
        self.assertNotIn("tts_lifecycle_recovered_idle", decisions)

    def test_event_release_failure_keeps_active_state_and_lease(self):
        f = Fixture()
        self.assertTrue(f.res.ensure_tts_vram(voice_turn_id="t-barge")["ok"])
        f.res.note_tts_event(playback_event("started", turn_id="t-barge"))
        f.rc.release_lease = lambda *a, **k: {"ok": False, "error": "release_backend_unavailable"}
        f.res.note_tts_event(barge_event("preempted", turn_id="t-barge"))
        snap = f.res.snapshot()["tts"]
        self.assertEqual(snap["state"], "active")
        self.assertEqual(snap["voice_turn_id"], "t-barge")
        self.assertTrue(snap["lease_present"])
        self.assertEqual(len(f.rc.active_leases()), 1)
        decisions = [d["decision"] for d in f.res.snapshot()["decisions"]]
        self.assertIn("tts_barge_in_preempted_release_failed", decisions)
        self.assertNotIn("tts_barge_in_preempted", decisions)
        # Same guard for the voice.turn path.
        g = Fixture()
        self.assertTrue(g.res.ensure_tts_vram(voice_turn_id="t-turn")["ok"])
        g.res.note_tts_event(playback_event("started", turn_id="t-turn"))
        g.rc.release_lease = lambda *a, **k: {"ok": False, "error": "release_backend_unavailable"}
        g.res.note_tts_event(
            {
                "proto": "ferrum.voice.v1",
                "type": "voice.turn",
                "data": {"phase": "preempted", "turnId": "t-turn"},
            }
        )
        snap_g = g.res.snapshot()["tts"]
        self.assertEqual(snap_g["state"], "active")
        self.assertEqual(snap_g["voice_turn_id"], "t-turn")
        self.assertTrue(snap_g["lease_present"])
        self.assertEqual(len(g.rc.active_leases()), 1)
        decisions_g = [d["decision"] for d in g.res.snapshot()["decisions"]]
        self.assertIn("tts_turn_cancelled_release_failed", decisions_g)
        self.assertNotIn("tts_turn_cancelled", decisions_g)

    def test_playback_end_release_failure_keeps_state_and_lease(self):
        f = Fixture()
        self.assertTrue(f.res.ensure_tts_vram(voice_turn_id="t-end")["ok"])
        f.res.note_tts_event(playback_event("started", turn_id="t-end"))
        f.rc.release_lease = lambda *a, **k: {"ok": False, "error": "release_backend_unavailable"}
        f.res.note_tts_event(playback_event("ended", turn_id="t-end"))
        snap = f.res.snapshot()["tts"]
        self.assertEqual(snap["state"], "active")
        self.assertEqual(snap["voice_turn_id"], "t-end")
        self.assertTrue(snap["lease_present"])
        self.assertEqual(len(f.rc.active_leases()), 1)
        decisions = [d["decision"] for d in f.res.snapshot()["decisions"]]
        self.assertIn("tts_playback_release_failed", decisions)
        self.assertNotIn("tts_playback_released_idle", decisions)

    def test_voice_error_foreign_turn_does_not_release_reserved(self):
        f = Fixture()
        self.assertTrue(f.res.ensure_tts_vram(voice_turn_id="t-res")["ok"])
        f.res.note_tts_event(error_event("t-foreign"))
        snap = f.res.snapshot()["tts"]
        self.assertEqual(snap["state"], "reserved")
        self.assertEqual(snap["voice_turn_id"], "t-res")
        self.assertTrue(snap["lease_present"])
        self.assertEqual(len(f.rc.active_leases()), 1)
        decisions = [d["decision"] for d in f.res.snapshot()["decisions"]]
        self.assertIn("tts_error_event_ignored_turn_mismatch", decisions)
        self.assertNotIn("tts_error_released", decisions)

    def test_voice_error_foreign_or_missing_turn_does_not_release_active(self):
        f = Fixture()
        self.assertTrue(f.res.ensure_tts_vram(voice_turn_id="t-active")["ok"])
        f.res.note_tts_event(playback_event("started", turn_id="t-active"))
        f.res.note_tts_event(error_event("t-foreign"))
        snap = f.res.snapshot()["tts"]
        self.assertEqual(snap["state"], "active")
        self.assertEqual(snap["voice_turn_id"], "t-active")
        self.assertTrue(snap["lease_present"])
        self.assertEqual(len(f.rc.active_leases()), 1)
        f.res.note_tts_event(error_event(None))
        snap2 = f.res.snapshot()["tts"]
        self.assertEqual(snap2["state"], "active")
        self.assertEqual(snap2["voice_turn_id"], "t-active")
        self.assertTrue(snap2["lease_present"])
        decisions = [d["decision"] for d in f.res.snapshot()["decisions"]]
        self.assertEqual(decisions.count("tts_error_event_ignored_turn_mismatch"), 2)
        self.assertNotIn("tts_error_released", decisions)

    def test_voice_error_own_turn_releases_and_uncorrelated_requires_no_id(self):
        f = Fixture()
        self.assertTrue(f.res.ensure_tts_vram(voice_turn_id="t-own")["ok"])
        f.res.note_tts_event(playback_event("started", turn_id="t-own"))
        f.res.note_tts_event(error_event("t-own"))
        snap = f.res.snapshot()["tts"]
        self.assertEqual(snap["state"], "unloaded")
        self.assertFalse(snap["resident"])
        self.assertFalse(snap["lease_present"])
        self.assertEqual(f.rc.active_leases(), [])
        decisions = [d["decision"] for d in f.res.snapshot()["decisions"]]
        self.assertIn("tts_error_released", decisions)
        # Uncorrelated reservation: foreign ID ignored, no ID cleans up.
        u = Fixture()
        self.assertTrue(u.res.ensure_tts_vram()["ok"])
        u.res.note_tts_event(error_event("t-foreign"))
        self.assertEqual(u.res.snapshot()["tts"]["state"], "reserved")
        self.assertTrue(u.res.snapshot()["tts"]["lease_present"])
        u.res.note_tts_event(error_event(None))
        snap_u = u.res.snapshot()["tts"]
        self.assertEqual(snap_u["state"], "unloaded")
        self.assertFalse(snap_u["lease_present"])
        self.assertEqual(u.rc.active_leases(), [])
        decisions_u = [d["decision"] for d in u.res.snapshot()["decisions"]]
        self.assertIn("tts_error_event_ignored_turn_mismatch", decisions_u)
        self.assertIn("tts_error_released", decisions_u)

    def test_lost_playback_end_recovers_when_the_asking_turn_is_the_engine_turn(self):
        # 23.12.2026 live: the status is only read while the next spoken question is being
        # answered, so the engine always reports `thinking` with the asking turn.
        for case, status, caller, granted in (
            ("asking turn", {"state": "thinking", "turn_id": "t-new", "tts_busy": False, "playback_active": False}, "t-new", True),
            ("another turn is thinking", {"state": "thinking", "turn_id": "t-other", "tts_busy": False, "playback_active": False}, "t-new", False),
            ("caller unknown", {"state": "thinking", "turn_id": "t-new", "tts_busy": False, "playback_active": False}, None, False),
            ("caller is still speaking", {"state": "speaking", "turn_id": "t-new", "tts_busy": False, "playback_active": True}, "t-new", False),
            ("tts busy", {"state": "thinking", "turn_id": "t-new", "tts_busy": True, "playback_active": False}, "t-new", False),
            ("playback flag", {"state": "thinking", "turn_id": "t-new", "tts_busy": False, "playback_active": True}, "t-new", False),
            ("same turn as the reservation", {"state": "thinking", "turn_id": "t-old", "tts_busy": False, "playback_active": False}, "t-old", False),
        ):
            with self.subTest(case):
                clock = {"t": 100.0}
                f = Fixture(policy=ResidencyPolicy(tts_status_recovery_sec=5))
                f.res._clock = lambda: clock["t"]
                self.assertTrue(f.res.ensure_tts_vram(voice_turn_id="t-old")["ok"])
                f.res.note_tts_event(playback_event("started", turn_id="t-old"))
                f.port.playback = {"available": True, "active": True, **status}
                clock["t"] += 10.0
                decision = f.res.begin_inference("p2", voice_output=True, voice_turn_id=caller)
                self.assertEqual(decision["granted"], granted, decision)

    def test_lost_playback_end_recovery_preserves_observed_engine_state_and_turn_id(self):
        clock = {"t": 100.0}
        policy = ResidencyPolicy(tts_status_recovery_sec=5)
        f = Fixture(policy=policy)
        f.res._clock = lambda: clock["t"]
        self.assertTrue(f.res.ensure_tts_vram(voice_turn_id="t-old")["ok"])
        f.tts_mb = TTS_17_VRAM
        f.res.note_tts_event(playback_event("started", turn_id="t-old"))
        f.port.playback = {
            "available": True,
            "active": True,
            "state": "thinking",
            "turn_id": "t-new",
            "tts_busy": False,
            "playback_active": False,
        }
        clock["t"] += 10.0
        decision = f.res.begin_inference("p2", voice_output=True, voice_turn_id="t-new")
        self.assertTrue(decision["granted"], decision)
        snap = f.res.snapshot()
        recovered = [d for d in snap["decisions"] if d["decision"] == "tts_lifecycle_recovered_idle"]
        self.assertEqual(len(recovered), 1, snap["decisions"])
        rec = recovered[0]
        self.assertEqual(rec["observed_voice_state"], "thinking")
        self.assertEqual(rec["observed_voice_turn_id"], "t-new")
        self.assertEqual(rec["derived_voice_state"], "follow_up")
        self.assertIsNone(rec["derived_voice_turn_id"])
        self.assertEqual(rec["voice_state"], "thinking")
        self.assertEqual(rec["previous_state"], "active")
        self.assertEqual(rec["residency_state"], "idle_resident")
        self.assertEqual(rec["voice_turn_id"], "t-old")
        self.assertIsNone(snap["tts"]["voice_turn_id"])
        self.assertFalse(snap["tts"]["lease_present"])

    def test_lost_playback_end_requires_confirmed_boolean_busy_flags(self):
        cases = (
            ("confirmed idle flags", {"state": "thinking", "turn_id": "t-new", "tts_busy": False, "playback_active": False}, True),
            ("missing both flags", {"state": "thinking", "turn_id": "t-new"}, False),
            ("missing tts_busy", {"state": "thinking", "turn_id": "t-new", "playback_active": False}, False),
            ("missing playback_active", {"state": "thinking", "turn_id": "t-new", "tts_busy": False}, False),
            ("unknown tts_busy", {"state": "thinking", "turn_id": "t-new", "tts_busy": "false", "playback_active": False}, False),
            ("unknown playback_active", {"state": "thinking", "turn_id": "t-new", "tts_busy": False, "playback_active": 0}, False),
            ("contradictory playback flag", {"state": "thinking", "turn_id": "t-new", "tts_busy": False, "playback_active": True}, False),
        )
        for case, status, granted in cases:
            with self.subTest(case):
                clock = {"t": 100.0}
                f = Fixture(policy=ResidencyPolicy(tts_status_recovery_sec=5))
                f.res._clock = lambda: clock["t"]
                self.assertTrue(f.res.ensure_tts_vram(voice_turn_id="t-old")["ok"])
                f.res.note_tts_event(playback_event("started", turn_id="t-old"))
                f.port.playback = {"available": True, "active": True, **status}
                clock["t"] += 10.0
                decision = f.res.begin_inference("p2", voice_output=True, voice_turn_id="t-new")
                self.assertEqual(decision["granted"], granted, decision)
                if not granted:
                    snap = f.res.snapshot()["tts"]
                    self.assertEqual(snap["state"], "active")
                    self.assertTrue(snap["lease_present"])

    def test_recovery_rejects_missing_unknown_or_contradictory_status_fields(self):
        cases = (
            ("missing both flags", {"active": False, "state": "idle", "turn_id": None}),
            ("missing tts_busy", {"active": False, "state": "idle", "turn_id": None, "playback_active": False}),
            ("missing playback_active", {"active": False, "state": "idle", "turn_id": None, "tts_busy": False}),
            ("unknown tts_busy", {"active": False, "state": "idle", "turn_id": None, "tts_busy": "false", "playback_active": False}),
            ("unknown playback_active", {"active": False, "state": "idle", "turn_id": None, "tts_busy": False, "playback_active": 1}),
            ("speaking with playback false", {"active": True, "state": "speaking", "turn_id": None, "tts_busy": False, "playback_active": False}),
            ("playback true with active false", {"active": False, "state": "idle", "turn_id": None, "tts_busy": False, "playback_active": True}),
        )
        for case, status in cases:
            with self.subTest(case):
                clock = {"t": 100.0}
                f = Fixture(policy=ResidencyPolicy(tts_status_recovery_sec=5))
                f.res._clock = lambda: clock["t"]
                self.assertTrue(f.res.ensure_tts_vram(voice_turn_id="t-check")["ok"])
                f.port.playback = {"available": True, **status}
                clock["t"] += 10.0
                self.assertFalse(f.res._recover_stale_tts_locked("test_status_contract"))
                snap = f.res.snapshot()
                self.assertEqual(snap["tts"]["state"], "reserved")
                self.assertTrue(snap["tts"]["lease_present"])
                decisions = [d["decision"] for d in snap["decisions"]]
                self.assertIn("tts_lifecycle_recovery_status_invalid", decisions)

    def test_recovery_from_reserved_clears_unconfirmed_resident(self):
        clock = {"t": 100.0}
        policy = ResidencyPolicy(tts_status_recovery_sec=5)
        f = Fixture(policy=policy, tts_mb=0)
        f.res._clock = lambda: clock["t"]
        self.assertTrue(f.res.ensure_tts_vram(voice_turn_id="t-res")["ok"])
        self.assertEqual(f.res.snapshot()["tts"]["state"], "reserved")
        self.assertFalse(f.res.snapshot()["tts"]["resident"])
        f.port.playback = {"available": True, "active": False, "state": "idle", "turn_id": None, "tts_busy": False, "playback_active": False}
        clock["t"] += 10.0
        self.assertTrue(f.res._recover_stale_tts_locked("test_reserved_recovery"))
        snap = f.res.snapshot()["tts"]
        self.assertEqual(snap["state"], "unloaded")
        self.assertFalse(snap["resident"])
        self.assertFalse(snap["lease_present"])
        self.assertEqual(f.rc.active_leases(), [])
        before = len(f.res.snapshot()["decisions"])
        res = f.res.ensure_tts_vram(voice_turn_id="t-new")
        self.assertTrue(res["ok"], res)
        self.assertFalse(res.get("already_resident"))
        new_decisions = [d["decision"] for d in f.res.snapshot()["decisions"][before:]]
        self.assertNotIn("tts_already_resident", new_decisions)
        self.assertIn("tts_reservation_granted", new_decisions)

    def test_slow_voice_status_probe_does_not_hold_residency_lock(self):
        clock = {"t": 100.0}
        policy = ResidencyPolicy(tts_status_recovery_sec=5)
        f = Fixture(policy=policy)
        f.res._clock = lambda: clock["t"]
        self.assertTrue(f.res.ensure_tts_vram(voice_turn_id="t-slow")["ok"])
        clock["t"] += 10.0
        started, release = threading.Event(), threading.Event()

        def slow_status():
            started.set()
            release.wait(1.5)
            return {"available": True, "active": False, "state": "idle", "turn_id": None, "tts_busy": False, "playback_active": False}

        f.port.playback_status = slow_status
        box = {}
        t = threading.Thread(
            target=lambda: box.update(r=f.res.begin_inference("t-llm", model="qwen3:8b")),
            daemon=True,
        )
        t.start()
        try:
            self.assertTrue(started.wait(1.0))
            t0 = time.monotonic()
            budget = f.res.vram_budget()
            elapsed = time.monotonic() - t0
            self.assertLess(elapsed, 0.4)
            self.assertTrue(budget["available"])
        finally:
            release.set()
            t.join(2.0)
        self.assertFalse(t.is_alive())
        self.assertTrue(box["r"]["granted"], box.get("r"))

    def test_barge_in_preempted_releases_active_tts_without_unload(self):
        f = Fixture()
        self.assertTrue(f.res.ensure_tts_vram(voice_turn_id="t-active")["ok"])
        f.res.note_tts_event(playback_event("started", turn_id="t-active"))
        self.assertEqual(f.res.snapshot()["tts"]["state"], "active")
        f.res.note_tts_event(barge_event("preempted", turn_id="t-active"))
        snap = f.res.snapshot()["tts"]
        self.assertEqual(snap["state"], "idle_resident")
        self.assertFalse(snap["lease_present"])
        self.assertEqual(f.rc.active_leases(), [])
        self.assertEqual(f.port.unload_calls, [])
        # A foreign turn ID must never release the active lease.
        g = Fixture()
        self.assertTrue(g.res.ensure_tts_vram(voice_turn_id="t-own")["ok"])
        g.res.note_tts_event(playback_event("started", turn_id="t-own"))
        g.res.note_tts_event(barge_event("preempted", turn_id="t-foreign"))
        self.assertEqual(g.res.snapshot()["tts"]["state"], "active")
        self.assertTrue(g.res.snapshot()["tts"]["lease_present"])

    def test_cancel_tts_reservation_correlates_voice_turn_id(self):
        f = Fixture()
        self.assertTrue(f.res.ensure_tts_vram(voice_turn_id="old-turn")["ok"])
        res = f.res.cancel_tts_reservation("new_turn_cancel", voice_turn_id="new-turn")
        self.assertFalse(res["ok"])
        self.assertEqual(res["error"], "voice_turn_mismatch")
        self.assertEqual(f.res.snapshot()["tts"]["state"], "reserved")
        self.assertTrue(f.res.snapshot()["tts"]["lease_present"])
        self.assertEqual(len(f.rc.active_leases()), 1)
        ok = f.res.cancel_tts_reservation("old_turn_cancel", voice_turn_id="old-turn")
        self.assertTrue(ok["ok"])
        self.assertEqual(f.res.snapshot()["tts"]["state"], "unloaded")
        self.assertFalse(f.res.snapshot()["tts"]["lease_present"])
        self.assertEqual(f.rc.active_leases(), [])

    def test_recovery_grace_requires_at_least_one_second(self):
        with self.assertRaises(ValueError):
            ResidencyPolicy(tts_status_recovery_sec=0)
        with self.assertRaises(ValueError):
            ResidencyPolicy.from_env({"VORTEK_VRAM_TTS_STATUS_RECOVERY_SEC": "0"})

    def test_barge_in_preempted_and_turn_cancelled_release_tts(self):
        f = Fixture()
        self.assertTrue(f.res.ensure_tts_vram(voice_turn_id="t-old")["ok"])
        f.res.note_tts_event(playback_event("started", turn_id="t-old"))
        self.assertEqual(f.res.snapshot()["tts"]["state"], "active")
        preempted = {
            "proto": "ferrum.voice.v1",
            "type": "voice.turn",
            "data": {"phase": "preempted", "turnId": "t-old", "reason": "new_text_input"},
        }
        f.res.note_tts_event(preempted)
        snap = f.res.snapshot()["tts"]
        self.assertEqual(snap["state"], "idle_resident")
        self.assertFalse(snap["lease_present"])
        self.assertEqual(f.rc.active_leases(), [])
        self.assertTrue(f.res.begin_inference("next", model="qwen3:8b")["granted"])
        f.res.end_inference("next", expect_tts=False)
        # Cancelled active turn releases too; no unload of the resident model.
        g = Fixture()
        self.assertTrue(g.res.ensure_tts_vram(voice_turn_id="t-cancel")["ok"])
        g.res.note_tts_event(playback_event("started", turn_id="t-cancel"))
        cancelled = {
            "proto": "ferrum.voice.v1",
            "type": "voice.turn",
            "data": {"phase": "cancelled", "turnId": "t-cancel"},
        }
        g.res.note_tts_event(cancelled)
        self.assertEqual(g.res.snapshot()["tts"]["state"], "idle_resident")
        self.assertFalse(g.res.snapshot()["tts"]["lease_present"])
        self.assertEqual(g.port.unload_calls, [])

    def test_voice_unload_409_is_lifecycle_busy_not_vram_shortage(self):
        f = Fixture()
        self.assertTrue(f.res.ensure_tts_vram(voice_turn_id="v-busy")["ok"])
        f.tts_mb = TTS_17_VRAM
        f.res.note_tts_event(playback_event("started", turn_id="v-busy"))
        f.res.note_tts_event(playback_event("ended", turn_id="v-busy"))
        self.assertEqual(f.res.snapshot()["tts"]["state"], "idle_resident")
        f.port.unload = lambda reason: {"ok": False, "supported": True, "error": "http_409"}
        denied = f.res.begin_inference("t1", model="qwen3:8b")
        self.assertFalse(denied["granted"])
        self.assertEqual(denied["error"], "tts_playback_active")
        self.assertEqual(denied["tts_state"], "busy_at_voice")
        decisions = [d["decision"] for d in f.res.snapshot()["decisions"]]
        self.assertIn("tts_unload_skipped_active", decisions)
        self.assertNotIn("vram_insufficient", decisions)

    def test_barge_in_before_playback_cancels_pending_reservation(self):
        f = Fixture()
        self.assertTrue(f.res.ensure_tts_vram()["ok"])
        self.assertEqual(f.res.snapshot()["tts"]["state"], "reserved")
        self.assertTrue(len(f.rc.active_leases()) == 1)
        f.res.note_tts_event(barge_event("detected"))
        snap = f.res.snapshot()
        self.assertEqual(snap["tts"]["state"], "unloaded")
        self.assertFalse(snap["tts"]["lease_present"])
        self.assertEqual(f.rc.active_leases(), [])
        self.assertTrue(f.res.begin_inference("t1")["granted"])

    def test_idle_resident_tts_is_unloaded_before_llm_when_free_is_short(self):
        f = Fixture()
        self.assertTrue(f.res.ensure_tts_vram()["ok"])
        # Simulate the voice engine actually holding the TTS model in VRAM.
        f.tts_mb = TTS_17_VRAM
        f.res.note_tts_event(playback_event("started"))
        f.res.note_tts_event(playback_event("ended"))
        self.assertEqual(f.res.snapshot()["tts"]["state"], "idle_resident")

        admitted = f.res.begin_inference("t1", voice_output=False)
        self.assertTrue(admitted["granted"], admitted)
        self.assertEqual(f.port.unload_calls, ["llm_needs_vram"])
        self.assertEqual(f.tts_mb, 0)
        self.assertEqual(f.res.snapshot()["tts"]["state"], "unloaded")

    def test_resident_llm_needs_no_tts_unload_for_the_next_turn(self):
        # 23.12.2026 live: model and voice both loaded, free VRAM below the model size.
        # The follow-up was refused because the engine cannot unload during its own turn.
        f = Fixture(loaded_qwen())
        f.tts_mb = 1900
        f.res._tts.update(state="idle_resident", resident=True, model="qwen3-tts-1.7b", required_mb=1900)
        budget = f.res.snapshot()["budget"]
        self.assertLess(budget["usable_free_mb"], Q3_VRAM)

        admitted = f.res.begin_inference("t2", voice_output=True)
        self.assertTrue(admitted["granted"], admitted)
        self.assertEqual(f.port.unload_calls, [])
        self.assertEqual(f.tts_mb, 1900)

    def test_measured_size_of_the_loaded_llm_replaces_the_catalog_estimate(self):
        # 23.12.2026 live: 3132 MiB measured, 3500 MiB in the catalog, 260 MiB above the reserve.
        loaded = loaded_qwen()
        loaded[0]["vram_mb"] = Q3_VRAM - 400
        f = Fixture(loaded)
        f.tts_mb = 2242
        f.res._tts.update(state="idle_resident", resident=True, model="qwen3-tts-1.7b", required_mb=2242)

        admitted = f.res.begin_inference("t2", voice_output=True)
        self.assertTrue(admitted["granted"], admitted)
        self.assertEqual(admitted["required_mb"], Q3_VRAM - 400)
        self.assertEqual(f.port.unload_calls, [])

    def test_idle_resident_without_unload_interface_denies_llm_honestly(self):
        f = Fixture(port=False)
        self.assertTrue(f.res.ensure_tts_vram()["ok"])
        f.tts_mb = TTS_17_VRAM
        f.res.note_tts_event(playback_event("started"))
        f.res.note_tts_event(playback_event("ended"))
        denied = f.res.begin_inference("t1", voice_output=False)
        self.assertFalse(denied["granted"])
        self.assertEqual(denied["error"], "tts_resident_no_unload_interface")
        # No Ollama model was loaded/unloaded in this case.
        self.assertEqual(f.ollama.unload_calls, [])

    def test_idle_tts_timeout_uses_port_only_when_explicitly_configured(self):
        clock = {"t": 100.0}
        policy = ResidencyPolicy(tts_idle_unload_ms=50)
        f = Fixture(policy=policy)
        f.res._clock = lambda: clock["t"]
        self.assertTrue(f.res.ensure_tts_vram()["ok"])
        f.tts_mb = TTS_17_VRAM
        f.res.note_tts_event(playback_event("started"))
        f.res.note_tts_event(playback_event("ended"))
        clock["t"] += 0.060
        # Next inference triggers idle unload; TTS already gone -> LLM admitted.
        admitted = f.res.begin_inference("t1")
        self.assertTrue(admitted["granted"], admitted)
        self.assertEqual(f.port.unload_calls, ["idle_timeout"])

    def test_http_voice_port_requires_loopback_and_no_token_leak(self):
        for bad in ("http://example.com:9", "https://127.0.0.1:1", "http://user:pw@127.0.0.1:1", "http://127.0.0.1:1/path"):
            with self.assertRaises(ValueError):
                HttpVoiceTtsPort(bad)
        port = HttpVoiceTtsPort("http://127.0.0.1:12345", "secret-token")
        self.assertEqual(port.base_url, "http://127.0.0.1:12345")
        # 404 on endpoint => unsupported, never reported as successfully unloaded.
        err = mock.Mock(code=404)
        err.__class__ = __import__("urllib.error", fromlist=["HTTPError"]).HTTPError
        with mock.patch("urllib.request.urlopen", side_effect=__import__("urllib.error", fromlist=["HTTPError"]).HTTPError("http://127.0.0.1:12345", 404, "not found", {}, None)):
            res = port.unload("test")
        self.assertFalse(res["ok"])
        self.assertFalse(res["supported"])

    def test_http_voice_playback_status_is_read_only_and_fails_closed(self):
        class _Resp:
            def __init__(self, data):
                self._raw = json.dumps(data).encode("utf-8")

            def __enter__(self):
                return self

            def __exit__(self, *exc):
                return False

            def read(self, _n=-1):
                return self._raw

        port = HttpVoiceTtsPort("http://127.0.0.1:12345", "secret-token")
        seen = {}

        def fake_open(req, timeout=0):
            seen["url"] = req.full_url
            seen["auth"] = req.get_header("Authorization")
            return _Resp(
                {
                    "state": "speaking",
                    "turn_id": "t-1",
                    "tts_busy": False,
                    "playback_active": True,
                    "tts": {"model": "qwen"},
                }
            )

        with mock.patch("urllib.request.urlopen", side_effect=fake_open):
            st = port.playback_status()
        self.assertEqual(seen["url"], "http://127.0.0.1:12345/v1/voice/status")
        self.assertEqual(seen["auth"], "Bearer secret-token")
        self.assertEqual(st["available"], True)
        self.assertEqual(st["active"], True)
        self.assertEqual(st["state"], "speaking")
        self.assertEqual(st["turn_id"], "t-1")
        self.assertEqual(st["tts_busy"], False)
        self.assertEqual(st["playback_active"], True)

        with mock.patch(
            "urllib.request.urlopen",
            return_value=_Resp({"state": "idle", "turn_id": None, "tts_busy": False, "playback_active": False}),
        ):
            idle = port.playback_status()
        self.assertTrue(idle["available"])
        self.assertFalse(idle["active"])
        self.assertEqual(idle["state"], "idle")
        self.assertEqual(idle["tts_busy"], False)
        self.assertEqual(idle["playback_active"], False)

        with mock.patch("urllib.request.urlopen", side_effect=OSError("offline")):
            down = port.playback_status()
        self.assertFalse(down["available"])
        self.assertEqual(down["error"], "OSError")

    def test_http_voice_playback_status_rejects_incomplete_or_conflicting_fields(self):
        class _Resp:
            def __init__(self, data):
                self._raw = json.dumps(data).encode("utf-8")

            def __enter__(self):
                return self

            def __exit__(self, *exc):
                return False

            def read(self, _n=-1):
                return self._raw

        port = HttpVoiceTtsPort("http://127.0.0.1:12345")
        cases = (
            ("missing both", {"state": "idle", "turn_id": None}),
            ("missing tts_busy", {"state": "idle", "turn_id": None, "playback_active": False}),
            ("missing playback_active", {"state": "idle", "turn_id": None, "tts_busy": False}),
            ("unknown tts_busy", {"state": "idle", "turn_id": None, "tts_busy": "false", "playback_active": False}),
            ("unknown playback_active", {"state": "idle", "turn_id": None, "tts_busy": False, "playback_active": 0}),
            (
                "conflicting keys",
                {"state": "idle", "turn_id": None, "tts_busy": False, "ttsBusy": True, "playback_active": False},
            ),
            (
                "speaking with playback inactive",
                {"state": "speaking", "turn_id": "t-1", "tts_busy": False, "playback_active": False},
            ),
        )
        for case, payload in cases:
            with self.subTest(case):
                with mock.patch("urllib.request.urlopen", return_value=_Resp(payload)):
                    status = port.playback_status()
                self.assertFalse(status["available"], status)
                self.assertIn("error", status)


class TestExplicitStrategiesAndPolicy(unittest.TestCase):
    def test_default_denies_smaller_model_and_cpu_offload_are_not_automatic(self):
        f = Fixture([{"name": "foreign:1", "size_mb": 6000.0, "vram_mb": 6000.0, "gpu_pct": 100.0}])
        denied = f.res.begin_inference("t1")
        self.assertFalse(denied["granted"])
        self.assertEqual(denied["error"], "vram_insufficient")
        self.assertEqual(denied["strategy"], "unchanged")
        self.assertIsNone(denied["model_override"])
        self.assertIsNone(denied["ollama_options"])
        self.assertEqual(f.res.snapshot()["counters"]["smaller_llm_selected"], 0)
        self.assertEqual(f.res.snapshot()["counters"]["cpu_offload_selected"], 0)

    def test_smaller_llm_is_used_only_when_explicitly_configured(self):
        policy = ResidencyPolicy(allow_smaller_llm=True, smaller_llm_model="ferrum-qwen:4b")
        # Foreign 4,000: free 4,569, usable 3,545 -> 3,500 fits, 5,527 does not.
        f = Fixture([{"name": "foreign:1", "size_mb": 4000.0, "vram_mb": 4000.0, "gpu_pct": 100.0}], policy=policy)
        res = f.res.begin_inference("t1")
        self.assertTrue(res["granted"], res)
        self.assertEqual(res["strategy"], "smaller_llm")
        self.assertEqual(res["model"], "ferrum-qwen:4b")
        self.assertEqual(res["requested_model"], "qwen3:8b")
        self.assertEqual(res["model_override"], "ferrum-qwen:4b")
        self.assertEqual(res["required_mb"], 3500)
        self.assertEqual(f.res.snapshot()["counters"]["smaller_llm_selected"], 1)
        decisions = [d["decision"] for d in f.res.snapshot()["decisions"]]
        self.assertIn("llm_strategy_smaller_model", decisions)

    def test_smaller_llm_keeps_the_full_reserve_when_it_is_already_loaded(self):
        # RD01 minor: this branch still clamped `free - reserve` at zero. Free 900 < reserve 1024.
        policy = ResidencyPolicy(allow_smaller_llm=True, smaller_llm_model="ferrum-qwen:4b", managed_ollama_models=())
        f = Fixture([{"name": "ferrum-qwen:4b", "size_mb": 3500.0, "vram_mb": 3500.0, "gpu_pct": 100.0},
                     {"name": "foreign:1", "size_mb": 4169.0, "vram_mb": 4169.0, "gpu_pct": 100.0}], policy=policy)
        res = f.res.begin_inference("t1")
        self.assertNotEqual(res["strategy"], "smaller_llm", res)
        self.assertEqual(f.res.snapshot()["counters"]["smaller_llm_selected"], 0)
        self.assertFalse(res["granted"], res)

    def test_cpu_offload_is_used_only_when_explicitly_configured(self):
        policy = ResidencyPolicy(allow_cpu_offload=True, cpu_offload_gpu_layers=12)
        # Foreign 5,000: free 3,569, usable 2,545 < 5,527; num_gpu=12/32 -> 2,073 MiB fits.
        f = Fixture([{"name": "foreign:1", "size_mb": 5000.0, "vram_mb": 5000.0, "gpu_pct": 100.0}], policy=policy)
        res = f.res.begin_inference("t1")
        self.assertTrue(res["granted"], res)
        self.assertEqual(res["strategy"], "cpu_offload")
        self.assertEqual(res["ollama_options"], {"num_gpu": 12})
        self.assertEqual(res["required_mb"], 2073)
        self.assertEqual(f.res.snapshot()["counters"]["cpu_offload_selected"], 1)
        decisions = [d["decision"] for d in f.res.snapshot()["decisions"]]
        self.assertIn("llm_strategy_cpu_offload", decisions)

    def test_env_policy_parsing_and_invalid_values(self):
        p = ResidencyPolicy.from_env({})
        self.assertEqual(p.safety_reserve_mb, 1024)
        self.assertEqual(p.tts_model, "qwen3-tts-1.7b")
        self.assertTrue(p.demand_unload_ollama)
        self.assertFalse(p.allow_smaller_llm)
        self.assertFalse(p.allow_cpu_offload)

        p2 = ResidencyPolicy.from_env(
            {
                "VORTEK_VRAM_SAFETY_RESERVE_MB": "512",
                "VORTEK_VRAM_TTS_MODEL": "qwen3-tts-1.7b",
                "VORTEK_VRAM_OLLAMA_UNLOAD": "0",
                "VORTEK_VRAM_ALLOW_SMALLER_LLM": "1",
                "VORTEK_VRAM_SMALLER_LLM": "ferrum-qwen:4b",
                "VORTEK_VRAM_ALLOW_CPU_OFFLOAD": "1",
                "VORTEK_VRAM_CPU_GPU_LAYERS": "16",
                "VORTEK_VRAM_TTS_IDLE_UNLOAD_MS": "5000",
            }
        )
        self.assertEqual(p2.safety_reserve_mb, 512)
        self.assertFalse(p2.demand_unload_ollama)
        self.assertEqual(p2.smaller_llm_model, "ferrum-qwen:4b")
        self.assertEqual(p2.cpu_offload_gpu_layers, 16)
        self.assertEqual(p2.tts_idle_unload_ms, 5000)

        for bad_env in (
            {"VORTEK_VRAM_SAFETY_RESERVE_MB": "abc"},
            {"VORTEK_VRAM_SAFETY_RESERVE_MB": "99999"},
            {"VORTEK_VRAM_TTS_MODEL": "does-not-exist"},
            {"VORTEK_VRAM_ALLOW_SMALLER_LLM": "1"},
            {"VORTEK_VRAM_ALLOW_SMALLER_LLM": "1", "VORTEK_VRAM_SMALLER_LLM": "unknown"},
            {"VORTEK_VRAM_ALLOW_CPU_OFFLOAD": "1"},
            {"VORTEK_VRAM_ALLOW_CPU_OFFLOAD": "1", "VORTEK_VRAM_CPU_GPU_LAYERS": "1000"},
            {"VORTEK_VRAM_OLLAMA_UNLOAD": "maybe"},
        ):
            with self.subTest(env=bad_env):
                with self.assertRaises(ValueError):
                    ResidencyPolicy.from_env(bad_env)

    def test_invalid_env_falls_back_to_default_policy_with_diagnostic(self):
        with mock.patch.dict(os.environ, {"VORTEK_VRAM_SAFETY_RESERVE_MB": "nope"}):
            rc = ResourceCoordinator(
                ollama=FakeOllama(),
                gpu_probe=lambda: {"available": True, "vram_total_mb": 10240, "vram_used_mb": 1671, "vram_free_mb": 8569},
                mem_probe=lambda: {"total_mb": 32768, "available_mb": 20000, "used_mb": 12768, "load_pct": 39},
                cpu_probe=lambda: 5.0,
            )
        self.assertEqual(rc._residency_config_error, "residency_env_invalid:VORTEK_VRAM_SAFETY_RESERVE_MB")
        self.assertEqual(rc._vram_safety_reserve_mb, 1024)
        snap = rc.snapshot()
        self.assertEqual(snap["residency_config_error"], "residency_env_invalid:VORTEK_VRAM_SAFETY_RESERVE_MB")
        self.assertIn("residency", snap)

    def test_ollama_client_and_brain_support_explicit_num_gpu(self):
        client = OllamaClient("http://127.0.0.1:11434")
        with self.assertRaises(ValueError):
            client.generate_text("qwen3:8b", "x", num_gpu=True)
        with self.assertRaises(ValueError):
            client.generate_text("qwen3:8b", "x", num_gpu=1000)
        with mock.patch("evolution_platform.resource_coordinator._http_json", return_value=(200, {"response": "ok"}, None)) as m:
            ok, text, err = client.generate_text("qwen3:8b", "x", num_gpu=12)
        self.assertTrue(ok)
        self.assertEqual(text, "ok")
        self.assertIsNone(err)
        payload = m.call_args.kwargs["payload"]
        self.assertEqual(payload["options"]["num_gpu"], 12)
        self.assertEqual(client.last_request_options["num_gpu"], 12)

        class FakeGenerate:
            last_request_options = None

            def __init__(self):
                self.kwargs = None

            def generate_text(self, model, prompt, **kwargs):
                self.kwargs = kwargs
                return True, '{"intent": "cpu_load", "reason_code": "llm_intent_match"}', None

        gen = FakeGenerate()
        brain = OllamaLocalBrain(client=gen, num_gpu=8)
        caps = [{"action_id": "system.read_status", "action_version": "0.1.0", "effect_class": "read_only", "risk_tier": 0}]
        brain.propose_context("Wie ist die CPU?", caps, [], {})
        self.assertEqual(gen.kwargs["num_gpu"], 8)
        with self.assertRaises(ValueError):
            OllamaLocalBrain(num_gpu=-1)

    def test_local_offline_without_gpu_telemetry_stays_usable_degraded(self):
        ollama = FakeOllama()
        rc = ResourceCoordinator(
            ollama=ollama,
            gpu_probe=lambda: {"available": False, "vram_total_mb": None, "vram_free_mb": None},
            mem_probe=lambda: {"total_mb": 32768, "available_mb": 20000, "used_mb": 12768, "load_pct": 39},
            cpu_probe=lambda: 5.0,
            residency_policy=ResidencyPolicy(),
            tts_residency_port=TtsResidencyPort(),
        )
        res = rc.residency
        admitted = res.begin_inference("t1", voice_output=True)
        self.assertTrue(admitted["granted"], admitted)
        self.assertFalse(admitted["budget"]["available"])
        end = res.end_inference("t1", expect_tts=True)
        self.assertTrue(end["ok"], end)
        self.assertEqual(res.snapshot()["tts"]["state"], "reserved")
        decisions = [d["decision"] for d in res.snapshot()["decisions"]]
        self.assertIn("llm_telemetry_unavailable_degraded", decisions)
        self.assertIn("tts_admitted_without_gpu_telemetry", decisions)
        self.assertFalse(res.snapshot()["invariants"]["cloud_auto_triggered"])

    def test_restore_local_model_reuses_already_loaded_model(self):
        f = Fixture(loaded_qwen())
        res = f.rc.restore_local_model("qwen3:8b")
        self.assertTrue(res["ok"])
        self.assertTrue(res["already_resident"])
        self.assertEqual(res["warm_ms"], 0.0)
        self.assertEqual(f.ollama.warm_calls, [])
        self.assertIsNone(res["lease"])


class TestParallelAndCancellation(unittest.TestCase):
    def test_parallel_inference_is_rejected_and_end_is_idempotent(self):
        f = Fixture(loaded_qwen())
        a = f.res.begin_inference("a")
        self.assertTrue(a["granted"])
        dup = f.res.begin_inference("a")
        self.assertFalse(dup["granted"])
        self.assertEqual(dup["error"], "turn_already_active")
        b = f.res.begin_inference("b")
        self.assertFalse(b["granted"])
        self.assertEqual(b["error"], "inference_already_active")
        end1 = f.res.end_inference("a", outcome="completed")
        self.assertTrue(end1["ok"])
        self.assertEqual(f.rc.active_leases(), [])
        end2 = f.res.end_inference("a", outcome="completed")
        self.assertFalse(end2["ok"])
        self.assertEqual(end2["error"], "inference_not_active")
        self.assertEqual(f.res.snapshot()["counters"]["llm_granted"], 1)
        self.assertEqual(f.res.snapshot()["counters"]["llm_denied"], 2)

    def test_cancelled_turn_releases_lease_without_unload_or_tts_reservation(self):
        f = Fixture(loaded_qwen())
        self.assertTrue(f.res.begin_inference("a", voice_output=True)["granted"])
        end = f.res.end_inference("a", outcome="cancelled", expect_tts=False)
        self.assertTrue(end["ok"])
        self.assertEqual(f.ollama.unload_calls, [])
        self.assertEqual(f.res.snapshot()["tts"]["state"], "unloaded")
        self.assertEqual(f.rc.active_leases(), [])

    def test_cancel_event_with_expected_tts_reserves_but_no_unload_when_aborted(self):
        # This mirrors the runtime callback: aborted => expect_tts False.
        f = Fixture(loaded_qwen())
        self.assertTrue(f.res.begin_inference("a", voice_output=True)["granted"])
        end = f.res.end_inference("a", outcome="cancelled", expect_tts=False)
        self.assertTrue(end["ok"])
        self.assertEqual(f.ollama.unload_calls, [])


class TestHybridCriterion(unittest.TestCase):
    def test_hybrid_vram_criterion_never_triggers_cloud(self):
        f = Fixture()
        c0 = f.res.hybrid_routing_criteria(cloud_consent=False)
        self.assertTrue(c0["local_gpu_admissible"])
        self.assertEqual(c0["recommended_local"], "local_gpu")
        self.assertFalse(c0["cloud_consideration_allowed"])
        self.assertFalse(c0["cloud_candidate_if_consented"])
        self.assertFalse(c0["auto_cloud_triggered"])
        c1 = f.res.hybrid_routing_criteria(cloud_consent=True)
        self.assertTrue(c1["cloud_consideration_allowed"])
        self.assertFalse(c1["cloud_candidate_if_consented"])
        self.assertFalse(c1["auto_cloud_triggered"])
        self.assertFalse(f.res.snapshot()["hybrid_routing"]["auto_cloud_triggered"])
        self.assertTrue(f.res.snapshot()["invariants"]["cloud_auto_triggered"] is False)

        # Insufficient VRAM: local not admissible; cloud is only a candidate
        # when consent already exists, and still never auto-triggered.
        g = Fixture([{"name": "foreign:1", "size_mb": 7000.0, "vram_mb": 7000.0, "gpu_pct": 100.0}])
        d0 = g.res.hybrid_routing_criteria(cloud_consent=False)
        self.assertFalse(d0["local_gpu_admissible"])
        self.assertEqual(d0["recommended_local"], "local_wait_or_deny")
        self.assertFalse(d0["cloud_candidate_if_consented"])
        self.assertFalse(d0["auto_cloud_triggered"])
        d1 = g.res.hybrid_routing_criteria(cloud_consent=True)
        self.assertTrue(d1["cloud_candidate_if_consented"])
        self.assertFalse(d1["auto_cloud_triggered"])
        self.assertTrue(d1["requires_existing_cloud_consent"])

        # Reclaimable owned Ollama model => local_gpu_after_unload, no cloud.
        h = Fixture(loaded_qwen())
        h.res.begin_inference("t1")
        h.res._active.pop("t1", None)
        h.res._owned_ollama.add("qwen3:8b")
        d2 = h.res.hybrid_routing_criteria()
        self.assertEqual(d2["recommended_local"], "local_gpu_after_unload")
        self.assertFalse(d2["auto_cloud_triggered"])


class TestRuntimeIntegration(unittest.TestCase):
    def test_runtime_reports_tts_playback_active_without_vram_message(self):
        f = Fixture()
        self.assertTrue(f.res.ensure_tts_vram(voice_turn_id="v-live")["ok"])
        f.res.note_tts_event(playback_event("started", turn_id="v-live"))
        env = build_env(
            provider=StubBrain(result=None),
            chat_handler=lambda u, c: (200, {"ok": True, "reply": "darf nicht passieren"}),
        )
        env.runtime._residency = f.res
        out = env.runtime.run_turn(env.ctx, JOKE_Q, voice_output=False)
        self.assertEqual(out["status"], "failed")
        self.assertEqual(out["error_code"], "tts_playback_active")
        self.assertNotIn("VRAM", out["text"])
        self.assertIn("Sprachausgabe", out["text"])
        self.assertEqual(env.runtime.inference_gate.active_workers, 0)
        self.assertEqual(f.res.snapshot()["tts"]["state"], "active")

    def test_runtime_real_vram_shortage_still_uses_vram_message(self):
        f = Fixture([{"name": "foreign:1", "size_mb": 7000.0, "vram_mb": 7000.0, "gpu_pct": 100.0}])
        env = build_env(
            provider=StubBrain(result=None),
            chat_handler=lambda u, c: (200, {"ok": True, "reply": "darf nicht passieren"}),
        )
        env.runtime._residency = f.res
        out = env.runtime.run_turn(env.ctx, JOKE_Q, voice_output=False)
        self.assertEqual(out["error_code"], "resource_vram_insufficient")
        self.assertIn("VRAM", out["text"])


    def test_runtime_chat_exception_cancels_pending_tts_lease(self):
        f = Fixture(loaded_qwen())

        def failing_chat(utterance, context):
            raise RuntimeError("chat handler failed")

        env = build_env(provider=StubBrain(result=None), chat_handler=failing_chat)
        env.runtime._residency = f.res
        out = env.runtime.run_turn(
            env.ctx, JOKE_Q, voice_output=True, voice_turn_id="voice-exc"
        )
        self.assertEqual(out["status"], "failed")
        self.assertEqual(out["error_code"], "conversation_unavailable")
        self.assertEqual(env.runtime.inference_gate.active_workers, 0)
        snap = f.res.snapshot()["tts"]
        self.assertEqual(snap["state"], "unloaded")
        self.assertFalse(snap["lease_present"])
        self.assertEqual(f.rc.active_leases(), [])
        decisions = [d["decision"] for d in f.res.snapshot()["decisions"]]
        self.assertIn("tts_reservation_granted", decisions)
        self.assertIn("tts_reservation_cancelled", decisions)

    def test_runtime_chat_gateway_default_model_qwen_runs_and_unloads_for_tts(self):
        # Chat goes to the gateway whose default model is qwen3:8b (NOT the
        # local brain provider model ferrum-qwen:4b).  qwen3:8b is loaded, TTS
        # needs VRAM: the turn must run and then unload the actual model.
        f = Fixture(loaded_qwen())
        chat_calls = []

        def chat(utterance, context):
            chat_calls.append(utterance)
            return 200, {"ok": True, "reply": "Hallo von lokal.", "model": "qwen3:8b"}

        env = build_env(provider=StubBrain(result=None), chat_handler=chat)
        env.runtime._residency = f.res
        out = env.runtime.run_turn(env.ctx, JOKE_Q, voice_output=True)
        self.assertEqual(out["status"], "completed", out)
        self.assertEqual(len(chat_calls), 1)
        self.assertEqual(env.runtime.inference_gate.active_workers, 0)
        self.assertEqual(out["brain"]["residency"]["granted"], True)
        self.assertEqual(out["brain"]["residency"]["model"], "qwen3:8b")
        self.assertEqual(out["brain"]["residency"]["required_mb"], Q3_VRAM)
        self.assertEqual(out["conversation"]["model"], "qwen3:8b")
        self.assertTrue(out["brain"]["residency_end"]["ok"])
        self.assertTrue(out["brain"]["residency_end"]["tts_ok"])
        self.assertEqual(out["residency_tts_ok"], True)
        self.assertEqual(f.ollama.unload_calls, ["qwen3:8b"])
        self.assertEqual(f.res.snapshot()["tts"]["state"], "reserved")

    def test_runtime_chat_uses_gateway_model_hint_from_chat_model(self):
        # A chat resolver/hint (e.g. gateway model switch) controls both begin and end.
        f = Fixture(loaded_qwen())
        env = build_env(
            provider=StubBrain(result=None),
            chat_handler=lambda u, c: (200, {"ok": True, "reply": "Hallo", "model": "qwen3:8b"}),
        )
        env.runtime._residency = f.res
        env.runtime._chat_model = lambda: "qwen3:8b"
        out = env.runtime.run_turn(env.ctx, JOKE_Q, voice_output=True)
        self.assertEqual(out["status"], "completed", out)
        self.assertEqual(out["brain"]["residency"]["model"], "qwen3:8b")
        self.assertEqual(f.ollama.unload_calls, ["qwen3:8b"])

    def test_runtime_denied_residency_returns_honest_error_and_starts_no_chat(self):
        f = Fixture([{"name": "foreign:1", "size_mb": 7000.0, "vram_mb": 7000.0, "gpu_pct": 100.0}])
        calls = []

        def chat(utterance, context):
            calls.append(utterance)
            return 200, {"ok": True, "reply": "darf nicht passieren"}

        env = build_env(provider=StubBrain(result=None), chat_handler=chat)
        env.runtime._residency = f.res
        out = env.runtime.run_turn(env.ctx, JOKE_Q, voice_output=False)
        self.assertEqual(out["status"], "failed")
        self.assertEqual(out["error_code"], "resource_vram_insufficient")
        self.assertFalse(out["executed"])
        self.assertEqual(calls, [])
        self.assertEqual(env.runtime.inference_gate.active_workers, 0)
        self.assertEqual(out["brain"]["residency"]["granted"], False)
        self.assertIn("VRAM", out["text"])

    def test_guarded_call_end_hook_runs_after_worker_and_before_gate_release_on_cancel(self):
        env = build_env(provider=StubBrain(result=None), chat_handler=lambda u, c: (200, {"ok": True, "reply": "x"}))
        runtime = env.runtime
        entered, release = threading.Event(), threading.Event()
        events = []

        def slow():
            entered.set()
            release.wait(2.0)
            events.append("fn_end")
            return "late"

        def end_res(state):
            events.append("end_res")
            events.append(("gate_inside_end", runtime.inference_gate.active_workers))

        cancel = threading.Event()
        box = {}

        def run():
            try:
                box["value"] = runtime._guarded_call(
                    slow,
                    cancel_event=cancel,
                    deadline_mono=time.monotonic() + 5.0,
                    label="cancel-test",
                    begin_residency=lambda: {"granted": True},
                    end_residency=end_res,
                )
            except BaseException as exc:  # noqa: BLE001
                box["error"] = exc

        t = threading.Thread(target=run, daemon=True)
        t.start()
        self.assertTrue(entered.wait(1.0))
        cancel.set()
        t.join(1.0)
        self.assertEqual(type(box.get("error")).__name__, "_TurnCancelled")
        self.assertEqual(events, [])
        self.assertEqual(runtime.inference_gate.active_workers, 1)
        release.set()
        deadline = time.monotonic() + 2.0
        while runtime.inference_gate.active_workers and time.monotonic() < deadline:
            time.sleep(0.01)
        self.assertEqual(runtime.inference_gate.active_workers, 0)
        self.assertEqual(events[:2], ["fn_end", "end_res"])
        self.assertEqual(events[2], ("gate_inside_end", 1))

    def test_runtime_brain_action_tts_reservation_and_brain_fallback_cancel(self):
        # Brain path succeeds and reserves TTS for voice output.
        f = Fixture()
        env = build_env(
            provider=StubBrain(result={"schema": "vortek.action-proposal.v1", "document_type": "action_proposal", "proposal_id": "prp_x", "intent": "cpu_load", "action_id": "system.read_status", "action_version": "0.1.0", "parameters": {}}),
            chat_handler=lambda u, c: (200, {"ok": True, "reply": "x"}),
        )
        env.runtime._residency = f.res
        out = env.runtime.run_turn(env.ctx, "Wie warm ist das Ding?", voice_output=True)
        self.assertIn(out["status"], ("completed", "rejected", "failed"))
        # Regardless of CA04 validation, the inference completed and the end hook ran.
        self.assertEqual(f.res.snapshot()["llm"]["active_count"], 0)

        # Brain returns None -> chat fallback must cancel any pending TTS reservation.
        g = Fixture()
        env2 = build_env(
            provider=StubBrain(result=None),
            chat_handler=lambda u, c: (200, {"ok": True, "reply": "Chat-Antwort"}),
        )
        env2.runtime._residency = g.res
        out2 = env2.runtime.run_turn(env2.ctx, "Wie warm ist das Ding?", voice_output=True)
        self.assertEqual(out2["status"], "completed", out2)
        # Chat path ran and reserved TTS once; no stuck reservation from brain.
        self.assertEqual(g.res.snapshot()["tts"]["state"], "reserved")
        self.assertNotEqual(out2["route"], "local_brain")


class TestReviewFindings(unittest.TestCase):
    def test_foreign_ollama_model_is_not_counted_as_owned(self):
        f = Fixture(
            [
                {"name": "qwen3:8b", "size_mb": Q3_VRAM, "vram_mb": Q3_VRAM, "gpu_pct": 100.0},
                {"name": "foreign:7b", "size_mb": 1000.0, "vram_mb": 1000.0, "gpu_pct": 100.0},
            ]
        )
        self.assertTrue(f.res.begin_inference("t1", model="qwen3:8b")["granted"])
        b = f.res.vram_budget()
        self.assertEqual(b["owned_ollama_vram_mb"], Q3_VRAM)
        self.assertEqual(b["non_ollama_used_mb"], BASELINE_USED + 1000)
        # local 10240 - non_ollama 2671 - reserve 1024
        self.assertEqual(b["dynamic_capacity_mb"], TOTAL_VRAM - (BASELINE_USED + 1000) - 1024)
        self.assertEqual(b["reclaimable_ollama_mb"], Q3_VRAM)
        self.assertEqual(b["free_mb"], TOTAL_VRAM - BASELINE_USED - Q3_VRAM - 1000)

    def test_broken_or_garbage_tts_port_does_not_crash_or_lie(self):
        class BrokenPort:
            def unload(self, reason):
                raise RuntimeError("port broken")

        class GarbagePort:
            def unload(self, reason):
                return "garbage-not-a-dict"

        for port_obj in (BrokenPort(), GarbagePort()):
            with self.subTest(port=type(port_obj).__name__):
                f = Fixture(port=False, real_tts_port=port_obj)
                self.assertTrue(f.res.ensure_tts_vram()["ok"])
                f.tts_mb = TTS_17_VRAM
                f.res.note_tts_event(playback_event("started"))
                f.res.note_tts_event(playback_event("ended"))
                denied = f.res.begin_inference("t1")
                self.assertFalse(denied["granted"])
                self.assertEqual(denied["error"], "tts_resident_no_unload_interface")
                snap = f.res.snapshot()
                self.assertEqual(snap["tts"]["state"], "idle_resident")
                decisions = [d["decision"] for d in snap["decisions"]]
                self.assertIn("tts_unload_unavailable", decisions)

    def test_cancel_during_ollama_unload_skips_tts_reservation(self):
        f = Fixture(loaded_qwen())
        entered, release = threading.Event(), threading.Event()
        orig_unload = f.ollama.unload_model

        def blocking_unload(model):
            entered.set()
            release.wait(2.0)
            return orig_unload(model)

        f.ollama.unload_model = blocking_unload
        self.assertTrue(f.res.begin_inference("t1", voice_output=True)["granted"])
        cancel = threading.Event()
        box = {}

        def run_end():
            box["r"] = f.res.end_inference("t1", expect_tts=True, cancel_event=cancel)

        t = threading.Thread(target=run_end, daemon=True)
        t.start()
        self.assertTrue(entered.wait(1.0))
        cancel.set()
        release.set()
        t.join(2.0)
        self.assertFalse(t.is_alive())
        self.assertFalse(box["r"]["ok"])
        self.assertEqual(box["r"]["error"], "cancelled")
        snap = f.res.snapshot()
        self.assertEqual(snap["tts"]["state"], "unloaded")
        self.assertFalse(snap["tts"]["lease_present"])
        self.assertEqual(f.rc.active_leases(), [])
        decisions = [d["decision"] for d in snap["decisions"]]
        self.assertIn("tts_reservation_cancelled", decisions)

    def test_cancel_during_tts_port_unload_in_begin_inference(self):
        f = Fixture()
        self.assertTrue(f.res.ensure_tts_vram()["ok"])
        f.tts_mb = TTS_17_VRAM
        f.res.note_tts_event(playback_event("started"))
        f.res.note_tts_event(playback_event("ended"))
        entered, release = threading.Event(), threading.Event()

        def blocking_unload(reason):
            entered.set()
            release.wait(2.0)
            f.tts_mb = 0
            return {"ok": True, "supported": True, "reason": reason}

        f.port.unload = blocking_unload
        cancel = threading.Event()
        box = {}
        t = threading.Thread(
            target=lambda: box.update(r=f.res.begin_inference("t1", cancel_event=cancel)), daemon=True
        )
        t.start()
        self.assertTrue(entered.wait(1.0))
        cancel.set()
        release.set()
        t.join(2.0)
        self.assertFalse(t.is_alive())
        self.assertFalse(box["r"]["granted"])
        self.assertEqual(box["r"]["error"], "user_cancel")
        self.assertEqual(f.rc.active_leases(), [])
        self.assertEqual(f.res.snapshot()["llm"]["active_count"], 0)

    def test_late_voice_events_with_old_turn_id_are_ignored(self):
        f = Fixture()
        self.assertTrue(f.res.ensure_tts_vram(voice_turn_id="new-turn")["ok"])
        # Late ended/barge-in of an old turn must not release the new reservation.
        f.res.note_tts_event(playback_event("ended", turn_id="old-turn"))
        self.assertEqual(f.res.snapshot()["tts"]["state"], "reserved")
        self.assertTrue(f.res.snapshot()["tts"]["lease_present"])
        f.res.note_tts_event(barge_event("detected", turn_id="old-turn"))
        self.assertEqual(f.res.snapshot()["tts"]["state"], "reserved")
        self.assertTrue(f.res.snapshot()["tts"]["lease_present"])

        f.res.note_tts_event(playback_event("started", turn_id="new-turn"))
        self.assertEqual(f.res.snapshot()["tts"]["state"], "active")
        self.assertEqual(f.res.snapshot()["tts"]["voice_turn_id"], "new-turn")
        # Old ended/cancelled/turn events cannot end the active new turn.
        f.res.note_tts_event(playback_event("ended", turn_id="old-turn"))
        f.res.note_tts_event(playback_event("cancelled", turn_id="old-turn"))
        self.assertEqual(f.res.snapshot()["tts"]["state"], "active")
        self.assertTrue(f.res.snapshot()["tts"]["lease_present"])
        f.res.note_tts_event(playback_event("ended", turn_id="new-turn"))
        snap = f.res.snapshot()["tts"]
        self.assertEqual(snap["state"], "idle_resident")
        self.assertFalse(snap["lease_present"])
        self.assertEqual(f.rc.active_leases(), [])

    def test_lock_inversion_gaming_unload_hook_outside_rc_lock_and_no_deadlock(self):
        f = Fixture(loaded_qwen())
        hook_locks = []
        real_hook = f.res.on_external_ollama_unload

        def wrapped_hook():
            acquired = f.rc._lock.acquire(blocking=False)
            if acquired:
                f.rc._lock.release()
            hook_locks.append(acquired)
            real_hook()

        f.res.on_external_ollama_unload = wrapped_hook
        with mock.patch("evolution_platform.resource_coordinator.time.sleep"):
            f.rc.enter_gaming()
        self.assertEqual(hook_locks, [True])  # RC lock not held during hook
        f.ollama.loaded = [
            {"name": "qwen3:8b", "size_mb": Q3_VRAM, "vram_mb": Q3_VRAM, "gpu_pct": 100.0}
        ]
        with mock.patch("evolution_platform.resource_coordinator.time.sleep"):
            f.rc.unload_local_models()
        self.assertEqual(hook_locks, [True, True])

        # Concurrent gaming/unload vs running turn/residency path must finish.
        g = Fixture(loaded_qwen())
        barrier = threading.Barrier(2)
        results = {}

        def gaming_thread():
            barrier.wait(timeout=2)
            results["gaming"] = g.rc.enter_gaming()

        def turn_thread():
            barrier.wait(timeout=2)
            for i in range(5):
                d = g.res.begin_inference(f"c{i}", model="qwen3:8b")
                if d.get("granted"):
                    g.res.end_inference(f"c{i}", expect_tts=True)
            results["turn"] = True

        with mock.patch("evolution_platform.resource_coordinator.time.sleep"):
            t1 = threading.Thread(target=gaming_thread, daemon=True)
            t2 = threading.Thread(target=turn_thread, daemon=True)
            t1.start()
            t2.start()
            t1.join(3.0)
            t2.join(3.0)
        self.assertFalse(t1.is_alive())
        self.assertFalse(t2.is_alive())
        self.assertIn("gaming", results)
        self.assertTrue(results.get("turn"))

    def test_snapshot_redacts_lease_ids_tokens_and_port_detail(self):
        class LeakyPort:
            fixture = None

            def unload(self, reason):
                if self.fixture is not None:
                    self.fixture.tts_mb = 0
                return {
                    "ok": True,
                    "supported": True,
                    "reason": reason,
                    "detail": {"token": "LEAKME", "api_key": "SECRETKEY"},
                    "lease_id": "LEASELEAK",
                    "fencing_token": "FENCELEAK",
                }

        port = LeakyPort()
        f = Fixture(port=False, real_tts_port=port)
        port.fixture = f
        self.assertTrue(f.res.ensure_tts_vram()["ok"])
        f.tts_mb = TTS_17_VRAM
        f.res.note_tts_event(playback_event("started"))
        f.res.note_tts_event(playback_event("ended"))
        admitted = f.res.begin_inference("t1", voice_output=True)
        self.assertTrue(admitted["granted"], admitted)
        blob = json.dumps(f.res.snapshot(), sort_keys=True)
        for secret in ("LEAKME", "SECRETKEY", "LEASELEAK", "FENCELEAK", "lease_id", "fencing_token", "lease-"):
            self.assertNotIn(secret, blob)

    def test_brain_action_uses_provider_model_and_tts_prepare_only_after_result(self):
        proposal = {
            "schema": "vortek.action-proposal.v1",
            "document_type": "action_proposal",
            "proposal_id": "prp_review",
            "intent": "cpu_load",
            "action_id": "system.read_status",
            "action_version": "0.1.0",
            "parameters": {},
        }
        # Brain model ferrum-qwen:4b is loaded and admitted (not qwen3:8b).
        f = Fixture(
            [{"name": "ferrum-qwen:4b", "size_mb": 3500.0, "vram_mb": 3500.0, "gpu_pct": 100.0}]
        )
        env = build_env(provider=StubBrain(result=proposal), chat_handler=lambda u, c: (200, {"ok": True, "reply": "x"}))
        env.runtime._residency = f.res
        out = env.runtime.run_turn(env.ctx, "Wie warm ist das Ding?", voice_output=True)
        self.assertEqual(out["route"], "local_brain")
        self.assertEqual(out["brain"]["residency"]["model"], "ferrum-qwen:4b")
        self.assertEqual(out["residency_tts_ok"], True)
        self.assertEqual(f.res.snapshot()["tts"]["state"], "reserved")
        self.assertEqual(f.ollama.unload_calls, [])

        # When TTS needs the VRAM, the brain's own loaded model is unloaded.
        p = ResidencyPolicy(safety_reserve_mb=2048)
        g = Fixture(
            [{"name": "ferrum-qwen:4b", "size_mb": 3500.0, "vram_mb": 3500.0, "gpu_pct": 100.0}],
            policy=p,
        )
        env2 = build_env(provider=StubBrain(result=proposal), chat_handler=lambda u, c: (200, {"ok": True, "reply": "x"}))
        env2.runtime._residency = g.res
        out2 = env2.runtime.run_turn(env2.ctx, "Wie warm ist das Ding?", voice_output=True)
        self.assertEqual(out2["route"], "local_brain")
        self.assertEqual(out2["residency_tts_ok"], True)
        self.assertEqual(g.ollama.unload_calls, ["ferrum-qwen:4b"])
        decisions = [d["decision"] for d in g.res.snapshot()["decisions"]]
        self.assertIn("ollama_unload_for_tts", decisions)

    def test_brain_fallback_to_chat_does_not_unload_or_reserve_in_brain_phase(self):
        policy = ResidencyPolicy(safety_reserve_mb=2048)
        f = Fixture(loaded_qwen(), policy=policy)
        provider = StubBrain(result=None)
        provider.model = "qwen3:8b"  # brain + chat fallback use the same model
        env = build_env(
            provider=provider,
            chat_handler=lambda u, c: (200, {"ok": True, "reply": "Chat-Antwort", "model": "qwen3:8b"}),
        )
        env.runtime._residency = f.res
        out = env.runtime.run_turn(env.ctx, JOKE_Q, voice_output=True)
        self.assertEqual(out["status"], "completed", out)
        self.assertNotEqual(out["route"], "local_brain")
        decisions = f.res.snapshot()["decisions"]
        names = [d["decision"] for d in decisions]
        self.assertGreaterEqual(names.count("llm_inference_admitted"), 1)
        # Only the chat path's confirmed end unloads/reduces for TTS; no brain
        # fallback cancellation churn.
        self.assertEqual(f.ollama.unload_calls, ["qwen3:8b"])
        self.assertEqual(names.count("ollama_unload_for_tts"), 1)
        self.assertEqual(names.count("tts_reservation_granted"), 1)
        self.assertFalse(
            any(d.get("reason") == "brain_fallback_to_chat" for d in decisions)
        )
        self.assertEqual(f.res.snapshot()["tts"]["state"], "reserved")

    def test_runtime_tts_refusal_is_visible_at_top_level(self):
        # Brain model ferrum-qwen:4b (3500) + foreign 4000: brain admits, then
        # TTS still does not fit after inference (usable 3545 < 3600) and must be
        # visible top-level without silent fallback.
        f = Fixture(
            [{"name": "foreign:1", "size_mb": 4000.0, "vram_mb": 4000.0, "gpu_pct": 100.0}]
        )
        proposal = {
            "schema": "vortek.action-proposal.v1",
            "document_type": "action_proposal",
            "proposal_id": "prp_tts_refusal",
            "intent": "cpu_load",
            "action_id": "system.read_status",
            "action_version": "0.1.0",
            "parameters": {},
        }
        env = build_env(
            provider=StubBrain(result=proposal),
            chat_handler=lambda u, c: (200, {"ok": True, "reply": "x", "model": "qwen3:8b"}),
        )
        env.runtime._residency = f.res
        out = env.runtime.run_turn(env.ctx, "Wie warm ist das Ding?", voice_output=True)
        self.assertEqual(out["route"], "local_brain")
        self.assertIs(out["residency_tts_ok"], False)
        self.assertEqual(out["residency_error"], "tts_vram_insufficient_no_silent_voice_fallback")
        self.assertEqual(out["residency_end"]["tts_ok"], False)
        self.assertEqual(f.res.snapshot()["tts"]["state"], "unloaded")
        self.assertEqual([m["name"] for m in f.ollama.loaded], ["foreign:1"])

    def test_timeout_abort_event_is_set_before_end_hook_and_prevents_tts_prepare(self):
        env = build_env(provider=StubBrain(result=None), chat_handler=lambda u, c: (200, {"ok": True, "reply": "x"}))
        runtime = env.runtime
        entered, release = threading.Event(), threading.Event()
        events = []

        def slow():
            entered.set()
            release.wait(2.0)
            return "late"

        abort = threading.Event()

        def end_res(state):
            events.append(("abort_at_end", abort.is_set()))

        box = {}

        def run():
            try:
                runtime._guarded_call(
                    slow,
                    cancel_event=None,
                    deadline_mono=time.monotonic() + 0.05,
                    label="timeout-review",
                    abort_event=abort,
                    begin_residency=lambda: {"granted": True},
                    end_residency=end_res,
                )
            except BaseException as exc:  # noqa: BLE001
                box["error"] = exc

        t = threading.Thread(target=run, daemon=True)
        t.start()
        self.assertTrue(entered.wait(1.0))
        t.join(1.0)
        self.assertEqual(type(box.get("error")).__name__, "_TurnTimeout")
        self.assertTrue(abort.is_set())  # set before raising, not in except later
        self.assertEqual(runtime.inference_gate.active_workers, 1)
        release.set()
        deadline = time.monotonic() + 2.0
        while runtime.inference_gate.active_workers and time.monotonic() < deadline:
            time.sleep(0.01)
        self.assertEqual(runtime.inference_gate.active_workers, 0)
        self.assertEqual(events, [("abort_at_end", True)])

    def test_tts_prepare_never_unloads_while_another_inference_is_active(self):
        policy = ResidencyPolicy(safety_reserve_mb=2048)
        f = Fixture(loaded_qwen(), policy=policy)
        self.assertTrue(f.res.begin_inference("t1", model="qwen3:8b", voice_output=True)["granted"])
        denied = f.res.ensure_tts_vram(
            reason="brain_result_present", just_used_ollama="qwen3:8b"
        )
        self.assertFalse(denied["ok"])
        self.assertEqual(denied["error"], "inference_active")
        self.assertEqual(f.ollama.unload_calls, [])
        self.assertEqual([m["name"] for m in f.ollama.loaded], ["qwen3:8b"])
        decisions = [d["decision"] for d in f.res.snapshot()["decisions"]]
        self.assertIn("tts_prepare_denied_inference_active", decisions)
        # After the confirmed end, TTS preparation may unload the owned model.
        ended = f.res.end_inference("t1", model="qwen3:8b", expect_tts=True)
        self.assertTrue(ended["ok"])
        self.assertEqual(f.ollama.unload_calls, ["qwen3:8b"])
        self.assertEqual(f.res.snapshot()["tts"]["state"], "reserved")

    def test_ended_without_started_releases_reservation_instead_of_waiting_for_ttl(self):
        f = Fixture()
        self.assertTrue(f.res.ensure_tts_vram()["ok"])
        # Uncorrelated reservation: a foreign turn ID must not release it.
        out_foreign = f.res.note_tts_event(playback_event("ended", turn_id="foreign-turn"))
        self.assertEqual(out_foreign["decision"], "tts_playback_event_ignored_uncorrelated_turn")
        self.assertEqual(f.res.snapshot()["tts"]["state"], "reserved")
        self.assertTrue(f.res.snapshot()["tts"]["lease_present"])
        # An ended without any turn ID can be accepted for an uncorrelated reservation.
        no_turn = {"proto": "ferrum.voice.v1", "type": "voice.playback", "data": {"phase": "ended"}}
        out = f.res.note_tts_event(no_turn)
        self.assertEqual(out["decision"], "tts_playback_released_without_started")
        snap = f.res.snapshot()["tts"]
        self.assertEqual(snap["state"], "idle_resident")
        self.assertFalse(snap["lease_present"])
        self.assertEqual(f.rc.active_leases(), [])

        # With an expected turn id, a mismatching old ended is ignored.
        g = Fixture()
        self.assertTrue(g.res.ensure_tts_vram(voice_turn_id="turn-new")["ok"])
        g.res.note_tts_event(playback_event("ended", turn_id="turn-old"))
        self.assertEqual(g.res.snapshot()["tts"]["state"], "reserved")
        self.assertTrue(g.res.snapshot()["tts"]["lease_present"])
        g.res.note_tts_event(playback_event("ended", turn_id="turn-new"))
        snap2 = g.res.snapshot()["tts"]
        self.assertEqual(snap2["state"], "idle_resident")
        self.assertFalse(snap2["lease_present"])
        self.assertEqual(g.rc.active_leases(), [])

    def test_explicit_cpu_inference_works_without_gpu_budget_or_unload(self):
        f = Fixture(
            [{"name": "foreign:1", "size_mb": 7000.0, "vram_mb": 7000.0, "gpu_pct": 100.0}]
        )
        admitted = f.res.begin_inference("cpu1", model="cpu", voice_output=True)
        self.assertTrue(admitted["granted"], admitted)
        self.assertEqual(admitted["model"], "cpu")
        self.assertEqual(admitted["required_mb"], 0)
        self.assertEqual(admitted["strategy"], "cpu")
        snap = f.res.snapshot()
        self.assertEqual(snap["llm"]["active_inferences"][0]["model"], "cpu")
        ended = f.res.end_inference("cpu1", model="cpu", expect_tts=False)
        self.assertTrue(ended["ok"])
        self.assertEqual(f.ollama.unload_calls, [])
        decisions = [d["decision"] for d in f.res.snapshot()["decisions"]]
        self.assertIn("llm_inference_admitted_cpu", decisions)

    def test_runtime_timeout_worker_end_does_not_unload_or_reserve_tts(self):
        f = Fixture(loaded_qwen())
        entered, release = threading.Event(), threading.Event()

        def slow_chat(utterance, context):
            entered.set()
            release.wait(2.0)
            return 200, {"ok": True, "reply": "zu spaet"}

        env = build_env(
            provider=StubBrain(result=None),
            chat_handler=slow_chat,
            turn_budget_ms=150,
        )
        env.runtime._residency = f.res
        out = env.runtime.run_turn(env.ctx, JOKE_Q, voice_output=True)
        self.assertEqual(out["status"], "cancelled")
        self.assertEqual(out["error_code"], "conversation_timeout")
        self.assertTrue(entered.wait(1.0))
        self.assertEqual(env.runtime.inference_gate.active_workers, 1)
        release.set()
        deadline = time.monotonic() + 2.0
        while env.runtime.inference_gate.active_workers and time.monotonic() < deadline:
            time.sleep(0.01)
        self.assertEqual(env.runtime.inference_gate.active_workers, 0)
        self.assertEqual(f.ollama.unload_calls, [])
        self.assertEqual(f.res.snapshot()["tts"]["state"], "unloaded")


class TestServerVoiceEventsAndDiagnostics(unittest.TestCase):
    def setUp(self):
        self._env_patch = mock.patch.dict(os.environ, {"VORTEK_INTEGRITY_MODE": "development_unsigned"})
        self._env_patch.start()
        self.addCleanup(self._env_patch.stop)
        self.f = Fixture()
        self.rt = UnifiedRuntimeManager(
            resource_coordinator=self.f.rc,
            gateway_port=1,
            voice_port=1,
            process_probe=lambda: [],
            port_probe=lambda: [],
            j04_probe=lambda: {"settings_found": False, "fresh": False, "age_ms": None, "signed_j04sig2": False, "error": "offline"},
        )
        self.server, self.token = create_platform_server(
            port=0,
            auth_token="residency-test-token",
            resource_coordinator=self.f.rc,
            runtime_manager=self.rt,
        )
        self.port = self.server.server_port
        self.thread = threading.Thread(
            target=self.server.serve_forever, kwargs={"poll_interval": 0.1}, daemon=True
        )
        self.thread.start()

    def tearDown(self):
        self.server.shutdown()
        self.server.server_close()
        self.thread.join(timeout=2.0)

    def _req(self, method, path, headers=None, body=None):
        conn = http.client.HTTPConnection("127.0.0.1", self.port, timeout=5)
        hdrs = {"Host": f"127.0.0.1:{self.port}"}
        if headers:
            hdrs.update(headers)
        raw = None
        if body is not None:
            raw = json.dumps(body).encode("utf-8")
            hdrs["Content-Type"] = "application/json"
        conn.request(method, path, body=raw, headers=hdrs)
        resp = conn.getresponse()
        data = resp.read().decode("utf-8", errors="replace")
        conn.close()
        return resp.status, data

    def test_residency_endpoint_is_read_only_and_requires_auth(self):
        st, _ = self._req("GET", "/v1/platform/residency")
        self.assertEqual(st, 401)
        st, body = self._req(
            "GET", "/v1/platform/residency", headers={"Authorization": f"Bearer {self.token}"}
        )
        self.assertEqual(st, 200)
        snap = json.loads(body)
        self.assertEqual(snap["schema"], "vortek.gpu-residency.v1")
        self.assertEqual(snap["budget"]["total_mb"], TOTAL_VRAM)
        self.assertFalse(snap["invariants"]["cloud_auto_triggered"])
        # Read-only: no TTS state mutation from GET.
        self.assertEqual(snap["tts"]["state"], "unloaded")

        st2, body2 = self._req(
            "GET", "/v1/platform/resources", headers={"Authorization": f"Bearer {self.token}"}
        )
        self.assertEqual(st2, 200)
        resources = json.loads(body2)
        self.assertIn("residency", resources)
        self.assertEqual(resources["policy"]["vram_safety_reserve_mb"], 1024)

    def test_store_voice_events_update_tts_residency_and_keep_adapter_behavior(self):
        store = self.server.state_store
        self.assertIsNotNone(store.cognitive_runtime, store.action_init_error)
        self.assertIs(store.cognitive_runtime._residency, self.f.res)
        self.assertTrue(self.f.res.ensure_tts_vram()["ok"])
        self.assertEqual(self.f.res.snapshot()["tts"]["state"], "reserved")
        # Existing adapter returns None for unknown voice turn; residency still consumes lifecycle.
        self.assertIsNone(store.handle_voice_event(playback_event("started", turn_id="unknown")))
        self.assertEqual(self.f.res.snapshot()["tts"]["state"], "active")
        self.assertIsNone(store.handle_voice_event(barge_event("detected", turn_id="unknown")))
        self.assertEqual(self.f.res.snapshot()["tts"]["state"], "active")
        self.assertIsNone(store.handle_voice_event(playback_event("cancelled", turn_id="unknown")))
        self.assertEqual(self.f.res.snapshot()["tts"]["state"], "idle_resident")
        # Invalid envelope ignored by both.
        self.assertIsNone(store.handle_voice_event({"proto": "other", "type": "voice.playback", "data": {}}))

    def test_http_ask_route_uses_residency_and_preserves_offline_error_shape(self):
        auth = {"Authorization": f"Bearer {self.token}"}
        # Gaming P0: ask route must fail honestly (503, no demo fallback, no chat).
        st, body = self._req(
            "POST",
            "/v1/platform/operating-state",
            headers=auth,
            body={"power_profile": "gaming", "connectivity_mode": "hybrid"},
        )
        self.assertEqual(st, 200)
        st, body = self._req(
            "POST", "/v1/platform/ask", headers=auth, body={"prompt": "Hallo", "device_id": "windows-master-hud"}
        )
        self.assertEqual(st, 503)
        parsed = json.loads(body)
        self.assertFalse(parsed["demo_fallback"])
        self.assertIn("residency", parsed)
        self.assertEqual(parsed["error"], "gaming_zero_vram_priority")
        self.assertNotEqual(parsed["error"], "resource_vram_insufficient")

    def test_http_ask_real_vram_shortage_keeps_resource_vram_insufficient(self):
        auth = {"Authorization": f"Bearer {self.token}"}
        self.f.ollama.loaded = [
            {"name": "foreign:1", "size_mb": 7000.0, "vram_mb": 7000.0, "gpu_pct": 100.0}
        ]
        st, body = self._req(
            "POST", "/v1/platform/ask", headers=auth, body={"prompt": "Hallo", "device_id": "windows-master-hud"}
        )
        self.assertEqual(st, 503)
        parsed = json.loads(body)
        self.assertEqual(parsed["error"], "resource_vram_insufficient")
        self.assertEqual(parsed["demo_fallback"], False)
        self.assertEqual(parsed["residency"]["error"], "vram_insufficient")

    def test_chat_resolver_ignores_cloud_response_and_next_turn_unloads_local_model(self):
        import evolution_platform.server as server_mod

        store = self.server.state_store
        self.assertIsNotNone(store.cognitive_runtime, store.action_init_error)
        self.f.ollama.loaded = [
            {"name": "qwen3:8b", "size_mb": Q3_VRAM, "vram_mb": Q3_VRAM, "gpu_pct": 100.0}
        ]
        self.f.res._owned_ollama.discard("qwen3:8b")
        cloud_model = "nvidia_nim/nvidia/nemotron-3.5-lightning-30b-a3b"
        responses = [
            (200, {"data": {"text": "Cloud-Antwort", "model": cloud_model, "route": "cloud"}}, None),
            (200, {"data": {"text": "Lokale Antwort", "model": "qwen3:8b", "route": "local"}}, None),
        ]
        with mock.patch.dict(os.environ, {"FERRUM_GPU_MODEL": "", "VORTEK_GATEWAY_MODEL": ""}), mock.patch.object(
            server_mod, "_gateway_stream_ask", side_effect=responses
        ):
            env = build_env(
                provider=StubBrain(result=None),
                chat_handler=store._conversation_chat_handler,
            )
            env.runtime._residency = self.f.res
            env.runtime._chat_model = store._resolve_chat_model
            out1 = env.runtime.run_turn(env.ctx, JOKE_Q, voice_output=False)
            self.assertEqual(out1["status"], "completed", out1)
            self.assertEqual(out1["conversation"]["model"], cloud_model)
            # Cloud model is not cached and cannot poison local residency.
            self.assertIsNone(store._chat_residency_model)
            self.assertEqual(store._resolve_chat_model(), "qwen3:8b")
            self.assertEqual(self.f.ollama.unload_calls, [])

            out2 = env.runtime.run_turn(env.ctx, JOKE_Q, voice_output=True)
            self.assertEqual(out2["status"], "completed", out2)
            self.assertEqual(out2["brain"]["residency"]["model"], "qwen3:8b")
            self.assertEqual(self.f.ollama.unload_calls, ["qwen3:8b"])
            self.assertEqual(self.f.res.snapshot()["tts"]["state"], "reserved")

    def test_chat_model_switch_is_refreshed_before_first_turn(self):
        import evolution_platform.server as server_mod

        store = self.server.state_store
        self.rt.gateway_port = 19987
        self.f.ollama.loaded = [
            {"name": "gemma2:9b", "size_mb": 6800.0, "vram_mb": 6800.0, "gpu_pct": 100.0}
        ]
        with mock.patch.object(
            server_mod, "_gateway_status_fields", return_value={"model": "gemma2:9b"}
        ), mock.patch.object(
            server_mod,
            "_gateway_stream_ask",
            return_value=(
                200,
                {"data": {"text": "Gemma-Antwort", "model": "gemma2:9b", "route": "local"}},
                None,
            ),
        ):
            self.assertEqual(store._resolve_chat_model(), "gemma2:9b")
            self.assertEqual(store._chat_residency_model, "gemma2:9b")
            env = build_env(
                provider=StubBrain(result=None),
                chat_handler=store._conversation_chat_handler,
            )
            env.runtime._residency = self.f.res
            env.runtime._chat_model = store._resolve_chat_model
            out = env.runtime.run_turn(env.ctx, JOKE_Q, voice_output=True)
            self.assertEqual(out["status"], "completed", out)
            self.assertEqual(out["brain"]["residency"]["model"], "gemma2:9b")
            self.assertEqual(self.f.ollama.unload_calls, ["gemma2:9b"])
            self.assertEqual(self.f.res.snapshot()["tts"]["state"], "reserved")

    def test_chat_cpu_model_runs_locally_and_reserves_tts(self):
        import evolution_platform.server as server_mod

        store = self.server.state_store
        store._chat_residency_model = None
        with mock.patch.dict(os.environ, {"FERRUM_GPU_MODEL": "cpu", "VORTEK_GATEWAY_MODEL": ""}), mock.patch.object(
            server_mod,
            "_gateway_stream_ask",
            return_value=(
                200,
                {"data": {"text": "CPU-Antwort", "model": "cpu", "route": "local_cpu"}},
                None,
            ),
        ):
            self.assertEqual(store._resolve_chat_model(), "cpu")
            env = build_env(
                provider=StubBrain(result=None),
                chat_handler=store._conversation_chat_handler,
            )
            env.runtime._residency = self.f.res
            env.runtime._chat_model = store._resolve_chat_model
            out = env.runtime.run_turn(env.ctx, JOKE_Q, voice_output=True)
            self.assertEqual(out["status"], "completed", out)
            self.assertEqual(out["brain"]["residency"]["model"], "cpu")
            self.assertEqual(out["brain"]["residency"]["strategy"], "cpu")
            self.assertEqual(self.f.ollama.unload_calls, [])
            self.assertEqual(self.f.res.snapshot()["tts"]["state"], "reserved")
            self.assertEqual(store._chat_residency_model, "cpu")

    def test_http_ask_reports_tts_playback_active_as_its_own_reason(self):
        auth = {"Authorization": f"Bearer {self.token}"}
        self.assertTrue(self.f.res.ensure_tts_vram()["ok"])
        st, body = self._req(
            "POST", "/v1/platform/ask", headers=auth, body={"prompt": "Hallo", "device_id": "windows-master-hud"}
        )
        self.assertEqual(st, 503)
        parsed = json.loads(body)
        self.assertEqual(parsed["error"], "tts_playback_active")
        self.assertEqual(parsed["detail"], "tts_playback_active")
        self.assertFalse(parsed["demo_fallback"])
        self.assertEqual(parsed["residency"]["error"], "tts_playback_active")


class TestResidentModelAccounting(unittest.TestCase):
    """One formula for budget and lease: free - reserve + resident >= required.
    23.12.2026: the budget clamped `free - reserve` at zero, passed, skipped the TTS
    unload, and the lease check then denied the same request for good."""

    def turn(self, free_mb, *, loaded=True, port=True):
        llm = Q3_VRAM if loaded else 0
        f = Fixture(loaded_qwen() if loaded else None, tts_mb=TOTAL_VRAM - BASELINE_USED - llm - free_mb, port=port)
        f.res._tts.update({"state": "idle_resident", "resident": True, "model": "qwen3-tts-1.7b"})
        return f, f.res.begin_inference("t", "qwen3:8b")

    def test_budget_and_lease_never_disagree(self):
        reserve = ResidencyPolicy().safety_reserve_mb
        self.assertEqual(reserve, 1024, "the safety reserve is not reduced")
        for free in (0, 400, 900, reserve - 1, reserve, reserve + 1, 2000):
            with self.subTest(free=free):
                f, decision = self.turn(free)
                self.assertTrue(decision["granted"], decision)
                expected = [] if free >= reserve else ["llm_needs_vram"]
                self.assertEqual(f.port.unload_calls, expected)

    def test_without_unload_interface_the_shortage_is_reported_by_the_budget(self):
        f, decision = self.turn(900, port=False)
        self.assertFalse(decision["granted"], decision)
        reasons = [d.get("reason") for d in f.res.snapshot()["decisions"]]
        self.assertFalse([r for r in reasons if str(r).startswith("insufficient_vram_free")], reasons)

    def test_loading_a_model_needs_the_same_reserve(self):
        f, _ = self.turn(Q3_VRAM + 900, loaded=False)
        self.assertEqual(f.port.unload_calls, ["llm_needs_vram"])


class TestVoiceStatusContract(unittest.TestCase):
    """docs/voice-residency-status.md"""

    def status(self, payload):
        class Response:
            def __enter__(self):
                return self

            def __exit__(self, *args):
                return False

            def read(self, *_):
                return json.dumps(payload).encode("utf-8")

        with mock.patch("urllib.request.urlopen", return_value=Response()):
            return HttpVoiceTtsPort("http://127.0.0.1:1", "t").playback_status()

    def test_flags_report_tts_activity_and_a_running_turn_still_blocks_recovery(self):
        for busy, playing in ((False, False), (True, False), (False, True), (True, True)):
            with self.subTest(busy=busy, playing=playing):
                got = self.status({"state": "idle", "tts_busy": busy, "playback_active": playing})
                self.assertEqual((got["active"], got["tts_busy"], got["playback_active"]), (busy or playing, busy, playing))
        thinking = self.status({"state": "thinking", "turn_id": "t1", "tts_busy": False, "playback_active": False})
        self.assertEqual((thinking["active"], thinking["tts_busy"], thinking["playback_active"]), (True, False, False))

    def test_status_without_both_flags_is_unavailable(self):
        for extra in ({}, {"tts_busy": False}, {"playback_active": False}, {"tts_busy": "no", "playback_active": False}):
            with self.subTest(extra=extra):
                self.assertFalse(self.status({"state": "idle", **extra})["available"])


class TestPlatformDefaultModel(unittest.TestCase):
    def test_serve_admits_text_requests_for_the_configured_model(self):
        # 23.12.2026 live: every text request was admitted as qwen3:8b while ferrum-qwen:4b ran.
        with mock.patch.dict(os.environ, {"VORTEK_LOCAL_MODEL": "ferrum-qwen:4b"}):
            server, _ = create_platform_server(port=0)
        self.addCleanup(server.server_close)
        self.addCleanup(server.state_store.close_lifecycle)
        self.assertEqual(server.state_store.rc.default_gpu_model, "ferrum-qwen:4b")

    def test_an_uncatalogued_model_keeps_the_previous_budget_default(self):
        with mock.patch.dict(os.environ, {"VORTEK_LOCAL_MODEL": "fake:1b"}):
            server, _ = create_platform_server(port=0)
        self.addCleanup(server.server_close)
        self.addCleanup(server.state_store.close_lifecycle)
        self.assertEqual(server.state_store.rc.default_gpu_model, "qwen3:8b")


class TestRd03ProfileAwareTtsAdmission(unittest.TestCase):
    """RD03: profile-dependent TTS budget, unknown profile conservative, no lease double count."""

    def test_profile_budgets_and_conservative_unknown(self):
        self.assertEqual(ResidencyPolicy().tts_admission_budget_mb("qwen3-tts-1.7b"), 4000)
        p_win = ResidencyPolicy.from_env({"VORTEK_VRAM_TTS_DECODER_PROFILE": "windowed"})
        self.assertEqual(p_win.tts_decoder_profile, "windowed")
        self.assertEqual(p_win.tts_admission_budget_mb("qwen3-tts-1.7b"), 2600)
        self.assertEqual(p_win.safety_reserve_mb, 1024)
        p_alias = ResidencyPolicy.from_env({"VORTEK_VRAM_TTS_DECODER_PROFILE": "cuda_perf+windowed"})
        self.assertEqual(p_alias.tts_admission_budget_mb("qwen3-tts-1.7b"), 2600)
        p_base = ResidencyPolicy.from_env({"VORTEK_VRAM_TTS_DECODER_PROFILE": "cuda_perf"})
        self.assertEqual(p_base.tts_admission_budget_mb("qwen3-tts-1.7b"), 4000)
        # An unrecognized profile never gets the smaller windowed budget.
        p_unknown = ResidencyPolicy.from_env({"VORTEK_VRAM_TTS_DECODER_PROFILE": "some-future-decoder"})
        self.assertEqual(p_unknown.tts_decoder_profile, "unknown")
        self.assertEqual(p_unknown.tts_decoder_profile_raw, "some-future-decoder")
        self.assertEqual(p_unknown.tts_admission_budget_mb("qwen3-tts-1.7b"), 4000)
        # Other TTS models keep their catalog value; unknown model stays None.
        self.assertEqual(p_win.tts_admission_budget_mb("qwen3-tts-0.6b"), 2200)
        self.assertIsNone(p_win.tts_admission_budget_mb("does-not-exist"))

    def test_windowed_avoided_llm_unload_at_measured_t1_shortage(self):
        # Measured windowed T01: free 4616 -> usable 3592 (8 MiB below the old 3600 catalog).
        f = Fixture(loaded_qwen(), tts_mb=0,
                    policy=ResidencyPolicy.from_env({"VORTEK_VRAM_TTS_DECODER_PROFILE": "windowed"}))
        f.tts_mb = TOTAL_VRAM - 4616 - int(Q3_VRAM) - BASELINE_USED
        self.assertEqual(f.res.vram_budget()["free_mb"], 4616)
        res = f.res.ensure_tts_vram(just_used_ollama="qwen3:8b")
        self.assertTrue(res["ok"], res)
        self.assertEqual(f.res.snapshot()["tts"]["required_mb"], 2600)
        self.assertEqual(f.ollama.unload_calls, [])
        decisions = [d["decision"] for d in f.res.snapshot()["decisions"]]
        self.assertIn("tts_no_unload_needed", decisions)
        self.assertNotIn("ollama_unload_for_tts", decisions)
        self.assertEqual(f.res.snapshot()["policy"]["tts_decoder_profile"], "windowed")

    def test_baseline_profile_unloads_ollama_at_same_measured_free(self):
        f = Fixture(loaded_qwen(), tts_mb=0)
        f.res._owned_ollama.add("qwen3:8b")
        f.tts_mb = TOTAL_VRAM - 4616 - int(Q3_VRAM) - BASELINE_USED
        res = f.res.ensure_tts_vram(just_used_ollama="qwen3:8b")
        self.assertTrue(res["ok"], res)
        self.assertEqual(f.res.snapshot()["tts"]["required_mb"], 4000)
        self.assertEqual(f.ollama.unload_calls, ["qwen3:8b"])

    def test_unknown_profile_behaves_like_conservative_baseline(self):
        f = Fixture(loaded_qwen(), tts_mb=0,
                    policy=ResidencyPolicy.from_env({"VORTEK_VRAM_TTS_DECODER_PROFILE": "bogus"}))
        f.res._owned_ollama.add("qwen3:8b")
        f.tts_mb = TOTAL_VRAM - 4616 - int(Q3_VRAM) - BASELINE_USED
        res = f.res.ensure_tts_vram(just_used_ollama="qwen3:8b")
        self.assertTrue(res["ok"], res)
        self.assertEqual(f.res.snapshot()["tts"]["required_mb"], 4000)
        self.assertEqual(f.ollama.unload_calls, ["qwen3:8b"])

    def test_windowed_coresident_llm_stays_admitted_with_reserve_and_no_tts_unload(self):
        # Measured windowed steady state: free 2250, LLM 3132 loaded, TTS idle_resident.
        llm = [{"name": "qwen3:8b", "size_mb": Q3_VRAM, "vram_mb": 3132.0, "gpu_pct": 100.0}]
        f = Fixture(llm, tts_mb=0,
                    policy=ResidencyPolicy.from_env({"VORTEK_VRAM_TTS_DECODER_PROFILE": "windowed"}))
        f.res._tts.update({"state": "idle_resident", "resident": True, "model": "qwen3-tts-1.7b",
                           "required_mb": 2600})
        f.tts_mb = TOTAL_VRAM - 2250 - 3132 - BASELINE_USED
        admitted = f.res.begin_inference("t1", "qwen3:8b")
        self.assertTrue(admitted["granted"], admitted)
        self.assertEqual(admitted["required_mb"], 3132)
        self.assertEqual(f.port.unload_calls, [])
        self.assertEqual(f.res.vram_budget()["tts_resident_mb"], 2600)

    def test_baseline_below_reserve_unloads_tts_planned_llm_needs_vram(self):
        # Measured baseline T05/T11/T21: free 918-982 < 1024 reserve -> planned TTS unload.
        llm = [{"name": "qwen3:8b", "size_mb": Q3_VRAM, "vram_mb": 3132.0, "gpu_pct": 100.0}]
        f = Fixture(llm, tts_mb=0)
        f.res._tts.update({"state": "idle_resident", "resident": True, "model": "qwen3-tts-1.7b",
                           "required_mb": 4000})
        f.tts_mb = TOTAL_VRAM - 950 - 3132 - BASELINE_USED
        admitted = f.res.begin_inference("t1", "qwen3:8b")
        self.assertTrue(admitted["granted"], admitted)
        self.assertEqual(f.port.unload_calls, ["llm_needs_vram"])
        self.assertEqual(f.res.snapshot()["tts"]["state"], "unloaded")

    def test_stale_tts_required_is_reconciled_on_profile_without_reload(self):
        f = Fixture(policy=ResidencyPolicy.from_env({"VORTEK_VRAM_TTS_DECODER_PROFILE": "windowed"}))
        f.res._tts.update({"state": "idle_resident", "resident": True, "model": "qwen3-tts-1.7b",
                           "required_mb": 3600})
        res = f.res.ensure_tts_vram()
        self.assertTrue(res["ok"], res)
        self.assertTrue(res["already_resident"])
        self.assertEqual(res["required_mb"], 2600)
        self.assertEqual(f.res.snapshot()["tts"]["required_mb"], 2600)
        self.assertEqual(f.port.unload_calls, [])

    def test_tts_resident_mb_is_zero_unless_idle_resident(self):
        f = Fixture()
        f.res._tts.update({"state": "reserved", "resident": False, "model": "qwen3-tts-1.7b",
                           "required_mb": 4000})
        self.assertEqual(f.res.vram_budget()["tts_resident_mb"], 0)
        f.res._tts.update({"state": "idle_resident", "resident": True})
        self.assertEqual(f.res.vram_budget()["tts_resident_mb"], 4000)

    def test_tts_lease_reuses_only_real_llm_vram_not_lease_promises(self):
        free = 3000
        rc = ResourceCoordinator(
            ollama=FakeOllama([{"name": "qwen3:8b", "size_mb": Q3_VRAM, "vram_mb": Q3_VRAM, "gpu_pct": 100.0}]),
            gpu_probe=lambda: {"available": True, "vram_total_mb": TOTAL_VRAM,
                               "vram_used_mb": TOTAL_VRAM - free, "vram_free_mb": free},
            mem_probe=lambda: {"total_mb": 32768, "available_mb": 20000, "used_mb": 12768, "load_pct": 39},
            cpu_probe=lambda: 9.0,
        )
        # 3000 - 1024 = 1976 usable; TTS 2600 must be denied (resident LLM is
        # already in used/free and is not added as extra free capacity).
        denied = rc.request_lease("ferrum-voice", "voice_tts", priority=1, vram_mb=2600)
        self.assertFalse(denied["granted"], denied)
        self.assertTrue(denied["lease"]["deny_reason"].startswith("insufficient_vram_free"), denied)
        # An interactive LLM that is already loaded may reuse its physical VRAM.
        admitted = rc.request_lease("ferrum-jarvis", "interactive_llm", priority=1, vram_mb=Q3_VRAM)
        self.assertTrue(admitted["granted"], admitted)


if __name__ == "__main__":
    unittest.main(verbosity=2)
