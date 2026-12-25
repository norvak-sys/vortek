"""CA05-HF01: Presence Runtime Contract (truthful, turn-bound).

Stellt tatsaechliche Runtime-Zustaende fuer die spaetere SYNAPSE-Oberflaeche
bereit. Zustände werden ausschliesslich aus realen Runtime-Ereignissen und dem
bestehenden OperatingState abgeleitet; es werden keine Aktivitaeten simuliert.

Korrelation: jedes Presence-Ereignis traegt optional `turn_id`, `activity_id`
und `request_id`. Aktive Zustaende sind `listening`, `thinking`, `executing`,
`speaking`; terminale Zustaende sind `completed`, `cancelled`, `error`.
Ambiente Zustaende sind `standby`, `gaming`, `muted`, `offline`.

HF01-Grenze fuer Sprachausgabe: `voice_output=True` ist nur ein Wunsch des
Aufrufers und erzeugt NIE `speaking`. `speaking`, `completed` (nach Audio) und
`cancelled` (Audio-Abbruch) entstehen ausschliesslich aus tatsaechlichen
Audio-Ereignissen der zukuenftigen Voice-Integration:
  - `voice.audio.started` -> `audio_started(turn_id, ...)`
  - `voice.audio.ended`   -> `audio_ended(turn_id, ...)`
  - `voice.audio.cancelled` -> `audio_cancelled(turn_id, ...)`

Spaete Ereignisse fuer alte, neuere oder bereits abgeschlossene Turns werden
verworfen und koennen den aktuellen Presence-Zustand nie ueberschreiben.
"""

from __future__ import annotations

import copy
import threading
import time
from collections import deque
from datetime import datetime, timezone
from typing import Any, Callable

PRESENCE_STATES = (
    "standby",
    "listening",
    "thinking",
    "executing",
    "speaking",
    "awaiting_audio",
    "completed",
    "cancelled",
    "error",
    "gaming",
    "muted",
    "offline",
)
# CA06: `awaiting_audio` = Text steht, Wiedergabe laeuft noch nicht. Aktiv, aber
# bewusst NICHT `speaking`; `speaking` entsteht weiter nur aus `voice.audio.started`.
ACTIVE_TURN_STATES = frozenset({"listening", "thinking", "executing", "speaking", "awaiting_audio"})
TERMINAL_TURN_STATES = frozenset({"completed", "cancelled", "error"})
AMBIENT_STATES = frozenset({"standby", "gaming", "muted", "offline"})

VOICE_AUDIO_STARTED = "voice.audio.started"
VOICE_AUDIO_ENDED = "voice.audio.ended"
VOICE_AUDIO_CANCELLED = "voice.audio.cancelled"
VOICE_AUDIO_EVENTS = frozenset(
    {VOICE_AUDIO_STARTED, VOICE_AUDIO_ENDED, VOICE_AUDIO_CANCELLED}
)

# Bestehende Platform-/Cognitive-Events, die ohne neue Semantik auf Presence
# abgebildet werden. `cognitive.executing` ist autoritativ fuer `executing`.
# `speaking` entsteht nur aus tatsaechlichen Voice-Audio-Events.
EVENT_STATE_MAP: dict[str, str] = {
    "conversation.listening": "listening",
    "conversation.thinking": "thinking",
    "conversation.replied": "completed",
    "conversation.error": "error",
    "cognitive.understanding": "thinking",
    "cognitive.planning": "thinking",
    "cognitive.action_proposed": "thinking",
    "cognitive.permission_check": "thinking",
    "cognitive.executing": "executing",
    "cognitive.result_received": "thinking",
    "cognitive.completed": "completed",
    "cognitive.cancelled": "cancelled",
    "cognitive.failed": "error",
    "cognitive.rejected": "error",
    VOICE_AUDIO_STARTED: "speaking",
    VOICE_AUDIO_ENDED: "completed",
    VOICE_AUDIO_CANCELLED: "cancelled",
    "voice.audio.error": "error",
}


def _now_iso(clock: Callable[[], datetime]) -> str:
    return clock().astimezone(timezone.utc).strftime("%Y-%m-%dT%H:%M:%S.%f")[:-3] + "Z"


