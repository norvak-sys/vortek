"""RTDI-03: Integrierte Validierung der Cognitive-Context-Bridge.

Offline-Tests mit einem lokalen Loopback-Mock-Adapter (kein Desktop, keine GPU,
kein Modell, keine Cloud) und ein Live-Vertragstest gegen den echten RTDI-Adapter
(`rtdi-probe serve`) mit der isolierten Testanwendung `rtdi-testapp.exe`.

Keine produktiven Desktop-Aktionen: der Live-Test steuert ausschliesslich die
Testanwendung und beendet sie danach wieder.
"""

from __future__ import annotations

if __name__ == "__main__":
    import _isolate  # noqa: F401,E402 - direkter Aufruf: Profilisolation
import copy
import json
import os
import socket
import subprocess
import sys
import threading
import time
import unittest
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parent.parent
if str(REPO_ROOT) not in sys.path:
    sys.path.insert(0, str(REPO_ROOT))

from evolution_platform.vortek.desktop import (  # noqa: E402
    DesktopAdapterClient,
    DesktopContextBridge,
    DesktopError,
    detect_desktop_question,
    make_desktop_bridge_from_env,
    parse_loopback_addr,
    parse_listen_line,
    validate_desktop_context,
)
from tests.test_ca05_live_cognitive_runtime import make_env  # noqa: E402

TOKEN = "rtdi03-test-token-0123456789"
OWNER = "rtdi-testapp.exe"


# ---------------------------------------------------------------------------
# Fixtures
# ---------------------------------------------------------------------------


def element(
    name: str,
    *,
    role: str = "Button",
    runtime_id=(42, 501),
    automation_id="101",
    interactive: bool = True,
    actionable: bool = True,
    enabled: bool = True,
    bounds=None,
    relevance: int = 60,
    hwnd: int = 1001,
    pid: int = 4242,
    process: str = OWNER,
    **extra,
) -> dict:
    item = {
        "schema": "vortek.rtdi.ui-ref.v1",
        "window_hwnd": hwnd,
        "pid": pid,
        "process_name": process,
        "runtime_id": list(runtime_id) if runtime_id is not None else None,
        "control_type": 50000,
        "role": role,
        "automation_id": automation_id,
        "name": name,
        "bounds": bounds or {"left": 10, "top": 10, "right": 210, "bottom": 46},
        "enabled": enabled,
        "interactive": interactive,
        "actionable": actionable,
        "has_focus": False,
        "relevance": relevance,
        "reason": "interactive",
    }
    item.update(extra)
    return item


def default_elements() -> list[dict]:
    return [
        element("Aktion ausführen", runtime_id=(42, 501), automation_id="101", relevance=80),
        element(
            "Zähler: 0",
            role="Text",
            runtime_id=(42, 502),
            automation_id=None,
            interactive=False,
            actionable=False,
            relevance=30,
        ),
        element(
            "Eingabefeld",
            role="Edit",
            runtime_id=(42, 503),
            automation_id="103",
            actionable=False,
            relevance=45,
        ),
        element(
            "Deaktiviert",
            runtime_id=(42, 504),
            automation_id="104",
            enabled=False,
            actionable=False,
            relevance=40,
        ),
    ]


def make_context(
    *,
    seq: int = 1,
    hwnd: int = 1001,
    pid: int = 4242,
    title: str = "RTDI Test App (Controlled Target)",
    process: str = OWNER,
    captured_at_ms: int | None = None,
    age_ms: int = 10,
    freshness: str = "fresh",
    local_only: bool = True,
    elements: list[dict] | None = None,
    budget_elements: int = 16,
    stale_after_ms: int = 3000,
    foreground: dict | None = None,
    default_foreground: bool = True,
) -> dict:
    now_ms = int(time.time() * 1000) if captured_at_ms is None else captured_at_ms
    selected = copy.deepcopy(default_elements() if elements is None else elements)
    for item in selected:
        item.setdefault("bounds", {"left": 10, "top": 10, "right": 210, "bottom": 46})
    if foreground is None and default_foreground:
        foreground = {
            "hwnd": hwnd,
            "title": title,
            "class_name": "RTDITestWindow",
            "pid": pid,
            "process_name": process,
            "bounds": {"left": 100, "top": 100, "right": 700, "bottom": 500},
            "visible": True,
        }
    return {
        "schema": "vortek.rtdi.desktop-context.v1",
        "seq": seq,
        "captured_at_unix_ms": now_ms,
        "age_ms": age_ms,
        "stale_after_ms": stale_after_ms,
        "freshness": freshness,
        "policy": {
            "budget_elements": budget_elements,
            "stale_after_ms": stale_after_ms,
            "local_only": local_only,
        },
        "foreground": foreground,
        "monitor": {
            "device": r"\\.\DISPLAY1",
            "bounds": {"left": 0, "top": 0, "right": 2560, "bottom": 1440},
            "work_area": {"left": 0, "top": 0, "right": 2560, "bottom": 1400},
            "dpi": 96,
            "scale_percent": 100,
            "primary": True,
        },
        "monitors": [],
        "selected": selected,
        "summary": {
            "total_elements": len(selected),
            "selected_elements": len(selected),
            "omitted_elements": 0,
            "password_elements_excluded": 1,
            "snapshot_truncated": False,
        },
        "changes": [],
        "warnings": [],
        "vision_ready": True,
    }


def make_action_request(target: dict, *, action: str = "invoke", value=None, request_id: str = "req-1") -> dict:
    return {
        "schema": "vortek.rtdi.action-request.v1",
        "request_id": request_id,
        "target": copy.deepcopy(target),
        "action": action,
        "value": value,
        "dry_run": False,
        "confirmed": False,
        "reason": None,
    }


