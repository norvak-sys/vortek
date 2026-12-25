"""CA04: Cognitive Action Integration (Brain -> Proposal -> Action Engine).

Kontrollierte Kette:
User Intent -> Capability Discovery -> Structured Action Proposal ->
Trusted Execution Boundary -> Policy & Permission -> Handler ->
Grounded Response.

Der Cognitive Core schlaegt ausschliesslich strukturierte Aktionen vor. Er
erhaelt nur zulaessige, verfuegbare Read-only-Faehigkeiten aus dem verifizierten
Manifest/der Registry. Ausfuehrung, Policy, Principal-Pruefung, Audit und
Loop Guard bleiben vollstaendig in der bestehenden Runtime.
"""

from __future__ import annotations

import copy
import hashlib
import json
import re
import secrets
import threading
import unicodedata
from datetime import datetime, timezone
from typing import Any, Protocol

from . import POLICY_VERSION
from .contracts import VORTEK_CONTRACTS_DIR, parse_iso_utc, utc_after
from .core_telemetry import reading_map
from .loop_guard import GuardedActionRunner, LoopGuard, LoopGuardConfig
from .policy import PrincipalContext
from .schema_subset import validate as json_schema_validate

SCHEMA_ACTION_PROPOSAL_V1 = "vortek.action-proposal.v1"
SCHEMA_COGNITIVE_RESPONSE_V1 = "vortek.cognitive-response.v1"

COGNITIVE_INTENTS = (
    "system_status",
    "cpu_load",
    "gpu_load",
    "gpu_temperature",
    "cpu_temperature",
    "vram_free",
    "ram_free",
)

INTENT_LABELS = {
    "system_status": "Systemstatus",
    "cpu_load": "CPU-Auslastung",
    "gpu_load": "GPU-Auslastung",
    "gpu_temperature": "GPU-Temperatur",
    "cpu_temperature": "CPU-Temperatur",
    "vram_free": "freier Grafikspeicher",
    "ram_free": "freier Arbeitsspeicher",
}

# Zentrale Hardware-Bezeichnungen (deutsch/umgangssprachlich).
# Einzige Quelle fuer Fast Path, Folgefrage-Logik und Mehrdeutigkeitspruefung.
GPU_SUBJECT_TERMS = (
    "gpu",
    "grafikkarte",
    "graka",
    "graphikkarte",
    "bildschirmkarte",
    "videokarte",
    "grafikprozessor",
    "grafikchip",
    "grafik",
    "nvidia",
    "nvidia karte",
    "nvidia grafikkarte",
    "geforce",
    "rtx",
    "radeon",
    "amd",
    "amd karte",
    "amd grafikkarte",
)
CPU_SUBJECT_TERMS = ("cpu", "prozessor", "intel", "intel cpu", "intel prozessor")
RAM_SUBJECT_TERMS = ("ram", "arbeitsspeicher", "hauptspeicher")
VRAM_SUBJECT_TERMS = (
    "vram",
    "grafikspeicher",
    "grafik speicher",
    "video speicher",
    "videospeicher",
    "grafikram",
    "grafik ram",
)
AMBIGUOUS_HARDWARE_TERMS = (
    "karte",
    "lüfter",
    "luefter",
    "ding",
    "gerät",
    "geraet",
    "teil",
    "komponente",
    "chip",
    "kühler",
    "kuehler",
    "bauteil",
)


def _terms_text(text: Any) -> str:
    value = unicodedata.normalize("NFC", str(text or "")).lower()
    value = value.replace("-", " ")
    return re.sub(r"\s+", " ", value).strip()


def has_term(text: Any, term: str) -> bool:
    """Wortgrenzen-Treffer; verhindert z.B. 'karte' in 'bildschirmkarte'."""
    haystack = _terms_text(text)
    needle = _terms_text(term)
    if not needle:
        return False
    # Nur linke Wortgrenze erzwingen, damit deutsche Beugungen wie 'Prozessors'
    # oder 'Karten' treffen, 'karte' aber nicht in 'bildschirmkarte' matcht.
    pattern = r"(?<![a-z0-9äöüß])" + re.escape(needle)
    return re.search(pattern, haystack) is not None


def has_any_term(text: Any, terms: tuple[str, ...]) -> bool:
    return any(has_term(text, term) for term in terms)


def detect_hardware_subjects(text: Any) -> set[str]:
    subjects: set[str] = set()
    if has_any_term(text, GPU_SUBJECT_TERMS):
        subjects.add("gpu")
    if has_any_term(text, CPU_SUBJECT_TERMS):
        subjects.add("cpu")
    if has_any_term(text, RAM_SUBJECT_TERMS):
        subjects.add("ram")
    if has_any_term(text, VRAM_SUBJECT_TERMS):
        subjects.add("vram")
    return subjects


def has_ambiguous_hardware_term(text: Any) -> bool:
    return has_any_term(text, AMBIGUOUS_HARDWARE_TERMS)

# A telemetry action answers questions about the current state of this machine. Questions about
# the conversation, about knowledge or about something else stay with the conversation brain,
# even when they contain a technical word.
_NOT_A_STATE_QUERY = re.compile(
    r"\b(?:(?:habe|hab) ich (?:gerade|eben|vorhin|zuletzt)|erwähnt|gesagt|gefragt|genannt|erzählt|"
    r"geschichte|witz|erzähl\w* .*(?:über|von)|erklär\w*|unterschied|empfehl\w*|empfiehl\w*|würdest|kaufen|"
    r"funktioniert|was (?:ist|sind) (?:ein|eine)\b|bestellung)"
)
_ELSEWHERE = re.compile(r"\b(?:heute|morgen|draußen|draussen|wetter)\b")
STATE_WORDS = (
    "temperatur", "warm", "heiß", "heiss", "auslastung", "ausgelastet", "last", "stark", "frei", "freie",
    "belegt", "voll", "wie viel", "wieviel", "übrig", "verfügbar", "verbrauch", "verbraucht", "status", "zustand",
    "werte", "prüfe", "prüf", "überprüfe", "check", "checke", "zeig", "zeige",
)


_ADVICE = re.compile(
    r"^(?:warum|wieso|weshalb|woran|wie kann|wie kriege|wie bekomme|was kann|was soll|was hilft|kann ich|soll ich|"
    r"reicht|lohnt|passt|ist es normal)\b"
)
_STATEMENT = re.compile(r"^(?:mein|meine|meinem|ich habe|ich hab|ich nutze|bei mir|seit)\b")
_PROBE = re.compile(r"\b(?:zeig|zeige|lies|miss|messe|prüf|prüfe|check|checke|sag|welche|welcher|welches|aktuell|live)\b")


