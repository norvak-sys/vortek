"""CA07-G1-C: synthetischer Strict-Gateway (bildet b9680b6 nach) und Testaufbau.

Nur Loopback und Temp-Verzeichnisse. Keine Dienste, keine Inferenz, kein echter Zustand
unter %LOCALAPPDATA%.
"""

from __future__ import annotations

import json
import shutil
import sys
import tempfile
import threading
import time
import uuid
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parent.parent
if str(REPO_ROOT) not in sys.path:
    sys.path.insert(0, str(REPO_ROOT))

from evolution_platform.resource_coordinator import ResourceCoordinator  # noqa: E402
from evolution_platform.runtime_manager import UnifiedRuntimeManager  # noqa: E402
from evolution_platform.server import PlatformStateStore  # noqa: E402

TOKEN = "synthetic-gateway-token"


def new_id() -> str:
    return uuid.uuid4().hex


def wait_for(pred, timeout: float = 5.0) -> bool:
    end = time.monotonic() + timeout
    while time.monotonic() < end:
        if pred():
            return True
        time.sleep(0.005)
    return pred()


class Crash(BaseException):
    """Simuliertes Prozessende an einer Hook-Grenze."""


class Clock:
    def __init__(self) -> None:
        self.now = 1000.0

    def __call__(self) -> float:
        return self.now


