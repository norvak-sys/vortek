"""Launcher, Gateway, JARVIS und GPU-Koordinator verwenden dasselbe konfigurierte Modell."""
if __name__ == "__main__":
    import _isolate  # noqa: F401,E402 - direkter Aufruf: Profilisolation
import importlib.util
import os
import tempfile
import tomllib
import unittest
from pathlib import Path
from unittest import mock

ROOT = Path(__file__).resolve().parents[1]
_spec = importlib.util.spec_from_file_location("vortek_runtime_under_test", ROOT / "scripts/vortek_runtime.py")
launcher = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(launcher)

LIVE = ROOT / "ferrum-core/config/ferrum-gateway.live.toml"
OLLAMA = "http://127.0.0.1:11434"


class TestGatewayConfigFollowsLauncherModel(unittest.TestCase):
    def render(self, model, source=LIVE):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        return launcher.render_gateway_config(source, model, OLLAMA, Path(folder.name))

    def test_default_model_and_local_provider_use_the_launcher_model(self):
        before = LIVE.read_bytes()
        for model in ("qwen3:8b", "ferrum-qwen:4b"):
            with self.subTest(model):
                path, error = self.render(model)
                self.assertEqual(error, "")
                data = tomllib.loads(path.read_text(encoding="utf-8"))
                self.assertEqual(data["server"]["default_model"], model)
                by_name = {p["name"]: p["model"] for p in data["providers"]}
                self.assertEqual(by_name["local-ollama"], model)
                original = {p["name"]: p["model"] for p in tomllib.loads(LIVE.read_text(encoding="utf-8"))["providers"]}
                for name in by_name.keys() - {"local-ollama"}:
                    self.assertEqual(by_name[name], original[name], name)
        self.assertEqual(LIVE.read_bytes(), before, "the checked-in config is never rewritten")

    def test_config_without_local_ollama_provider_is_refused(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        source = Path(folder.name) / "cloud-only.toml"
        source.write_text('[server]\ndefault_model = "m"\n[[providers]]\nname = "x"\nkind = "nvidia_nim"\n'
                          'base_url = "https://integrate.api.nvidia.com/v1"\nmodel = "m"\n', encoding="utf-8")
        _path, error = self.render("qwen3:8b", source)
        self.assertIn("kein lokaler Ollama-Provider", error)

    def test_gateway_reporting_another_default_model_is_a_mismatch(self):
        def answer(model):
            return mock.patch.object(launcher, "_request", return_value=(200, {"data": {"gateway": {"defaultModel": model}}}))

        with answer("qwen3:8b"):
            self.assertEqual(launcher._gateway_model_mismatch("http://127.0.0.1:1", "t", "qwen3:8b"), "")
        for reported in ("ferrum-qwen:4b", None):
            with self.subTest(reported), answer(reported):
                self.assertTrue(launcher._gateway_model_mismatch("http://127.0.0.1:1", "t", "qwen3:8b"))


class TestStartProbeLeavesNoTurn(unittest.TestCase):
    def probe(self, reset_reply):
        sent = []

        def request(url, token, body=None, timeout=5.0):
            sent.append(body["text"])
            if body["text"] == "/neu":
                return reset_reply
            return 200, {"data": {"kind": "local_chat", "model": "m:1"}}

        with mock.patch.object(launcher, "_request", side_effect=request):
            return launcher._probe_model("http://127.0.0.1:1", "t", "m:1"), sent

    def test_probe_is_followed_by_a_conversation_reset(self):
        self.assertEqual(self.probe((200, {"data": {"kind": "reset"}})), ("", ["Sag kurz Hallo.", "/neu"]))

    def test_unconfirmed_reset_is_not_reported_as_ready(self):
        for reply in ((0, {}), (503, {}), (200, {"data": {"kind": "local_chat"}})):
            self.assertIn("probe_nicht_verworfen", self.probe(reply)[0])


class TestPreflightModel(unittest.TestCase):
    def checks(self, model):
        args = launcher.build_parser().parse_args(["preflight", "--model", model, "--no-voice"])
        tags = {"models": [{"name": model}]}
        with mock.patch.object(launcher, "_request", return_value=(200, tags)):
            return {name: ok for name, ok, _hint in launcher.preflight(args)}

    def test_model_without_vram_budget_is_refused(self):
        self.assertFalse(self.checks("llama3:8b")["modell-im-vram-budget"])
        self.assertTrue(self.checks("qwen3:8b")["modell-im-vram-budget"])

    def test_only_the_configured_model_is_required(self):
        names = self.checks("qwen3:8b")
        self.assertTrue(names["ollama-model-qwen3:8b"])
        self.assertNotIn("ollama-model-ferrum-qwen:4b", names)


class TestPlatformBrainModel(unittest.TestCase):
    def brain_model(self, configured):
        from evolution_platform.server import PlatformStateStore
        from tests.ca07g1c_support import offline_runtime

        folder = tempfile.TemporaryDirectory(ignore_cleanup_errors=True)
        self.addCleanup(folder.cleanup)
        env = {"VORTEK_INTEGRITY_MODE": "development_unsigned"}   # test process only, as the E2E suite does
        if configured is not None:
            env["VORTEK_LOCAL_MODEL"] = configured
        with mock.patch.dict(os.environ, env):
            if configured is None:
                os.environ.pop("VORTEK_LOCAL_MODEL", None)
            rc, rt = offline_runtime(18999)
            store = PlatformStateStore(resource_coordinator=rc, runtime_manager=rt, identity_mode="legacy",
                                       lifecycle_dir=Path(folder.name) / "State",
                                       lifecycle_audit_path=Path(folder.name) / "Audit" / "l.jsonl")
            self.addCleanup(store.close_lifecycle)
            return store.cognitive_runtime._provider.model

    def test_brain_uses_the_configured_model(self):
        self.assertEqual(self.brain_model("qwen3:8b"), "qwen3:8b")
        self.assertEqual(self.brain_model(None), "ferrum-qwen:4b")


class TestRestoreUsesTheConfiguredModel(unittest.TestCase):
    """The UI button names no model; the platform then restores the launcher's model."""

    def test_client_sends_no_model_name(self):
        client = ROOT / "evolution_platform/client"
        self.assertIn('api("/v1/platform/models/restore", "POST", {})', (client / "app.js").read_text(encoding="utf-8"))
        for name in ("app.js", "index.html"):
            self.assertNotIn("qwen3:8b", (client / name).read_text(encoding="utf-8"), name)

    def test_server_default_follows_the_launcher_model(self):
        from evolution_platform.server import create_platform_server

        env = {"VORTEK_INTEGRITY_MODE": "development_unsigned", "VORTEK_LOCAL_MODEL": "ferrum-qwen:4b"}
        with mock.patch.dict(os.environ, env):
            server, _token = create_platform_server(port=0)
            self.addCleanup(server.server_close)
            self.assertEqual(server.state_store.rc.default_gpu_model, "ferrum-qwen:4b")


if __name__ == "__main__":
    unittest.main()
