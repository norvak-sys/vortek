"""CA07-G1-C: strikt korrelierter Gateway-Pfad (identity.v1 + probe.nospawn).

Gegen den Gateway-Stand `b9680b6` geschrieben. Getrennt vom Legacy-Pfad in
`server.py`: hier gibt es keinen Rueckfall, keine `uptimeMs`-Heuristik und keine
HTTP-Status-Whitelist. "Nicht gesendet" gilt nur bei positivem Nachweis;
`rejected_by_child` zaehlt nur fuer die vorab gemeldete Anfrage (`proven_refusal`).

Ergebnis je Anfrage (`telemetry["outcome"]`):
  done      - regulaerer, vollstaendig korrelierter Abschluss (T2)
  not_sent  - positiv nachgewiesen: keine Backend-Inferenz
  unknown   - alles andere (fail-closed)
"""

from __future__ import annotations

import http.client
import json
import queue
import re
import threading
import time
from typing import Any, Callable

CAP_IDENTITY = "identity.v1"
CAP_NOSPAWN = "probe.nospawn"

OUTCOME_DONE = "done"
OUTCOME_NOT_SENT = "not_sent"
OUTCOME_UNKNOWN = "unknown"

_INSTANCE_RE = re.compile(r"^[0-9a-f]{32}$")
_MAX_TURN = 0xFFFFFFFF
_MAX_SEQ = 0xFFFFFFFFFFFFFFFF
_CANCEL_ATTEMPTS = 3
_CANCEL_PAUSE_S = 0.2
_DRAIN_AFTER_CANCEL_S = 3.0
_MAX_BODY = 65536


class WitnessError(Exception):
    """`kind`: unreachable | identity_unsupported | identity_downgrade_detected |
    identity_invalid | identity_conflict | witness_malformed"""

    def __init__(self, kind: str) -> None:
        super().__init__(kind)
        self.kind = kind


def is_instance_id(value: Any) -> bool:
    return isinstance(value, str) and _INSTANCE_RE.match(value) is not None


def _int_in(value: Any, low: int, high: int) -> bool:
    return isinstance(value, int) and not isinstance(value, bool) and low <= value <= high


def parse_turn_ref(value: Any, *, require_child: bool = True) -> dict[str, Any] | None:
    if not isinstance(value, dict):
        return None
    gw, jv = value.get("gatewayInstanceId"), value.get("jarvisInstanceId")
    turn, seq = value.get("turn"), value.get("askSeq")
    if not is_instance_id(gw) or not (is_instance_id(jv) or (jv is None and not require_child)):
        return None
    if not _int_in(turn, 1, _MAX_TURN) or not _int_in(seq, 1, _MAX_SEQ):
        return None
    return {"gw": gw, "jv": jv, "turn": turn, "ask_seq": seq}


def _call(
    base: str, method: str, path: str, token: str | None, payload: dict[str, Any] | None, timeout: float
) -> tuple[int, dict[str, Any] | None]:
    """Status 0 = kein Ergebnis (Transport). Kein Retry."""
    host, _, port = base.removeprefix("http://").partition(":")
    conn = http.client.HTTPConnection(host, int(port or 80), timeout=timeout)
    try:
        headers = {"Accept": "application/json", "Connection": "close"}
        body = None
        if payload is not None:
            body = json.dumps(payload).encode("utf-8")
            headers["Content-Type"] = "application/json"
        if token:
            headers["Authorization"] = f"Bearer {token}"
        conn.request(method, path, body=body, headers=headers)
        resp = conn.getresponse()
        raw = resp.read(_MAX_BODY)
        try:
            parsed = json.loads(raw.decode("utf-8"))
        except (ValueError, UnicodeDecodeError):
            parsed = None
        return resp.status, parsed if isinstance(parsed, dict) else None
    except (OSError, http.client.HTTPException, ValueError):
        return 0, None
    finally:
        conn.close()


def _data_of(body: Any) -> dict[str, Any] | None:
    data = body.get("data") if isinstance(body, dict) else None
    return data if isinstance(data, dict) else None


