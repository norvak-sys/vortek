"""Automatisierte Vertrags-, Ressourcen-, Runtime- und Server-Regressionstests für E06A."""

from __future__ import annotations

if __name__ == "__main__":
    import _isolate  # noqa: F401,E402 - direkter Aufruf: Profilisolation
import http.client
import json
import sys
import tempfile
import threading
import time
import unittest
from pathlib import Path
from typing import Any

REPO_ROOT = Path(__file__).resolve().parent.parent
if str(REPO_ROOT) not in sys.path:
    sys.path.insert(0, str(REPO_ROOT))

from evolution_platform.contracts import (
    CONTRACTS_DIR,
    PRESENCE_STATES,
    capability_matrix,
    compact_nexus_projection,
    derive_event_trust,
    load_brand_config,
    load_json,
    load_technical_identity,
    project_presence,
    validate_brand_config,
    validate_contract_type,
    validate_operating_state,
)
from evolution_platform.resource_coordinator import ResourceCoordinator
from evolution_platform.runtime_manager import UnifiedRuntimeManager
from evolution_platform.server import create_platform_server


class FakeOllama:
    """Deterministischer Mock für Ollama-Lifecycle-Tests (0 Netzwerk-/GPU-Aufrufe)."""

    def __init__(self, initial_loaded: list[dict[str, Any]] | None = None) -> None:
        self.installed = [
            {"name": "qwen3:8b", "size_mb": 5200.0},
            {"name": "gemma2:9b", "size_mb": 5400.0},
            {"name": "ferrum-qwen:4b", "size_mb": 3000.0},
        ]
        self.loaded: list[dict[str, Any]] = list(initial_loaded or [])
        self.unload_calls = 0
        self.warm_calls: list[str] = []

    def list_installed(self):
        return True, list(self.installed), None

    def list_loaded(self):
        return True, list(self.loaded), None

    def unload_model(self, model: str) -> bool:
        self.loaded = [m for m in self.loaded if m["name"] != model]
        return True

    def unload_all(self) -> list[str]:
        self.unload_calls += 1
        names = [m["name"] for m in self.loaded]
        self.loaded = []
        return names

    def warm_model(self, model: str, keep_alive: str = "2m"):
        self.warm_calls.append(model)
        vram = 5650.0 if "8b" in model else 3500.0
        self.loaded = [{"name": model, "size_mb": vram, "vram_mb": vram, "gpu_pct": 100.0}]
        return True, 42.5, None


