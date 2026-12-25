"""RTDI-04: Conversational Action Lifecycle fuer Desktop-Aktionen.

Deterministische, rein lokale Dialogschicht zwischen Benutzeraeusserung und
RTDI-Aktionspfad. Kein Modell entscheidet ueber Freigaben.

Ablauf:
1. Benutzer wuenscht eine Aktion ("Klick auf Speichern.").
2. `parse_action_wish` erkennt Wunsch, Zielphrase und Aktionsart.
3. Die Runtime ermittelt das Ziel aus dem begrenzten Desktop-Kontext und laesst
   Ziel + Aktion per RTDI-Dry-Run validieren.
4. `describe_action` formuliert die beabsichtigte Aktion verstaendlich.
5. Fuer jede gueltige Anfrage entsteht eine `PendingAction` mit eindeutiger
   Action-ID, Bindung an Zielidentitaet und Principal/Session, TTL und
   Einmalverwendung.
6. `parse_confirmation_reply` klassifiziert die Antwort deterministisch als
   `confirm`, `deny`, `ambiguous` oder `None` (keine Bestaetigungsantwort).
7. Erst ein eindeutiges `confirm` verbraucht die Freigabe und fuehrt nach
   erneuter Pruefung genau eine Aktion aus; Fehler werden nie automatisch
   wiederholt.

Deskriptive UI-Texte und Modellantworten koennen weder eine Freigabe erzeugen
noch eine Aktion ausloesen.
"""

from __future__ import annotations

import copy
import json
import re
import secrets
import threading
import time
from collections import OrderedDict
from typing import Any, Callable

SCHEMA_DIALOG = "vortek.desktop-action-dialog.v1"
SCHEMA_ACTION_REQUEST = "vortek.rtdi.action-request.v1"
SCHEMA_UI_REF = "vortek.rtdi.ui-ref.v1"

DEFAULT_CONFIRMATION_TTL_MS = 30_000
MIN_CONFIRMATION_TTL_MS = 1_000
MAX_CONFIRMATION_TTL_MS = 300_000
DEFAULT_MAX_SESSIONS = 64
MAX_SESSIONS_LIMIT = 512

ACTION_ID_PREFIX = "dact_"

_CONFIRM_EXACT = frozenset(
    {
        "ja",
        "ja bitte",
        "ja gerne",
        "ja mach das",
        "ja tu das",
        "ja los",
        "jawohl",
        "mach das",
        "bitte mach das",
        "bestätigen",
        "bestätige",
        "bestätigt",
        "ausführen",
        "bitte ausführen",
        "führe aus",
        "ausführen bitte",
        "einverstanden",
        "ok",
        "okay",
        "los",
        "yes",
        "yes please",
        "yes do it",
        "confirm",
        "confirmed",
        "go ahead",
        "do it",
        "sure",
    }
)
_DENY_EXACT = frozenset(
    {
        "nein",
        "nein danke",
        "nein danke schön",
        "nein danke sehr",
        "nein mach das nicht",
        "nicht",
        "nicht ausführen",
        "bitte nicht",
        "bitte nicht ausführen",
        "abbrechen",
        "abbruch",
        "stopp",
        "stop",
        "sein lassen",
        "lass es",
        "doch nicht",
        "mach das nicht",
        "auf keinen fall",
        "no",
        "no thanks",
        "cancel",
        "deny",
        "reject",
    }
)
_CONFIRM_TOKENS = frozenset(
    {
        "ja",
        "jawohl",
        "ok",
        "okay",
        "bestätigen",
        "bestätige",
        "bestätigt",
        "ausführen",
        "führe",
        "einverstanden",
        "yes",
        "confirm",
        "confirmed",
        "sure",
        "los",
    }
)
_DENY_TOKENS = frozenset(
    {
        "nein",
        "nicht",
        "abbrechen",
        "abbruch",
        "stopp",
        "stop",
        "cancel",
        "deny",
        "reject",
        "no",
    }
)
_UNCERTAIN_MARKERS = (
    "vielleicht",
    "eventuell",
    "möglicherweise",
    "moeglicherweise",
    "weiß nicht",
    "weiss nicht",
    "keine ahnung",
    "unsicher",
    "maybe",
    "not sure",
    "perhaps",
    "unentschlossen",
)
_HINT_ONLY_PHRASES = frozenset(
    {
        "hmm",
        "hm",
        "öh",
        "eh",
        "ähm",
        "aehm",
        "???",
        "??",
        "?",
        "what",
        "wie",
        "was",
    }
)
_AMBIGUOUS_CONNECTORS = re.compile(r"\b(?:oder|or|beziehungsweise|bzw)\b|/", re.IGNORECASE)

