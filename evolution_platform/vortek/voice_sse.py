"""CA07-D1: SSE-Consumer fuer die bestehende Voice-Schnittstelle (`GET /v1/voice/events`).

Die Plattform ist hier reiner Client der vorhandenen Voice-Engine (Option C der
R3-Entscheidung): kein neuer Dienst, kein neues Protokoll. Der Consumer

- haengt sich nur an einen Loopback-Host (Token verlaesst nie den Rechner),
- prueft die Sequenznummern (`seq`) jedes Envelopes lueckenlos,
- erkennt Eventverlust (Luecke, Lag-Snapshot, Engine-Neustart, Verbindungsabbruch,
  Lese-Timeout) und bricht dann ALLE zugeordneten Voice-Turns fail-closed ab,
- synchronisiert nach Verlust ausschliesslich ueber einen neuen Snapshot
  (Reconnect), nie durch Raten,
- meldet `is_reliable()`; solange es `False` ist, nimmt die Plattform keine neuen
  Voice-Turns an.

Er liefert nur Voice-Envelopes an `handler` (Presence/Cancel ueber den
`VoiceEventAdapter`) und hat keinen Zugriff auf Engine, Policy oder Principals.
Reconnect betrifft ausschliesslich diesen Event-Kanal; es gibt keinen
Inferenz-Retry.
"""

from __future__ import annotations

import http.client
import json
import socket
import threading
import time
import urllib.parse
from typing import Any, Callable

VOICE_PROTO = "ferrum.voice.v1"
EVENT_SNAPSHOT = "voice.snapshot"
_LOOPBACK_HOSTS = ("127.0.0.1", "localhost", "::1")
_MAX_EVENT_BYTES = 262_144

STATE_DISCONNECTED = "disconnected"
STATE_CONNECTING = "connecting"
STATE_SYNCED = "synced"
STATE_STOPPED = "stopped"