def make_action_result(action_request: dict, *, status: str, block_reason=None, verified: bool = False, detail: str = "") -> dict:
    return {
        "schema": "vortek.rtdi.action-result.v1",
        "request_id": action_request.get("request_id", ""),
        "action": action_request.get("action", "invoke"),
        "status": status,
        "dry_run": bool(action_request.get("dry_run")),
        "confirmed": bool(action_request.get("confirmed")),
        "block_reason": block_reason,
        "target": action_request.get("target"),
        "window_title": "RTDI Test App (Controlled Target)",
        "pre_digest": None,
        "post_digest": None,
        "detail": detail or None,
        "verification": {
            "attempted": status == "executed",
            "verified": verified,
            "change_detected": verified,
            "detail": "element semantic change detected (1): Text 'Zähler: 0' -> 'Zähler: 1'"
            if verified
            else ("dry run only" if status == "dry_run" else "not verified"),
            "changed_elements": ["Text 'Zähler: 0' -> 'Zähler: 1'"] if verified else [],
        },
        "elapsed_ms": 12,
        "user_priority": False,
        "captured_at_unix_ms": int(time.time() * 1000),
    }


# ---------------------------------------------------------------------------
# Local loopback mock adapter (JSONL protocol, one request per connection)
# ---------------------------------------------------------------------------


class FakeAdapter:
    """Loopback-Testserver mit steuerbaren Antworten und Aufrufzaehlern."""

    def __init__(self, port: int = 0) -> None:
        self.token = TOKEN
        self.context_payload: dict = make_context()
        self.context_error: tuple[str, str] | None = None
        self.resolve_payload: dict = {
            "schema": "vortek.rtdi.reference-check.v1",
            "valid": True,
        }
        self.resolve_error: tuple[str, str] | None = None
        self.confirmed_result: dict | None = None
        self.dry_run_result: dict | None = None
        self.act_error: tuple[str, str] | None = None
        self.methods: list[str] = []
        self.context_params: list[dict] = []
        self.resolve_refs: list[dict] = []
        self.act_requests: list[dict] = []
        self._sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        self._sock.bind(("127.0.0.1", port))
        self._sock.listen(8)
        self._sock.settimeout(0.2)
        self._stop = threading.Event()
        self._thread = threading.Thread(target=self._serve, name="fake-rtdi-adapter", daemon=True)
        self._thread.start()

    @property
    def port(self) -> int:
        return int(self._sock.getsockname()[1])

    @property
    def addr(self) -> str:
        return f"127.0.0.1:{self.port}"

    def _serve(self) -> None:
        while not self._stop.is_set():
            try:
                conn, _ = self._sock.accept()
            except socket.timeout:
                continue
            except OSError:
                break
            try:
                with conn:
                    conn.settimeout(1.0)
                    data = b""
                    while b"\n" not in data:
                        chunk = conn.recv(65536)
                        if not chunk:
                            break
                        data += chunk
                    if not data.strip():
                        continue
                    reply = self._handle_line(data.split(b"\n", 1)[0].decode("utf-8"))
                    conn.sendall((json.dumps(reply, ensure_ascii=False) + "\n").encode("utf-8"))
            except OSError:
                continue

    def _handle_line(self, line: str) -> dict:
        try:
            request = json.loads(line)
        except Exception:
            return {"schema": "vortek.rtdi.adapter-error.v1", "id": "", "ok": False, "error": "invalid_json"}
        request_id = str(request.get("id") or "")
        if request.get("token") != self.token:
            return {
                "schema": "vortek.rtdi.adapter-error.v1",
                "id": request_id,
                "ok": False,
                "error": "unauthorized",
            }
        method = request.get("method")
        params = request.get("params") if isinstance(request.get("params"), dict) else {}
        self.methods.append(method)
        result = None
        if method == "ping":
            result = {"pong": True}
        elif method == "context":
            self.context_params.append(copy.deepcopy(params))
            if self.context_error is not None:
                return {
                    "schema": "vortek.rtdi.adapter-error.v1",
                    "id": request_id,
                    "ok": False,
                    "error": self.context_error[0],
                    "detail": self.context_error[1],
                }
            payload = copy.deepcopy(self.context_payload)
            requested = int(params.get("budget", 16))
            payload["policy"]["budget_elements"] = min(
                payload["policy"]["budget_elements"], requested
            )
            payload["selected"] = payload["selected"][:requested]
            payload["summary"]["selected_elements"] = len(payload["selected"])
            payload["summary"]["omitted_elements"] = max(0, 30 - len(payload["selected"]))
            result = payload
        elif method == "resolve":
            ref = params.get("ui_ref")
            self.resolve_refs.append(copy.deepcopy(ref))
            if self.resolve_error is not None:
                return {
                    "schema": "vortek.rtdi.adapter-error.v1",
                    "id": request_id,
                    "ok": False,
                    "error": self.resolve_error[0],
                    "detail": self.resolve_error[1],
                }
            result = copy.deepcopy(self.resolve_payload)
        elif method == "act":
            action_request = copy.deepcopy(params.get("action_request") or {})
            self.act_requests.append(action_request)
            if self.act_error is not None:
                return {
                    "schema": "vortek.rtdi.adapter-error.v1",
                    "id": request_id,
                    "ok": False,
                    "error": self.act_error[0],
                    "detail": self.act_error[1],
                }
            if action_request.get("dry_run"):
                result = copy.deepcopy(self.dry_run_result) or make_action_result(
                    action_request, status="dry_run", detail="target_resolved"
                )
            else:
                result = copy.deepcopy(self.confirmed_result) or make_action_result(
                    action_request, status="executed", verified=True, detail="invoke executed"
                )
        else:
            return {
                "schema": "vortek.rtdi.adapter-error.v1",
                "id": request_id,
                "ok": False,
                "error": "unsupported_method",
            }
        return {
            "schema": "vortek.rtdi.adapter-reply.v1",
            "id": request_id,
            "ok": True,
            "result": result,
        }

    def close(self) -> None:
        self._stop.set()
        try:
            self._sock.close()
        except OSError:
            pass
        self._thread.join(timeout=1.0)