def probe_witness(base: str, token: str | None, timeout: float = 2.0) -> dict[str, Any]:
    """Zeuge {gw, jv|None, asks} derselben Gateway-Instanz. Startet keinen JARVIS-Prozess:
    nur `/v1/capabilities` und `/v1/jarvis/status?probe=1`."""
    st, body = _call(base, "GET", "/v1/capabilities", token, None, timeout)
    if st == 0:
        raise WitnessError("unreachable")
    caps = _data_of(body)
    if st != 200 or caps is None:
        raise WitnessError("witness_malformed")
    names = caps.get("capabilities")
    if not isinstance(names, list) or CAP_IDENTITY not in names or CAP_NOSPAWN not in names:
        raise WitnessError("identity_unsupported")
    mode = caps.get("identityMode")
    if mode != "strict":
        raise WitnessError("identity_downgrade_detected" if mode == "legacy" else "identity_invalid")
    gw = caps.get("gatewayInstanceId")
    if not is_instance_id(gw):
        raise WitnessError("identity_invalid")
    if not _int_in(caps.get("asksStarted"), 0, _MAX_SEQ):
        raise WitnessError("witness_malformed")

    st, body = _call(base, "GET", "/v1/jarvis/status?probe=1", token, None, timeout)
    if st == 0:
        raise WitnessError("unreachable")
    status = _data_of(body)
    if st != 200 or status is None:
        raise WitnessError("witness_malformed")
    if status.get("identityMode") != "strict":
        raise WitnessError("identity_downgrade_detected")
    if status.get("gatewayInstanceId") != gw:
        raise WitnessError("identity_conflict")
    if "jarvisInstanceId" not in status:
        raise WitnessError("identity_invalid")
    jv = status.get("jarvisInstanceId")
    if jv is not None and not is_instance_id(jv):
        raise WitnessError("identity_invalid")
    asks = status.get("asksStarted")
    if not _int_in(asks, 0, _MAX_SEQ):
        raise WitnessError("witness_malformed")
    if asks < caps["asksStarted"]:
        raise WitnessError("identity_conflict")
    return {"gw": gw, "jv": jv, "asks": asks, "cleanup": status.get("cleanup")}


def cancel_turn(base: str, token: str | None, ref: dict[str, Any]) -> str:
    """Korrelierter Cancel nur fuer genau diesen Turn. Wiederholt wird ausschliesslich bei
    fehlendem Transportergebnis, mit identischem Tripel. `written` ist T1, kein Endnachweis."""
    if not (is_instance_id(ref.get("gw")) and is_instance_id(ref.get("jv")) and _int_in(ref.get("turn"), 1, _MAX_TURN)):
        return "not_cancellable"
    payload = {"target": ref["turn"], "gatewayInstanceId": ref["gw"], "jarvisInstanceId": ref["jv"]}
    for attempt in range(_CANCEL_ATTEMPTS):
        st, body = _call(base, "POST", "/v1/jarvis/cancel", token, payload, 2.0)
        if st == 0:
            if attempt + 1 < _CANCEL_ATTEMPTS:
                time.sleep(_CANCEL_PAUSE_S)
            continue
        data = _data_of(body) or {}
        cleanup = data.get("cleanup")
        outcome = cleanup.get("outcome") if isinstance(cleanup, dict) else None
        if st == 200 and isinstance(outcome, str) and data.get("gatewayInstanceId") == ref["gw"]:
            return outcome[:40]
        code = data.get("code")
        return code[:40] if isinstance(code, str) else f"http_{st}"
    return "no_response"


def _positive_not_sent(data: dict[str, Any]) -> bool:
    return (
        data.get("dispatched") is False
        and data.get("dispatchEvidence") == "not_sent"
        and "turnRef" in data
        and data.get("turnRef") is None
    )


ADMISSION_HEADER = "X-Ferrum-Admission"
_REFUSAL_CODES = frozenset({"jarvis_denied", "privacy_denied"})


def proven_refusal(error: dict[str, Any] | None, admitted: dict[str, Any] | None) -> bool:
    """`rejected_by_child` for exactly the admitted request. `admitted` is the reference the
    gateway announced before any outcome; the error's own identity is only compared to it."""
    return (
        error is not None
        and admitted is not None
        and error.get("code") in _REFUSAL_CODES
        and error.get("dispatched") is True
        and error.get("uncertain", False) is False
        and error.get("dispatchEvidence") == "rejected_by_child"
        and parse_turn_ref(error.get("turnRef")) == admitted
    )


def _deterministic(data: dict[str, Any]) -> bool:
    return (
        data.get("turnKind") == "deterministic_smalltalk"
        and data.get("askTurn") is False
        and data.get("inference") is False
        and _positive_not_sent(data)
    )