class VoiceEventConsumer:
    def __init__(
        self,
        *,
        url: str,
        token: str,
        handler: Callable[[dict[str, Any]], Any],
        on_loss: Callable[[str], Any] | None = None,
        reconnect_min_s: float = 0.5,
        reconnect_max_s: float = 10.0,
        read_timeout_s: float = 45.0,
        connect_timeout_s: float = 2.0,
    ) -> None:
        parts = urllib.parse.urlsplit(url)
        if parts.scheme != "http" or (parts.hostname or "") not in _LOOPBACK_HOSTS or not parts.port:
            raise ValueError("voice_events_url_not_loopback")
        if not isinstance(token, str) or not token or any(c in token for c in "\r\n"):
            raise ValueError("voice_events_token_invalid")
        if not (0 < reconnect_min_s <= reconnect_max_s) or read_timeout_s <= 0 or connect_timeout_s <= 0:
            raise ValueError("voice_events_timing_invalid")
        self._host = parts.hostname or "127.0.0.1"
        self._port = int(parts.port)
        self._path = parts.path or "/v1/voice/events"
        self._token = token
        self._handler = handler
        self._on_loss = on_loss
        self._rmin = float(reconnect_min_s)
        self._rmax = float(reconnect_max_s)
        self._read_timeout = float(read_timeout_s)
        self._connect_timeout = float(connect_timeout_s)
        self._lock = threading.Lock()
        self._state = STATE_DISCONNECTED
        self._last_seq: int | None = None
        self._stop = threading.Event()
        self._thread: threading.Thread | None = None
        self._conn: http.client.HTTPConnection | None = None
        self._sock: socket.socket | None = None
        self.counters = {
            "events": 0,
            "snapshots": 0,
            "gaps": 0,
            "duplicates": 0,
            "invalid": 0,
            "losses": 0,
            "reconnects": 0,
            "handler_errors": 0,
            "connection_errors": 0,
        }
        self.last_error_code: str | None = None

    # ---------------------------------------------------------------- status
    def is_reliable(self) -> bool:
        with self._lock:
            return self._state == STATE_SYNCED

    def status(self) -> dict[str, Any]:
        with self._lock:
            return {
                "state": self._state,
                "reliable": self._state == STATE_SYNCED,
                "last_seq": self._last_seq,
                "last_error_code": self.last_error_code,
                **self.counters,
            }

    def _set_state(self, state: str) -> None:
        with self._lock:
            if self._state != STATE_STOPPED:
                self._state = state

    # --------------------------------------------------------------- ingest
    def ingest(self, envelope: Any) -> str:
        """Verarbeitet ein Envelope (Sequenzpruefung). Rueckgabe:
        `delivered | snapshot | duplicate | invalid | gap | loss`. `gap`/`loss`
        bedeuten: Eventverlust, alle Turns abgebrochen, Resync (Reconnect) noetig."""
        if (
            not isinstance(envelope, dict)
            or envelope.get("proto") != VOICE_PROTO
            or not isinstance(envelope.get("type"), str)
            or not isinstance(envelope.get("data"), dict)
        ):
            self.counters["invalid"] += 1
            return "invalid"
        seq = envelope.get("seq")
        if isinstance(seq, bool) or not isinstance(seq, int) or seq < 0:
            # Ohne pruefbare Sequenz ist keine belastbare Korrelation moeglich.
            self.counters["invalid"] += 1
            self._loss("seq_invalid")
            return "loss"
        if envelope["type"] == EVENT_SNAPSHOT:
            return self._ingest_snapshot(seq, envelope)
        with self._lock:
            synced = self._state == STATE_SYNCED
            last = self._last_seq
        if not synced or last is None:
            # Event vor dem ersten Snapshot: nicht einordenbar, nicht zustellen.
            self.counters["invalid"] += 1
            return "invalid"
        if seq <= last:
            self.counters["duplicates"] += 1
            return "duplicate"
        if seq != last + 1:
            self.counters["gaps"] += 1
            self._loss("seq_gap")
            return "gap"
        with self._lock:
            self._last_seq = seq
        self.counters["events"] += 1
        try:
            self._handler(envelope)
        except Exception:  # Handler-Fehler duerfen den Kanal nicht beenden
            self.counters["handler_errors"] += 1
        return "delivered"

    def _ingest_snapshot(self, seq: int, envelope: dict[str, Any]) -> str:
        with self._lock:
            was_synced = self._state == STATE_SYNCED
            last = self._last_seq
        self.counters["snapshots"] += 1
        if was_synced and last is not None:
            # Snapshot mitten im Strom = Server-Lag (oder Neustart): Events
            # dazwischen sind verloren -> Turns abbrechen, dann auf neuer Basis.
            # Auch bei gleicher seq: ein Mid-Stream-Snapshot entsteht nur nach Lag.
            self._loss("snapshot_resync")
        with self._lock:
            if self._state != STATE_STOPPED:
                self._state = STATE_SYNCED
            self._last_seq = seq
        return "snapshot"

    def _loss(self, code: str) -> None:
        self.counters["losses"] += 1
        self.last_error_code = code
        with self._lock:
            if self._state == STATE_SYNCED and code in ("seq_gap", "seq_invalid"):
                # Erst nach neuem Snapshot wieder belastbar.
                self._state = STATE_DISCONNECTED
        if self._on_loss is not None:
            try:
                self._on_loss(code)
            except Exception:
                self.counters["handler_errors"] += 1

    # ------------------------------------------------------------ SSE reader
    def _read_events(self, resp: http.client.HTTPResponse):
        """Erzeugt dekodierte Envelopes aus einem SSE-Strom (nur `data:`-Zeilen)."""
        data_lines: list[str] = []
        size = 0
        while not self._stop.is_set():
            raw = resp.readline(_MAX_EVENT_BYTES + 1)
            if not raw:
                return  # Verbindungsende
            if len(raw) > _MAX_EVENT_BYTES:
                raise ValueError("event_too_large")
            line = raw.decode("utf-8", errors="replace").rstrip("\r\n")
            if line == "":
                if data_lines:
                    payload = "\n".join(data_lines)
                    data_lines, size = [], 0
                    try:
                        yield json.loads(payload)
                    except ValueError:
                        yield None
                continue
            if line.startswith(":"):
                continue  # keepalive/Kommentar
            if line.startswith("data:"):
                size += len(line)
                if size > _MAX_EVENT_BYTES:
                    raise ValueError("event_too_large")
                data_lines.append(line[5:].lstrip(" "))

    def _session(self) -> None:
        conn = http.client.HTTPConnection(self._host, self._port, timeout=self._connect_timeout)
        with self._lock:
            self._conn = conn
        try:
            # Connect-/Header-Timeout und Lese-Timeout getrennt: wir halten die Socket-Referenz
            # selbst. `conn.sock` wird von http.client bei `will_close`-Antworten (HTTP/1.0,
            # `Connection: close`) auf None gesetzt, der Strom laeuft dann ueber resp.fp weiter;
            # das Lese-Timeout muss daher am Socket-Objekt selbst gesetzt werden.
            sock = socket.create_connection((self._host, self._port), timeout=self._connect_timeout)
            conn.sock = sock
            self._sock = sock
            conn.request(
                "GET",
                self._path,
                headers={
                    "Authorization": f"Bearer {self._token}",
                    "Accept": "text/event-stream",
                    "Cache-Control": "no-cache",
                },
            )
            resp = conn.getresponse()
            if resp.status != 200:
                self.last_error_code = f"http_{resp.status}"
                self.counters["connection_errors"] += 1
                return
            sock.settimeout(self._read_timeout)
            for env in self._read_events(resp):
                result = self.ingest(env)
                if result in ("gap", "loss"):
                    return  # Resync ueber neue Verbindung/neuen Snapshot
        finally:
            try:
                conn.close()
            except Exception:
                pass
            with self._lock:
                self._conn = None

    def _run(self) -> None:
        delay = self._rmin
        while not self._stop.is_set():
            self._set_state(STATE_CONNECTING)
            synced_before = False
            try:
                self._session()
                synced_before = self.counters["snapshots"] > 0
            except (OSError, http.client.HTTPException, ValueError) as exc:
                self.counters["connection_errors"] += 1
                self.last_error_code = type(exc).__name__[:40]
            if self._stop.is_set():
                break
            # Verbindung beendet/abgebrochen: Events fuer laufende Turns sind
            # nicht mehr gesichert -> fail-closed abbrechen, Zustand unzuverlaessig.
            was_synced = self.is_reliable()
            self._set_state(STATE_DISCONNECTED)
            if was_synced or synced_before:
                self._loss("connection_lost")
            self.counters["reconnects"] += 1
            if was_synced:
                delay = self._rmin  # laufende Verbindung war gesund: schnell neu verbinden
            if self._stop.wait(delay):
                break
            delay = min(self._rmax, delay * 2)
        self._set_state(STATE_STOPPED)

    # ------------------------------------------------------------- lifecycle
    def start(self) -> None:
        with self._lock:
            if self._thread is not None and self._thread.is_alive():
                return
            self._stop.clear()
            self._state = STATE_DISCONNECTED
            self._thread = threading.Thread(target=self._run, name="vortek-voice-sse", daemon=True)
            self._thread.start()

    def stop(self, timeout_s: float = 3.0) -> None:
        self._stop.set()
        with self._lock:
            conn = self._conn
            thread = self._thread
        sock = getattr(self, "_sock", None)
        if sock is not None:
            # shutdown() beendet auch blockierende Reads, wenn Response-Dateiobjekte den FD noch halten.
            try:
                sock.shutdown(socket.SHUT_RDWR)
            except OSError:
                pass
            try:
                sock.close()
            except OSError:
                pass
        if conn is not None:
            try:
                if conn.sock is not None:
                    conn.sock.close()
            except Exception:
                pass
        if thread is not None:
            thread.join(timeout_s)
        with self._lock:
            self._state = STATE_STOPPED
