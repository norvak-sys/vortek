"""RTDI-03: Cognitive Context Bridge und kontrollierte Desktop-Aktionen.

Verbindet die lokale VORTEK-Cognitive-Runtime mit dem RTDI-JSONL-Adapter
(`rtdi-probe serve`, Loopback `127.0.0.1`, Token aus `RTDI_ADAPTER_TOKEN`).

Grundregeln:
- Kontext wird ausschliesslich bei konkretem Bedarf abgerufen (eine Anfrage je
  Desktop-Frage, keine Hintergrundabfrage, kein Polling).
- Alles bleibt lokal: `local_only` wird geprueft und erzwungen, es gibt keinen
  Cloud-Pfad. Passwort-Elemente und sensible Eingabefelder werden verworfen.
- Veraltete Snapshots werden fail-closed abgelehnt (Adapter-Freshness plus
  lokale Alterspruefung gegen `captured_at_unix_ms`).
- Elementreferenzen werden vor jeder Aktion frisch aufgeloest (`resolve`).
- Aktionen sind strukturierte `vortek.rtdi.action-request.v1`-Dokumente, nie
  freie Shell-Befehle. Lesend (read-only) ist der Default. Zustandsaenderungen
  brauchen eine explizite Benutzerfreigabe (`approved=True`), eine Allowlist
  und eine frische Zielpruefung. Keine automatische Wiederholung.
- Es wird keine Desktop- oder Screenshot-Historie gespeichert; nur der zuletzt
  verwendete Kontext bleibt fuer die Dauer des Prozesses im Speicher des
  Aufrufers, nicht in dieser Bridge.
"""

from __future__ import annotations

import copy
import json
import os
import re
import socket
import threading
import time
from typing import Any, Callable

SCHEMA_DESKTOP_CONTEXT = "vortek.rtdi.desktop-context.v1"
SCHEMA_CONTEXT_PACKET = "vortek.rtdi.context-packet.v1"
SCHEMA_UI_REF = "vortek.rtdi.ui-ref.v1"
SCHEMA_ACTION_REQUEST = "vortek.rtdi.action-request.v1"
SCHEMA_ACTION_RESULT = "vortek.rtdi.action-result.v1"
SCHEMA_REFERENCE_CHECK = "vortek.rtdi.reference-check.v1"
SCHEMA_ADAPTER_REQUEST = "vortek.rtdi.adapter-request.v1"
SCHEMA_ADAPTER_REPLY = "vortek.rtdi.adapter-reply.v1"
SCHEMA_ADAPTER_ERROR = "vortek.rtdi.adapter-error.v1"
SCHEMA_ADAPTER_LISTEN = "vortek.rtdi.adapter-listen.v1"
SCHEMA_DESKTOP_ACTION = "vortek.desktop-action.v1"

MIN_TOKEN_LEN = 16
DEFAULT_CONTEXT_BUDGET = 16
MAX_CONTEXT_BUDGET = 64
DEFAULT_STALE_MS = 3000
MIN_STALE_MS = 100
MAX_STALE_MS = 60000
DEFAULT_MAX_FACT_BYTES = 1800
MIN_FACT_BYTES = 200
MAX_FACT_BYTES = 8192
DEFAULT_TIMEOUT_S = 1.5
MAX_REPLY_BYTES = 64 * 1024
MAX_VALUE_LEN = 256
MAX_ACTION_REASON_LEN = 240
_LOOPBACK_HOSTS = ("127.0.0.1", "localhost", "::1")


class DesktopError(Exception):
    """Stabiler Fehlercode des Desktop-Pfads (kein Token, keine Rohdaten)."""

    def __init__(self, code: str, detail: str = "") -> None:
        super().__init__(f"{code}: {detail}" if detail else code)
        self.code = code
        self.detail = detail[:240]


# ---------------------------------------------------------------------------
# Adapter-Client (JSONL, Loopback, ein Request je Verbindung, kein Retry)
# ---------------------------------------------------------------------------


def parse_loopback_addr(addr: str, default_port: int = 0) -> tuple[str, int]:
    text = str(addr or "").strip()
    if not text:
        raise ValueError("adapter_address_empty")
    host, _, port_text = text.rpartition(":")
    if not host:
        host, port_text = text, str(default_port)
    if host.startswith("[") and host.endswith("]"):
        host = host[1:-1]
    host = host.lower()
    if host not in _LOOPBACK_HOSTS:
        raise ValueError("adapter_address_not_loopback")
    try:
        port = int(port_text)
    except (TypeError, ValueError) as exc:
        raise ValueError("adapter_port_invalid") from exc
    if not (0 < port <= 65535):
        raise ValueError("adapter_port_invalid")
    return ("127.0.0.1" if host == "localhost" else host, port)