def is_hardware_talk(text: Any) -> bool:
    """A statement about one's own device or a request for advice: conversation, not a reading.
    Mirrors ferrum-jarvis `permissions::is_hardware_talk`."""
    value = _terms_text(text)
    if _PROBE.search(value):
        return False
    return bool(_ADVICE.search(value) or (not value.endswith("?") and _STATEMENT.search(value)))


def is_word(text: Any, words: tuple[str, ...]) -> bool:
    haystack = _terms_text(text)
    return any(re.search(r"\b" + re.escape(word) + r"\b", haystack) for word in words)


def is_about_something_else(text: Any, *, has_hardware_subject: bool) -> bool:
    value = _terms_text(text)
    if _NOT_A_STATE_QUERY.search(value) or is_hardware_talk(value):
        return True
    return not has_hardware_subject and _ELSEWHERE.search(value) is not None


def is_bare_subject(text: Any) -> bool:
    """A terse request such as "VRAM?" or "und die GPU"."""
    words = [w for w in _terms_text(text).split() if w not in ("und", "mein", "meine", "der", "die", "das")]
    return len(words) <= 2


PROPOSAL_FIELDS = frozenset(
    {
        "schema",
        "document_type",
        "proposal_id",
        "intent",
        "action_id",
        "action_version",
        "parameters",
        "reason_code",
        "display_summary",
    }
)

GIB = 1073741824.0

_ERROR_TEXTS_DE = {
    "identity_missing": "Die Aktion wurde abgelehnt: Es liegt keine geprüfte Identität vor.",
    "role_unknown": "Die Aktion wurde abgelehnt: Die Rolle ist nicht bekannt.",
    "permission_denied": "Die Aktion wurde abgelehnt: Diese Rolle darf die Abfrage nicht ausführen.",
    "credential_expired": "Die Aktion wurde abgelehnt: Die Berechtigung ist abgelaufen.",
    "credential_revoked": "Die Aktion wurde abgelehnt: Die Berechtigung wurde widerrufen.",
    "invalid_credential": "Die Aktion wurde abgelehnt: Die Berechtigung ist ungültig.",
    "session_mismatch": "Die Aktion wurde abgelehnt: Die Berechtigung passt nicht zur Sitzung.",
    "device_mismatch": "Die Aktion wurde abgelehnt: Die Berechtigung passt nicht zum Gerät.",
    "identity_mismatch": "Die Aktion wurde abgelehnt: Die Identität passt nicht zur Bindung.",
    "trust_zone_denied": "Die Aktion wurde abgelehnt: Die Vertrauenszone ist nicht zulässig.",
    "risk_tier_denied": "Die Aktion wurde abgelehnt: Das Risikoniveau ist nicht zulässig.",
    "action_unknown": "Die Aktion wurde abgelehnt: Die Aktion ist nicht registriert.",
    "action_version_mismatch": "Die Aktion wurde abgelehnt: Die Aktionsversion ist nicht registriert.",
    "invalid_parameters": "Die Aktion wurde abgelehnt: Die Parameter sind nicht zulässig.",
    "invalid_request": "Die Aktion wurde abgelehnt: Die Anfrage ist nicht zulässig.",
    "write_action_disabled": "Die Aktion wurde abgelehnt: Schreibende Aktionen sind deaktiviert.",
    "system_change_disabled": "Die Aktion wurde abgelehnt: Systemänderungen sind deaktiviert.",
    "unknown_effect_denied": "Die Aktion wurde abgelehnt: Die Wirkungsklasse ist nicht zulässig.",
    "action_disabled": "Die Aktion wurde abgelehnt: Die Aktion ist deaktiviert.",
    "handler_not_installed": "Die Aktion wurde abgelehnt: Kein Handler ist installiert.",
    "source_unavailable": "Der Systemstatus ist nicht verfügbar: Die Quelle fehlt.",
    "source_initializing": "Der Systemstatus ist noch nicht verfügbar: Die Quelle startet.",
    "state_unavailable": "Der Systemstatus ist nicht verfügbar: Der Betriebszustand fehlt.",
    "state_stale": "Der Systemstatus ist veraltet und wird nicht als aktuell ausgegeben.",
    "state_invalid": "Der Systemstatus ist ungültig und wird nicht ausgegeben.",
    "sensor_unsupported": "Der angeforderte Sensor wird nicht unterstützt.",
    "adapter_error": "Die Abfrage ist fehlgeschlagen: Der Handler meldet einen Fehler.",
    "adapter_invalid_output": "Die Abfrage ist fehlgeschlagen: Das Ergebnis entspricht nicht dem Vertrag.",
    "action_timeout": "Die Abfrage wurde wegen Zeitüberschreitung abgebrochen. Es liegt kein Ergebnis vor.",
    "time_budget": "Die Abfrage wurde wegen ausgeschöpften Zeitbudgets abgebrochen. Es liegt kein Ergebnis vor.",
    "queue_timeout": "Die Abfrage wurde wegen Zeitüberschreitung in der Warteschlange abgebrochen.",
    "queue_full": "Die Abfrage wurde abgelehnt: Die Ausführungswarteschlange ist voll.",
    "engine_shutdown": "Die Abfrage wurde abgebrochen: Die Action Engine ist beendet.",
    "audit_unavailable": "Die Abfrage wurde abgelehnt: Die Audit-Prüfung ist nicht verfügbar.",
    "audit_write_failed": "Die Abfrage ist fehlgeschlagen: Das Ergebnis konnte nicht auditiert werden.",
    "concurrency_limit_exceeded": "Die Abfrage ist fehlgeschlagen: Die Parallelitätsgrenze ist erreicht.",
    "policy_internal_error": "Die Abfrage wurde abgelehnt: Die Policy-Prüfung ist fehlgeschlagen.",
    "proposal_invalid": "Der Aktionsvorschlag wurde abgelehnt: Der Vorschlag ist nicht streng gültig.",
    "capability_not_available": "Die Aktion wurde abgelehnt: Die Fähigkeit ist nicht verfügbar oder nicht zulässig.",
    "intent_unknown": "Ich konnte diese Anfrage keiner zulässigen Systemabfrage zuordnen. Es wurde keine Aktion ausgeführt.",
    "utterance_invalid": "Die Anfrage ist leer oder ungültig. Es wurde keine Aktion ausgeführt.",
    "time_budget_loop": "Die Abfrage wurde wegen ausgeschöpften Zeitbudgets abgebrochen. Es liegt kein Ergebnis vor.",
    "user_cancel": "Die Abfrage wurde abgebrochen. Es wurde kein Ergebnis geliefert.",
}

