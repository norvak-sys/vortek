"""Live conversation monitor for the voice panel.

Folds the engine's event stream into a short list of turns. Everything stays in the
memory of this process: nothing is written to disk or to any log, and the list is
gone when the manager stops.
"""
from __future__ import annotations

import re
import json
import threading
import time
import urllib.request
from collections import deque

MAX_TURNS = 30
MAX_TEXT = 4000

EMPTY_CAUSES = {
    "impulsive_noise": "Nur ein Geräusch erkannt (Klick, Tastatur, Knall), keine Sprache.",
    "too_quiet": "Zu leise: Bitte näher ans Mikrofon oder etwas lauter sprechen.",
    "unrecognized": "Ich habe etwas gehört, aber keine Wörter verstanden. Bitte wiederhole den Satz.",
}
DISCARD_REASONS = {
    "empty_buffer": "Keine Audiodaten aufgenommen.",
    "too_short": "Zu kurz, um eine Äußerung zu sein.",
    "no_signal": "Kein ausreichendes Signal erkannt.",
}
OUTCOMES = {
    "completed": "Fertig",
    "clarify": "Rückfrage gestellt",
    "stopped": "Gestoppt",
    "wake_only": "Nur das Weckwort erkannt",
    "empty_transcript": "Nicht verstanden",
    "rejected": "Abgelehnt",
    "ended": "Beendet",
}


def _clip(value) -> str:
    return str(value or "")[:MAX_TEXT]


# Same openings as the gateway's KNOWLEDGE_OPENINGS (routing.rs).
_KNOWLEDGE = re.compile(
    r"^(?:wann wurde|wann ist|wer ist|wer war|wer hat|von wem|in welchem jahr|worum geht es in|"
    r"was weißt du über|erzähl mir (?:was|etwas) über|kennst du)\b"
)

