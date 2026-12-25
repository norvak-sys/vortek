"""Conversation monitor: folding engine events into turns (synthetic events, no engine)."""
import json
import sys
import threading
import unittest
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from conversation import MAX_TURNS, ConversationLog  # noqa: E402


def ev(kind, **data):
    return {"type": kind, "data": data}


class ConversationLogTests(unittest.TestCase):
    def turn(self, events):
        log = ConversationLog()
        for event in events:
            log.apply(event)
        turns = log.snapshot()["turns"]
        self.assertEqual(len(turns), 1)
        return turns[0]

    def test_full_turn_shows_input_answer_route_and_tts_text(self):
        turn = self.turn([
            ev("voice.turn", phase="start", turnId="t1", source="hands-free"),
            ev("voice.stt", phase="final", turnId="t1", text="Wie spät ist es?", provider="sherpa-onnx"),
            ev("voice.brain", phase="start", turnId="t1", provider="cognitive", model="adapter"),
            ev("voice.answer_delta", turnId="t1", delta="Es ist ", text="Es ist "),
            ev("voice.answer_delta", turnId="t1", delta="neun Uhr.", text="Es ist neun Uhr."),
            ev("voice.answer_delta", turnId="t1", delta="neun Uhr.", text="Es ist neun Uhr."),
            ev("voice.tts", phase="segment", turnId="t1", index=1, text="Zweiter Satz."),
            ev("voice.tts", phase="segment", turnId="t1", index=0, text="Es ist neun Uhr."),
            ev("voice.tts", phase="segment", turnId="t1", index=0, text="Es ist neun Uhr."),
            ev("voice.brain", phase="done", turnId="t1",
               meta={"provider": "local", "model": "m:1", "routeReason": "local_default"}),
            ev("voice.turn", phase="final", turnId="t1", outcome="completed"),
        ])
        self.assertEqual(turn["input"], "Wie spät ist es?")
        self.assertEqual(turn["answer"], "Es ist neun Uhr.")
        self.assertEqual(turn["ttsInput"], "Es ist neun Uhr. Zweiter Satz.")
        self.assertEqual((turn["provider"], turn["model"], turn["routeReason"]), ("local", "m:1", "local_default"))
        self.assertEqual(turn["status"], "Fertig")

    def test_action_status_from_runtime_is_shown_in_monitor(self):
        turn = self.turn([
            ev("voice.turn", phase="start", turnId="t1"),
            ev("voice.stt", phase="final", turnId="t1", text="Mach bitte den Aktionsbutton"),
            ev("voice.brain", phase="done", turnId="t1", meta={
                "provider": "ollama-local",
                "model": "ferrum-qwen:4b",
                "actionStatus": {
                    "code": "pending_confirmation",
                    "label": "Wartet auf Bestätigung",
                    "detail": "Soll ich im Fenster 'RTDI Test App' auf Button 'Aktion ausführen' klicken?",
                },
            }),
            ev("voice.turn", phase="final", turnId="t1", outcome="completed"),
        ])
        self.assertEqual(turn["actionStatus"]["code"], "pending_confirmation")
        self.assertEqual(turn["actionStatus"]["label"], "Wartet auf Bestätigung")
        self.assertIn("Aktion ausführen", turn["actionStatus"]["detail"])
        self.assertEqual(turn["status"], "Fertig")
        plain = self.turn([
            ev("voice.turn", phase="start", turnId="t2"),
            ev("voice.brain", phase="done", turnId="t2", meta={"provider": "local"}),
        ])
        self.assertIsNone(plain["actionStatus"])

    def test_spoken_rejection_stays_marked_as_rejected(self):
        turn = self.turn([
            ev("voice.stt", phase="final", turnId="t1", text="Öffne den Editor.", provider="api-text"),
            ev("voice.answer_delta", turnId="t1", text="Das habe ich abgelehnt."),
            ev("voice.brain", phase="done", turnId="t1",
               meta={"kind": "rejected", "routeReason": "Von JARVIS abgelehnt (jarvis_denied)"}),
            ev("voice.tts", phase="segment", turnId="t1", index=0, text="Das habe ich abgelehnt."),
            ev("voice.turn", phase="final", turnId="t1", outcome="completed"),
        ])
        self.assertEqual(turn["status"], "Abgelehnt")
        self.assertIn("jarvis_denied", turn["routeReason"])
        self.assertEqual(turn["ttsInput"], "Das habe ich abgelehnt.")

    def test_empty_transcript_is_explained(self):
        turn = self.turn([
            ev("voice.turn", phase="start", turnId="t1", source="hands-free"),
            ev("voice.stt", phase="final", turnId="t1", text="", provider="sherpa-onnx"),
            ev("voice.stt", phase="empty", turnId="t1", cause="impulsive_noise"),
            ev("voice.turn", phase="final", turnId="t1", outcome="empty_transcript"),
        ])
        self.assertEqual(turn["status"], "Nicht verstanden")
        self.assertIn("Geräusch", turn["note"])

    def test_errors_stay_visible_and_discards_are_listed(self):
        turn = self.turn([
            ev("voice.brain", phase="error", turnId="t1", code="brain_error", message="Modell nicht erreichbar"),
            ev("voice.turn", phase="final", turnId="t1", outcome="completed"),
        ])
        self.assertEqual((turn["status"], turn["note"]), ("Fehler: Antwortmodell", "Modell nicht erreichbar"))
        turn = self.turn([ev("voice.turn", phase="discarded", reason="too_short", origin="hands-free")])
        self.assertIn("Zu kurz", turn["note"])

    def test_bounded_versioned_and_clearable(self):
        log = ConversationLog()
        for i in range(MAX_TURNS + 5):
            log.apply(ev("voice.turn", phase="start", turnId=f"t{i}"))
        data = log.snapshot()
        self.assertEqual(len(data["turns"]), MAX_TURNS)
        self.assertTrue(log.snapshot(data["version"])["unchanged"])
        log.apply(ev("voice.audio", turnId="t1"))
        log.apply(ev("voice.snapshot", seq=1))
        self.assertTrue(log.snapshot(data["version"])["unchanged"])
        log.clear()
        self.assertEqual(log.snapshot(data["version"])["turns"], [])

    def test_follows_event_stream_with_token(self):
        seen = []

        class Engine(BaseHTTPRequestHandler):
            def log_message(self, *args):
                pass

            def do_GET(self):
                seen.append(self.headers.get("Authorization"))
                self.send_response(200)
                self.send_header("Content-Type", "text/event-stream")
                self.end_headers()
                body = json.dumps(ev("voice.stt", phase="final", turnId="t1", text="Grüße"), ensure_ascii=False)
                self.wfile.write(f": keepalive\n\nevent: voice.stt\ndata: {body}\n\n".encode("utf-8"))

        server = ThreadingHTTPServer(("127.0.0.1", 0), Engine)
        threading.Thread(target=server.serve_forever, daemon=True).start()
        log, stop = ConversationLog(), threading.Event()
        reader = threading.Thread(target=log.follow, args=(f"http://127.0.0.1:{server.server_port}", "tok", stop))
        reader.start()
        try:
            for _ in range(100):
                if log.snapshot()["turns"]:
                    break
                stop.wait(0.05)
            self.assertEqual(log.snapshot()["turns"][0]["input"], "Grüße")
            self.assertEqual(seen[0], "Bearer tok")
        finally:
            stop.set()
            reader.join(5)
            server.shutdown()
            server.server_close()


if __name__ == "__main__":
    unittest.main()


class NormalizedTranscriptTests(unittest.TestCase):
    def test_original_and_normalized_transcript_stay_distinguishable(self):
        log = ConversationLog()
        for event in (
            ev("voice.stt", phase="final", turnId="t1", text="Enevidia dreißig, achtzig"),
            ev("voice.stt", phase="normalized", turnId="t1", original="Enevidia dreißig, achtzig", text="NVIDIA 3080"),
        ):
            log.apply(event)
        turn = log.snapshot()["turns"][-1]
        self.assertEqual(turn["input"], "NVIDIA 3080")
        self.assertEqual(turn["original"], "Enevidia dreißig, achtzig")
