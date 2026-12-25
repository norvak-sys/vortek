"""Offline tests for evolution_platform/vortek/gateway_brain_provider.py.

The production module imports prompt/parse helpers and error classes from
Claude's existing ``brain_provider.py``. This test harness injects faithful
stubs of those symbols so the provider can be tested deterministically in the
nvidia-provider worktree without touching Claude's active worktree.
"""

from __future__ import annotations

if __name__ == "__main__":
    import _isolate  # noqa: F401,E402 - direkter Aufruf: Profilisolation
import importlib.util
import json
import sys
import threading
import time
import types
import unittest
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
MODULE_PATH = ROOT / "evolution_platform" / "vortek" / "gateway_brain_provider.py"
TOKEN = "gateway-test-token-DO-NOT-LEAK-1234"
SECRET = "nvapi-test-FAKE-key-9876"
MODEL = "nvidia/nemotron-3.5-lightning-30b-a3b"


def _install_stubs():
    for name in ("evolution_platform", "evolution_platform.vortek"):
        package = types.ModuleType(name)
        package.__path__ = []  # type: ignore[attr-defined]
        sys.modules[name] = package

    brain = types.ModuleType("evolution_platform.vortek.brain_provider")

    class BrainProviderError(Exception):
        def __init__(self, code, message="", *, retryable=False):
            super().__init__(message or code)
            self.code = code
            self.message = message or code
            self.retryable = retryable

    class BrainTimeoutError(BrainProviderError):
        def __init__(self, timeout_class="inference_timeout"):
            super().__init__("brain_timeout", "Brain timeout", retryable=True)
            self.timeout_class = timeout_class

    class BrainUnavailableError(BrainProviderError):
        def __init__(self, message="Brain unavailable"):
            super().__init__("brain_unavailable", message, retryable=True)

    class BrainProposalInvalidError(BrainProviderError):
        def __init__(self, message="Proposal invalid"):
            super().__init__("proposal_invalid", message)

    state = {"parse_calls": 0, "prompts": []}

    def build_brain_prompt(utterance, capabilities, context):
        state["prompts"].append((utterance, list(capabilities), context))
        recent = context.get("recent") if isinstance(context, dict) else None
        recent_count = len(recent) if isinstance(recent, list) else 0
        return f"PROMPT:{utterance}|caps={len(capabilities)}|recent={recent_count}"

    def parse_brain_response(raw, capabilities, *, utterance):
        state["parse_calls"] += 1
        if raw == "BAD":
            raise BrainProposalInvalidError("modell_antwort_ungueltig")
        return {
            "action_id": "system.read_status",
            "answer": raw,
            "capability_count": len(capabilities),
            "utterance": utterance,
        }

    brain.BrainProviderError = BrainProviderError
    brain.BrainTimeoutError = BrainTimeoutError
    brain.BrainUnavailableError = BrainUnavailableError
    brain.BrainProposalInvalidError = BrainProposalInvalidError
    brain.build_brain_prompt = build_brain_prompt
    brain.parse_brain_response = parse_brain_response
    brain._state = state
    sys.modules["evolution_platform.vortek.brain_provider"] = brain

    spec = importlib.util.spec_from_file_location(
        "evolution_platform.vortek.gateway_brain_provider", MODULE_PATH
    )
    if spec is None or spec.loader is None:
        raise RuntimeError("module_not_loadable")
    module = importlib.util.module_from_spec(spec)
    sys.modules["evolution_platform.vortek.gateway_brain_provider"] = module
    spec.loader.exec_module(module)
    return module, brain


MODULE, BRAIN = _install_stubs()

VALID_CAP = {
    "capability_id": "cap-status",
    "version": "0.1.0",
    "action_id": "system.read_status",
    "action_version": "0.1.0",
    "effect_class": "read_only",
    "risk_tier": 0,
}


def ok_payload(*, mode="local", provider="local-mock", provider_class="local",
               model="ferrum-qwen:4b", reason="local_mode", content="ok"):
    return {
        "id": "chatcmpl-test",
        "model": model,
        "choices": [{"index": 0, "message": {"role": "assistant", "content": content}}],
        "ferrum": {
            "mode": mode,
            "provider": provider,
            "provider_class": provider_class,
            "model": model,
            "reason": reason,
            "content_policy": "normal" if provider_class == "cloud" else "normal",
            "complex": provider_class == "cloud",
            "candidates": [provider],
        },
    }