def make_bridge(adapter: FakeAdapter, *, read_only: bool = False, allowlist=None, **kwargs) -> DesktopContextBridge:
    client = DesktopAdapterClient(adapter.addr, TOKEN, timeout_s=1.0)
    return DesktopContextBridge(
        client,
        read_only=read_only,
        allowlist_processes=[OWNER] if allowlist is None and not read_only else (allowlist or []),
        **kwargs,
    )


class FreePort:
    """Reserve a loopback port without keeping it bound."""

    def __enter__(self) -> int:
        sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        sock.bind(("127.0.0.1", 0))
        port = int(sock.getsockname()[1])
        sock.close()
        return port

    def __exit__(self, *exc) -> bool:
        return False


# ---------------------------------------------------------------------------
# Offline integration tests
# ---------------------------------------------------------------------------


class TestDesktopQuestionDetection(unittest.TestCase):
    def test_detects_concrete_desktop_questions_only(self):
        cases = {
            "Welches Programm habe ich gerade geöffnet?": "active_program",
            "Welche Anwendung ist aktiv?": "active_program",
            "Which app is in the foreground?": "active_program",
            "Was sehe ich gerade?": "what_do_i_see",
            "Was ist auf dem Bildschirm?": "what_do_i_see",
            "What is on my screen?": "what_do_i_see",
            "Welche Einstellungen sind in diesem Fenster verfügbar?": "available_settings",
            "Welche Schaltflächen gibt es hier?": "available_settings",
            "Which options are available?": "available_settings",
            "Welcher Monitor und welche DPI-Skalierung?": "monitor",
            "Wo ist die Schaltfläche Aktion ausführen?": "find_element",
        }
        for text, expected in cases.items():
            with self.subTest(text=text):
                self.assertEqual(detect_desktop_question(text), expected)

        negatives = [
            "Wie hoch ist die CPU-Auslastung?",
            "Erzähl mir einen Witz",
            "Wie viel Grafikspeicher ist noch frei?",
            "",
            None,
            "Bitte prüfe kurz die Werte meiner Hardware",
        ]
        for text in negatives:
            with self.subTest(text=text):
                self.assertIsNone(detect_desktop_question(text))

    def test_loopback_address_and_listen_line_are_validated(self):
        self.assertEqual(parse_loopback_addr("127.0.0.1:43123"), ("127.0.0.1", 43123))
        self.assertEqual(parse_loopback_addr("localhost:1234"), ("127.0.0.1", 1234))
        for bad in ("0.0.0.0:1234", "192.168.1.5:1234", "example.com:80", "127.0.0.1:0", "127.0.0.1:99999", ""):
            with self.subTest(addr=bad):
                with self.assertRaises(ValueError):
                    parse_loopback_addr(bad)
        with self.assertRaises(ValueError):
            DesktopAdapterClient("127.0.0.1:43123", "short")
        line = json.dumps(
            {
                "schema": "vortek.rtdi.adapter-listen.v1",
                "addr": "127.0.0.1:43123",
                "local_only": True,
                "read_only": True,
                "allowlist_processes": [],
            }
        )
        self.assertTrue(parse_listen_line(line)["local_only"])
        with self.assertRaises(ValueError):
            parse_listen_line(line.replace('"local_only": true', '"local_only": false'))

    def test_env_bridge_defaults_fail_closed(self):
        self.assertIsNone(make_desktop_bridge_from_env({}))
        bridge = make_desktop_bridge_from_env(
            {"VORTEK_RTDI_ADAPTER_ADDR": "127.0.0.1:43123", "RTDI_ADAPTER_TOKEN": TOKEN}
        )
        self.assertIsNotNone(bridge)
        self.assertTrue(bridge.read_only)
        self.assertEqual(bridge.allowlist_processes, [])
        enabled = make_desktop_bridge_from_env(
            {
                "VORTEK_RTDI_ADAPTER_ADDR": "127.0.0.1:43123",
                "RTDI_ADAPTER_TOKEN": TOKEN,
                "VORTEK_RTDI_ENABLE_ACTIONS": "1",
                "VORTEK_RTDI_ALLOWLIST": "rtdi-testapp.exe",
            }
        )
        self.assertFalse(enabled.read_only)
        self.assertEqual(enabled.allowlist_processes, ["rtdi-testapp.exe"])
        with self.assertRaises(ValueError):
            make_desktop_bridge_from_env(
                {"VORTEK_RTDI_ADAPTER_ADDR": "127.0.0.1:43123", "RTDI_ADAPTER_TOKEN": "short"}
            )
        with self.assertRaises(ValueError):
            make_desktop_bridge_from_env(
                {
                    "VORTEK_RTDI_ADAPTER_ADDR": "192.168.1.5:43123",
                    "RTDI_ADAPTER_TOKEN": TOKEN,
                }
            )


