"""G-CA06-1-HF01: turn-korrelierte Backend-Cancellation (Plattform -> Gateway) und
SSE-Consumer-Timeout (Connect- vs. Read-Timeout, HTTP/1.0 und HTTP/1.1).

Offline und synthetisch: ein lokaler Fake-Gateway bildet den realen Vertrag nach
(POST /v1/jarvis/ask stream:true, POST /v1/jarvis/cancel {target}, GET /v1/jarvis/status;
`target` bricht NUR den aktiven Turn mit exakt dieser ID ab, sonst `not_active`;
`status.fields.active` wird erst nach dem Ende des Inferenz-Workers geleert).
Es werden keine Dienste, Modelle oder Audio-Hardware verwendet.
"""

from __future__ import annotations

if __name__ == "__main__":
    import _isolate  # noqa: F401,E402 - direkter Aufruf: Profilisolation
import json
import sys
import threading
import time
import unittest
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parent.parent
if str(REPO_ROOT) not in sys.path:
    sys.path.insert(0, str(REPO_ROOT))

import evolution_platform.server as server  # noqa: E402
from types import SimpleNamespace  # noqa: E402

from evolution_platform.server import (  # noqa: E402
    PlatformStateStore,
    _quarantine_if_unconfirmed,
    _gateway_cancel_turn,
    _gateway_stream_ask,
)
from evolution_platform.vortek.runtime import InferenceGate, _accepts_cancel_event  # noqa: E402
from evolution_platform.vortek.voice_sse import VoiceEventConsumer  # noqa: E402

from tests.test_ca06_voice_cognitive_convergence import JOKE_Q, vev, voice_env  # noqa: E402
from tests.test_ca07d1_cognitive_transport import snap  # noqa: E402

TOKEN = "synthetic-gateway-token"


def wait_for(pred, timeout=3.0):
    end = time.monotonic() + timeout
    while time.monotonic() < end:
        if pred():
            return True
        time.sleep(0.005)
    return pred()


class FakeGateway:
    """Fake fuer ferrum-gateway/JARVIS. Konfigurierbar pro Test."""

    def __init__(self, *, gen_s=1.0, first_event_delay_s=0.0, ack_keeps_running_s=0.0,
                 cancel_drop_first=0, never_ends=False, fail_stream=False, status_down=False, reject_ask_status=None, diag_down=False,
                 reject_ask_code="jarvis_error", reject_ask_raw=None, script=None, script_keep_active=False):
        self.gen_s = gen_s
        self.first_event_delay_s = first_event_delay_s
        self.ack_keeps_running_s = ack_keeps_running_s
        self.cancel_drop_first = cancel_drop_first
        self.never_ends = never_ends
        self.fail_stream = fail_stream
        self.status_down = status_down
        self.diag_down = diag_down
        self.reject_ask_code = reject_ask_code
        self.reject_ask_raw = reject_ask_raw
        self.script = script
        self.script_keep_active = script_keep_active
        self.t_boot = time.monotonic()
        self.uptime_offset_ms = 60_000   # Gateway lief schon laenger als der Mindest-Uptime fuer den Instanznachweis
        self.reject_ask_status = reject_ask_status
        self.lock = threading.Lock()
        self.turn_counter = 0
        self.active = None
        self.cancel_flags: dict[int, threading.Event] = {}
        self.ask_requests: list[dict] = []
        self.cancel_requests: list[dict] = []
        self.status_requests = 0
        self.cancel_connections = 0
        self.t_backend_end: dict[int, float] = {}
        outer = self

        class H(BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.0"

            def log_message(self, *a):
                pass

            def _json(self, status, obj):
                data = json.dumps(obj).encode()
                self.send_response(status)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(data)))
                self.end_headers()
                self.wfile.write(data)

            def _auth(self):
                return self.headers.get("Authorization") == f"Bearer {TOKEN}"

            def do_GET(self):
                if not self._auth():
                    return self._json(401, {})
                if self.path == "/v1/diagnostics":
                    if outer.diag_down:
                        self.connection.close()
                        return
                    up = int((time.monotonic() - outer.t_boot) * 1000) + outer.uptime_offset_ms
                    return self._json(200, {"data": {"component": "evolution-gateway", "uptimeMs": up}})
                if self.path == "/v1/jarvis/status":
                    outer.status_requests += 1
                    if outer.status_down:
                        self.connection.close()  # Statusverlust (Transportfehler)
                        return
                    with outer.lock:
                        active = outer.active
                    return self._json(200, {"data": {"fields": {"active": active, "connected": True, "state": "ready" if active is None else "generating"}}})
                self._json(404, {})

            def do_POST(self):
                n = int(self.headers.get("Content-Length") or 0)
                body = json.loads(self.rfile.read(n) or b"{}")  # Body immer zuerst lesen (kein RST)
                if not self._auth():
                    return self._json(401, {})
                if self.path == "/v1/jarvis/cancel":
                    outer.cancel_connections += 1
                    if outer.cancel_connections <= outer.cancel_drop_first:
                        self.connection.close()  # Transportfehler
                        return
                    outer.cancel_requests.append(body)
                    with outer.lock:
                        flag = outer.cancel_flags.get(body.get("target")) if outer.active == body.get("target") else None
                    if flag is None:
                        # Live-Form (gemessen): JARVIS not_active -> HTTP 400 invalid_request
                        return self._json(400, {"type": "error", "data": {"code": "invalid_request", "message": "Anfrage fehlgeschlagen."}})
                    flag.set()
                    return self._json(200, {"data": {"fields": {"state": "stopping", "active": body["target"]}}})
                if self.path == "/v1/jarvis/ask":
                    return outer._ask(self, body)
                self._json(404, {})

        self.httpd = ThreadingHTTPServer(("127.0.0.1", 0), H)
        self.httpd.daemon_threads = True
        self.port = self.httpd.server_port
        self.base = f"http://127.0.0.1:{self.port}"
        threading.Thread(target=self.httpd.serve_forever, kwargs={"poll_interval": 0.02}, daemon=True).start()

    def close(self):
        self.httpd.shutdown()
        self.httpd.server_close()

    def restart(self):
        """Simuliert einen Gateway-Neustart: Laufzeit beginnt neu, IDs beginnen neu, nichts aktiv."""
        with self.lock:
            self.t_boot = time.monotonic()
            self.uptime_offset_ms = 0
            self.turn_counter = 0
            self.active = None
            self.cancel_flags = {}

    @staticmethod
    def _sse(h, etype, data):
        h.wfile.write(("data: " + json.dumps({"type": etype, "data": data}) + "\n\n").encode())
        h.wfile.flush()

    def _ask(self, h, body):
        self.ask_requests.append(body)
        if self.reject_ask_status:
            if self.reject_ask_raw is not None:
                h.send_response(self.reject_ask_status)
                h.send_header("Content-Length", str(len(self.reject_ask_raw)))
                h.end_headers()
                h.wfile.write(self.reject_ask_raw)
                return
            return h._json(self.reject_ask_status, {"type": "error", "data": {"code": self.reject_ask_code}})
        with self.lock:
            self.turn_counter += 1
            turn = self.turn_counter
            self.active = turn
            flag = self.cancel_flags[turn] = threading.Event()
        h.send_response(200)
        h.send_header("Content-Type", "text/event-stream")
        h.end_headers()
        if self.script is not None:       # rohe, ggf. fehlerhafte SSE-Daten (F3-Matrix)
            try:
                for chunk in self.script:
                    h.wfile.write(chunk)
                    h.wfile.flush()
                    time.sleep(0.02)
            except OSError:
                pass
            if not self.script_keep_active:
                with self.lock:
                    self.active = None
            return
        try:
            time.sleep(self.first_event_delay_s)
            if self.fail_stream:
                self._sse(h, "assistant.error", {"code": "jarvis_error", "message": "x", "retryable": True})
                with self.lock:
                    self.active = None
                return
            self._sse(h, "assistant.state", {"state": "thinking", "turn": turn})
            end = time.monotonic() + self.gen_s
            while time.monotonic() < end or self.never_ends:
                if flag.is_set():
                    # Cancel-ACK wurde gegeben. Optional laeuft das Backend noch weiter.
                    # Stream wird beendet, das Backend (active) laeuft ggf. noch weiter (ACK != Ende).
                    self._sse(h, "assistant.error", {"code": "cancelled", "message": "Antwort abgebrochen.", "retryable": False})

                    def finish_backend():
                        with self.lock:
                            self.active = None
                            self.t_backend_end[turn] = time.monotonic()

                    if self.ack_keeps_running_s > 0:
                        threading.Timer(self.ack_keeps_running_s, finish_backend).start()
                    else:
                        finish_backend()
                    return
                self._sse(h, "assistant.delta", {"text": "x"})
                time.sleep(0.02)
            with self.lock:
                self.active = None  # JARVIS-Finish vor `done`
                self.t_backend_end[turn] = time.monotonic()
            self._sse(h, "assistant.done", {"text": "fertig " + str(turn), "kind": "answer"})
        except OSError:
            with self.lock:
                if self.active == turn:
                    self.active = None