class TestPlatformContracts(unittest.TestCase):
    def test_all_11_valid_examples_pass(self) -> None:
        examples = load_json(CONTRACTS_DIR / "examples.v1.json")
        self.assertGreaterEqual(len(examples["valid_examples"]), 11)
        covered_types = set()
        for case_name, obj in examples["valid_examples"].items():
            type_name = case_name.split("_", 1)[0]
            covered_types.add(type_name)
            errs = validate_contract_type(type_name, obj)
            self.assertEqual(errs, [], f"{case_name} ({type_name}) failed: {errs}")
        # BrandConfig als 11. Typ über brand.v1.json abgedeckt
        brand = load_brand_config()
        self.assertEqual(validate_brand_config(brand), [])
        covered_types.add("BrandConfig")
        self.assertEqual(len(covered_types), 11, f"covered={sorted(covered_types)}")

    def test_all_negative_invariants_caught(self) -> None:
        examples = load_json(CONTRACTS_DIR / "examples.v1.json")
        self.assertGreaterEqual(len(examples["invalid_examples"]), 5)
        for case in examples["invalid_examples"]:
            errs = validate_contract_type(case["type"], case["data"])
            self.assertIn(case["expected_error"], errs, f"case={case['name']} got {errs}")

    def test_brand_and_technical_manifests_pure(self) -> None:
        brand = load_brand_config()
        self.assertEqual(validate_brand_config(brand), [])
        tech = load_technical_identity()
        self.assertEqual(tech["schema"], "ecosystem.technical.v1")
        self.assertIn("e06a_platform_isolated", tech["ports"])
        self.assertEqual(tech["ports"]["e06a_platform_isolated"], 19890)

    def test_event_trust_derivation(self) -> None:
        self.assertEqual(derive_event_trust("ferrum-core"), "host_verified")
        self.assertEqual(derive_event_trust("platform-runtime"), "host_verified")
        self.assertEqual(derive_event_trust("ollama-cuda"), "local_service")
        self.assertEqual(derive_event_trust("device.nexus-desk"), "paired_device")
        self.assertEqual(derive_event_trust("webhook-unknown"), "untrusted_external")

    def test_nexus_compact_projection_under_1024_bytes_for_all_presences(self) -> None:
        base = load_json(CONTRACTS_DIR / "examples.v1.json")["valid_examples"]["SharedUIState"]
        for presence in PRESENCE_STATES:
            st = json.loads(json.dumps(base))
            st["presence"] = presence
            st["headline"] = "X" * 48
            compact = compact_nexus_projection(st)
            raw = json.dumps(compact, ensure_ascii=False, separators=(",", ":")).encode("utf-8")
            self.assertLess(len(raw), 1024, f"presence={presence} exceeded 1024 B: {len(raw)}")

    def test_orthogonal_operating_state_and_capability_matrix(self) -> None:
        base = load_json(CONTRACTS_DIR / "examples.v1.json")["valid_examples"][
            "OperatingState_OrthogonalGaming"
        ]
        # Gaming + Hybrid + aktive Agents ist erlaubt, aber GPU-LLM und Learning gesperrt
        gaming_hybrid = json.loads(json.dumps(base))
        gaming_hybrid["power_profile"] = "gaming"
        gaming_hybrid["connectivity_mode"] = "hybrid"
        gaming_hybrid["background_activity"]["active_agents"] = 1
        self.assertEqual(validate_operating_state(gaming_hybrid), [])
        self.assertEqual(project_presence(gaming_hybrid), "gaming")
        mat = capability_matrix(gaming_hybrid)
        self.assertFalse(mat["local_gpu_llm"])
        self.assertTrue(mat["gaming_zero_vram_enforced"])
        self.assertTrue(mat["online_providers"])
        self.assertTrue(mat["voice_fast_path"])

        # Eco + Offline sperrt Online-Provider hart, erlaubt CPU-Fallback & deterministisch
        eco_offline = json.loads(json.dumps(base))
        eco_offline["power_profile"] = "eco"
        eco_offline["connectivity_mode"] = "offline"
        self.assertEqual(validate_operating_state(eco_offline), [])
        self.assertEqual(project_presence(eco_offline), "offline")
        mat2 = capability_matrix(eco_offline)
        self.assertTrue(mat2["offline_hard_boundary"])
        self.assertFalse(mat2["online_providers"])
        self.assertTrue(mat2["local_cpu_fallback"])
        self.assertTrue(mat2["deterministic_telemetry"])