class DesktopAdapterClient:
    """Minimaler JSONL-Client fuer den RTDI-Adapter. Fail-closed, kein Retry."""

    def __init__(
        self,
        addr: str,
        token: str,
        *,
        timeout_s: float = DEFAULT_TIMEOUT_S,
        max_reply_bytes: int = MAX_REPLY_BYTES,
    ) -> None:
        host, port = parse_loopback_addr(addr)
        if not isinstance(token, str) or len(token) < MIN_TOKEN_LEN:
            raise ValueError("adapter_token_too_short")
        if isinstance(timeout_s, bool) or not isinstance(timeout_s, (int, float)):
            raise ValueError("adapter_timeout_invalid")
        timeout = float(timeout_s)
        if not (0.05 <= timeout <= 10.0):
            raise ValueError("adapter_timeout_invalid")
        self._host = host
        self._port = port
        self._token = token
        self._timeout_s = timeout
        self._max_reply_bytes = max(1024, int(max_reply_bytes))
        self._lock = threading.Lock()
        self._seq = 0
        self.requests = 0
        self.errors = 0

    @property
    def addr(self) -> str:
        return f"{self._host}:{self._port}"

    def _next_id(self) -> str:
        with self._lock:
            self._seq += 1
            return f"c{self._seq}"

    def request(self, method: str, params: dict[str, Any] | None = None) -> Any:
        request_id = self._next_id()
        payload = {
            "schema": SCHEMA_ADAPTER_REQUEST,
            "id": request_id,
            "token": self._token,
            "method": method,
            "params": params or {},
        }
        line = (json.dumps(payload, ensure_ascii=False, separators=(",", ":")) + "\n").encode("utf-8")
        with self._lock:
            self.requests += 1
        raw = self._exchange(line)
        try:
            reply = json.loads(raw.decode("utf-8"))
        except Exception as exc:
            with self._lock:
                self.errors += 1
            raise DesktopError("desktop_invalid_reply", "reply_not_json") from exc
        if not isinstance(reply, dict):
            with self._lock:
                self.errors += 1
            raise DesktopError("desktop_invalid_reply", "reply_not_object")
        if reply.get("id") != request_id:
            with self._lock:
                self.errors += 1
            raise DesktopError("desktop_invalid_reply", "reply_id_mismatch")
        if reply.get("schema") == SCHEMA_ADAPTER_ERROR or reply.get("ok") is not True:
            with self._lock:
                self.errors += 1
            code = str(reply.get("error") or "desktop_adapter_error")
            detail = str(reply.get("detail") or "")[:120]
            raise DesktopError(_map_adapter_error(code), detail)
        if reply.get("schema") != SCHEMA_ADAPTER_REPLY:
            with self._lock:
                self.errors += 1
            raise DesktopError("desktop_invalid_reply", "reply_schema_mismatch")
        return reply.get("result")

    def _exchange(self, line: bytes) -> bytes:
        try:
            with socket.create_connection((self._host, self._port), timeout=self._timeout_s) as sock:
                sock.settimeout(self._timeout_s)
                sock.sendall(line)
                chunks: list[bytes] = []
                total = 0
                while True:
                    try:
                        chunk = sock.recv(4096)
                    except socket.timeout as exc:
                        with self._lock:
                            self.errors += 1
                        raise DesktopError("desktop_timeout", "adapter_read_timeout") from exc
                    if not chunk:
                        break
                    total += len(chunk)
                    if total > self._max_reply_bytes:
                        with self._lock:
                            self.errors += 1
                        raise DesktopError("desktop_invalid_reply", "reply_too_large")
                    chunks.append(chunk)
                    if b"\n" in chunk:
                        break
        except DesktopError:
            raise
        except socket.timeout as exc:
            # Ein Verbindungs-Timeout bedeutet: Adapter nicht erreichbar.
            with self._lock:
                self.errors += 1
            raise DesktopError("desktop_unavailable", "adapter_connect_timeout") from exc
        except OSError as exc:
            with self._lock:
                self.errors += 1
            raise DesktopError("desktop_unavailable", type(exc).__name__) from exc
        data = b"".join(chunks)
        if b"\n" not in data:
            with self._lock:
                self.errors += 1
            raise DesktopError("desktop_invalid_reply", "reply_missing_newline")
        return data.split(b"\n", 1)[0].strip()


def _map_adapter_error(code: str) -> str:
    if code == "unauthorized":
        return "desktop_unauthorized"
    if code == "line_too_large":
        return "desktop_invalid_reply"
    if code in ("invalid_json", "invalid_schema", "invalid_id", "invalid_params", "unsupported_method"):
        return "desktop_adapter_error"
    if code in ("backend_error", "validation_failed", "serialize_failed"):
        return "desktop_adapter_error"
    return "desktop_adapter_error"


# ---------------------------------------------------------------------------
# Fragen-Erkennung (nur konkreter Desktop-Bedarf, keine System-Telemetrie)
# ---------------------------------------------------------------------------