class StrictGateway:
    def __init__(self) -> None:
        self.gw = new_id()
        self.jv: str | None = None
        self.asks = 0
        self.turn = 0
        self.spawns = 0
        self.mode = "ok"
        self.identity_mode = "strict"
        self.capabilities = ["identity.v1", "probe.nospawn"]
        self.cancel_mode = "written"
        self.consume_on_reject = 0
        self.down = False
        self.chunked = False
        self.probe_patch: dict = {}
        self.caps_patch: dict = {}
        self.ask_requests: list[dict] = []
        self.cancel_requests: list[dict] = []
        self.paths: list[str] = []
        self.finish = threading.Event()
        self.on_ask = None
        self.on_probe = None
        outer = self

        class Handler(BaseHTTPRequestHandler):
            def log_message(self, *args) -> None:
                return

            def _json(self, status: int, data: dict) -> None:
                raw = json.dumps({"proto": "ferrum.integration.v1", "data": data}).encode()
                self.send_response(status)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(raw)))
                self.end_headers()
                self.wfile.write(raw)

            def _drop(self) -> None:
                self.close_connection = True

            def do_GET(self) -> None:
                outer.paths.append(self.path)
                if outer.down:
                    return self._drop()
                if self.path == "/health":
                    return self._json(200, {"ok": True})
                if self.path == "/v1/capabilities":
                    data = {
                        "capabilities": outer.capabilities,
                        "gatewayInstanceId": outer.gw,
                        "identityMode": outer.identity_mode,
                        "asksStarted": outer.asks,
                    }
                    data.update(outer.caps_patch)
                    return self._json(200, {k: v for k, v in data.items() if v != "<absent>"})
                if self.path.startswith("/v1/jarvis/status"):
                    if "probe=1" not in self.path:
                        outer.spawn()
                    if outer.on_probe:
                        outer.on_probe()
                    data = {
                        "gatewayInstanceId": outer.gw,
                        "jarvisInstanceId": outer.jv,
                        "asksStarted": outer.asks,
                        "identityMode": outer.identity_mode,
                        "active": None,
                        "cleanup": {"outcome": None, "unconfirmed": False},
                        "fields": {"active": None, "connected": True, "state": "ready"},
                    }
                    data.update(outer.probe_patch)
                    return self._json(200, {k: v for k, v in data.items() if v != "<absent>"})
                return self._json(404, {})

            def do_POST(self) -> None:
                outer.paths.append(self.path)
                body = json.loads(self.rfile.read(int(self.headers.get("Content-Length") or 0)) or b"{}")
                if outer.down:
                    return self._drop()
                if self.path == "/v1/jarvis/cancel":
                    return self._cancel(body)
                if self.path == "/v1/jarvis/ask":
                    return self._ask(body)
                return self._json(200, {})

            def _cancel(self, body: dict) -> None:
                outer.cancel_requests.append(body)
                mode = outer.cancel_mode
                if mode == "drop":
                    return self._drop()
                if mode == "restart_then_drop":
                    outer.restart_gateway()
                    outer.cancel_mode = "written"
                    return self._drop()
                if body.get("gatewayInstanceId") != outer.gw or body.get("jarvisInstanceId") != outer.jv:
                    return self._json(409, {"code": "identity_mismatch",
                                            "cleanup": {"outcome": "skipped_instance_mismatch"}})
                outer.finish.set()
                return self._json(200, {"cleanup": {"outcome": mode, "unconfirmed": mode == "ack_timeout"},
                                        "gatewayInstanceId": outer.gw, "jarvisInstanceId": outer.jv,
                                        "identityMode": "strict"})

            def _ev(self, etype: str, data: dict) -> None:
                raw = json.dumps({"proto": "ferrum.integration.v1", "type": etype, "id": new_id(), "data": data})
                payload = f"data: {raw}\n\n".encode()
                if outer.chunked:   # wie axum: HTTP/1.1, chunked
                    payload = f"{len(payload):x}\r\n".encode() + payload + b"\r\n"
                self.wfile.write(payload)
                self.wfile.flush()

            def _sse(self) -> None:
                if outer.chunked:
                    self.protocol_version = "HTTP/1.1"
                self.send_response(200)
                self.send_header("Content-Type", "text/event-stream")
                self.send_header("Connection", "close")
                if outer.chunked:
                    self.send_header("Transfer-Encoding", "chunked")
                self.end_headers()

            def _not_sent(self, **over) -> dict:
                data = {"code": "bad_input", "message": "x", "turnRef": None, "dispatched": False,
                        "dispatchEvidence": "not_sent"}
                data.update(over)
                return {k: v for k, v in data.items() if v != "<absent>"}

            def _ask(self, body: dict) -> None:
                outer.ask_requests.append(body)
                if outer.on_ask:
                    outer.on_ask()
                mode = outer.mode
                self.close_connection = True
                if mode == "drop_before_response":
                    return
                if mode.startswith("http_"):
                    _, status, evidence = mode.split(":")[0], int(mode.split(":")[0][5:]), mode.split(":")[1]
                    data = self._not_sent(dispatchEvidence=evidence)
                    if evidence == "none":
                        data = {"code": "boom"}
                    outer.asks += outer.consume_on_reject
                    return self._json(status, data)
                if mode == "smalltalk":
                    self._sse()
                    extra = {"turnKind": "deterministic_smalltalk", "askTurn": False, "inference": False,
                             "dispatched": False, "dispatchEvidence": "not_sent", "turnRef": None,
                             "gatewayInstanceId": outer.gw}
                    self._ev("assistant.delta", {"text": "Hallo", **extra})
                    return self._ev("assistant.done", {"text": "Hallo", **extra})
                if mode.startswith("error:"):
                    self._sse()
                    over = json.loads(mode[6:])
                    outer.asks += outer.consume_on_reject
                    return self._ev("assistant.error", self._not_sent(**over))
                outer.spawn()
                outer.asks += 1
                outer.turn += 1
                ref = {"gatewayInstanceId": outer.gw, "jarvisInstanceId": outer.jv,
                       "turn": outer.turn, "askSeq": outer.asks}
                self._sse()
                state = {"state": "thinking", "turn": outer.turn, "turnRef": ref}
                done = {"text": "Antwort", "turnRef": ref}
                if mode == "no_ids":
                    self._ev("assistant.state", {"state": "thinking", "turn": outer.turn})
                    return self._ev("assistant.done", {"text": "Antwort"})
                if mode.startswith("ref:"):
                    bad = {**ref, **json.loads(mode[4:])}
                    self._ev("assistant.state", {**state, "turnRef": bad})
                    return self._ev("assistant.done", {**done, "turnRef": bad})
                if mode == "skip_seq":
                    ref["askSeq"] += 1
                self._ev("assistant.state", state)
                if mode == "eof":
                    return
                if mode == "malformed":
                    self.wfile.write(b"data: {kaputt\n\n")
                    return self._ev("assistant.done", done)
                if mode == "unknown_event":
                    self._ev("assistant.surprise", {"turnRef": ref})
                    return self._ev("assistant.done", done)
                if mode == "conflict":
                    return self._ev("assistant.done", {**done, "turnRef": {**ref, "jarvisInstanceId": new_id()}})
                if mode == "late_foreign":
                    return self._ev("assistant.done", {**done, "turnRef": {**ref, "gatewayInstanceId": new_id()}})
                if mode in ("error_unknown", "rejected_by_child", "error_late_not_sent"):
                    if mode == "error_late_not_sent":
                        return self._ev("assistant.error", self._not_sent())
                    evidence = "unknown" if mode == "error_unknown" else "rejected_by_child"
                    return self._ev("assistant.error", {"code": "jarvis_error", "turnRef": ref,
                                                        "dispatched": True, "dispatchEvidence": evidence})
                if mode == "slow":
                    end = time.monotonic() + 8
                    while not outer.finish.wait(0.02) and time.monotonic() < end:
                        pass
                    time.sleep(0.05)
                    try:
                        self._ev("assistant.error", {"code": "cancelled", "turnRef": ref, "dispatched": True,
                                                     "dispatchEvidence": "unknown"})
                    except OSError:
                        pass
                    return None
                self._ev("assistant.delta", {"text": "Antwort", "turnRef": ref})
                return self._ev("assistant.done", done)

        self.server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.server.daemon_threads = True
        self.port = self.server.server_port
        threading.Thread(target=self.server.serve_forever, kwargs={"poll_interval": 0.02}, daemon=True).start()

    def spawn(self) -> None:
        if self.jv is None:
            self.jv = new_id()
            self.spawns += 1

    def restart_gateway(self) -> None:
        self.gw, self.jv, self.asks, self.turn = new_id(), None, 0, 0

    def close(self) -> None:
        self.finish.set()
        self.server.shutdown()
        self.server.server_close()