class TestDesktopContextInRuntime(unittest.TestCase):
    def setUp(self) -> None:
        self.adapter = FakeAdapter()
        self.bridge = make_bridge(self.adapter)
        self.chat_calls = []

        def chat_handler(utterance, context):
            self.chat_calls.append((utterance, context))
            return 200, {"ok": True, "reply": "Chat-Antwort.", "spoken_reply": "Chat-Antwort."}

        (
            self.runtime,
            self.engine,
            self.activity,
            self.audit,
            self.auth,
            self.registry,
            self.presence,
            self.secret,
            self.principal,
        ) = make_env(desktop_bridge=self.bridge, chat_handler=chat_handler)

    def tearDown(self) -> None:
        self.adapter.close()

    def test_context_is_fetched_only_on_demand_for_desktop_questions(self):
        self.assertEqual(self.adapter.context_params, [])
        chat = self.runtime.run_turn(self.principal, "Erzähl mir einen Witz")
        self.assertEqual(chat["route"], "conversation_brain")
        self.assertEqual(chat["status"], "completed")
        self.assertEqual(self.adapter.context_params, [], "kein Kontextabruf ohne Desktop-Bedarf")

        system = self.runtime.run_turn(self.principal, "Wie hoch ist die CPU-Auslastung?")
        self.assertEqual(system["status"], "completed")
        self.assertEqual(self.adapter.context_params, [], "Systemfragen nutzen keinen Desktop-Kontext")

        events_before = len(self.activity.events())
        result = self.runtime.run_turn(self.principal, "Welches Programm habe ich gerade geöffnet?")
        self.assertEqual(result["status"], "completed")
        self.assertEqual(result["route"], "desktop_context")
        self.assertTrue(result["grounded"])
        self.assertFalse(result["executed"])
        self.assertEqual(len(self.adapter.context_params), 1)
        self.assertEqual(self.adapter.context_params[0].get("budget"), 16)
        self.assertEqual(self.adapter.context_params[0].get("stale_ms"), 3000)
        self.assertIn("RTDI Test App", result["text"])
        self.assertIn("rtdi-testapp.exe", result["text"])
        self.assertTrue(result["grounding"]["local_only"])
        self.assertFalse(result["grounding"]["cloud_used"])
        meta = result["desktop_context"]
        self.assertEqual(meta["schema"], "vortek.rtdi.desktop-context.v1")
        self.assertFalse(meta["cloud_used"])
        self.assertLessEqual(meta["bytes_used"], meta["bytes_budget"])
        self.assertNotIn("Passwort", json.dumps(meta, ensure_ascii=False))
        self.assertEqual(
            len(self.activity.events()),
            events_before,
            "Kontextabruf erzeugt keine Aktion in der Action Engine",
        )

    def test_what_do_i_see_and_settings_questions_use_bounded_context(self):
        many = [
            element(
                f"Schaltfläche {i}",
                runtime_id=(42, 600 + i),
                automation_id=str(200 + i),
                relevance=10 + i,
            )
            if i % 2 == 0
            else element(
                f"Feld {i}",
                role="Edit",
                runtime_id=(42, 600 + i),
                automation_id=str(200 + i),
                actionable=False,
                relevance=10 + i,
            )
            for i in range(30)
        ]
        many[0] = element("Aktion ausführen", runtime_id=(42, 501), automation_id="101", relevance=90)
        self.adapter.context_payload = make_context(elements=many, budget_elements=16)

        see = self.runtime.run_turn(self.principal, "Was sehe ich gerade?")
        self.assertEqual(see["status"], "completed")
        self.assertEqual(see["intent"], "what_do_i_see")
        self.assertIn("RTDI Test App", see["text"])
        self.assertLessEqual(see["desktop_context"]["bytes_used"], 1800)
        self.assertLessEqual(see["desktop_context"]["bytes_budget"], 1800)
        self.assertGreaterEqual(see["desktop_context"]["omitted_elements"], 14)
        self.assertLessEqual(len(see["desktop_context"]["facts"]), 24)
        self.assertEqual(self.adapter.context_params[-1]["budget"], 16)

        settings = self.runtime.run_turn(
            self.principal, "Welche Einstellungen sind in diesem Fenster verfügbar?"
        )
        self.assertEqual(settings["status"], "completed")
        self.assertEqual(settings["intent"], "available_settings")
        self.assertIn("Aktion ausführen", settings["text"])
        self.assertIn("interaktive Elemente", settings["text"])
        self.assertLessEqual(len(settings["desktop_context"]["element_refs"]), 16)
        for ref in settings["desktop_context"]["element_refs"]:
            self.assertEqual(ref["schema"], "vortek.rtdi.ui-ref.v1")

    def test_stale_context_is_rejected_and_not_used_for_answer(self):
        self.adapter.context_payload = make_context(freshness="stale", age_ms=9000)
        result = self.runtime.run_turn(self.principal, "Welches Programm habe ich gerade geöffnet?")
        self.assertEqual(result["status"], "rejected")
        self.assertEqual(result["error_code"], "desktop_context_stale")
        self.assertNotIn("RTDI Test App", result["text"])
        self.assertFalse(result["executed"])

        # Adapter claims fresh, but local age check against captured_at fails closed.
        self.adapter.context_payload = make_context(
            captured_at_ms=int(time.time() * 1000) - 6000, freshness="fresh", age_ms=1
        )
        result2 = self.runtime.run_turn(self.principal, "Was sehe ich gerade?")
        self.assertEqual(result2["status"], "rejected")
        self.assertEqual(result2["error_code"], "desktop_context_stale")
        self.assertNotIn("RTDI Test App", result2["text"])

    def test_privacy_boundaries_and_no_foreground_fail_closed(self):
        self.adapter.context_payload = make_context(local_only=False)
        result = self.runtime.run_turn(self.principal, "Was sehe ich gerade?")
        self.assertEqual(result["status"], "rejected")
        self.assertEqual(result["error_code"], "desktop_privacy_violation")
        self.assertNotIn("RTDI Test App", result["text"])

        bad_element = element(
            "Passwortfeld",
            role="Edit",
            runtime_id=(42, 777),
            automation_id="107",
            is_password=True,
        )
        self.adapter.context_payload = make_context(elements=[bad_element])
        result2 = self.runtime.run_turn(self.principal, "Was sehe ich gerade?")
        self.assertEqual(result2["status"], "rejected")
        self.assertEqual(result2["error_code"], "desktop_privacy_violation")

        redacted = element("<redacted>", role="Edit", runtime_id=(42, 778), automation_id="108")
        self.adapter.context_payload = make_context(elements=[redacted])
        result3 = self.runtime.run_turn(self.principal, "Was sehe ich gerade?")
        self.assertEqual(result3["status"], "rejected")
        self.assertEqual(result3["error_code"], "desktop_privacy_violation")

        self.adapter.context_payload = make_context(
            foreground=None, default_foreground=False, freshness="no_foreground"
        )
        result4 = self.runtime.run_turn(self.principal, "Welches Programm ist aktiv?")
        self.assertEqual(result4["status"], "rejected")
        self.assertEqual(result4["error_code"], "desktop_no_foreground")
        self.assertEqual(len(self.adapter.context_params), 4, "genau eine Anfrage je Turn, kein Retry")

    def test_context_validation_rejects_oversized_selection(self):
        context = make_context(elements=[element(f"E{i}", runtime_id=(42, i)) for i in range(5)])
        with self.assertRaises(DesktopError) as raised:
            validate_desktop_context(
                context, expected_budget=4, stale_ms=3000, now_ms=int(time.time() * 1000)
            )
        self.assertEqual(raised.exception.code, "desktop_context_invalid")
        with self.assertRaises(DesktopError) as raised2:
            self.bridge.fetch_context(budget=65)
        self.assertEqual(raised2.exception.code, "desktop_context_invalid")
        self.assertEqual(self.adapter.context_params, [])

    def test_adapter_unavailable_is_honest_and_reconnects_next_turn(self):
        with FreePort() as port:
            client = DesktopAdapterClient(f"127.0.0.1:{port}", TOKEN, timeout_s=0.4)
            bridge = DesktopContextBridge(client)
            runtime, *_rest = make_env(desktop_bridge=bridge)
            principal = _rest[-1]
            failed = runtime.run_turn(principal, "Was sehe ich gerade?")
            self.assertEqual(failed["status"], "failed")
            self.assertEqual(failed["error_code"], "desktop_unavailable")
            self.assertNotIn("RTDI Test App", failed["text"])

            adapter = FakeAdapter(port=port)
            try:
                recovered = runtime.run_turn(principal, "Was sehe ich gerade?")
                self.assertEqual(recovered["status"], "completed")
                self.assertEqual(recovered["route"], "desktop_context")
                self.assertIn("RTDI Test App", recovered["text"])
            finally:
                adapter.close()

    def test_adapter_errors_map_to_stable_codes_without_retry(self):
        self.adapter.context_error = ("unauthorized", "")
        rejected = self.runtime.run_turn(self.principal, "Was sehe ich gerade?")
        self.assertEqual(rejected["status"], "rejected")
        self.assertEqual(rejected["error_code"], "desktop_unauthorized")
        self.assertEqual(len(self.adapter.context_params), 1)

        self.adapter.context_error = ("backend_error", "uia failed")
        failed = self.runtime.run_turn(self.principal, "Was sehe ich gerade?")
        self.assertEqual(failed["status"], "failed")
        self.assertEqual(failed["error_code"], "desktop_adapter_error")
        self.assertEqual(len(self.adapter.context_params), 2, "kein automatischer Retry")