def ask(gw, abort, *, timeout=10.0, text="hallo"):
    tele: dict = {}
    res = _gateway_stream_ask(gw.base, {"text": text, "requestId": "t"}, TOKEN, None, timeout, abort, tele)
    return res, tele


class TestCancelPropagation(unittest.TestCase):
    def setUp(self):
        self.gws = []

    def tearDown(self):
        for g in self.gws:
            g.close()

    def gw(self, **kw):
        g = FakeGateway(**kw)
        self.gws.append(g)
        return g

    # ---- A: Zuordnung, Idempotenz, Races
    def test_a01_natural_turn_no_cancel_no_retry(self):
        gw = self.gw(gen_s=0.15)
        (st, body, err), tele = ask(gw, threading.Event())
        self.assertEqual((st, err), (200, None))
        self.assertEqual(body["data"]["text"], "fertig 1")
        self.assertEqual(len(gw.ask_requests), 1)
        self.assertEqual(gw.cancel_requests, [])
        self.assertTrue(tele["backend_end_confirmed"])

    def test_a02_cancel_during_generation_targets_exactly_this_turn(self):
        gw = self.gw(gen_s=3.0)
        abort = threading.Event()
        threading.Timer(0.25, abort.set).start()
        t0 = time.monotonic()
        (st, body, err), tele = ask(gw, abort)
        self.assertEqual((st, err), (499, "cancelled"))
        self.assertLess(time.monotonic() - t0, 1.5)  # weit vor gen_s
        self.assertEqual(gw.cancel_requests, [{"target": 1}])
        self.assertEqual(tele["cancel_result"], "acked")
        self.assertEqual(tele["turn"], 1)
        self.assertTrue(tele["backend_end_confirmed"])
        self.assertIsNone(gw.active)
        self.assertEqual(len(gw.ask_requests), 1)  # kein Retry der Inferenz

    def test_a03_cancel_before_send_never_reaches_gateway(self):
        gw = self.gw()
        abort = threading.Event()
        abort.set()
        (st, _b, err), tele = ask(gw, abort)
        self.assertEqual((st, err), (499, "cancelled"))
        self.assertEqual(gw.ask_requests, [])
        self.assertEqual(gw.cancel_requests, [])
        self.assertTrue(tele["cancelled_before_send"])

    def test_a04_cancel_before_turn_id_known_is_sent_after_it_appears(self):
        gw = self.gw(gen_s=3.0, first_event_delay_s=0.4)
        abort = threading.Event()
        threading.Timer(0.1, abort.set).start()  # Cancel VOR der Turn-ID
        (st, _b, err), tele = ask(gw, abort)
        self.assertEqual((st, err), (499, "cancelled"))
        self.assertEqual(gw.cancel_requests, [{"target": 1}])
        self.assertGreaterEqual(tele["t_cancel_sent"], tele["t_turn_known"])
        self.assertTrue(tele["backend_end_confirmed"])

    def test_a05_cancel_after_natural_end_is_noop(self):
        gw = self.gw(gen_s=0.1)
        abort = threading.Event()
        (st, _b, _e), _t = ask(gw, abort)
        self.assertEqual(st, 200)
        abort.set()  # verspaetet, nach Turn-Ende
        self.assertEqual(gw.cancel_requests, [])

    def test_a06_late_cancel_of_old_turn_does_not_touch_next_turn(self):
        gw = self.gw(gen_s=0.1)
        ask(gw, threading.Event())  # Turn 1 fertig
        gw.gen_s = 1.0
        res = {}
        t = threading.Thread(target=lambda: res.update(r=ask(gw, threading.Event())), daemon=True)
        t.start()
        self.assertTrue(wait_for(lambda: gw.active == 2))
        self.assertEqual(_gateway_cancel_turn(gw.base, TOKEN, 1), "not_active")  # verspaeteter Cancel
        t.join(5)
        (st, body, err), _tele = res["r"]
        self.assertEqual((st, err), (200, None))  # Turn 2 unberuehrt
        self.assertEqual(body["data"]["text"], "fertig 2")

    def test_a07_double_cancel_sends_one_request_and_is_idempotent(self):
        gw = self.gw(gen_s=3.0)
        abort = threading.Event()
        threading.Timer(0.2, abort.set).start()
        threading.Timer(0.25, abort.set).start()
        (st, _b, err), _tele = ask(gw, abort)
        self.assertEqual((st, err), (499, "cancelled"))
        self.assertEqual(len(gw.cancel_requests), 1)
        # Zweiter Cancel auf denselben, nun beendeten Turn: harmlos
        self.assertEqual(_gateway_cancel_turn(gw.base, TOKEN, 1), "not_active")

    def test_a08_cancel_transport_failure_is_retried_boundedly_then_succeeds(self):
        gw = self.gw(gen_s=3.0, cancel_drop_first=2)
        abort = threading.Event()
        threading.Timer(0.2, abort.set).start()
        (st, _b, err), tele = ask(gw, abort)
        self.assertEqual((st, err), (499, "cancelled"))
        self.assertEqual(tele["cancel_result"], "acked")
        self.assertEqual(gw.cancel_connections, 3)
        self.assertEqual(len(gw.ask_requests), 1)

    def test_a09_cancel_transport_failure_permanent_waits_for_natural_end(self):
        gw = self.gw(gen_s=0.9, cancel_drop_first=99)
        abort = threading.Event()
        threading.Timer(0.2, abort.set).start()
        (st, _b, err), tele = ask(gw, abort)
        self.assertEqual((st, err), (499, "cancelled"))
        self.assertEqual(tele["cancel_result"], "failed")
        self.assertEqual(gw.cancel_connections, server._CANCEL_ATTEMPTS)  # begrenzt
        self.assertIsNone(gw.active)  # erst nach natuerlichem Backend-Ende zurueckgekehrt
        self.assertTrue(tele["backend_end_confirmed"])
        self.assertGreaterEqual(tele["t_end"] if "t_end" in tele else time.monotonic(), gw.t_backend_end[1] - 0.001)

    def test_a10_backend_still_active_despite_cancel_ack_is_not_treated_as_ended(self):
        gw = self.gw(gen_s=3.0, ack_keeps_running_s=0.6)
        abort = threading.Event()
        threading.Timer(0.2, abort.set).start()
        t0 = time.monotonic()
        (st, _b, err), tele = ask(gw, abort)
        returned = time.monotonic()
        self.assertEqual((st, err), (499, "cancelled"))
        # Stream-Ende (nach ACK) ist frueh, Rueckkehr erst nach nachgewiesenem Backend-Ende.
        self.assertLess(tele["t_stream_end"] - t0, tele["t_backend_end_confirmed"] - t0)
        self.assertGreaterEqual(returned, gw.t_backend_end[1] - 0.001)
        self.assertTrue(tele["backend_end_confirmed"])

    def test_a11_unconfirmable_backend_end_is_reported_not_claimed(self):
        gw = self.gw(gen_s=3.0, ack_keeps_running_s=5.0)
        abort = threading.Event()
        threading.Timer(0.1, abort.set).start()
        old = server._CANCEL_CONFIRM_CAP_S
        server._CANCEL_CONFIRM_CAP_S = 0.4
        try:
            (st, _b, err), tele = ask(gw, abort)
        finally:
            server._CANCEL_CONFIRM_CAP_S = old
        self.assertEqual((st, err), (499, "cancelled"))
        self.assertFalse(tele["backend_end_confirmed"])  # keine stille Gleichsetzung

    def test_a12_client_deadline_cancels_backend(self):
        gw = self.gw(gen_s=5.0)
        t0 = time.monotonic()
        (st, _b, err), tele = ask(gw, threading.Event(), timeout=1.0)
        self.assertEqual((st, err), (499, "cancelled"))
        self.assertEqual(tele["cancel_reason"], "client_deadline")
        self.assertLess(time.monotonic() - t0, 3.0)
        self.assertEqual(gw.cancel_requests, [{"target": 1}])
        self.assertTrue(tele["backend_end_confirmed"])

    def test_a13_backend_error_is_not_retried(self):
        gw = self.gw(fail_stream=True)
        (st, body, err), _t = ask(gw, threading.Event())
        self.assertEqual((st, err), (502, "jarvis_error"))
        self.assertEqual(len(gw.ask_requests), 1)
        self.assertEqual(gw.cancel_requests, [])

    def test_a14_wrong_token_fails_closed_without_retry(self):
        gw = self.gw()
        tele: dict = {}
        st, _b, err = _gateway_stream_ask(gw.base, {"text": "x"}, "falsch", None, 5.0, threading.Event(), tele)
        self.assertEqual((st, err), (401, "http_401"))
        self.assertEqual(len(gw.ask_requests), 0)