def ok_headers(*, mode="local", provider="local-mock", provider_class="local",
               model="ferrum-qwen:4b", reason="local_mode"):
    return {
        "x-ferrum-routing-mode": mode,
        "x-ferrum-provider": provider,
        "x-ferrum-provider-class": provider_class,
        "x-ferrum-model": model,
        "x-ferrum-routing-reason": reason,
    }


class MockGateway:
    def __init__(self, responder):
        self.responder = responder
        self.requests = []
        outer = self

        class Handler(BaseHTTPRequestHandler):
            def do_POST(self):
                length = int(self.headers.get("Content-Length", "0"))
                raw = self.rfile.read(length) if length else b""
                try:
                    parsed = json.loads(raw.decode("utf-8"))
                except Exception:
                    parsed = None
                record = {
                    "path": self.path,
                    "headers": {key.lower(): value for key, value in self.headers.items()},
                    "body": parsed,
                }
                outer.requests.append(record)
                status, headers, body = outer.responder(record)
                payload = body.encode("utf-8") if isinstance(body, str) else body
                self.send_response(status)
                for key, value in headers.items():
                    self.send_header(key, value)
                self.send_header("Content-Length", str(len(payload)))
                self.end_headers()
                try:
                    self.wfile.write(payload)
                except OSError:
                    pass

            def log_message(self, format, *args):
                return

        self.server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.server.daemon_threads = True
        host, port = self.server.server_address
        self.base_url = f"http://{host}:{port}"
        self.thread = threading.Thread(
            target=self.server.serve_forever, kwargs={"poll_interval": 0.05}, daemon=True
        )

    def __enter__(self):
        self.thread.start()
        return self

    def __exit__(self, exc_type, exc, tb):
        self.server.shutdown()
        self.server.server_close()
        self.thread.join(timeout=2)


def provider_for(base_url, **kwargs):
    return MODULE.GatewayBrainProvider(base_url=base_url, token=TOKEN, **kwargs)


