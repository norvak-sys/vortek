"""CA07-D1: Transport (B+C), Race-Haertung, Voice-SSE-Consumer. Offline, synthetisch.

Lokale Fixtures: ein SSE-Fixture-Server auf 127.0.0.1:0 (kein Voice-Engine-Prozess),
ein Plattform-Server auf 127.0.0.1:0 mit ersetztem Chat-Handler (kein Ollama, kein
Gateway). Keine produktiven Dienste, keine Modelle.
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
import unittest
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from types import SimpleNamespace
from unittest import mock

REPO_ROOT = Path(__file__).resolve().parent.parent
if str(REPO_ROOT) not in sys.path:
    sys.path.insert(0, str(REPO_ROOT))
if str(REPO_ROOT / "scripts") not in sys.path:
    sys.path.insert(0, str(REPO_ROOT / "scripts"))

from evolution_platform.resource_coordinator import ResourceCoordinator  # noqa: E402
from evolution_platform.runtime_manager import UnifiedRuntimeManager  # noqa: E402
from evolution_platform.server import create_platform_server  # noqa: E402
from evolution_platform.vortek import voice_adapter as va  # noqa: E402
from evolution_platform.vortek.audit import AuditLog, MemoryAuditBackend  # noqa: E402
from evolution_platform.vortek.presence import PresenceRuntime  # noqa: E402
from evolution_platform.vortek.voice_adapter import (  # noqa: E402
    VoiceEventAdapter,
    VoiceTurnCoordinator,
    is_valid_turn_id,
)
from evolution_platform.vortek.voice_sse import VoiceEventConsumer  # noqa: E402

from tests.test_e06a_platform import FakeOllama  # noqa: E402

VOICE_TOKEN = "voice-channel-token-" + "x" * 16
GENERAL_TOKEN = "general-platform-token-" + "y" * 8
JOKE = "Erzähl mir einen Witz"


def wait_for(pred, timeout=3.0):
    end = time.monotonic() + timeout
    while time.monotonic() < end:
        if pred():
            return True
        time.sleep(0.005)
    return pred()


def venv(seq, etype, **data):
    return {"proto": "ferrum.voice.v1", "type": etype, "seq": seq, "ts_ms": 0, "data": data}


def snap(seq):
    return venv(seq, "voice.snapshot", state="idle")


# ------------------------------------------------------------------ adapter
class HookLock:
    """RLock-Proxy: fuehrt nach der ersten Freigabe eine Aktion aus (deterministische
    Interleaving-Simulation: 'anderer Thread' tritt exakt hier dazwischen)."""

    def __init__(self, after_first_release):
        self._lock = threading.RLock()
        self._hook = after_first_release
        self._depth = 0
        self._fired = False

    def __enter__(self):
        self._lock.acquire()
        self._depth += 1
        return self

    def __exit__(self, *exc):
        self._depth -= 1
        self._lock.release()
        if self._depth == 0 and not self._fired and self._hook is not None:
            self._fired = True
            self._hook()
        return False


class TestAdapterRaces(unittest.TestCase):
    def test_d01_cancel_between_lookup_and_pending_registration_is_not_lost(self):
        presence = PresenceRuntime()
        adapter = VoiceEventAdapter(presence)
        cancel = threading.Event()
        # Nach dem ersten kritischen Abschnitt von handle_event tritt die
        # Reservierung dazwischen (alter Code: Lookup und Vormerkung waren zwei
        # getrennte Abschnitte -> Cancel ging verloren).
        adapter._lock = HookLock(lambda: adapter.claim_turn("v-race", cancel))
        adapter.handle_event(venv(1, "voice.barge_in", phase="detected", turnId="v-race"))
        self.assertTrue(cancel.is_set(), "Cancel ging zwischen Lookup und Pending-Registrierung verloren")

    def test_d02_pending_cancel_applies_on_claim_and_is_consumed_once(self):
        adapter = VoiceEventAdapter(PresenceRuntime())
        adapter.handle_event(venv(1, "voice.turn", phase="cancelled", turnId="v-early"))
        cancel = threading.Event()
        token, reason = adapter.claim_turn("v-early", cancel)
        self.assertIsNotNone(token)
        self.assertTrue(cancel.is_set())
        # Verbraucht: ein zweiter Turn mit derselben ID (nach Freigabe) erbt ihn nicht
        adapter.release_turn("v-early", token)
        cancel2 = threading.Event()
        token2, _ = adapter.claim_turn("v-early", cancel2)
        self.assertIsNotNone(token2)
        self.assertFalse(cancel2.is_set())

    def test_d03_duplicate_claim_is_atomic_under_parallel_requests(self):
        adapter = VoiceEventAdapter(PresenceRuntime())
        barrier = threading.Barrier(8)
        results = []

        def go():
            barrier.wait()
            results.append(adapter.claim_turn("v-dup", threading.Event()))

        threads = [threading.Thread(target=go) for _ in range(8)]
        for t in threads:
            t.start()
        for t in threads:
            t.join()
        winners = [r for r in results if r[0] is not None]
        self.assertEqual(len(winners), 1)
        self.assertEqual({r[1] for r in results if r[0] is None}, {"duplicate_turn"})
        self.assertEqual(adapter.mapped_turns(), 1)

    def test_d04_duplicate_request_cannot_release_the_originals_mapping(self):
        adapter = VoiceEventAdapter(PresenceRuntime())
        token, _ = adapter.claim_turn("v-own", threading.Event())
        loser, reason = adapter.claim_turn("v-own", threading.Event())
        self.assertIsNone(loser)
        self.assertEqual(reason, "duplicate_turn")
        # Falsches/fehlendes Token loest nichts
        self.assertFalse(adapter.release_turn("v-own", object()))
        self.assertEqual(adapter.mapped_turns(), 1)
        self.assertTrue(adapter.release_turn("v-own", token))
        self.assertEqual(adapter.mapped_turns(), 0)

    def test_d05_coordinator_rejects_duplicate_without_touching_the_original(self):
        calls = []

        class Bridge:
            def handle_turn(self, principal, text, **kw):
                calls.append(text)
                kw["on_turn_started"]("turn_x1")
                return {"status": "completed", "phase": "awaiting_audio"}

        presence = PresenceRuntime()
        adapter = VoiceEventAdapter(presence)
        coord = VoiceTurnCoordinator(Bridge(), adapter)
        first = coord.handle_voice_turn(object(), "v-1", "eins")
        second = coord.handle_voice_turn(object(), "v-1", "zwei")
        self.assertEqual(first["phase"], "awaiting_audio")
        self.assertEqual(second["error_code"], "duplicate_turn")
        self.assertEqual(calls, ["eins"])  # kein zweiter Runtime-Aufruf
        self.assertEqual(adapter.mapped_turns(), 1)  # Original bleibt zugeordnet

    def test_d06_id_validation_is_consistent_everywhere(self):
        good = ["v1700000000000-1", "turn_ab12", "a.b:c-d_e", "x" * 64]
        bad = ["", "x" * 65, "has space", "ä", "a/b", "crd_abc", "vpc_abc", "Bearer abc", None, 5, b"v1"]
        for v in good:
            self.assertTrue(is_valid_turn_id(v), v)
        for v in bad:
            self.assertFalse(is_valid_turn_id(v), repr(v))
        audit = AuditLog(MemoryAuditBackend(max_records=50))
        for v in good:
            audit.write_identity_rejection(
                channel="voice", reason_code="invalid_credential", credential_presented=True, format_valid=True, turn_ref=v
            )
        for v in good:
            self.assertIn(v, [r["request_id"] for r in audit.records()])
        n = len(audit.records())
        for v in ("x" * 65, "has space", "crd_abc"):
            audit.write_identity_rejection(
                channel="voice", reason_code="invalid_credential", credential_presented=True, format_valid=True, turn_ref=v
            )
        self.assertEqual([r["request_id"] for r in audit.records()[n:]], ["identity"] * 3)
        coord = VoiceTurnCoordinator(SimpleNamespace(handle_turn=None), VoiceEventAdapter(PresenceRuntime()))
        for v in bad:
            self.assertEqual(coord.handle_voice_turn(object(), v, "t")["error_code"], "voice_turn_invalid")

    def test_d07_rate_limited_audit_is_single_under_parallel_requests(self):
        audit = AuditLog(MemoryAuditBackend(max_records=200))
        auth = SimpleNamespace(authenticate=lambda *a, **k: (_ for _ in ()).throw(Exception("x")))
        coord = VoiceTurnCoordinator(
            SimpleNamespace(), VoiceEventAdapter(PresenceRuntime()), max_turns=2, window_s=60.0, auth_service=auth, audit_log=audit
        )
        barrier = threading.Barrier(16)

        def go(i):
            barrier.wait()
            coord.handle_voice_turn_with_credential("vpc_x_y", "s", "d", f"v{i}", "t")

        threads = [threading.Thread(target=go, args=(i,)) for i in range(16)]
        for t in threads:
            t.start()
        for t in threads:
            t.join()
        codes = [r["identity_rejection"]["reason_code"] for r in audit.records() if "identity_rejection" in r]
        self.assertEqual(codes.count("rate_limited"), 1)
        self.assertEqual(codes.count("invalid_credential") + codes.count("identity_invalid"), 2)

    def test_d08_capacity_never_evicts_active_turns_only_finished_ones(self):
        presence = PresenceRuntime()
        adapter = VoiceEventAdapter(presence, max_mappings=2)
        t1, _ = adapter.claim_turn("v-a", threading.Event())
        t2, _ = adapter.claim_turn("v-b", threading.Event())
        none, reason = adapter.claim_turn("v-c", threading.Event())
        self.assertIsNone(none)
        self.assertEqual(reason, "voice_capacity")
        # Beendeter Turn (Runtime-Turn unbekannt/inaktiv) darf verdraengt werden
        adapter.bind_turn("v-a", t1, "turn_finished")
        self.assertFalse(presence.is_turn_active("turn_finished"))
        tok, reason = adapter.claim_turn("v-c", threading.Event())
        self.assertIsNotNone(tok, reason)
        self.assertEqual(adapter.mapped_turns(), 2)

    def test_d09_cancel_all_sets_every_cancel_event_and_clears_mappings(self):
        adapter = VoiceEventAdapter(PresenceRuntime())
        evs = [threading.Event() for _ in range(3)]
        for i, e in enumerate(evs):
            adapter.claim_turn(f"v{i}", e)
        self.assertEqual(adapter.cancel_all(), 3)
        self.assertTrue(all(e.is_set() for e in evs))
        self.assertEqual(adapter.mapped_turns(), 0)


# ------------------------------------------------------------- consumer core
class TestConsumerSequence(unittest.TestCase):
    def make(self):
        got, losses = [], []
        c = VoiceEventConsumer(
            url="http://127.0.0.1:1/v1/voice/events", token="tok", handler=got.append, on_loss=losses.append
        )
        return c, got, losses

    def test_c01_snapshot_then_consecutive_events_are_delivered(self):
        c, got, losses = self.make()
        self.assertFalse(c.is_reliable())
        self.assertEqual(c.ingest(snap(10)), "snapshot")
        self.assertTrue(c.is_reliable())
        self.assertEqual(c.ingest(venv(11, "voice.turn", phase="start", turnId="v1")), "delivered")
        self.assertEqual(c.ingest(venv(12, "voice.turn", phase="final", turnId="v1")), "delivered")
        self.assertEqual([e["seq"] for e in got], [11, 12])
        self.assertEqual(losses, [])

    def test_c02_event_before_snapshot_is_not_delivered(self):
        c, got, _ = self.make()
        self.assertEqual(c.ingest(venv(5, "voice.barge_in", phase="detected", turnId="v1")), "invalid")
        self.assertEqual(got, [])

    def test_c03_duplicates_after_snapshot_are_dropped(self):
        c, got, _ = self.make()
        c.ingest(snap(10))
        self.assertEqual(c.ingest(venv(9, "voice.turn", phase="start", turnId="v1")), "duplicate")
        self.assertEqual(c.ingest(venv(10, "voice.turn", phase="start", turnId="v1")), "duplicate")
        self.assertEqual(got, [])

    def test_c04_gap_is_detected_cancels_turns_and_makes_channel_unreliable(self):
        c, got, losses = self.make()
        c.ingest(snap(10))
        c.ingest(venv(11, "voice.turn", phase="start", turnId="v1"))
        self.assertEqual(c.ingest(venv(13, "voice.barge_in", phase="detected", turnId="v1")), "gap")
        self.assertEqual(losses, ["seq_gap"])
        self.assertFalse(c.is_reliable())
        self.assertEqual([e["seq"] for e in got], [11])  # Luecken-Event nicht zugestellt
        # weitere Events bis zum Resync werden nicht zugestellt
        self.assertEqual(c.ingest(venv(14, "voice.turn", phase="final", turnId="v1")), "invalid")
        self.assertEqual(c.ingest(snap(14)), "snapshot")
        self.assertTrue(c.is_reliable())
        self.assertEqual(c.ingest(venv(15, "voice.turn", phase="start", turnId="v2")), "delivered")

    def test_c05_snapshot_in_stream_means_server_lag_or_restart_and_cancels_turns(self):
        c, _got, losses = self.make()
        c.ingest(snap(10))
        # CA07-D4A: auch ein Snapshot mit gleicher seq ist mitten im Strom ein
        # Verlust (Engine-status.seq hinkt dem Broadcast hinterher, Lag-Snapshot).
        self.assertEqual(c.ingest(snap(10)), "snapshot")
        self.assertEqual(losses, ["snapshot_resync"])
        losses.clear()
        self.assertEqual(c.ingest(snap(40)), "snapshot")  # Lag-Snapshot
        self.assertEqual(losses, ["snapshot_resync"])
        self.assertTrue(c.is_reliable())
        self.assertEqual(c.ingest(snap(3)), "snapshot")  # Engine-Neustart (seq zurueck)
        self.assertEqual(losses, ["snapshot_resync", "snapshot_resync"])

    def test_c06_missing_or_invalid_seq_is_treated_as_loss(self):
        for bad_seq in (None, "7", True, -1, 1.5):
            c, got, losses = self.make()
            c.ingest(snap(1))
            env = venv(2, "voice.turn", phase="start", turnId="v1")
            env["seq"] = bad_seq
            self.assertEqual(c.ingest(env), "loss")
            self.assertFalse(c.is_reliable())
            self.assertEqual(got, [])
            self.assertEqual(losses, ["seq_invalid"])

    def test_c07_handler_exception_does_not_break_the_channel(self):
        def boom(_e):
            raise RuntimeError("x")

        c = VoiceEventConsumer(url="http://127.0.0.1:1/e", token="t", handler=boom)
        c.ingest(snap(1))
        self.assertEqual(c.ingest(venv(2, "voice.turn", phase="start", turnId="v")), "delivered")
        self.assertTrue(c.is_reliable())
        self.assertEqual(c.counters["handler_errors"], 1)

    def test_c08_only_loopback_and_clean_token(self):
        for url in ("http://example.com:8788/e", "http://192.168.0.5:8788/e", "https://127.0.0.1:8788/e", "http://127.0.0.1/e"):
            with self.assertRaises(ValueError, msg=url):
                VoiceEventConsumer(url=url, token="t", handler=lambda e: None)
        with self.assertRaises(ValueError):
            VoiceEventConsumer(url="http://127.0.0.1:8788/e", token="a\r\nX: y", handler=lambda e: None)


# ----------------------------------------------------- consumer over a socket
class SseFixture:
    """Lokaler SSE-Fixture-Server. `plans`: je Verbindung eine Liste von Aktionen:
    ("event", envelope) | ("raw", bytes) | ("sleep", s) | ("close",)."""

    def __init__(self, plans, expect_token):
        self.plans = list(plans)
        self.expect_token = expect_token
        self.connections = 0
        self.auth_seen = []
        outer = self

        class H(BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def log_message(self, *a):
                pass

            def do_GET(self):
                outer.connections += 1
                outer.auth_seen.append(self.headers.get("Authorization"))
                if self.headers.get("Authorization") != f"Bearer {outer.expect_token}":
                    self.send_response(401)
                    self.send_header("Content-Length", "0")
                    self.end_headers()
                    return
                plan = outer.plans.pop(0) if outer.plans else [("sleep", 30.0)]
                self.send_response(200)
                self.send_header("Content-Type", "text/event-stream")
                self.send_header("Connection", "close")
                self.end_headers()
                for step in plan:
                    if step[0] == "event":
                        data = json.dumps(step[1])
                        self.wfile.write(f"event: {step[1]['type']}\ndata: {data}\n\n".encode())
                        self.wfile.flush()
                    elif step[0] == "raw":
                        self.wfile.write(step[1])
                        self.wfile.flush()
                    elif step[0] == "sleep":
                        time.sleep(step[1])
                    elif step[0] == "close":
                        self.close_connection = True
                        return
                self.close_connection = True

        self.httpd = ThreadingHTTPServer(("127.0.0.1", 0), H)
        self.httpd.daemon_threads = True
        self.port = self.httpd.server_port
        self.thread = threading.Thread(target=self.httpd.serve_forever, kwargs={"poll_interval": 0.05}, daemon=True)
        self.thread.start()

    def close(self):
        self.httpd.shutdown()
        self.httpd.server_close()


class TestConsumerSocket(unittest.TestCase):
    def test_s01_connects_with_bearer_syncs_snapshot_and_delivers_events(self):
        fx = SseFixture(
            [[("raw", b": keepalive\n\n"), ("event", snap(5)), ("event", venv(6, "voice.turn", phase="start", turnId="v1")), ("sleep", 5.0)]],
            "svc-token",
        )
        got = []
        c = VoiceEventConsumer(url=f"http://127.0.0.1:{fx.port}/v1/voice/events", token="svc-token", handler=got.append, reconnect_min_s=0.05)
        try:
            c.start()
            self.assertTrue(wait_for(lambda: c.is_reliable() and len(got) == 1))
            self.assertEqual(fx.auth_seen[0], "Bearer svc-token")
            self.assertEqual(got[0]["data"]["turnId"], "v1")
        finally:
            c.stop()
            fx.close()
        self.assertFalse(c.is_reliable())

    def test_s02_wrong_token_never_becomes_reliable(self):
        fx = SseFixture([], "other-token")
        c = VoiceEventConsumer(url=f"http://127.0.0.1:{fx.port}/e", token="svc-token", handler=lambda e: None, reconnect_min_s=0.05, reconnect_max_s=0.1)
        try:
            c.start()
            self.assertTrue(wait_for(lambda: fx.connections >= 2))
            self.assertFalse(c.is_reliable())
            self.assertEqual(c.last_error_code, "http_401")
        finally:
            c.stop()
            fx.close()

    def test_s03_unexpected_disconnect_cancels_turns_and_resyncs_via_new_snapshot(self):
        fx = SseFixture(
            [
                [("event", snap(1)), ("event", venv(2, "voice.turn", phase="start", turnId="v1")), ("close",)],
                [("event", snap(9)), ("sleep", 5.0)],
            ],
            "t",
        )
        losses = []
        got = []
        c = VoiceEventConsumer(url=f"http://127.0.0.1:{fx.port}/e", token="t", handler=got.append, on_loss=losses.append, reconnect_min_s=0.05, reconnect_max_s=0.1)
        try:
            c.start()
            self.assertTrue(wait_for(lambda: "connection_lost" in losses))
            self.assertTrue(wait_for(lambda: fx.connections >= 2 and c.is_reliable()))
            self.assertEqual(c.status()["last_seq"], 9)
            self.assertGreaterEqual(c.counters["reconnects"], 1)
        finally:
            c.stop()
            fx.close()

    def test_s04_gap_over_socket_drops_connection_and_resyncs(self):
        fx = SseFixture(
            [
                [("event", snap(1)), ("event", venv(2, "voice.turn", phase="start", turnId="v1")), ("event", venv(4, "voice.turn", phase="final", turnId="v1")), ("sleep", 5.0)],
                [("event", snap(7)), ("sleep", 5.0)],
            ],
            "t",
        )
        losses = []
        c = VoiceEventConsumer(url=f"http://127.0.0.1:{fx.port}/e", token="t", handler=lambda e: None, on_loss=losses.append, reconnect_min_s=0.05, reconnect_max_s=0.1)
        try:
            c.start()
            self.assertTrue(wait_for(lambda: "seq_gap" in losses))
            self.assertTrue(wait_for(lambda: fx.connections >= 2 and c.status()["last_seq"] == 7 and c.is_reliable()))
        finally:
            c.stop()
            fx.close()

    def test_s05_stalled_stream_times_out_and_is_not_reliable(self):
        fx = SseFixture([[("event", snap(1)), ("sleep", 5.0)], [("event", snap(2)), ("sleep", 5.0)]], "t")
        losses = []
        c = VoiceEventConsumer(url=f"http://127.0.0.1:{fx.port}/e", token="t", handler=lambda e: None, on_loss=losses.append, reconnect_min_s=0.05, reconnect_max_s=0.1, read_timeout_s=0.3)
        try:
            c.start()
            self.assertTrue(wait_for(lambda: "connection_lost" in losses, 4.0))
        finally:
            c.stop()
            fx.close()

    def test_s06_oversized_event_is_rejected_as_connection_error(self):
        fx = SseFixture([[("event", snap(1)), ("raw", b"data: " + b"x" * 300_000 + b"\n\n"), ("sleep", 2.0)], [("event", snap(2)), ("sleep", 5.0)]], "t")
        losses = []
        c = VoiceEventConsumer(url=f"http://127.0.0.1:{fx.port}/e", token="t", handler=lambda e: None, on_loss=losses.append, reconnect_min_s=0.05, reconnect_max_s=0.1)
        try:
            c.start()
            self.assertTrue(wait_for(lambda: "connection_lost" in losses, 4.0))
        finally:
            c.stop()
            fx.close()

    def test_s07_stop_terminates_thread_and_no_reconnect_after_stop(self):
        fx = SseFixture([[("event", snap(1)), ("sleep", 5.0)]], "t")
        c = VoiceEventConsumer(url=f"http://127.0.0.1:{fx.port}/e", token="t", handler=lambda e: None, reconnect_min_s=0.05)
        c.start()
        self.assertTrue(wait_for(c.is_reliable))
        c.stop()
        n = fx.connections
        time.sleep(0.3)
        self.assertEqual(fx.connections, n)
        self.assertEqual(c.status()["state"], "stopped")
        fx.close()


# ---------------------------------------------------------- platform route
def chat_ok(utterance, context):
    return 200, {"ok": True, "reply": "Ein Witz.", "spoken_reply": "Ein Witz gesprochen."}


class RouteBase(unittest.TestCase):
    chat = staticmethod(chat_ok)

    def setUp(self):
        # Test-Fixture: AD04-Entwicklungsmodus (kein Trust-State im Testlauf); der
        # Produktionsmodus bleibt fail-closed und ist hier nicht Prueffall.
        env = mock.patch.dict(os.environ, {"VORTEK_INTEGRITY_MODE": "development_unsigned"}, clear=False)
        env.start()
        self.addCleanup(env.stop)
        rc = ResourceCoordinator(
            ollama=FakeOllama(initial_loaded=[]),
            gpu_probe=lambda: {"available": False},
            mem_probe=lambda: {"total_mb": 32768, "available_mb": 20000, "used_mb": 12768, "load_pct": 39},
            cpu_probe=lambda: 9.0,
        )
        rt = UnifiedRuntimeManager(
            resource_coordinator=rc,
            gateway_port=1,
            voice_port=1,
            process_probe=lambda: [],
            port_probe=lambda: [],
            j04_probe=lambda: {"settings_found": False, "fresh": False, "age_ms": None, "signed_j04sig2": False, "error": "offline"},
        )
        self.server, self.token = create_platform_server(
            port=0, auth_token=GENERAL_TOKEN, resource_coordinator=rc, runtime_manager=rt, voice_channel_token=VOICE_TOKEN
        )
        self.store = self.server.state_store
        self.chat_calls = []
        self.store.cognitive_runtime._chat_handler = self._chat
        self.reliable = True
        self.store.voice_event_consumer = SimpleNamespace(is_reliable=lambda: self.reliable, stop=lambda: None)
        self.gateway_calls = []
        self.store.ask_jarvis = lambda **kw: self.gateway_calls.append(kw) or (200, {"ok": True})
        self.port = self.server.server_port
        self.thread = threading.Thread(target=self.server.serve_forever, kwargs={"poll_interval": 0.05}, daemon=True)
        self.thread.start()

    def tearDown(self):
        self.server.shutdown()
        self.server.server_close()
        self.thread.join(timeout=2.0)

    def _chat(self, utterance, context):
        self.chat_calls.append(utterance)
        return type(self).chat(utterance, context)

    def conn(self, timeout=8):
        return http.client.HTTPConnection("127.0.0.1", self.port, timeout=timeout)

    def ask(self, body, token=VOICE_TOKEN, path="/v1/jarvis/ask", timeout=8):
        c = self.conn(timeout)
        headers = {"Host": f"127.0.0.1:{self.port}", "Content-Type": "application/json"}
        if token is not None:
            headers["Authorization"] = f"Bearer {token}"
        c.request("POST", path, body=json.dumps(body).encode(), headers=headers)
        resp = c.getresponse()
        raw = resp.read().decode("utf-8", errors="replace")
        c.close()
        return resp.status, dict(resp.getheaders()), raw

    @staticmethod
    def events(raw):
        out = []
        for block in raw.split("\n\n"):
            for line in block.splitlines():
                if line.startswith("data:"):
                    out.append(json.loads(line[5:].strip()))
        return out

    def pstate(self):
        return self.store.presence_runtime.snapshot()


class TestRouteSecurity(RouteBase):
    def test_r01_general_token_is_not_accepted_and_failure_is_audited_without_token(self):
        status, _h, _raw = self.ask({"text": JOKE, "requestId": "v-r1"}, token=GENERAL_TOKEN)
        self.assertEqual(status, 401)
        status, _h, _raw = self.ask({"text": JOKE, "requestId": "v-r1"}, token=None)
        self.assertEqual(status, 401)
        self.assertEqual(self.chat_calls, [])
        blob = json.dumps(self.store.action_audit.records())
        self.assertNotIn(GENERAL_TOKEN, blob)
        self.assertNotIn(VOICE_TOKEN, blob)
        recs = [r for r in self.store.action_audit.records() if "identity_rejection" in r]
        self.assertEqual(len(recs), 1)  # Audit ist rate-limitiert (kein Flooding)
        self.assertEqual(recs[0]["identity_rejection"]["channel"], "voice")

    def test_r02_voice_token_is_not_valid_on_any_other_route(self):
        for path in ("/v1/platform/ask", "/v1/platform/operating-state", "/v1/platform/leases/request"):
            status, _h, _raw = self.ask({"prompt": "x"}, token=VOICE_TOKEN, path=path)
            self.assertEqual(status, 401, path)
        self.assertEqual(self.chat_calls, [])

    def test_r03_route_is_absent_without_a_configured_voice_token(self):
        self.server.voice_channel_token = None
        status, _h, _raw = self.ask({"text": JOKE, "requestId": "v-r3"})
        self.assertEqual(status, 404)

    def test_r04_client_supplied_identity_or_role_is_rejected(self):
        for extra in ({"role": "owner"}, {"credential": "vpc_x"}, {"principal": {"role": "owner"}}, {"session_id": "ses_x"}, {"token": "t"}):
            status, _h, raw = self.ask({"text": JOKE, "requestId": "v-r4", **extra})
            self.assertEqual(status, 400, extra)
            self.assertIn("client_identity_not_accepted", raw)
        self.assertEqual(self.chat_calls, [])

    def test_r05_principal_is_server_assigned_observer(self):
        status, _h, raw = self.ask({"text": JOKE, "requestId": "v-r5"})
        self.assertEqual(status, 200, raw)
        secret, ses, dev = self.store._voice_channel_credential()
        ctx = self.store.action_auth.authenticate(secret, session_id=ses, device_id=dev)
        self.assertEqual(ctx.role, "observer")
        self.assertEqual(ctx.actor, "voice-channel")
        # gleiches Credential wird wiederverwendet (keine Ausstellung pro Request)
        self.assertEqual(self.store._voice_channel_credential()[0], secret)

    def test_r06_invalid_inputs_are_rejected_before_any_runtime_call(self):
        for body in (
            {"requestId": "v1"},
            {"text": "", "requestId": "v1"},
            {"text": "x" * 513, "requestId": "v1"},
            {"text": JOKE},
            {"text": JOKE, "requestId": "crd_abc"},
            {"text": JOKE, "requestId": "a b"},
            {"text": 5, "requestId": "v1"},
        ):
            status, _h, _raw = self.ask(body)
            self.assertEqual(status, 400, body)
        self.assertEqual(self.chat_calls, [])

    def test_r07_voice_token_must_be_dedicated(self):
        with self.assertRaises(ValueError):
            create_platform_server(port=0, auth_token=GENERAL_TOKEN, voice_channel_token=GENERAL_TOKEN)
        with self.assertRaises(ValueError):
            create_platform_server(port=0, auth_token=GENERAL_TOKEN, voice_token="v" * 30, voice_channel_token="v" * 30)
        with self.assertRaises(ValueError):
            create_platform_server(port=0, auth_token=GENERAL_TOKEN, voice_channel_token="short")


class TestRouteLifecycle(RouteBase):
    def test_privacy_denial_is_delivered_as_speakable_text(self):
        self.store.cognitive_runtime._chat_handler = lambda u, c: (403, {"ok": False, "error": "privacy_denied"})
        status, _h, raw = self.ask({"text": JOKE, "requestId": "v-private", "voice": True, "stream": True})
        self.assertEqual(status, 200, raw)
        evs = self.events(raw)
        self.assertEqual([e["type"] for e in evs], ["assistant.delta", "assistant.done"])
        self.assertIn("Datenschutz", evs[0]["data"]["text"])
        self.assertEqual(evs[1]["data"]["kind"], "rejected")
        self.assertIn("privacy_denied", evs[1]["data"]["routeReason"])

    def test_jarvis_denial_is_delivered_as_speakable_text(self):
        self.store.cognitive_runtime._chat_handler = lambda u, c: (403, {"ok": False, "error": "jarvis_denied"})
        status, _h, raw = self.ask({"text": JOKE, "requestId": "v-denied", "voice": True, "stream": True})
        self.assertEqual(status, 200, raw)
        evs = self.events(raw)
        self.assertEqual([e["type"] for e in evs], ["assistant.delta", "assistant.done"])
        self.assertIn("abgelehnt", evs[0]["data"]["text"])
        self.assertEqual((evs[1]["data"]["kind"], evs[1]["data"]["phase"]), ("rejected", "awaiting_audio"))
        self.assertIn("jarvis_denied", evs[1]["data"]["routeReason"])

    def test_r10_event_channel_unreliable_accepts_no_new_voice_turn(self):
        self.reliable = False
        status, _h, raw = self.ask({"text": JOKE, "requestId": "v-r10"})
        self.assertEqual(status, 503)
        self.assertIn("voice_events_unreliable", raw)
        self.store.voice_event_consumer = None
        status, _h, raw = self.ask({"text": JOKE, "requestId": "v-r10b"})
        self.assertEqual(status, 503)
        self.assertIn("voice_events_unavailable", raw)
        self.assertEqual(self.chat_calls, [])

    def test_r11_happy_path_is_ferrum_integration_sse_and_text_end_keeps_audio_lifecycle(self):
        status, headers, raw = self.ask({"text": JOKE, "requestId": "v-r11", "voice": True, "stream": True})
        self.assertEqual(status, 200, raw)
        self.assertIn("text/event-stream", headers.get("Content-Type", ""))
        evs = self.events(raw)
        self.assertTrue(all(e["proto"] == "ferrum.integration.v1" for e in evs))
        self.assertEqual([e["type"] for e in evs], ["assistant.delta", "assistant.done"])
        self.assertEqual(evs[0]["data"]["text"], "Ein Witz gesprochen.")
        self.assertEqual(evs[1]["data"]["phase"], "awaiting_audio")
        # SSE-Textende != Audio-Ende: Turn bleibt aktiv, Zuordnung besteht, nie "speaking"
        self.assertEqual(self.pstate()["state"], "awaiting_audio")
        self.assertEqual(self.store.voice_adapter.mapped_turns(), 1)
        # Erst echte Voice-Events fuehren weiter (ueber den Consumer-Handler-Pfad)
        self.store.handle_voice_event(venv(1, "voice.playback", phase="started", turnId="v-r11"))
        self.assertEqual(self.pstate()["state"], "speaking")
        self.store.handle_voice_event(venv(2, "voice.playback", phase="ended", turnId="v-r11"))
        self.assertEqual(self.pstate()["state"], "completed")
        self.assertEqual(self.store.voice_adapter.mapped_turns(), 0)

    def test_r12_barge_in_after_text_end_cancels_the_turn(self):
        self.ask({"text": JOKE, "requestId": "v-r12"})
        self.assertEqual(self.pstate()["state"], "awaiting_audio")
        self.store.handle_voice_event(venv(1, "voice.barge_in", phase="detected", turnId="v-r12"))
        self.assertEqual(self.pstate()["state"], "cancelled")
        self.assertEqual(self.store.voice_adapter.mapped_turns(), 0)

    def test_r13_orphaned_turn_without_playback_is_ended_by_the_watchdog(self):
        self.store.presence_runtime._audio_start_timeout_ms = 150
        self.ask({"text": JOKE, "requestId": "v-r13"})
        self.assertTrue(wait_for(lambda: self.pstate()["state"] == "cancelled", 3.0))
        self.assertEqual(self.pstate()["error_code"] or "audio_timeout", "audio_timeout")

    def test_r14_no_retry_and_no_direct_gateway_fallback_on_backend_error(self):
        type(self).chat = staticmethod(lambda u, c: (500, {"ok": False, "error": "backend"}))
        try:
            status, _h, raw = self.ask({"text": JOKE, "requestId": "v-r14"})
        finally:
            type(self).chat = staticmethod(chat_ok)
        self.assertEqual(status, 200)
        evs = self.events(raw)
        self.assertEqual(evs[-1]["type"], "assistant.error")
        self.assertFalse(evs[-1]["data"]["retryable"])
        self.assertEqual(len(self.chat_calls), 1)  # genau EIN Versuch
        self.assertEqual(self.gateway_calls, [])  # kein direkter Gateway-Fallback

    def test_r15_inference_busy_is_reported_without_queue_or_retry(self):
        self.assertTrue(self.store.inference_gate.try_acquire())
        try:
            status, _h, raw = self.ask({"text": JOKE, "requestId": "v-r15"})
        finally:
            self.store.inference_gate.release()
        self.assertEqual(status, 200)
        evs = self.events(raw)
        self.assertEqual(evs[-1]["type"], "assistant.error")
        self.assertEqual(evs[-1]["data"]["code"], "inference_busy")
        self.assertEqual(self.chat_calls, [])

    def test_r16_duplicate_request_id_is_rejected_while_first_is_active(self):
        self.ask({"text": JOKE, "requestId": "v-r16"})  # bleibt awaiting_audio -> zugeordnet
        status, _h, raw = self.ask({"text": JOKE, "requestId": "v-r16"})
        self.assertEqual(status, 409)
        self.assertIn("duplicate_turn", raw)
        self.assertEqual(len(self.chat_calls), 1)
        self.assertEqual(self.store.voice_adapter.mapped_turns(), 1)  # Original unberuehrt

    def test_r17_event_loss_cancels_active_turns_fail_closed(self):
        self.ask({"text": JOKE, "requestId": "v-r17"})
        self.assertEqual(self.pstate()["state"], "awaiting_audio")
        # Consumer-Verlustpfad (on_loss -> cancel_all)
        self.store.voice_adapter.cancel_all("voice_event_loss")
        self.assertEqual(self.pstate()["state"], "error")
        self.assertEqual(self.pstate()["error_code"], "voice_event_loss")
        self.assertEqual(self.store.voice_adapter.mapped_turns(), 0)


class TestRouteDisconnectAndGate(RouteBase):
    def setUp(self):
        super().setUp()
        self.release = threading.Event()
        self.entered = threading.Event()
        self.chat_done = threading.Event()

        def slow_chat(utterance, context):
            self.entered.set()
            self.release.wait(10)
            self.chat_done.set()
            return 200, {"ok": True, "reply": "Spaet.", "spoken_reply": "Spaete Antwort."}

        type(self).chat = staticmethod(slow_chat)

    def tearDown(self):
        self.release.set()
        type(self).chat = staticmethod(chat_ok)
        super().tearDown()

    def test_r20_disconnect_before_text_end_cancels_turn_and_keeps_gate_until_worker_ends(self):
        c = self.conn()
        c.request(
            "POST",
            "/v1/jarvis/ask",
            body=json.dumps({"text": JOKE, "requestId": "v-r20"}).encode(),
            headers={"Host": f"127.0.0.1:{self.port}", "Authorization": f"Bearer {VOICE_TOKEN}", "Content-Type": "application/json"},
        )
        self.assertTrue(self.entered.wait(5), "Backend-Aufruf nicht gestartet")
        self.assertEqual(self.store.inference_gate.active_workers, 1)
        c.sock.close()  # Voice-Engine bricht die Anfrage ab (Barge-in)
        # Erkennung des Abbruchs muss VOR dem ersten SSE-Schreibversuch (1 s) greifen,
        # d. h. durch die Socket-Pruefung und nicht erst durch einen Schreibfehler.
        self.assertTrue(wait_for(lambda: self.pstate()["state"] == "cancelled", 0.7), self.pstate())
        # Der Backend-Aufruf laeuft noch: der Slot darf NICHT verfrueht frei sein
        self.assertFalse(self.chat_done.is_set())
        self.assertEqual(self.store.inference_gate.active_workers, 1)
        # Ein weiterer Turn bekommt keinen Slot (keine parallele Inferenz)
        status, _h, raw = self.ask({"text": JOKE, "requestId": "v-r20b"})
        self.assertEqual(status, 200)
        self.assertEqual(self.events(raw)[-1]["data"]["code"], "inference_busy")
        # Erst mit dem tatsaechlichen Worker-Ende wird der Slot frei
        self.release.set()
        self.assertTrue(wait_for(lambda: self.store.inference_gate.active_workers == 0, 5.0))
        # Spaete Antwort wurde verworfen (nie ausgewertet), nichts bleibt zugeordnet.
        # (Presence gehoert inzwischen dem Folgeturn v-r20b: error/inference_busy.)
        self.assertTrue(self.chat_done.is_set())
        self.assertEqual(self.pstate()["error_code"], "inference_busy")
        self.assertEqual(self.store.voice_adapter.mapped_turns(), 0)


if __name__ == "__main__":
    unittest.main()
