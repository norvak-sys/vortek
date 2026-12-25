"""Hardened Loopback Platform Foundation Server (HTTP + SSE, evolution.platform.v1).

Stellt den zentralen Plattform-Endpunkt für:
- Unified Runtime & Component Management (/v1/platform/status, /diagnostics, /conflicts)
- Resource Coordinator Stufe 1 (/v1/platform/resources, /leases/*, /models/*)
- Orthogonaler OperatingState & SharedUIState (/v1/platform/state, /operating-state, /events)
- Multi-Device-Registrierung & Kompaktprojektion (/v1/platform/devices*)
- Gateway/E05-JARVIS-Brücke mit TraceContext (/v1/platform/ask)
- Isolierter Multi-Device-/Smartphone-/Nexus-Client (/client/)

Sicherheits-Invariante (R08/R10):
- Strikte Loopback-Bindung (127.0.0.1)
- Host- und Origin-Prüfung gegen DNS-Rebinding & Cross-Origin-Zugriffe
- /client/session-config.js prüft Host, Origin und Sec-Fetch-Site (Cache-Control: no-store)
- Bearer-Token-Pflicht auf allen /v1/platform/*-Routen
"""

from __future__ import annotations

import collections
import http.client
import json
import mimetypes
import os
import queue
import secrets
import select
import socket
import threading
import time
import urllib.error
import urllib.parse
import urllib.request
from http import HTTPStatus
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from typing import Any

from . import PLATFORM_PROTO, PLATFORM_VERSION, SHARED_UI_SCHEMA
from .contracts import (
    capability_matrix,
    compact_nexus_projection,
    derive_event_trust,
    load_brand_config,
    load_technical_identity,
    new_id,
    project_presence,
    utc_now_iso,
    validate_device_profile,
    validate_event_envelope,
    validate_operating_state,
    validate_shared_ui_state,
)
from .resource_coordinator import ResourceCoordinator, query_gpu_telemetry, sample_host_memory
from .runtime_manager import UnifiedRuntimeManager
from .vortek.activity import ActivitySink
from .vortek.audit import AuditLog, JsonlAuditBackend, MemoryAuditBackend
from .vortek.brain_provider import DEFAULT_LOCAL_BRAIN_MODEL, OllamaLocalBrain
from .vortek.cognitive import ConversationController, DeterministicGermanBrain
from .vortek.desktop import make_desktop_bridge_from_env
from .vortek.semantic_actions import make_semantic_interpreter_from_env
from .vortek.presence import PresenceRuntime
from .vortek import gateway_strict
from .vortek.lifecycle import OPERATOR_ROLE, LifecycleController, LifecycleError
from .vortek.integrity import unsigned_development, validate_protected_path
from .vortek.lifecycle_store import (
    LifecycleOwner,
    default_state_dir,
    journal_present,
    verify_sealed_for_legacy,
)
from .vortek.runtime import ConversationBridge, InferenceGate, LiveConversationRuntime, residency_error_code
from .vortek.voice_adapter import VoiceEventAdapter, VoiceTurnCoordinator, is_valid_turn_id
from .vortek.voice_sse import VoiceEventConsumer
from .vortek.contracts import utc_now_ms
from .vortek.awareness import Awareness, read_inventory
from .vortek.core_telemetry import core_snapshot_from_gateway_telemetry
from .vortek.engine import ActionEngine
from .vortek.inspector import ActivityInspector
from .vortek.policy import PolicyEngine
from .vortek.principals import TrustedPrincipalService
from .vortek.registry import build_default_registry

CLIENT_DIR = Path(__file__).resolve().parent / "client"


def _gateway_post_ask(
    url: str,
    payload: dict[str, Any],
    token: str | None = None,
    extra_headers: dict[str, str] | None = None,
    timeout: float = 60.0,
) -> tuple[int, dict[str, Any] | None, str | None]:
    """Sendet POST /v1/jarvis/ask und verarbeitet sowohl JSON- als auch SSE-Antworten (ferrum.integration.v1)."""
    data = json.dumps(payload, ensure_ascii=False).encode("utf-8")
    headers = {
        "Content-Type": "application/json; charset=utf-8",
        "Accept": "application/json, text/event-stream",
    }
    if token:
        headers["Authorization"] = f"Bearer {token}"
    if extra_headers:
        headers.update(extra_headers)
    req = urllib.request.Request(url, data=data, headers=headers, method="POST")
    try:
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            ctype = (resp.headers.get("Content-Type") or "").lower()
            raw = resp.read().decode("utf-8", errors="replace")
            if "text/event-stream" in ctype or raw.lstrip().startswith(("event:", "data:")):
                deltas: list[str] = []
                done_data: dict[str, Any] = {}
                err_data: dict[str, Any] | None = None
                for line in raw.splitlines():
                    if not line.startswith("data:"):
                        continue
                    chunk = line[5:].strip()
                    if not chunk or chunk == "[DONE]":
                        continue
                    try:
                        ev = json.loads(chunk)
                    except Exception:
                        continue
                    etype = ev.get("type")
                    edata = ev.get("data") or {}
                    if etype == "assistant.delta" and edata.get("delta"):
                        deltas.append(str(edata["delta"]))
                    elif etype == "assistant.done":
                        done_data = edata
                    elif etype == "assistant.error":
                        err_data = edata
                if err_data is not None:
                    return 502, {"error": err_data}, str(err_data.get("code") or "assistant_error")
                if not done_data.get("text") and deltas:
                    done_data["text"] = "".join(deltas)
                return resp.status, {"data": done_data}, None
            return resp.status, json.loads(raw) if raw.strip() else {}, None
    except urllib.error.HTTPError as exc:
        body = exc.read().decode("utf-8", errors="replace")
        try:
            parsed = json.loads(body)
        except Exception:
            parsed = {"raw_error": body[:300]}
        return exc.code, parsed, f"http_{exc.code}"
    except Exception as exc:
        return 0, None, str(exc)

# --- G-CA06-1-HF01: turn-korrelierte Backend-Cancellation ueber den Gateway ----------
# Obergrenze der WORKER-Wartezeit auf das nachweisliche Backend-Ende (Worker-Liveness). Ablauf der Frist gibt
# KEINE Inferenz frei: bei unbestaetigtem Ende bleibt das Gate in Quarantaene (siehe _quarantine_if_unconfirmed).
_CANCEL_CONFIRM_CAP_S = 30.0
_CANCEL_ATTEMPTS = 3
_CANCEL_RETRY_PAUSE_S = 0.2
# Gateway-Instanznachweis: Die vorhandene Schnittstelle kennt KEINE Instanz-ID. Einziges Merkmal ist
# `/v1/diagnostics` -> data.uptimeMs (monotone Prozess-Laufzeit des Gateways). Daraus wird nur ein
# KONTINUITAETSnachweis abgeleitet (siehe _identity_continuous), keine belastbare Identitaet.
_IDENTITY_MIN_UPTIME_MS = 5000
_IDENTITY_TOLERANCE_MS = 2000
# Ausschliesslich diese Antworten gelten als eindeutig nachgewiesene Ablehnung VOR Inferenzbeginn
# (Validierung/Auth/Modus/Besetzt, in Gateway bzw. JARVIS `handle()` vor dem Start des Workers).
# Jede andere Fehlerantwort (insbesondere pauschales 4xx/5xx, 429, 503, jarvis_error) beweist nichts.
_NOT_STARTED_HTTP_CODES = frozenset({"invalid_api_key", "invalid_request", "invalid_json", "mode_blocked", "jarvis_busy"})
_NOT_STARTED_STREAM_CODES = frozenset({"invalid_request", "mode_blocked", "jarvis_busy"})


def _pre_inference_telemetry_fault(err: Any, admitted: dict[str, Any] | None) -> bool:
    """RD03: JARVIS-seitiger, wiederholbarer Telemetrie-/Servicefehler, der vor jedem
    Modellaufruf als terminales `assistant.error` gemeldet wird (z. B. NativeHardware-Absicht
    ohne Ferrum-Core-Export). Akzeptiert nur die enge, belegte Form: Code `telemetry_unavailable`,
    `retryable=true`, `dispatched=true`, `dispatchEvidence=unknown`, nicht `uncertain`, und die
    Fehlerreferenz muss exakt die zuvor ueber den Statuskanal belegte Admission-Referenz sein.
    Zusammen mit `not started`, `kein Delta` und `keine Turn-ID` beweist das: kein Modellaufruf.
    Jeder unklare, nach Start eintreffende oder nicht zuordenbare Fehler bleibt Quarantaene."""
    return (
        isinstance(err, dict)
        and err.get("code") == "telemetry_unavailable"
        and err.get("retryable") is True
        and err.get("dispatched") is True
        and err.get("dispatchEvidence") == "unknown"
        and err.get("uncertain", False) is False
        and admitted is not None
        and gateway_strict.parse_turn_ref(err.get("turnRef")) == admitted
    )


def _valid_turn_id(value: Any) -> bool:
    return isinstance(value, int) and not isinstance(value, bool) and 0 < value <= 0xFFFFFFFF


def _gateway_json(
    base: str, method: str, path: str, token: str | None, payload: dict[str, Any] | None, timeout: float
) -> tuple[int, dict[str, Any] | None]:
    """Kleiner JSON-Aufruf (Cancel/Status). Status 0 = Transportfehler. Kein Inferenz-Retry."""
    host, _, port = base.removeprefix("http://").partition(":")
    conn = http.client.HTTPConnection(host, int(port or 80), timeout=timeout)
    try:
        headers = {"Accept": "application/json"}
        body = None
        if payload is not None:
            body = json.dumps(payload).encode("utf-8")
            headers["Content-Type"] = "application/json"
        if token:
            headers["Authorization"] = f"Bearer {token}"
        conn.request(method, path, body=body, headers=headers)
        resp = conn.getresponse()
        raw = resp.read().decode("utf-8", errors="replace")
        try:
            parsed = json.loads(raw) if raw.strip() else {}
        except ValueError:
            parsed = None
        return resp.status, parsed if isinstance(parsed, dict) else None
    except (OSError, http.client.HTTPException):
        return 0, None
    finally:
        try:
            conn.close()
        except Exception:
            pass


def _error_code_of(body: Any) -> str | None:
    data = body.get("data") if isinstance(body, dict) else None
    code = data.get("code") if isinstance(data, dict) else None
    return code if isinstance(code, str) else None


def _is_not_active(st: int, body: dict[str, Any] | None) -> bool:
    """Der Gateway bildet JARVIS `not_active` (kein aktiver Turn mit dieser ID) live auf HTTP 400
    `invalid_request` ab (gemessen in G-CA06-1-HF01). Unser Cancel-Body ist immer wohlgeformt,
    daher bedeutet diese Antwort: Ziel-Turn nicht (mehr) aktiv -> idempotent, nichts abgebrochen."""
    return st == 400 and _error_code_of(body) == "invalid_request"


def _gateway_cancel_turn(base: str, token: str | None, turn: int) -> str:
    """POST /v1/jarvis/cancel {target: turn}. Idempotent: JARVIS bricht nur den Turn mit exakt dieser ID ab,
    jeder andere/inzwischen beendete Turn liefert `not_active` und bleibt unberuehrt. Alle Versuche tragen
    ausschliesslich die urspruengliche Turn-ID. Rueckgabe: acked | not_active | failed (begrenzt, kein Inferenz-Retry)."""
    if not _valid_turn_id(turn):
        return "failed"
    for attempt in range(_CANCEL_ATTEMPTS):
        st, body = _gateway_json(base, "POST", "/v1/jarvis/cancel", token, {"target": turn}, 2.0)
        if st == 200:
            return "acked"
        if _is_not_active(st, body):
            return "not_active"
        if attempt + 1 < _CANCEL_ATTEMPTS:
            time.sleep(_CANCEL_RETRY_PAUSE_S)
    return "failed"


def _gateway_status_fields(base: str, token: str | None) -> dict[str, Any] | None:
    st, body = _gateway_json(base, "GET", "/v1/jarvis/status", token, None, 2.0)
    if st != 200 or not isinstance(body, dict):
        return None
    data = body.get("data")
    fields = data.get("fields") if isinstance(data, dict) else None
    return fields if isinstance(fields, dict) else None


def _gateway_active_turn(base: str, token: str | None) -> tuple[bool, Any]:
    """(ok, active-Turn-ID|None) laut /v1/jarvis/status; ok=False bei Transportfehler oder ungueltiger Struktur.

    Aussagekraft (aus dem E05-Quellcode, nicht staerker behauptet): `active` wird in JARVIS `finish()` geleert,
    nachdem der Worker-Thread von `stream_chat` zurueckgekehrt ist (die TCP-Verbindung zu Ollama wird dabei
    geschlossen). Es belegt den Gateway-/JARVIS-Lifecycle: Turn-Verwaltung und JARVIS-Worker sind beendet.
    Es belegt NICHT zwingend, dass Ollama/llama.cpp idle ist; das Ollama-seitige Ende folgt asynchron."""
    fields = _gateway_status_fields(base, token)
    if fields is None or "active" not in fields:
        return False, None
    active = fields["active"]
    if active is not None and not _valid_turn_id(active):
        return False, None
    return True, active


def _gateway_identity_witness(base: str, token: str | None, timeout: float = 1.0) -> dict[str, Any] | None:
    """Identitaetsnachweis (Kontinuitaet): Gateway-Prozess-Laufzeit `uptimeMs` + lokaler Zeitpunkt, oder None."""
    t0 = time.monotonic()
    st, body = _gateway_json(base, "GET", "/v1/diagnostics", token, None, timeout)
    data = body.get("data") if isinstance(body, dict) else None
    up = data.get("uptimeMs") if isinstance(data, dict) else None
    if st != 200 or isinstance(up, bool) or not isinstance(up, int) or up < 0:
        return None
    return {"uptime_ms": up, "mono": (t0 + time.monotonic()) / 2.0}


def _admission_witness(base: str, token: str | None, announced: Any) -> dict[str, Any] | None:
    """Announced request reference, confirmed by the separate status channel while it is pending."""
    ref = gateway_strict.parse_turn_ref(announced)
    if ref is None:
        return None
    st, body = _gateway_json(base, "GET", "/v1/jarvis/status?probe=1", token, None, 1.0)
    data = body.get("data") if isinstance(body, dict) else None
    if st != 200 or not isinstance(data, dict):
        return None
    asks = data.get("asksStarted")
    if (data.get("gatewayInstanceId") != ref["gw"] or data.get("jarvisInstanceId") != ref["jv"]
            or isinstance(asks, bool) or not isinstance(asks, int) or ref["ask_seq"] > asks):
        return None
    return ref