_LOOP_STOP_TEXTS_DE = {
    "repeat_limit": "Die Abfrage wurde vom Loop Guard gestoppt: Die Wiederholungsgrenze für dieselbe Aktion ist erreicht (repeat_limit).",
    "no_progress": "Die Abfrage wurde vom Loop Guard gestoppt: Mehrere Schritte ohne Fortschritt (no_progress).",
    "step_limit": "Die Abfrage wurde vom Loop Guard gestoppt: Die maximale Schrittzahl ist erreicht (step_limit).",
    "strategy_limit": "Die Abfrage wurde vom Loop Guard gestoppt: Die Strategiegrenze ist erreicht (strategy_limit).",
    "unsafe_side_effect": "Die Abfrage wurde vom Loop Guard gestoppt: Unsichere Nebenwirkung erkannt.",
    "time_budget": "Die Abfrage wurde wegen ausgeschöpften Zeitbudgets abgebrochen. Es liegt kein Ergebnis vor.",
    "user_cancel": "Die Abfrage wurde abgebrochen. Es wurde kein Ergebnis geliefert.",
}


class BrainPort(Protocol):
    def propose(
        self,
        utterance: str,
        capabilities: list[dict[str, Any]],
        observations: list[dict[str, Any]],
    ) -> dict[str, Any] | None:
        ...


def _now_iso(now: datetime) -> str:
    return now.astimezone(timezone.utc).strftime("%Y-%m-%dT%H:%M:%S.%f")[:-3] + "Z"


def _proposal_schema() -> dict[str, Any]:
    path = VORTEK_CONTRACTS_DIR / "vortek.action-proposal.v1.schema.json"
    return json.loads(path.read_text(encoding="utf-8"))


def validate_action_proposal(doc: Any) -> list[str]:
    """Strenge, fail-closed Validierung eines Brain-Vorschlags."""
    if not isinstance(doc, dict):
        return ["proposal_not_object"]
    if set(doc.keys()) - PROPOSAL_FIELDS:
        return ["proposal_additional_property"]
    if "schema" in doc and isinstance(doc["schema"], str):
        if doc["schema"].startswith("vortek.action-proposal.") and doc["schema"] != SCHEMA_ACTION_PROPOSAL_V1:
            return ["proposal_schema_unsupported"]
    errs = json_schema_validate(doc, _proposal_schema())
    if errs:
        return errs
    if doc.get("intent") not in COGNITIVE_INTENTS:
        return ["proposal_intent_invalid"]
    return []


def discover_capabilities(registry: Any, *, role: str | None = None) -> list[dict[str, Any]]:
    """Liefert dem Brain ausschliesslich zulaessige, verfuegbare Read-only-Faehigkeiten."""
    if registry is None:
        return []
    try:
        views = registry.all_views(role=role)
    except Exception:
        return []
    allowed: list[dict[str, Any]] = []
    for view in views:
        if not isinstance(view, dict):
            continue
        if not (
            view.get("available") is True
            and view.get("declared") is True
            and view.get("compatible") is True
            and view.get("installed_handler") is True
            and view.get("state") == "available"
            and view.get("effect_class") == "read_only"
            and view.get("risk_tier") == 0
        ):
            continue
        action_id = view.get("action_id")
        action_version = view.get("action_version")
        if not isinstance(action_id, str) or not isinstance(action_version, str):
            continue
        allowed.append(
            {
                "capability_id": view.get("capability_id"),
                "version": view.get("version"),
                "action_id": action_id,
                "action_version": action_version,
                "effect_class": "read_only",
                "risk_tier": 0,
                "display_name": INTENT_LABELS.get("system_status", "Systemstatus")
                if action_id == "system.read_status"
                else str(view.get("capability_id")),
            }
        )
    allowed.sort(key=lambda c: (str(c["capability_id"]), str(c["action_version"])))
    return copy.deepcopy(allowed)


def _normalize_utterance(text: str) -> str | None:
    if not isinstance(text, str):
        return None
    if len(text) > 512:
        return None
    if any((ord(ch) < 32 and ch != "\t") for ch in text):
        return None
    normalized = unicodedata.normalize("NFC", text).lower().strip()
    normalized = re.sub(r"[\?!\.,;:]+", " ", normalized)
    normalized = re.sub(r"\s+", " ", normalized).strip()
    return normalized or None


class DeterministicGermanBrain:
    """Deterministischer, offline-faehiger Intent-/Proposal-Pfad.

    Kein LLM, keine Tool-Erfindung, keine Credentials. Erhaelt nur die von der
    Registry gelieferten zulaessigen Faehigkeiten.
    """

    INTENT_RULES: tuple[tuple[str, tuple[str, ...], tuple[str, ...]], ...] = (
        ("cpu_temperature", CPU_SUBJECT_TERMS, ("temperatur", "warm", "heiß", "heiss")),
        ("gpu_temperature", GPU_SUBJECT_TERMS, ("temperatur", "warm", "heiß", "heiss")),
        ("vram_free", VRAM_SUBJECT_TERMS, ()),
        ("ram_free", RAM_SUBJECT_TERMS, ()),
        ("gpu_load", GPU_SUBJECT_TERMS, ("ausgelastet", "auslastung", "last", "stark")),
        ("cpu_load", CPU_SUBJECT_TERMS + ("pc", "rechner"), ("ausgelastet", "auslastung", "last", "stark")),
        ("system_status", ("systemstatus", "system status", "status", "systemzustand", "zustand"), ()),
    )

    def classify(self, utterance: str) -> str | None:
        text = _normalize_utterance(utterance)
        if text is None:
            return None
        if is_about_something_else(text, has_hardware_subject=bool(detect_hardware_subjects(text))):
            return None
        for intent, subjects, operators in self.INTENT_RULES:
            if not has_any_term(text, subjects):
                continue
            if operators and not has_any_term(text, operators):
                continue
            if intent in ("vram_free", "ram_free") and not (is_word(text, STATE_WORDS) or is_bare_subject(text)):
                continue
            # "Status" of an order or a project is not the status of this machine.
            if intent == "system_status" and not (
                is_word(text, ("systemstatus", "system status", "systemzustand", "system", "pc", "rechner", "computer", "hardware"))
                or len(text.split()) <= 4
            ):
                continue
            if intent == "system_status" and any(
                token in text for token in ("temperatur", "warm", "heiß", "heiss", "ausgelastet", "auslastung")
            ):
                continue
            return intent
        return None

    def propose(
        self,
        utterance: str,
        capabilities: list[dict[str, Any]],
        observations: list[dict[str, Any]],
    ) -> dict[str, Any] | None:
        if observations:
            return None
        intent = self.classify(utterance)
        if intent is None:
            return None
        target = next(
            (
                cap
                for cap in capabilities
                if cap.get("action_id") == "system.read_status"
                and cap.get("action_version") == "0.1.0"
                and cap.get("effect_class") == "read_only"
            ),
            None,
        )
        if target is None:
            return None
        proposal_id = "prp_" + hashlib.sha256(
            (intent + "|" + utterance.strip()).encode("utf-8")
        ).hexdigest()[:16]
        return {
            "schema": SCHEMA_ACTION_PROPOSAL_V1,
            "document_type": "action_proposal",
            "proposal_id": proposal_id,
            "intent": intent,
            "action_id": target["action_id"],
            "action_version": target["action_version"],
            "parameters": {},
            "reason_code": "german_intent_match",
            "display_summary": f"Systemabfrage: {INTENT_LABELS[intent]}",
        }