_ACTIVE_PROGRAM_MARKERS = (
    "welches programm",
    "welche app",
    "welche anwendung",
    "welches fenster ist aktiv",
    "welches fenster habe ich",
    "aktives programm",
    "aktive programm",
    "aktive anwendung",
    "aktives fenster",
    "aktive fenster",
    "was habe ich gerade geöffnet",
    "was ist gerade geöffnet",
    "welches programm habe ich geöffnet",
    "which program",
    "which app",
    "which application",
    "what program",
    "what application",
    "active window",
    "active app",
    "foreground window",
    "foreground app",
)
_WHAT_DO_I_SEE_MARKERS = (
    "was sehe ich",
    "was siehst du",
    "was ist auf dem bildschirm",
    "was ist gerade auf dem bildschirm",
    "was ist zu sehen",
    "was ist im fenster",
    "was zeigt das fenster",
    "what do i see",
    "what can i see",
    "what is on my screen",
    "what's on my screen",
    "what is on the screen",
    "what is visible",
)
_AVAILABLE_SETTINGS_MARKERS = (
    "welche einstellungen",
    "welche optionen",
    "welche möglichkeiten",
    "welche steuerelemente",
    "welche schaltflächen",
    "welche buttons",
    "welche felder",
    "welche bedienelemente",
    "which settings",
    "what settings",
    "what options",
    "which options",
    "which controls",
    "available settings",
    "available options",
)
_MONITOR_MARKERS = (
    "welcher monitor",
    "welche dpi",
    "welche skalierung",
    "welche auflösung",
    "welche bildschirmauflösung",
    "monitor und dpi",
    "which monitor",
    "what resolution",
    "screen resolution",
    "dpi scaling",
)
_FIND_MARKERS = ("wo ist", "wo befindet", "wo finde ich", "where is")
_FIND_CONTEXT_MARKERS = (
    "schaltfläche",
    "button",
    "element",
    "feld",
    "fenster",
    "bildschirm",
    "desktop",
    "menü",
    "option",
)


def detect_desktop_question(utterance: Any) -> str | None:
    """Erkennt konkrete Desktop-Fragen. Gibt Intent oder None zurueck."""
    if not isinstance(utterance, str):
        return None
    text = re.sub(r"\s+", " ", utterance.strip().lower())
    if not text:
        return None
    for marker in _AVAILABLE_SETTINGS_MARKERS:
        if marker in text:
            return "available_settings"
    for marker in _ACTIVE_PROGRAM_MARKERS:
        if marker in text:
            return "active_program"
    for marker in _WHAT_DO_I_SEE_MARKERS:
        if marker in text:
            return "what_do_i_see"
    for marker in _MONITOR_MARKERS:
        if marker in text:
            return "monitor"
    if any(marker in text for marker in _FIND_MARKERS) and any(
        marker in text for marker in _FIND_CONTEXT_MARKERS
    ):
        return "find_element"
    return None


# ---------------------------------------------------------------------------
# Kontext-Validierung, Staleness, Datenschutz und begrenzte Fakten
# ---------------------------------------------------------------------------

_FORBIDDEN_ELEMENT_NAMES = ("<redacted>",)


def _is_sensitive_element(element: Any) -> bool:
    if not isinstance(element, dict):
        return True
    if element.get("is_password") is True:
        return True
    name = str(element.get("name") or "").strip().lower()
    if name in _FORBIDDEN_ELEMENT_NAMES:
        return True
    role = str(element.get("role") or "").strip().lower()
    if "password" in role or "passwort" in role:
        return True
    return False


def validate_desktop_context(context: Any, *, expected_budget: int, stale_ms: int, now_ms: int) -> dict[str, Any]:
    """Prueft Schema, Budget, Datenschutz und Frische fail-closed."""
    if not isinstance(context, dict):
        raise DesktopError("desktop_context_invalid", "not_object")
    if context.get("schema") != SCHEMA_DESKTOP_CONTEXT:
        raise DesktopError("desktop_context_invalid", "schema_mismatch")
    policy = context.get("policy")
    if not isinstance(policy, dict) or policy.get("local_only") is not True:
        raise DesktopError("desktop_privacy_violation", "local_only_required")
    selected = context.get("selected")
    if not isinstance(selected, list):
        raise DesktopError("desktop_context_invalid", "selected_missing")
    if len(selected) > expected_budget or len(selected) > MAX_CONTEXT_BUDGET:
        raise DesktopError("desktop_context_invalid", "budget_exceeded")
    for element in selected:
        if _is_sensitive_element(element):
            raise DesktopError("desktop_privacy_violation", "sensitive_element_in_context")
    foreground = context.get("foreground")
    if foreground is not None and not isinstance(foreground, dict):
        raise DesktopError("desktop_context_invalid", "foreground_invalid")
    if foreground is None or context.get("freshness") == "no_foreground":
        raise DesktopError("desktop_no_foreground")
    captured = context.get("captured_at_unix_ms")
    if isinstance(captured, bool) or not isinstance(captured, int) or captured <= 0:
        raise DesktopError("desktop_context_invalid", "captured_at_missing")
    stale_after = context.get("stale_after_ms")
    if isinstance(stale_after, bool) or not isinstance(stale_after, int) or not (MIN_STALE_MS <= stale_after <= MAX_STALE_MS):
        raise DesktopError("desktop_context_invalid", "stale_after_invalid")
    effective_stale_ms = min(stale_after, stale_ms)
    local_age = max(0, int(now_ms) - captured)
    reported_age = context.get("age_ms")
    if isinstance(reported_age, int) and not isinstance(reported_age, bool):
        local_age = max(local_age, max(0, reported_age))
    if context.get("freshness") != "fresh" or local_age >= effective_stale_ms:
        raise DesktopError("desktop_context_stale", f"age_ms={local_age}")
    return context


def _question_tokens(question: str) -> list[str]:
    return [
        token
        for token in re.split(r"[^0-9a-zäöüß_\-]+", str(question or "").lower())
        if len(token) >= 3
    ]


def _bounds_text(bounds: Any) -> str:
    if not isinstance(bounds, dict):
        return "?"
    try:
        left = int(bounds.get("left", 0))
        top = int(bounds.get("top", 0))
        right = int(bounds.get("right", 0))
        bottom = int(bounds.get("bottom", 0))
    except (TypeError, ValueError):
        return "?"
    return f"{left},{top} {max(0, right - left)}x{max(0, bottom - top)}"