def _identity_continuous(pre: Any, now: Any) -> bool:
    """True nur, wenn `now` plausibel dieselbe Gateway-Prozessinstanz wie `pre` ist: die Laufzeit muss um die
    lokal vergangene Zeit gewachsen sein (+-Toleranz). Ein Neustart (Laufzeit klein) oder fehlende Nachweise
    ergeben False. Grenze: kein Beweis (keine Instanz-ID); Neustarts des JARVIS-Kindprozesses innerhalb
    eines weiterlaufenden Gateways sind so NICHT erkennbar (Vertragserweiterung noetig)."""
    try:
        if not isinstance(pre, dict) or not isinstance(now, dict):
            return False
        up0, up1 = int(pre["uptime_ms"]), int(now["uptime_ms"])
        m0, m1 = float(pre["mono"]), float(now["mono"])
    except (KeyError, TypeError, ValueError):
        return False
    if up0 < _IDENTITY_MIN_UPTIME_MS or up1 < up0 or m1 < m0:
        return False
    return abs((up1 - up0) - (m1 - m0) * 1000.0) <= _IDENTITY_TOLERANCE_MS


def _quarantine_if_unconfirmed(gate: Any, tele: dict[str, Any]) -> bool:
    """Fail-closed: `backend_end_confirmed is False` -> neue Inferenzen sperren (Worker darf trotzdem enden).
    `None` (ausdruecklich nachgewiesene Ablehnung vor Inferenzbeginn / nichts gesendet) und `True` sperren nicht.
    Bericht traegt Turn-ID und Identitaetsnachweis fuer die Recovery-Bindung."""
    if tele.get("backend_end_confirmed") is False:
        gate.quarantine("backend_end_unconfirmed", turn=tele.get("turn"), identity=tele.get("identity"))
        return True
    return False


def _gateway_stream_ask(
    base: str,
    payload: dict[str, Any],
    token: str | None,
    extra_headers: dict[str, str] | None,
    timeout: float,
    abort_event: threading.Event,
    telemetry: dict[str, Any],
) -> tuple[int, dict[str, Any] | None, str | None]:
    """Streaming-Variante von POST /v1/jarvis/ask mit turn-korreliertem Cancel.

    Zustandsmodell `telemetry["backend_end_confirmed"]`: ab dem Moment, in dem der Request potenziell wirksam
    gesendet wird, ist der Zustand False (unbestaetigt). Nur drei Uebergaenge sind erlaubt:
      * True  - `assistant.done` empfangen (JARVIS sendet es erst nach Finish) und regulaeres EOF beobachtet, oder Backend-Ende nach
                Abbruch/Fehler ueber `status.active` + Gateway-Kontinuitaet nachgewiesen;
      * None  - ausdruecklich nachgewiesene Ablehnung vor Inferenzbeginn (Whitelist) bzw. Verbindung vor
                dem Senden gescheitert;
      * False bleibt in allen anderen Faellen, auch bei Ausnahmen, EOF, Parserfehlern, unbekannter Turn-ID.
    Kein Inferenz-Retry, kein globaler Cancel: Cancel nur mit der in diesem Stream gelesenen Turn-ID."""
    now = time.monotonic
    telemetry.update(turn=None, cancel_result=None, identity=None, backend_state="unconfirmed", t_start=now())
    if abort_event.is_set():
        telemetry["backend_end_confirmed"] = None
        telemetry["backend_state"] = "not_sent"
        telemetry["cancelled_before_send"] = True
        return 499, None, "cancelled"
    telemetry["backend_end_confirmed"] = False   # ab hier: potenziell wirksam gesendet => unbestaetigt
    host, _, port = base.removeprefix("http://").partition(":")
    body = json.dumps({**payload, "stream": True}, ensure_ascii=False).encode("utf-8")
    headers = {
        "Content-Type": "application/json; charset=utf-8",
        "Accept": "text/event-stream",
        "Connection": "close",
        gateway_strict.ADMISSION_HEADER: "1",
    }
    if token:
        headers["Authorization"] = f"Bearer {token}"
    if extra_headers:
        headers.update(extra_headers)
    q: queue.Queue = queue.Queue()
    holder: dict[str, Any] = {}

    def reader() -> None:
        conn = http.client.HTTPConnection(host, int(port or 80), timeout=max(1.0, timeout))
        holder["conn"] = conn
        try:
            try:
                conn.connect()
            except Exception as exc:  # noqa: BLE001 - nichts gesendet
                q.put(("connect_failed", exc))
                return
            conn.request("POST", "/v1/jarvis/ask", body=body, headers=headers)
            resp = conn.getresponse()
            ctype = (resp.headers.get("Content-Type") or "").lower()
            q.put(("status", resp.status, ctype))
            if "text/event-stream" not in ctype:
                q.put(("body", resp.read(65536)))
                return
            while True:
                line = resp.readline()
                if not line:
                    q.put(("eof",))   # regular end of the stream; an exception never gets here
                    break
                q.put(("line", line))
        except Exception as exc:  # noqa: BLE001 - als Transportfehler melden
            q.put(("exc", exc))
        finally:
            q.put(("end",))

    thread = threading.Thread(target=reader, name="vortek-gw-stream", daemon=True)
    thread.start()
    deadline = now() + max(1.0, timeout)
    hard_cap = now() + 30.0 + max(1.0, timeout)
    status = 0
    turn: int | None = None
    deltas: list[str] = []
    done_data: dict[str, Any] | None = None
    err_data: dict[str, Any] | None = None
    raw_body = b""
    transport_exc: BaseException | None = None
    connect_failed = False
    ended = False
    stream_closed = False   # regular EOF observed
    cancel_requested = False
    cancel_sent = False
    admitted: dict[str, Any] | None = None
    admissions = 0
    started = False
    terminals = 0
    contradictory = False
    invalid_events = 0
    internal_error: str | None = None
    try:
        while not ended:
            if not cancel_requested and (abort_event.is_set() or now() >= deadline):
                cancel_requested = True
                telemetry["t_cancel_requested"] = now()
                telemetry["cancel_reason"] = "abort" if abort_event.is_set() else "client_deadline"
            if cancel_requested and not cancel_sent and turn is not None:
                cancel_sent = True
                telemetry["t_cancel_sent"] = now()
                telemetry["cancel_result"] = _gateway_cancel_turn(base, token, turn)
                telemetry["t_cancel_returned"] = now()
            if now() >= hard_cap:
                transport_exc = TimeoutError("stream_hard_cap")
                break
            try:
                item = q.get(timeout=0.05)
            except queue.Empty:
                continue
            kind = item[0]
            if kind == "status":
                status = item[1] if isinstance(item[1], int) else 0
            elif kind == "body":
                raw_body = item[1] if isinstance(item[1], bytes) else b""
            elif kind == "connect_failed":
                connect_failed = True
            elif kind == "exc":
                transport_exc = item[1]
            elif kind == "eof":
                stream_closed = True
            elif kind == "end":
                ended = True
            elif kind == "line":
                line = item[1]
                if not isinstance(line, bytes) or not line.startswith(b"data:"):
                    continue
                try:
                    ev = json.loads(line[5:].strip())
                except ValueError:
                    invalid_events += 1
                    continue
                if not isinstance(ev, dict) or not isinstance(ev.get("type"), str):
                    invalid_events += 1           # JSON-Array/null/String/Zahl/ohne Typ: kein Feldzugriff
                    continue
                etype = ev["type"]
                if "data" in ev and not isinstance(ev["data"], dict):
                    invalid_events += 1           # `data` muss ein Objekt sein; sonst Ereignis ungueltig
                    continue
                edata = ev.get("data") if isinstance(ev.get("data"), dict) else {}
                if terminals:                     # nach einem Terminalereignis darf nichts mehr folgen
                    contradictory = True
                if etype == "assistant.state" and "admission" in edata:
                    admissions += 1
                    if admissions == 1 and not (started or deltas or terminals):
                        admitted = _admission_witness(base, token, edata["admission"])
                    else:
                        admitted = None
                    continue
                if etype == "assistant.state":
                    started = True
                elif etype in ("assistant.done", "assistant.error"):
                    terminals += 1
                if turn is None and _valid_turn_id(edata.get("turn")):
                    turn = edata["turn"]
                    telemetry["turn"] = turn
                    telemetry["t_turn_known"] = now()
                    # Instanznachweis waehrend der Strom lebt (== Instanz, die die Anfrage angenommen hat).
                    telemetry["identity"] = _gateway_identity_witness(base, token)
                if etype == "assistant.delta":
                    piece = edata.get("text")
                    if isinstance(piece, str) and piece:
                        deltas.append(piece)
                elif etype == "assistant.done":
                    done_data = edata
                elif etype == "assistant.error":
                    err_data = edata
    except Exception as exc:  # noqa: BLE001 - Ausnahme-/Cleanup-Pfade duerfen die Quarantaene nicht umgehen
        internal_error = type(exc).__name__
        telemetry["internal_error"] = internal_error
    telemetry["t_stream_end"] = now()
    if internal_error is not None and turn is not None and not cancel_sent:
        # bestmoeglicher, idempotenter Cancel NUR des in diesem Stream gelesenen Turns
        try:
            telemetry["cancel_result"] = _gateway_cancel_turn(base, token, turn)
        except Exception:  # noqa: BLE001
            pass
    # ---- Zustand bestimmen (False bleibt, solange nichts eindeutig nachgewiesen ist)
    not_started = False
    # Eine Ablehnung heisst "kein Modellaufruf". Nach start/delta widerspricht sie sich selbst, ebenso jedes
    # behauptete `rejected_by_child`. `privacy_denied` ohne diese Behauptung darf nach start kommen (Provider).
    if err_data is not None and (started or deltas) and (
            err_data.get("code") == "jarvis_denied" or err_data.get("dispatchEvidence") == "rejected_by_child"):
        contradictory = True
    if contradictory:
        telemetry["contradictory_terminal"] = True
    elif (status == 200 and turn is None and done_data is None and internal_error is None
          and transport_exc is None and not invalid_events and not cancel_requested and not started
          and not deltas and gateway_strict.proven_refusal(err_data, admitted)):
        not_started = True
        telemetry["rejected_by_child"] = True
    elif connect_failed and turn is None:
        not_started = True
    elif turn is None and done_data is None and internal_error is None:
        if status not in (0, 200) and _error_code_of(_try_json(raw_body)) in _NOT_STARTED_HTTP_CODES:
            not_started = True
        elif (status == 200 and err_data is not None and admissions == 1
              and not started and not deltas and not invalid_events and not cancel_requested
              and transport_exc is None and _pre_inference_telemetry_fault(err_data, admitted)):
            not_started = True
            telemetry["pre_inference_telemetry_fault"] = True
        elif status == 200 and err_data is not None and err_data.get("code") in _NOT_STARTED_STREAM_CODES and transport_exc is None:
            not_started = True
    if contradictory:
        # Weder gespeichertes `done` noch `status.active` hebt den Widerspruch auf.
        telemetry["backend_end_confirmed"] = False
        telemetry["backend_state"] = "contradictory_terminal"
        telemetry["identity"] = None   # not bindable: an idle gateway must not release this
    elif not_started:
        telemetry["backend_end_confirmed"] = None
        telemetry["backend_state"] = "not_started"
    elif done_data is not None and internal_error is None:
        # As in strict: a terminal counts only if the stream was seen to end.
        telemetry["backend_end_confirmed"] = stream_closed
        telemetry["backend_state"] = "done_received" if stream_closed else "stream_end_unobserved"
        if not stream_closed:
            telemetry["identity"] = None   # not bindable: the status probe must not release this (strict never does)
    elif turn is not None and _valid_turn_id(turn):
        try:
            telemetry["backend_end_confirmed"] = _confirm_backend_end(base, token, turn, telemetry)
        except Exception as exc:  # noqa: BLE001 - Bestaetigungsphase darf die Quarantaene nicht umgehen
            telemetry["backend_end_confirmed"] = False
            telemetry["internal_error"] = telemetry.get("internal_error") or type(exc).__name__
            internal_error = internal_error or type(exc).__name__
        telemetry["backend_state"] = "confirmed_via_status" if telemetry["backend_end_confirmed"] else "unconfirmed"
        telemetry["t_backend_end_confirmed"] = now()
    else:
        telemetry["backend_end_confirmed"] = False   # unbekannte Turn-ID nach moeglicher Annahme
        telemetry["backend_state"] = "unconfirmed_turn_unknown"
    try:
        conn = holder.get("conn")
        if conn is not None:
            conn.close()
    except Exception:  # noqa: BLE001
        pass
    if internal_error is not None:
        return 502, None, "stream_internal_error"
    if contradictory:
        return 502, None, "stream_contradictory_terminal"
    if connect_failed:
        return (499, None, "cancelled") if abort_event.is_set() else (0, None, "connect_failed")
    if cancel_requested:
        return 499, None, "cancelled"
    if transport_exc is not None:
        return 0, None, str(transport_exc or "connect_failed")
    if status != 200:
        parsed = _try_json(raw_body)
        return status, parsed if parsed is not None else {"raw_error": raw_body[:300].decode("utf-8", "replace")}, f"http_{status}"
    if done_data is not None:
        text = done_data.get("text")
        if not isinstance(text, str) or not text:
            text = "".join(deltas)
        return 200, {"data": {**done_data, "text": text}}, None
    if err_data is not None:
        code = err_data.get("code")
        code = code if isinstance(code, str) and code else "assistant_error"
        return (499 if code == "cancelled" else 502), {"error": err_data}, code
    return 502, None, "stream_incomplete"


_ROUTING_FIELDS = ("providerClass", "provider", "model", "mode", "reason", "reasonText", "localContext")


def _routing_summary(data: Any) -> dict[str, Any] | None:
    """Anzeigefelder aus `gatewayRouting`; nur kurze Skalare, nie Inhalte. `None` ohne Hybrid-Routing."""
    route = data.get("gatewayRouting") if isinstance(data, dict) else None
    if not isinstance(route, dict):
        return None
    # Lokale Turns: Provider und Modell stehen im Ereignis selbst, nicht in der Gateway-Entscheidung.
    merged = {**{k: data.get(k) for k in ("provider", "model")}, **route}
    return {
        k: (v[:120] if isinstance(v, str) else v)
        for k in _ROUTING_FIELDS
        if isinstance(v := merged.get(k), (str, bool))
    }