class TestRuntimeWiring(unittest.TestCase):
    def setUp(self):
        self.gws = []

    def tearDown(self):
        for g in self.gws:
            g.close()

    def make(self, gw_kw, **env_kw):
        gw = FakeGateway(**gw_kw)
        self.gws.append(gw)
        teles: list[dict] = []

        def handler(utterance, context, cancel_event=None):
            tele: dict = {}
            teles.append(tele)
            st, body, err = _gateway_stream_ask(
                gw.base, {"text": utterance, "requestId": "t"}, TOKEN, None, 25.0,
                cancel_event or threading.Event(), tele,
            )
            reply = ((body or {}).get("data") or {}).get("text", "")
            return st, {"ok": st == 200, "reply": reply, "error": err}

        gate = InferenceGate(1)
        env = voice_env(chat_handler=handler, gate=gate, **env_kw)
        env.gate, env.gw, env.teles = gate, gw, teles
        return env

    def run_turn(self, env, turn_id="v1"):
        box = {}
        t = threading.Thread(target=lambda: box.update(r=env.coordinator.handle_voice_turn(env.ctx, turn_id, JOKE_Q)), daemon=True)
        t.start()
        return t, box

    def test_w01_chat_handler_signature_accepts_cancel_event(self):
        self.assertTrue(_accepts_cancel_event(PlatformStateStore._conversation_chat_handler))
        self.assertFalse(_accepts_cancel_event(lambda u, c: None))

    def test_w02_barge_in_aborts_backend_and_gate_is_held_until_backend_end(self):
        env = self.make({"gen_s": 5.0, "ack_keeps_running_s": 0.6}, turn_budget_ms=20000)
        t, box = self.run_turn(env)
        self.assertTrue(wait_for(lambda: env.gw.active == 1))
        t_bi = time.monotonic()
        env.adapter.handle_event(vev("voice.barge_in", "v1", phase="detected"))
        t.join(2.0)
        self.assertEqual(box["r"]["error_code"], "user_cancel")
        self.assertLess(time.monotonic() - t_bi, 0.5)           # Client-Cancel sofort
        self.assertEqual(env.gate.active_workers, 1)             # Gate noch belegt (Backend laeuft)
        self.assertTrue(wait_for(lambda: env.gate.active_workers == 0, 3.0))
        self.assertGreaterEqual(time.monotonic(), env.gw.t_backend_end[1])  # Gate erst nach Backend-Ende
        self.assertEqual(env.gw.cancel_requests, [{"target": 1}])
        self.assertEqual(len(env.gw.ask_requests), 1)

    def test_w03_new_turn_during_pending_backend_end_is_busy_not_parallel(self):
        env = self.make({"gen_s": 5.0, "ack_keeps_running_s": 0.8}, turn_budget_ms=20000)
        t, box = self.run_turn(env, "v1")
        self.assertTrue(wait_for(lambda: env.gw.active == 1))
        env.adapter.handle_event(vev("voice.barge_in", "v1", phase="detected"))
        t.join(2.0)
        t2, box2 = self.run_turn(env, "v2")
        t2.join(3.0)
        self.assertEqual(box2["r"]["error_code"], "inference_busy")
        self.assertEqual(len(env.gw.ask_requests), 1)           # kein zweiter Backend-Aufruf
        self.assertTrue(wait_for(lambda: env.gate.active_workers == 0, 3.0))
        env.gw.gen_s = 0.1
        t3, box3 = self.run_turn(env, "v3")
        t3.join(3.0)
        self.assertEqual(box3["r"]["status"], "completed")
        self.assertEqual(len(env.gw.ask_requests), 2)
        self.assertEqual(env.gw.cancel_requests, [{"target": 1}])  # nur Turn 1 wurde abgebrochen

    def test_w04_late_cancel_after_natural_end_does_not_abort_next_turn(self):
        env = self.make({"gen_s": 0.1}, turn_budget_ms=20000)
        t, box = self.run_turn(env, "v1")
        t.join(3.0)
        self.assertEqual(box["r"]["status"], "completed")
        env.adapter.handle_event(vev("voice.barge_in", "v1", phase="detected"))  # spaet
        env.gw.gen_s = 0.3
        t2, box2 = self.run_turn(env, "v2")
        t2.join(3.0)
        self.assertEqual(box2["r"]["status"], "completed")
        self.assertEqual(env.gw.cancel_requests, [])

    def test_w05_platform_budget_timeout_aborts_backend(self):
        env = self.make({"gen_s": 5.0}, turn_budget_ms=700)
        t, box = self.run_turn(env)
        t.join(4.0)
        self.assertEqual(box["r"]["error_code"], "conversation_timeout")
        self.assertTrue(wait_for(lambda: env.gate.active_workers == 0, 3.0))
        self.assertEqual(env.gw.cancel_requests, [{"target": 1}])
        self.assertIsNone(env.gw.active)
        self.assertTrue(env.teles[0]["backend_end_confirmed"])

    def test_w06_cancel_before_backend_call_makes_no_request(self):
        env = self.make({"gen_s": 1.0}, turn_budget_ms=5000)
        env.adapter.handle_event(vev("voice.turn", "v1", phase="start"))
        env.adapter.handle_event(vev("voice.barge_in", "v1", phase="detected"))
        t, box = self.run_turn(env)
        t.join(3.0)
        self.assertEqual(env.gw.ask_requests, [])


class ManualClock:
    def __init__(self):
        self.t = 100.0

    def __call__(self):
        return self.t

    def advance(self, dt):
        self.t += dt


