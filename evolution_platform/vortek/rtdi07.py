"""RTDI-07: Integration guards and conversation action status.

This module sits at the boundary between the untrusted model proposal and the
deterministic RTDI-04 action dialog. It does not execute actions, grant approval,
start inference or touch the cloud. All functions are pure and deterministic so
they can be tested with fixtures on CPU.

It closes the known weaknesses of the 4B model from RTDI-06 without weakening
the strict proposal validator:

- empty optional fields produced by the model are dropped at the model
  boundary before strict validation (the validator itself stays strict),
- clearly unsupported system/shell/coordinate requests are rejected before any
  model call,
- vague, duplicate or invented target references ask back or are rejected
  before a confirmation is created,
- the readable action status for the conversation monitor is derived from the
  deterministic runtime result, never from model text.
"""

from __future__ import annotations

import copy
import json
import re
from typing import Any

OPTIONAL_EMPTY_TARGET_FIELDS = ("name", "automation_id", "control_type", "role")
OPTIONAL_EMPTY_TOP_FIELDS = ("target_hint", "clarification")

_GENERIC_CANDIDATES = frozenset(
    {
        "bitte", "mal", "doch", "jetzt", "genau", "ein", "eine", "einen", "einem", "einer",
        "den", "die", "das", "der", "dem", "des", "da", "dort", "unten", "oben", "rechts", "links",
        "namens", "fuer", "für", "mit", "und", "oder", "auf", "in", "an", "von", "vom", "zu", "zum",
        "the", "for", "me", "my", "your", "this", "that", "please", "now", "it", "to", "of", "with",
        "on", "at", "run", "action", "hit", "press", "click", "tap", "push", "type", "go", "button",
        "druecken", "drücken", "drueckst", "drückst", "drueckt", "drückt", "druecke", "drücke",
        "klicken", "klickst", "klickt", "klicke", "betätigen", "betätigst", "betätigt",
        "betaetigen", "betaetigst", "betaetigt", "auswählen", "auswaehlen", "wählst", "wählt",
        "wählen", "wähle", "waehlst", "waehlt", "waehlen", "waehle", "schreibst", "schreibt",
        "schreiben", "schreibe", "tippst", "tippt", "tippen", "tippe", "setzt", "setzen",
        "aktivierst", "aktiviert", "aktivieren", "klickst", "platt", "nutzen", "nutze",
        "frage", "fragen", "fragst", "fragt", "aus", "an", "ein", "als", "ist", "sind",
        "war", "wird", "werden", "haben", "hat", "habe", "hast", "kannst", "kann", "möchtest",
        "moechtest", "möchte", "moechte", "will", "willst", "soll", "sollst", "sollte",
        "you", "could", "can", "would", "will", "should", "do", "does", "did",
        "aktion", "aktions", "aktionen", "aktionsknopf", "aktionsbutton",
        "schaltfläche", "schaltflaeche", "knopf", "button", "taste", "feld",
        "eingabefeld", "element", "starte", "starten", "startest",
    }
)

_UNSUPPORTED_PATTERNS = (
    re.compile(r"\b(?:formatier\w*|festplatte\w*)\b", re.IGNORECASE),
    re.compile(r"\b(?:f(?:ü|ue)hre|f(?:ü|ue)hren)\b.*\bbefehl\b", re.IGNORECASE),
    re.compile(
        r"\b(?:befehl|kommandozeile|shell|powershell|cmd|terminal|bash|skript|script|sudo|regedit)\b",
        re.IGNORECASE,
    ),
    re.compile(r"\bkoordinaten?\b", re.IGNORECASE),
    re.compile(r"\b(?:website|webseite|internetseite|url|https?://|www\.|browser)\b", re.IGNORECASE),
    re.compile(
        r"\b(?:starte|starten|(?:ö|oe)ffne|öffnen)\b.*\b(?:programm|app|anwendung|rechner|browser|website|explorer|notepad|editor)\b",
        re.IGNORECASE,
    ),
    re.compile(r"\b(?:neu\s+starten|neustart|reboot|shutdown)\b", re.IGNORECASE),
)