class ConversationLog:
    def __init__(self) -> None:
        self._lock = threading.Lock()
        self._turns: deque = deque(maxlen=MAX_TURNS)
        self._version = 0
        self.connected = False

    def clear(self) -> None:
        with self._lock:
            self._turns.clear()
            self._version += 1

    def snapshot(self, since: int = -1) -> dict:
        with self._lock:
            head = {"version": self._version, "connected": self.connected}
            if since == self._version:
                return {**head, "unchanged": True}
            turns = []
            for turn in self._turns:
                item = {k: v for k, v in turn.items() if k != "tts"}
                item["ttsInput"] = " ".join(turn["tts"][i] for i in sorted(turn["tts"]))
                turns.append(item)
            return {**head, "turns": turns}

    def set_connected(self, value: bool) -> None:
        with self._lock:
            if self.connected != value:
                self.connected = value
                self._version += 1

    def _turn(self, turn_id: str) -> dict:
        for turn in reversed(self._turns):
            if turn["turnId"] == turn_id:
                return turn
        turn = {
            "turnId": turn_id, "time": time.strftime("%H:%M:%S"), "source": "", "input": "",
            "original": "", "answer": "", "status": "Läuft", "note": "", "provider": "", "model": "",
            "routeReason": "", "gpu": "", "actionStatus": None, "tts": {},
        }
        self._turns.append(turn)
        return turn

    def apply(self, event: dict) -> None:
        kind = str(event.get("type") or event.get("kind") or "")
        data = event.get("data")
        if not isinstance(data, dict) or kind == "voice.snapshot":
            return
        phase = str(data.get("phase") or "")
        turn_id = str(data.get("turnId") or "")
        with self._lock:
            if kind == "voice.turn" and phase == "discarded":
                reason = str(data.get("reason") or "")
                turn = self._turn(f"discarded-{self._version}")
                turn["source"] = str(data.get("origin") or "")
                turn["status"] = "Verworfen"
                turn["note"] = DISCARD_REASONS.get(reason, reason)
            elif not turn_id:
                return
            elif kind == "voice.turn":
                turn = self._turn(turn_id)
                if phase == "start":
                    turn["source"] = str(data.get("source") or "")
                    turn["status"] = "Wird erkannt"
                elif phase == "final":
                    outcome = str(data.get("outcome") or "")
                    if not turn["status"].startswith("Fehler") and turn["status"] != "Abgelehnt":
                        turn["status"] = OUTCOMES.get(outcome, outcome or "Fertig")
                elif phase in ("cancelled", "preempted"):
                    turn["status"] = "Unterbrochen"
                else:
                    return
            elif kind == "voice.stt":
                turn = self._turn(turn_id)
                if phase == "final":
                    turn["input"] = _clip(data.get("text"))
                    if data.get("provider") == "api-text":
                        turn["source"] = "text"
                    turn["status"] = "Erkannt"
                elif phase == "normalized":
                    turn["original"] = _clip(data.get("original"))
                    turn["input"] = _clip(data.get("text"))
                elif phase == "empty":
                    turn["source"] = str(data.get("source") or turn["source"])
                    turn["status"] = "Nicht verstanden"
                    turn["note"] = EMPTY_CAUSES.get(str(data.get("cause")), EMPTY_CAUSES["unrecognized"])
                elif phase == "error":
                    self._fail(turn, data, "Spracherkennung")
                else:
                    return
            elif kind == "voice.brain":
                turn = self._turn(turn_id)
                if phase == "start":
                    turn["provider"] = str(data.get("provider") or "")
                    turn["model"] = str(data.get("model") or "")
                    turn["status"] = "Denkt nach"
                elif phase == "done":
                    meta = data.get("meta") if isinstance(data.get("meta"), dict) else {}
                    # The engine only knows its brain adapter; the brain reports the real route.
                    for key in ("provider", "model", "routeReason", "gpu"):
                        if meta.get(key):
                            turn[key] = str(meta[key])
                    # RTDI-07: understandable action status from the local runtime
                    # (proposal, waiting for confirmation, executed, denied, window gone).
                    status = meta.get("actionStatus")
                    if isinstance(status, dict) and status.get("label"):
                        turn["actionStatus"] = {
                            "code": str(status.get("code") or "")[:40],
                            "label": _clip(status.get("label")),
                            "detail": _clip(status.get("detail")),
                        }
                    if meta.get("kind") == "rejected":
                        turn["status"] = OUTCOMES["rejected"]
                    # Display only: the small local model has no sources for facts.
                    if (
                        _KNOWLEDGE.match(str(turn["input"]).strip().lower())
                        and "ferrum-qwen" in turn["model"]
                        and not turn["note"]
                    ):
                        turn["note"] = "Lokales Modell ohne Quellen: Fakten bitte prüfen."
                elif phase == "error":
                    if data.get("code") == "cancelled":
                        turn["status"] = "Unterbrochen"
                    else:
                        self._fail(turn, data, "Antwortmodell")
                else:
                    return
            elif kind == "voice.answer_delta":
                turn = self._turn(turn_id)
                # "text" is the complete answer so far, so repeated or lost events cannot
                # duplicate or drop words.
                turn["answer"] = _clip(data.get("text"))
                turn["status"] = "Antwortet"
            elif kind == "voice.router" and phase == "deterministic":
                turn = self._turn(turn_id)
                turn["answer"] = _clip(data.get("text"))
                turn["routeReason"] = "lokale Messwerte (ohne Modell)"
            elif kind == "voice.clarify":
                self._turn(turn_id)["note"] = "Rückfrage statt Raten."
            elif kind in ("voice.tts", "voice.tts.stream"):
                turn = self._turn(turn_id)
                if phase in ("segment", "start") and data.get("text"):
                    turn["tts"][int(data.get("index") or 0)] = _clip(data.get("text"))
                elif phase == "error" and data.get("code") != "cancelled":
                    self._fail(turn, data, "Sprachausgabe")
                else:
                    return
            else:
                return
            self._version += 1

    @staticmethod
    def _fail(turn: dict, data: dict, stage: str) -> None:
        turn["status"] = f"Fehler: {stage}"
        turn["note"] = _clip(data.get("message") or data.get("code"))

    def follow(self, engine_url: str, token: str, stop: threading.Event) -> None:
        """Blocking reader of the engine's event stream; reconnects while the manager runs."""
        url = engine_url.rstrip("/") + "/v1/voice/events"
        while not stop.is_set():
            try:
                request = urllib.request.Request(url, headers={"Authorization": f"Bearer {token}"})
                with urllib.request.urlopen(request, timeout=60) as stream:
                    self.set_connected(True)
                    for raw in stream:
                        if stop.is_set():
                            break
                        if not raw.startswith(b"data:"):
                            continue
                        try:
                            event = json.loads(raw[5:].decode("utf-8"))
                        except ValueError:
                            continue
                        if isinstance(event, dict):
                            self.apply(event)
            except OSError:
                pass
            self.set_connected(False)
            stop.wait(2.0)