def _monitor_fact(monitor: Any) -> str | None:
    if not isinstance(monitor, dict):
        return None
    bounds = _bounds_text(monitor.get("bounds"))
    device = str(monitor.get("device") or "Monitor")
    dpi = monitor.get("dpi", "?")
    scale = monitor.get("scale_percent", "?")
    primary = " | primaer" if monitor.get("primary") else ""
    return f"Monitor: {device} | {bounds} | DPI {dpi} | Skalierung {scale} %{primary}"


def _rank_elements(selected: list[dict[str, Any]], tokens: list[str]) -> list[dict[str, Any]]:
    def score(item: tuple[int, dict[str, Any]]) -> tuple[int, int, int]:
        index, element = item
        relevance = element.get("relevance", 0)
        try:
            relevance_int = int(relevance)
        except (TypeError, ValueError):
            relevance_int = 0
        name = str(element.get("name") or "").lower()
        role = str(element.get("role") or "").lower()
        automation_id = str(element.get("automation_id") or "").lower()
        overlap = sum(1 for token in tokens if token in name or token in role or token in automation_id)
        return (-(overlap * 100 + relevance_int), index, 0)

    return [element for _, element in sorted(enumerate(selected), key=score)]


def _element_line(element: dict[str, Any]) -> str:
    runtime_id = element.get("runtime_id")
    if isinstance(runtime_id, list) and runtime_id:
        rid = ".".join(str(part) for part in runtime_id)
    else:
        rid = "ohne-id"
    automation_id = element.get("automation_id")
    aid = f" (id {automation_id})" if automation_id else ""
    enabled = bool(element.get("enabled", False))
    interactive = bool(element.get("interactive", False))
    return (
        f"Element [{rid}] {element.get('role', '?')} '{element.get('name', '')}'{aid}"
        f" | enabled={str(enabled).lower()} | interaktiv={str(interactive).lower()}"
        f" | bounds={_bounds_text(element.get('bounds'))}"
    )