def _fmt_num(value: float | int, decimals: int | None = None) -> str:
    if decimals is not None:
        text = f"{float(value):.{decimals}f}"
    else:
        text = str(value)
    return text.replace(".", ",")


def _fmt_age(age_ms: Any) -> str:
    if isinstance(age_ms, int) and not isinstance(age_ms, bool) and age_ms >= 0:
        return f"{age_ms} ms"
    return "unbekannt"


def _provenance(reading: dict[str, Any] | None, telemetry: dict[str, Any] | None) -> str:
    telemetry_source = telemetry.get("source") if isinstance(telemetry, dict) and telemetry.get("source") else None
    reading_source = reading.get("source") if isinstance(reading, dict) and reading.get("source") else None
    source = telemetry_source or reading_source or "unbekannt"
    age = reading.get("age_ms") if isinstance(reading, dict) else (
        telemetry.get("age_ms") if isinstance(telemetry, dict) else None
    )
    captured = reading.get("captured_at_utc") if isinstance(reading, dict) else (
        telemetry.get("captured_at_utc") if isinstance(telemetry, dict) else None
    )
    parts = [f"Quelle: {source}"]
    if reading_source and reading_source != telemetry_source:
        parts.append(f"Sensorquelle: {reading_source}")
    parts.append(f"Alter: {_fmt_age(age)}")
    if isinstance(captured, str) and captured:
        parts.append(f"erfasst: {captured}")
    return ", ".join(parts)


def _state_text_de(reading: dict[str, Any], telemetry: dict[str, Any] | None) -> str:
    state = reading.get("state")
    prov = _provenance(reading, telemetry)
    if state == "available":
        return ""
    if state == "stale":
        return f"veraltet ({prov})"
    if state == "missing":
        return f"nicht verfügbar: Sensorwert fehlt ({prov})"
    if state == "unsupported":
        return f"nicht unterstützt ({prov})"
    if state == "invalid":
        return f"ungültig ({prov})"
    return f"nicht verfügbar ({prov})"