def _routing_view(status: Any) -> dict[str, Any]:
    """Anzeigeausschnitt aus `GET /v1/status`; ohne Schluessel und Inhalte."""
    voice = status.get("voice") if isinstance(status, dict) else None
    if not isinstance(voice, dict):
        return {"ok": True, "available": False}
    limits = status.get("rate_limits") if isinstance(status.get("rate_limits"), dict) else {}
    providers = [
        {k: p.get(k) for k in ("name", "model", "provider_class", "connection", "key_required", "key_present")}
        for p in status.get("providers") or []
        if isinstance(p, dict)
    ]
    return {
        "ok": True,
        "available": True,
        "cloud_configured": voice.get("cloud_opt_in") is True,
        "mode": voice.get("mode"),
        "cloud_consent": voice.get("cloud_consent"),
        "providers": providers,
        "requests_today": limits.get("requests_today"),
        "daily_request_limit": limits.get("daily_request_limit"),
        "last_route": status.get("last_route"),
    }


def _resource_view(snapshot: dict[str, Any], selected_model: str | None) -> dict[str, Any]:
    """Anzeigevertrag `vortek.runtime-resources.v1` (nur lesend). Die Quelle ist heute
    `ResourceCoordinator.snapshot()`; eine andere Ressourcenkoordination liefert dieselben Felder."""
    gpu, ram = snapshot.get("gpu") or {}, snapshot.get("ram") or {}
    return {
        "schema": "vortek.runtime-resources.v1",
        "selected_model": selected_model,
        "gpu": {k: gpu.get(k) for k in ("vram_total_mb", "vram_used_mb", "vram_free_mb")},
        "ram_available_mb": ram.get("available_mb"),
        "loaded_models": [
            {"name": m.get("name"), "vram_mb": m.get("vram_mb")}
            for m in (snapshot.get("ollama") or {}).get("loaded_models") or []
        ],
    }


def _try_json(raw: bytes) -> dict[str, Any] | None:
    try:
        parsed = json.loads(raw.decode("utf-8", errors="replace")) if raw else None
    except ValueError:
        return None
    return parsed if isinstance(parsed, dict) else None


def _confirm_backend_end(base: str, token: str | None, turn: int, telemetry: dict[str, Any]) -> bool:
    """Backend-Ende (Gateway-/JARVIS-Lifecycle) nachweisen: `status.active` fuehrt den Turn nicht mehr UND der
    Gateway ist dieselbe Prozessinstanz wie beim Turn-Beginn (Kontinuitaet). Ohne Identitaetsnachweis oder bei
    erkanntem Neustart: nicht bestaetigt (numerische Turn-IDs koennen nach einem Neustart wiederverwendet werden)."""
    identity_pre = telemetry.get("identity")
    cap = time.monotonic() + _CANCEL_CONFIRM_CAP_S
    while time.monotonic() < cap:
        ok, active = _gateway_active_turn(base, token)
        if ok and active != turn:
            now_witness = _gateway_identity_witness(base, token)
            return _identity_continuous(identity_pre, now_witness)
        time.sleep(0.05)
    return False


def _gateway_post_json(
    url: str,
    payload: dict[str, Any],
    token: str | None = None,
    extra_headers: dict[str, str] | None = None,
    timeout: float = 35.0,
) -> tuple[int, dict[str, Any] | None, str | None]:
    data = json.dumps(payload, ensure_ascii=False).encode("utf-8")
    headers = {
        "Content-Type": "application/json; charset=utf-8",
        "Accept": "application/json",
    }
    if token:
        headers["Authorization"] = f"Bearer {token}"
    if extra_headers:
        headers.update(extra_headers)
    req = urllib.request.Request(url, data=data, headers=headers, method="POST")
    try:
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            raw = resp.read().decode("utf-8", errors="replace")
            return resp.status, json.loads(raw) if raw.strip() else {}, None
    except urllib.error.HTTPError as exc:
        body = exc.read().decode("utf-8", errors="replace")
        try:
            parsed = json.loads(body)
        except Exception:
            parsed = {"raw_error": body[:300]}
        return exc.code, parsed, f"http_{exc.code}"
    except Exception as exc:
        return 0, None, str(exc)