class TestResourceCoordinator(unittest.TestCase):
    def _make_rc(self, initial_loaded=None, mode_log=None):
        ollama = FakeOllama(initial_loaded=initial_loaded)
        modes = mode_log if mode_log is not None else []

        def gpu_probe():
            ai_vram = int(sum(m["vram_mb"] for m in ollama.loaded))
            used = 950 + ai_vram
            return {
                "available": True,
                "name": "NVIDIA GeForce RTX 3080 (Mock)",
                "vram_total_mb": 10240,
                "vram_used_mb": used,
                "vram_free_mb": 10240 - used,
                "temp_c": 46,
                "utilization_pct": 12,
                "compute_processes": [],
            }

        def mode_cb(new_mode: str):
            prev = modes[-1] if modes else "HYBRID"
            modes.append(new_mode)
            return prev

        rc = ResourceCoordinator(
            ollama=ollama,
            gpu_probe=gpu_probe,
            mem_probe=lambda: {"total_mb": 32768, "available_mb": 20000, "used_mb": 12768, "load_pct": 39},
            cpu_probe=lambda: 11.5,
            gateway_mode_callback=mode_cb,
        )
        return rc, ollama, modes

    def test_fencing_tokens_preemption_and_conflict(self) -> None:
        rc, _, _ = self._make_rc()
        # P3 Hintergrund-Eval erhält Lease #1
        r1 = rc.request_lease("eval-runner", "background_eval", priority=3, vram_mb=5000)
        self.assertTrue(r1["granted"])
        self.assertEqual(r1["lease"]["fencing_token"], 1)

        # P1 Interactive LLM verdrängt P3 Hintergrund-Eval (fencing_token=2)
        r2 = rc.request_lease("ferrum-jarvis", "interactive_llm", priority=1, vram_mb=5650)
        self.assertTrue(r2["granted"])
        self.assertEqual(r2["lease"]["fencing_token"], 2)
        self.assertEqual(len(r2["preempted"]), 1)
        self.assertEqual(r2["preempted"][0]["holder_component"], "eval-runner")

        # Zweites gleichrangiges P1 GPU-Lease wird abgelehnt (VRAM-Konflikt)
        r3 = rc.request_lease("vision-worker", "vision_vlm", priority=1, vram_mb=4000)
        self.assertFalse(r3["granted"])
        self.assertEqual(r3["lease"]["deny_reason"], "gpu_lease_conflict_higher_or_equal_priority")

        # Falsches Fencing-Token beim Release abgelehnt, richtiges akzeptiert
        bad_rel = rc.release_lease(r2["lease"]["lease_id"], fencing_token=999)
        self.assertFalse(bad_rel["ok"])
        ok_rel = rc.release_lease(r2["lease"]["lease_id"], fencing_token=2)
        self.assertTrue(ok_rel["ok"])

    def test_gaming_p0_unloads_vram_blocks_gpu_and_restores(self) -> None:
        rc, ollama, modes = self._make_rc(
            initial_loaded=[{"name": "qwen3:8b", "size_mb": 5650.0, "vram_mb": 5650.0, "gpu_pct": 100.0}]
        )
        r_llm = rc.request_lease("ferrum-jarvis", "interactive_llm", priority=1, vram_mb=5650)
        self.assertTrue(r_llm["granted"])

        g_in = rc.enter_gaming(reason="test_game_launch")
        self.assertTrue(g_in["ok"])
        self.assertEqual(g_in["unloaded_models"], ["qwen3:8b"])
        self.assertEqual(g_in["loaded_models_after"], [])
        self.assertGreater(g_in["vram_freed_mb"], 5000)
        self.assertEqual(len(g_in["preempted_leases"]), 1)
        self.assertEqual(modes[-1], "GAMING")

        # Im Gaming-Modus: GPU-LLM gesperrt, CPU-only Voice TTS (0 MB VRAM) weiterhin erlaubt!
        denied_gpu = rc.request_lease("ferrum-jarvis", "interactive_llm", priority=1, vram_mb=5650)
        self.assertFalse(denied_gpu["granted"])
        self.assertEqual(denied_gpu["lease"]["deny_reason"], "gaming_zero_vram_priority")

        allowed_cpu_voice = rc.request_lease("ferrum-voice", "voice_tts", priority=1, vram_mb=0, ram_mb=120)
        self.assertTrue(allowed_cpu_voice["granted"])

        # Nach Gaming: Modus + Modell automatisch wiederhergestellt
        g_out = rc.exit_gaming(restore_model=True)
        self.assertTrue(g_out["ok"])
        self.assertEqual(g_out["restored_mode"], "HYBRID")
        self.assertTrue(g_out["restored_model"]["ok"])
        self.assertEqual(ollama.warm_calls, ["qwen3:8b"])

    def test_provider_budget_soft_warning_and_hard_stop_no_auto_cloud(self) -> None:
        rc, _, _ = self._make_rc()
        for _ in range(7):
            b = rc.record_provider_usage("fcc-nemotron", requests=1, tokens=200)
        self.assertTrue(b["soft_warning"])
        self.assertFalse(b["hard_stopped"])

        b8 = rc.record_provider_usage("fcc-nemotron", requests=1, tokens=200)
        self.assertTrue(b8["hard_stopped"])
        statuses = {p["provider_id"]: p for p in rc.provider_statuses(fcc_reachable=True)}
        self.assertFalse(statuses["fcc-nemotron"]["available"])
        snap = rc.snapshot(fcc_reachable=False)
        self.assertFalse(snap["policy"]["auto_cloud_escalation_on_local_failure"])