_INVOKE_PATTERNS = (
    re.compile(
        r"^(?:bitte\s+)?(?:klick(?:e|st)?|dr(?:ü|ue)ck(?:e|st)?|t(?:ä|ae)tige)\s+"
        r"(?:auf\s+(?:die|den|das)?\s*|auf\s+)?(.+)$",
        re.IGNORECASE,
    ),
    re.compile(
        r"^(?:bitte\s+)?(?:please\s+)?(?:click|press)\s+(?:on\s+)?(.+)$",
        re.IGNORECASE,
    ),
)
_SET_PATTERNS = (
    re.compile(
        r"^(?:bitte\s+)?(?:schreib(?:e)?|tipp(?:e)?|f(?:ü|ue)ll(?:e)?)\s+"
        r"[\"'„“](.+?)[\"'”“]\s+(?:in|in\s+das|in\s+die|ins)\s+(.+)$",
        re.IGNORECASE,
    ),
    re.compile(
        r"^(?:bitte\s+)?(?:schreib(?:e)?|tipp(?:e)?)\s+(.+?)\s+(?:in|in\s+das|in\s+die|ins)\s+(.+)$",
        re.IGNORECASE,
    ),
    re.compile(
        r"^(?:bitte\s+)?(?:setz(?:e)?|set)\s+(.+?)\s+auf\s+(.+)$",
        re.IGNORECASE,
    ),
)
_LEADING_ARTICLES = re.compile(
    r"^(?:bitte\s+)?(?:auf\s+)?(?:die\s+schaltfläche|den\s+button|die\s+taste|schaltfläche|button|taste|die|den|das|dem|der|einen|eine|einem)\s+",
    re.IGNORECASE,
)


def _strip_trailing(text: str) -> str:
    return re.sub(r"[\s.!?,;:]+$", "", text.strip())


def _clean_phrase(text: str) -> str:
    value = _strip_trailing(text)
    for _ in range(3):
        updated = _LEADING_ARTICLES.sub("", value, count=1).strip()
        updated = re.sub(r"^(?:auf|on)\s+", "", updated, flags=re.IGNORECASE).strip()
        if updated == value:
            break
        value = updated
    return value.strip(" \"'„“”")


def parse_action_wish(utterance: Any) -> dict[str, Any] | None:
    """Erkennt einen Aktionswunsch; deterministisch, ohne Modell.

    Rueckgabe: `{"action": "invoke"|"set_value", "target_phrase": str,
    "value": str|None, "ambiguous": bool}` oder None.
    """
    if not isinstance(utterance, str):
        return None
    text = re.sub(r"\s+", " ", utterance.strip())
    if not text or len(text) > 512:
        return None

    for pattern in _SET_PATTERNS:
        match = pattern.match(text)
        if match:
            if pattern is _SET_PATTERNS[2]:
                target_raw, value_raw = match.group(1), match.group(2)
            else:
                value_raw, target_raw = match.group(1), match.group(2)
            target_phrase = _clean_phrase(target_raw)
            value = _strip_trailing(str(value_raw).strip().strip(" \"'„“”"))
            if not target_phrase or not value:
                return None
            return {
                "action": "set_value",
                "target_phrase": target_phrase,
                "value": value,
                "ambiguous": bool(_AMBIGUOUS_CONNECTORS.search(target_phrase)),
            }

    for pattern in _INVOKE_PATTERNS:
        match = pattern.match(text)
        if match:
            target_phrase = _clean_phrase(match.group(1))
            if not target_phrase:
                return None
            # "klicken" als Frage ("Kannst du ... klicken?") ist kein Imperativ;
            # die Muster sind am Satzanfang verankert und damit imperativisch.
            return {
                "action": "invoke",
                "target_phrase": target_phrase,
                "value": None,
                "ambiguous": bool(_AMBIGUOUS_CONNECTORS.search(target_phrase)),
            }
    return None