class TestGateIntegrity(unittest.TestCase):
    """G-CA06-1-HF01 Final Gate Integrity: unbestaetigtes Backend-Ende sperrt fail-closed; Worker-Liveness
    und Backend-Verfuegbarkeit sind getrennt; Wiederfreigabe nur ueber eindeutig bestaetigten Probe."""

    def setUp(self):
        self.gws = []
        self._old_cap = server._CANCEL_CONFIRM_CAP_S
        server._CANCEL_CONFIRM_CAP_S = 0.3

    def tearDown(self):
        server._CANCEL_CONFIRM_CAP_S = self._old_cap
        for g in self.gws:
            g.close()

    def gw(self, **kw):
        g = FakeGateway(**kw)
        self.gws.append(g)
        return g

    def probe_for(self, gw):
        fake_self = SimpleNamespace(runtime=SimpleNamespace(gateway_port=gw.port, gateway_token=TOKEN))
        return lambda info: PlatformStateStore._backend_recovery_probe(fake_self, info)

    def make(self, gw, clock=None):
        """Runtime-Verdrahtung wie in Produktion: Handler -> Stream-Ask -> Quarantaene VOR Worker-Ende."""
        gate = InferenceGate(1, clock=clock)
        gate.set_recovery_probe(self.probe_for(gw))
        teles = []

        def handler(utterance, context, cancel_event=None):
            tele: dict = {}
            try:
                st, body, err = _gateway_stream_ask(gw.base, {"text": utterance, "requestId": "t"}, TOKEN, None, 25.0, cancel_event or threading.Event(), tele)
            finally:
                _quarantine_if_unconfirmed(gate, tele)
                teles.append(tele)
            reply = ((body or {}).get("data") or {}).get("text", "")
            return st, {"ok": st == 200, "reply": reply, "error": err}

        env = voice_env(chat_handler=handler, gate=gate, turn_budget_ms=20000)
        env.gate, env.teles = gate, teles
        return env

    def run_turn(self, env, turn_id):
        box = {}
        t = threading.Thread(target=lambda: box.update(r=env.coordinator.handle_voice_turn(env.ctx, turn_id, JOKE_Q)), daemon=True)
        t.start()
        return t, box

    def cancel_unconfirmed(self, env, gw, turn_id="v1"):
        t, box = self.run_turn(env, turn_id)
        self.assertTrue(wait_for(lambda: gw.active is not None))
        env.adapter.handle_event(vev("voice.barge_in", turn_id, phase="detected"))
        t.join(3.0)
        return box

    # ---- Gate-Einheit
    def test_g01_quarantine_blocks_acquire_independent_of_worker_count(self):
        gate = InferenceGate(1)
        gate.quarantine("x", turn=7)
        self.assertEqual(gate.active_workers, 0)           # Worker-Liveness: kein Worker aktiv
        self.assertFalse(gate.try_acquire())               # Backend-Verfuegbarkeit: gesperrt
        self.assertTrue(gate.is_busy())
        self.assertEqual(gate.quarantine_info()["turn"], 7)
        gate.quarantine("y", turn=8)                       # idempotent, erster Grund bleibt
        self.assertEqual(gate.quarantine_info()["reason"], "x")

    def test_g02_without_probe_or_with_failing_probe_never_auto_releases(self):
        clock = ManualClock()
        gate = InferenceGate(1, clock=clock)
        gate.quarantine("x")
        for _ in range(5):
            clock.advance(60.0)                            # beliebig lange Zeit: keine Zeit-Wiederfreigabe
            self.assertFalse(gate.try_acquire())
        gate.set_recovery_probe(lambda info: (_ for _ in ()).throw(RuntimeError("boom")))
        clock.advance(60.0)
        self.assertFalse(gate.try_acquire())               # Probe-Fehler = nicht bestaetigt
        self.assertTrue(gate.is_quarantined())

    def test_g03_probe_is_rate_limited_and_single_flight(self):
        clock = ManualClock()
        gate = InferenceGate(1, clock=clock)
        calls = []
        gate.set_recovery_probe(lambda info: calls.append(1) or False)
        gate.quarantine("x")
        for _ in range(10):
            gate.try_acquire()
        self.assertEqual(len(calls), 1)                    # innerhalb des Mindestabstands nur ein Probe
        clock.advance(InferenceGate.RECOVERY_MIN_INTERVAL_S + 0.01)
        gate.try_acquire()
        self.assertEqual(len(calls), 2)

    def test_g04_recovery_clears_only_on_confirmed_probe(self):
        clock = ManualClock()
        gate = InferenceGate(1, clock=clock)
        ok = {"v": False}
        gate.set_recovery_probe(lambda info: ok["v"])
        gate.quarantine("x")
        self.assertFalse(gate.try_acquire())
        ok["v"] = True
        clock.advance(2.0)
        self.assertTrue(gate.try_acquire())
        self.assertFalse(gate.is_quarantined())
        self.assertEqual(gate.recoveries, 1)
        gate.release()

    # ---- Stream/Quarantaene
    def test_g05_unconfirmed_end_quarantines_worker_ends_no_auto_release(self):
        gw = self.gw(gen_s=3.0, ack_keeps_running_s=60.0)  # Backend bleibt aktiv, Cap 0,3 s
        env = self.make(gw)
        box = self.cancel_unconfirmed(env, gw)
        self.assertEqual(box["r"]["error_code"], "user_cancel")
        self.assertTrue(wait_for(lambda: env.gate.active_workers == 0, 3.0))   # Worker-Liveness: beendet
        self.assertTrue(env.gate.is_quarantined())                              # Backend: nicht bestaetigt
        self.assertIs(env.teles[0]["backend_end_confirmed"], False)
        asks = len(gw.ask_requests)
        time.sleep(0.8)                                                         # weit ueber dem Cap: bleibt gesperrt
        t2, box2 = self.run_turn(env, "v2")
        t2.join(3.0)
        self.assertEqual(box2["r"]["error_code"], "inference_busy")
        self.assertEqual(len(gw.ask_requests), asks)                            # kein neuer Backend-Aufruf

    def test_g06_status_loss_quarantines_and_recovers_only_after_status_returns(self):
        gw = self.gw(gen_s=3.0)
        clock = ManualClock()
        env = self.make(gw, clock=clock)
        t, box = self.run_turn(env, "v1")
        self.assertTrue(wait_for(lambda: gw.active is not None))
        time.sleep(0.15)                                # Turn-ID + Identitaetsnachweis wurden gelesen
        gw.status_down = True                           # Statusverlust NACH Turn-Beginn
        env.adapter.handle_event(vev("voice.barge_in", "v1", phase="detected"))
        t.join(3.0)
        self.assertTrue(wait_for(lambda: env.gate.active_workers == 0, 3.0))
        self.assertTrue(env.gate.is_quarantined())                              # Statusverlust => unbestaetigt
        self.assertIs(env.teles[0]["backend_end_confirmed"], False)
        clock.advance(2.0)
        self.assertFalse(env.gate.try_acquire())                                # Status weiter weg: kein Recovery
        gw.status_down = False
        self.assertIsNone(gw.active)
        clock.advance(2.0)
        gw.gen_s = 0.3
        t2, box2 = self.run_turn(env, "v2")                                    # Status zurueck, active None -> Recovery
        t2.join(5.0)
        self.assertEqual(box2["r"]["status"], "completed")
        self.assertFalse(env.gate.is_quarantined())
        self.assertEqual(env.gate.recoveries, 1)

    def test_g07_recovery_refused_while_backend_still_active(self):
        gw = self.gw(gen_s=3.0, ack_keeps_running_s=1.0)
        clock = ManualClock()
        env = self.make(gw, clock=clock)
        self.cancel_unconfirmed(env, gw)
        self.assertTrue(wait_for(lambda: env.gate.active_workers == 0, 3.0))
        self.assertTrue(env.gate.is_quarantined())
        self.assertIsNotNone(gw.active)                                         # Backend wirklich noch aktiv
        clock.advance(2.0)
        self.assertFalse(env.gate.try_acquire())                                # Probe sieht active != None
        self.assertTrue(wait_for(lambda: gw.active is None, 3.0))
        clock.advance(2.0)
        self.assertTrue(env.gate.try_acquire())                                 # jetzt bestaetigt
        env.gate.release()
        self.assertFalse(env.gate.is_quarantined())

    def test_g08_concurrent_turns_during_quarantine_all_rejected_then_exactly_one_after_recovery(self):
        gw = self.gw(gen_s=3.0, ack_keeps_running_s=0.6)
        clock = ManualClock()
        env = self.make(gw, clock=clock)
        self.cancel_unconfirmed(env, gw)
        self.assertTrue(wait_for(lambda: env.gate.active_workers == 0, 3.0))
        self.assertTrue(env.gate.is_quarantined())
        asks_before = len(gw.ask_requests)
        results = []
        ths = [threading.Thread(target=lambda i=i: results.append(self.run_turn(env, f"w{i}")[1]), daemon=True) for i in range(3)]
        for th in ths:
            th.start()
        for th in ths:
            th.join(3.0)
        self.assertTrue(wait_for(lambda: len(results) == 3, 3.0))
        time.sleep(0.2)
        self.assertEqual(len(gw.ask_requests), asks_before)                     # Quarantaene: kein einziger Aufruf
        self.assertTrue(wait_for(lambda: gw.active is None, 3.0))
        clock.advance(2.0)
        gw.gen_s = 0.4
        started = []
        ths2 = []
        boxes = []
        for i in range(2):
            t, b = self.run_turn(env, f"x{i}")
            ths2.append(t)
            boxes.append(b)
        for t in ths2:
            t.join(5.0)
        completed = [b["r"]["status"] for b in boxes if b["r"]["status"] == "completed"]
        busy = [b["r"]["error_code"] for b in boxes if b["r"].get("error_code") == "inference_busy"]
        self.assertEqual(len(gw.ask_requests) - asks_before, len(completed))    # jeder Backend-Aufruf == ein abgeschlossener Turn
        self.assertGreaterEqual(len(completed), 1)
        self.assertEqual(len(completed) + len(busy), 2)                          # nie parallel: Rest busy
        self.assertLessEqual(env.gate.active_workers, 1)

    def test_g09_confirmed_end_never_quarantines(self):
        gw = self.gw(gen_s=3.0)
        env = self.make(gw)
        self.cancel_unconfirmed(env, gw)
        self.assertTrue(wait_for(lambda: env.gate.active_workers == 0, 3.0))
        self.assertIs(env.teles[0]["backend_end_confirmed"], True)
        self.assertFalse(env.gate.is_quarantined())

    def test_g10_only_proven_rejections_count_as_not_started(self):
        """Kein pauschales 4xx/5xx als Beweis: nur Whitelist-Codes (Envelope) gelten als nicht gestartet."""
        cases = [
            (409, "mode_blocked", None, True), (400, "invalid_request", None, True), (409, "jarvis_busy", None, True),
            (401, "invalid_api_key", None, True),
            (503, "jarvis_error", None, False), (500, "jarvis_error", None, False), (429, "daily_limit_exceeded", None, False),
            (502, "jarvis_unavailable", None, False), (400, "x", b"not json", False), (403, "x", b"", False),
        ]
        for status, code, raw, not_started in cases:
            with self.subTest(status=status, code=code):
                gw = self.gw(reject_ask_status=status, reject_ask_code=code, reject_ask_raw=raw)
                gate = InferenceGate(1)
                tele: dict = {}
                st, _b, err = _gateway_stream_ask(gw.base, {"text": "x"}, TOKEN, None, 5.0, threading.Event(), tele)
                self.assertEqual((st, err), (status, f"http_{status}"))
                self.assertEqual(len(gw.ask_requests), 1)                      # nie ein Retry
                self.assertIs(tele["backend_end_confirmed"], None if not_started else False)
                self.assertEqual(_quarantine_if_unconfirmed(gate, tele), not not_started)

    def test_g11_transport_error_mid_stream_is_unconfirmed_and_quarantines(self):
        gw = self.gw(gen_s=3.0)
        gate = InferenceGate(1)
        tele: dict = {}
        abort = threading.Event()
        threading.Timer(0.2, lambda: (setattr(gw, "status_down", True), abort.set())).start()
        _gateway_stream_ask(gw.base, {"text": "x"}, TOKEN, None, 5.0, abort, tele)
        self.assertIs(tele["backend_end_confirmed"], False)
        self.assertTrue(_quarantine_if_unconfirmed(gate, tele))
        self.assertTrue(gate.is_quarantined())

    # ---- Cancel-Retries
    def test_g12_cancel_retries_bounded_idempotent_and_bound_to_original_turn(self):
        gw = self.gw(gen_s=3.0, cancel_drop_first=99, status_down=False)
        abort = threading.Event()
        threading.Timer(0.2, abort.set).start()
        t0 = time.monotonic()
        ask(gw, abort)
        self.assertEqual(gw.cancel_connections, server._CANCEL_ATTEMPTS)        # begrenzt (3)
        self.assertEqual(gw.cancel_requests, [])                                # Fake zaehlt nur zugestellte
        # zugestellte Retries: alle an dieselbe Turn-ID, nie an eine andere
        gw2 = self.gw(gen_s=3.0, cancel_drop_first=2)
        abort2 = threading.Event()
        threading.Timer(0.2, abort2.set).start()
        ask(gw2, abort2)
        self.assertEqual({r["target"] for r in gw2.cancel_requests}, {1})
        self.assertEqual(len(gw2.cancel_requests), 1)                           # genau ein wirksames Cancel
        # nach Ende des Turns ist ein weiterer Cancel derselben ID wirkungslos und trifft keinen Folgeturn
        gw2.gen_s = 1.0
        res = {}
        t = threading.Thread(target=lambda: res.update(r=ask(gw2, threading.Event())), daemon=True)
        t.start()
        self.assertTrue(wait_for(lambda: gw2.active == 2))
        self.assertEqual(_gateway_cancel_turn(gw2.base, TOKEN, 1), "not_active")
        t.join(5)
        self.assertEqual(res["r"][0][0], 200)