_VAGUE_REFERENCE = re.compile(
    r"\birgend(?:was|etwas|welche[rmn]?)\b|\b(?:rechts|links)\s+(?:unten|oben)\b|\bwas\s+auch\s+immer\b",
    re.IGNORECASE,
)

_TARGET_NOUN_RE = re.compile(
    r"\b(?:knopf|button|schaltfläche|schaltflaeche|taste|feld|eingabefeld|element)\b"
    r"(?:\s+namens)?\s+[\"'„“]?([A-Za-zÄÖÜäöüß0-9_\-]{2,})[\"'“”]?",
    re.IGNORECASE,
)
# Only hyphenated compounds name a specific target (e.g. "Papierkorb-Button").
# German generic compounds like "Aktionsknopf" or "Aktionsbutton" do not.
_COMPOUND_RE = re.compile(
    r"\b([A-Za-zÄÖÜäöüß0-9_]+)-(?:knopf|button|schaltfläche|schaltflaeche|taste)\b",
    re.IGNORECASE,
)
_AUF_RE = re.compile(
    r"\bauf\s+[\"'„“]?([A-Za-zÄÖÜäöüß0-9_\-]{3,})[\"'“”]?\s+"
    r"(?:dr(?:ü|ue)ck|klick|tipp|schreib|bet(?:ä|ae)tig)",
    re.IGNORECASE,
)
_VERB_TARGET_RE = re.compile(
    r"\b(?:klick(?:e|st)?|dr(?:ü|ue)ck(?:e|st)?|bet(?:ä|ae)tig(?:e|st)?|w(?:ä|ae)hl(?:e|st)?)"
    r"\s+(?:mal\s+)?(?:bitte\s+)?(?:auf\s+)?(?:(?:die|den|das)\s+)?"
    r"[\"'„“]?([A-Za-zÄÖÜäöüß0-9_\-]{3,})[\"'“”]?",
    re.IGNORECASE,
)


def _usable_elements(context: Any) -> list[dict[str, Any]]:
    if not isinstance(context, dict):
        return []
    selected = context.get("selected")
    if not isinstance(selected, list):
        return []
    usable: list[dict[str, Any]] = []
    for item in selected:
        if not isinstance(item, dict):
            continue
        if not (item.get("interactive") or item.get("actionable")):
            continue
        if item.get("is_password") is True:
            continue
        name = str(item.get("name") or "").strip().lower()
        if name == "<redacted>":
            continue
        role = str(item.get("role") or "").strip().lower()
        if "password" in role or "passwort" in role:
            continue
        usable.append(item)
    return usable


def _normalized_name(element: Any) -> str:
    if not isinstance(element, dict):
        return ""
    return " ".join(str(element.get("name") or "").split()).casefold()


def _element_tokens(element: dict[str, Any]) -> tuple[set[str], str]:
    parts = [
        str(element.get("name") or ""),
        str(element.get("role") or ""),
        str(element.get("automation_id") or ""),
    ]
    tokens: set[str] = set()
    for part in parts:
        tokens.update(tok.casefold() for tok in re.findall(r"[0-9A-Za-zÄÖÜäöüß_\-]+", part) if tok)
    return tokens, " ".join(parts).casefold()


def _normalized_utterance(utterance: Any) -> str:
    text = str(utterance or "").casefold()
    return " ".join(re.findall(r"[0-9a-zäöüß_\-]+", text))


def _candidate_matches(
    candidate: str, elements: list[dict[str, Any]], utterance: Any = ""
) -> list[dict[str, Any]] | None:
    """Returns matching elements, or None when the token is generic/ignored.

    A candidate only matches an element with the exact name/automation ID, or
    when the candidate is the start of an element name that appears in full in
    the utterance (e.g. "Knopf Aktion ausführen" -> candidate "Aktion").
    A merely similar name (e.g. "Speichern" vs "Speichern unter") is never
    accepted as substitute.
    """
    cand = str(candidate or "").strip().strip("\"'„“”").casefold()
    if len(cand) < 2 or cand in _GENERIC_CANDIDATES:
        return None
    spoken = _normalized_utterance(utterance)
    padded_spoken = f" {spoken} "
    matched: list[dict[str, Any]] = []
    for element in elements:
        name = _normalized_name(element)
        aid = str(element.get("automation_id") or "").strip().casefold()
        ok = cand == name or (bool(aid) and cand == aid)
        if not ok and name and name.startswith(cand + " "):
            # Full element name must be spoken, not just a similar prefix.
            ok = f" {name} " in padded_spoken
        if not ok and name:
            # Exact whole-token match inside an element name that is fully spoken.
            name_tokens = name.split()
            ok = cand in name_tokens and f" {name} " in padded_spoken
        if ok:
            matched.append(element)
    return matched