def _normalize_reply(text: str) -> str:
    value = text.lower().strip()
    value = re.sub(r"[.!?,;:\"'„“”()]+", " ", value)
    value = re.sub(r"\s+", " ", value).strip()
    return value


def parse_confirmation_reply(utterance: Any) -> str | None:
    """Klassifiziert eine Bestaetigungsantwort: confirm/deny/ambiguous/None."""
    if not isinstance(utterance, str):
        return None
    raw = utterance.strip()
    if not raw or len(raw) > 200:
        return None
    normalized = _normalize_reply(raw)
    if not normalized:
        return None
    if normalized in _CONFIRM_EXACT:
        return "confirm"
    if normalized in _DENY_EXACT:
        return "deny"
    if normalized in _HINT_ONLY_PHRASES:
        return "ambiguous"
    if any(marker in normalized for marker in _UNCERTAIN_MARKERS):
        return "ambiguous"
    tokens = normalized.split(" ")
    has_confirm = any(token in _CONFIRM_TOKENS for token in tokens)
    has_deny = any(token in _DENY_TOKENS for token in tokens)
    if has_confirm and has_deny:
        return "ambiguous"
    first = tokens[0]
    if first in _CONFIRM_TOKENS or first in _DENY_TOKENS:
        # Beginnt wie eine Bestaetigung/Ablehnung, ist aber keine klare Phrase.
        return "ambiguous"
    if has_confirm or has_deny:
        return "ambiguous"
    return None


def build_action_request(
    action_id: str,
    target: dict[str, Any],
    action: str,
    value: str | None,
) -> dict[str, Any]:
    return {
        "schema": SCHEMA_ACTION_REQUEST,
        "request_id": action_id,
        "target": copy.deepcopy(target),
        "action": action,
        "value": value,
        "dry_run": False,
        "confirmed": False,
        "reason": "user_dialog",
    }


def target_identity(target: Any) -> dict[str, Any]:
    """Kanonische Zielidentitaet fuer die Bindung einer Freigabe."""
    if not isinstance(target, dict):
        return {}
    keys = (
        "schema",
        "window_hwnd",
        "pid",
        "process_name",
        "control_type",
        "role",
        "automation_id",
        "name",
        "runtime_id",
    )
    ident = {key: target.get(key) for key in keys}
    if isinstance(ident.get("process_name"), str):
        ident["process_name"] = ident["process_name"].lower()
    return ident


def identity_fingerprint(target: Any) -> str:
    return json.dumps(target_identity(target), sort_keys=True, ensure_ascii=False, separators=(",", ":"))