# ================= Gate Integrity Closure: F1 (Epoche), F2 (Instanz), F3 (Exception-Sicherheit) =================
def _fake_self(gw):
    return SimpleNamespace(runtime=SimpleNamespace(gateway_port=gw.port, gateway_token=TOKEN))


def _probe(gw, info):
    return PlatformStateStore._backend_recovery_probe(_fake_self(gw), info)


class TestF1EpochBoundRecovery(unittest.TestCase):
    def blocking_gate(self, max_workers=1):
        clock = ManualClock()
        gate = InferenceGate(max_workers, clock=clock)
        entered, release = threading.Event(), threading.Event()
        calls = []

        def probe(info):
            calls.append(info)
            entered.set()
            release.wait(5)
            return True

        gate.set_recovery_probe(probe)
        return gate, clock, entered, release, calls

    def test_f1_01_stale_recovery_cannot_clear_newer_quarantine_single_worker(self):
        gate, clock, entered, release, calls = self.blocking_gate(1)
        gate.quarantine("u", turn=1, identity={"uptime_ms": 9, "mono": 1.0})
        th = threading.Thread(target=gate.try_acquire, daemon=True)
        th.start()
        self.assertTrue(entered.wait(2))
        gate.quarantine("u", turn=2, identity=None)            # neuere Unsicherheit waehrend der Probe
        release.set()
        th.join(3)
        self.assertTrue(gate.is_quarantined())
        self.assertEqual(gate.stale_recoveries_discarded, 1)
        self.assertEqual(gate.recoveries, 0)
        self.assertEqual(len(gate.quarantine_info()["reports"]), 2)   # beide Berichte erhalten

    def test_f1_02_stale_recovery_multi_worker(self):
        gate, clock, entered, release, calls = self.blocking_gate(2)
        self.assertTrue(gate.try_acquire() if not gate.is_quarantined() else False)   # W1
        self.assertTrue(gate.try_acquire())                                           # W2
        gate.quarantine("u", turn=1)                                                  # W1 meldet unbestaetigt
        th = threading.Thread(target=gate.try_acquire, daemon=True)
        th.start()
        self.assertTrue(entered.wait(2))
        gate.quarantine("u", turn=2)                                                  # W2 meldet waehrend der Probe
        release.set()
        th.join(3)
        self.assertTrue(gate.is_quarantined())
        self.assertEqual(gate.stale_recoveries_discarded, 1)

    def test_f1_03_epoch_is_monotonic_and_counts_every_report_even_when_already_quarantined(self):
        gate = InferenceGate(1)
        e0 = gate.quarantine_epoch
        gate.quarantine("a", turn=1)
        gate.quarantine("b", turn=2)
        gate.quarantine("c", turn=3)
        self.assertEqual(gate.quarantine_epoch, e0 + 3)
        self.assertEqual(gate.quarantine_info()["reason"], "a")        # erster Grund bleibt, alle Berichte zaehlen
        self.assertEqual([r["epoch"] for r in gate.quarantine_info()["reports"]], [e0 + 1, e0 + 2, e0 + 3])
        gate.clear_quarantine()
        gate.quarantine("d", turn=4)
        self.assertEqual(gate.quarantine_epoch, e0 + 4)               # nie zurueckgesetzt

    def test_f1_04_concurrent_recovery_attempts_single_flight_and_one_clear(self):
        gate, clock, entered, release, calls = self.blocking_gate(1)
        gate.quarantine("u", turn=1)
        results = []
        ths = [threading.Thread(target=lambda: results.append(gate.try_acquire()), daemon=True) for _ in range(5)]
        for t in ths:
            t.start()
        self.assertTrue(entered.wait(2))
        time.sleep(0.1)
        self.assertEqual(len(calls), 1)                                # genau eine Probe gleichzeitig
        release.set()
        for t in ths:
            t.join(3)
        self.assertEqual(sum(1 for r in results if r), 1)             # hoechstens ein Worker erhaelt den Slot
        self.assertEqual(gate.recoveries, 1)
        self.assertEqual(gate.active_workers, 1)

    def test_f1_05_probe_runs_without_gate_lock(self):
        gate = InferenceGate(1)
        seen = {}

        def probe(info):
            th = threading.Thread(target=lambda: seen.update(q=gate.is_quarantined(), w=gate.active_workers), daemon=True)
            th.start()
            th.join(1.0)                                               # waere das Lock gehalten, liefe dies in den Timeout
            seen["finished"] = not th.is_alive()
            return False

        gate.set_recovery_probe(probe)
        gate.quarantine("u", turn=1)
        gate.try_acquire()
        self.assertTrue(seen.get("finished"))

    def test_f1_06_report_overflow_blocks_automatic_recovery(self):
        gate = InferenceGate(1, clock=ManualClock())
        gate.set_recovery_probe(lambda info: True)
        for i in range(InferenceGate.MAX_QUARANTINE_REPORTS + 1):
            gate.quarantine("u", turn=i + 1)
        self.assertTrue(gate.quarantine_info()["overflow"])
        self.assertFalse(gate.try_acquire())
        self.assertTrue(gate.is_quarantined())

    def test_f1_07_probe_receives_snapshot_with_all_reports_and_time_alone_never_clears(self):
        clock = ManualClock()
        gate = InferenceGate(1, clock=clock)
        got = []
        gate.set_recovery_probe(lambda info: got.append(info) or False)
        gate.quarantine("u", turn=7, identity={"uptime_ms": 1, "mono": 2.0})
        for _ in range(5):
            clock.advance(3600.0)
            self.assertFalse(gate.try_acquire())
        self.assertEqual(got[0]["reports"][0]["turn"], 7)
        self.assertTrue(gate.is_quarantined())


