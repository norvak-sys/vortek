"""CA06 Schritt 3/5: Voice-Anbindung der Cognitive Runtime (Presence + Cancel).

Die Cognitive Runtime bleibt die einzige Turn-Autoritaet. Dieser Adapter
- bildet reale Voice-Ereignisse (`ferrum.voice.v1`) ausschliesslich auf
  Presence-Audio-Zustaende und das `cancel_event` des zugehoerigen Turns ab,
- korreliert Voice-`turnId` <-> Runtime-`turn_id` ueber eine begrenzte Tabelle,
- verwirft Ereignisse mit unbekannter, abgelaufener oder abgeschlossener
  Zuordnung (spaete Ereignisse),
- hat keinen Zugriff auf Engine, Registry, Policy oder Principal-Dienst und kann
  daher keine Autorisierungsentscheidung beeinflussen.

`speaking` entsteht nur aus einem tatsaechlichen Wiedergabestart. Hierfuer ist
das additive Voice-Event `voice.playback {phase: started|ended|cancelled}`
vorgesehen (Koordination mit dem Voice-Owner, Gate R1). `voice.audio`,
`voice.state` oder `voice.tts` werden bewusst NICHT als Wiedergabestart
interpretiert (Synthese/Zustand ist keine Wiedergabe).

`VoiceTurnCoordinator` ist die kontrollierte, rein interne Eintrittsstelle fuer
ein Voice-Transkript (kein HTTP-Endpunkt): Principal-Pflicht (fail-closed durch
die Runtime), Rate-Limit, Turn-Registrierung, `await_audio=True`.
"""

from __future__ import annotations

import re
import threading
import time
from collections import OrderedDict, deque
from typing import Any, Callable

from .presence import PresenceRuntime
from .principals import CREDENTIAL_PREFIX

VOICE_PROTO = "ferrum.voice.v1"
EVENT_PLAYBACK = "voice.playback"
EVENT_BARGE_IN = "voice.barge_in"
EVENT_TURN = "voice.turn"
EVENT_ERROR = "voice.error"
# Einheitliche ID-Validierung (Voice-turnId UND Runtime-turn_id; identisch zur
# Audit-Turn-Referenz): begrenzter Zeichensatz, nie ein Credential-Praefix.
ID_RE = re.compile(r"^[A-Za-z0-9._:-]{1,64}$")
_FORBIDDEN_ID_PREFIXES = (CREDENTIAL_PREFIX, "crd_", "Bearer ")


def is_valid_turn_id(value: Any) -> bool:
    return (
        isinstance(value, str)
        and ID_RE.match(value) is not None
        and not value.startswith(_FORBIDDEN_ID_PREFIXES)
    )


class _Entry:
    """Zuordnung einer Voice-turnId. `runtime_turn_id` ist None zwischen
    Reservierung (Eintritt) und Turn-Erstellung der Runtime."""

    __slots__ = ("runtime_turn_id", "cancel_event", "ts", "token")

    def __init__(self, runtime_turn_id: str | None, cancel_event: threading.Event | None, ts: float, token: object) -> None:
        self.runtime_turn_id = runtime_turn_id
        self.cancel_event = cancel_event
        self.ts = ts
        self.token = token