class TestUnifiedRuntimeConflicts(unittest.TestCase):
    """Prüft deterministisch alle 7 bekannten Betriebskonflikt-Klassen."""

    def _make_runtime(
        self,
        procs,
        ports,
        j04,
        gw_probe,
        voice_probe,
        paths_override,
    ) -> UnifiedRuntimeManager:
        rc = ResourceCoordinator(
            ollama=FakeOllama(),
            gpu_probe=lambda: {"available": True, "name": "RTX 3080", "vram_total_mb": 10240, "vram_used_mb": 900, "vram_free_mb": 9340, "temp_c": 42, "utilization_pct": 5, "compute_processes": []},
            mem_probe=lambda: {"total_mb": 32768, "available_mb": 20000, "used_mb": 12768, "load_pct": 39},
            cpu_probe=lambda: 5.0,
        )
        rt = UnifiedRuntimeManager(
            resource_coordinator=rc,
            process_probe=lambda: procs,
            port_probe=lambda: ports,
            j04_probe=lambda: j04,
        )
        rt.probe_gateway_and_jarvis = lambda: gw_probe  # type: ignore[method-assign]
        rt.probe_voice_engine = lambda: voice_probe  # type: ignore[method-assign]
        rt.check_paths_and_binaries = lambda: paths_override  # type: ignore[method-assign]
        return rt

    def test_clean_healthy_system_reports_zero_conflicts(self) -> None:
        paths = {
            k: {"path": f"C:\\ok\\{k}", "exists": True, "stale": False}
            for k in (
                "gateway_binary",
                "jarvis_binary",
                "voice_binary",
                "voice_python_venv",
                "stt_model_dir",
                "tts_model_dir",
                "voice_sidecar",
                "wake_worker",
            )
        }
        rt = self._make_runtime(
            procs=[
                {"pid": 100, "name": "ferrum-core.exe", "path": "C:\\core.exe", "cmdline": "", "ram_mb": 18.0},
                {"pid": 200, "name": "ferrum-gateway.exe", "path": "C:\\gw.exe", "cmdline": "", "ram_mb": 12.0},
                {"pid": 300, "name": "ferrum-voice.exe", "path": "C:\\voice.exe", "cmdline": "", "ram_mb": 22.0},
                {"pid": 400, "name": "ollama.exe", "path": "C:\\ollama.exe", "cmdline": "", "ram_mb": 45.0},
            ],
            ports=[
                {"port": 19887, "listening": True, "pid": 200, "process": "ferrum-gateway"},
                {"port": 9888, "listening": True, "pid": 300, "process": "ferrum-voice"},
                {"port": 11434, "listening": True, "pid": 400, "process": "ollama"},
            ],
            j04={"settings_found": True, "fresh": True, "age_ms": 420, "signed_j04sig2": True, "error": None},
            gw_probe={"reachable": True, "ui_config_ok": True, "ui_config_detail": "runtime_config_present", "jarvis_connected": True, "jarvis_fields": {"mode": "HYBRID", "model": "qwen3:8b", "phaseVersion": "E05"}, "telemetry": {"live": True}, "demo_mode_detected": False, "error": None},
            voice_probe={"reachable": True, "mock_detected": False, "providers": {"stt": {"mock": False}}, "state": "idle", "error": None},
            paths_override=paths,
        )
        snap = rt.inspect_system()
        self.assertEqual(snap["conflict_count"], 0, f"unexpected conflicts: {snap['conflicts']}")

    def test_all_7_conflict_classes_detected(self) -> None:
        paths = {
            "gateway_binary": {"path": "C:\\gw.exe", "exists": True, "stale": True},
            "jarvis_binary": {"path": "C:\\jarvis.exe", "exists": True, "stale": False},
            "voice_binary": {"path": "C:\\voice.exe", "exists": True, "stale": False},
            "voice_python_venv": {"path": "C:\\venv\\python.exe", "exists": False},
            "stt_model_dir": {"path": "C:\\models\\stt-de", "exists": True},
            "tts_model_dir": {"path": "C:\\models\\tts-de", "exists": True},
            "voice_sidecar": {"path": "C:\\sidecars\\local_voice.py", "exists": True},
            "wake_worker": {"path": "C:\\sidecars\\wake_worker.py", "exists": True},
        }
        rt = self._make_runtime(
            procs=[
                {"pid": 201, "name": "ferrum-gateway.exe", "path": "C:\\gw1.exe", "cmdline": "", "ram_mb": 10.0},
                {"pid": 202, "name": "ferrum-gateway.exe", "path": "C:\\gw2.exe", "cmdline": "", "ram_mb": 10.0},
                {"pid": 301, "name": "ferrum-voice.exe", "path": "C:\\v1.exe", "cmdline": "", "ram_mb": 20.0},
                {"pid": 302, "name": "ferrum-voice.exe", "path": "C:\\v2.exe", "cmdline": "", "ram_mb": 20.0},
            ],
            ports=[],
            j04={"settings_found": False, "fresh": False, "age_ms": None, "signed_j04sig2": False, "error": "ferrum_core_settings_missing"},
            gw_probe={"reachable": True, "ui_config_ok": False, "ui_config_detail": "ui_config_http_404", "jarvis_connected": False, "jarvis_fields": None, "telemetry": {"live": False}, "demo_mode_detected": True, "error": None},
            voice_probe={"reachable": True, "mock_detected": True, "providers": {"stt": {"mock": True}}, "state": "idle", "error": None},
            paths_override=paths,
        )
        snap = rt.inspect_system()
        codes = {c["code"] for c in snap["conflicts"]}
        expected = {
            "CONFLICT_COMPETING_VOICE_ENGINE",
            "CONFLICT_DUPLICATE_GATEWAY",
            "WARN_STALE_OR_WRONG_BINARY",
            "ERROR_MISSING_UI_CONFIG",
            "WARN_UNINTENDED_DEMO_OR_MOCK_MODE",
            "ERROR_BROKEN_MODEL_OR_WORKER_PATHS",
            "ERROR_STALE_OR_MISSING_J04SIG2",
        }
        self.assertTrue(expected.issubset(codes), f"missing={expected - codes}, got={codes}")