def stream_ask(
    base: str,
    payload: dict[str, Any],
    token: str | None,
    extra_headers: dict[str, str] | None,
    timeout: float,
    abort_event: threading.Event,
    telemetry: dict[str, Any],
    *,
    gateway_instance_id: str,
    on_turn: Callable[[dict[str, Any]], bool],
    on_cancelling: Callable[[], None],
    authorize: Callable[[], bool],
) -> tuple[int, dict[str, Any] | None, str | None]:
    """Genau ein Ask. Kein Retry, kein Fallback. `telemetry["outcome"]` ist bis zum
    positiven Gegenbeweis `unknown`."""
    now = time.monotonic
    telemetry.update(outcome=OUTCOME_UNKNOWN, turn_ref=None, cancel_result=None, reason=None)
    if abort_event.is_set():
        telemetry.update(outcome=OUTCOME_NOT_SENT, reason="cancelled_before_send")
        return 499, None, "cancelled"
    host, _, port = base.removeprefix("http://").partition(":")
    body = json.dumps({**payload, "stream": True}, ensure_ascii=False).encode("utf-8")
    headers = {
        "Content-Type": "application/json; charset=utf-8",
        "Accept": "text/event-stream",
        "Connection": "close",
        ADMISSION_HEADER: "1",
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
            except Exception:  # noqa: BLE001 - nachweislich nichts gesendet
                q.put(("connect_failed",))
                return
            # Transportgrenze: die Autorisierung wird hier und nur hier verbraucht.
            try:
                granted = not abort_event.is_set() and authorize() is True
            except Exception:  # noqa: BLE001 - nicht autorisiert
                granted = False
            if not granted:
                q.put(("refused",))
                return
            conn.request("POST", "/v1/jarvis/ask", body=body, headers=headers)
            resp = conn.getresponse()
            ctype = (resp.headers.get("Content-Type") or "").lower()
            q.put(("status", resp.status, ctype))
            if "text/event-stream" not in ctype:
                q.put(("body", resp.read(_MAX_BODY)))
                return
            while True:
                line = resp.readline(_MAX_BODY * 16)
                if not line:
                    q.put(("eof",))   # regular end of the stream; an exception never gets here
                    break
                q.put(("line", line))
        except Exception:  # noqa: BLE001 - Transportfehler
            q.put(("exc",))
        finally:
            q.put(("end",))

    threading.Thread(target=reader, name="vortek-gw-strict", daemon=True).start()
    deadline = now() + max(1.0, timeout)
    status = 0
    raw_body = b""
    deltas: list[str] = []
    done_data: dict[str, Any] | None = None
    err_data: dict[str, Any] | None = None
    ref: dict[str, Any] | None = None
    problems: list[str] = []
    cancel_requested_at: float | None = None
    cancel_sent = False
    connect_failed = transport_failed = refused = False
    deterministic = False
    admitted: dict[str, Any] | None = None
    started = False
    terminal_at: float | None = None
    stream_closed = False

    def bind(data: dict[str, Any], *, require_child: bool) -> bool:
        nonlocal ref
        seen = parse_turn_ref(data.get("turnRef"), require_child=require_child)
        if seen is None:
            problems.append("turn_ref_invalid")
            return False
        if seen["gw"] != gateway_instance_id:
            problems.append("identity_mismatch")
            return False
        if ref is None:
            ref = seen
            telemetry["turn_ref"] = dict(seen)
            if not on_turn(dict(seen)):
                problems.append("turn_rejected")
                return False
            return True
        same = (
            seen["turn"] == ref["turn"]
            and seen["ask_seq"] == ref["ask_seq"]
            and (seen["jv"] == ref["jv"] or (seen["jv"] is None and not require_child))
        )
        if not same:
            problems.append("identity_conflict")
        return same

    try:
        while True:
            # After the first outcome only drain: a second or later event is a contradiction.
            if terminal_at is not None and now() - terminal_at >= _DRAIN_AFTER_CANCEL_S:
                break
            if terminal_at is None and cancel_requested_at is None and (abort_event.is_set() or now() >= deadline):
                cancel_requested_at = now()
                telemetry["cancel_reason"] = "abort" if abort_event.is_set() else "client_deadline"
            if cancel_requested_at is not None:
                if not cancel_sent and ref is not None and not problems:
                    cancel_sent = True
                    on_cancelling()
                    telemetry["cancel_result"] = cancel_turn(base, token, ref)
                # Ohne Turn-Referenz oder nach Ablauf: Verbindung schliessen (Gateway raeumt selbst auf).
                if ref is None or now() - cancel_requested_at >= _DRAIN_AFTER_CANCEL_S:
                    break
            try:
                item = q.get(timeout=0.05)
            except queue.Empty:
                continue
            kind = item[0]
            if kind == "status":
                status = item[1] if isinstance(item[1], int) else 0
            elif kind == "body":
                raw_body = item[1]
            elif kind == "connect_failed":
                connect_failed = True
            elif kind == "refused":
                refused = True
            elif kind == "exc":
                transport_failed = True
            elif kind == "eof":
                stream_closed = True
            elif kind == "end":
                break
            elif kind == "line":
                line = item[1]
                stripped = line.strip()
                if not stripped or stripped.startswith(b":"):
                    continue
                if not line.startswith(b"data:") or not line.endswith(b"\n"):
                    problems.append("malformed_sse")
                    continue
                try:
                    ev = json.loads(line[5:].strip().decode("utf-8"))
                except (ValueError, UnicodeDecodeError):
                    problems.append("malformed_sse")
                    continue
                etype = ev.get("type") if isinstance(ev, dict) else None
                data = ev.get("data") if isinstance(ev, dict) else None
                if not isinstance(data, dict) or etype not in (
                    "assistant.state", "assistant.delta", "assistant.done", "assistant.error"
                ):
                    problems.append("unknown_event")
                    continue
                if terminal_at is not None:
                    problems.append("contradictory_terminal")
                    continue
                if etype == "assistant.state" and "admission" in data:
                    if admitted is not None or ref is not None or deltas:
                        problems.append("contradictory_admission")
                    elif bind({"turnRef": data["admission"]}, require_child=True):
                        admitted = dict(ref)
                    continue
                if "turnKind" in data:
                    if (
                        ref is None
                        and etype in ("assistant.delta", "assistant.done")
                        and _deterministic(data)
                        and data.get("gatewayInstanceId") == gateway_instance_id
                    ):
                        deterministic = True
                    else:
                        problems.append("contradictory_turn_kind")
                        continue
                if etype == "assistant.state":
                    started = True
                    if bind(data, require_child=True) and data.get("turn") != ref["turn"]:
                        problems.append("identity_conflict")
                elif etype == "assistant.delta":
                    if not deterministic and not bind(data, require_child=True):
                        continue
                    piece = data.get("text")
                    if isinstance(piece, str):
                        deltas.append(piece)
                    else:
                        problems.append("malformed_event")
                elif etype == "assistant.done":
                    if not deterministic and not bind(data, require_child=True):
                        continue
                    done_data = data
                    terminal_at = now()
                else:
                    if data.get("turnRef") is not None:
                        bind(data, require_child=False)
                    err_data = data
                    terminal_at = now()
    except Exception as exc:  # noqa: BLE001 - nie als bestaetigt durchrutschen
        problems.append(f"internal:{type(exc).__name__}")
    finally:
        conn = holder.get("conn")
        if conn is not None:
            try:
                conn.close()
            except Exception:  # noqa: BLE001
                pass

    # A terminal counts only if the stream was seen to end: a later event could still contradict it.
    if terminal_at is not None and not stream_closed:
        problems.append("stream_end_unobserved")
    telemetry["problems"] = problems[:8]
    aborted = cancel_requested_at is not None
    if refused:
        telemetry.update(outcome=OUTCOME_NOT_SENT, reason="dispatch_refused")
        return (499, None, "cancelled") if abort_event.is_set() else (503, None, "inference_blocked")
    if connect_failed and ref is None:
        telemetry.update(outcome=OUTCOME_NOT_SENT, reason="connect_failed")
    elif not problems and ref is None and deterministic and done_data is not None:
        telemetry.update(outcome=OUTCOME_NOT_SENT, reason="deterministic")
    elif not problems and ref is not None and done_data is not None:
        telemetry["outcome"] = OUTCOME_DONE
    elif (not problems and not aborted and not transport_failed and status == 200 and not started
          and not deltas and done_data is None and proven_refusal(err_data, admitted)):
        telemetry.update(outcome=OUTCOME_NOT_SENT, reason="rejected_by_child")
    elif not problems and ref is None and not deterministic and not deltas:
        data = err_data
        if data is None and status not in (0, 200):
            try:
                data = _data_of(json.loads(raw_body.decode("utf-8")))
            except (ValueError, UnicodeDecodeError):
                data = None
        if data is not None and _positive_not_sent(data):
            telemetry.update(outcome=OUTCOME_NOT_SENT, reason="gateway_attested", consumed_seq_possible=True)

    if done_data is not None and not problems:
        text = done_data.get("text")
        if not isinstance(text, str) or not text:
            text = "".join(deltas)
        return 200, {"data": {**done_data, "text": text}}, None
    if aborted:
        return 499, None, "cancelled"
    if connect_failed:
        return 0, None, "connect_failed"
    if err_data is not None:
        code = err_data.get("code")
        code = code if isinstance(code, str) and code else "assistant_error"
        return (499 if code == "cancelled" else 502), {"error": {"code": code}}, code
    if problems:
        return 502, None, "stream_identity_or_protocol_error"
    if status not in (0, 200):
        return status, None, f"http_{status}"
    return 502, None, "stream_failed" if transport_failed else "stream_incomplete"