class VoiceEventAdapter:
    def __init__(
        self,
        presence: PresenceRuntime,
        *,
        max_mappings: int = 32,
        mapping_ttl_s: float = 300.0,
        monotonic: Callable[[], float] | None = None,
        on_cancel: Callable[[str], None] | None = None,
    ) -> None:
        if not isinstance(presence, PresenceRuntime):
            raise ValueError("voice_adapter_presence_invalid")
        if on_cancel is not None and not callable(on_cancel):
            raise ValueError("voice_adapter_on_cancel_invalid")
        self._on_cancel = on_cancel
        if isinstance(max_mappings, bool) or not isinstance(max_mappings, int) or not (1 <= max_mappings <= 256):
            raise ValueError("voice_adapter_max_mappings_invalid")
        self._presence = presence
        self._max = max_mappings
        self._ttl = float(mapping_ttl_s)
        self._monotonic = monotonic or time.monotonic
        self._lock = threading.RLock()
        # voice_turn_id -> _Entry (Reservierung ab Eintritt, Bindung ab Turn-Erstellung)
        self._map: OrderedDict[str, _Entry] = OrderedDict()
        # Cancel-Events fuer noch nicht registrierte Voice-Turns (Race
        # Cancel-vor-Registrierung): beim Reservieren sofort angewandt.
        self._pending_cancel: OrderedDict[str, float] = OrderedDict()
        self.dropped = {"invalid": 0, "unknown_turn": 0, "unsupported": 0, "inactive_turn": 0, "unbound_turn": 0}

    # ----------------------------------------------------------- correlation
    def claim_turn(
        self, voice_turn_id: str, cancel_event: threading.Event | None = None
    ) -> tuple[object | None, str | None]:
        """Atomare Reservierung einer Voice-turnId (Duplicate-Ablehnung).

        Liefert `(token, None)` oder `(None, grund)` mit grund in
        `voice_turn_invalid | duplicate_turn | voice_capacity`. Ein vorgemerkter
        Cancel (Cancel-vor-Eintritt) wird im selben kritischen Abschnitt
        verbraucht und nach dem Lock auf `cancel_event` angewandt. Nur der
        Besitzer des Tokens darf die Reservierung freigeben."""
        if not is_valid_turn_id(voice_turn_id):
            return None, "voice_turn_invalid"
        token = object()
        with self._lock:
            self._purge_locked()
            if voice_turn_id in self._map:
                return None, "duplicate_turn"
            if len(self._map) >= self._max:
                self._evict_inactive_locked()
                if len(self._map) >= self._max:
                    return None, "voice_capacity"
            self._map[voice_turn_id] = _Entry(None, cancel_event, float(self._monotonic()), token)
            pending = self._pending_cancel.pop(voice_turn_id, None) is not None
        if pending and cancel_event is not None:
            cancel_event.set()
        return token, None

    def bind_turn(self, voice_turn_id: str, token: object, runtime_turn_id: str) -> bool:
        if not is_valid_turn_id(runtime_turn_id):
            return False
        with self._lock:
            entry = self._map.get(voice_turn_id)
            if entry is None or entry.token is not token:
                return False
            entry.runtime_turn_id = runtime_turn_id
            return True

    def release_turn(self, voice_turn_id: str, token: object) -> bool:
        """Korrelierte Freigabe: entfernt nur die eigene Reservierung (eine
        parallele Duplicate-Anfrage kann die Zuordnung des Originals nie loesen)."""
        with self._lock:
            entry = self._map.get(voice_turn_id)
            if entry is None or entry.token is not token:
                return False
            del self._map[voice_turn_id]
            return True

    def register_turn(
        self,
        voice_turn_id: str,
        runtime_turn_id: str,
        cancel_event: threading.Event | None = None,
    ) -> bool:
        token, _reason = self.claim_turn(voice_turn_id, cancel_event)
        if token is None:
            return False
        if not self.bind_turn(voice_turn_id, token, runtime_turn_id):
            self.release_turn(voice_turn_id, token)
            return False
        return True

    def forget_turn(self, voice_turn_id: str) -> None:
        self._forget(voice_turn_id)
        with self._lock:
            self._pending_cancel.pop(voice_turn_id, None)

    def mapped_turns(self) -> int:
        with self._lock:
            self._purge_locked()
            return len(self._map)

    def active_turns(self) -> int:
        with self._lock:
            self._purge_locked()
            return sum(
                1
                for e in self._map.values()
                if e.runtime_turn_id is None or self._presence.is_turn_active(e.runtime_turn_id)
            )

    def _notify_cancel(self, reason: str) -> None:
        """RTDI-04: meldet Abbruch/Barge-in an die Runtime (z. B. zur Invalidierung
        offener Aktionsfreigaben). Nie ein harter Fehler im Event-Pfad."""
        callback = self._on_cancel
        if callback is None:
            return
        try:
            callback(str(reason or "cancel"))
        except Exception:
            pass

    def cancel_all(self, error_code: str = "voice_event_loss") -> int:
        """Fail-closed bei nicht belastbarer Event-Korrelation: alle zugeordneten
        Turns abbrechen (Inferenz-Cancel + Presence `error`), Zuordnungen loesen."""
        with self._lock:
            entries = list(self._map.items())
            self._map.clear()
            self._pending_cancel.clear()
        self._notify_cancel("voice_event_loss")
        for _vid, e in entries:
            if e.cancel_event is not None:
                e.cancel_event.set()
            if e.runtime_turn_id is not None and self._presence.is_turn_active(e.runtime_turn_id):
                self._presence.audio_error(e.runtime_turn_id, error_code=error_code)
        return len(entries)

    @staticmethod
    def _valid_id(value: Any) -> bool:
        return is_valid_turn_id(value)

    def _purge_locked(self) -> None:
        now = float(self._monotonic())
        for key in [k for k, e in self._map.items() if now - e.ts > self._ttl]:
            del self._map[key]
        for key in [k for k, ts in self._pending_cancel.items() if now - ts > self._ttl]:
            del self._pending_cancel[key]

    def _evict_inactive_locked(self) -> None:
        """Nur Zuordnungen beendeter Turns duerfen verdraengt werden; aktive
        Zuordnungen (Cancel-Pfad) werden nie still verworfen."""
        for key in [
            k
            for k, e in self._map.items()
            if e.runtime_turn_id is not None and not self._presence.is_turn_active(e.runtime_turn_id)
        ]:
            del self._map[key]

    def _lookup_or_pend(
        self, voice_turn_id: Any, cancel_like: bool
    ) -> tuple[bool, str | None, threading.Event | None]:
        """Atomar: Zuordnung nachschlagen ODER (bei Cancel ohne Zuordnung)
        Pending-Cancel vormerken. Zwischen Lookup und Vormerkung kann keine
        Reservierung dazwischentreten (kein verlorener Cancel).
        Rueckgabe: (gefunden, runtime_turn_id|None, cancel_event)."""
        if not is_valid_turn_id(voice_turn_id):
            return False, None, None
        with self._lock:
            self._purge_locked()
            entry = self._map.get(voice_turn_id)
            if entry is not None:
                return True, entry.runtime_turn_id, entry.cancel_event
            if cancel_like:
                self._pending_cancel[voice_turn_id] = float(self._monotonic())
                self._pending_cancel.move_to_end(voice_turn_id)
                while len(self._pending_cancel) > self._max:
                    self._pending_cancel.popitem(last=False)
            return False, None, None

    def _forget(self, voice_turn_id: str) -> None:
        with self._lock:
            self._map.pop(voice_turn_id, None)

    # ----------------------------------------------------------------- events
    def tick(self) -> dict[str, Any] | None:
        """Ereignisgetriebener Watchdog-Takt (kein Timer-Thread)."""
        return self._presence.expire_stalled()

    def handle_event(self, envelope: Any) -> dict[str, Any] | None:
        """Verarbeitet ein `ferrum.voice.v1`-Envelope. Liefert das erzeugte
        Presence-Ereignis oder None (verworfen/ohne Zustandswirkung)."""
        self._presence.expire_stalled()
        if (
            not isinstance(envelope, dict)
            or envelope.get("proto") != VOICE_PROTO
            or not isinstance(envelope.get("type"), str)
            or not isinstance(envelope.get("data"), dict)
        ):
            self.dropped["invalid"] += 1
            return None
        etype = envelope["type"]
        data = envelope["data"]
        if etype not in (EVENT_PLAYBACK, EVENT_BARGE_IN, EVENT_TURN, EVENT_ERROR):
            self.dropped["unsupported"] += 1
            return None
        voice_turn_id = data.get("turnId")
        phase = data.get("phase")
        cancel_like = (
            (etype == EVENT_BARGE_IN and phase in ("detected", "stop"))
            or (etype == EVENT_TURN and phase in ("cancelled", "stopped"))
            or (etype == EVENT_PLAYBACK and phase in ("cancelled", "error"))
            or etype == EVENT_ERROR
        )
        if cancel_like:
            # RTDI-04: Abbruch/Barge-in/Wiedergabefehler invalidiert offene
            # Aktionsfreigaben unabhaengig davon, ob die Voice-turnId bereits
            # zugeordnet ist.
            cancel_reason = (
                "barge_in"
                if etype == EVENT_BARGE_IN
                else "turn_cancelled"
                if etype == EVENT_TURN
                else "playback_cancelled"
                if etype == EVENT_PLAYBACK
                else "voice_error"
            )
            self._notify_cancel(cancel_reason)
        found, runtime_turn_id, cancel_event = self._lookup_or_pend(voice_turn_id, cancel_like)
        if not found:
            self.dropped["unknown_turn"] += 1
            return None
        if cancel_like and cancel_event is not None:
            # Cancel wirkt in JEDER Turnphase (Planung, Inferenz, Awaiting,
            # Playback), auch vor der Turn-Erstellung der Runtime (reserviert),
            # unabhaengig vom Presence-Zustand und vor jeder Zustandsabfrage.
            cancel_event.set()
        if runtime_turn_id is None:
            # Reserviert, Runtime-Turn noch nicht erstellt: nur Cancel wirkt.
            self.dropped["unbound_turn"] += 1
            return None
        if not self._presence.is_turn_active(runtime_turn_id):
            # Turn bereits beendet/abgeloest: spaetes Event, Zuordnung freigeben.
            self._forget(voice_turn_id)
            self.dropped["inactive_turn"] += 1
            return None

        if etype == EVENT_PLAYBACK:
            if phase == "started":
                return self._presence.audio_started(runtime_turn_id)
            if phase == "ended":
                ev = self._presence.audio_ended(runtime_turn_id)
                self._forget(voice_turn_id)
                return ev
            if phase == "cancelled":
                return self._cancel(
                    voice_turn_id, runtime_turn_id, cancel_event, reason="playback_cancelled"
                )
            if phase == "error":
                # Wiedergabefehler (z. B. Geraet/Decoder): ehrlich als Fehler, nicht als Abbruch.
                code = data.get("code")
                code = code if isinstance(code, str) and 0 < len(code) <= 64 else "playback_error"
                ev = self._presence.audio_error(runtime_turn_id, error_code=code)
                self._forget(voice_turn_id)
                return ev
            self.dropped["invalid"] += 1
            return None

        if etype == EVENT_BARGE_IN:
            if phase in ("detected", "stop"):
                return self._cancel(
                    voice_turn_id, runtime_turn_id, cancel_event, reason="barge_in"
                )
            self.dropped["invalid"] += 1
            return None

        if etype == EVENT_TURN:
            if phase in ("cancelled", "stopped"):
                return self._cancel(
                    voice_turn_id, runtime_turn_id, cancel_event, reason="turn_cancelled"
                )
            return None  # start/final/empty haben keine Presence-Wirkung

        # voice.error
        code = data.get("code")
        code = code if isinstance(code, str) and 0 < len(code) <= 64 else "voice_error"
        self._notify_cancel("voice_error")
        if cancel_event is not None:
            cancel_event.set()
        ev = self._presence.audio_error(runtime_turn_id, error_code=code)
        self._forget(voice_turn_id)
        return ev

    def _cancel(
        self,
        voice_turn_id: str,
        runtime_turn_id: str,
        cancel_event: threading.Event | None,
        *,
        reason: str = "cancel",
    ) -> dict[str, Any] | None:
        # Barge-in: laufende Inferenz/Planung des Turns abbrechen; bereits
        # verworfene Ergebnisse werden von der Runtime nie ausgewertet.
        self._notify_cancel(reason)
        if cancel_event is not None:
            cancel_event.set()
        ev = self._presence.audio_cancelled(runtime_turn_id)
        self._forget(voice_turn_id)
        return ev