class PlatformStateStore:
    """Autoritativer In-Memory-Zustand für OperatingState, SharedUIState, Devices & Events."""

    def __init__(
        self,
        runtime_manager: UnifiedRuntimeManager,
        resource_coordinator: ResourceCoordinator,
        *,
        identity_mode: str = "legacy",
        lifecycle_dir: str | Path | None = None,
        lifecycle_audit_path: str | Path | None = None,
        lifecycle_options: dict[str, Any] | None = None,
    ) -> None:
        # CA07-G1-C: ausdruecklich gesetzt, nie aus Capabilities abgeleitet, kein Rueckfall.
        if identity_mode not in ("legacy", "strict"):
            raise ValueError("identity_mode_invalid")
        self.identity_mode = identity_mode
        self.lifecycle: LifecycleController | None = None
        runtime_manager.identity_strict = identity_mode == "strict"
        self._lock = threading.RLock()
        self.cancel_telemetry: collections.deque = collections.deque(maxlen=64)
        self.runtime = runtime_manager
        self.rc = resource_coordinator
        self.brand_config = load_brand_config()
        self.technical_identity = load_technical_identity()

        self.session: dict[str, Any] = {
            "session_id": new_id("sess"),
            "created_at_utc": utc_now_iso(),
            "active_device_id": "windows-master-hud",
            "channel": "hud",
            "turn_count": 0,
        }

        self.devices: dict[str, dict[str, Any]] = {
            "windows-master-hud": {
                "device_id": "windows-master-hud",
                "device_type": "windows_hud",
                "display_name": "Master Desktop HUD",
                "trust_zone": "loopback",
                "max_risk_tier": 3,
                "capabilities": ["display", "text_input", "voice_in", "voice_out", "approval_tier3"],
                "connected": True,
                "last_seen_utc": utc_now_iso(),
            }
        }

        self.operating_state: dict[str, Any] = {
            "power_profile": "active",
            "connectivity_mode": "hybrid",
            "conversation_state": "idle",
            "background_activity": {
                "active_tasks": 0,
                "active_agents": 0,
                "active_leases": 0,
                "eval_running": False,
                "vision_active": False,
                "proactivity_paused": False,
            },
            "device_state": {
                "active_device_id": "windows-master-hud",
                "connected_devices": ["windows-master-hud"],
                "host_reachable": True,
                "gaming_detected": False,
                "quiet_hours": False,
            },
            "overlays": {
                "diagnostic": False,
                "maintenance": False,
                "learning": False,
            },
        }

        self._state_version = 1
        self._state_updated_at_utc = utc_now_ms()
        self._mic_muted = False
        self._pending_approvals = 0
        self._headline = self.brand_config.get("texts", {}).get("idle_headline", "Bereit")[:48]
        self._last_answer_preview: str | None = None
        self._last_trace_id: str | None = None
        self._last_telemetry_brief: dict[str, Any] | None = None
        self._last_core_telemetry_snapshot: dict[str, Any] | None = None
        self._events: list[dict[str, Any]] = []
        self._subscribers: list[tuple[queue.Queue[dict[str, Any]], str | None]] = []

        self.capabilities: list[dict[str, Any]] = [
            {
                "capability_id": "telemetry.j04sig2.read",
                "component_id": "ferrum-core",
                "version": "1.0.0",
                "kind": "sensor",
                "risk_tier": 0,
                "offline_capable": True,
                "gaming_allowed": True,
                "privacy_scope": "local_only",
            },
            {
                "capability_id": "cognitive.ask.e05",
                "component_id": "ferrum-jarvis",
                "version": "0.5.0",
                "kind": "provider",
                "risk_tier": 0,
                "offline_capable": True,
                "gaming_allowed": False,
                "privacy_scope": "local_only",
            },
            {
                "capability_id": "resources.gpu.lifecycle",
                "component_id": "resource-coordinator",
                "version": PLATFORM_VERSION,
                "kind": "tool",
                "risk_tier": 1,
                "offline_capable": True,
                "gaming_allowed": True,
                "privacy_scope": "local_only",
            },
            {
                "capability_id": "surface.shared_ui.sync",
                "component_id": "platform-runtime",
                "version": PLATFORM_VERSION,
                "kind": "surface",
                "risk_tier": 0,
                "offline_capable": True,
                "gaming_allowed": True,
                "privacy_scope": "local_only",
            },
            {
                "capability_id": "voice.pipeline.bridge",
                "component_id": "ferrum-voice",
                "version": "v03-e05",
                "kind": "voice",
                "risk_tier": 1,
                "offline_capable": True,
                "gaming_allowed": True,
                "privacy_scope": "local_only",
            },
        ]

        # CA01: interne Manifest-/Action-Foundation. Bewusst NICHT ueber HTTP
        # erreichbar (kein Principal aus dem geteilten Bearer-Token ableitbar).
        self.action_activity = ActivitySink()
        self.presence_runtime = PresenceRuntime(on_event=self._on_presence_event)
        # CA06/R5: EINE gemeinsame Inferenz-Zulassung (bestehende Klasse) fuer alle
        # Python-seitigen lokalen Inferenzpfade: Runtime-Brain, Runtime-Chat und
        # `/v1/platform/ask`. Keine zweite Gate-Klasse.
        self.inference_gate = InferenceGate(max_workers=1)
        self._init_lifecycle(lifecycle_dir, lifecycle_audit_path, lifecycle_options or {})
        self.voice_adapter: VoiceEventAdapter | None = None
        self.voice_coordinator: VoiceTurnCoordinator | None = None
        # Letztes vom Gateway gemeldetes Chat-/Residency-Modell (Chat-Pfad).
        self._chat_residency_model: str | None = None
        # CA07-D1: Voice-Kanal (serverseitig zugeordneter Observer-Principal) und
        # Event-Consumer (Option C). Beides optional/opt-in; ohne belastbaren
        # Event-Kanal werden keine Voice-Turns angenommen.
        self.voice_event_consumer: Any = None
        self._voice_cred_lock = threading.Lock()
        self._voice_cred: tuple[str, str, float, str | None] | None = None
        self._voice_session_id = "ses_" + secrets.token_hex(8)
        self._voice_device_id = "voice-engine"
        self._voice_tokfail_until = 0.0
        self._operator_session_id = "ses_" + secrets.token_hex(8)
        self._operator_principal_id = "prn_" + secrets.token_hex(8)
        self.action_registry = None
        self.action_engine: ActionEngine | None = None
        self.cognitive_controller: ConversationController | None = None
        self.cognitive_runtime: LiveConversationRuntime | None = None
        self.conversation_bridge: ConversationBridge | None = None
        self.desktop_init_error: str | None = None
        self.semantic_init_error: str | None = None
        self.action_init_error: str | None = None
        self.action_auth = None
        self.action_audit = None
        self.action_inspector = None
        self.integrity_audit = None
        try:
            # CA02: serverseitige Principal-Auth, getrennter Auditpfad und
            # interne Inspector-Ansicht. Kein HTTP-Endpunkt.
            dev_legacy = os.environ.get("VORTEK_DEV_LEGACY_PRINCIPAL") == "1"
            self.action_auth = TrustedPrincipalService(allow_legacy_internal=dev_legacy)
            audit_path = os.environ.get("VORTEK_AUDIT_PATH")
            if audit_path:
                audit_backend = JsonlAuditBackend(Path(audit_path))
            else:
                audit_backend = MemoryAuditBackend(max_records=5000)
            self.action_audit = AuditLog(audit_backend)
            self.action_inspector = ActivityInspector(self.action_audit, self.action_activity)
            # AD04: Integritaetsentscheidungen werden ueber denselben CA03-
            # Auditlog-Typ (Hash-Kette, Redaction) in einen eigenen Sink
            # geschrieben, damit Action-Audit-Records unvermischt bleiben.
            if audit_path:
                integrity_backend = JsonlAuditBackend(Path(audit_path + ".integrity"))
            else:
                integrity_backend = MemoryAuditBackend(max_records=1000)
            self.integrity_audit = AuditLog(integrity_backend)
            # AD04: Produktionsmodus ist Default (fail-closed); Entwicklung nur
            # explizit per VORTEK_INTEGRITY_MODE=development_unsigned.
            self.action_registry = build_default_registry(
                max_snapshot_age_ms=2000, audit_log=self.integrity_audit
            )
            self.action_engine = ActionEngine(
                registry=self.action_registry,
                policy=PolicyEngine(),
                snapshot_provider=self.snapshot_operating_state,
                activity_sink=self.action_activity,
                auth_service=self.action_auth,
                audit_log=self.action_audit,
                allow_legacy_internal=dev_legacy,
            )
            # CA04: interne Brain-/Controller-Kette. Kein HTTP-/Execute-Endpunkt.
            self.cognitive_controller = ConversationController(
                engine=self.action_engine,
                registry=self.action_registry,
                brain=DeterministicGermanBrain(),
                activity_sink=self.action_activity,
            )
            # RTDI-03: optionaler Desktop-Kontext ueber den lokalen RTDI-Adapter.
            # Nur aktiv, wenn VORTEK_RTDI_ADAPTER_ADDR gesetzt ist; ungueltige
            # Konfiguration schaltet den Desktop-Pfad ab, nicht die Plattform.
            desktop_bridge = None
            try:
                desktop_bridge = make_desktop_bridge_from_env()
            except Exception as exc:  # fail-closed nur fuer den Desktop-Pfad
                self.desktop_init_error = str(exc)[:160]
            # CA05/RTDI-07: EIN lokaler Brain-Provider und EIN Ollama-Client fuer
            # Brain, Chat und den optionalen semantischen Pfad. Keine zweite
            # Modellinstanz, kein zweiter Client, kein Modellwechsel.
            local_brain_model = os.environ.get("VORTEK_LOCAL_MODEL") or DEFAULT_LOCAL_BRAIN_MODEL
            brain_provider = OllamaLocalBrain(
                model=local_brain_model, timeout_ms=6000, probe_cold_start=True
            )
            # RTDI-05/07: optionaler semantischer Interpreter. Nur aktiv, wenn
            # ausdruecklich VORTEK_RTDI_SEMANTIC_MODEL gesetzt und der
            # Desktop-Pfad verfuegbar ist; sonst bleibt RTDI-04 deterministisch.
            # Nutzt denselben Ollama-Client und dasselbe Modell wie das Brain.
            semantic_interpreter = None
            try:
                if desktop_bridge is not None:
                    semantic_interpreter = make_semantic_interpreter_from_env(
                        client=getattr(brain_provider, "_client", None),
                        expected_model=local_brain_model,
                    )
            except Exception as exc:  # fail-closed nur fuer den semantischen Pfad
                self.semantic_init_error = str(exc)[:160]
            # CA05: lokaler Brain-Provider + Fast Path + Presence. Produktive
            # Ausfuehrung bleibt ueber AD04/Principal-Policy fail-closed.
            self.cognitive_runtime = LiveConversationRuntime(
                engine=self.action_engine,
                registry=self.action_registry,
                provider=brain_provider,
                chat_handler=self._conversation_chat_handler,
                activity_sink=self.action_activity,
                presence=self.presence_runtime,
                turn_budget_ms=30000,
                brain_timeout_ms=6000,
                auth_service=self.action_auth,
                inference_gate=self.inference_gate,
                desktop_bridge=desktop_bridge,
                desktop_semantic_interpreter=semantic_interpreter,
                residency=getattr(self.rc, "residency", None),
                chat_model=self._resolve_chat_model,
            )
            # CA08: Selbstbeschreibung, Inventar und signierte Telemetrie fuer Auskunftsfragen.
            self.cognitive_runtime.attach_awareness(
                Awareness(inventory=lambda: read_inventory(query_gpu_telemetry, sample_host_memory),
                          state=self._awareness_state),
                telemetry_refresh=self._refresh_core_telemetry)
            # Kontrollierte interne Bruecke fuer den bestehenden Gespraechs-/Voice-Pfad.
            # Kein HTTP-Endpunkt; Aufrufer liefert geprueften Principal-Kontext.
            self.conversation_bridge = ConversationBridge(self.cognitive_runtime)
            # CA06: kontrollierte interne Voice-Anbindung (kein HTTP-Endpunkt).
            self.voice_adapter = VoiceEventAdapter(
                self.presence_runtime, on_cancel=self._on_voice_cancel
            )
            self.voice_coordinator = VoiceTurnCoordinator(
                self.conversation_bridge,
                self.voice_adapter,
                auth_service=self.action_auth,
                audit_log=self.action_audit,
            )
        except Exception as exc:  # fail-closed fuer Actions, Plattform laeuft weiter
            self.action_init_error = str(exc)[:160]

    def _on_voice_cancel(self, reason: str) -> None:
        """RTDI-04: Barge-in/Abbruch invalidiert offene Aktionsfreigaben."""
        try:
            runtime = getattr(self, "cognitive_runtime", None)
            if runtime is not None:
                runtime.cancel_pending_desktop_actions(str(reason or "user_cancel"))
        except Exception:
            pass

    # ------------------------------------------------ CA07-G1-C: Lifecycle
    def _init_lifecycle(
        self, lifecycle_dir: str | Path | None, audit_path: str | Path | None, options: dict[str, Any]
    ) -> None:
        state_dir = Path(lifecycle_dir) if lifecycle_dir else default_state_dir()
        if audit_path is None:
            configured = os.environ.get("VORTEK_AUDIT_PATH")
            audit_path = configured + ".lifecycle" if configured else None
        if self.identity_mode == "legacy":
            # T2-Recovery wie bisher; aber ein nicht versiegeltes Strict-Journal sperrt.
            self.inference_gate.set_recovery_probe(self._backend_recovery_probe)
            if state_dir is not None:
                self._hold_legacy_ownership(state_dir, Path(audit_path) if audit_path else None)
            return
        try:   # absolut, ausserhalb des Repos, kein Symlink/Reparse
            if state_dir is None:
                raise ValueError("lifecycle_state_dir_missing")
            validate_protected_path(state_dir, code="lifecycle_state_dir_invalid", label="lifecycle")
        except Exception:  # noqa: BLE001 - jede Ablehnung sperrt
            self.inference_gate.hard_block("lifecycle_state_dir_invalid")
            return
        self.lifecycle = LifecycleController(
            self.inference_gate,
            state_dir=state_dir,
            audit_path=Path(audit_path) if audit_path else None,
            probe=lambda: gateway_strict.probe_witness(
                f"http://127.0.0.1:{self.runtime.gateway_port}", self.runtime.gateway_token
            ),
            platform_version=PLATFORM_VERSION,
            **options,
        )

    def _hold_legacy_ownership(self, state_dir: Path, audit_path: Path | None) -> None:
        """Dieselbe OS-Sperre wie Strict, ERST erwerben, dann entscheiden, und bis zum
        Ende der zulassungsfaehigen Lebensdauer halten."""
        owner = LifecycleOwner(state_dir)
        if not owner.acquire():
            self.inference_gate.hard_block("lifecycle_owned_by_other")
            return
        admissible = False
        try:
            admissible = not journal_present(state_dir) or not verify_sealed_for_legacy(state_dir, audit_path)
        finally:
            if admissible:
                self.inference_gate.hold_owner(owner)
            else:   # auch bei einer Ausnahme: nichts zulassen, Sperre zurueckgeben
                self.inference_gate.hard_block("lifecycle_downgrade_requires_seal")
                owner.release()

    def close_lifecycle(self) -> None:
        if self.lifecycle is not None:
            self.lifecycle.close()
        else:
            self.inference_gate.retire()

    def lifecycle_operator_action(self, action: str, body: dict[str, Any]) -> dict[str, Any]:
        """Nur nach Pruefung des dedizierten Operator-Tokens aufrufen."""
        controller, auth = self.lifecycle, self.action_auth
        if controller is None or auth is None:
            raise LifecycleError("lifecycle_unavailable")
        if action == "status":
            return controller.status()
        _secret, principal = auth.issue_credential(
            actor="lifecycle-operator",
            role=OPERATOR_ROLE,
            session_id=self._operator_session_id,
            device_id="operator-console",
            component="platform-runtime",
            ttl_seconds=60,
            principal_id=self._operator_principal_id,
        )
        try:
            principal = auth.validate_context(principal)
            if action == "challenge":
                return controller.challenge(principal, body.get("purpose", "release"))
            if action == "release":
                return controller.release(
                    principal, body.get("challengeId"), body.get("epoch"), body.get("digest")
                )
            if action == "seal":
                return controller.seal(principal, body.get("challengeId"), body.get("targetVersion"))
            if action == "seal-abort":
                controller.seal_abort(principal)
                return {"sealed": False}
            raise LifecycleError("unknown_action")
        finally:
            auth.revoke_credential(principal.credential_id, reason="single_use")

    def _ask_strict(
        self,
        base: str,
        payload: dict[str, Any],
        headers: dict[str, str],
        timeout: float,
        abort_event: threading.Event,
        telemetry: dict[str, Any],
        dispatch: Any,
    ) -> tuple[int, dict[str, Any] | None, str | None]:
        """Strict-Ask unter der Autorisierung der Admission dieses Aufrufers. Ohne
        Markierung bleibt ein gesendeter Ask unbestaetigt."""
        controller = self.lifecycle
        if controller is None or not controller.owns(dispatch):
            return 503, None, "inference_blocked"   # fremde Admission bleibt unberuehrt
        if not controller.dispatchable(dispatch):
            controller.refuse(dispatch)
            return 503, None, "inference_blocked"
        if abort_event.is_set():
            controller.refuse(dispatch)
            return 499, None, "cancelled"
        if not controller.precheck() or not controller.dispatchable(dispatch):
            controller.refuse(dispatch)
            return 503, None, "identity_precheck_failed"
        result = gateway_strict.stream_ask(
            base,
            payload,
            self.runtime.gateway_token,
            headers,
            timeout,
            abort_event,
            telemetry,
            gateway_instance_id=controller.witness["gw"],
            on_turn=controller.accept,
            on_cancelling=controller.cancelling,
            authorize=dispatch.consume,
        )
        if controller.refuse(dispatch):   # nie verbraucht: nachweislich nicht gesendet
            telemetry["outcome"] = gateway_strict.OUTCOME_NOT_SENT
        if telemetry.get("consumed_seq_possible"):
            controller.account_consumed_seq()
        controller.mark_ticket(dispatch, telemetry["outcome"])
        return result

    def _bump_state_version_locked(self) -> None:
        self._state_version += 1
        self._state_updated_at_utc = utc_now_ms()

    def _awareness_state(self) -> dict[str, Any]:
        """Laufzeit- und Providerzustand je Frage; Unbekanntes bleibt `None`."""
        status, view = self.cloud_routing()
        return {
            "local_model": os.environ.get("VORTEK_LOCAL_MODEL") or None,
            "voice_profile": os.environ.get("VORTEK_VOICE_PROFILE") or None,
            "routing": view if status == 200 and view.get("available") else None,
        }

    def _refresh_core_telemetry(self) -> None:
        """Holt den signierten Core-Snapshot ueber das Gateway, bevor er gelesen wird. Scheitert das,
        bleibt kein Snapshot stehen (fail-closed)."""
        if self.runtime.gateway_port < 1024:
            return
        token = self.runtime.gateway_token
        request = urllib.request.Request(
            f"http://127.0.0.1:{self.runtime.gateway_port}/v1/jarvis/telemetry",
            headers={"Authorization": f"Bearer {token}"} if token else {})
        data = None
        try:
            with urllib.request.urlopen(request, timeout=1.5) as response:
                body = json.loads(response.read(262_144))
            data = body.get("data") if isinstance(body, dict) else None
        except (OSError, ValueError):
            pass
        self.refresh_telemetry_brief(data if isinstance(data, dict) else None)

    def snapshot_operating_state(self) -> dict[str, Any]:
        """Kurzer, reiner Lock-Snapshot der allowlist-basierten Betriebszustandsfelder.

        Keine Telemetrie-Refreshes, keine Prozess-/Port-/GPU-Probes, keine freien Texte.
        """
        captured = utc_now_ms()
        with self._lock:
            state = self.operating_state
            try:
                device_state = state["device_state"]
                overlays = state["overlays"]
                allowlisted = {
                    "power_profile": state["power_profile"],
                    "connectivity_mode": state["connectivity_mode"],
                    "conversation_state": state["conversation_state"],
                    "device_state": {"gaming_detected": device_state["gaming_detected"]},
                    "overlays": {
                        "diagnostic": overlays["diagnostic"],
                        "maintenance": overlays["maintenance"],
                        "learning": overlays["learning"],
                    },
                }
            except (KeyError, TypeError):
                return {"present": False, "captured_at_utc": captured}
            version = self._state_version
            source_updated = self._state_updated_at_utc
            core_telemetry = self._last_core_telemetry_snapshot
        snap = {
            "present": True,
            "captured_at_utc": captured,
            "source_updated_at_utc": source_updated,
            "state_version": version,
            "operating_state": allowlisted,
        }
        if core_telemetry is not None:
            snap["core_telemetry"] = core_telemetry
        return snap

    def set_gateway_mode(self, mode: str) -> str | None:
        """Synchronisiert den Betriebsmodus mit dem isolierten E05-Gateway (best-effort)."""
        if self.runtime.gateway_port < 1024:
            return None
        base = f"http://127.0.0.1:{self.runtime.gateway_port}"
        st, body, _ = _gateway_post_json(
            f"{base}/v1/jarvis/mode",
            {"mode": mode},
            token=self.runtime.gateway_token,
            timeout=1.5,
        )
        if st == 200 and isinstance(body, dict):
            return str(body.get("data", {}).get("previousMode") or "")
        return None

    def _build_shared_ui_state_locked(self) -> dict[str, Any]:
        leases = self.rc.active_leases()
        self.operating_state["background_activity"]["active_leases"] = len(leases)
        self.operating_state["device_state"]["connected_devices"] = [
            did for did, dev in self.devices.items() if dev.get("connected")
        ]
        attention = self._pending_approvals > 0
        presence = project_presence(self.operating_state, attention_required=attention)
        state = {
            "schema": SHARED_UI_SCHEMA,
            "state_version": self._state_version,
            "updated_at_utc": utc_now_iso(),
            "presence": presence,
            "operating_state": json.loads(json.dumps(self.operating_state)),
            "active_device_id": self.operating_state["device_state"]["active_device_id"],
            "headline": self._headline[:48],
            "telemetry_brief": self._last_telemetry_brief,
            "active_tasks_count": int(self.operating_state["background_activity"]["active_tasks"]),
            "pending_approvals_count": self._pending_approvals,
            "mic_muted": self._mic_muted,
            "host_reachable": bool(self.operating_state["device_state"]["host_reachable"]),
            "last_answer_preview": self._last_answer_preview,
            "last_trace_id": self._last_trace_id,
        }
        return state

    def refresh_telemetry_brief(self, gw_telemetry: dict[str, Any] | None = None) -> dict[str, Any] | None:
        """Aktualisiert telemetry_brief streng nur aus realen Quellen (kein Demo-Fake)."""
        gpu = self.rc._gpu_probe()
        mem = self.rc._mem_probe()
        j04_live = bool((gw_telemetry or {}).get("live"))
        vals = (gw_telemetry or {}).get("values") or {}
        ram_pct = vals.get("ramLoadPct")
        if ram_pct is None and vals.get("ramUsedGb") is not None and vals.get("ramTotalGb"):
            ram_pct = round((float(vals["ramUsedGb"]) / float(vals["ramTotalGb"])) * 100.0, 1)
        vram_used = (
            int(round(float(vals["vramUsedGb"]) * 1024))
            if (j04_live and vals.get("vramUsedGb") is not None)
            else gpu.get("vram_used_mb")
        )
        vram_total = (
            int(round(float(vals["vramTotalGb"]) * 1024))
            if (j04_live and vals.get("vramTotalGb") is not None)
            else gpu.get("vram_total_mb")
        )
        brief: dict[str, Any] = {
            "cpu_pct": vals.get("cpuLoadPct") if (j04_live and vals.get("cpuLoadPct") is not None) else self.rc._cpu_probe(),
            "gpu_temp_c": vals.get("gpuTempC") if (j04_live and vals.get("gpuTempC") is not None) else gpu.get("temp_c"),
            "ram_pct": ram_pct if (j04_live and ram_pct is not None) else mem.get("load_pct"),
            "vram_used_mb": vram_used,
            "vram_total_mb": vram_total,
            "source": "j04sig2-signed" if j04_live else ("win32-nvidia-smi" if gpu.get("available") else "offline"),
            "live": j04_live or bool(gpu.get("available")),
        }
        core_snapshot = None
        if j04_live:
            from datetime import datetime, timezone

            core_snapshot = core_snapshot_from_gateway_telemetry(
                gw_telemetry, now=datetime.now(timezone.utc)
            )
        with self._lock:
            self._last_telemetry_brief = brief
            self._last_core_telemetry_snapshot = core_snapshot
        return brief

    def get_shared_ui_state(self, refresh_telemetry: bool = False) -> dict[str, Any]:
        if refresh_telemetry:
            self.refresh_telemetry_brief()
        with self._lock:
            return self._build_shared_ui_state_locked()

    def _on_presence_event(self, event: dict[str, Any]) -> None:
        try:
            self.emit_event("platform-runtime", "presence.state", event, priority="low")
        except Exception:
            pass

    def _backend_recovery_probe(self, info: dict[str, Any]) -> bool:
        """Wiederfreigabe nur bei eindeutiger Bindung (alle Bedingungen, sonst fail-closed):
        * jeder Quarantaene-Bericht traegt eine gueltige Turn-ID UND einen Gateway-Identitaetsnachweis,
        * der Gateway ist dieselbe Prozessinstanz (Laufzeit-Kontinuitaet; Neustart => nicht frei),
        * Status erreichbar, JARVIS verbunden, Zustand `ready`, `active` ist None.
        Zeit allein hebt nie auf. Ollama-seitige Leerlaufigkeit ist nicht beobachtbar."""
        if info.get("overflow"):
            return False
        reports = info.get("reports")
        if not isinstance(reports, list) or not reports:
            return False
        for rep in reports:
            if not isinstance(rep, dict) or not _valid_turn_id(rep.get("turn")) or not isinstance(rep.get("identity"), dict):
                return False
        base = f"http://127.0.0.1:{self.runtime.gateway_port}"
        token = self.runtime.gateway_token
        fields = _gateway_status_fields(base, token)
        if not (
            fields is not None
            and "active" in fields
            and fields["active"] is None
            and fields.get("connected") is not False
            and fields.get("state") in (None, "ready")
        ):
            return False
        witness = _gateway_identity_witness(base, token)
        return all(_identity_continuous(rep["identity"], witness) for rep in reports)

    def _local_chat_model_or_none(self, candidate: Any) -> str | None:
        """Only local catalog models or explicit 'cpu' may be used for residency."""
        if not isinstance(candidate, str):
            return None
        model = candidate.strip()
        if not model:
            return None
        if model.lower() == "cpu":
            return "cpu"
        # Provider-prefixed/cloud model names (e.g. nvidia_nim/... or org/model)
        # are never local Ollama residency models.
        if "/" in model or "\\" in model:
            return None
        policy = getattr(getattr(self.rc, "residency", None), "policy", None)
        catalog = getattr(policy, "model_vram_mb", None)
        if not isinstance(catalog, dict) or model not in catalog:
            return None
        if model == getattr(policy, "tts_model", None) or model == getattr(policy, "stt_model", None):
            return None
        return model

    def _refresh_chat_model_from_gateway(self) -> str | None:
        """Read current gateway model (updated immediately after /v1/jarvis/model)."""
        port = getattr(self.runtime, "gateway_port", 0)
        if not isinstance(port, int) or isinstance(port, bool) or port < 1024:
            return None
        try:
            base = f"http://127.0.0.1:{port}"
            fields = _gateway_status_fields(base, self.runtime.gateway_token)
        except Exception:
            return None
        if not isinstance(fields, dict):
            return None
        for key in ("model", "gpuModel", "gpu_model"):
            local_model = self._local_chat_model_or_none(fields.get(key))
            if local_model:
                self._chat_residency_model = local_model
                return local_model
        return None

    def _resolve_chat_model(self) -> str:
        """Gateway chat model for residency: current gateway status, local cache, ENV, rc default."""
        refreshed = self._refresh_chat_model_from_gateway()
        if refreshed:
            return refreshed
        cached = self._local_chat_model_or_none(self._chat_residency_model)
        if cached:
            self._chat_residency_model = cached
            return cached
        for env_name in ("FERRUM_GPU_MODEL", "VORTEK_GATEWAY_MODEL"):
            local_env = self._local_chat_model_or_none(os.environ.get(env_name))
            if local_env:
                return local_env
        return str(getattr(self.rc, "default_gpu_model", "qwen3:8b"))

    def gpu_status_line(self) -> dict:
        residency = getattr(getattr(self, "rc", None), "residency", None)
        if residency is None:
            return {}
        try:
            return {"gpu": _gpu_line(residency.snapshot())[:200]}
        except Exception:
            return {}   # diagnostics only; never fail a finished turn

    def _conversation_chat_handler(
        self,
        utterance: str,
        context: dict[str, Any],
        cancel_event: threading.Event | None = None,
        dispatch: Any = None,
    ) -> Any:
        # Bestehender Gespraechspfad (Gateway/JARVIS), kein Aktionshandler.
        out = self.ask_jarvis(
            prompt=utterance, device_id=None, timeout_s=25.0, cancel_event=cancel_event,
            dispatch=dispatch,
        )
        try:
            st, body = out
            if st == 200 and isinstance(body, dict):
                local_model = self._local_chat_model_or_none(body.get("model"))
                if local_model:
                    self._chat_residency_model = local_model
        except Exception:
            pass
        return out

    def get_presence_state(self) -> dict[str, Any]:
        # CA06: ausbleibende Audio-Events werden hier ereignisgetrieben ausgewertet
        # (kein Timer-Thread); der Snapshot selbst erzeugt keine Ereignisse.
        self.presence_runtime.expire_stalled()
        with self._lock:
            op = json.loads(json.dumps(self.operating_state))
            muted = bool(self._mic_muted)
        return self.presence_runtime.snapshot(op, mic_muted=muted)

    def handle_desktop_action(
        self,
        principal: Any,
        action_request: Any,
        *,
        approved: bool = False,
        cancel_event: Any = None,
    ) -> dict[str, Any]:
        """RTDI-03: interner Pfad fuer strukturierte, explizit freizugebende Aktionen."""
        if self.cognitive_runtime is None:
            return {
                "schema": "vortek.cognitive-response.v1",
                "status": "rejected",
                "text": "Die Aktionsschicht ist nicht verfuegbar.",
                "grounded": True,
                "executed": False,
                "error_code": "capability_not_available",
                "activity_events": [],
            }
        return self.cognitive_runtime.run_desktop_action(
            principal,
            action_request,
            approved=approved,
            cancel_event=cancel_event,
        )

    def handle_cognitive_turn(
        self,
        principal: Any,
        utterance: str,
        *,
        cancel_event: Any = None,
        voice_output: bool = False,
        await_audio: bool = False,
    ) -> dict[str, Any]:
        """CA04/CA05: interner Brain-/Action-/Conversation-Pfad. Nicht ueber HTTP exponiert."""
        if self.cognitive_runtime is not None:
            return self.cognitive_runtime.run_turn(
                principal,
                utterance,
                cancel_event=cancel_event,
                voice_output=voice_output,
                await_audio=await_audio,
            )
        if self.cognitive_controller is None:
            return {
                "schema": "vortek.cognitive-response.v1",
                "status": "rejected",
                "text": "Die Aktionsschicht ist nicht verfuegbar.",
                "grounded": True,
                "executed": False,
                "error_code": "capability_not_available",
                "activity_events": [],
            }
        return self.cognitive_controller.run_turn(principal, utterance, cancel_event=cancel_event)

    def make_trace(self, device_id: str | None = None, trace_id: str | None = None) -> dict[str, Any]:
        with self._lock:
            dev_id = device_id or self.session["active_device_id"]
            sess_id = self.session["session_id"]
        tid = trace_id or new_id("trc")
        return {
            "trace_id": tid,
            "span_id": new_id("spn"),
            "correlation_id": tid,
            "session_id": sess_id,
            "device_id": dev_id,
            "cascade_depth": 0,
        }

    def emit_event(
        self,
        source_component: str,
        event_type: str,
        payload: dict[str, Any],
        priority: str = "normal",
        persist: bool = False,
        trace: dict[str, Any] | None = None,
    ) -> dict[str, Any]:
        """Erzeugt ein validiertes EventEnvelope mit abgeleitetem trust_level und sendet es via SSE."""
        tr = trace or self.make_trace()
        env = {
            "schema": PLATFORM_PROTO,
            "schema_version": 1,
            "event_id": new_id("evt"),
            "event_type": event_type,
            "occurred_at_utc": utc_now_iso(),
            "source_component": source_component,
            "trust_level": derive_event_trust(source_component),
            "priority": priority,
            "persist": persist,
            "trace": tr,
            "payload": payload,
        }
        errs = validate_event_envelope(env)
        if errs:
            raise ValueError(f"invalid_event_envelope:{','.join(errs)}")
        with self._lock:
            self._events.append(env)
            if len(self._events) > 100:
                self._events = self._events[-100:]
            subs = list(self._subscribers)
        for q, _ in subs:
            try:
                q.put_nowait(env)
            except queue.Full:
                pass
        return env

    def subscribe(self, device_id: str | None = None) -> queue.Queue[dict[str, Any]]:
        q: queue.Queue[dict[str, Any]] = queue.Queue(maxsize=64)
        with self._lock:
            self._subscribers.append((q, device_id))
        return q

    def unsubscribe(self, q: queue.Queue[dict[str, Any]]) -> None:
        with self._lock:
            self._subscribers = [pair for pair in self._subscribers if pair[0] is not q]

    def register_device(self, profile: dict[str, Any]) -> tuple[bool, dict[str, Any], list[str]]:
        cand = dict(profile)
        cand.setdefault("connected", True)
        cand["last_seen_utc"] = utc_now_iso()
        errs = validate_device_profile(cand)
        if errs:
            return False, {}, errs
        with self._lock:
            self.devices[cand["device_id"]] = cand
            self._bump_state_version_locked()
            state = self._build_shared_ui_state_locked()
        self.emit_event(
            "platform-runtime",
            "device.registered",
            {"device": cand, "state_version": state["state_version"]},
            priority="normal",
        )
        return True, cand, []

    def update_operating_state(self, patch: dict[str, Any]) -> tuple[bool, dict[str, Any], list[str]]:
        """Aktualisiert orthogonale Achsen des OperatingState inkl. Gaming-Vorrang & Invariantenprüfung."""
        with self._lock:
            candidate = json.loads(json.dumps(self.operating_state))
            prev_power = candidate["power_profile"]

            if "power_profile" in patch:
                candidate["power_profile"] = patch["power_profile"]
                candidate["device_state"]["gaming_detected"] = patch["power_profile"] == "gaming"
            if "connectivity_mode" in patch:
                candidate["connectivity_mode"] = patch["connectivity_mode"]
            if "conversation_state" in patch:
                candidate["conversation_state"] = patch["conversation_state"]
            if "overlays" in patch and isinstance(patch["overlays"], dict):
                for k in ("diagnostic", "maintenance", "learning"):
                    if k in patch["overlays"]:
                        candidate["overlays"][k] = bool(patch["overlays"][k])
            if "background_activity" in patch and isinstance(patch["background_activity"], dict):
                for k, v in patch["background_activity"].items():
                    if k in candidate["background_activity"]:
                        candidate["background_activity"][k] = v
            if "active_device_id" in patch and isinstance(patch["active_device_id"], str):
                candidate["device_state"]["active_device_id"] = patch["active_device_id"]
                self.session["active_device_id"] = patch["active_device_id"]
            if "quiet_hours" in patch:
                candidate["device_state"]["quiet_hours"] = bool(patch["quiet_hours"])

            errs = validate_operating_state(candidate)
            if errs:
                return False, {}, errs

            self.operating_state = candidate
            if "mic_muted" in patch:
                self._mic_muted = bool(patch["mic_muted"])
            if "headline" in patch and isinstance(patch["headline"], str) and patch["headline"].strip():
                self._headline = patch["headline"].strip()[:48]
            else:
                texts = self.brand_config.get("texts", {})
                if candidate["power_profile"] == "gaming":
                    self._headline = texts.get("gaming_headline", "Gaming-Modus aktiv · KI-VRAM frei")[:48]
                elif candidate["connectivity_mode"] == "offline":
                    self._headline = texts.get("offline_headline", "Offline · Lokal & deterministisch")[:48]
                else:
                    self._headline = texts.get("idle_headline", "Bereit")[:48]

            self._bump_state_version_locked()
            new_power = candidate["power_profile"]

        gaming_action: dict[str, Any] | None = None
        if new_power == "gaming" and prev_power != "gaming":
            gaming_action = self.rc.enter_gaming(reason="operating_state_transition")
        elif prev_power == "gaming" and new_power != "gaming":
            restore = bool(patch.get("restore_model", False))
            gaming_action = self.rc.exit_gaming(restore_model=restore)

        with self._lock:
            state = self._build_shared_ui_state_locked()

        self.emit_event(
            "platform-runtime",
            "state.updated",
            {
                "shared_ui_state": state,
                "compact": compact_nexus_projection(state),
                "capability_matrix": capability_matrix(state["operating_state"]),
                "gaming_action": gaming_action,
            },
            priority="high" if new_power == "gaming" else "normal",
        )
        return (
            True,
            {
                "shared_ui_state": state,
                "capability_matrix": capability_matrix(state["operating_state"]),
                "gaming_action": gaming_action,
            },
            [],
        )

    def cloud_routing(self, selection: dict[str, Any] | None = None) -> tuple[int, dict[str, Any]]:
        """Liest bzw. aendert Betriebsmodus und Cloud-Freigabe. Der Zustand liegt nur im Gateway."""
        base = f"http://127.0.0.1:{self.runtime.gateway_port}"
        token = self.runtime.gateway_token
        unavailable = 503, {"ok": False, "available": False, "error": "gateway_unavailable"}
        if selection is not None:
            mode, consent = selection.get("mode"), selection.get("cloud_consent")
            if (
                set(selection) - {"mode", "cloud_consent"}
                or not selection
                or (mode is not None and mode not in ("local", "hybrid", "cloud"))
                or (consent is not None and not isinstance(consent, bool))
            ):
                return 400, {"ok": False, "error": "selection_invalid"}
            # Ohne Signaturpruefung bleibt alles lokal; die Ausnahme gilt nie fuer Cloud-Wege.
            if (mode in ("hybrid", "cloud") or consent is True) and unsigned_development():
                return 403, {"ok": False, "error": "unsigned_development_local_only"}
            st, _, _ = _gateway_post_json(f"{base}/v1/voice/session", selection, token=token, timeout=5.0)
            if st != 200:
                return unavailable
        request = urllib.request.Request(
            f"{base}/v1/status", headers={"Authorization": f"Bearer {token}"} if token else {}
        )
        try:
            with urllib.request.urlopen(request, timeout=5.0) as response:
                view = _routing_view(json.loads(response.read(262_144)))
        except (OSError, ValueError):
            return unavailable
        try:
            view["resources"] = _resource_view(self.rc.snapshot(), os.environ.get("VORTEK_LOCAL_MODEL"))
        except Exception:  # noqa: BLE001 - Anzeige darf das Routing nicht blockieren
            view["resources"] = None
        return 200, view

    def ask_jarvis_gated(self, **kwargs: Any) -> tuple[int, dict[str, Any]]:
        """`ask_jarvis` hinter der gemeinsamen Inferenz-Zulassung (R5).

        Ohne freien Slot: sofort 429 `inference_busy`, keine Warteschlange, kein
        Retry. Der Slot wird erst nach dem tatsaechlichen Ende des Aufrufs frei.
        (Der Runtime-Chatpfad ruft `ask_jarvis` aus einem bereits zugelassenen
        Worker; dort darf nicht erneut zugelassen werden.)"""
        admission = self.inference_gate.try_acquire()
        if not admission:
            return 429, {"ok": False, "error": "inference_busy"}
        kwargs.pop("dispatch", None)   # Autorisierung stammt nur aus dieser Admission
        if admission is not True:
            kwargs["dispatch"] = admission
        residency = getattr(getattr(self, "rc", None), "residency", None)
        lease_turn: str | None = None
        decision: dict[str, Any] | None = None
        requested_model = kwargs.get("model")
        if not isinstance(requested_model, str) or not requested_model.strip():
            requested_model = None
        if residency is not None:
            lease_turn = new_id("ask")
            try:
                decision = residency.begin_inference(
                    lease_turn, model=requested_model, voice_output=False
                )
            except Exception as exc:  # fail closed, keine Inferenz ohne Zulassung
                decision = {"granted": False, "error": type(exc).__name__}
            if not isinstance(decision, dict) or not decision.get("granted"):
                self.inference_gate.mark_outcome("not_sent")
                self.inference_gate.release()
                err = (decision or {}).get("error") if isinstance(decision, dict) else "residency_denied"
                public_error = residency_error_code(err)
                return 503, {
                    "ok": False,
                    "error": public_error,
                    "detail": err,
                    "demo_fallback": False,
                    "residency": {
                        "granted": False,
                        "error": err,
                        "decision": (decision or {}).get("decision") if isinstance(decision, dict) else None,
                    },
                }
        try:
            return self.ask_jarvis(**kwargs)
        finally:
            if residency is not None and lease_turn is not None:
                try:
                    residency.end_inference(
                        lease_turn,
                        model=requested_model,
                        outcome="completed",
                        expect_tts=False,
                    )
                except Exception:
                    pass
            self.inference_gate.release()

    def handle_voice_turn(
        self,
        credential_secret: Any,
        session_id: Any,
        device_id: Any,
        voice_turn_id: str,
        transcript: str,
        *,
        cancel_event: Any = None,
    ) -> dict[str, Any]:
        """CA06: interne Voice-Eintrittsstelle (nicht ueber HTTP exponiert).
        Credential-Pruefung (TrustedPrincipalService), Rate-Limit, Policy/Audit der
        Runtime; ohne Coordinator fail-closed."""
        if self.voice_coordinator is None:
            return {
                "schema": "vortek.voice-turn.v1",
                "status": "rejected",
                "error_code": "capability_not_available",
                "executed": False,
            }
        return self.voice_coordinator.handle_voice_turn_with_credential(
            credential_secret, session_id, device_id, voice_turn_id, transcript, cancel_event=cancel_event
        )

    # ----------------------------------------------- CA07-D1: Voice-Kanal
    _VOICE_CRED_TTL_S = 3600
    _VOICE_CRED_RENEW_S = 120.0

    def voice_events_ready(self) -> tuple[bool, str | None]:
        """Voice-Turns nur bei belastbarer Event-Korrelation (Sequenzpruefung,
        Snapshot-Sync). Ohne Consumer oder bei Verlust: fail-closed."""
        consumer = self.voice_event_consumer
        if consumer is None:
            return False, "voice_events_unavailable"
        try:
            ok = bool(consumer.is_reliable())
        except Exception:
            ok = False
        return (True, None) if ok else (False, "voice_events_unreliable")

    def _voice_channel_credential(self) -> tuple[str, str, str] | None:
        """Serverseitig ausgestelltes Observer-Credential des Voice-Kanals
        (bestehender TrustedPrincipalService). Der Voice-Client liefert weder
        Credential noch Rolle. Ablauf -> kontrollierte Neuausstellung."""
        auth = self.action_auth
        if auth is None:
            return None
        with self._voice_cred_lock:
            now = time.monotonic()
            cur = self._voice_cred
            if cur is None or now >= cur[2] - self._VOICE_CRED_RENEW_S:
                secret, ctx = auth.issue_credential(
                    actor="voice-channel",
                    role="observer",
                    session_id=self._voice_session_id,
                    device_id=self._voice_device_id,
                    component="voice-engine",
                    trust_zone="local_process",
                    ttl_seconds=self._VOICE_CRED_TTL_S,
                )
                # Das alte Credential laeuft von selbst ab (nicht widerrufen: ein
                # gerade laufender Turn behaelt bis zu seinem Ende einen gueltigen Kontext).
                cur = (secret, self._voice_session_id, now + self._VOICE_CRED_TTL_S, ctx.credential_id)
                self._voice_cred = cur
            return cur[0], cur[1], self._voice_device_id

    def audit_voice_channel_token_failure(self, *, presented: bool) -> None:
        """Fehlgeschlagene Voice-Kanal-Authentisierung (Bearer): hoechstens ein
        Audit-Eintrag je 10 s, ohne Token/Teile davon."""
        audit = self.action_audit
        if audit is None:
            return
        with self._voice_cred_lock:
            now = time.monotonic()
            if now < self._voice_tokfail_until:
                return
            self._voice_tokfail_until = now + 10.0
        try:
            audit.write_identity_rejection(
                channel="voice",
                reason_code="identity_invalid" if presented else "identity_missing",
                credential_presented=presented,
                format_valid=False,
            )
        except Exception:
            pass

    def handle_voice_ask(
        self, voice_turn_id: str, transcript: str, *, cancel_event: Any = None
    ) -> dict[str, Any]:
        """Eintritt fuer `/v1/jarvis/ask`: Voice-Kanal-Principal serverseitig,
        Event-Korrelation Pflicht, danach der normale Coordinator-Pfad."""
        ready, reason = self.voice_events_ready()
        if not ready:
            return {
                "schema": "vortek.voice-turn.v1",
                "status": "rejected",
                "error_code": reason,
                "voice_turn_id": voice_turn_id,
                "executed": False,
            }
        cred = self._voice_channel_credential()
        if cred is None:
            return {
                "schema": "vortek.voice-turn.v1",
                "status": "rejected",
                "error_code": "capability_not_available",
                "executed": False,
            }
        secret, session_id, device_id = cred
        return self.handle_voice_turn(
            secret, session_id, device_id, voice_turn_id, transcript, cancel_event=cancel_event
        )

    def handle_voice_event(self, envelope: Any) -> dict[str, Any] | None:
        """CA06: reale `ferrum.voice.v1`-Ereignisse -> Presence/Cancel + Residency."""
        residency = getattr(self.rc, "residency", None)
        if residency is not None:
            try:
                residency.note_tts_event(envelope)
            except Exception:
                pass
        if self.voice_adapter is None:
            return None
        return self.voice_adapter.handle_event(envelope)

    def ask_jarvis(
        self,
        prompt: str,
        device_id: str | None = None,
        model: str | None = None,
        timeout_s: float = 65.0,
        cancel_event: threading.Event | None = None,
        dispatch: Any = None,
    ) -> tuple[int, dict[str, Any]]:
        """Leitet eine Anfrage mit TraceContext an das isolierte E05-Gateway weiter und synchronisiert SharedUIState."""
        clean = prompt.strip()
        if not clean:
            if dispatch is not None:
                dispatch.refuse()
            return 400, {"ok": False, "error": "empty_prompt"}
        dev_id = device_id or self.session["active_device_id"]
        trace = self.make_trace(device_id=dev_id)

        with self._lock:
            if dev_id in self.devices:
                self.devices[dev_id]["last_seen_utc"] = utc_now_iso()
                self.operating_state["device_state"]["active_device_id"] = dev_id
            self.session["turn_count"] += 1
            self.operating_state["conversation_state"] = "thinking"
            self._headline = "Denke nach…"
            self._last_trace_id = trace["trace_id"]
            self._bump_state_version_locked()
            thinking_state = self._build_shared_ui_state_locked()

        self.emit_event(
            "platform-runtime",
            "conversation.thinking",
            {"shared_ui_state": thinking_state, "compact": compact_nexus_projection(thinking_state)},
            priority="high",
            trace=trace,
        )

        t0 = time.perf_counter()
        payload: dict[str, Any] = {
            "text": clean,
            "stream": False,
            "requestId": trace["trace_id"],
        }
        if isinstance(model, str) and model.strip():
            payload["model"] = model.strip()
        base = f"http://127.0.0.1:{self.runtime.gateway_port}"
        ask_headers = {
            "X-Trace-Id": trace["trace_id"],
            "X-Session-Id": trace["session_id"],
            "X-Device-Id": dev_id,
        }
        if self.identity_mode == "strict":
            tele = {"trace_id": trace["trace_id"]}
            try:
                st, body, err = self._ask_strict(
                    base,
                    payload,
                    ask_headers,
                    max(1.0, min(65.0, float(timeout_s))),
                    cancel_event if cancel_event is not None else threading.Event(),
                    tele,
                    dispatch,
                )
            finally:
                self.cancel_telemetry.append(tele)
        else:
            # Sprache und Texteingabe: Streaming mit Ende-Nachweis und turn-korreliertem Gateway-Cancel.
            # Ohne Abbruchsignal (Texteingabe) bricht nur die Client-Frist ab.
            tele = {"trace_id": trace["trace_id"]}
            try:
                st, body, err = _gateway_stream_ask(
                    base,
                    payload,
                    self.runtime.gateway_token,
                    ask_headers,
                    max(1.0, min(65.0, float(timeout_s))),
                    cancel_event if cancel_event is not None else threading.Event(),
                    tele,
                )
            finally:
                tele["t_end"] = time.monotonic()
                # Laeuft im Worker VOR dessen Gate-Freigabe (siehe _quarantine_if_unconfirmed).
                _quarantine_if_unconfirmed(self.inference_gate, tele)
                self.cancel_telemetry.append(tele)
        elapsed_ms = round((time.perf_counter() - t0) * 1000.0, 1)

        if err == "cancelled":
            with self._lock:
                self.operating_state["conversation_state"] = "idle"
                self._headline = "Abgebrochen"
                self._bump_state_version_locked()
                cancelled_state = self._build_shared_ui_state_locked()
            return 499, {"ok": False, "error": "cancelled", "trace": trace, "shared_ui_state": cancelled_state}

        refused = _routing_summary(body.get("error")) if isinstance(body, dict) else None
        if err == "mode_blocked" and refused is not None:
            # Bewusste Ablehnung des Gateways, kein Ausfall.
            with self._lock:
                self.operating_state["conversation_state"] = "idle"
                self._headline = "Nicht freigegeben"
                self._bump_state_version_locked()
                blocked_state = self._build_shared_ui_state_locked()
            return 409, {
                "ok": False,
                "error": "mode_blocked",
                "detail": refused.get("reasonText") or "mode_blocked",
                "routing": refused,
                "trace": trace,
                "shared_ui_state": blocked_state,
            }

        refusal = next((c for c in ("jarvis_denied", "privacy_denied") if c in (err, _error_code_of(body))), None)
        if refusal:
            # Ablehnung durch JARVIS ist eine Entscheidung, kein Ausfall.
            with self._lock:
                self.operating_state["conversation_state"] = "idle"
                self._headline = "Nicht freigegeben"
                self._bump_state_version_locked()
                denied_state = self._build_shared_ui_state_locked()
            self.emit_event(
                "platform-runtime",
                "conversation.error",
                {"error": refusal, "shared_ui_state": denied_state},
                priority="high",
                trace=trace,
            )
            return 403, {
                "ok": False,
                "error": refusal,
                "detail": refusal,
                "demo_fallback": False,
                "trace": trace,
                "shared_ui_state": denied_state,
            }

        if st != 200 or not isinstance(body, dict):
            with self._lock:
                self.operating_state["conversation_state"] = "idle"
                reason = ((body or {}).get("data") or {}).get("code") if isinstance(body, dict) else None
                self._headline = "Gateway nicht erreichbar" if not st else f"Antwort abgelehnt ({reason or st})"
                self._bump_state_version_locked()
                idle_state = self._build_shared_ui_state_locked()
            self.emit_event(
                "platform-runtime",
                "conversation.error",
                {
                    "error": err or f"gateway_http_{st}",
                    "shared_ui_state": idle_state,
                },
                priority="high",
                trace=trace,
            )
            return 503, {
                "ok": False,
                "error": "gateway_unavailable",
                "detail": err or f"http_{st}",
                "demo_fallback": False,
                "trace": trace,
                "shared_ui_state": idle_state,
            }

        data = body.get("data") or {}
        reply = str(data.get("text") or data.get("reply") or "")
        spoken = str(data.get("spokenText") or data.get("spokenReply") or data.get("spoken") or reply)
        route = data.get("route") or data.get("kind") or data.get("source")
        used_model = data.get("model") or data.get("provider")
        routing = _routing_summary(data)

        # Provider-Nutzung im Resource Coordinator mitzählen
        if used_model and "nemotron" in str(used_model).lower():
            self.rc.record_provider_usage("fcc-nemotron", requests=1, tokens=max(1, len(reply) // 4))
        elif used_model and ("qwen" in str(used_model).lower() or "gemma" in str(used_model).lower()):
            self.rc.record_provider_usage("ollama-cuda", requests=1, tokens=max(1, len(reply) // 4))

        preview = spoken.replace("\n", " ").strip()[:180]
        with self._lock:
            self.operating_state["conversation_state"] = "idle"
            self._headline = f"Antwort · {route or 'e05'}"[:48]
            self._last_answer_preview = preview
            self._bump_state_version_locked()
            final_state = self._build_shared_ui_state_locked()

        self.emit_event(
            "ferrum-jarvis",
            "conversation.replied",
            {
                "route": route,
                "model": used_model,
                "routing": routing,
                "elapsed_ms": elapsed_ms,
                "preview": preview,
                "shared_ui_state": final_state,
                "compact": compact_nexus_projection(final_state),
            },
            priority="normal",
            trace=trace,
        )

        return 200, {
            "ok": True,
            "reply": reply,
            "spoken_reply": spoken,
            "route": route,
            "model": used_model,
            "routing": routing,
            "routing_reason": data.get("routingReason") or (routing or {}).get("reasonText"),
            "elapsed_ms": elapsed_ms,
            "trace": trace,
            "shared_ui_state": final_state,
        }


def _gpu_line(snapshot: dict) -> str:
    """One display line for the conversation monitor; model names and memory only."""
    llm, tts = snapshot.get("llm") or {}, snapshot.get("tts") or {}
    loaded = ", ".join(
        f"{m.get('name')} {m.get('vram_mb') or '?'} MB" for m in llm.get("loaded_ollama_models") or []
    )
    voice = "geladen" if tts.get("resident") else str(tts.get("state") or "unbekannt")
    return f"LLM {loaded or 'nicht geladen'} · TTS {voice}"


def _done_route(result: dict) -> dict:
    """Actual provider, model and routing reason of one answered turn (no content)."""
    conversation = result.get("conversation") or (result.get("response") or {}).get("conversation") or {}
    fields = {
        "provider": conversation.get("provider"),
        "model": conversation.get("model"),
        "routeReason": conversation.get("reason") or conversation.get("route") or result.get("route"),
    }
    return {key: str(value)[:160] for key, value in fields.items() if value}


class PlatformHTTPServer(ThreadingHTTPServer):
    allow_reuse_address = True
    daemon_threads = True

    def __init__(
        self,
        server_address: tuple[str, int],
        state_store: PlatformStateStore,
        auth_token: str,
        voice_channel_token: str | None = None,
        lifecycle_operator_token: str | None = None,
    ) -> None:
        self.state_store = state_store
        self.auth_token = auth_token
        # CA07-D1: dediziertes Token NUR fuer `/v1/jarvis/ask` (Voice-Kanal).
        # Es ist nie fuer andere Routen gueltig; der allgemeine Token nie fuer diese.
        if voice_channel_token is not None:
            if (
                not isinstance(voice_channel_token, str)
                or len(voice_channel_token) < 24
                or voice_channel_token == auth_token
                or any(c in voice_channel_token for c in "\r\n ")
            ):
                raise ValueError("voice_channel_token_invalid")
        self.voice_channel_token = voice_channel_token
        # CA07-G1-C: eigenes Token nur fuer /v1/lifecycle/*; das allgemeine Token (auch
        # im Browser-Client sichtbar) und der Voice-Kanal reichen dafuer nie.
        if lifecycle_operator_token is not None and (
            not isinstance(lifecycle_operator_token, str)
            or len(lifecycle_operator_token) < 24
            or lifecycle_operator_token in (auth_token, voice_channel_token)
            or any(c in lifecycle_operator_token for c in "\r\n ")
        ):
            raise ValueError("lifecycle_operator_token_invalid")
        self.lifecycle_operator_token = lifecycle_operator_token
        super().__init__(server_address, PlatformRequestHandler)

    def server_close(self) -> None:
        consumer = getattr(self.state_store, "voice_event_consumer", None)
        if consumer is not None and hasattr(consumer, "stop"):
            try:
                consumer.stop()
            except Exception:
                pass
        # CA01-Shutdown-Vertrag: interne Action Engine schliesst mit dem Server.
        engine = getattr(self.state_store, "action_engine", None)
        if engine is not None:
            engine.close()
        self.state_store.close_lifecycle()
        super().server_close()


class PlatformRequestHandler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    server: PlatformHTTPServer

    def log_message(self, format: str, *args: Any) -> None:
        # Kompaktes strukturiertes Logging ohne Secrets
        pass

    def _allowed_hosts(self) -> set[str]:
        port = self.server.server_port
        return {
            f"127.0.0.1:{port}",
            f"localhost:{port}",
            "127.0.0.1",
            "localhost",
        }

    def _allowed_origins(self) -> set[str]:
        port = self.server.server_port
        return {
            f"http://127.0.0.1:{port}",
            f"http://localhost:{port}",
        }

    def _check_loopback_security(self, strict_fetch_site: bool = False) -> tuple[bool, str | None]:
        host = (self.headers.get("Host") or "").strip().lower()
        if not host or host not in self._allowed_hosts():
            return False, "forbidden_host_header"
        origin = (self.headers.get("Origin") or "").strip().lower()
        if origin and origin not in self._allowed_origins():
            return False, "forbidden_cross_origin"
        if strict_fetch_site:
            fetch_site = (self.headers.get("Sec-Fetch-Site") or "").strip().lower()
            if fetch_site and fetch_site not in ("same-origin", "none"):
                return False, "forbidden_sec_fetch_site"
        return True, None

    def _check_bearer_auth(self) -> bool:
        auth = (self.headers.get("Authorization") or "").strip()
        if not auth.startswith("Bearer "):
            return False
        token = auth[7:].strip()
        return secrets.compare_digest(token, self.server.auth_token)

    def _send_json(self, status: int, obj: Any) -> None:
        raw = json.dumps(obj, ensure_ascii=False).encode("utf-8")
        self.send_response(status)
        self.send_header("Content-Type", "application/json; charset=utf-8")
        self.send_header("Content-Length", str(len(raw)))
        self.send_header("Cache-Control", "no-store")
        self.send_header("X-Content-Type-Options", "nosniff")
        self.end_headers()
        self.wfile.write(raw)

    def _send_bytes(
        self,
        status: int,
        data: bytes,
        content_type: str,
        no_store: bool = False,
    ) -> None:
        self.send_response(status)
        self.send_header("Content-Type", content_type)
        self.send_header("Content-Length", str(len(data)))
        if no_store:
            self.send_header("Cache-Control", "no-store, max-age=0")
        self.send_header("X-Content-Type-Options", "nosniff")
        self.end_headers()
        self.wfile.write(data)

    def _read_json_body(self) -> tuple[dict[str, Any] | None, str | None]:
        try:
            length = int(self.headers.get("Content-Length") or "0")
        except ValueError:
            return None, "invalid_content_length"
        if length > 262_144:
            return None, "payload_too_large"
        raw = self.rfile.read(length) if length > 0 else b"{}"
        try:
            parsed = json.loads(raw.decode("utf-8"))
            if not isinstance(parsed, dict):
                return None, "json_root_not_object"
            return parsed, None
        except Exception:
            return None, "invalid_json"

    def do_GET(self) -> None:
        ok, sec_err = self._check_loopback_security(strict_fetch_site=False)
        if not ok:
            self._send_json(HTTPStatus.FORBIDDEN, {"ok": False, "error": sec_err})
            return

        parsed = urllib.parse.urlsplit(self.path)
        path = parsed.path
        qs = urllib.parse.parse_qs(parsed.query)

        if path == "/health":
            self._send_json(
                HTTPStatus.OK,
                {
                    "ok": True,
                    "proto": PLATFORM_PROTO,
                    "version": PLATFORM_VERSION,
                    "timestamp_utc": utc_now_iso(),
                },
            )
            return

        if path == "/":
            self.send_response(HTTPStatus.FOUND)
            self.send_header("Location", "/client/")
            self.send_header("Content-Length", "0")
            self.end_headers()
            return

        if path == "/client/session-config.js":
            ok_strict, strict_err = self._check_loopback_security(strict_fetch_site=True)
            if not ok_strict:
                self._send_json(HTTPStatus.FORBIDDEN, {"ok": False, "error": strict_err})
                return
            cfg = {
                "baseUrl": f"http://127.0.0.1:{self.server.server_port}",
                "token": self.server.auth_token,
                "proto": PLATFORM_PROTO,
                "version": PLATFORM_VERSION,
                "brand": self.server.state_store.brand_config,
            }
            js = f"window.__EVOLUTION_PLATFORM__ = {json.dumps(cfg, ensure_ascii=False)};\n"
            self._send_bytes(
                HTTPStatus.OK,
                js.encode("utf-8"),
                "application/javascript; charset=utf-8",
                no_store=True,
            )
            return

        if path.startswith("/client/"):
            rel = path[len("/client/") :] or "index.html"
            if ".." in rel or rel.startswith("/"):
                self._send_json(HTTPStatus.FORBIDDEN, {"ok": False, "error": "invalid_path"})
                return
            target = (CLIENT_DIR / rel).resolve()
            if not str(target).startswith(str(CLIENT_DIR.resolve())) or not target.is_file():
                self._send_json(HTTPStatus.NOT_FOUND, {"ok": False, "error": "asset_not_found"})
                return
            ctype, _ = mimetypes.guess_type(str(target))
            self._send_bytes(
                HTTPStatus.OK,
                target.read_bytes(),
                f"{ctype or 'application/octet-stream'}; charset=utf-8"
                if (ctype or "").startswith(("text/", "application/javascript", "application/json"))
                else (ctype or "application/octet-stream"),
            )
            return

        if path == "/v1/lifecycle/status":
            self._handle_lifecycle("status", {})
            return

        # Alle /v1/platform/*-Routen verlangen striktes Bearer-Token
        if not self._check_bearer_auth():
            self._send_json(HTTPStatus.UNAUTHORIZED, {"ok": False, "error": "unauthorized"})
            return

        store = self.server.state_store

        if path == "/v1/platform/routing":
            self._send_json(*store.cloud_routing())
            return

        if path == "/v1/platform/contract":
            self._send_json(
                HTTPStatus.OK,
                {
                    "proto": PLATFORM_PROTO,
                    "version": PLATFORM_VERSION,
                    "brand_config": store.brand_config,
                    "technical_identity": store.technical_identity,
                    "capabilities": store.capabilities,
                },
            )
            return

        if path == "/v1/platform/status":
            sys_info = store.runtime.inspect_system()
            store.refresh_telemetry_brief(sys_info.get("gateway_probe", {}).get("telemetry"))
            shared = store.get_shared_ui_state(refresh_telemetry=False)
            integrity_info = (
                store.action_registry.summary()["integrity"]
                if store.action_registry is not None
                else {
                    "status": "unavailable",
                    "mode": None,
                    "error": store.action_init_error,
                }
            )
            self._send_json(
                HTTPStatus.OK,
                {
                    **sys_info,
                    "session": store.session,
                    "devices": list(store.devices.values()),
                    "shared_ui_state": shared,
                    "capability_matrix": capability_matrix(shared["operating_state"]),
                    "vortek_integrity": integrity_info,
                    "vortek_presence": store.get_presence_state(),
                    **({"lifecycle": store.lifecycle.status()} if store.lifecycle is not None else {}),
                },
            )
            return

        if path == "/v1/platform/diagnostics":
            sys_info = store.runtime.inspect_system()
            self._send_json(
                HTTPStatus.OK,
                {
                    **sys_info,
                    "recent_events": store._events[-20:],
                    "devices": list(store.devices.values()),
                },
            )
            return

        if path == "/v1/platform/conflicts":
            sys_info = store.runtime.inspect_system()
            self._send_json(
                HTTPStatus.OK,
                {
                    "timestamp_utc": sys_info["timestamp_utc"],
                    "conflict_count": sys_info["conflict_count"],
                    "conflicts": sys_info["conflicts"],
                },
            )
            return

        if path == "/v1/platform/resources":
            ports = store.runtime._port_probe()
            fcc_up = any(p["port"] == 8082 and p["listening"] for p in ports)
            self._send_json(HTTPStatus.OK, store.rc.snapshot(fcc_reachable=fcc_up))
            return

        if path == "/v1/platform/residency":
            # Read-only Diagnose: Budget, TTS-/LLM-Residenz, Entscheidungen,
            # HYBRID-VRAM-Kriterium. Kein Cloud-Aufruf, keine Prozesssteuerung.
            self._send_json(HTTPStatus.OK, store.rc.residency.snapshot())
            return

        if path == "/v1/platform/devices":
            self._send_json(HTTPStatus.OK, {"devices": list(store.devices.values())})
            return

        if path == "/v1/platform/state":
            shared = store.get_shared_ui_state(refresh_telemetry=True)
            compact = compact_nexus_projection(shared)
            compact_bytes = len(json.dumps(compact, ensure_ascii=False, separators=(",", ":")).encode("utf-8"))
            if qs.get("compact") == ["1"]:
                self._send_json(HTTPStatus.OK, compact)
                return
            self._send_json(
                HTTPStatus.OK,
                {
                    "shared_ui_state": shared,
                    "compact_projection": compact,
                    "compact_bytes": compact_bytes,
                    "compact_within_1024_budget": compact_bytes < 1024,
                    "capability_matrix": capability_matrix(shared["operating_state"]),
                    "devices": list(store.devices.values()),
                },
            )
            return

        if path == "/v1/platform/events":
            device_id = (qs.get("device_id") or [None])[0]
            self._handle_sse(device_id)
            return

        self._send_json(HTTPStatus.NOT_FOUND, {"ok": False, "error": "not_found"})

    def _handle_sse(self, device_id: str | None) -> None:
        store = self.server.state_store
        q = store.subscribe(device_id=device_id)
        try:
            self.send_response(HTTPStatus.OK)
            self.send_header("Content-Type", "text/event-stream; charset=utf-8")
            self.send_header("Cache-Control", "no-store")
            self.send_header("Connection", "keep-alive")
            self.end_headers()

            # Initialen Snapshot senden
            shared = store.get_shared_ui_state(refresh_telemetry=True)
            init_env = {
                "schema": PLATFORM_PROTO,
                "schema_version": 1,
                "event_id": new_id("evt"),
                "event_type": "state.snapshot",
                "occurred_at_utc": utc_now_iso(),
                "source_component": "platform-runtime",
                "trust_level": "host_verified",
                "priority": "normal",
                "persist": False,
                "trace": store.make_trace(device_id=device_id),
                "payload": {
                    "shared_ui_state": shared,
                    "compact": compact_nexus_projection(shared),
                    "capability_matrix": capability_matrix(shared["operating_state"]),
                },
            }
            chunk = f"event: state.snapshot\ndata: {json.dumps(init_env, ensure_ascii=False)}\n\n"
            self.wfile.write(chunk.encode("utf-8"))
            self.wfile.flush()

            while True:
                try:
                    ev = q.get(timeout=15.0)
                    line = f"event: {ev['event_type']}\ndata: {json.dumps(ev, ensure_ascii=False)}\n\n"
                    self.wfile.write(line.encode("utf-8"))
                    self.wfile.flush()
                except queue.Empty:
                    self.wfile.write(b": keepalive\n\n")
                    self.wfile.flush()
        except (BrokenPipeError, ConnectionResetError, ConnectionAbortedError, OSError):
            pass
        finally:
            store.unsubscribe(q)

    # ------------------------------------------- CA07-D1: /v1/jarvis/ask
    _JARVIS_REJECT_STATUS = {
        "voice_turn_invalid": 400,
        "duplicate_turn": 409,
        "voice_capacity": 429,
        "rate_limited": 429,
        "voice_events_unavailable": 503,
        "voice_events_unreliable": 503,
        "capability_not_available": 503,
        "identity_missing": 401,
        "identity_invalid": 401,
        "invalid_credential": 401,
        "credential_expired": 401,
        "credential_revoked": 401,
    }
    _JARVIS_FORBIDDEN_BODY_KEYS = (
        "credential", "role", "principal", "session_id", "sessionid", "device_id", "deviceid", "actor", "token",
    )

    def _client_gone(self) -> bool:
        """True, wenn der Client die Verbindung geschlossen hat (Barge-in/Abbruch).
        Der Request-Body ist bereits gelesen; lesbare Daten ohne Inhalt = EOF."""
        sock = self.connection
        try:
            readable, _, _ = select.select([sock], [], [], 0)
            if readable:
                return sock.recv(1, socket.MSG_PEEK) == b""
        except (OSError, ValueError):
            return True
        return False

    def _sse_begin(self) -> bool:
        try:
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream; charset=utf-8")
            self.send_header("Cache-Control", "no-store")
            self.send_header("X-Content-Type-Options", "nosniff")
            self.send_header("Connection", "close")
            self.end_headers()
            self.wfile.write(b": open\n\n")
            self.wfile.flush()
            self.close_connection = True
            return True
        except OSError:
            return False

    @staticmethod
    def _sse_frame(etype: str, data: dict[str, Any]) -> bytes:
        env = {"proto": "ferrum.integration.v1", "type": etype, "data": data}
        return f"event: {etype}\ndata: {json.dumps(env, ensure_ascii=False)}\n\n".encode("utf-8")

    def _sse_write(self, etype: str, data: dict[str, Any]) -> bool:
        return self._sse_write_frames([(etype, data)])

    def _sse_write_frames(self, frames: list[tuple[str, dict[str, Any]]]) -> bool:
        """Mehrere Frames in EINEM Schreibvorgang (CA07-D4A): `assistant.delta`
        und `assistant.done` werden nie getrennt gesendet, damit die Voice-Engine
        (`ended_without_done` => Done) keinen Strom mit Delta ohne Done sieht."""
        try:
            self.wfile.write(b"".join(self._sse_frame(t, d) for t, d in frames))
            self.wfile.flush()
            return True
        except OSError:
            return False

    def _handle_jarvis_ask(self) -> None:
        srv = self.server
        store = srv.state_store
        token = getattr(srv, "voice_channel_token", None)
        if not token:
            self._send_json(HTTPStatus.NOT_FOUND, {"ok": False, "error": "not_found"})
            return
        auth = (self.headers.get("Authorization") or "").strip()
        presented = auth.startswith("Bearer ") and bool(auth[7:].strip())
        if not presented or not secrets.compare_digest(auth[7:].strip().encode("utf-8"), token.encode("utf-8")):
            store.audit_voice_channel_token_failure(presented=presented)
            self._send_json(HTTPStatus.UNAUTHORIZED, {"ok": False, "error": "unauthorized"})
            return
        body, err = self._read_json_body()
        if err or body is None:
            self._send_json(HTTPStatus.BAD_REQUEST, {"ok": False, "error": err})
            return
        # Keine vom Voice-Client gelieferten Credentials, Rollen oder Principals.
        if any(k.lower() in self._JARVIS_FORBIDDEN_BODY_KEYS for k in body):
            self._send_json(HTTPStatus.BAD_REQUEST, {"ok": False, "error": "client_identity_not_accepted"})
            return
        text = body.get("text")
        request_id = body.get("requestId")
        if not isinstance(text, str) or not text.strip() or len(text) > 512:
            self._send_json(HTTPStatus.BAD_REQUEST, {"ok": False, "error": "text_invalid"})
            return
        if not is_valid_turn_id(request_id):
            self._send_json(HTTPStatus.BAD_REQUEST, {"ok": False, "error": "request_id_invalid"})
            return
        ready, reason = store.voice_events_ready()
        if not ready:
            self._send_json(HTTPStatus.SERVICE_UNAVAILABLE, {"ok": False, "error": reason})
            return

        cancel = threading.Event()
        done = threading.Event()
        box: dict[str, Any] = {}

        def work() -> None:
            try:
                box["result"] = store.handle_voice_ask(request_id, text, cancel_event=cancel)
            except BaseException:  # noqa: BLE001 - fail-closed, kein Detail nach aussen
                box["error"] = True
            finally:
                done.set()

        threading.Thread(target=work, name="vortek-voice-ask", daemon=True).start()
        streaming = False
        started = time.monotonic()
        last_write = started
        while not done.wait(0.1):
            if self._client_gone():
                # Verbindungsabbruch VOR Textende (z. B. Barge-in): Turn abbrechen.
                cancel.set()
                self.close_connection = True
                return
            now = time.monotonic()
            if not streaming and now - started >= 1.0:
                if not self._sse_begin():
                    cancel.set()
                    return
                streaming, last_write = True, now
            elif streaming and now - last_write >= 10.0:
                try:
                    self.wfile.write(b": keepalive\n\n")
                    self.wfile.flush()
                except OSError:
                    cancel.set()
                    return
                last_write = now

        result = box.get("result")
        if result is None:
            if streaming:
                self._sse_write("assistant.error", {"code": "internal_error", "message": "Interner Fehler.", "retryable": False})
            else:
                self._send_json(HTTPStatus.INTERNAL_SERVER_ERROR, {"ok": False, "error": "internal_error"})
            return
        status = result.get("status")
        code = result.get("error_code")
        # Eine Ablehnung durch JARVIS ist eine Antwort an den Nutzer: sie wird wie Text gesendet und gesprochen.
        denied = code in ("jarvis_denied", "privacy_denied")
        if status == "rejected" and not streaming and not denied:
            http_status = self._JARVIS_REJECT_STATUS.get(code if isinstance(code, str) else "", 403)
            self._send_json(http_status, {"ok": False, "error": code or "rejected"})
            return
        if not streaming and not self._sse_begin():
            return
        spoken = result.get("spoken_text") if isinstance(result.get("spoken_text"), str) else ""
        if (status == "completed" or (status == "rejected" and denied)) and spoken.strip():
            # Regulaeres Textende. Das beendet NICHT den Audio-Lifecycle: die
            # Zuordnung bleibt bis zu den Voice-Events (voice.playback/turn) bestehen.
            self._sse_write_frames(
                [
                    ("assistant.delta", {"text": spoken}),
                    (
                        "assistant.done",
                        {
                            "kind": "rejected" if denied else "answer",
                            "displayText": result.get("text", ""),
                            "source": "vortek-platform",
                            "mode": "cognitive_runtime",
                            "turnId": result.get("turn_id"),
                            "phase": result.get("phase"),
                            "actionStatus": result.get("action_status"),
                            **_done_route(result),
                            **self.server.state_store.gpu_status_line(),
                        },
                    ),
                ]
            )
        else:
            self._sse_write(
                "assistant.error",
                {
                    "code": code if isinstance(code, str) and code else (status or "error"),
                    "message": result.get("text") or "Die Anfrage ist fehlgeschlagen.",
                    "retryable": False,
                },
            )

    # ------------------------------------------- CA07-G1-C: Betreiberpfad
    def _handle_lifecycle(self, action: str, body: dict[str, Any]) -> None:
        token = self.server.lifecycle_operator_token
        if not token:
            self._send_json(HTTPStatus.NOT_FOUND, {"ok": False, "error": "not_found"})
            return
        auth = (self.headers.get("Authorization") or "").strip()
        if not auth.startswith("Bearer ") or not secrets.compare_digest(
            auth[7:].strip().encode("utf-8"), token.encode("utf-8")
        ):
            self._send_json(HTTPStatus.UNAUTHORIZED, {"ok": False, "error": "unauthorized"})
            return
        try:
            result = self.server.state_store.lifecycle_operator_action(action, body)
        except LifecycleError as exc:
            self._send_json(HTTPStatus.CONFLICT, {"ok": False, "error": exc.code})
            return
        self._send_json(HTTPStatus.OK, {"ok": True, **result})

    def do_POST(self) -> None:
        ok, sec_err = self._check_loopback_security(strict_fetch_site=False)
        if not ok:
            self._send_json(HTTPStatus.FORBIDDEN, {"ok": False, "error": sec_err})
            return
        if urllib.parse.urlsplit(self.path).path == "/v1/jarvis/ask":
            self._handle_jarvis_ask()
            return
        lifecycle_action = urllib.parse.urlsplit(self.path).path
        if lifecycle_action in (
            "/v1/lifecycle/challenge", "/v1/lifecycle/release",
            "/v1/lifecycle/seal", "/v1/lifecycle/seal-abort",
        ):
            body, err = self._read_json_body()
            if err or body is None:
                self._send_json(HTTPStatus.BAD_REQUEST, {"ok": False, "error": err})
                return
            self._handle_lifecycle(lifecycle_action.rsplit("/", 1)[1], body)
            return
        if not self._check_bearer_auth():
            self._send_json(HTTPStatus.UNAUTHORIZED, {"ok": False, "error": "unauthorized"})
            return

        body, err = self._read_json_body()
        if err or body is None:
            self._send_json(HTTPStatus.BAD_REQUEST, {"ok": False, "error": err})
            return

        store = self.server.state_store
        path = urllib.parse.urlsplit(self.path).path

        if path == "/v1/platform/devices/register":
            valid, dev, errs = store.register_device(body)
            if not valid:
                self._send_json(HTTPStatus.BAD_REQUEST, {"ok": False, "errors": errs})
                return
            self._send_json(HTTPStatus.OK, {"ok": True, "device": dev})
            return

        if path == "/v1/platform/operating-state":
            valid, res, errs = store.update_operating_state(body)
            if not valid:
                self._send_json(HTTPStatus.BAD_REQUEST, {"ok": False, "errors": errs})
                return
            self._send_json(HTTPStatus.OK, {"ok": True, **res})
            return

        if path == "/v1/platform/leases/request":
            res = store.rc.request_lease(
                holder_component=str(body.get("holder_component") or "unknown-client"),
                workload_kind=str(body.get("workload_kind") or "background_task"),
                priority=int(body.get("priority", 2)),
                vram_mb=int(body.get("vram_mb", 0)),
                ram_mb=int(body.get("ram_mb", 256)),
                cpu_threads=int(body.get("cpu_threads", 2)),
                network_class=str(body.get("network_class") or "local"),
                max_cost_eur=float(body.get("max_cost_eur", 0.0)),
                ttl_sec=int(body.get("ttl_sec", 300)),
                preemptible=bool(body.get("preemptible", True)),
            )
            store.emit_event(
                "resource-coordinator",
                "resource.lease.granted" if res["granted"] else "resource.lease.denied",
                res,
                priority="high" if res["preempted"] else "normal",
            )
            self._send_json(HTTPStatus.OK if res["granted"] else HTTPStatus.CONFLICT, res)
            return

        if path == "/v1/platform/leases/release":
            lease_id = str(body.get("lease_id") or "")
            fencing = body.get("fencing_token")
            res = store.rc.release_lease(
                lease_id=lease_id,
                fencing_token=int(fencing) if fencing is not None else None,
            )
            self._send_json(HTTPStatus.OK if res["ok"] else HTTPStatus.NOT_FOUND, res)
            return

        if path == "/v1/platform/models/unload":
            res = store.rc.unload_local_models()
            store.emit_event("resource-coordinator", "resource.models.unloaded", res, priority="high")
            self._send_json(HTTPStatus.OK, res)
            return

        if path == "/v1/platform/models/restore":
            model = body.get("model")
            res = store.rc.restore_local_model(str(model) if model else None)
            store.emit_event("resource-coordinator", "resource.models.restored", res, priority="normal")
            self._send_json(HTTPStatus.OK if res["ok"] else HTTPStatus.CONFLICT, res)
            return

        if path == "/v1/platform/routing":
            self._send_json(*store.cloud_routing(body))
            return

        if path == "/v1/platform/ask":
            status, res = store.ask_jarvis_gated(
                prompt=str(body.get("prompt") or ""),
                device_id=body.get("device_id"),
                model=body.get("model"),
            )
            self._send_json(status, res)
            return

        self._send_json(HTTPStatus.NOT_FOUND, {"ok": False, "error": "not_found"})


def create_platform_server(
    port: int = 19890,
    auth_token: str | None = None,
    gateway_port: int = 19987,
    gateway_token: str | None = None,
    voice_port: int = 9988,
    voice_token: str | None = None,
    resource_coordinator: ResourceCoordinator | None = None,
    runtime_manager: UnifiedRuntimeManager | None = None,
    voice_channel_token: str | None = None,
    voice_events_url: str | None = None,
    voice_events_token: str | None = None,
    identity_mode: str | None = None,
    lifecycle_dir: str | Path | None = None,
    lifecycle_audit_path: str | Path | None = None,
    lifecycle_operator_token: str | None = None,
) -> tuple[PlatformHTTPServer, str]:
    token = auth_token or secrets.token_hex(24)
    # Residency budgets the configured local model, not the catalog default, when a request names none.
    rc = resource_coordinator
    if rc is None:
        rc = ResourceCoordinator()
        configured = os.environ.get("VORTEK_LOCAL_MODEL")
        # Only a catalogued model has a budget; any other would be refused outright (vram_model_unknown).
        if configured in rc.residency.policy.model_vram_mb:
            rc.default_gpu_model = configured
    rt = runtime_manager or UnifiedRuntimeManager(
        resource_coordinator=rc,
        gateway_port=gateway_port,
        gateway_token=gateway_token,
        voice_port=voice_port,
        voice_token=voice_token,
        platform_port=port,
    )
    operator_token = lifecycle_operator_token or os.environ.get("NORVAK_LIFECYCLE_OPERATOR_TOKEN") or None
    for other in (token, voice_token, gateway_token, voice_channel_token):
        if operator_token and other and operator_token == other:
            raise ValueError("lifecycle_operator_token_not_dedicated")
    store = PlatformStateStore(
        runtime_manager=rt,
        resource_coordinator=rc,
        identity_mode=identity_mode or os.environ.get("NORVAK_IDENTITY_MODE") or "legacy",
        lifecycle_dir=lifecycle_dir,
        lifecycle_audit_path=lifecycle_audit_path,
    )
    rc._gateway_mode_cb = store.set_gateway_mode
    try:
        for other in (voice_token, gateway_token):
            if voice_channel_token and other and voice_channel_token == other:
                raise ValueError("voice_channel_token_not_dedicated")
        server = PlatformHTTPServer(
            ("127.0.0.1", port), state_store=store, auth_token=token, voice_channel_token=voice_channel_token,
            lifecycle_operator_token=operator_token,
        )
    except BaseException:
        store.close_lifecycle()   # Fehlstart: Eigentuemersperre zurueckgeben
        raise
    if voice_events_url:
        # Opt-in: Consumer wird erst durch `start()` (CLI-serve) aktiv.
        store.voice_event_consumer = VoiceEventConsumer(
            url=voice_events_url,
            token=voice_events_token or voice_token or "",
            handler=store.handle_voice_event,
            on_loss=(store.voice_adapter.cancel_all if store.voice_adapter is not None else None),
        )
    return server, token