class TestDesktopActionIntegration(unittest.TestCase):
    def setUp(self) -> None:
        self.adapter = FakeAdapter()
        self.bridge = make_bridge(self.adapter)
        (
            self.runtime,
            self.engine,
            self.activity,
            self.audit,
            self.auth,
            self.registry,
            self.presence,
            self.secret,
            self.principal,
        ) = make_env(desktop_bridge=self.bridge)

    def tearDown(self) -> None:
        self.adapter.close()

    def _target(self, **overrides) -> dict:
        ref = element("Aktion ausführen", runtime_id=(42, 501), automation_id="101")
        ref.update(overrides)
        return ref

    def test_unapproved_action_is_only_dry_run_and_never_executes(self):
        request = make_action_request(self._target())
        result = self.runtime.run_desktop_action(self.principal, request, approved=False)
        self.assertEqual(result["status"], "completed")
        self.assertFalse(result["executed"])
        self.assertEqual(result["desktop_action"]["status"], "confirmation_required")
        self.assertTrue(result["desktop_action"]["user_confirmation_required"])
        self.assertTrue(result["desktop_action"]["dry_run"])
        self.assertEqual(len(self.adapter.act_requests), 1)
        sent = self.adapter.act_requests[0]
        self.assertTrue(sent["dry_run"])
        self.assertFalse(sent["confirmed"])
        self.assertEqual(self.adapter.resolve_refs, [], "ohne Freigabe keine Ausfuehrung, keine Zielauflösung noetig")
        self.assertIn("Bestaetigung erforderlich", result["text"])

    def test_approved_action_rechecks_identity_and_reports_verification(self):
        request = make_action_request(self._target())
        result = self.runtime.run_desktop_action(self.principal, request, approved=True)
        self.assertEqual(result["status"], "completed")
        self.assertTrue(result["executed"])
        self.assertTrue(result["desktop_action"]["verified"])
        self.assertTrue(result["desktop_action"]["verification"]["changed_elements"])
        self.assertIn("Zähler", result["text"])
        self.assertEqual(len(self.adapter.context_params), 1, "frische Kontextpruefung vor Ausfuehrung")
        self.assertEqual(len(self.adapter.resolve_refs), 1, "frische Referenzaufloesung vor Ausfuehrung")
        self.assertEqual(self.adapter.resolve_refs[0]["runtime_id"], [42, 501])
        self.assertEqual(len(self.adapter.act_requests), 1)
        sent = self.adapter.act_requests[0]
        self.assertFalse(sent["dry_run"])
        self.assertTrue(sent["confirmed"])
        self.assertTrue(result["grounding"]["performed"])
        self.assertFalse(result["grounding"]["cloud_used"])

    def test_window_change_and_invalid_reference_block_before_execution(self):
        request = make_action_request(self._target())
        # Window switched: foreground hwnd differs from the target's window.
        self.adapter.context_payload = make_context(hwnd=2002, pid=9001, title="Anderes Fenster")
        changed = self.runtime.run_desktop_action(self.principal, request, approved=True)
        self.assertEqual(changed["status"], "rejected")
        self.assertEqual(changed["error_code"], "window_changed")
        self.assertEqual(changed["desktop_action"]["status"], "blocked")
        self.assertFalse(changed["executed"])
        self.assertEqual(self.adapter.act_requests, [], "bei Fensterwechsel wird kein act gesendet")
        self.assertEqual(self.adapter.resolve_refs, [])

        # Same window, but the element reference is no longer valid.
        self.adapter.context_payload = make_context()
        self.adapter.resolve_payload = {
            "schema": "vortek.rtdi.reference-check.v1",
            "valid": False,
            "reason": "element_gone",
        }
        stale = self.runtime.run_desktop_action(self.principal, request, approved=True)
        self.assertEqual(stale["status"], "rejected")
        self.assertEqual(stale["error_code"], "element_gone")
        self.assertFalse(stale["executed"])
        self.assertEqual(self.adapter.act_requests, [])

    def test_action_failure_is_not_retried(self):
        request = make_action_request(self._target())
        self.adapter.confirmed_result = make_action_result(
            request, status="failed", block_reason="verification_failed", verified=False
        )
        result = self.runtime.run_desktop_action(self.principal, request, approved=True)
        self.assertEqual(result["status"], "failed")
        self.assertFalse(result["executed"])
        self.assertEqual(len(self.adapter.act_requests), 1, "keine automatische Wiederholung")
        self.assertEqual(result["desktop_action"]["block_reason"], "verification_failed")
        self.assertIn("keine automatische Wiederholung", result["text"])

    def test_cancellation_blocks_action_before_any_request(self):
        request = make_action_request(self._target())
        cancel = threading.Event()
        cancel.set()
        result = self.runtime.run_desktop_action(self.principal, request, approved=True, cancel_event=cancel)
        self.assertEqual(result["status"], "cancelled")
        self.assertEqual(result["error_code"], "user_cancel")
        self.assertFalse(result["executed"])
        self.assertEqual(self.adapter.context_params, [])
        self.assertEqual(self.adapter.act_requests, [])

    def test_read_only_and_allowlist_block_actions_locally(self):
        readonly_bridge = make_bridge(self.adapter, read_only=True)
        runtime, *_rest = make_env(desktop_bridge=readonly_bridge)
        principal = _rest[-1]
        blocked = runtime.run_desktop_action(
            principal, make_action_request(self._target()), approved=True
        )
        self.assertEqual(blocked["status"], "rejected")
        self.assertEqual(blocked["error_code"], "action_not_allowed")
        self.assertEqual(self.adapter.act_requests, [])

        wrong_allow = make_bridge(self.adapter, allowlist=["other.exe"])
        runtime2, *_rest2 = make_env(desktop_bridge=wrong_allow)
        principal2 = _rest2[-1]
        blocked2 = runtime2.run_desktop_action(
            principal2, make_action_request(self._target()), approved=True
        )
        self.assertEqual(blocked2["status"], "rejected")
        self.assertEqual(blocked2["error_code"], "process_not_allowed")
        self.assertEqual(self.adapter.act_requests, [])

    def test_invalid_action_request_and_unauthenticated_principal_fail_closed(self):
        bad = make_action_request(self._target(), action="shell_exec")
        result = self.runtime.run_desktop_action(self.principal, bad, approved=True)
        self.assertEqual(result["status"], "rejected")
        self.assertEqual(result["error_code"], "desktop_action_invalid")
        self.assertEqual(self.adapter.act_requests, [])

        unauth = self.runtime.run_desktop_action(
            None, make_action_request(self._target()), approved=True
        )
        self.assertEqual(unauth["status"], "rejected")
        self.assertFalse(unauth["executed"])
        self.assertEqual(self.adapter.act_requests, [])

    def test_set_value_requires_string_value_and_keeps_target_reference(self):
        target = element("Eingabefeld", role="Edit", runtime_id=(42, 503), automation_id="103", actionable=False)
        request = make_action_request(target, action="set_value", value="Hallo RTDI")
        self.adapter.confirmed_result = make_action_result(request, status="executed", verified=True)
        result = self.runtime.run_desktop_action(self.principal, request, approved=True)
        self.assertEqual(result["status"], "completed")
        self.assertTrue(result["executed"])
        self.assertEqual(self.adapter.act_requests[0]["value"], "Hallo RTDI")
        self.assertEqual(self.adapter.act_requests[0]["action"], "set_value")

        too_long = make_action_request(target, action="set_value", value="x" * 300)
        blocked = self.runtime.run_desktop_action(self.principal, too_long, approved=True)
        self.assertEqual(blocked["status"], "rejected")
        self.assertEqual(blocked["error_code"], "desktop_action_invalid")
        self.assertEqual(len(self.adapter.act_requests), 1)