class VoiceTurnCoordinator:
    """Kontrollierte interne Eintrittsstelle fuer Voice-Transkripte (kein HTTP)."""

    def __init__(
        self,
        bridge: Any,
        adapter: VoiceEventAdapter,
        *,
        max_turns: int = 6,
        window_s: float = 10.0,
        monotonic: Callable[[], float] | None = None,
        auth_service: Any | None = None,
        audit_log: Any | None = None,
    ) -> None:
        if isinstance(max_turns, bool) or not isinstance(max_turns, int) or not (1 <= max_turns <= 120):
            raise ValueError("voice_coordinator_rate_invalid")
        self._bridge = bridge
        self._adapter = adapter
        self._auth = auth_service
        self._audit = audit_log
        self._rl_audit_until = 0.0
        self.audit_failures = 0
        self._max_turns = max_turns
        self._window = float(window_s)
        self._monotonic = monotonic or time.monotonic
        self._lock = threading.Lock()
        self._stamps: deque[float] = deque()

    def _rate_ok(self) -> bool:
        return self._rate_decision()[0]

    def _rate_decision(self) -> tuple[bool, bool]:
        """Atomar: (erlaubt, Audit-Eintrag faellig). Hoechstens EIN `rate_limited`-
        Audit je Fenster, auch bei parallelen Anfragen (Entscheidung und
        Audit-Fenster im selben kritischen Abschnitt)."""
        now = float(self._monotonic())
        with self._lock:
            while self._stamps and now - self._stamps[0] > self._window:
                self._stamps.popleft()
            if len(self._stamps) >= self._max_turns:
                if now >= self._rl_audit_until:
                    self._rl_audit_until = now + self._window
                    return False, True
                return False, False
            self._stamps.append(now)
            return True, False

    def handle_voice_turn(
        self,
        principal: Any,
        voice_turn_id: str,
        transcript: str,
        *,
        cancel_event: threading.Event | None = None,
        session_key: str | None = None,
        _rate_checked: bool = False,
    ) -> dict[str, Any]:
        """Transkript -> Cognitive Runtime. Ohne gueltigen Principal lehnt die
        Runtime fail-closed ab (`identity_missing`); Sprache ist keine Identitaet.

        Korrelation und Cancel gelten ab Turn-Erstellung: `on_turn_started`
        registriert die Zuordnung, bevor Identitaet, Routing oder Inferenz laufen.
        Nach Rueckgabe bleibt die Zuordnung nur bestehen, solange Audio erwartet
        wird; in jedem anderen Fall (auch bei Ausnahmen) wird sie freigegeben.
        """
        if not is_valid_turn_id(voice_turn_id):
            return {"schema": "vortek.voice-turn.v1", "status": "rejected", "error_code": "voice_turn_invalid"}
        if not _rate_checked and not self._rate_ok():
            return {
                "schema": "vortek.voice-turn.v1",
                "status": "rejected",
                "error_code": "rate_limited",
                "voice_turn_id": voice_turn_id,
            }
        cancel = cancel_event if cancel_event is not None else threading.Event()
        # Atomare Reservierung VOR jeder Verarbeitung: Duplicate-Turns werden
        # abgelehnt, ein Cancel vor Eintritt wird sofort angewandt.
        token, reason = self._adapter.claim_turn(voice_turn_id, cancel)
        if token is None:
            return {
                "schema": "vortek.voice-turn.v1",
                "status": "rejected",
                "error_code": reason or "voice_turn_invalid",
                "voice_turn_id": voice_turn_id,
                "executed": False,
            }

        def started(turn_id: str) -> None:
            self._adapter.bind_turn(voice_turn_id, token, turn_id)

        keep = False
        try:
            out = self._bridge.handle_turn(
                principal,
                transcript,
                cancel_event=cancel,
                voice_output=True,
                session_key=session_key,
                await_audio=True,
                on_turn_started=started,
                voice_turn_id=voice_turn_id,
            )
            keep = out.get("phase") == "awaiting_audio"
        finally:
            if not keep:
                # Korrelierte Freigabe: nur die eigene Reservierung.
                self._adapter.release_turn(voice_turn_id, token)
        out["voice_turn_id"] = voice_turn_id
        return out

    def _audit_rejection(self, reason: str, presented: bool, well_formed: bool, voice_turn_id: str) -> None:
        """Audit-Fehler aendern die Ablehnung nicht (sie ist bereits fail-closed),
        werden aber gezaehlt und sind sichtbar (`audit_failures`)."""
        if self._audit is None:
            return
        try:
            self._audit.write_identity_rejection(
                channel="voice",
                reason_code=reason,
                credential_presented=presented,
                format_valid=well_formed,
                turn_ref=voice_turn_id,
            )
        except Exception:
            with self._lock:
                self.audit_failures += 1

    def handle_voice_turn_with_credential(
        self,
        credential_secret: Any,
        session_id: Any,
        device_id: Any,
        voice_turn_id: str,
        transcript: str,
        *,
        cancel_event: threading.Event | None = None,
    ) -> dict[str, Any]:
        """Wie `handle_voice_turn`, aber mit serverseitiger Credential-Pruefung
        ueber den bestehenden `TrustedPrincipalService`. Das Rate-Limit greift
        VOR der Pruefung (Schutz vor Credential-Raten); fehlgeschlagene Pruefung
        fuehrt weder zu Runtime-Aufruf noch zu Registrierung."""
        if self._auth is None:
            return {"schema": "vortek.voice-turn.v1", "status": "rejected", "error_code": "identity_invalid"}
        if not is_valid_turn_id(voice_turn_id):
            return {"schema": "vortek.voice-turn.v1", "status": "rejected", "error_code": "voice_turn_invalid"}
        presented = isinstance(credential_secret, str) and bool(credential_secret)
        well_formed = presented and credential_secret.startswith(CREDENTIAL_PREFIX)
        allowed, audit_due = self._rate_decision()
        if not allowed:
            if audit_due:
                self._audit_rejection("rate_limited", presented, well_formed, voice_turn_id)
            return {
                "schema": "vortek.voice-turn.v1",
                "status": "rejected",
                "error_code": "rate_limited",
                "voice_turn_id": voice_turn_id,
            }
        try:
            principal = self._auth.authenticate(credential_secret, session_id=session_id, device_id=device_id)
        except Exception as exc:  # AuthError und alles andere: fail-closed
            code = getattr(exc, "code", "identity_invalid")
            self._audit_rejection(code if isinstance(code, str) else "identity_invalid", presented, well_formed, voice_turn_id)
            return {
                "schema": "vortek.voice-turn.v1",
                "status": "rejected",
                "error_code": code if isinstance(code, str) else "identity_invalid",
                "voice_turn_id": voice_turn_id,
                "executed": False,
            }
        return self.handle_voice_turn(
            principal, voice_turn_id, transcript, cancel_event=cancel_event, _rate_checked=True
        )