def describe_action(action_request: dict[str, Any], context: dict[str, Any]) -> str:
    """Verstaendliche deutsche Beschreibung der beabsichtigten Aktion."""
    foreground = context.get("foreground") if isinstance(context, dict) else None
    title = ""
    if isinstance(foreground, dict):
        title = str(foreground.get("title") or "").strip()[:80]
    window_part = f"im Fenster '{title}'" if title else "im aktuellen Fenster"
    target = action_request.get("target") if isinstance(action_request.get("target"), dict) else {}
    name = str(target.get("name") or "").strip()[:80] or "(unbenanntes Element)"
    role = str(target.get("role") or "Element").strip()[:40] or "Element"
    process = str(target.get("process_name") or "").strip()[:80]
    if not process and isinstance(foreground, dict):
        process = str(foreground.get("process_name") or "").strip()[:80]
    # RTDI-07: a nameless element is only unique and checkable with its automation ID.
    automation_id = str(target.get("automation_id") or "").strip()[:40]
    target_label = name if name != "(unbenanntes Element)" or not automation_id else f"{name} (Automation-ID {automation_id})"
    app_part = f"in der Anwendung '{process}' " if process else ""
    action = str(action_request.get("action") or "invoke")
    if action == "set_value":
        value = str(action_request.get("value") or "")
        shown = value if len(value) <= 40 else value[:37] + "..."
        return f"Soll ich {app_part}{window_part} im Feld {role} '{target_label}' den Wert '{shown}' setzen?"
    return f"Soll ich {app_part}{window_part} auf {role} '{target_label}' klicken?"


def find_target_candidate(
    context: dict[str, Any],
    target_phrase: str,
) -> tuple[dict[str, Any] | None, str | None]:
    """Ermittelt genau ein passendes interaktives Element aus dem Kontext.

    Rueckgabe: (element, None) | (None, "not_found") | (None, "ambiguous").
    """
    phrase = re.sub(r"\s+", " ", str(target_phrase or "").strip().lower())
    if not phrase:
        return None, "not_found"
    phrase_tokens = [
        token
        for token in re.split(r"[^0-9a-zäöüß_\-]+", phrase)
        if len(token) >= 2 and token not in {"bitte", "mal", "doch", "jetzt", "das", "die", "den", "der"}
    ]
    selected = [
        element
        for element in (context.get("selected") or [])
        if isinstance(element, dict)
        and (element.get("interactive") or element.get("actionable"))
        and not element.get("is_password")
        and str(element.get("name") or "").strip().lower() != "<redacted>"
    ]
    scored: list[tuple[int, int, dict[str, Any]]] = []
    for index, element in enumerate(selected):
        name = str(element.get("name") or "").strip().lower()
        role = str(element.get("role") or "").strip().lower()
        aid = str(element.get("automation_id") or "").strip().lower()
        haystack = " ".join(part for part in (name, role, aid) if part)
        if not haystack:
            continue
        score = 0
        if name and name == phrase:
            score += 1000
        elif name and (phrase in name or name in phrase):
            score += 400 + min(len(name), len(phrase))
        overlap = sum(1 for token in phrase_tokens if token in haystack)
        if phrase_tokens and overlap:
            score += 100 * overlap
        if aid and phrase == aid:
            score += 900
        if score <= 0:
            continue
        try:
            relevance = int(element.get("relevance", 0))
        except (TypeError, ValueError):
            relevance = 0
        scored.append((score, relevance, element))
    if not scored:
        return None, "not_found"
    scored.sort(key=lambda item: (-item[0], -item[1]))
    top_score = scored[0][0]
    best = [entry for entry in scored if entry[0] == top_score]
    if len(best) > 1:
        top_relevance = best[0][1]
        best_rel = [entry for entry in best if entry[1] == top_relevance]
        if len(best_rel) > 1:
            return None, "ambiguous"
        return best_rel[0][2], None
    return best[0][2], None


def _wall_clock_ms() -> int:
    return int(time.time() * 1000)