class TestF2GatewayInstanceIntegrity(unittest.TestCase):
    def setUp(self):
        self.gws = []
        self._cap = server._CANCEL_CONFIRM_CAP_S
        server._CANCEL_CONFIRM_CAP_S = 0.5

    def tearDown(self):
        server._CANCEL_CONFIRM_CAP_S = self._cap
        for g in self.gws:
            g.close()

    def gw(self, **kw):
        g = FakeGateway(**kw)
        self.gws.append(g)
        return g

    def quarantined_report(self, gw, *, status_down_before_cancel=True):
        """Turn starten, danach Statusverlust + Cancel -> unbestaetigt; liefert (tele, Bericht)."""
        abort = threading.Event()
        tele: dict = {}
        res = {}
        th = threading.Thread(target=lambda: res.update(r=_gateway_stream_ask(gw.base, {"text": "x"}, TOKEN, None, 10.0, abort, tele)), daemon=True)
        th.start()
        self.assertTrue(wait_for(lambda: tele.get("identity") is not None or tele.get("t_turn_known") is not None))
        time.sleep(0.1)
        if status_down_before_cancel:
            gw.status_down = True
        abort.set()
        th.join(10)
        gw.status_down = False
        self.assertIs(tele["backend_end_confirmed"], False)
        return tele, {"turn": tele.get("turn"), "identity": tele.get("identity")}

    def test_f2_01_continuity_function(self):
        pre = {"uptime_ms": 60_000, "mono": 100.0}
        self.assertTrue(server._identity_continuous(pre, {"uptime_ms": 62_000, "mono": 102.0}))
        self.assertTrue(server._identity_continuous(pre, {"uptime_ms": 62_900, "mono": 102.0}))          # innerhalb Toleranz
        self.assertFalse(server._identity_continuous(pre, {"uptime_ms": 500, "mono": 102.0}))            # Neustart
        self.assertFalse(server._identity_continuous(pre, {"uptime_ms": 59_000, "mono": 102.0}))         # Laufzeit kleiner
        self.assertFalse(server._identity_continuous(pre, {"uptime_ms": 70_000, "mono": 102.0}))         # Sprung > Toleranz
        self.assertFalse(server._identity_continuous({"uptime_ms": 1_000, "mono": 100.0}, {"uptime_ms": 3_000, "mono": 102.0}))  # zu jung
        for bad in (None, {}, "x", 5, {"uptime_ms": "a", "mono": 1}, {"uptime_ms": 1}):
            self.assertFalse(server._identity_continuous(bad, pre))
            self.assertFalse(server._identity_continuous(pre, bad))

    def test_f2_02_positive_control_same_instance_confirmed_idle_recovers(self):
        gw = self.gw(gen_s=3.0)
        tele, rep = self.quarantined_report(gw)
        gw.active = None
        self.assertTrue(_probe(gw, {"reports": [rep], "overflow": False}))

    def test_f2_03_gateway_restart_never_recovers_even_with_idle_status_and_reused_turn_id(self):
        gw = self.gw(gen_s=3.0)
        tele, rep = self.quarantined_report(gw)
        self.assertEqual(rep["turn"], 1)
        gw.restart()                                                    # IDs beginnen neu, active None, ready
        fields = server._gateway_status_fields(gw.base, TOKEN)
        self.assertIsNone(fields["active"])                             # alter Stand haette hier freigegeben
        self.assertFalse(_probe(gw, {"reports": [rep], "overflow": False}))
        gw.gen_s = 0.2
        (st, _b, _e), t2 = ask(gw, threading.Event())                   # neuer Turn bekommt wieder ID 1
        self.assertEqual((st, t2["turn"]), (200, 1))                    # wiederverwendete numerische ID
        self.assertFalse(_probe(gw, {"reports": [rep], "overflow": False}))   # weiterhin nicht frei

    def test_f2_04_unknown_instance_identity_never_recovers(self):
        gw = self.gw(gen_s=3.0, diag_down=True)                         # kein Nachweis beim Turn-Beginn moeglich
        tele, rep = self.quarantined_report(gw)
        self.assertIsNone(rep["identity"])
        gw.diag_down = False
        gw.active = None
        self.assertFalse(_probe(gw, {"reports": [rep], "overflow": False}))

    def test_f2_05_lost_turn_assignment_never_recovers(self):
        gw = self.gw(gen_s=3.0)
        tele, rep = self.quarantined_report(gw)
        gw.active = None
        self.assertFalse(_probe(gw, {"reports": [{"turn": None, "identity": rep["identity"]}], "overflow": False}))
        self.assertFalse(_probe(gw, {"reports": [], "overflow": False}))
        self.assertFalse(_probe(gw, {"reports": [rep], "overflow": True}))
        self.assertFalse(_probe(gw, {"reports": [{"turn": True, "identity": rep["identity"]}], "overflow": False}))

    def test_f2_06_all_reports_must_be_bound(self):
        gw = self.gw(gen_s=3.0)
        tele, rep = self.quarantined_report(gw)
        gw.active = None
        self.assertFalse(_probe(gw, {"reports": [rep, {"turn": 2, "identity": None}], "overflow": False}))
        self.assertTrue(_probe(gw, {"reports": [rep, dict(rep)], "overflow": False}))

    def test_f2_07_probe_blocked_while_backend_still_active_or_not_ready(self):
        gw = self.gw(gen_s=3.0, ack_keeps_running_s=60.0)
        tele, rep = self.quarantined_report(gw)
        self.assertIsNotNone(gw.active)
        self.assertFalse(_probe(gw, {"reports": [rep], "overflow": False}))

    def test_f2_08_restart_during_confirmation_is_not_a_confirmation(self):
        gw = self.gw(gen_s=3.0, ack_keeps_running_s=0.4)
        abort = threading.Event()
        tele: dict = {}
        th = threading.Thread(target=lambda: _gateway_stream_ask(gw.base, {"text": "x"}, TOKEN, None, 10.0, abort, tele), daemon=True)
        th.start()
        self.assertTrue(wait_for(lambda: tele.get("identity") is not None))
        abort.set()
        time.sleep(0.15)
        gw.restart()                                                    # Neustart zwischen Cancel und Bestaetigung
        th.join(10)
        self.assertIs(tele["backend_end_confirmed"], False)            # active=None allein genuegt nicht

    def test_f2_09_end_to_end_gate_stays_closed_after_restart_and_opens_for_same_instance(self):
        gw = self.gw(gen_s=3.0)
        gate = InferenceGate(1, clock=ManualClock())
        gate.set_recovery_probe(lambda info: _probe(gw, info))
        tele, rep = self.quarantined_report(gw)
        gate.quarantine("backend_end_unconfirmed", turn=rep["turn"], identity=rep["identity"])
        gw.active = None
        gw.restart()
        gate._clock.advance(5.0)
        self.assertFalse(gate.try_acquire())
        self.assertTrue(gate.is_quarantined())