# ---------------------------------------------------------------------------
# Live contract test against the real RTDI adapter and the isolated test app
# ---------------------------------------------------------------------------


def _find_rtdi_binaries() -> Path | None:
    for sub in ("release", "debug"):
        directory = REPO_ROOT / "rtdi" / "target" / sub
        if (directory / "rtdi-probe.exe").is_file() and (directory / "rtdi-testapp.exe").is_file():
            return directory
    return None


def _find_visible_windows_for_pid(pid: int) -> list[int]:
    import ctypes
    from ctypes import wintypes

    user32 = ctypes.windll.user32
    result: list[int] = []

    @ctypes.WINFUNCTYPE(wintypes.BOOL, wintypes.HWND, wintypes.LPARAM)
    def enum_proc(hwnd, _lparam):
        if user32.IsWindowVisible(hwnd):
            window_pid = wintypes.DWORD()
            user32.GetWindowThreadProcessId(hwnd, ctypes.byref(window_pid))
            if window_pid.value == pid:
                result.append(int(hwnd))
        return True

    user32.EnumWindows(enum_proc, 0)
    return result


@unittest.skipUnless(sys.platform == "win32", "RTDI adapter is Windows-only")
class TestRTDI03LiveContract(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        cls.bin_dir = _find_rtdi_binaries()
        if cls.bin_dir is None:
            raise unittest.SkipTest("rtdi-probe.exe / rtdi-testapp.exe not built (run cargo build --offline)")

    def setUp(self) -> None:
        self.app = None
        self.server = None
        self.adapter = None

    def tearDown(self) -> None:
        self._stop_server()
        self._stop_app()
        if self.adapter is not None:
            self.adapter.close()

    def _stop_app(self) -> None:
        if self.app is not None:
            try:
                self.app.terminate()
                self.app.wait(timeout=5)
            except Exception:
                try:
                    self.app.kill()
                except Exception:
                    pass
            self.app = None

    def _stop_server(self) -> None:
        if self.server is not None:
            try:
                self.server.terminate()
                self.server.wait(timeout=5)
            except Exception:
                try:
                    self.server.kill()
                except Exception:
                    pass
            self.server = None

    def _start_app(self) -> int:
        self.app = subprocess.Popen(
            [str(self.bin_dir / "rtdi-testapp.exe")],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        deadline = time.monotonic() + 8.0
        while time.monotonic() < deadline:
            windows = _find_visible_windows_for_pid(self.app.pid)
            if windows:
                return windows[0]
            time.sleep(0.05)
        self.fail("rtdi-testapp window did not appear")

    def _start_server(self, hwnd: int, *, enable_actions: bool = True) -> dict:
        env = dict(os.environ)
        env["RTDI_ADAPTER_TOKEN"] = TOKEN
        args = [
            str(self.bin_dir / "rtdi-probe.exe"),
            "serve",
            "--port",
            "0",
            "--hwnd",
            str(hwnd),
            "--stale-ms",
            "5000",
        ]
        if enable_actions:
            args += ["--enable-actions", "--allow-process", "rtdi-testapp.exe"]
        self.server = subprocess.Popen(
            args,
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            text=True,
            encoding="utf-8",
            env=env,
        )
        line = self.server.stdout.readline()
        if not line:
            self.fail("rtdi-probe serve did not print a listen line")
        return parse_listen_line(line)

    def test_live_context_questions_and_controlled_action(self):
        hwnd = self._start_app()
        listen = self._start_server(hwnd, enable_actions=True)
        self.assertTrue(listen["addr"].startswith("127.0.0.1:"))
        self.assertFalse(listen["read_only"])
        self.assertEqual(listen["allowlist_processes"], ["rtdi-testapp.exe"])

        client = DesktopAdapterClient(listen["addr"], TOKEN, timeout_s=2.0)
        bridge = DesktopContextBridge(
            client,
            read_only=False,
            allowlist_processes=["rtdi-testapp.exe"],
            stale_ms=5000,
        )
        runtime, _engine, activity, _audit, _auth, _reg, _presence, _secret, principal = make_env(
            desktop_bridge=bridge,
            chat_handler=lambda u, c: (200, {"ok": True, "reply": "Chat.", "spoken_reply": "Chat."}),
        )

        # 1. Context question and answer handoff (active window, process, local_only).
        active = runtime.run_turn(principal, "Welches Programm habe ich gerade geöffnet?")
        self.assertEqual(active["status"], "completed", active.get("text"))
        self.assertEqual(active["route"], "desktop_context")
        self.assertIn("RTDI Test App", active["text"])
        self.assertIn("rtdi-testapp.exe", active["text"])
        self.assertTrue(active["grounding"]["local_only"])
        self.assertFalse(active["grounding"]["cloud_used"])
        self.assertFalse(active["executed"])
        facts_blob = json.dumps(active["desktop_context"], ensure_ascii=False)
        self.assertNotIn("Passwort", facts_blob)
        self.assertNotIn("<redacted>", facts_blob)
        self.assertLessEqual(active["desktop_context"]["bytes_used"], 1800)

        # 2. "What do I see" and "Which settings are available".
        see = runtime.run_turn(principal, "Was sehe ich gerade?")
        self.assertEqual(see["status"], "completed", see.get("text"))
        self.assertEqual(see["intent"], "what_do_i_see")
        self.assertIn("RTDI Test App", see["text"])
        self.assertIn("Aktion ausführen", see["text"])

        settings = runtime.run_turn(
            principal, "Welche Einstellungen sind in diesem Fenster verfügbar?"
        )
        self.assertEqual(settings["status"], "completed", settings.get("text"))
        self.assertEqual(settings["intent"], "available_settings")
        self.assertIn("Aktion ausführen", settings["text"])
        self.assertIn("Deaktiviert", settings["text"])
        self.assertNotIn("Passwort", settings["text"])

        # Fresh context for the action target.
        context = bridge.fetch_context()
        button = next(
            item for item in context["selected"] if item["name"] == "Aktion ausführen"
        )
        target_ref = {
            key: button[key]
            for key in (
                "schema",
                "window_hwnd",
                "pid",
                "process_name",
                "runtime_id",
                "control_type",
                "role",
                "automation_id",
                "name",
            )
        }
        self.assertEqual(target_ref["schema"], "vortek.rtdi.ui-ref.v1")

        # 3. Rejection: without explicit approval only a dry-run is sent.
        unapproved = runtime.run_desktop_action(
            principal, make_action_request(target_ref, request_id="live-1"), approved=False
        )
        self.assertEqual(unapproved["status"], "completed", unapproved.get("text"))
        self.assertFalse(unapproved["executed"])
        self.assertEqual(unapproved["desktop_action"]["status"], "confirmation_required")
        self.assertTrue(unapproved["desktop_action"]["dry_run"])

        # Still unchanged after dry-run (wider budget to include the counter label).
        ctx_unchanged = bridge.fetch_context(budget=32)
        self.assertTrue(
            any("Zähler: 0" in item.get("name", "") for item in ctx_unchanged["selected"]),
            ctx_unchanged["selected"],
        )

        # 4. Approval: revalidated target executes and is verified with an element delta.
        approved = runtime.run_desktop_action(
            principal, make_action_request(target_ref, request_id="live-2"), approved=True
        )
        self.assertEqual(approved["status"], "completed", approved.get("text"))
        self.assertTrue(approved["executed"])
        action_result = approved["desktop_action"]["result"]
        self.assertEqual(action_result["status"], "executed")
        self.assertTrue(action_result["verification"]["verified"])
        self.assertTrue(approved["desktop_action"]["verified"])
        self.assertIn("Zähler", approved["text"])
        changed = action_result["verification"].get("changed_elements") or []
        self.assertTrue(any("Zähler" in entry for entry in changed), changed)

        ctx_after = bridge.fetch_context(budget=32)
        self.assertTrue(
            any("Zähler: 1" in item.get("name", "") for item in ctx_after["selected"]),
            ctx_after["selected"],
        )

        # 5. Invalid reference is detected before execution (wrong runtime id).
        stale_ref = copy.deepcopy(target_ref)
        stale_ref["runtime_id"] = [9_999_999]
        invalid = runtime.run_desktop_action(
            principal, make_action_request(stale_ref, request_id="live-3"), approved=True
        )
        self.assertEqual(invalid["status"], "rejected", invalid.get("text"))
        self.assertFalse(invalid["executed"])
        self.assertEqual(invalid["desktop_action"]["status"], "blocked")
        self.assertIn(invalid["error_code"], ("element_gone", "element_changed"))

        # 6. Window switch / window closed makes old references invalid (fail-closed).
        self._stop_app()
        time.sleep(0.3)
        gone_question = runtime.run_turn(principal, "Was sehe ich gerade?")
        self.assertEqual(gone_question["status"], "rejected")
        self.assertIn(
            gone_question["error_code"],
            ("desktop_no_foreground", "desktop_context_stale", "desktop_unavailable"),
        )
        gone_action = runtime.run_desktop_action(
            principal, make_action_request(target_ref, request_id="live-4"), approved=True
        )
        self.assertEqual(gone_action["status"], "rejected")
        self.assertFalse(gone_action["executed"])
        self.assertEqual(activity.events(), [], "Live-Test fuehrt keine VORTEK-Action-Engine-Aktionen aus")

        # 7. Read-only adapter refuses actions even if the client asks.
        self._stop_server()
        hwnd2 = self._start_app()
        readonly_listen = self._start_server(hwnd2, enable_actions=False)
        self.assertTrue(readonly_listen["read_only"])
        bridge_ro = DesktopContextBridge(
            DesktopAdapterClient(readonly_listen["addr"], TOKEN, timeout_s=2.0),
            read_only=False,
            allowlist_processes=["rtdi-testapp.exe"],
            stale_ms=5000,
        )
        runtime_ro, _e, _a, _au, _au2, _r, _p, _s, principal_ro = make_env(desktop_bridge=bridge_ro)
        ctx_ro = bridge_ro.fetch_context()
        button_ro = next(item for item in ctx_ro["selected"] if item["name"] == "Aktion ausführen")
        target_ro = {key: button_ro[key] for key in target_ref}
        refused = runtime_ro.run_desktop_action(
            principal_ro, make_action_request(target_ro, request_id="live-5"), approved=True
        )
        self.assertEqual(refused["status"], "rejected")
        self.assertEqual(refused["error_code"], "action_not_allowed")
        self.assertFalse(refused["executed"])


if __name__ == "__main__":
    unittest.main(verbosity=2)