def build_desktop_answer(
    intent: str,
    question: str,
    context: dict[str, Any],
    *,
    max_bytes: int = DEFAULT_MAX_FACT_BYTES,
) -> dict[str, Any]:
    """Baut eine begrenzte, lokale Antwort aus einem validierten Kontext.

    Es werden nur ausgewaehlte, nicht-sensible Elemente verwendet. Die Fakten
    sind auf `max_bytes` begrenzt; der vollstaendige UI-Baum wird nie
    weitergereicht.
    """
    budget = max(MIN_FACT_BYTES, min(int(max_bytes), MAX_FACT_BYTES))
    foreground = context.get("foreground") or {}
    selected = [e for e in (context.get("selected") or []) if isinstance(e, dict) and not _is_sensitive_element(e)]
    summary = context.get("summary") if isinstance(context.get("summary"), dict) else {}
    tokens = _question_tokens(question)

    facts: list[str] = []
    refs: list[dict[str, Any]] = []
    used = 0

    def push(line: str, ref: dict[str, Any] | None = None) -> bool:
        nonlocal used
        cost = len(line.encode("utf-8")) + 1
        if used + cost > budget:
            return False
        if ref is not None:
            ref_cost = len(json.dumps(ref, ensure_ascii=False, separators=(",", ":")).encode("utf-8")) + 1
            if used + cost + ref_cost > budget:
                return False
            used += ref_cost
        used += cost
        facts.append(line)
        if ref is not None:
            refs.append(ref)
        return True

    title = str(foreground.get("title") or "unbekannt")
    process = str(foreground.get("process_name") or "unbekannt")
    pid = foreground.get("pid", 0)
    hwnd = foreground.get("hwnd", 0)
    header = f"Vordergrundfenster: '{title}' | Prozess: {process} | PID {pid} | hwnd {hwnd}"
    if len(header.encode("utf-8")) + 1 > budget:
        header = header[: max(1, budget // 2)]
    push(header)
    push(
        f"Kontext: seq {context.get('seq', 0)} | Alter {context.get('age_ms', 0)} ms | Status {context.get('freshness', '?')}"
    )
    monitor_line = _monitor_fact(context.get("monitor"))
    if monitor_line:
        push(monitor_line)

    ranked = _rank_elements(selected, tokens)
    included_elements: list[dict[str, Any]] = []
    omitted = 0
    for element in ranked:
        if push(_element_line(element), element):
            included_elements.append(element)
        else:
            omitted += 1

    context_omitted = summary.get("omitted_elements", 0)
    try:
        context_omitted_int = int(context_omitted)
    except (TypeError, ValueError):
        context_omitted_int = 0
    omitted_total = omitted + context_omitted_int
    selected_count = len(selected)
    total_count = summary.get("total_elements", selected_count)

    def describe(listed: list[dict[str, Any]]) -> str:
        parts = []
        for element in listed[:8]:
            role = str(element.get("role") or "?")
            name = str(element.get("name") or "").strip() or "(ohne Namen)"
            suffix = "" if element.get("enabled", True) else " (deaktiviert)"
            parts.append(f"{role} '{name}'{suffix}")
        if not parts:
            return "keine"
        more = len(listed) - len(parts)
        text = ", ".join(parts)
        if more > 0:
            text += f" und {more} weitere"
        return text

    interactive = [
        element
        for element in ranked
        if element.get("interactive") or element.get("actionable")
    ]

    if intent == "active_program":
        answer = (
            f"Aktiv ist das Fenster '{title}' (Prozess: {process}, PID {pid})."
        )
    elif intent == "what_do_i_see":
        answer = (
            f"Auf dem Bildschirm ist das Fenster '{title}' (Prozess: {process}). "
            f"Erfasste Elemente: {total_count}, davon {selected_count} im begrenzten Kontext. "
            f"Auswahl: {describe(included_elements)}."
        )
        if omitted_total:
            answer += f" {omitted_total} weitere Elemente wurden ausgelassen."
    elif intent == "available_settings":
        filtered = [
            element
            for element in included_elements
            if element.get("interactive") or element.get("actionable")
        ]
        if not filtered:
            filtered = [
                element
                for element in interactive
                if element.get("enabled", True)
            ][:8]
        if filtered:
            answer = (
                f"In diesem Fenster sind folgende interaktive Elemente verfuegbar: "
                f"{describe(filtered)}."
            )
        else:
            answer = "Im ausgewaehlten Kontext wurden keine interaktiven Elemente gefunden."
    elif intent == "monitor":
        monitor = context.get("monitor")
        if isinstance(monitor, dict):
            answer = (
                f"Aktiver Monitor {monitor.get('device', '?')}: {_bounds_text(monitor.get('bounds'))} "
                f"bei DPI {monitor.get('dpi', '?')} ({monitor.get('scale_percent', '?')} % Skalierung), "
                f"primaer: {str(bool(monitor.get('primary'))).lower()}."
            )
        else:
            answer = "Keine Monitordaten im Kontext."
    elif intent == "find_element":
        best: tuple[int, dict[str, Any]] | None = None
        for element in selected:
            haystack = " ".join(
                str(element.get(key) or "") for key in ("role", "name", "automation_id")
            ).lower()
            overlap = sum(1 for token in tokens if token in haystack)
            if overlap > 0 and (best is None or overlap > best[0]):
                best = (overlap, element)
        if best is not None:
            element = best[1]
            automation_id = element.get("automation_id")
            aid = f" (id {automation_id})" if automation_id else ""
            enabled = "" if element.get("enabled", True) else " [deaktiviert]"
            answer = (
                f"Gefunden: {element.get('role', 'Element')} '{element.get('name', '')}'{aid}"
                f"{enabled} auf Bildschirmposition {_bounds_text(element.get('bounds'))}."
            )
        else:
            answer = "Das gesuchte Element ist im ausgewaehlten Kontext nicht enthalten."
    else:
        answer = f"Aktives Fenster: '{title}' (Prozess: {process}, PID {pid})."

    return {
        "schema": SCHEMA_CONTEXT_PACKET,
        "intent": intent,
        "question": str(question)[:500],
        "facts": facts,
        "element_refs": refs,
        "bytes_used": used,
        "bytes_budget": budget,
        "omitted_elements": omitted_total,
        "answer": answer,
        "privacy": "local_only",
        "cloud_allowed": False,
    }


# ---------------------------------------------------------------------------
# Bridge: On-Demand-Kontext, Referenzpruefung und Aktions-Gate
# ---------------------------------------------------------------------------


def _wall_clock_ms() -> int:
    return int(time.time() * 1000)


class DesktopContextBridge:
    """Verbindet die Runtime mit dem RTDI-Adapter (Kontext + Aktionen)."""

    def __init__(
        self,
        client: DesktopAdapterClient,
        *,
        budget: int = DEFAULT_CONTEXT_BUDGET,
        stale_ms: int = DEFAULT_STALE_MS,
        max_fact_bytes: int = DEFAULT_MAX_FACT_BYTES,
        read_only: bool = True,
        allowlist_processes: list[str] | None = None,
        clock: Callable[[], int] | None = None,
    ) -> None:
        if isinstance(budget, bool) or not isinstance(budget, int) or not (1 <= budget <= MAX_CONTEXT_BUDGET):
            raise ValueError("desktop_budget_invalid")
        if isinstance(stale_ms, bool) or not isinstance(stale_ms, int) or not (MIN_STALE_MS <= stale_ms <= MAX_STALE_MS):
            raise ValueError("desktop_stale_ms_invalid")
        if (
            isinstance(max_fact_bytes, bool)
            or not isinstance(max_fact_bytes, int)
            or not (MIN_FACT_BYTES <= max_fact_bytes <= MAX_FACT_BYTES)
        ):
            raise ValueError("desktop_fact_bytes_invalid")
        self._client = client
        self._budget = budget
        self._stale_ms = stale_ms
        self._max_fact_bytes = max_fact_bytes
        self._read_only = bool(read_only)
        self._allowlist = [
            str(name).strip().lower() for name in (allowlist_processes or []) if str(name).strip()
        ]
        self._clock = clock or _wall_clock_ms
        self._lock = threading.Lock()
        self.context_fetches = 0
        self.context_errors = 0
        self.action_requests = 0
        self.resolve_requests = 0
        self.last_fetch_ms = 0
        self.last_error: str | None = None

    @property
    def max_fact_bytes(self) -> int:
        return self._max_fact_bytes

    @property
    def read_only(self) -> bool:
        return self._read_only

    @property
    def allowlist_processes(self) -> list[str]:
        return list(self._allowlist)

    @property
    def client(self) -> DesktopAdapterClient:
        return self._client

    def fetch_context(
        self,
        *,
        question: str = "",
        hwnd: int | None = None,
        budget: int | None = None,
    ) -> dict[str, Any]:
        """Ruft Kontext genau einmal on demand ab und validiert ihn fail-closed."""
        requested_budget = self._budget if budget is None else budget
        if (
            isinstance(requested_budget, bool)
            or not isinstance(requested_budget, int)
            or not (1 <= requested_budget <= MAX_CONTEXT_BUDGET)
        ):
            raise DesktopError("desktop_context_invalid", "budget_invalid")
        params: dict[str, Any] = {"budget": requested_budget, "stale_ms": self._stale_ms}
        if hwnd is not None:
            if isinstance(hwnd, bool) or not isinstance(hwnd, int) or hwnd <= 0:
                raise DesktopError("desktop_context_invalid", "hwnd_invalid")
            params["hwnd"] = hwnd
        started = time.monotonic()
        with self._lock:
            self.context_fetches += 1
        try:
            raw = self._client.request("context", params)
            now_ms = int(self._clock())
            context = validate_desktop_context(
                raw,
                expected_budget=requested_budget,
                stale_ms=self._stale_ms,
                now_ms=now_ms,
            )
        except DesktopError as exc:
            with self._lock:
                self.context_errors += 1
                self.last_error = exc.code
            raise
        finally:
            with self._lock:
                self.last_fetch_ms = int((time.monotonic() - started) * 1000)
        return context

    def resolve_reference(self, ui_ref: Any) -> tuple[bool, str | None]:
        """Loest eine Elementreferenz frisch auf (kein Cache)."""
        if not isinstance(ui_ref, dict) or ui_ref.get("schema") != SCHEMA_UI_REF:
            raise DesktopError("desktop_invalid_reference", "ui_ref_invalid")
        with self._lock:
            self.resolve_requests += 1
        raw = self._client.request("resolve", {"ui_ref": ui_ref})
        if not isinstance(raw, dict) or raw.get("schema") != SCHEMA_REFERENCE_CHECK:
            raise DesktopError("desktop_invalid_reply", "reference_check_schema")
        valid = raw.get("valid") is True
        reason = raw.get("reason") if isinstance(raw.get("reason"), str) else None
        return (valid, None if valid else reason or "invalid_reference")

    # ------------------------------------------------------------- actions
    def _action_outcome(
        self,
        request: dict[str, Any],
        *,
        status: str,
        executed: bool,
        block_reason: str | None = None,
        result: dict[str, Any] | None = None,
        dry_run: bool = False,
        detail: str | None = None,
    ) -> dict[str, Any]:
        target = request.get("target") if isinstance(request.get("target"), dict) else {}
        verification = {}
        if isinstance(result, dict) and isinstance(result.get("verification"), dict):
            verification = copy.deepcopy(result["verification"])
        return {
            "schema": SCHEMA_DESKTOP_ACTION,
            "request_id": str(request.get("request_id") or ""),
            "action": request.get("action"),
            "target_name": str(target.get("name") or ""),
            "target_role": str(target.get("role") or ""),
            "status": status,
            "executed": bool(executed),
            "verified": bool(verification.get("verified", False)),
            "dry_run": bool(dry_run),
            "user_confirmation_required": status == "confirmation_required",
            "block_reason": block_reason,
            "detail": detail,
            "verification": verification,
            "result": copy.deepcopy(result) if isinstance(result, dict) else None,
        }

    @staticmethod
    def _validate_action_request(action_request: Any) -> dict[str, Any]:
        if not isinstance(action_request, dict):
            raise DesktopError("desktop_action_invalid", "not_object")
        if action_request.get("schema") != SCHEMA_ACTION_REQUEST:
            raise DesktopError("desktop_action_invalid", "schema_mismatch")
        action = action_request.get("action")
        if action not in ("invoke", "set_value"):
            raise DesktopError("desktop_action_invalid", "action_unsupported")
        target = action_request.get("target")
        if not isinstance(target, dict) or target.get("schema") != SCHEMA_UI_REF:
            raise DesktopError("desktop_action_invalid", "target_invalid")
        hwnd = target.get("window_hwnd")
        if isinstance(hwnd, bool) or not isinstance(hwnd, int) or hwnd <= 0:
            raise DesktopError("desktop_action_invalid", "target_window_invalid")
        value = action_request.get("value")
        if action == "set_value":
            if not isinstance(value, str) or len(value) > MAX_VALUE_LEN or "\x00" in value:
                raise DesktopError("desktop_action_invalid", "value_invalid")
        elif value is not None:
            raise DesktopError("desktop_action_invalid", "value_not_allowed")
        reason = action_request.get("reason")
        if reason is not None and not isinstance(reason, str):
            raise DesktopError("desktop_action_invalid", "reason_invalid")
        normalized = copy.deepcopy(action_request)
        normalized["dry_run"] = False
        normalized["confirmed"] = False
        if not normalized.get("request_id"):
            normalized["request_id"] = "act-" + format(int(time.time() * 1_000_000), "x")
        if isinstance(normalized.get("reason"), str):
            normalized["reason"] = normalized["reason"][:MAX_ACTION_REASON_LEN]
        return normalized

    def _local_action_policy_block(self, request: dict[str, Any]) -> str | None:
        if self._read_only:
            return "action_not_allowed"
        if not self._allowlist:
            return "action_not_allowed"
        target = request.get("target") or {}
        process = str(target.get("process_name") or "").strip().lower()
        if not process:
            return "process_not_allowed"
        if process not in self._allowlist:
            return "process_not_allowed"
        return None

    @staticmethod
    def _cancelled(cancel_event: Any) -> bool:
        return bool(getattr(cancel_event, "is_set", lambda: False)())

    def execute_action(
        self,
        action_request: Any,
        *,
        approved: bool = False,
        cancel_event: Any = None,
    ) -> dict[str, Any]:
        """Fuehrt eine strukturierte Aktion aus oder liefert Dry-Run/Blockgrund.

        - Ohne `approved=True` wird nur ein Dry-Run gesendet; nichts wird
          veraendert (`confirmation_required`).
        - Mit `approved=True`: frische Kontextpruefung (Fenster/Stale),
          frische Referenzaufloesung, dann genau ein bestaetigter `act`-Aufruf.
        - Kein automatischer Retry, kein Abbruch von Benutzerinteraktionen.
        """
        request = self._validate_action_request(action_request)
        with self._lock:
            self.action_requests += 1

        def blocked(reason: str, status: str = "blocked", detail: str | None = None) -> dict[str, Any]:
            return self._action_outcome(
                request, status=status, executed=False, block_reason=reason, detail=detail
            )

        if self._cancelled(cancel_event):
            return blocked("user_cancel", status="cancelled")

        policy_block = self._local_action_policy_block(request)
        if policy_block is not None:
            return blocked(policy_block)

        if not approved:
            dry_request = copy.deepcopy(request)
            dry_request["dry_run"] = True
            dry_request["confirmed"] = False
            try:
                result = self._client.request("act", {"action_request": dry_request})
            except DesktopError as exc:
                return blocked(exc.code, status="failed", detail=exc.detail)
            if not isinstance(result, dict):
                return blocked("desktop_invalid_reply", status="failed")
            if result.get("status") == "dry_run":
                outcome = self._action_outcome(
                    request,
                    status="confirmation_required",
                    executed=False,
                    block_reason="confirmation_required",
                    result=result,
                    dry_run=True,
                    detail="dry_run_validated",
                )
                return outcome
            # Blocked during dry-run (e.g. disabled/sensitive/stale reference).
            return self._action_outcome(
                request,
                status="blocked" if result.get("status") == "blocked" else "failed",
                executed=False,
                block_reason=str(result.get("block_reason") or result.get("status") or "blocked"),
                result=result,
                dry_run=True,
            )

        # Approved: fresh target identity check immediately before execution.
        if self._cancelled(cancel_event):
            return blocked("user_cancel", status="cancelled")
        try:
            context = self.fetch_context()
        except DesktopError as exc:
            mapped = {
                "desktop_context_stale": "target_stale",
                "desktop_no_foreground": "window_gone",
            }.get(exc.code, exc.code)
            return blocked(mapped, status="blocked" if mapped in ("target_stale", "window_gone") else "failed", detail=exc.detail)
        foreground = context.get("foreground") or {}
        target = request.get("target") or {}
        if int(foreground.get("hwnd") or 0) != int(target.get("window_hwnd") or 0):
            return blocked("window_changed")
        if target.get("pid") and foreground.get("pid") and int(target["pid"]) != int(foreground["pid"]):
            return blocked("window_changed")
        if self._cancelled(cancel_event):
            return blocked("user_cancel", status="cancelled")
        try:
            valid, reason = self.resolve_reference(target)
        except DesktopError as exc:
            return blocked(exc.code, status="failed", detail=exc.detail)
        if not valid:
            return blocked(reason or "invalid_reference")
        if self._cancelled(cancel_event):
            return blocked("user_cancel", status="cancelled")

        exec_request = copy.deepcopy(request)
        exec_request["dry_run"] = False
        exec_request["confirmed"] = True
        try:
            result = self._client.request("act", {"action_request": exec_request})
        except DesktopError as exc:
            return blocked(exc.code, status="failed", detail=exc.detail)
        if not isinstance(result, dict):
            return blocked("desktop_invalid_reply", status="failed")
        result_status = str(result.get("status") or "failed")
        if result_status == "executed":
            return self._action_outcome(
                request,
                status="executed",
                executed=True,
                result=result,
                detail=result.get("detail") if isinstance(result.get("detail"), str) else None,
            )
        if result_status == "cancelled":
            return self._action_outcome(
                request,
                status="cancelled",
                executed=False,
                block_reason=str(result.get("block_reason") or "cancelled"),
                result=result,
            )
        if result_status == "blocked":
            return self._action_outcome(
                request,
                status="blocked",
                executed=False,
                block_reason=str(result.get("block_reason") or "blocked"),
                result=result,
            )
        return self._action_outcome(
            request,
            status="failed",
            executed=False,
            block_reason=str(result.get("block_reason") or "verification_or_execution_failed"),
            result=result,
        )


def summarize_action(outcome: dict[str, Any]) -> str:
    """Kurze, ehrliche deutsche Beschreibung eines Aktionsergebnisses."""
    action = str(outcome.get("action") or "Aktion")
    name = str(outcome.get("target_name") or "").strip() or "(unbenannt)"
    status = str(outcome.get("status") or "failed")
    reason = outcome.get("block_reason")
    verification = outcome.get("verification") if isinstance(outcome.get("verification"), dict) else {}
    if status == "executed":
        text = f"Aktion '{action}' auf '{name}' wurde ausgefuehrt."
        if outcome.get("verified"):
            detail = str(verification.get("detail") or "").strip()
            text += f" Verifiziert: {detail}." if detail else " Ergebnis verifiziert."
        else:
            detail = str(verification.get("detail") or "").strip()
            text += f" Verifikation fehlgeschlagen: {detail}." if detail else " Verifikation fehlgeschlagen."
        return text
    if status == "confirmation_required":
        return (
            f"Bestaetigung erforderlich fuer '{action}' auf '{name}': "
            "Der Dry-Run war gueltig, es wurde nichts ausgefuehrt."
        )
    if status == "dry_run":
        return f"Dry-Run fuer '{action}' auf '{name}': nichts wurde ausgefuehrt."
    if status == "blocked":
        return f"Aktion '{action}' auf '{name}' wurde blockiert ({reason or 'blocked'}). Es wurde nichts ausgefuehrt."
    if status == "cancelled":
        return f"Aktion '{action}' wurde abgebrochen ({reason or 'user_cancel'}). Es wurde nichts ausgefuehrt."
    return (
        f"Aktion '{action}' auf '{name}' ist fehlgeschlagen ({reason or 'failed'}). "
        "Es wurde keine automatische Wiederholung versucht."
    )


def make_desktop_bridge_from_env(env: dict[str, str] | None = None) -> DesktopContextBridge | None:
    """Erzeugt die Bridge nur, wenn `VORTEK_RTDI_ADAPTER_ADDR` gesetzt ist.

    Environment:
    - `VORTEK_RTDI_ADAPTER_ADDR` (z. B. `127.0.0.1:43123`)
    - `RTDI_ADAPTER_TOKEN` (mindestens 16 Zeichen; nie geloggt)
    - `VORTEK_RTDI_TIMEOUT_MS` (Default 1500, Bereich 100..5000)
    - `VORTEK_RTDI_BUDGET` (Default 16, 1..64)
    - `VORTEK_RTDI_STALE_MS` (Default 3000, 100..60000)
    - `VORTEK_RTDI_MAX_FACT_BYTES` (Default 1800, 200..8192)
    - `VORTEK_RTDI_ENABLE_ACTIONS=1` plus `VORTEK_RTDI_ALLOWLIST=a.exe,b.exe`
      (nur dann sind Aktionen nicht read-only; der Adapter prueft zusaetzlich)
    """
    source = os.environ if env is None else env
    addr = str(source.get("VORTEK_RTDI_ADAPTER_ADDR") or "").strip()
    if not addr:
        return None

    def int_env(name: str, default: int, lo: int, hi: int) -> int:
        raw = source.get(name)
        if raw is None or str(raw).strip() == "":
            return default
        try:
            value = int(str(raw).strip())
        except ValueError as exc:
            raise ValueError(f"{name.lower()}_invalid") from exc
        if not (lo <= value <= hi):
            raise ValueError(f"{name.lower()}_invalid")
        return value

    timeout_ms = int_env("VORTEK_RTDI_TIMEOUT_MS", int(DEFAULT_TIMEOUT_S * 1000), 100, 5000)
    budget = int_env("VORTEK_RTDI_BUDGET", DEFAULT_CONTEXT_BUDGET, 1, MAX_CONTEXT_BUDGET)
    stale_ms = int_env("VORTEK_RTDI_STALE_MS", DEFAULT_STALE_MS, MIN_STALE_MS, MAX_STALE_MS)
    max_fact_bytes = int_env("VORTEK_RTDI_MAX_FACT_BYTES", DEFAULT_MAX_FACT_BYTES, MIN_FACT_BYTES, MAX_FACT_BYTES)
    token = str(source.get("RTDI_ADAPTER_TOKEN") or "")
    actions_enabled = str(source.get("VORTEK_RTDI_ENABLE_ACTIONS") or "") == "1"
    allowlist = [
        entry.strip()
        for entry in str(source.get("VORTEK_RTDI_ALLOWLIST") or "").split(",")
        if entry.strip()
    ] if actions_enabled else []
    client = DesktopAdapterClient(addr, token, timeout_s=timeout_ms / 1000.0)
    return DesktopContextBridge(
        client,
        budget=budget,
        stale_ms=stale_ms,
        max_fact_bytes=max_fact_bytes,
        read_only=not actions_enabled,
        allowlist_processes=allowlist,
    )


def parse_listen_line(line: str) -> dict[str, Any]:
    """Validiert die `vortek.rtdi.adapter-listen.v1`-Zeile eines Adapter-Starts."""
    try:
        doc = json.loads(str(line).strip())
    except Exception as exc:
        raise ValueError("listen_line_not_json") from exc
    if not isinstance(doc, dict) or doc.get("schema") != SCHEMA_ADAPTER_LISTEN:
        raise ValueError("listen_line_schema_invalid")
    if doc.get("local_only") is not True:
        raise ValueError("listen_line_not_local_only")
    addr = str(doc.get("addr") or "")
    parse_loopback_addr(addr)
    return doc