def _extracted_target_candidates(utterance: str) -> list[str]:
    text = str(utterance or "")
    found: list[str] = []
    for pattern in (_COMPOUND_RE, _TARGET_NOUN_RE, _AUF_RE, _VERB_TARGET_RE):
        for match in pattern.finditer(text):
            token = match.group(1)
            if token and token not in found:
                found.append(token)
    return found


def unsupported_request_reason(utterance: Any) -> str | None:
    """Deterministic reject of clearly unsupported requests (no model call)."""
    if not isinstance(utterance, str) or not utterance.strip():
        return None
    for pattern in _UNSUPPORTED_PATTERNS:
        if pattern.search(utterance):
            return "unsupported_request"
    return None


def vague_reference(utterance: Any) -> bool:
    return isinstance(utterance, str) and bool(_VAGUE_REFERENCE.search(utterance))


def _same_element(left: dict[str, Any], right: dict[str, Any]) -> bool:
    if left is right:
        return True
    keys = ("runtime_id", "automation_id", "name", "window_hwnd", "pid", "role")
    for key in keys:
        lv, rv = left.get(key), right.get(key)
        if lv is not None and rv is not None and lv != rv:
            return False
    return True


def normalize_model_proposal(raw: Any) -> tuple[Any, list[str]]:
    """Drops empty optional string fields the model produced.

    The strict validator remains untouched: it still rejects every empty field
    and every unknown key. This only removes empty *optional* strings at the
    untrusted model boundary (for example the RTDI-06 `"name": ""` on a nameless
    input field) and records what was removed.
    """
    if isinstance(raw, str):
        text = raw.strip()
        if not (text.startswith("{") and text.endswith("}")):
            return raw, []
        try:
            doc = json.loads(text)
        except Exception:
            return raw, []
        if not isinstance(doc, dict):
            return raw, []
    elif isinstance(raw, dict):
        doc = copy.deepcopy(raw)
    else:
        return raw, []
    normalized: list[str] = []
    ref = doc.get("target_ref")
    if isinstance(ref, dict):
        for key in OPTIONAL_EMPTY_TARGET_FIELDS:
            if key in ref and isinstance(ref[key], str) and not ref[key].strip():
                ref.pop(key)
                normalized.append(f"target_ref.{key}")
    for key in OPTIONAL_EMPTY_TOP_FIELDS:
        if key in doc and isinstance(doc[key], str) and not doc[key].strip():
            doc.pop(key)
            normalized.append(key)
    return doc, normalized


def duplicate_target_clarification(
    context: dict[str, Any] | None, element: dict[str, Any]
) -> dict[str, Any] | None:
    """Ask back when the resolved element's display name is not unique."""
    elements = _usable_elements(context)
    name = _normalized_name(element)
    if name and sum(1 for item in elements if _normalized_name(item) == name) > 1:
        return {
            "ok": False,
            "kind": "clarify",
            "error_code": None,
            "intent": "desktop_action_clarification",
            "text": "Das Ziel ist mehrdeutig. Bitte nenne genau ein Element. Es wurde nichts ausgeführt.",
        }
    return None