class GroundedResponseFormatter:
    """Deterministische, deutschsprachige Antwortformatierung aus echten Ergebnissen."""

    def format_failure(self, action_result: dict[str, Any] | None, error_code: str | None = None) -> dict[str, Any]:
        if isinstance(action_result, dict):
            status = action_result.get("status")
            err = action_result.get("error") if isinstance(action_result.get("error"), dict) else {}
            code = error_code or str(err.get("code") or "adapter_error")
        else:
            status = "rejected"
            code = error_code or "proposal_invalid"
        if status == "timed_out" or code in ("action_timeout", "time_budget"):
            final_status = "cancelled"
        elif status in ("denied", "rejected"):
            final_status = "rejected"
        elif status == "cancelled":
            final_status = "cancelled"
        else:
            final_status = "failed"
        text = _ERROR_TEXTS_DE.get(code, "Die Abfrage ist fehlgeschlagen. Es liegt kein Ergebnis vor.")
        return {
            "status": final_status,
            "text": text,
            "grounded": True,
            "grounding": {
                "kind": "action_error",
                "error_code": code,
                "action_status": status,
                "performed": False,
            },
        }

    def format_loop_stop(self, stop_reason: str | None) -> dict[str, Any]:
        reason = stop_reason or "no_progress"
        text = _LOOP_STOP_TEXTS_DE.get(
            reason, "Die Abfrage wurde vom Loop Guard abgebrochen. Es liegt kein Ergebnis vor."
        )
        status = "cancelled" if reason in ("time_budget", "user_cancel") else "failed"
        code = reason if reason in ("time_budget", "user_cancel") else f"loop_guard_{reason}"
        return {
            "status": status,
            "text": text,
            "grounded": True,
            "grounding": {
                "kind": "loop_guard_stop",
                "stop_reason": reason,
                "error_code": code,
                "performed": False,
            },
        }

    def format_success(self, intent: str, action_result: dict[str, Any]) -> dict[str, Any]:
        payload = action_result.get("result") if isinstance(action_result.get("result"), dict) else {}
        telemetry = payload.get("telemetry") if isinstance(payload.get("telemetry"), dict) else None
        readings = reading_map(telemetry)
        unavailable_text = self._telemetry_unavailable(telemetry)
        metrics: dict[str, Any] = {}
        grounded = True

        if intent == "cpu_temperature":
            if telemetry is None or telemetry.get("available") is not True:
                text = unavailable_text
            else:
                unsupported = next(
                    (
                        u
                        for u in telemetry.get("unsupported") or []
                        if isinstance(u, dict) and u.get("metric") == "cpu.temp"
                    ),
                    {"metric": "cpu.temp", "state": "unsupported", "source": "core/src/data.rs"},
                )
                text = (
                    "Die CPU-Temperatur ist nicht unterstützt: Der Core-Vertrag stellt keinen "
                    f"CPU-Temperatursensor bereit (Status: {unsupported.get('state', 'unsupported')}, "
                    f"Quelle: {unsupported.get('source', 'core/src/data.rs')})."
                )
                metrics["cpu.temperature"] = {
                    "value": None,
                    "state": "unsupported",
                    "source": unsupported.get("source", "core/src/data.rs"),
                }
            return {
                "status": "completed",
                "text": text,
                "grounded": grounded,
                "grounding": {
                    "kind": "telemetry_unsupported",
                    "intent": intent,
                    "source": telemetry.get("source") if telemetry else None,
                    "metrics": metrics,
                },
            }

        if telemetry is None:
            if intent == "system_status":
                text = self._status_text(payload) + " " + unavailable_text
                return self._completed(intent, text, telemetry, metrics)
            return self._completed(intent, unavailable_text, telemetry, metrics)

        if telemetry.get("available") is not True:
            return self._completed(intent, unavailable_text, telemetry, metrics)

        if intent == "system_status":
            parts = [self._status_text(payload)]
            summaries = [
                ("cpu.load", "CPU-Auslastung", "percent", 1),
                ("ram.used", "RAM", "memory", None),
                ("vram.used", "VRAM", "memory", None),
                ("gpu.temp", "GPU-Temperatur", "celsius", 1),
                ("cpu.temp", "CPU-Temperatur", "unsupported", None),
            ]
            for metric, label, kind, decimals in summaries:
                if kind == "unsupported":
                    parts.append(
                        "CPU-Temperatur: nicht unterstützt (Sensor nicht im Core-Vertrag)."
                    )
                    metrics["cpu.temperature"] = {"value": None, "state": "unsupported"}
                    continue
                if kind == "memory":
                    total_metric = "ram.total" if metric.startswith("ram.") else "vram.total"
                    text_part, memory_metrics = self._memory_usage(
                        label, readings.get(metric), readings.get(total_metric), telemetry, free=False
                    )
                    parts.append(text_part)
                    metrics.update(memory_metrics)
                    continue
                reading = readings.get(metric)
                parts.append(
                    f"{label}: " + self._single_reading(label, metric, reading, telemetry, kind, decimals)
                )
                if isinstance(reading, dict):
                    metrics[metric] = self._metric_copy(reading)
            text = " ".join(p for p in parts if p)
            return self._completed(intent, text, telemetry, metrics)

        if intent == "cpu_load":
            reading = readings.get("cpu.load")
            text = "CPU-Auslastung: " + self._single_reading(
                "CPU-Auslastung", "cpu.load", reading, telemetry, "percent", 1
            )
            if isinstance(reading, dict):
                metrics["cpu.load"] = self._metric_copy(reading)
            return self._completed(intent, text, telemetry, metrics)

        if intent == "gpu_load":
            reading = readings.get("gpu.load")
            text = "GPU-Auslastung: " + self._single_reading(
                "GPU-Auslastung", "gpu.load", reading, telemetry, "percent", 1
            )
            if isinstance(reading, dict):
                metrics["gpu.load"] = self._metric_copy(reading)
            return self._completed(intent, text, telemetry, metrics)

        if intent == "gpu_temperature":
            reading = readings.get("gpu.temp")
            text = "GPU-Temperatur: " + self._single_reading(
                "GPU-Temperatur", "gpu.temp", reading, telemetry, "celsius", 1
            )
            if isinstance(reading, dict):
                metrics["gpu.temp"] = self._metric_copy(reading)
            return self._completed(intent, text, telemetry, metrics)

        if intent in ("vram_free", "ram_free"):
            prefix = "vram" if intent == "vram_free" else "ram"
            label = "Grafikspeicher (VRAM)" if intent == "vram_free" else "Arbeitsspeicher (RAM)"
            text, memory_metrics = self._memory_usage(
                label,
                readings.get(f"{prefix}.used"),
                readings.get(f"{prefix}.total"),
                telemetry,
                free=True,
            )
            metrics.update(memory_metrics)
            return self._completed(intent, text, telemetry, metrics)

        text = "Die angeforderte Systemabfrage ist nicht unterstützt. Es wurde kein Messwert ausgegeben."
        return self._completed(intent, text, telemetry, metrics)

    def _completed(
        self,
        intent: str,
        text: str,
        telemetry: dict[str, Any] | None,
        metrics: dict[str, Any],
    ) -> dict[str, Any]:
        return {
            "status": "completed",
            "text": text[:1200],
            "grounded": True,
            "grounding": {
                "kind": "action_result",
                "intent": intent,
                "source": telemetry.get("source") if isinstance(telemetry, dict) else None,
                "captured_at_utc": telemetry.get("captured_at_utc") if isinstance(telemetry, dict) else None,
                "age_ms": telemetry.get("age_ms") if isinstance(telemetry, dict) else None,
                "stale": telemetry.get("stale") if isinstance(telemetry, dict) else None,
                "metrics": metrics,
            },
        }

    def _metric_copy(self, reading: dict[str, Any]) -> dict[str, Any]:
        return {
            "value": reading.get("value"),
            "unit": reading.get("unit"),
            "state": reading.get("state"),
            "source": reading.get("source"),
            "captured_at_utc": reading.get("captured_at_utc"),
            "age_ms": reading.get("age_ms"),
            "reason": reading.get("reason"),
        }

    def _telemetry_unavailable(self, telemetry: dict[str, Any] | None) -> str:
        if telemetry is None:
            return "Core-Telemetrie ist nicht verfügbar: Es liegt kein autorisierter Core-Snapshot vor. Es werden keine Messwerte ausgegeben."
        reason = telemetry.get("reason") or "core_telemetry_unavailable"
        return (
            "Core-Telemetrie ist nicht verfügbar "
            f"(Grund: {reason}). Es werden keine Messwerte ausgegeben."
        )

    def _status_text(self, payload: dict[str, Any]) -> str:
        state = payload.get("operating_state") if isinstance(payload.get("operating_state"), dict) else {}
        power = state.get("power_profile", "unbekannt")
        connectivity = state.get("connectivity_mode", "unbekannt")
        gaming = state.get("gaming_detected")
        gaming_text = "ja" if gaming is True else ("nein" if gaming is False else "unbekannt")
        return (
            f"Systemstatus: Betriebsmodus {power}, Konnektivität {connectivity}, "
            f"Gaming erkannt: {gaming_text}."
        )

    def _single_reading(
        self,
        label: str,
        metric: str,
        reading: dict[str, Any] | None,
        telemetry: dict[str, Any] | None,
        kind: str,
        decimals: int | None,
    ) -> str:
        if not isinstance(reading, dict):
            return "nicht verfügbar: Sensorwert fehlt."
        if reading.get("state") != "available":
            return _state_text_de(reading, telemetry) + "."
        value = reading.get("value")
        prov = _provenance(reading, telemetry)
        if kind == "percent":
            return f"{_fmt_num(value, decimals)} % ({prov})."
        if kind == "celsius":
            return f"{_fmt_num(value, decimals)} °C ({prov})."
        if kind == "watt":
            return f"{_fmt_num(value, decimals)} W ({prov})."
        return f"{value} ({prov})."

    def _memory_usage(
        self,
        label: str,
        used: dict[str, Any] | None,
        total: dict[str, Any] | None,
        telemetry: dict[str, Any] | None,
        *,
        free: bool,
    ) -> tuple[str, dict[str, Any]]:
        metrics: dict[str, Any] = {}
        if not isinstance(used, dict) or not isinstance(total, dict):
            return f"{label}: nicht verfügbar: Sensorwert fehlt.", metrics
        metrics["used"] = self._metric_copy(used)
        metrics["total"] = self._metric_copy(total)
        if used.get("state") != "available":
            return f"{label}: {used.get('label', label)} {_state_text_de(used, telemetry)}.", metrics
        if total.get("state") != "available":
            return f"{label}: Gesamtgröße {_state_text_de(total, telemetry)}.", metrics
        used_bytes = used.get("value")
        total_bytes = total.get("value")
        if (
            not isinstance(used_bytes, (int, float))
            or isinstance(used_bytes, bool)
            or not isinstance(total_bytes, (int, float))
            or isinstance(total_bytes, bool)
            or total_bytes <= 0
            or used_bytes < 0
            or used_bytes > total_bytes
        ):
            return f"{label}: ungültige Speicherwerte; es wird kein Wert ausgegeben.", metrics
        prov = _provenance(total, telemetry)
        if free:
            free_bytes = float(total_bytes) - float(used_bytes)
            prefix = "vram" if "VRAM" in label else "ram"
            formula = f"{prefix}.total - {prefix}.used"
            metrics["free_bytes"] = free_bytes
            metrics["derived"] = True
            metrics["origin"] = "calculated"
            metrics["formula"] = formula
            return (
                f"{label}: {_fmt_num(free_bytes / GIB, 2)} GiB frei "
                f"(berechnet aus {prefix}.total - {prefix}.used; "
                f"belegt: {_fmt_num(float(used_bytes) / GIB, 2)} GiB, "
                f"gesamt: {_fmt_num(float(total_bytes) / GIB, 2)} GiB; {prov})."
            ), metrics
        pct = (float(used_bytes) / float(total_bytes)) * 100.0
        return (
            f"{label}: {_fmt_num(float(used_bytes) / GIB, 2)} von "
            f"{_fmt_num(float(total_bytes) / GIB, 2)} GiB belegt "
            f"({_fmt_num(pct, 1)} %; {prov})."
        ), metrics


