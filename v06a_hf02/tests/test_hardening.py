"""Focused regression tests for review fixes (no GPU required)."""

from __future__ import annotations

import queue
import tempfile
import time
import unittest
from pathlib import Path

from v06a_hf02.audio_runtime.contracts import AudioFormat, ResourceError, StreamEvent, ValidationError
from v06a_hf02.audio_runtime.controller import OfflineUtteranceStream, UnifiedAudioController
from v06a_hf02.audio_runtime.coordinator import ResourceCoordinator
from v06a_hf02.audio_runtime.lab import LabState
from v06a_hf02.audio_runtime.profiles import OPERATING_PROFILES


class FakeServer:
    def __init__(self, profile_max_models: int, idle_ms: int):
        self.models = []
        self.max_loaded_models = profile_max_models
        self.idle_unload_ms = idle_ms
        self.running = True
        self.stopped = False
        self.unloaded = []

    def is_running(self) -> bool:
        return self.running

    def unload_all(self):
        return {"unloaded": list(self.unloaded)}

    def unload_models(self, ids):
        return {"unloaded": list(ids)}

    def stop(self) -> None:
        self.stopped = True
        self.running = False


class HardeningTests(unittest.TestCase):
    def test_resolve_model_for_profile_keeps_model_namespace(self) -> None:
        c = ResourceCoordinator(profile="gaming", work_dir=Path(tempfile.mkdtemp(prefix="v06a_hf02_test_")))
        model_id, fallback_from = c.resolve_model_for_profile("qwen17-base", [])
        self.assertEqual(model_id, "pocket-de")
        self.assertEqual(fallback_from, "qwen17-base")
        c2 = ResourceCoordinator(profile="balanced", work_dir=Path(tempfile.mkdtemp(prefix="v06a_hf02_test_")))
        self.assertEqual(c2.resolve_model_for_profile("qwen17-base", []), ("qwen17-base", None))

    def test_voice_profile_fallback_chain_uses_profile_ids(self) -> None:
        controller = UnifiedAudioController(profile="balanced", work_dir=Path(tempfile.mkdtemp(prefix="v06a_hf02_test_")))
        try:
            chain = controller._fallback_chain(controller.voice_profiles.get("jarvis-qwen17-base"))
            ids = [p.profile_id for p in chain]
            self.assertEqual(ids[0], "jarvis-qwen17-base")
            self.assertEqual(ids[1], "jarvis-omni-q8")
            self.assertIn("jarvis-pocket-de", ids)
        finally:
            controller.shutdown()

    def test_explicit_qwen17_profile_fails_loudly_instead_of_silent_fallback(self) -> None:
        controller = UnifiedAudioController(profile="quality", work_dir=Path(tempfile.mkdtemp(prefix="v06a_hf02_test_")))
        try:
            controller.coordinator.gpu_memory = lambda: {
                "available": True, "free_mb": 3181.0, "used_mb": 7059.0, "total_mb": 10240.0,
            }
            ensure_calls: list[str] = []
            def fail_ensure(backend: str):
                ensure_calls.append(backend)
                raise AssertionError("ensure_backend must not run when admission fails")
            controller.coordinator.ensure_backend = fail_ensure  # type: ignore[method-assign]
            with self.assertRaises(ResourceError) as ctx:
                controller._prepare_synthesis("jarvis-qwen17-base", "Hallo")
            message = str(ctx.exception)
            self.assertIn("jarvis-qwen17-base", message)
            self.assertIn("automatic fallback", message)
            details = ctx.exception.details
            self.assertIs(details.get("silent_fallback"), False)
            self.assertEqual(details.get("requested_model"), "qwen17-base")
            attempts = details.get("attempts") or []
            self.assertEqual(
                [(a.get("profile"), a.get("model")) for a in attempts],
                [("jarvis-qwen17-base", "qwen17-base")],
            )
            self.assertEqual(ensure_calls, [])
        finally:
            controller.shutdown()

    def test_profiles_allow_only_one_resident_model(self) -> None:
        for name, profile in OPERATING_PROFILES.items():
            self.assertEqual(profile.max_loaded_models, 1, name)
        self.assertLessEqual(OPERATING_PROFILES["balanced"].idle_unload_ms, 60000)
        self.assertLessEqual(OPERATING_PROFILES["quality"].idle_unload_ms, 60000)

    def test_admission_never_counts_unloaded_vram_as_free(self) -> None:
        c = ResourceCoordinator(profile="balanced", work_dir=Path(tempfile.mkdtemp(prefix="v06a_hf02_test_")))
        c.gpu_memory = lambda: {"available": True, "free_mb": 100.0, "used_mb": 10140.0, "total_mb": 10240.0}
        parakeet = c.catalog["parakeet"]
        c._leases["qwen17-base"] = {"active": 0, "uses": 1, "last_used": time.monotonic()}
        with self.assertRaises(ResourceError):
            c.check_admission(parakeet, "cuda")

    def test_model_switch_unloads_previous_model_before_admission(self) -> None:
        c = ResourceCoordinator(profile="balanced", work_dir=Path(tempfile.mkdtemp(prefix="v06a_hf02_test_")))
        fake = FakeServer(c.profile.max_loaded_models, c.profile.idle_unload_ms)
        fake.unloaded = ["qwen17-base"]
        calls = []
        fake.unload_all = lambda: calls.append("unload_all") or {"unloaded": ["qwen17-base"]}  # type: ignore[method-assign]
        c.servers["cuda"] = fake  # type: ignore[assignment]
        c._leases["qwen17-base"] = {"active": 0, "uses": 1, "last_used": time.monotonic()}
        c._resident_by_backend["cuda"] = "qwen17-base"
        unloaded = c.prepare_for_model("qwen06-base", "cuda")
        self.assertEqual(calls, ["unload_all"])
        self.assertEqual(unloaded, ["qwen17-base"])
        self.assertNotIn("qwen17-base", c._leases)
        self.assertNotIn("cuda", c._resident_by_backend)
        self.assertFalse(c.has_resident_model("qwen17-base", "cuda"))

    def test_profile_switch_resets_worker_with_stale_config(self) -> None:
        c = ResourceCoordinator(profile="balanced", work_dir=Path(tempfile.mkdtemp(prefix="v06a_hf02_test_")))
        fake = FakeServer(c.profile.max_loaded_models, c.profile.idle_unload_ms)
        c.servers["cuda"] = fake  # type: ignore[assignment]
        res = c.switch_profile("quality")
        self.assertTrue(fake.stopped)
        self.assertIn("cuda", res["reset_backends"])
        self.assertNotIn("cuda", c.servers)
        fresh = c.get_server("cuda")
        self.assertEqual(fresh.max_loaded_models, c.profile.max_loaded_models)
        self.assertEqual(fresh.idle_unload_ms, c.profile.idle_unload_ms)

    def test_offline_stream_drops_buffered_deltas_after_cancel(self) -> None:
        s = object.__new__(OfflineUtteranceStream)
        s._q = queue.Queue()
        s._cancel = __import__("threading").Event()
        s._cancel_requested = False
        s.cancel_requested_at_ms = None
        s.socket_closed_at_ms = None
        s._t0 = time.perf_counter()
        af = AudioFormat(sample_rate=24000, channels=1)
        s.audio_format = af
        s.session_id, s.utterance_id = "s1", "u1"
        for seq, typ in ((0, "start"), (1, "delta")):
            s._q.put(StreamEvent(type=typ, session_id="s1", utterance_id="u1", seq=seq, timestamp_ms=0.0, audio_format=af, pcm=b"\x00\x00"))
        s._q.put(StreamEvent(type="cancelled", session_id="s1", utterance_id="u1", seq=2, timestamp_ms=1.0, audio_format=af, is_final=True))
        s.cancel()
        events = list(s.events())
        self.assertEqual([e.type for e in events], ["cancelled"])
        self.assertTrue(events[0].is_final)

    def test_lab_rejects_unsafe_paths(self) -> None:
        state = LabState(None)  # controller is not used by allowed_audio_path
        with self.assertRaises(ValidationError):
            state.allowed_audio_path("C:/Windows/win.ini")
        with self.assertRaises(ValidationError):
            state.allowed_audio_path("C:/Windows/System32/drivers/etc/hosts")


if __name__ == "__main__":
    unittest.main()