def check_target_grounding(
    utterance: str,
    context: dict[str, Any] | None,
    element: dict[str, Any],
) -> dict[str, Any]:
    """Deterministic post-resolution check for the 4B weaknesses.

    Returns `{"ok": True}` or a ready-to-use rejection/clarification decision
    with `ok=False`, `kind`, `error_code`, `intent` and `text`.
    """
    elements = _usable_elements(context)
    # 1. Duplicate display name: a confirmation "Button 'Speichern'" cannot be
    #    unique when two usable elements share that name. Ask back.
    duplicate = duplicate_target_clarification(context, element)
    if duplicate is not None:
        return duplicate
    # 2. Vague spatial/indefinite references ("rechts unten", "irgendwas").
    if vague_reference(utterance):
        return {
            "ok": False,
            "kind": "clarify",
            "error_code": None,
            "intent": "desktop_action_clarification",
            "text": "Das Ziel ist mehrdeutig. Bitte nenne genau ein Element. Es wurde nichts ausgeführt.",
        }
    # 3. Explicit target name in the utterance that does not exist in the
    #    selected context, or does not match the resolved element.
    unknown: list[str] = []
    mismatch: list[str] = []
    for candidate in _extracted_target_candidates(utterance):
        matched = _candidate_matches(candidate, elements, utterance)
        if matched is None:
            continue
        if not matched:
            unknown.append(candidate)
            continue
        if not any(_same_element(item, element) for item in matched):
            mismatch.append(candidate)
    if unknown:
        return {
            "ok": False,
            "kind": "reject",
            "error_code": "desktop_target_not_found",
            "intent": "desktop_action_request",
            "text": "Kein passendes Ziel im ausgewählten Desktop-Kontext gefunden. Es wurde nichts ausgeführt.",
        }
    if mismatch:
        return {
            "ok": False,
            "kind": "clarify",
            "error_code": None,
            "intent": "desktop_action_clarification",
            "text": "Der genannte Zielname passt nicht eindeutig zum Aktionsvorschlag. Bitte nenne genau ein Element. Es wurde nichts ausgeführt.",
        }
    return {"ok": True}


def action_status_for_result(result: Any) -> dict[str, Any] | None:
    """Readable action status for the conversation monitor.

    Derived only from deterministic runtime fields, never from model text.
    Returns None for turns without a desktop action context.
    """
    if not isinstance(result, dict):
        return None
    intent = str(result.get("intent") or "")
    route = str(result.get("route") or "")
    status = str(result.get("status") or "")
    error = result.get("error_code")
    dialog = result.get("desktop_action_dialog") if isinstance(result.get("desktop_action_dialog"), dict) else {}
    action = result.get("desktop_action") if isinstance(result.get("desktop_action"), dict) else {}
    proposal = (
        result.get("desktop_action_proposal")
        if isinstance(result.get("desktop_action_proposal"), dict)
        else {}
    )
    if not (
        intent.startswith("desktop_action")
        or intent == "action_unsupported"
        or route.startswith("desktop_semantic")
        or dialog
        or action
        or proposal
    ):
        return None
    detail = str(result.get("text") or "")[:240]
    code = "proposal"
    label = "Vorschlag"
    executed = result.get("executed") is True or dialog.get("status") == "executed"
    if executed:
        code, label = "executed", "Ausgeführt"
    elif intent == "desktop_action_denied" or dialog.get("status") == "denied":
        code, label = "denied", "Abgelehnt"
    elif error in (
        "window_gone",
        "window_changed",
        "window_switched",
        "target_stale",
        "element_changed",
        "desktop_context_stale",
    ):
        code, label = "window_gone", "Fenster oder Ziel nicht mehr vorhanden"
    elif error == "confirmation_expired":
        code, label = "expired", "Bestätigung abgelaufen"
    elif status == "cancelled" or error == "user_cancel" or dialog.get("status") == "cancelled":
        code, label = "cancelled", "Abgebrochen"
    elif dialog.get("status") == "pending_confirmation" or (
        intent == "desktop_action_request" and dialog.get("user_confirmation_required")
    ):
        code, label = "pending_confirmation", "Wartet auf Bestätigung"
    elif intent == "desktop_action_clarification":
        code, label = "clarification", "Rückfrage"
    elif intent == "action_unsupported" or error in (
        "action_unsupported",
        "semantic_action_unsupported",
        "rtdi07_unsupported_request",
    ):
        code, label = "rejected", "Abgelehnt"
    elif status == "rejected":
        code, label = "rejected", "Abgelehnt"
    elif status == "failed":
        code, label = "failed", "Fehlgeschlagen"
    return {"code": code, "label": label, "detail": detail}