class ConversationController:
    """CA04: verdrahtet Brain-Vorschlaege mit bestehendem Loop Guard + Engine."""

    def __init__(
        self,
        *,
        engine: Any,
        registry: Any,
        brain: BrainPort | None = None,
        activity_sink: Any | None = None,
        formatter: GroundedResponseFormatter | None = None,
        clock: Any | None = None,
        max_time_ms: int = 30000,
    ) -> None:
        if not isinstance(max_time_ms, int) or isinstance(max_time_ms, bool) or not (1 <= max_time_ms <= 30000):
            raise ValueError("controller_max_time_ms_invalid")
        self._engine = engine
        self._registry = registry
        self._brain = brain or DeterministicGermanBrain()
        self._activity = activity_sink
        self._formatter = formatter or GroundedResponseFormatter()
        self._clock = clock or (lambda: datetime.now(timezone.utc))
        self._max_time_ms = max_time_ms

    def _actor(self, principal: Any) -> dict[str, Any]:
        actor: dict[str, Any] = {"component": "cognitive-controller"}
        if isinstance(principal, PrincipalContext):
            if isinstance(principal.session_id, str) and re.fullmatch(r"ses_[0-9a-f]{8,32}", principal.session_id):
                actor["session_id"] = principal.session_id
            if isinstance(principal.device_id, str) and principal.device_id and len(principal.device_id) <= 80:
                actor["device_id"] = principal.device_id
            if principal.principal_id and re.fullmatch(r"[a-z][a-z0-9_.-]{1,63}", principal.principal_id):
                actor["principal_id"] = principal.principal_id
            if principal.role and re.fullmatch(r"[a-z][a-z0-9_]{2,31}", principal.role):
                actor["role"] = principal.role
        else:
            actor["role"] = "anonymous"
        return actor

    def _emit(
        self,
        *,
        activity_id: str,
        request_id: str,
        event_type: str,
        trace: dict[str, str],
        principal: Any,
        action_id: str,
        action_version: str,
        state: str,
        summary: str,
        result_summary: str | None = None,
        error_code: str | None = None,
        progress: dict[str, Any] | None = None,
    ) -> dict[str, Any] | None:
        if self._activity is None:
            return None
        try:
            return self._activity.emit(
                activity_id=activity_id,
                request_id=request_id,
                event_type=event_type,
                trace=trace,
                actor=self._actor(principal),
                action={
                    "action_id": action_id,
                    "action_version": action_version,
                    "state": state,
                },
                summary=summary,
                result_summary=result_summary,
                error_code=error_code,
                progress=progress,
            )
        except Exception:
            # Activity ist ein UI-/Diagnose-Strom, kein Audit-Ersatz; ein
            # Darstellungsfehler darf die Policy-/Audit-Grenze nicht umgehen.
            return None

    def _trace(self, principal: Any) -> dict[str, str]:
        tid = "tr_" + secrets.token_hex(8)
        span = "sp_" + secrets.token_hex(4)
        return {
            "trace_id": tid,
            "span_id": span,
            "correlation_id": "cor_" + tid[3:],
        }

    def _request_doc(
        self,
        principal: Any,
        proposal: dict[str, Any],
        *,
        request_id: str,
        trace: dict[str, str],
        now: datetime,
    ) -> dict[str, Any]:
        session_id = "ses_" + "0" * 16
        device_id = "unknown-device"
        if isinstance(principal, PrincipalContext):
            if isinstance(principal.session_id, str) and re.fullmatch(r"ses_[0-9a-f]{8,32}", principal.session_id):
                session_id = principal.session_id
            if isinstance(principal.device_id, str) and 1 <= len(principal.device_id) <= 80:
                device_id = principal.device_id
        return {
            "schema": "vortek.action.v1",
            "document_type": "action_request",
            "request_id": request_id,
            "trace": {
                "trace_id": trace["trace_id"],
                "span_id": trace["span_id"],
                "correlation_id": trace["correlation_id"],
                "session_id": session_id,
                "device_id": device_id,
                "cascade_depth": 0,
            },
            "action_id": proposal["action_id"],
            "action_version": proposal["action_version"],
            "parameters": {},
            "requester": {
                "actor": "cognitive-core",
                "component": "cognitive-core",
                "device_id": device_id,
            },
            "created_at_utc": _now_iso(now),
        }

    def _result(
        self,
        *,
        intent: str | None,
        formatted: dict[str, Any],
        action_result: dict[str, Any] | None,
        loop_guard: dict[str, Any] | None,
        events: list[dict[str, Any]],
        executed: bool,
        error_code: str | None = None,
    ) -> dict[str, Any]:
        doc: dict[str, Any] = {
            "schema": SCHEMA_COGNITIVE_RESPONSE_V1,
            "status": formatted["status"],
            "intent": intent,
            "text": formatted["text"],
            "grounded": bool(formatted.get("grounded")),
            "grounding": copy.deepcopy(formatted.get("grounding") or {}),
            "executed": bool(executed),
            "action_result": copy.deepcopy(action_result),
            "loop_guard": copy.deepcopy(loop_guard),
            "activity_events": copy.deepcopy(events),
        }
        if error_code:
            doc["error_code"] = error_code
        if isinstance(formatted.get("grounding"), dict) and formatted["grounding"].get("error_code"):
            doc["error_code"] = formatted["grounding"]["error_code"]
        return doc

    def run_turn(
        self,
        principal: Any,
        utterance: str,
        *,
        cancel_event: threading.Event | None = None,
        turn_id: str | None = None,
        on_activity_event: Any | None = None,
    ) -> dict[str, Any]:
        now = self._clock()
        activity_id = "act_" + secrets.token_hex(8)
        request_id = "req_" + secrets.token_hex(8)
        trace = self._trace(principal)
        events: list[dict[str, Any]] = []

        def emit(event_type: str, action_id: str, version: str, state: str, summary: str, **kwargs: Any) -> None:
            ev = self._emit(
                activity_id=activity_id,
                request_id=request_id,
                event_type=event_type,
                trace=trace,
                principal=principal,
                action_id=action_id,
                action_version=version,
                state=state,
                summary=summary,
                **kwargs,
            )
            if ev is not None:
                events.append(ev)
                if on_activity_event is not None:
                    try:
                        on_activity_event(copy.deepcopy(ev))
                    except Exception:
                        pass

        def cancelled() -> bool:
            return isinstance(cancel_event, threading.Event) and cancel_event.is_set()

        if not isinstance(utterance, str) or not utterance.strip() or len(utterance) > 512:
            emit("cognitive.understanding", "cognitive.intent", "0.1.0", "rejected", "Anfrage ungueltig.")
            emit("cognitive.rejected", "cognitive.intent", "0.1.0", "rejected", "Anfrage ungueltig.", error_code="utterance_invalid")
            return self._result(
                intent=None,
                formatted=self._formatter.format_failure(None, "utterance_invalid"),
                action_result=None,
                loop_guard=None,
                events=events,
                executed=False,
            )

        emit("cognitive.understanding", "cognitive.intent", "0.1.0", "proposed", "Anfrage wird verstanden.")
        role = principal.role if isinstance(principal, PrincipalContext) else None
        capabilities = discover_capabilities(self._registry, role=role)
        emit(
            "cognitive.planning",
            "cognitive.intent",
            "0.1.0",
            "proposed",
            f"Zulaessige Faehigkeiten ermittelt: {len(capabilities)}.",
        )

        guard = LoopGuard(
            activity_id=activity_id,
            trace_id=trace["trace_id"],
            policy_version=POLICY_VERSION,
            config=LoopGuardConfig(
                max_steps=12,
                max_no_progress=3,
                max_retries=2,
                max_time_ms=self._max_time_ms,
            ),
            clock=self._clock,
            goal_check=lambda obs: bool(obs.get("success")),
        )
        runner = GuardedActionRunner(self._engine, guard)
        observations: list[dict[str, Any]] = []
        last_action_result: dict[str, Any] | None = None
        last_intent: str | None = None
        last_proposal: dict[str, Any] | None = None
        executed_any = False
        capabilities_by_key = {
            (c["action_id"], c["action_version"]): c for c in capabilities
        }

        while True:
            if cancelled():
                guard.cancel()
                emit("cognitive.cancelled", *self._proposal_action(last_proposal), "cancelled", "Abbruch durch Benutzer.", error_code="user_cancel")
                snap = guard.snapshot()
                return self._result(
                    intent=last_intent,
                    formatted=self._formatter.format_loop_stop("user_cancel"),
                    action_result=last_action_result,
                    loop_guard=snap,
                    events=events,
                    executed=executed_any,
                )

            try:
                proposal = self._brain.propose(utterance, copy.deepcopy(capabilities), copy.deepcopy(observations))
            except Exception:
                emit("cognitive.rejected", "cognitive.intent", "0.1.0", "rejected", "Brain-Vorschlag fehlgeschlagen.", error_code="proposal_invalid")
                return self._result(
                    intent=last_intent,
                    formatted=self._formatter.format_failure(None, "proposal_invalid"),
                    action_result=last_action_result,
                    loop_guard=guard.snapshot(),
                    events=events,
                    executed=executed_any,
                )

            if proposal is None:
                if not observations:
                    no_cap_code = "capability_not_available" if not capabilities else "intent_unknown"
                    emit(
                        "cognitive.rejected",
                        "cognitive.intent",
                        "0.1.0",
                        "rejected",
                        "Keine zulaessige Faehigkeit oder kein gueltiger Intent.",
                        error_code=no_cap_code,
                    )
                    return self._result(
                        intent=last_intent,
                        formatted=self._formatter.format_failure(None, no_cap_code),
                        action_result=None,
                        loop_guard=guard.snapshot(),
                        events=events,
                        executed=False,
                        error_code=no_cap_code,
                    )
                if last_action_result is not None and last_action_result.get("status") == "succeeded" and last_intent:
                    formatted = self._formatter.format_success(last_intent, last_action_result)
                    emit(
                        "cognitive.completed",
                        last_proposal["action_id"] if last_proposal else "cognitive.intent",
                        last_proposal["action_version"] if last_proposal else "0.1.0",
                        "succeeded",
                        "Antwort aus geprueftem Aktionsergebnis erstellt.",
                        result_summary="Status: completed.",
                    )
                    return self._result(
                        intent=last_intent,
                        formatted=formatted,
                        action_result=last_action_result,
                        loop_guard=guard.snapshot(),
                        events=events,
                        executed=executed_any,
                    )
                formatted = self._formatter.format_failure(last_action_result)
                final_event = self._final_event(formatted["status"], last_proposal)
                emit(final_event[0], final_event[1], final_event[2], final_event[3], "Aktion ohne Erfolg beendet.", error_code=formatted.get("grounding", {}).get("error_code"))
                return self._result(
                    intent=last_intent,
                    formatted=formatted,
                    action_result=last_action_result,
                    loop_guard=guard.snapshot(),
                    events=events,
                    executed=executed_any,
                )

            errs = validate_action_proposal(proposal)
            if errs:
                emit(
                    "cognitive.rejected",
                    "cognitive.intent",
                    "0.1.0",
                    "rejected",
                    "Aktionsvorschlag abgelehnt: nicht streng gueltig.",
                    error_code="proposal_invalid",
                )
                return self._result(
                    intent=last_intent,
                    formatted=self._formatter.format_failure(None, "proposal_invalid"),
                    action_result=last_action_result,
                    loop_guard=guard.snapshot(),
                    events=events,
                    executed=executed_any,
                    error_code="proposal_invalid",
                )

            intent = proposal["intent"]
            last_intent = intent
            action_key = (proposal["action_id"], proposal["action_version"])
            if action_key not in capabilities_by_key:
                emit(
                    "cognitive.rejected",
                    proposal["action_id"],
                    proposal["action_version"],
                    "denied",
                    "Aktion abgelehnt: Faehigkeit nicht zulaessig oder nicht verfuegbar.",
                    error_code="capability_not_available",
                )
                return self._result(
                    intent=intent,
                    formatted=self._formatter.format_failure(None, "capability_not_available"),
                    action_result=last_action_result,
                    loop_guard=guard.snapshot(),
                    events=events,
                    executed=executed_any,
                    error_code="capability_not_available",
                )

            last_proposal = proposal
            emit(
                "cognitive.action_proposed",
                proposal["action_id"],
                proposal["action_version"],
                "proposed",
                f"Strukturierter Aktionsvorschlag: {INTENT_LABELS[intent]}.",
            )
            request_doc = self._request_doc(
                principal, proposal, request_id=request_id, trace=trace, now=self._clock()
            )
            from .contracts import canonical_sha256

            action_sig = "|".join(
                [
                    proposal["action_id"],
                    proposal["action_version"],
                    canonical_sha256(proposal["parameters"]),
                ]
            )
            if cancelled():
                guard.cancel()
                emit("cognitive.cancelled", proposal["action_id"], proposal["action_version"], "cancelled", "Abbruch durch Benutzer.", error_code="user_cancel")
                return self._result(
                    intent=intent,
                    formatted=self._formatter.format_loop_stop("user_cancel"),
                    action_result=last_action_result,
                    loop_guard=guard.snapshot(),
                    events=events,
                    executed=executed_any,
                )

            # Vorpruefung des Loop Guards: kein "Executing"-Ereignis und kein
            # Handlerstart, wenn Budget, Schritt- oder Retry-Limit erreicht ist.
            if not guard.can_start_step(action_signature=action_sig):
                snap = guard.snapshot()
                reason = snap.get("stop_reason") or "no_progress"
                formatted = self._formatter.format_loop_stop(reason)
                ev_name, ev_state = ("cognitive.cancelled", "cancelled") if formatted["status"] == "cancelled" else ("cognitive.failed", "failed")
                emit(
                    ev_name,
                    proposal["action_id"],
                    proposal["action_version"],
                    ev_state,
                    f"Loop Guard Abbruch: {reason}.",
                    error_code=formatted["grounding"].get("error_code"),
                )
                return self._result(
                    intent=intent,
                    formatted=formatted,
                    action_result=last_action_result,
                    loop_guard=snap,
                    events=events,
                    executed=executed_any,
                )

            emit(
                "cognitive.permission_check",
                proposal["action_id"],
                proposal["action_version"],
                "policy_pending",
                "Berechtigungs- und Policy-Pruefung angefordert.",
            )
            if cancelled():
                guard.cancel()
                emit("cognitive.cancelled", proposal["action_id"], proposal["action_version"], "cancelled", "Abbruch durch Benutzer.", error_code="user_cancel")
                return self._result(
                    intent=intent,
                    formatted=self._formatter.format_loop_stop("user_cancel"),
                    action_result=last_action_result,
                    loop_guard=guard.snapshot(),
                    events=events,
                    executed=executed_any,
                )
            handler_started = False

            def _on_handler_start() -> None:
                nonlocal handler_started, executed_any
                handler_started = True
                executed_any = True
                # Wird ausschliesslich aus dem autoritativen Engine-Ereignis
                # action.started unmittelbar vor dem Handlerstart ausgeloest.
                emit(
                    "cognitive.executing",
                    proposal["action_id"],
                    proposal["action_version"],
                    "running",
                    "Handler wurde gestartet.",
                )

            step = runner.run_step(
                principal,
                request_doc,
                activity_id=activity_id,
                on_handler_start=_on_handler_start,
                cancel_event=cancel_event,
            )
            action_result = step.get("action_result")
            if action_result is None:
                snap = step.get("loop_guard") or guard.snapshot()
                reason = snap.get("stop_reason") or "no_progress"
                formatted = self._formatter.format_loop_stop(reason)
                ev_name, ev_state = ("cognitive.cancelled", "cancelled") if formatted["status"] == "cancelled" else ("cognitive.failed", "failed")
                emit(
                    ev_name,
                    proposal["action_id"],
                    proposal["action_version"],
                    ev_state,
                    f"Loop Guard Abbruch: {reason}.",
                    error_code=formatted["grounding"].get("error_code"),
                )
                return self._result(
                    intent=intent,
                    formatted=formatted,
                    action_result=last_action_result,
                    loop_guard=snap,
                    events=events,
                    executed=executed_any,
                )
            last_action_result = action_result
            result_status = str(action_result.get("status") or "failed")
            err_code = None
            if isinstance(action_result.get("error"), dict):
                err_code = action_result["error"].get("code")
            if handler_started:
                emit(
                    "cognitive.result_received",
                    proposal["action_id"],
                    proposal["action_version"],
                    self._state_for_status(result_status),
                    f"Aktionsergebnis empfangen: {result_status}.",
                    result_summary=f"Status: {result_status}.",
                    error_code=err_code,
                    progress={"made_progress": bool(result_status == "succeeded")},
                )
            observations.append(
                {
                    "intent": intent,
                    "action_id": proposal["action_id"],
                    "action_version": proposal["action_version"],
                    "status": result_status,
                    "error_code": err_code,
                }
            )
            if step.get("stopped"):
                snap = step.get("loop_guard") or guard.snapshot()
                reason = snap.get("stop_reason") or "no_progress"
                formatted = self._formatter.format_loop_stop(reason)
                ev_name, ev_state = ("cognitive.cancelled", "cancelled") if formatted["status"] == "cancelled" else ("cognitive.failed", "failed")
                emit(
                    ev_name,
                    proposal["action_id"],
                    proposal["action_version"],
                    ev_state,
                    f"Loop Guard Abbruch: {reason}.",
                    error_code=formatted["grounding"].get("error_code"),
                )
                return self._result(
                    intent=intent,
                    formatted=formatted,
                    action_result=last_action_result,
                    loop_guard=snap,
                    events=events,
                    executed=executed_any,
                )

    def _proposal_action(self, proposal: dict[str, Any] | None) -> tuple[str, str]:
        if isinstance(proposal, dict):
            return str(proposal.get("action_id") or "cognitive.intent"), str(proposal.get("action_version") or "0.1.0")
        return "cognitive.intent", "0.1.0"

    def _state_for_status(self, status: str) -> str:
        return {
            "succeeded": "succeeded",
            "failed": "failed",
            "denied": "denied",
            "rejected": "rejected",
            "timed_out": "timed_out",
            "cancelled": "cancelled",
        }.get(status, "failed")

    def _final_event(self, status: str, proposal: dict[str, Any] | None) -> tuple[str, str, str, str]:
        action_id, version = self._proposal_action(proposal)
        if status == "rejected":
            return ("cognitive.rejected", action_id, version, "rejected")
        if status == "cancelled":
            return ("cognitive.cancelled", action_id, version, "cancelled")
        return ("cognitive.failed", action_id, version, "failed")