def ambient_presence(operating_state: dict[str, Any] | None, *, mic_muted: bool = False) -> str:
    """Projiziert ambiente Zustaende ausschliesslich aus echten Betriebsdaten."""
    state = operating_state if isinstance(operating_state, dict) else {}
    if state.get("power_profile") == "gaming" or (
        isinstance(state.get("device_state"), dict)
        and state["device_state"].get("gaming_detected") is True
    ):
        return "gaming"
    if state.get("connectivity_mode") == "offline":
        return "offline"
    if mic_muted is True:
        return "muted"
    return "standby"


class PresenceRuntime:
    """Begrenzter, thread-sicherer Presence-Zustandsstrom mit Turn-Generationen."""

    def __init__(
        self,
        *,
        clock: Callable[[], datetime] | None = None,
        max_events: int = 256,
        on_event: Callable[[dict[str, Any]], None] | None = None,
        monotonic: Callable[[], float] | None = None,
        audio_start_timeout_ms: int = 5000,
        audio_max_playback_ms: int = 120000,
    ) -> None:
        for value in (audio_start_timeout_ms, audio_max_playback_ms):
            if isinstance(value, bool) or not isinstance(value, int) or not (100 <= value <= 600000):
                raise ValueError("presence_audio_timeout_invalid")
        self._monotonic = monotonic or time.monotonic
        self._audio_start_timeout_ms = audio_start_timeout_ms
        self._audio_max_playback_ms = audio_max_playback_ms
        self._audio_deadline: float | None = None
        # Watchdog-Lebenszyklus: hoechstens EIN daemon-Timer, der beim Setzen einer
        # Frist neu gesetzt und bei jedem terminalen Zustand/`close()` freigegeben
        # wird. Die Auswertung haengt damit nicht von externen Abfragen ab;
        # `expire_stalled()` bleibt zusaetzlich als idempotente Pruefung nutzbar.
        self._watchdog: threading.Timer | None = None
        self._clock = clock or (lambda: datetime.now(timezone.utc))
        self._lock = threading.RLock()
        self._events: deque[dict[str, Any]] = deque(maxlen=max_events)
        self._seq = 0
        self._state = "standby"
        self._turn_id: str | None = None
        self._turn_terminal = False
        self._turn_generation = 0
        self._activity_id: str | None = None
        self._request_id: str | None = None
        self._error_code: str | None = None
        self._on_event = on_event

    def _record(
        self,
        state: str,
        *,
        turn_id: str | None,
        activity_id: str | None = None,
        request_id: str | None = None,
        source_event_type: str,
        error_code: str | None = None,
        detail: str | None = None,
        dedupe: bool = True,
        require_active: bool = False,
        required_state: str | tuple[str, ...] | None = None,
    ) -> dict[str, Any] | None:
        if state not in PRESENCE_STATES:
            raise ValueError(f"presence_state_invalid:{state}")
        with self._lock:
            if require_active:
                # Nur der aktuelle, noch nicht abgeschlossene Turn darf
                # Presence-Zustaende setzen. Spaete Ereignisse alter oder
                # bereits terminaler Turns werden still verworfen.
                if (
                    not isinstance(turn_id, str)
                    or not turn_id
                    or turn_id != self._turn_id
                    or self._turn_terminal
                ):
                    return None
            if required_state is not None:
                allowed = (required_state,) if isinstance(required_state, str) else required_state
                if self._state not in allowed:
                    return None
            if (
                dedupe
                and self._state == state
                and self._turn_id == turn_id
                and self._error_code == error_code
            ):
                # Gleicher realer Zustand im selben Turn: keine doppelte
                # Zustandsmeldung, aber spaetere Korrelations-IDs nachziehen.
                if activity_id is not None:
                    self._activity_id = activity_id
                if request_id is not None:
                    self._request_id = request_id
                return None
            self._seq += 1
            event = {
                "sequence": self._seq,
                "occurred_at_utc": _now_iso(self._clock),
                "state": state,
                "turn_id": turn_id,
                "activity_id": activity_id,
                "request_id": request_id,
                "source_event_type": source_event_type,
                "error_code": error_code,
                "simulated": False,
            }
            if detail:
                event["detail"] = detail[:160]
            self._state = state
            self._turn_id = turn_id
            self._activity_id = activity_id
            self._request_id = request_id
            self._error_code = error_code
            self._turn_terminal = state in TERMINAL_TURN_STATES
            if self._turn_terminal:
                self._audio_deadline = None
                self._disarm_watchdog_locked()
            self._events.append(event)
            snapshot = copy.deepcopy(event)
        callback = self._on_event
        if callback is not None:
            try:
                callback(copy.deepcopy(snapshot))
            except Exception:
                # Presence ist ein Beobachtungsstrom und darf den Turn nicht
                # unterbrechen oder die Sicherheitsgrenze nicht umgehen.
                pass
        return snapshot

    # -------------------------------------------------------------- watchdog
    def _disarm_watchdog_locked(self) -> None:
        timer = self._watchdog
        self._watchdog = None
        if timer is not None:
            timer.cancel()

    def _arm_watchdog_locked(self, timeout_s: float) -> None:
        self._disarm_watchdog_locked()
        self._audio_deadline = float(self._monotonic()) + timeout_s
        timer = threading.Timer(timeout_s + 0.005, self._watchdog_fire)
        timer.daemon = True
        self._watchdog = timer
        timer.start()

    def _watchdog_fire(self) -> None:
        with self._lock:
            # Nur der aktuell gesetzte Timer darf auswerten (kein Altlast-Timer).
            if self._watchdog is not threading.current_thread():
                return
            deadline = self._audio_deadline
            if (
                deadline is None
                or self._turn_terminal
                or self._state not in ("awaiting_audio", "speaking")
            ):
                self._watchdog = None
                return
            remaining = deadline - float(self._monotonic())
            if remaining > 0:
                # Timer kann auf Windows minimal zu frueh feuern.  Dann nicht
                # dauerhaft entwaffnen, sondern fuer die Restfrist neu planen.
                timer = threading.Timer(remaining + 0.005, self._watchdog_fire)
                timer.daemon = True
                self._watchdog = timer
                timer.start()
                return
        try:
            self.expire_stalled()
        except Exception:
            pass

    def close(self) -> None:
        """Gibt den Watchdog-Timer frei (Shutdown/Tests)."""
        with self._lock:
            self._audio_deadline = None
            self._disarm_watchdog_locked()

    def is_turn_active(self, turn_id: str) -> bool:
        with self._lock:
            return bool(turn_id) and turn_id == self._turn_id and not self._turn_terminal

    # ------------------------------------------------------------- lifecycle
    def begin_turn(self, turn_id: str, *, request_id: str | None = None) -> dict[str, Any] | None:
        if not isinstance(turn_id, str) or not turn_id:
            return None
        with self._lock:
            # Neuer Turn waehrend ausstehender/laufender Wiedergabe des alten:
            # der alte Turn wird ehrlich als abgebrochen (superseded) beendet,
            # damit seine spaeten Audio-Events nie den neuen Turn beeinflussen.
            if (
                self._state in ("awaiting_audio", "speaking")
                and not self._turn_terminal
                and self._turn_id
                and self._turn_id != turn_id
            ):
                self._record(
                    "cancelled",
                    turn_id=self._turn_id,
                    activity_id=self._activity_id,
                    request_id=self._request_id,
                    source_event_type="cognitive.superseded",
                    error_code="superseded",
                    dedupe=False,
                )
            self._turn_generation += 1
            self._turn_terminal = False
            self._audio_deadline = None
            self._disarm_watchdog_locked()
        return self._record(
            "listening",
            turn_id=turn_id,
            request_id=request_id,
            source_event_type="conversation.turn_started",
        )

    def mark_thinking(
        self,
        turn_id: str,
        *,
        source_event_type: str = "cognitive.understanding",
        activity_id: str | None = None,
        request_id: str | None = None,
    ) -> dict[str, Any] | None:
        return self._record(
            "thinking",
            turn_id=turn_id,
            activity_id=activity_id,
            request_id=request_id,
            source_event_type=source_event_type,
            require_active=True,
        )

    def mark_executing(
        self, turn_id: str, *, activity_id: str | None, request_id: str | None = None
    ) -> dict[str, Any] | None:
        return self._record(
            "executing",
            turn_id=turn_id,
            activity_id=activity_id,
            request_id=request_id,
            source_event_type="cognitive.executing",
            require_active=True,
        )

    # ------------------------------------------------ CA06 text/audio phases
    def mark_text_ready(
        self,
        turn_id: str,
        *,
        activity_id: str | None = None,
        request_id: str | None = None,
        cancel_event: threading.Event | None = None,
    ) -> dict[str, Any] | None:
        """Text steht; Turn bleibt aktiv bis zu einem realen Audio-Ereignis.

        Startet den Audio-Watchdog (Wiedergabestart muss rechtzeitig gemeldet
        werden). Erzeugt weder `speaking` noch `completed`. Ist das
        `cancel_event` des Turns bereits gesetzt (Barge-in zwischen Textende und
        Phasenwechsel), wird atomar `cancelled/user_cancel` statt
        `awaiting_audio` erzeugt; so geht ein frueher Cancel nie verloren.
        """
        with self._lock:
            if isinstance(cancel_event, threading.Event) and cancel_event.is_set():
                return self._record(
                    "cancelled",
                    turn_id=turn_id,
                    activity_id=activity_id,
                    request_id=request_id,
                    source_event_type="cognitive.cancelled",
                    error_code="user_cancel",
                    dedupe=False,
                    require_active=True,
                )
            ev = self._record(
                "awaiting_audio",
                turn_id=turn_id,
                activity_id=activity_id,
                request_id=request_id,
                source_event_type="cognitive.text_ready",
                require_active=True,
            )
            if ev is not None:
                self._arm_watchdog_locked(self._audio_start_timeout_ms / 1000.0)
            return ev

    def expire_stalled(self) -> dict[str, Any] | None:
        """Watchdog (ereignisgetrieben, kein Timer-Thread): beendet einen Turn,
        dessen Audio-Start oder -Ende ausbleibt, als `cancelled/audio_timeout`."""
        with self._lock:
            deadline = self._audio_deadline
            if (
                deadline is None
                or self._turn_terminal
                or self._state not in ("awaiting_audio", "speaking")
                or float(self._monotonic()) < deadline
            ):
                return None
            turn_id = self._turn_id
            activity_id = self._activity_id
            request_id = self._request_id
        return self._record(
            "cancelled",
            turn_id=turn_id,
            activity_id=activity_id,
            request_id=request_id,
            source_event_type="cognitive.audio_timeout",
            error_code="audio_timeout",
            dedupe=False,
            require_active=True,
        )

    # ------------------------------------------------ actual voice boundary
    def audio_started(
        self,
        turn_id: str,
        *,
        activity_id: str | None = None,
        request_id: str | None = None,
    ) -> dict[str, Any] | None:
        """Tatsaechlicher Audio-Start der Voice-Integration (nicht `voice_output`)."""
        self.expire_stalled()
        ev = self._record(
            "speaking",
            turn_id=turn_id,
            activity_id=activity_id,
            request_id=request_id,
            source_event_type=VOICE_AUDIO_STARTED,
            require_active=True,
        )
        if ev is not None:
            with self._lock:
                if self._turn_id == turn_id and not self._turn_terminal:
                    self._arm_watchdog_locked(self._audio_max_playback_ms / 1000.0)
        return ev

    def audio_ended(
        self,
        turn_id: str,
        *,
        activity_id: str | None = None,
        request_id: str | None = None,
    ) -> dict[str, Any] | None:
        """Tatsaechliches Audio-Ende; nur nach realem `speaking` desselben Turns."""
        return self._record(
            "completed",
            turn_id=turn_id,
            activity_id=activity_id,
            request_id=request_id,
            source_event_type=VOICE_AUDIO_ENDED,
            dedupe=False,
            require_active=True,
            required_state="speaking",
        )

    def audio_cancelled(
        self,
        turn_id: str,
        *,
        activity_id: str | None = None,
        request_id: str | None = None,
    ) -> dict[str, Any] | None:
        """Tatsaechlicher Audio-Abbruch (Barge-in/Stopp) waehrend `speaking`
        oder vor dem Wiedergabestart (`awaiting_audio`)."""
        return self._record(
            "cancelled",
            turn_id=turn_id,
            activity_id=activity_id,
            request_id=request_id,
            source_event_type=VOICE_AUDIO_CANCELLED,
            dedupe=False,
            require_active=True,
            required_state=("speaking", "awaiting_audio"),
        )

    def audio_error(
        self,
        turn_id: str,
        *,
        error_code: str | None = None,
        activity_id: str | None = None,
        request_id: str | None = None,
    ) -> dict[str, Any] | None:
        """Tatsaechlicher Voice-/Wiedergabefehler vor oder waehrend der Wiedergabe."""
        return self._record(
            "error",
            turn_id=turn_id,
            activity_id=activity_id,
            request_id=request_id,
            source_event_type="voice.audio.error",
            error_code=error_code or "voice_error",
            dedupe=False,
            require_active=True,
            required_state=("speaking", "awaiting_audio"),
        )

    def finish_turn(
        self,
        turn_id: str,
        *,
        status: str,
        activity_id: str | None = None,
        request_id: str | None = None,
        error_code: str | None = None,
        voice_output: bool = False,
    ) -> list[dict[str, Any]]:
        """Schliesst einen aktiven Turn ab.

        `voice_output` wird aus Kompatibilitaetsgruenden angenommen, aber
        bewusst ignoriert: ohne tatsaechliches Audio-Event entsteht kein
        `speaking`. Spaete Abschluesse alter/terminaler Turns sind wirkungslos.
        """
        del voice_output
        if status == "completed":
            state = "completed"
            source = "cognitive.completed"
        elif status in ("cancelled", "timed_out"):
            state = "cancelled"
            source = "cognitive.cancelled"
        elif status == "rejected":
            state = "error"
            source = "cognitive.rejected"
        else:
            state = "error"
            source = "cognitive.failed"
        ev = self._record(
            state,
            turn_id=turn_id,
            activity_id=activity_id,
            request_id=request_id,
            source_event_type=source,
            error_code=error_code,
            dedupe=False,
            require_active=True,
        )
        return [ev] if ev is not None else []

    def observe_event(
        self,
        event: dict[str, Any],
        *,
        turn_id: str | None = None,
        request_id: str | None = None,
        defer_terminal: bool = False,
    ) -> dict[str, Any] | None:
        """Bildet ein bestehendes Runtime-Event auf einen Presence-Zustand ab.

        Nur Events des aktuellen, aktiven Turns werden akzeptiert. Alte
        `voice.speaking`/`voice.completed`/`voice.cancelled`-Events werden nicht
        mehr auf `speaking` abgebildet; dafuer gelten ausschliesslich die
        tatsaechlichen `voice.audio.*`-Events.
        """
        if not isinstance(event, dict):
            return None
        event_type = str(event.get("event_type") or "")
        if event_type not in EVENT_STATE_MAP:
            return None
        if not isinstance(turn_id, str) or not turn_id:
            return None
        activity_id = event.get("activity_id")
        activity_id = activity_id if isinstance(activity_id, str) else None
        error_code = event.get("error_code")
        error_code = error_code if isinstance(error_code, str) else None
        if event_type == VOICE_AUDIO_STARTED:
            return self.audio_started(turn_id, activity_id=activity_id, request_id=request_id)
        if event_type == VOICE_AUDIO_ENDED:
            return self.audio_ended(turn_id, activity_id=activity_id, request_id=request_id)
        if event_type == VOICE_AUDIO_CANCELLED:
            return self.audio_cancelled(turn_id, activity_id=activity_id, request_id=request_id)
        state = EVENT_STATE_MAP[event_type]
        if defer_terminal and state in TERMINAL_TURN_STATES:
            return None
        return self._record(
            state,
            turn_id=turn_id,
            activity_id=activity_id,
            request_id=request_id,
            source_event_type=event_type,
            error_code=error_code,
            require_active=True,
        )

    def events(self) -> list[dict[str, Any]]:
        with self._lock:
            return copy.deepcopy(list(self._events))

    def snapshot(
        self,
        operating_state: dict[str, Any] | None = None,
        *,
        mic_muted: bool = False,
    ) -> dict[str, Any]:
        ambient = ambient_presence(operating_state, mic_muted=mic_muted)
        with self._lock:
            current = self._state
            active = current in ACTIVE_TURN_STATES
            effective = current if active else ambient
            return {
                "schema": "vortek.presence.v1",
                "state": current,
                "effective_state": effective,
                "ambient_state": ambient,
                "active_turn": active,
                "turn_id": self._turn_id,
                "activity_id": self._activity_id,
                "request_id": self._request_id,
                "error_code": self._error_code,
                "updated_at_utc": _now_iso(self._clock),
            }