class TestF3ExceptionSafeLifecycle(unittest.TestCase):
    def setUp(self):
        self.gws = []
        self._cap = server._CANCEL_CONFIRM_CAP_S
        server._CANCEL_CONFIRM_CAP_S = 0.3

    def tearDown(self):
        server._CANCEL_CONFIRM_CAP_S = self._cap
        for g in self.gws:
            g.close()

    def gw(self, **kw):
        g = FakeGateway(**kw)
        self.gws.append(g)
        return g

    @staticmethod
    def sse(obj_or_raw):
        raw = obj_or_raw if isinstance(obj_or_raw, bytes) else ("data: " + json.dumps(obj_or_raw) + "\n\n").encode()
        return raw if raw.endswith(b"\n\n") else raw + b"\n\n"

    def run_script(self, chunks, keep_active, **kw):
        gw = self.gw(script=chunks, script_keep_active=keep_active, **kw)
        gate = InferenceGate(1)
        tele: dict = {}
        err = None
        try:
            res = _gateway_stream_ask(gw.base, {"text": "x"}, TOKEN, None, 5.0, threading.Event(), tele)
        except BaseException as exc:          # keine Ausnahme darf entkommen
            err = repr(exc)
            res = None
        finally:
            q = _quarantine_if_unconfirmed(gate, tele)
        self.assertIsNone(err)
        self.assertEqual(len(gw.ask_requests), 1)                     # nie ein Inferenz-Retry
        for r in gw.cancel_requests:                                   # Cancel nie global/unkorreliert
            self.assertTrue(isinstance(r.get("target"), int) and r["target"] >= 1)
        return gw, gate, tele, res, q

    VALID_START = {"type": "assistant.state", "data": {"state": "thinking", "turn": 1}}
    MALFORMED = [b"data: []", b"data: null", b'data: "text"', b"data: 123", b"data: true", b"data: not json",
                 b'data: {"type": 5}', b'data: {"data": {}}', b'data: {"type": "assistant.state", "data": "x"}',
                 b'data: {"type": "assistant.done", "data": []}', b'data: {"type": "assistant.delta", "data": {"text": 5}}']

    def test_f3_01_malformed_events_after_valid_turn_with_backend_still_active_quarantine(self):
        for bad in self.MALFORMED:
            with self.subTest(bad=bad):
                gw, gate, tele, res, q = self.run_script([self.sse(self.VALID_START), self.sse(bad)], keep_active=True)
                self.assertIs(tele["backend_end_confirmed"], False)
                self.assertTrue(q and gate.is_quarantined())
                self.assertNotEqual(res[0], 200)

    def test_f3_02_malformed_events_after_valid_turn_with_proven_backend_end_do_not_quarantine(self):
        for bad in self.MALFORMED:
            with self.subTest(bad=bad):
                gw, gate, tele, res, q = self.run_script([self.sse(self.VALID_START), self.sse(bad)], keep_active=False)
                self.assertNotEqual(res[0], 200)                        # ungueltiges Ereignis ist nie ein Erfolg
                self.assertIs(tele["backend_end_confirmed"], True)      # active != turn UND Kontinuitaet bewiesen
                self.assertFalse(q)

    def test_f3_03_unknown_or_invalid_turn_id_after_possible_acceptance_quarantines(self):
        bad_states = [
            [self.sse({"type": "assistant.delta", "data": {"text": "x"}})],                                    # nie eine Turn-ID
            [self.sse({"type": "assistant.state", "data": {"turn": "7"}})],                                    # String
            [self.sse({"type": "assistant.state", "data": {"turn": True}})],                                   # bool
            [self.sse({"type": "assistant.state", "data": {"turn": -1}})],
            [self.sse({"type": "assistant.state", "data": {"turn": 2 ** 40}})],                                # > u32
            [self.sse({"type": "assistant.state", "data": {"turn": 0}})],
            [self.sse({"type": "assistant.state", "data": {"turn": 1.5}})],
            [],                                                                                                 # leerer Strom / EOF
        ]
        for chunks in bad_states:
            for keep in (False, True):
                with self.subTest(chunks=chunks, keep_active=keep):
                    gw, gate, tele, res, q = self.run_script(chunks, keep_active=keep)
                    self.assertIs(tele["backend_end_confirmed"], False)
                    self.assertTrue(q and gate.is_quarantined())
                    self.assertEqual(gw.cancel_requests, [])           # ohne gueltige ID: kein Cancel, erst recht kein globaler
                    self.assertFalse(gate.try_acquire())

    def test_f3_04_eof_without_done_is_unconfirmed_until_status_proves_end(self):
        gw, gate, tele, res, q = self.run_script([self.sse(self.VALID_START)], keep_active=True)
        self.assertIs(tele["backend_end_confirmed"], False)
        self.assertEqual(res[2], "stream_incomplete")
        self.assertTrue(q)

    def test_f3_05_done_is_the_only_unconditional_confirmation(self):
        done = {"type": "assistant.done", "data": {"text": "ok"}}
        gw, gate, tele, res, q = self.run_script([self.sse(self.VALID_START), self.sse(done)], keep_active=True)
        self.assertEqual(res[0], 200)
        self.assertIs(tele["backend_end_confirmed"], True)
        self.assertFalse(q)
        # assistant.error (auch gateway-synthetisiert, z. B. jarvis_timeout) beweist das Backend-Ende NICHT
        err = {"type": "assistant.error", "data": {"code": "jarvis_timeout", "message": "x"}}
        gw, gate, tele, res, q = self.run_script([self.sse(self.VALID_START), self.sse(err)], keep_active=True)
        self.assertIs(tele["backend_end_confirmed"], False)
        self.assertTrue(q)

    def test_f3_06_stream_errors_without_turn_only_whitelisted_are_not_started(self):
        for code, not_started in (("mode_blocked", True), ("jarvis_busy", True), ("invalid_request", True),
                                  ("jarvis_error", False), ("jarvis_timeout", False), ("cancelled", False), ("weird", False)):
            with self.subTest(code=code):
                err = {"type": "assistant.error", "data": {"code": code, "message": "x"}}
                gw, gate, tele, res, q = self.run_script([self.sse(err)], keep_active=False)
                self.assertIs(tele["backend_end_confirmed"], None if not_started else False)
                self.assertEqual(q, not not_started)

    def test_f3_07_connect_failure_before_send_is_not_started_but_mid_stream_transport_error_is_unconfirmed(self):
        gate = InferenceGate(1)
        tele: dict = {}
        st, _b, err = _gateway_stream_ask("http://127.0.0.1:9", {"text": "x"}, TOKEN, None, 2.0, threading.Event(), tele)
        self.assertEqual(st, 0)
        self.assertIs(tele["backend_end_confirmed"], None)              # TCP-Verbindung scheiterte: nichts gesendet
        self.assertFalse(_quarantine_if_unconfirmed(gate, tele))
        # Transportfehler nach Annahme: Verbindung bricht nach dem Start-Event ab, Backend noch aktiv
        gw, gate, tele, res, q = self.run_script([self.sse(self.VALID_START)], keep_active=True)
        self.assertTrue(q)

    def test_f3_08_state_is_unconfirmed_before_any_effective_send_so_unexpected_exceptions_cannot_open_the_gate(self):
        gw = self.gw(gen_s=2.0)
        gate = InferenceGate(1)
        tele: dict = {}
        orig = server._gateway_identity_witness

        def boom(*a, **k):
            raise RuntimeError("unexpected")

        server._gateway_identity_witness = boom
        try:
            res = None
            try:
                res = _gateway_stream_ask(gw.base, {"text": "x"}, TOKEN, None, 5.0, threading.Event(), tele)
            finally:
                q = _quarantine_if_unconfirmed(gate, tele)
        finally:
            server._gateway_identity_witness = orig
        self.assertEqual((res[0], res[2]), (502, "stream_internal_error"))
        self.assertEqual(tele["internal_error"], "RuntimeError")
        self.assertIs(tele["backend_end_confirmed"], False)
        self.assertTrue(q and gate.is_quarantined())
        self.assertEqual(gw.cancel_requests, [{"target": 1}])           # nur der im Strom gelesene Turn, idempotent
        self.assertEqual(len(gw.ask_requests), 1)

    def test_f3_09_cancel_with_invalid_turn_id_is_never_sent(self):
        for bad in (None, True, "1", -3, 0, 2 ** 40, 1.0):
            self.assertEqual(_gateway_cancel_turn("http://127.0.0.1:9", TOKEN, bad), "failed")

    def test_f3_10_status_with_invalid_structure_is_not_a_confirmation(self):
        gw = self.gw(gen_s=0.1)
        for active in ("7", True, 1.5, [], {}):
            gw_fields = {"active": active}
            self.assertEqual(server._gateway_active_turn.__name__, "_gateway_active_turn")
            orig = server._gateway_status_fields
            server._gateway_status_fields = lambda base, token, f=gw_fields: f
            try:
                self.assertEqual(server._gateway_active_turn(gw.base, TOKEN), (False, None))
            finally:
                server._gateway_status_fields = orig
        server_fields = {"no_active_key": 1}
        orig = server._gateway_status_fields
        server._gateway_status_fields = lambda base, token: server_fields
        try:
            self.assertEqual(server._gateway_active_turn(gw.base, TOKEN), (False, None))
        finally:
            server._gateway_status_fields = orig