class _NoOllama:
    base_url = "http://127.0.0.1:1"

    def __getattr__(self, name):
        def offline(*args, **kwargs):
            raise OSError("offline_test_stub")

        return offline


def offline_runtime(gateway_port: int):
    rc = ResourceCoordinator(
        ollama=_NoOllama(),
        gpu_probe=lambda: {"available": False},
        mem_probe=lambda: {},
        cpu_probe=lambda: 0.0,
    )
    rt = UnifiedRuntimeManager(
        resource_coordinator=rc,
        gateway_port=gateway_port,
        gateway_token=TOKEN,
        voice_port=1,
        process_probe=lambda: [],
        port_probe=lambda: [],
        j04_probe=lambda: {"settings_found": False, "fresh": False},
    )
    return rc, rt


class Env:
    """Eine Plattforminstanz (Strict) auf temporaerem Zustand; `restart()` = neuer Prozess."""

    def __init__(self, *, durable_audit: bool = True) -> None:
        self.dir = Path(tempfile.mkdtemp(prefix="g1c-"))
        self.state_dir = self.dir / "State"
        self.audit_path = self.dir / "Audit" / "lifecycle.jsonl" if durable_audit else None
        self.gateway = StrictGateway()
        self.clock = Clock()
        self.hooks: list[str] = []
        self.hook_actions: dict = {}
        self.stores: list[PlatformStateStore] = []
        self.options: dict = {}
        self.store = self.start()

    def hook(self, point: str) -> None:
        self.hooks.append(point)
        action = self.hook_actions.get(point)
        if action:
            action()

    def start(self, *, mode: str = "strict", **options) -> PlatformStateStore:
        rc, rt = offline_runtime(self.gateway.port)
        store = PlatformStateStore(
            runtime_manager=rt,
            resource_coordinator=rc,
            identity_mode=mode,
            lifecycle_dir=self.state_dir,
            lifecycle_audit_path=self.audit_path,
            lifecycle_options={"clock": self.clock, "hook": self.hook, **self.options, **options}
            if mode == "strict" else None,
        )
        self.stores.append(store)
        return store

    def restart(self, *, clean: bool = True, mode: str = "strict", **options) -> PlatformStateStore:
        lifecycle = self.store.lifecycle
        if lifecycle is not None:
            lifecycle.close() if clean else lifecycle.abandon()
        self.clock.now += 10
        self.store = self.start(mode=mode, **options)
        return self.store

    @property
    def lc(self):
        return self.store.lifecycle

    @property
    def gate(self):
        return self.store.inference_gate

    def op(self, action: str, body: dict | None = None) -> dict:
        return self.store.lifecycle_operator_action(action, body or {})

    def release(self) -> dict:
        ch = self.op("challenge", {"purpose": "release"})
        return self.op("release", {"challengeId": ch["challengeId"], "epoch": ch["epoch"], "digest": ch["digest"]})

    def seal(self) -> dict:
        ch = self.op("challenge", {"purpose": "seal"})
        return self.op("seal", {"challengeId": ch["challengeId"], "targetVersion": "a482e6b"})

    def ask(self, prompt: str = "Erzaehl etwas", **kwargs):
        return self.store.ask_jarvis_gated(prompt=prompt, **kwargs)

    def reasons(self) -> list[str]:
        info = self.gate.quarantine_info()
        return [r["reason"] for r in info["reports"]] if info else []

    def records(self) -> list[dict]:
        return self.lc.audit.records()

    def events(self) -> list[str]:
        return [r["event_type"] for r in self.records()]

    def slots(self) -> list[Path]:
        return [self.state_dir / f"inference-lifecycle.v1.{s}" for s in "AB"]

    def body(self) -> dict:
        return self.lc.journal.load()[1]

    def close(self) -> None:
        for store in self.stores:
            if store.lifecycle is not None:
                store.lifecycle.owner.release()
            else:
                store.close_lifecycle()
        self.gateway.close()
        shutil.rmtree(self.dir, ignore_errors=True)