class TestPlatformServerHardeningAndSSE(unittest.TestCase):
    def setUp(self) -> None:
        self.ollama = FakeOllama(
            initial_loaded=[{"name": "qwen3:8b", "size_mb": 5650.0, "vram_mb": 5650.0, "gpu_pct": 100.0}]
        )
        rc = ResourceCoordinator(
            ollama=self.ollama,
            gpu_probe=lambda: {"available": True, "name": "RTX 3080 Mock", "vram_total_mb": 10240, "vram_used_mb": 950, "vram_free_mb": 9290, "temp_c": 44, "utilization_pct": 8, "compute_processes": []},
            mem_probe=lambda: {"total_mb": 32768, "available_mb": 20000, "used_mb": 12768, "load_pct": 39},
            cpu_probe=lambda: 9.0,
        )
        rt = UnifiedRuntimeManager(
            resource_coordinator=rc,
            gateway_port=1,  # garantierter Offline-Gateway-Port für ehrlichen 503-Test
            voice_port=1,
            process_probe=lambda: [],
            port_probe=lambda: [],
            j04_probe=lambda: {"settings_found": False, "fresh": False, "age_ms": None, "signed_j04sig2": False, "error": "offline"},
        )
        self.server, self.token = create_platform_server(
            port=0,
            auth_token="test-e06a-secret-token",
            resource_coordinator=rc,
            runtime_manager=rt,
        )
        self.port = self.server.server_port
        self.thread = threading.Thread(target=self.server.serve_forever, kwargs={"poll_interval": 0.1}, daemon=True)
        self.thread.start()

    def tearDown(self) -> None:
        self.server.shutdown()
        self.server.server_close()
        self.thread.join(timeout=2.0)

    def _req(self, method: str, path: str, headers: dict[str, str] | None = None, body: Any = None):
        conn = http.client.HTTPConnection("127.0.0.1", self.port, timeout=8)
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
        hdr_map = {k.lower(): v for k, v in resp.getheaders()}
        conn.close()
        return resp.status, hdr_map, data

    def test_security_hardening_auth_host_origin_and_session_config(self) -> None:
        # 1. /health ohne Token -> 200
        st, _, body = self._req("GET", "/health")
        self.assertEqual(st, 200)
        self.assertTrue(json.loads(body)["ok"])

        # 2. /v1/platform/state ohne Token -> 401
        st, _, _ = self._req("GET", "/v1/platform/state")
        self.assertEqual(st, 401)

        # 3. DNS-Rebinding Host-Header -> 403
        st, _, _ = self._req("GET", "/health", headers={"Host": "attacker.evil"})
        self.assertEqual(st, 403)

        # 4. Cross-Origin auf /client/session-config.js -> 403
        st, _, _ = self._req(
            "GET",
            "/client/session-config.js",
            headers={"Origin": "https://evil.example"},
        )
        self.assertEqual(st, 403)

        # 5. Sec-Fetch-Site: cross-site auf /client/session-config.js -> 403
        st, _, _ = self._req(
            "GET",
            "/client/session-config.js",
            headers={"Sec-Fetch-Site": "cross-site"},
        )
        self.assertEqual(st, 403)

        # 6. Legitimer Loopback-Aufruf -> 200 + Cache-Control: no-store
        st, hdrs, js = self._req(
            "GET",
            "/client/session-config.js",
            headers={"Sec-Fetch-Site": "same-origin"},
        )
        self.assertEqual(st, 200)
        self.assertIn("no-store", hdrs.get("cache-control", ""))
        self.assertIn("window.__EVOLUTION_PLATFORM__", js)

    def test_device_registration_operating_state_and_offline_ask_honesty(self) -> None:
        auth = {"Authorization": f"Bearer {self.token}"}

        # Nexus-Registrierung mit Tier 1 akzeptiert
        st, _, _ = self._req(
            "POST",
            "/v1/platform/devices/register",
            headers=auth,
            body={
                "device_id": "nexus-desk-01",
                "device_type": "nexus_simulated",
                "display_name": "Nexus Desk",
                "trust_zone": "lan",
                "max_risk_tier": 1,
                "capabilities": ["display", "presence_ring"],
            },
        )
        self.assertEqual(st, 200)

        # Nexus-Registrierung mit Tier 3 abgelehnt (R09/R10)
        st, _, body = self._req(
            "POST",
            "/v1/platform/devices/register",
            headers=auth,
            body={
                "device_id": "nexus-illegal",
                "device_type": "nexus_simulated",
                "display_name": "Illegal Nexus",
                "trust_zone": "lan",
                "max_risk_tier": 3,
                "capabilities": ["display"],
            },
        )
        self.assertEqual(st, 400)
        self.assertIn("device_risk_tier_exceeded", json.loads(body)["errors"])

        # Gaming + Learning abgelehnt (400)
        st, _, body = self._req(
            "POST",
            "/v1/platform/operating-state",
            headers=auth,
            body={"power_profile": "gaming", "overlays": {"learning": True}},
        )
        self.assertEqual(st, 400)
        self.assertIn("gaming_forbids_learning", json.loads(body)["errors"])

        # Gaming allein akzeptiert -> entlädt Ollama real!
        st, _, body = self._req(
            "POST",
            "/v1/platform/operating-state",
            headers=auth,
            body={"power_profile": "gaming", "connectivity_mode": "hybrid"},
        )
        self.assertEqual(st, 200)
        parsed = json.loads(body)
        self.assertEqual(parsed["shared_ui_state"]["presence"], "gaming")
        self.assertEqual(self.ollama.loaded, [])

        # Offline-Gateway liefert ehrlich 503 + demo_fallback=false
        st, _, body = self._req(
            "POST",
            "/v1/platform/ask",
            headers=auth,
            body={"prompt": "Hallo", "device_id": "nexus-desk-01"},
        )
        self.assertEqual(st, 503)
        self.assertFalse(json.loads(body)["demo_fallback"])

    def test_sse_broadcasts_shared_ui_state_live(self) -> None:
        received: list[str] = []
        ready = threading.Event()

        def reader():
            conn = http.client.HTTPConnection("127.0.0.1", self.port, timeout=5)
            conn.request(
                "GET",
                "/v1/platform/events?device_id=nexus-desk-01",
                headers={
                    "Host": f"127.0.0.1:{self.port}",
                    "Authorization": f"Bearer {self.token}",
                },
            )
            resp = conn.getresponse()
            while len(received) < 2:
                line = resp.fp.readline().decode("utf-8", errors="replace")
                if not line:
                    break
                if line.startswith("data: "):
                    received.append(line[6:].strip())
                    if len(received) == 1:
                        ready.set()
            conn.close()

        t = threading.Thread(target=reader, daemon=True)
        t.start()
        self.assertTrue(ready.wait(timeout=3.0), "initial SSE snapshot not received")

        # Zweiter Client ändert OperatingState -> SSE-Client erhält state.updated
        st, _, _ = self._req(
            "POST",
            "/v1/platform/operating-state",
            headers={"Authorization": f"Bearer {self.token}"},
            body={"connectivity_mode": "offline"},
        )
        self.assertEqual(st, 200)
        t.join(timeout=3.0)
        self.assertEqual(len(received), 2)
        ev1 = json.loads(received[0])
        ev2 = json.loads(received[1])
        self.assertEqual(ev1["event_type"], "state.snapshot")
        self.assertEqual(ev2["event_type"], "state.updated")
        self.assertEqual(ev2["payload"]["shared_ui_state"]["presence"], "offline")


if __name__ == "__main__":
    unittest.main(verbosity=2)