# ------------------------------------------------------------ SSE-Consumer-Timeouts
class IdleSseFixture:
    """SSE-Fixture mit waehlbarem Protokollverhalten. mode: http10 | http11_close | http11_chunked."""

    def __init__(self, mode, steps, token="t"):
        self.mode = mode
        self.steps = steps
        self.connections = 0
        outer = self

        class H(BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.0" if mode == "http10" else "HTTP/1.1"

            def log_message(self, *a):
                pass

            def _write(self, data):
                if outer.mode == "http11_chunked":
                    self.wfile.write(f"{len(data):x}\r\n".encode() + data + b"\r\n")
                else:
                    self.wfile.write(data)
                self.wfile.flush()

            def do_GET(self):
                outer.connections += 1
                self.send_response(200)
                self.send_header("Content-Type", "text/event-stream")
                if outer.mode == "http11_chunked":
                    self.send_header("Transfer-Encoding", "chunked")
                elif outer.mode == "http11_close":
                    self.send_header("Connection", "close")
                self.end_headers()
                try:
                    for kind, val in outer.steps:
                        if kind == "event":
                            self._write(f"data: {json.dumps(val)}\n\n".encode())
                        elif kind == "comment":
                            self._write(b": keepalive\n\n")
                        elif kind == "sleep":
                            time.sleep(val)
                        elif kind == "close":
                            break
                except OSError:
                    pass
                self.close_connection = True

        self.httpd = ThreadingHTTPServer(("127.0.0.1", 0), H)
        self.httpd.daemon_threads = True
        self.port = self.httpd.server_port
        threading.Thread(target=self.httpd.serve_forever, kwargs={"poll_interval": 0.02}, daemon=True).start()

    def close(self):
        self.httpd.shutdown()
        self.httpd.server_close()


class TestSseConsumerTimeouts(unittest.TestCase):
    MODES = ("http10", "http11_close", "http11_chunked")

    def consumer(self, fx, **kw):
        losses = []
        got = []
        c = VoiceEventConsumer(
            url=f"http://127.0.0.1:{fx.port}/v1/voice/events", token="t", handler=got.append,
            on_loss=losses.append, reconnect_min_s=0.05, reconnect_max_s=0.1, **kw,
        )
        return c, got, losses

    def test_t01_quiet_valid_stream_survives_connect_timeout_in_every_protocol_mode(self):
        for mode in self.MODES:
            with self.subTest(mode=mode):
                fx = IdleSseFixture(mode, [("event", snap(5)), ("sleep", 1.3), ("event", {"proto": "ferrum.voice.v1", "type": "voice.turn", "seq": 6, "ts_ms": 0, "data": {"phase": "start", "turnId": "v1"}}), ("sleep", 1.0)])
                c, got, losses = self.consumer(fx, connect_timeout_s=0.4, read_timeout_s=5.0)
                try:
                    c.start()
                    self.assertTrue(wait_for(lambda: len(got) == 1, 4.0))  # nach 1,3 s Ruhe (> Connect-Timeout)
                    self.assertTrue(c.is_reliable())
                    self.assertEqual(losses, [])
                    self.assertEqual(fx.connections, 1)  # kein Reconnect
                finally:
                    c.stop()
                    fx.close()

    def test_t02_silent_stream_exceeds_read_timeout_is_a_fail_closed_loss(self):
        for mode in self.MODES:
            with self.subTest(mode=mode):
                fx = IdleSseFixture(mode, [("event", snap(5)), ("sleep", 5.0)])
                c, got, losses = self.consumer(fx, connect_timeout_s=0.4, read_timeout_s=0.6)
                try:
                    c.start()
                    self.assertTrue(wait_for(lambda: bool(losses), 4.0))
                    self.assertEqual(losses[0], "connection_lost")
                finally:
                    c.stop()
                    fx.close()

    def test_t03_real_transport_loss_is_fail_closed_in_every_protocol_mode(self):
        for mode in self.MODES:
            with self.subTest(mode=mode):
                fx = IdleSseFixture(mode, [("event", snap(5)), ("close", None)])
                c, got, losses = self.consumer(fx, connect_timeout_s=0.4, read_timeout_s=5.0)
                try:
                    c.start()
                    self.assertTrue(wait_for(lambda: bool(losses), 3.0))
                    self.assertEqual(losses[0], "connection_lost")
                finally:
                    c.stop()
                    fx.close()

    def test_t04_keepalive_comments_keep_stream_alive_within_read_timeout(self):
        for mode in self.MODES:
            with self.subTest(mode=mode):
                steps = [("event", snap(5))] + [("comment", None), ("sleep", 0.3)] * 5
                fx = IdleSseFixture(mode, steps + [("sleep", 0.5)])
                c, got, losses = self.consumer(fx, connect_timeout_s=0.4, read_timeout_s=1.0)
                try:
                    c.start()
                    self.assertTrue(wait_for(lambda: c.is_reliable(), 2.0))
                    time.sleep(1.8)
                    self.assertTrue(c.is_reliable())
                    self.assertEqual(losses, [])
                finally:
                    c.stop()
                    fx.close()

    def test_t05_stop_is_bounded_final_and_does_not_reconnect(self):
        for mode in self.MODES:
            with self.subTest(mode=mode):
                fx = IdleSseFixture(mode, [("event", snap(5)), ("sleep", 4.0)])
                c, got, losses = self.consumer(fx, connect_timeout_s=0.4, read_timeout_s=30.0)
                try:
                    c.start()
                    self.assertTrue(wait_for(lambda: c.is_reliable(), 2.0))
                    t0 = time.monotonic()
                    c.stop(timeout_s=0.5)
                    self.assertLess(time.monotonic() - t0, 1.5)
                    self.assertFalse(c.is_reliable())
                    time.sleep(0.4)
                    self.assertEqual(fx.connections, 1)  # kein Reconnect nach stop()
                finally:
                    fx.close()


if __name__ == "__main__":
    unittest.main()