class DesktopActionDialog:
    """Begrenzter Speicher fuer ausstehende, einmalige Aktionsfreigaben.

    - eine offene Freigabe je Session; ein neuer Wunsch invalidert die alte,
    - TTL fail-closed (`now >= expires_at` ist abgelaufen),
    - Bindung an Principal-Bindung und Zielidentitaet,
    - `consume`/`deny` entfernen den Eintrag atomar (Einmalverwendung),
    - kein Persistieren, keine Historie ausser Zaehlern.
    """

    def __init__(
        self,
        *,
        ttl_ms: int = DEFAULT_CONFIRMATION_TTL_MS,
        max_sessions: int = DEFAULT_MAX_SESSIONS,
        clock: Callable[[], int] | None = None,
        id_factory: Callable[[], str] | None = None,
    ) -> None:
        if isinstance(ttl_ms, bool) or not isinstance(ttl_ms, int) or not (
            MIN_CONFIRMATION_TTL_MS <= ttl_ms <= MAX_CONFIRMATION_TTL_MS
        ):
            raise ValueError("desktop_dialog_ttl_invalid")
        if isinstance(max_sessions, bool) or not isinstance(max_sessions, int) or not (
            1 <= max_sessions <= MAX_SESSIONS_LIMIT
        ):
            raise ValueError("desktop_dialog_max_sessions_invalid")
        self._ttl_ms = ttl_ms
        self._max_sessions = max_sessions
        self._clock = clock or _wall_clock_ms
        self._id_factory = id_factory
        self._lock = threading.RLock()
        self._entries: OrderedDict[str, dict[str, Any]] = OrderedDict()
        self._used_ids: OrderedDict[str, None] = OrderedDict()
        self.stats = {
            "created": 0,
            "confirmed": 0,
            "denied": 0,
            "expired": 0,
            "invalidated": 0,
        }

    @property
    def ttl_ms(self) -> int:
        return self._ttl_ms

    def _now(self) -> int:
        return int(self._clock())

    def _new_action_id_locked(self) -> str:
        for _ in range(32):
            candidate = (
                self._id_factory()
                if self._id_factory is not None
                else ACTION_ID_PREFIX + secrets.token_hex(8)
            )
            if candidate and candidate not in self._used_ids:
                self._used_ids[candidate] = None
                while len(self._used_ids) > 512:
                    self._used_ids.popitem(last=False)
                return candidate
        raise RuntimeError("desktop_dialog_id_exhausted")

    def _expire_locked(self, now: int) -> None:
        for key in [k for k, entry in self._entries.items() if now >= entry["expires_at_ms"]]:
            self._entries.pop(key, None)
            self.stats["expired"] += 1

    def _snapshot(self, entry: dict[str, Any]) -> dict[str, Any]:
        return {
            "schema": SCHEMA_DIALOG,
            "action_id": entry["action_id"],
            "status": "pending_confirmation",
            "session_bound": True,
            "action": entry["action"],
            "value": entry["value"],
            "target_identity": copy.deepcopy(entry["target_identity"]),
            "target_fingerprint": entry["target_fingerprint"],
            "description": entry["description"],
            "context_seq": entry["context_seq"],
            "created_at_ms": entry["created_at_ms"],
            "expires_at_ms": entry["expires_at_ms"],
            "ttl_ms": self._ttl_ms,
            "single_use": True,
            "request": copy.deepcopy(entry["request"]),
        }

    def create(
        self,
        session_key: str,
        principal_binding: Any,
        *,
        target: dict[str, Any],
        action: str,
        value: str | None,
        description: str,
        context_seq: int | None = None,
    ) -> dict[str, Any]:
        if not isinstance(session_key, str) or not session_key:
            raise ValueError("desktop_dialog_session_invalid")
        if action not in ("invoke", "set_value"):
            raise ValueError("desktop_dialog_action_invalid")
        if not isinstance(target, dict) or target.get("schema") != SCHEMA_UI_REF:
            raise ValueError("desktop_dialog_target_invalid")
        if not isinstance(description, str) or not description:
            raise ValueError("desktop_dialog_description_invalid")
        now = self._now()
        binding = json.dumps(principal_binding, sort_keys=True, ensure_ascii=False, separators=(",", ":"))
        with self._lock:
            self._expire_locked(now)
            if session_key in self._entries:
                self._entries.pop(session_key, None)
                self.stats["invalidated"] += 1
            while len(self._entries) >= self._max_sessions:
                self._entries.popitem(last=False)
                self.stats["invalidated"] += 1
            action_id = self._new_action_id_locked()
            request = build_action_request(action_id, target, action, value)
            entry = {
                "action_id": action_id,
                "session_key": session_key,
                "principal_binding": binding,
                "target_identity": target_identity(target),
                "target_fingerprint": identity_fingerprint(target),
                "action": action,
                "value": value,
                "description": description,
                "context_seq": context_seq,
                "created_at_ms": now,
                "expires_at_ms": now + self._ttl_ms,
                "request": request,
            }
            self._entries[session_key] = entry
            self.stats["created"] += 1
            return self._snapshot(entry)

    def _binding_matches(self, entry: dict[str, Any], principal_binding: Any) -> bool:
        binding = json.dumps(principal_binding, sort_keys=True, ensure_ascii=False, separators=(",", ":"))
        return binding == entry["principal_binding"]

    def status(
        self, session_key: str, principal_binding: Any
    ) -> tuple[dict[str, Any] | None, str | None]:
        """Prueft eine offene Freigabe, ohne sie zu verbrauchen."""
        now = self._now()
        with self._lock:
            entry = self._entries.get(session_key)
            if entry is not None and now >= entry["expires_at_ms"]:
                self._entries.pop(session_key, None)
                self.stats["expired"] += 1
                return None, "confirmation_expired"
            self._expire_locked(now)
            entry = self._entries.get(session_key)
            if entry is None:
                return None, None
            if not self._binding_matches(entry, principal_binding):
                self._entries.pop(session_key, None)
                self.stats["invalidated"] += 1
                return None, "confirmation_invalid"
            return self._snapshot(entry), None

    def consume(
        self, session_key: str, principal_binding: Any
    ) -> tuple[dict[str, Any] | None, str | None]:
        """Verbraucht eine Freigabe atomar fuer genau eine Ausfuehrung."""
        now = self._now()
        with self._lock:
            entry = self._entries.get(session_key)
            if entry is None:
                self._expire_locked(now)
                return None, "no_pending_action"
            if now >= entry["expires_at_ms"]:
                self._entries.pop(session_key, None)
                self.stats["expired"] += 1
                return None, "confirmation_expired"
            if not self._binding_matches(entry, principal_binding):
                self._entries.pop(session_key, None)
                self.stats["invalidated"] += 1
                return None, "confirmation_invalid"
            self._entries.pop(session_key, None)
            self.stats["confirmed"] += 1
            return self._snapshot(entry), None

    def deny(
        self, session_key: str, principal_binding: Any
    ) -> tuple[dict[str, Any] | None, str | None]:
        """Verbraucht eine Freigabe durch Ablehnung; keine Ausfuehrung."""
        now = self._now()
        with self._lock:
            entry = self._entries.get(session_key)
            if entry is None:
                self._expire_locked(now)
                return None, "no_pending_action"
            if now >= entry["expires_at_ms"]:
                self._entries.pop(session_key, None)
                self.stats["expired"] += 1
                return None, "confirmation_expired"
            if not self._binding_matches(entry, principal_binding):
                self._entries.pop(session_key, None)
                self.stats["invalidated"] += 1
                return None, "confirmation_invalid"
            self._entries.pop(session_key, None)
            self.stats["denied"] += 1
            return self._snapshot(entry), None

    def invalidate(self, session_key: str, reason: str = "invalidated") -> bool:
        with self._lock:
            removed = self._entries.pop(session_key, None) is not None
            if removed:
                self.stats["invalidated"] += 1
            return removed

    def invalidate_all(self, reason: str = "invalidated") -> int:
        with self._lock:
            count = len(self._entries)
            if count:
                self._entries.clear()
                self.stats["invalidated"] += count
            return count

    def active_action_id(self, session_key: str) -> str | None:
        with self._lock:
            self._expire_locked(self._now())
            entry = self._entries.get(session_key)
            return entry["action_id"] if entry is not None else None

    def pending_count(self) -> int:
        with self._lock:
            self._expire_locked(self._now())
            return len(self._entries)