class GatewayBrainProviderTests(unittest.TestCase):
    def setUp(self):
        BRAIN._state["parse_calls"] = 0
        BRAIN._state["prompts"].clear()

    def test_opt_in_defaults_off_and_env_factory(self):
        self.assertIsNone(MODULE.gateway_brain_provider_from_env(environ={}))
        for value in ("", "0", "false", "off", "maybe", " "):
            env = {"VORTEK_GATEWAY_BRAIN_ENABLED": value, "FERRUM_GATEWAY_TOKEN": TOKEN}
            self.assertIsNone(MODULE.gateway_brain_provider_from_env(environ=env))
        with self.assertRaises(ValueError):
            MODULE.gateway_brain_provider_from_env(
                environ={"VORTEK_GATEWAY_BRAIN_ENABLED": "true"}
            )
        env = {
            "VORTEK_GATEWAY_BRAIN_ENABLED": "true",
            "FERRUM_GATEWAY_TOKEN": TOKEN,
            "VORTEK_GATEWAY_URL": "http://127.0.0.1:9999/",
            "VORTEK_GATEWAY_BRAIN_MODEL": MODEL,
            "VORTEK_GATEWAY_BRAIN_TIMEOUT_MS": "4500",
            "VORTEK_GATEWAY_EXPECTED_MODE": "HYBRID",
        }
        provider = MODULE.gateway_brain_provider_from_env(environ=env)
        self.assertIsNotNone(provider)
        self.assertEqual(provider.base_url, "http://127.0.0.1:9999")
        self.assertEqual(provider.model, MODEL)
        self.assertEqual(provider.timeout_ms, 4500)
        self.assertEqual(provider.expected_mode, "hybrid")
        self.assertFalse(provider.allow_cloud)
        self.assertFalse(provider.allow_cloud_context)
        env["VORTEK_GATEWAY_BRAIN_ALLOW_CLOUD"] = "true"
        provider = MODULE.gateway_brain_provider_from_env(environ=env)
        self.assertTrue(provider.allow_cloud)
        self.assertFalse(provider.allow_cloud_context)
        env["VORTEK_GATEWAY_BRAIN_ALLOW_CLOUD_CONTEXT"] = "true"
        provider = MODULE.gateway_brain_provider_from_env(environ=env)
        self.assertTrue(provider.allow_cloud_context)
        env["VORTEK_GATEWAY_BRAIN_TIMEOUT_MS"] = "abc"
        with self.assertRaises(ValueError):
            MODULE.gateway_brain_provider_from_env(environ=env)

    def test_constructor_validation_is_strict(self):
        for url in ("http://example.com:8787", "https://127.0.0.1:8787",
                    "http://user:pw@127.0.0.1:8787", "http://127.0.0.1:8787/v1",
                    "http://127.0.0.1:8787?x=1"):
            with self.assertRaises(ValueError, msg=url):
                provider_for(url)
        for token in ("", "   ", "bad token", "line\nbreak"):
            with self.assertRaises(ValueError):
                MODULE.GatewayBrainProvider(base_url="http://127.0.0.1:8787", token=token)
        for timeout in (49, 30001, True, "6000"):
            with self.assertRaises(ValueError):
                provider_for("http://127.0.0.1:8787", timeout_ms=timeout)
        with self.assertRaises(ValueError):
            provider_for("http://127.0.0.1:8787", model="bad model")
        with self.assertRaises(ValueError):
            provider_for("http://127.0.0.1:8787", expected_mode="fast")
        with self.assertRaises(ValueError):
            provider_for("http://127.0.0.1:8787", allow_cloud="yes")
        with self.assertRaises(ValueError):
            provider_for("http://127.0.0.1:8787", allow_cloud_context="yes")

    def test_local_success_sends_no_model_and_reads_metadata(self):
        def responder(record):
            return 200, ok_headers(), json.dumps(ok_payload())

        with MockGateway(responder) as gateway:
            provider = provider_for(gateway.base_url)
            result = provider.propose_context(
                "Zeige den Systemstatus",
                [VALID_CAP],
                [],
                {"recent": [{"intent": "status"}]},
                authorize=lambda: True,
            )
            self.assertEqual(gateway.requests and len(gateway.requests), 1)
            request = gateway.requests[0]
            # Without allow_cloud only the route that cannot reach the cloud is used.
            self.assertEqual(request["path"], "/v1/local/chat/completions")
            self.assertEqual(request["headers"]["authorization"], f"Bearer {TOKEN}")
            self.assertEqual(request["body"]["stream"], False)
            self.assertNotIn("model", request["body"])
            self.assertIs(request["body"]["allow_cloud_context"], False)
            self.assertEqual(
                request["body"]["messages"][0]["content"],
                "PROMPT:Zeige den Systemstatus|caps=1|recent=1",
            )
            self.assertEqual(result["answer"], "ok")
            self.assertEqual(result["capability_count"], 1)
            self.assertEqual(provider.calls, 1)
            self.assertIsNone(provider.last_error)
            self.assertEqual(provider.last_routing["provider"], "local-mock")
            self.assertEqual(provider.last_routing["provider_class"], "local")
            self.assertEqual(provider.last_routing["model"], "ferrum-qwen:4b")
            self.assertEqual(provider.last_routing["mode"], "local")
            self.assertEqual(provider.last_routing["reason"], "local_mode")
            self.assertEqual(provider.last_routing["candidates"], ["local-mock"])
            self.assertNotIn(TOKEN, json.dumps(provider.last_routing))
            self.assertNotIn(TOKEN, json.dumps(provider.last_request_options))
            self.assertNotIn(TOKEN, repr(provider))

    def test_explicit_model_and_cloud_requires_runtime_opt_in(self):
        headers = ok_headers(
            mode="hybrid", provider="nvidia-cloud", provider_class="cloud",
            model=MODEL, reason="hybrid_requested_model_cloud_opt_in"
        )
        body = json.dumps(ok_payload(
            mode="hybrid", provider="nvidia-cloud", provider_class="cloud",
            model=MODEL, reason="hybrid_requested_model_cloud_opt_in"
        ))

        with MockGateway(lambda record: (200, headers, body)) as gateway:
            provider = provider_for(gateway.base_url, model=MODEL)
            with self.assertRaises(BRAIN.BrainUnavailableError):
                provider.propose_context("Analysiere den Code", [VALID_CAP], [], {})
            self.assertEqual(provider.last_error, "brain_unavailable")
            self.assertIsNone(provider.last_routing)
            self.assertEqual(BRAIN._state["parse_calls"], 0)
            self.assertEqual(gateway.requests[0]["body"]["model"], MODEL)

            # Mode opt-in (allow_cloud) without explicit data sharing consent
            # must not accept a cloud answer.
            mode_only = provider_for(
                gateway.base_url,
                model=MODEL,
                expected_mode="hybrid",
                allow_cloud=True,
            )
            with self.assertRaises(BRAIN.BrainUnavailableError):
                mode_only.propose_context("Analysiere den Code", [VALID_CAP], [], {})
            self.assertEqual(mode_only.last_error, "brain_unavailable")
            self.assertIsNone(mode_only.last_routing)
            self.assertIs(gateway.requests[-1]["body"]["allow_cloud_context"], False)
            self.assertEqual(BRAIN._state["parse_calls"], 0)

            # Data consent without mode opt-in is still rejected.
            context_only = provider_for(
                gateway.base_url,
                model=MODEL,
                allow_cloud=False,
                allow_cloud_context=True,
            )
            with self.assertRaises(BRAIN.BrainUnavailableError):
                context_only.propose_context("Analysiere den Code", [VALID_CAP], [], {})
            self.assertIs(gateway.requests[-1]["body"]["allow_cloud_context"], True)
            self.assertEqual(BRAIN._state["parse_calls"], 0)

            allowed = provider_for(
                gateway.base_url,
                model=MODEL,
                expected_mode="hybrid",
                allow_cloud=True,
                allow_cloud_context=True,
            )
            result = allowed.propose_context("Analysiere den Code", [VALID_CAP], [], {})
            self.assertEqual(result["answer"], "ok")
            self.assertEqual(allowed.last_routing["provider_class"], "cloud")
            self.assertEqual(allowed.last_routing["model"], MODEL)
            self.assertIs(gateway.requests[-1]["body"]["allow_cloud_context"], True)
            self.assertEqual(BRAIN._state["parse_calls"], 1)

            # Per-request override: consent can be granted for one call without
            # changing the default-off constructor configuration.
            per_call = provider_for(
                gateway.base_url,
                model=MODEL,
                expected_mode="hybrid",
                allow_cloud=True,
            )
            result = per_call.propose_context(
                "Analysiere den Code",
                [VALID_CAP],
                [],
                {},
                allow_cloud_context=True,
            )
            self.assertEqual(result["answer"], "ok")
            self.assertIs(gateway.requests[-1]["body"]["allow_cloud_context"], True)
            self.assertEqual(BRAIN._state["parse_calls"], 2)
            # Explicit False overrides a configured True for one call.
            with self.assertRaises(BRAIN.BrainUnavailableError):
                allowed.propose_context(
                    "Analysiere den Code",
                    [VALID_CAP],
                    [],
                    {},
                    allow_cloud_context=False,
                )
            self.assertIs(gateway.requests[-1]["body"]["allow_cloud_context"], False)
            self.assertEqual(BRAIN._state["parse_calls"], 2)
            with self.assertRaises(ValueError):
                allowed.propose_context(
                    "Analysiere den Code", [VALID_CAP], [], {}, allow_cloud_context="yes"
                )

            wrong_mode = provider_for(
                gateway.base_url,
                model=MODEL,
                expected_mode="local",
                allow_cloud=True,
                allow_cloud_context=True,
            )
            with self.assertRaises(BRAIN.BrainUnavailableError):
                wrong_mode.propose_context("Analysiere den Code", [VALID_CAP], [], {})
            self.assertEqual(BRAIN._state["parse_calls"], 2)

    def test_allow_cloud_never_releases_accompanying_context(self):
        def responder(record):
            return 200, ok_headers(), json.dumps(ok_payload())

        with MockGateway(responder) as gateway:
            # Ohne Datenfreigabe bleibt auch eine Frage ohne Kontext lokal.
            provider_for(gateway.base_url, allow_cloud=True).propose_context("Status", [VALID_CAP], [], {})
            self.assertEqual(gateway.requests[-1]["path"], "/v1/local/chat/completions")
            provider = provider_for(gateway.base_url, allow_cloud=True, allow_cloud_context=True)
            for context in (
                {"recent": [{"intent": "status", "subject": "projekt"}]},
                {"memory": "privat"},
                {"recent": [], "project": "intern"},
            ):
                provider.propose_context("Status", [VALID_CAP], [], context)
                self.assertEqual(
                    gateway.requests[-1]["path"], "/v1/local/chat/completions", context
                )
            for context in ({}, {"recent": []}):
                provider.propose_context("Status", [VALID_CAP], [], context)
                self.assertEqual(gateway.requests[-1]["path"], "/v1/chat/completions")

    def test_gateway_without_local_route_fails_closed_with_one_request(self):
        def responder(record):
            return 404, {}, json.dumps({"error": "not_found"})

        with MockGateway(responder) as gateway:
            provider = provider_for(gateway.base_url)
            with self.assertRaises(BRAIN.BrainUnavailableError):
                provider.propose_context("Status", [VALID_CAP], [], {"recent": [{"a": 1}]})
            self.assertEqual(
                [r["path"] for r in gateway.requests], ["/v1/local/chat/completions"]
            )

    def test_authorize_false_or_raising_sends_nothing(self):
        with MockGateway(lambda record: (200, ok_headers(), json.dumps(ok_payload()))) as gateway:
            provider = provider_for(gateway.base_url)
            with self.assertRaises(BRAIN.BrainUnavailableError):
                provider.propose_context("Status", [VALID_CAP], [], {}, authorize=lambda: False)
            self.assertEqual(gateway.requests, [])

            def deny():
                raise RuntimeError("dispatch refused")

            with self.assertRaises(BRAIN.BrainUnavailableError):
                provider.propose_context("Status", [VALID_CAP], [], {}, authorize=deny)
            self.assertEqual(gateway.requests, [])
            self.assertIsNone(provider.last_routing)

    def test_missing_or_contradictory_routing_metadata_fails_closed(self):
        cases = [
            (200, {}, json.dumps({"choices": [{"message": {"content": "ok"}}]})),
            (200, {"x-ferrum-provider": "local-mock"}, json.dumps({"choices": [{"message": {"content": "ok"}}]})),
            (
                200,
                {"x-ferrum-routing-mode": "local", "x-ferrum-provider": "x",
                 "x-ferrum-provider-class": "cloud", "x-ferrum-model": "m",
                 "x-ferrum-routing-reason": "r"},
                json.dumps({"choices": [{"message": {"content": "ok"}}]}),
            ),
            (
                200,
                {"x-ferrum-routing-mode": "cloud", "x-ferrum-provider": "x",
                 "x-ferrum-provider-class": "local", "x-ferrum-model": "m",
                 "x-ferrum-routing-reason": "r"},
                json.dumps({"choices": [{"message": {"content": "ok"}}]}),
            ),
        ]
        for status, headers, body in cases:
            with MockGateway(lambda record, s=status, h=headers, b=body: (s, h, b)) as gateway:
                provider = provider_for(gateway.base_url, allow_cloud=True)
                with self.assertRaises(BRAIN.BrainUnavailableError):
                    provider.propose_context("Status", [VALID_CAP], [], {})
                self.assertEqual(BRAIN._state["parse_calls"], 0)

    def test_body_metadata_fallback_when_headers_absent(self):
        body = json.dumps(ok_payload())
        with MockGateway(lambda record: (200, {}, body)) as gateway:
            provider = provider_for(gateway.base_url)
            result = provider.propose_context("Status", [VALID_CAP], [], {})
            self.assertEqual(result["answer"], "ok")
            self.assertEqual(provider.last_routing["model"], "ferrum-qwen:4b")
            self.assertEqual(provider.last_routing["reason"], "local_mode")

    def test_http_errors_are_redacted_no_retry_and_504_is_timeout(self):
        error_body = json.dumps({
            "error": {"message": f"bad bearer {TOKEN} and key {SECRET}"}
        })
        for status in (400, 401, 429, 502, 503):
            with MockGateway(lambda record, s=status: (s, {}, error_body)) as gateway:
                provider = provider_for(gateway.base_url)
                with self.assertRaises(BRAIN.BrainUnavailableError) as ctx:
                    provider.propose_context("Status", [VALID_CAP], [], {})
                message = str(ctx.exception)
                self.assertNotIn(TOKEN, message)
                self.assertNotIn(SECRET, message)
                self.assertNotIn("nvapi-", message)
                self.assertEqual(provider.last_error, "brain_unavailable")
                self.assertEqual(len(gateway.requests), 1)
        for status in (408, 504):
            with MockGateway(lambda record, s=status: (s, {}, error_body)) as gateway:
                provider = provider_for(gateway.base_url)
                with self.assertRaises(BRAIN.BrainTimeoutError):
                    provider.propose_context("Status", [VALID_CAP], [], {})
                self.assertEqual(provider.last_error, "brain_timeout")
                self.assertEqual(provider.last_timeout_class, "inference_timeout")
                self.assertEqual(len(gateway.requests), 1)

    def test_timeout_maps_to_brain_timeout_without_retry(self):
        def slow(record):
            time.sleep(0.3)
            return 200, ok_headers(), json.dumps(ok_payload())

        with MockGateway(slow) as gateway:
            provider = provider_for(gateway.base_url, timeout_ms=50)
            with self.assertRaises(BRAIN.BrainTimeoutError):
                provider.propose_context("Status", [VALID_CAP], [], {})
            self.assertEqual(provider.last_error, "brain_timeout")
            self.assertEqual(len(gateway.requests), 1)

    def test_invalid_proposal_keeps_routing_and_uses_existing_error_class(self):
        body = json.dumps(ok_payload(content="BAD"))
        with MockGateway(lambda record: (200, ok_headers(), body)) as gateway:
            provider = provider_for(gateway.base_url)
            with self.assertRaises(BRAIN.BrainProposalInvalidError):
                provider.propose_context("Status", [VALID_CAP], [], {})
            self.assertEqual(provider.last_error, "proposal_invalid")
            self.assertEqual(provider.last_routing["provider"], "local-mock")
            self.assertEqual(len(gateway.requests), 1)

    def test_invalid_body_and_oversized_response_fail_closed(self):
        with MockGateway(lambda record: (200, {}, "not json")) as gateway:
            provider = provider_for(gateway.base_url)
            with self.assertRaises(BRAIN.BrainUnavailableError):
                provider.propose_context("Status", [VALID_CAP], [], {})
        with MockGateway(lambda record: (200, {}, json.dumps({"choices": []}))) as gateway:
            provider = provider_for(gateway.base_url)
            with self.assertRaises(BRAIN.BrainUnavailableError):
                provider.propose_context("Status", [VALID_CAP], [], {})
        with MockGateway(lambda record: (200, {}, "x" * (MODULE._MAX_RESPONSE_BYTES + 10))) as gateway:
            provider = provider_for(gateway.base_url)
            with self.assertRaises(BRAIN.BrainUnavailableError):
                provider.propose_context("Status", [VALID_CAP], [], {})

    def test_observations_empty_utterance_and_missing_capabilities_send_nothing(self):
        with MockGateway(lambda record: (200, ok_headers(), json.dumps(ok_payload()))) as gateway:
            provider = provider_for(gateway.base_url)
            self.assertIsNone(provider.propose_context("Status", [VALID_CAP], [{"x": 1}], {}))
            self.assertIsNone(provider.propose_context("   ", [VALID_CAP], [], {}))
            self.assertIsNone(provider.propose_context("Status", [], [], {}))
            self.assertIsNone(provider.propose_context("Status", [{"action_id": "system.read_status"}], [], {}))
            self.assertEqual(gateway.requests, [])
            self.assertEqual(provider.calls, 0)


if __name__ == "__main__":
    unittest.main(verbosity=2)
