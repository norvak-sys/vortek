"""CA05: Live Cognitive Runtime Integration.

Verbindet den CA04-ConversationController mit:
- deterministischem Fast Path fuer Systemabfragen (inkl. Kontext-Folgefragen),
- lokalem Brain-Provider (Ollama-Loopback, `ferrum-qwen:4b`) fuer natuerliche
  deutsche Systemanfragen,
- bestehendem Gespraechspfad fuer normale Konversation,
- gemeinsamem Turn-Budget, Timeouts und Cancellation,
- ehrlichem Presence-Zustandsstrom.

Ausfuehrung bleibt vollstaendig im bestehenden CA04-Pfad: Brain liefert nur
einen untrusted Proposal-Kandidaten; Validierung, Capability-Pruefung, Policy,
Principal, Audit, Loop Guard und Engine bleiben unveraendert.
"""

from __future__ import annotations

import copy
import hashlib
import inspect
import re
import secrets
import threading
import time
import unicodedata
from datetime import datetime, timezone
from typing import Any, Callable

from .brain_provider import (
    BrainProposalInvalidError,
    BrainProviderError,
    BrainTimeoutError,
    BrainUnavailableError,
    DEFAULT_LOCAL_BRAIN_MODEL,
    OllamaLocalBrain,
)
from .cognitive import (
    COGNITIVE_INTENTS,
    ConversationController,
    DeterministicGermanBrain,
    GroundedResponseFormatter,
    SCHEMA_ACTION_PROPOSAL_V1,
    SCHEMA_COGNITIVE_RESPONSE_V1,
    detect_hardware_subjects,
    discover_capabilities,
    has_ambiguous_hardware_term,
    has_any_term,
    is_about_something_else,
    is_bare_subject,
    is_word,
    STATE_WORDS,
)
from .desktop import (
    DesktopError,
    build_desktop_answer,
    detect_desktop_question,
    summarize_action,
)
from .desktop_dialog import (
    SCHEMA_DIALOG,
    SCHEMA_UI_REF,
    DesktopActionDialog,
    build_action_request,
    describe_action,
    find_target_candidate,
    parse_action_wish,
    parse_confirmation_reply,
)
from .semantic_actions import (
    SCHEMA_SEMANTIC_PROPOSAL,
    SemanticInterpreterError,
    SemanticProposalError,
    build_protocol_messages,
    has_action_cue,
    resolve_target_ref,
    validate_action_proposal,
)
from .rtdi07 import (
    action_status_for_result,
    check_target_grounding,
    duplicate_target_clarification,
    normalize_model_proposal,
    unsupported_request_reason,
    vague_reference,
)
from .inference_policy import (
    ERROR_INFERENCE_TIMEOUT,
    ERROR_TIME_LIMIT_DEADLINE,
    conversation_policy,
)
from .policy import PrincipalContext
from .presence import PresenceRuntime
from .principals import AuthError

MAX_UTTERANCE_CHARS = 512
_SYSTEM_KEYWORDS = (
    "system",
    "systemstatus",
    "systemzustand",
    "status",
    "zustand",
    "cpu",
    "prozessor",
    "rechner",
    "pc",
    "gpu",
    "grafikkarte",
    "ram",
    "arbeitsspeicher",
    "vram",
    "grafikspeicher",
    "speicher",
    "temperatur",
    "warm",
    "heiß",
    "heiss",
    "auslastung",
    "ausgelastet",
    "last",
    "frei",
    "belegt",
    "hardware",
)
_FOLLOWUP_STARTERS = (
    "und ",
    "und wie",
    "wie ist es",
    "wie sieht es",
    "was ist mit",
    "davon",
    "dazu",
    "jetzt",
)
_TEMP_WORDS = ("temperatur", "warm", "heiß", "heiss")
_LOAD_WORDS = ("auslastung", "ausgelastet", "last", "stark")
_MEMORY_WORDS = ("speicher", "frei", "belegt", "ram", "vram")

_CA05_ERROR_TEXTS = {
    "brain_timeout": "Das lokale Brain hat nicht innerhalb des Zeitlimits geantwortet. Die Anfrage wurde abgebrochen; es wurde keine Aktion ausgeführt.",
    "brain_unavailable": "Das lokale Brain ist derzeit nicht erreichbar. Es wurde keine Aktion ausgeführt.",
    "brain_cancelled": "Die Anfrage wurde abgebrochen. Es wurde keine Aktion ausgeführt.",
    "conversation_timeout": "Die Antwort des Gesprächs-Brains hat das Zeitlimit überschritten. Die Anfrage wurde abgebrochen.",
    "awareness_unavailable": "Diese Auskunft kann ich gerade nicht zuverlässig geben.",
    "jarvis_denied": "Das habe ich abgelehnt: Diese Anfrage ist nicht freigegeben. Es wurde keine Aktion ausgeführt.",
    "privacy_denied": "Das habe ich abgelehnt: Aus Datenschutzgründen ist diese Anfrage nicht freigegeben. Es wurde keine Aktion ausgeführt.",
    "conversation_unavailable": "Der bestehende Gesprächspfad ist derzeit nicht erreichbar. Es wurde keine Aktion ausgeführt.",
    "conversation_empty": "Der Gesprächspfad hat keine Antwort geliefert. Es wurde keine Aktion ausgeführt.",
    "time_budget": "Die Anfrage wurde wegen ausgeschöpften Zeitbudgets abgebrochen. Es liegt kein Ergebnis vor.",
    "identity_missing": "Die Aktion wurde abgelehnt: Es liegt keine geprüfte Identität vor.",
    "identity_invalid": "Die Aktion wurde abgelehnt: Die Identität ist ungültig oder nicht verifiziert.",
    "credential_expired": "Die Aktion wurde abgelehnt: Die Identität ist abgelaufen.",
    "credential_revoked": "Die Aktion wurde abgelehnt: Die Identität wurde widerrufen.",
    "invalid_credential": "Die Aktion wurde abgelehnt: Die Identität ist ungültig.",
    "identity_mismatch": "Die Aktion wurde abgelehnt: Die Identität stimmt nicht mit der Bindung überein.",
    "inference_busy": "Die lokale Inferenz ist gerade mit einer anderen Anfrage beschäftigt. Bitte warte kurz; es wurde keine Aktion ausgeführt.",
    "resource_vram_insufficient": "Nicht genügend freier VRAM für die lokale Inferenz. Es wurde keine Aktion ausgeführt; bitte prüfe die GPU-Auslastung.",
    "tts_playback_active": "Die Sprachausgabe läuft gerade. Es wurde keine Aktion ausgeführt; bitte warte, bis sie beendet ist, oder brich sie ab.",
    "tts_resident_no_unload_interface": "Das Sprachausgabe-Modell ist noch geladen und kann nicht entladen werden. Es wurde keine Aktion ausgeführt; bitte prüfe die Voice-Schnittstelle.",
    "gaming_zero_vram_priority": "Der Gaming-Modus ist aktiv. Es wurde keine lokale Inferenz gestartet, um die Spielleistung nicht zu beeinträchtigen.",
    "vram_model_unknown": "Das lokale Modell ist für die GPU-Residency nicht freigegeben. Es wurde keine Aktion ausgeführt.",
    "residency_denied": "Die lokale Inferenz wurde durch die GPU-Residency nicht zugelassen. Es wurde keine Aktion ausgeführt; bitte prüfe die Residency-Diagnose.",
    "utterance_invalid": "Die Anfrage ist leer oder ungültig. Es wurde keine Aktion ausgeführt.",
}

_DESKTOP_ERROR_TEXTS = {
    "desktop_unavailable": "Der Desktop-Kontext ist nicht verfügbar: Der lokale RTDI-Adapter ist nicht erreichbar. Es wurde keine Aktion ausgeführt.",
    "desktop_unauthorized": "Der lokale RTDI-Adapter hat die Anfrage abgelehnt (Authentifizierung fehlgeschlagen). Es wurde keine Aktion ausgeführt.",
    "desktop_timeout": "Der lokale RTDI-Adapter hat nicht rechtzeitig geantwortet. Die Anfrage wurde abgebrochen.",
    "desktop_context_stale": "Der Desktop-Kontext ist veraltet und wird nicht verwendet. Bitte die Frage erneut stellen.",
    "desktop_no_foreground": "Es ist kein Vordergrundfenster erfasst. Der Desktop-Kontext wird nicht verwendet.",
    "desktop_privacy_violation": "Der Desktop-Kontext verletzt die Datenschutzgrenze (local_only oder sensibles Element) und wird nicht verwendet.",
    "desktop_context_invalid": "Der Desktop-Kontext ist ungültig und wird nicht verwendet.",
    "desktop_invalid_reference": "Die Elementreferenz ist ungültig.",
    "desktop_invalid_reply": "Der lokale RTDI-Adapter hat eine ungültige Antwort geliefert.",
    "desktop_action_invalid": "Die Aktionsanforderung ist ungültig; es wurde nichts ausgeführt.",
    "desktop_adapter_error": "Der lokale RTDI-Adapter meldete einen Fehler; es wurde nichts ausgeführt.",
}


def _desktop_error_status(code: str) -> str:
    if code == "desktop_timeout":
        return "cancelled"
    if code in (
        "desktop_context_stale",
        "desktop_no_foreground",
        "desktop_privacy_violation",
        "desktop_context_invalid",
        "desktop_unauthorized",
        "desktop_action_invalid",
    ):
        return "rejected"
    return "failed"


def _accepts_cancel_event(fn: Any) -> bool:
    return _accepts_keyword(fn, "cancel_event")


def _accepts_keyword(fn: Any, name: str) -> bool:
    try:
        params = inspect.signature(fn).parameters
    except (TypeError, ValueError):
        return False
    return name in params or any(
        p.kind is inspect.Parameter.VAR_KEYWORD for p in params.values()
    )


class _TurnCancelled(Exception):
    pass


class _TurnTimeout(Exception):
    pass


class _ResidencyDenied(Exception):
    """VRAM-/Residency-Zulassung abgelehnt; keine Inferenz gestartet."""

    def __init__(self, decision: dict[str, Any]) -> None:
        super().__init__(str(decision.get("error") or "residency_denied"))
        self.decision = decision


def residency_error_code(error: Any) -> str:
    """Public error code for a residency denial; VRAM text only for real shortage."""
    if not isinstance(error, str) or not error.strip():
        return "residency_denied"
    code = error.strip()
    if code in (
        "tts_playback_active",
        "tts_resident_no_unload_interface",
        "gaming_zero_vram_priority",
        "vram_model_unknown",
        "user_cancel",
    ):
        return code
    if code in ("inference_already_active", "turn_already_active"):
        return "inference_busy"
    if code == "vram_insufficient" or code.startswith("insufficient_vram"):
        return "resource_vram_insufficient"
    return "residency_denied"


def _residency_result_fields(brain_info: dict[str, Any]) -> dict[str, Any]:
    """Top-level visibility of a TTS/residency refusal; no silent fallback."""
    end = brain_info.get("residency_end")
    tts = brain_info.get("residency_tts")
    out: dict[str, Any] = {}
    if isinstance(end, dict):
        out["residency_end"] = copy.deepcopy(end)
    if isinstance(tts, dict):
        out["residency_tts"] = copy.deepcopy(tts)
        out["residency_tts_ok"] = bool(tts.get("ok"))
    elif isinstance(end, dict):
        out["residency_tts_ok"] = end.get("tts_ok")
    err: Any = None
    if isinstance(tts, dict) and not tts.get("ok"):
        err = tts.get("error")
    if not err and isinstance(end, dict) and not end.get("ok", True):
        err = end.get("error")
    if not err and isinstance(end, dict) and end.get("tts_ok") is False:
        err = end.get("tts_error")
    if err:
        out["residency_error"] = err
    return out


def _residency_summary(decision: Any) -> dict[str, Any]:
    if not isinstance(decision, dict):
        return {"granted": bool(decision)}
    chosen = decision.get("decision") if isinstance(decision.get("decision"), dict) else {}
    return {
        "granted": bool(decision.get("granted")),
        "error": decision.get("error"),
        "model": decision.get("model"),
        "effective_model": decision.get("effective_model", decision.get("model")),
        "strategy": decision.get("strategy"),
        "required_mb": decision.get("required_mb"),
        "usable_mb": decision.get("usable_mb"),
        "ollama_options": decision.get("ollama_options"),
        "decision": chosen.get("decision"),
    }


class InferenceBusyError(Exception):
    """Alle erlaubten Inferenz-Worker sind belegt; der Aufruf wurde nicht gestartet."""


_QUARANTINED_TEXT = (
    "Die lokale Inferenz ist gesperrt, weil das Ende einer früheren Anfrage nicht bestätigt ist. "
    "Es wurde keine Aktion ausgeführt."
)


class InferenceGate:
    """Gemeinsame, begrenzte Worker-Zulassung fuer lokale Inferenz.

    Der Slot wird erst freigegeben, wenn der tatsaechliche Worker-Thread endet.
    Ein Timeout oder Cancel des Aufrufers gibt den Slot nicht frei, solange der
    Worker noch laeuft; spaete Ergebnisse werden verworfen. Es gibt keine
    Warteschlange und keine automatischen Retries.
    """

    # Worker-Liveness (aktive Worker-Threads) und Backend-Verfuegbarkeit (Quarantaene) sind getrennt:
    # Ist das Ende der Backend-Inferenz NICHT bestaetigt, endet der Worker zwar (kein Thread-Leck),
    # neue Inferenzen bleiben aber gesperrt, bis ein Recovery-Probe die Verfuegbarkeit eindeutig bestaetigt.
    RECOVERY_MIN_INTERVAL_S = 1.0

    def __init__(
        self,
        max_workers: int = 1,
        *,
        clock: Callable[[], float] | None = None,
    ) -> None:
        self._clock = clock or time.monotonic
        self._quarantine: dict[str, Any] | None = None
        self._recovery_probe: Callable[[dict[str, Any]], bool] | None = None
        self._probe_running = False
        self._last_probe_at: float | None = None
        self._recoveries = 0
        self._stale_recoveries = 0
        self._epoch = 0
        if (
            not isinstance(max_workers, int)
            or isinstance(max_workers, bool)
            or not (1 <= max_workers <= 4)
        ):
            raise ValueError("inference_max_workers_invalid")
        self._max_workers = max_workers
        self._active_workers = 0
        self._lock = threading.Lock()
        # CA07-G1-C: optionaler Persistenzadapter (Strict) bzw. harte Sperre (Downgrade).
        self._lifecycle: Any = None
        self._hard_block: str | None = None
        # Legacy: gehaltene Eigentuemersperre des Zustandsbereichs (Strict: im Controller).
        self._mode_owner: Any = None
        # Strict: Abschluss des Controllers, faellig sobald kein Worker mehr laeuft.
        self._on_idle: Callable[[], None] | None = None

    # --- CA07-G1-C ----------------------------------------------------------------
    def attach_lifecycle(self, lifecycle: Any) -> None:
        with self._lock:
            if self._lifecycle is not None:
                raise ValueError("lifecycle_already_attached")
            self._lifecycle = lifecycle

    @property
    def lifecycle(self) -> Any:
        return self._lifecycle

    def hard_block(self, reason: str) -> None:
        with self._lock:
            self._hard_block = str(reason)[:60]

    def hold_owner(self, owner: Any) -> None:
        with self._lock:
            self._mode_owner = owner

    def retire(self, on_idle: Callable[[], None] | None = None) -> None:
        """Keine neue Zulassung mehr. Die Sperre geht erst zurueck, wenn kein Aufruf
        mehr laeuft (sonst beim letzten `release` bzw. mit dem Prozessende)."""
        with self._lock:
            self._hard_block = self._hard_block or "lifecycle_closed"
            self._on_idle = on_idle or self._on_idle
        self._finish_retirement()

    def _finish_retirement(self) -> None:
        """Ausserhalb von `_lock`: der Strict-Abschluss schreibt Journal und Audit."""
        with self._lock:
            if self._hard_block is None or self._active_workers:
                return
            owner, self._mode_owner = self._mode_owner, None
            on_idle, self._on_idle = self._on_idle, None
        if on_idle is not None:
            on_idle()
        if owner is not None:
            owner.release()

    def restore_quarantine(self, persisted: dict[str, Any]) -> None:
        """Persistierte Quarantaene uebernehmen (ohne neue Meldung)."""
        with self._lock:
            reports = [dict(r) for r in persisted.get("reports", []) if isinstance(r, dict)]
            self._quarantine = {
                "reason": str(persisted.get("reason", "persisted"))[:60],
                "turn": None,
                "since": self._clock(),
                "reports": reports[: self.MAX_QUARANTINE_REPORTS],
                "overflow": bool(persisted.get("overflow")),
            }

    def mark_outcome(self, outcome: str) -> None:
        """Ausgang des laufenden Inferenzaufrufs; ohne Markierung gilt er als unbestaetigt."""
        if self._lifecycle is not None:
            self._lifecycle.mark(outcome)

    @property
    def max_workers(self) -> int:
        return self._max_workers

    @property
    def active_workers(self) -> int:
        with self._lock:
            return self._active_workers

    def is_busy(self) -> bool:
        with self._lock:
            return (
                self._hard_block is not None
                or self._quarantine is not None
                or self._active_workers >= self._max_workers
            )

    # --- Quarantaene (Backend-Ende unbestaetigt) ---------------------------------
    def set_recovery_probe(self, probe: Callable[[dict[str, Any]], bool] | None) -> None:
        with self._lock:
            self._recovery_probe = probe

    MAX_QUARANTINE_REPORTS = 32

    def quarantine(self, reason: str, *, turn: Any = None, identity: Any = None) -> None:
        """Meldet einen unbestaetigten Backend-Zustand und sperrt neue Inferenzen fail-closed.

        JEDE Meldung erhoeht die monotone Quarantaene-Epoche (auch bei bereits aktiver Quarantaene) und wird
        als Bericht (Turn, Gateway-Identitaetsnachweis) festgehalten. Eine laufende Recovery-Probe, die vor
        dieser Meldung begann, kann die Quarantaene dadurch nicht mehr aufheben (siehe `_try_recover`)."""
        with self._lock:
            self._epoch += 1
            report = {"epoch": self._epoch, "turn": turn, "identity": identity, "reason": str(reason)[:60]}
            if self._quarantine is None:
                self._quarantine = {
                    "reason": report["reason"], "turn": turn, "since": self._clock(),
                    "reports": [report], "overflow": False,
                }
                self._last_probe_at = None
            else:
                reports = self._quarantine["reports"]
                if len(reports) < self.MAX_QUARANTINE_REPORTS:
                    reports.append(report)
                else:
                    self._quarantine["overflow"] = True   # nicht mehr bindbar -> keine automatische Freigabe
        if self._lifecycle is not None:
            self._lifecycle.on_report()   # nach dem Lock: Dauerhaftigkeit (L1d)

    @property
    def quarantine_epoch(self) -> int:
        with self._lock:
            return self._epoch

    def is_quarantined(self) -> bool:
        with self._lock:
            return self._quarantine is not None

    def quarantine_info(self) -> dict[str, Any] | None:
        with self._lock:
            return copy.deepcopy(self._quarantine) if self._quarantine is not None else None

    @property
    def recoveries(self) -> int:
        with self._lock:
            return self._recoveries

    @property
    def stale_recoveries_discarded(self) -> int:
        with self._lock:
            return self._stale_recoveries

    def clear_quarantine(self) -> None:
        """NUR Betreiber-/Testzugriff (keine Route ruft dies auf): hebt die Quarantaene unbedingt auf.
        Die automatische Wiederfreigabe laeuft ausschliesslich ueber `_try_recover` (epochengebunden)."""
        with self._lock:
            if self._lifecycle is not None:
                raise RuntimeError("lifecycle_release_requires_operator")
            if self._quarantine is not None:
                self._quarantine = None
                self._recoveries += 1

    def _try_recover(self) -> bool:
        """Ereignisgetrieben (beim naechsten Zulassungsversuch), ratenbegrenzt, hoechstens ein Probe gleichzeitig.

        Epochengebunden: Die Probe erhaelt eine Momentaufnahme (inkl. aller Berichte) und die Epoche zu
        Probe-Beginn. Das Ergebnis wird nur uebernommen, wenn die Epoche unveraendert ist, also keine neue
        Unsicherheitsmeldung (auch bei bereits aktiver Quarantaene) eintraf. Die Probe laeuft ohne Gate-Lock
        (Netzwerkzugriff); Uebernahme/Verwerfen geschieht atomar unter dem Lock."""
        with self._lock:
            if self._quarantine is None:
                return True
            if self._lifecycle is not None:
                return False   # Option 1: T2 gibt nie automatisch frei
            probe = self._recovery_probe
            now = self._clock()
            if (
                probe is None
                or self._probe_running
                or self._quarantine.get("overflow")
                or (self._last_probe_at is not None and now - self._last_probe_at < self.RECOVERY_MIN_INTERVAL_S)
            ):
                return False
            self._probe_running = True
            self._last_probe_at = now
            epoch0 = self._epoch
            snapshot = copy.deepcopy(self._quarantine)
        try:
            confirmed = bool(probe(snapshot))
        except BaseException:  # noqa: BLE001 - Probe-Fehler = nicht bestaetigt
            confirmed = False
        with self._lock:
            self._probe_running = False
            if not confirmed or self._quarantine is None:
                return confirmed and self._quarantine is None
            if self._epoch != epoch0:
                self._stale_recoveries += 1       # veraltetes Ergebnis: neuere Unsicherheit bleibt bestehen
                return False
            self._quarantine = None
            self._recoveries += 1
            return True

    def try_acquire(self) -> Any:
        """Falsch = nicht zugelassen. Mit Lifecycle ist der Rueckgabewert die an genau
        diesen Aufrufer gebundene Dispatch-Autorisierung (`DispatchTicket`)."""
        lifecycle = self._lifecycle
        if self._hard_block is not None:
            return False
        if lifecycle is not None and not lifecycle.ready():
            return False
        if self.is_quarantined() and not self._try_recover():
            return False
        with self._lock:
            if self._quarantine is not None or self._hard_block is not None:
                return False
            if self._active_workers >= self._max_workers:
                return False
            self._active_workers += 1
        if lifecycle is None:
            return True
        ticket = None
        try:
            ticket = lifecycle.begin()   # PENDING dauerhaft vor jedem Senden
        finally:
            if ticket is None:
                with self._lock:
                    self._active_workers -= 1
                self._finish_retirement()
        return ticket if ticket is not None else False

    def release(self) -> None:
        with self._lock:
            if self._active_workers <= 0:
                raise RuntimeError("inference_gate_release_without_worker")
        try:
            if self._lifecycle is not None:
                self._lifecycle.finish()   # bevor der Slot frei wird
        finally:
            with self._lock:
                self._active_workers -= 1
            self._finish_retirement()


def _now_iso(now: datetime) -> str:
    return now.astimezone(timezone.utc).strftime("%Y-%m-%dT%H:%M:%S.%f")[:-3] + "Z"


def normalize_utterance(text: Any) -> str | None:
    if not isinstance(text, str):
        return None
    if len(text) > MAX_UTTERANCE_CHARS:
        return None
    if any((ord(ch) < 32 and ch != "\t") for ch in text):
        return None
    normalized = unicodedata.normalize("NFC", text).lower().strip()
    normalized = re.sub(r"[?!.,;:]+", " ", normalized)
    normalized = re.sub(r"\s+", " ", normalized).strip()
    return normalized or None


def subject_for_intent(intent: str | None) -> str | None:
    if intent in ("gpu_load", "gpu_temperature", "vram_free"):
        return "gpu"
    if intent in ("cpu_load", "cpu_temperature"):
        return "cpu"
    if intent == "ram_free":
        return "ram"
    if intent == "system_status":
        return "system"
    return None


class GermanActionRouter:
    """Deterministischer Fast Path inkl. kontextbezogener deutscher Folgefragen."""

    def __init__(self) -> None:
        self._brain = DeterministicGermanBrain()

    def _followup_intent(self, text: str, context: dict[str, Any]) -> str | None:
        if not isinstance(context, dict):
            return None
        last_subject = context.get("last_subject")
        if last_subject not in ("gpu", "cpu", "ram", "vram", "system"):
            return None
        match_text = text.replace("-", " ")
        has_temp = has_any_term(match_text, _TEMP_WORDS)
        has_load = is_word(match_text, _LOAD_WORDS)
        has_memory = is_word(match_text, _MEMORY_WORDS)
        subjects = detect_hardware_subjects(match_text)
        if is_about_something_else(match_text, has_hardware_subject=bool(subjects)):
            return None
        ambiguous = has_ambiguous_hardware_term(match_text)
        if ambiguous and not subjects:
            # Unbekannt/mehrdeutig: nicht blind last_subject, sondern BrainPort.
            return None
        padded = f" {match_text} "
        has_pronoun = any(p in padded for p in (" sie ", " es ", " er ", " ihm ", " ihr ", " ihnen "))
        refers_to_context = (
            match_text.startswith(_FOLLOWUP_STARTERS)
            or has_pronoun
            or "davon" in padded
            or "dazu" in padded
            or "dabei" in padded
        )
        if subjects:
            if "gpu" in subjects:
                if has_temp:
                    return "gpu_temperature"
                if has_memory:
                    return "vram_free"
                if has_load or match_text in (
                    "und die gpu",
                    "und meine gpu",
                    "und die grafikkarte",
                    "und meine grafikkarte",
                ):
                    return "gpu_load"
            if "vram" in subjects:
                if has_temp:
                    return "gpu_temperature"
                if has_memory or has_load:
                    return "vram_free"
            if "cpu" in subjects:
                if has_temp:
                    return "cpu_temperature"
                if has_memory:
                    return "ram_free"
                if has_load or match_text in (
                    "und die cpu",
                    "und meine cpu",
                    "und der prozessor",
                    "und mein prozessor",
                ):
                    return "cpu_load"
            if "ram" in subjects:
                if has_memory or has_load:
                    return "ram_free"
            return None
        names_memory = is_word(match_text, ("speicher", "vram", "ram"))
        if not (refers_to_context or names_memory or (has_memory and len(match_text.split()) <= 4)):
            # Ohne Rueckbezug und ohne bekanntes Subjekt keine blinde Kontextuebernahme.
            return None
        if last_subject == "gpu":
            if has_temp:
                return "gpu_temperature"
            if has_memory:
                return "vram_free"
            if has_load:
                return "gpu_load"
        elif last_subject == "cpu":
            if has_temp:
                return "cpu_temperature"
            if has_memory or has_load:
                return "cpu_load"
        elif last_subject in ("ram", "vram"):
            if has_memory or has_load:
                return "ram_free" if last_subject == "ram" else "vram_free"
        elif last_subject == "system":
            if has_load and ("cpu" in match_text or "pc" in match_text or "rechner" in match_text):
                return "cpu_load"
            if has_memory:
                return "ram_free"
        return None

    def propose(
        self,
        utterance: str,
        capabilities: list[dict[str, Any]],
        context: dict[str, Any],
    ) -> tuple[dict[str, Any], str] | None:
        text = normalize_utterance(utterance)
        if text is None:
            return None
        reason = "german_intent_match"
        intent = self._brain.classify(utterance)
        if intent is None:
            intent = self._followup_intent(text, context)
            reason = "context_followup"
        if intent is None or intent not in COGNITIVE_INTENTS:
            return None
        target = next(
            (
                cap
                for cap in capabilities
                if cap.get("action_id") == "system.read_status"
                and cap.get("action_version") == "0.1.0"
                and cap.get("effect_class") == "read_only"
                and cap.get("risk_tier") == 0
            ),
            None,
        )
        if target is None:
            return None
        proposal_id = "prp_" + hashlib.sha256(
            (intent + "|" + text + "|" + reason).encode("utf-8")
        ).hexdigest()[:16]
        return (
            {
                "schema": SCHEMA_ACTION_PROPOSAL_V1,
                "document_type": "action_proposal",
                "proposal_id": proposal_id,
                "intent": intent,
                "action_id": target["action_id"],
                "action_version": target["action_version"],
                "parameters": {},
                "reason_code": reason,
                "display_summary": f"Systemabfrage: {intent}",
            },
            reason,
        )


def looks_like_system_query(utterance: str) -> bool:
    text = normalize_utterance(utterance)
    if text is None:
        return False
    hardware = bool(detect_hardware_subjects(text))
    if is_about_something_else(text, has_hardware_subject=hardware):
        return False
    subject = hardware or has_ambiguous_hardware_term(text) or is_word(
        text, ("system", "systemstatus", "systemzustand", "rechner", "pc", "computer", "hardware", "speicher")
    )
    state = is_word(text, STATE_WORDS) or has_any_term(text, _TEMP_WORDS)
    short = len(text.split()) <= 6
    # A technical word alone is not a request; a short state question without a subject is.
    specific = has_any_term(text, _TEMP_WORDS) or is_word(text, ("auslastung", "ausgelastet"))
    return (subject and (state or is_bare_subject(text))) or (specific and short)


class _OneShotBrain:
    """Liefert genau einen bereits geprueften Kandidaten an den CA04-Controller."""

    def __init__(self, proposal: dict[str, Any]) -> None:
        self._proposal = copy.deepcopy(proposal)
        self._used = False

    def propose(self, utterance: str, capabilities: list[dict[str, Any]], observations: list[dict[str, Any]]) -> dict[str, Any] | None:
        if self._used or observations:
            return None
        self._used = True
        return copy.deepcopy(self._proposal)


class LiveConversationRuntime:
    """CA05-Laufzeit fuer Brain, Planning, Action Engine, Kontext und Presence."""

    def __init__(
        self,
        *,
        engine: Any,
        registry: Any,
        provider: Any | None = None,
        chat_handler: Callable[[str, dict[str, Any]], Any] | None = None,
        activity_sink: Any | None = None,
        presence: PresenceRuntime | None = None,
        formatter: GroundedResponseFormatter | None = None,
        clock: Callable[[], datetime] | None = None,
        monotonic: Callable[[], float] | None = None,
        turn_budget_ms: int = 30000,
        brain_timeout_ms: int = 6000,
        max_context_sessions: int = 16,
        auth_service: Any | None = None,
        inference_gate: InferenceGate | None = None,
        inference_max_workers: int = 1,
        desktop_bridge: Any | None = None,
        desktop_action_dialog: Any | None = None,
        desktop_semantic_interpreter: Any | None = None,
        residency: Any | None = None,
        chat_model: str | Callable[[], str | None] | None = None,
    ) -> None:
        if not isinstance(turn_budget_ms, int) or isinstance(turn_budget_ms, bool) or not (50 <= turn_budget_ms <= 30000):
            raise ValueError("turn_budget_ms_invalid")
        if not isinstance(brain_timeout_ms, int) or isinstance(brain_timeout_ms, bool) or not (50 <= brain_timeout_ms <= 30000):
            raise ValueError("brain_timeout_ms_invalid")
        self._engine = engine
        self._registry = registry
        self._clock = clock or (lambda: datetime.now(timezone.utc))
        self._monotonic = monotonic or time.monotonic
        self._turn_budget_ms = turn_budget_ms
        self._brain_timeout_ms = brain_timeout_ms
        self._provider = provider
        if self._provider is None:
            self._provider = OllamaLocalBrain(model=DEFAULT_LOCAL_BRAIN_MODEL, timeout_ms=brain_timeout_ms)
        self._chat_handler = chat_handler
        self._desktop_bridge = desktop_bridge
        if desktop_action_dialog is not None:
            self._desktop_dialog = desktop_action_dialog
        elif desktop_bridge is not None:
            self._desktop_dialog = DesktopActionDialog()
        else:
            self._desktop_dialog = None
        if desktop_semantic_interpreter is not None and not callable(
            getattr(desktop_semantic_interpreter, "interpret", None)
        ):
            raise ValueError("desktop_semantic_interpreter_invalid")
        self._desktop_semantic_interpreter = desktop_semantic_interpreter
        self._auth_service = auth_service
        self._residency = residency
        self._chat_model = chat_model
        self._activity_sink = activity_sink
        self._formatter = formatter or GroundedResponseFormatter()
        self._presence = presence or PresenceRuntime(clock=self._clock)
        self._router = GermanActionRouter()
        self._awareness: Any | None = None
        self._telemetry_refresh: Callable[[], None] | None = None
        self._context_lock = threading.RLock()
        self._sessions: dict[str, dict[str, Any]] = {}
        self._max_context_sessions = max(1, int(max_context_sessions))
        self._inference_gate = inference_gate or InferenceGate(max_workers=inference_max_workers)
        if inference_gate is not None:
            # Auch ein injizierter Gate bleibt standardmaessig eng begrenzt.
            if not isinstance(inference_gate, InferenceGate):
                raise ValueError("inference_gate_invalid")

    @property
    def inference_gate(self) -> InferenceGate:
        return self._inference_gate

    @property
    def desktop_action_dialog(self) -> Any | None:
        return self._desktop_dialog

    @property
    def desktop_semantic_interpreter(self) -> Any | None:
        return self._desktop_semantic_interpreter

    # ------------------------------------------------------------ identity
    def _verify_principal(self, principal: Any) -> tuple[PrincipalContext | None, str | None]:
        """Prueft die Identitaet ueber den bestehenden TrustedPrincipalService.

        Muss vor Routing, Kontextzugriff, Brain- und Conversation-Aufrufen
        laufen; die Action Engine prueft denselben Kontext spaeter erneut.
        """
        if not isinstance(principal, PrincipalContext):
            return None, "identity_missing"
        if self._auth_service is None or not callable(getattr(self._auth_service, "validate_context", None)):
            return None, "identity_invalid"
        try:
            verified = self._auth_service.validate_context(principal, now=self._clock())
        except AuthError as exc:
            code = exc.code if exc.code in _CA05_ERROR_TEXTS else "identity_invalid"
            return None, code
        except Exception:
            return None, "identity_invalid"
        if not isinstance(verified, PrincipalContext):
            return None, "identity_invalid"
        return verified, None

    # ------------------------------------------------------------- context
    def _session_key(self, principal: PrincipalContext, session_key: str | None) -> str:
        """Bindet den Session-Kontext an die verifizierte Identitaet."""
        bound = "|".join(
            (
                str(principal.principal_id or ""),
                str(principal.session_id or ""),
                str(principal.device_id or ""),
                str(principal.component or ""),
                str(principal.role or ""),
                str(principal.credential_id or ""),
            )
        )
        if isinstance(session_key, str) and session_key:
            bound = f"{bound}|{session_key[:128]}"
        return bound[:384]

    def _get_context(self, key: str) -> dict[str, Any]:
        with self._context_lock:
            ctx = self._sessions.get(key)
            if ctx is None:
                return {"recent": [], "last_intent": None, "last_subject": None, "turn_seq": 0}
            return copy.deepcopy(ctx)

    def _update_context(self, key: str, *, intent: str | None, status: str) -> None:
        if intent is None:
            return
        with self._context_lock:
            ctx = self._sessions.get(key)
            if ctx is None:
                ctx = {"recent": [], "last_intent": None, "last_subject": None, "turn_seq": 0}
                self._sessions[key] = ctx
            ctx["turn_seq"] = int(ctx.get("turn_seq", 0)) + 1
            ctx["last_intent"] = intent
            ctx["last_subject"] = subject_for_intent(intent)
            recent = list(ctx.get("recent") or [])
            recent.append(
                {
                    "intent": intent,
                    "subject": ctx["last_subject"],
                    "status": status,
                    "turn_seq": ctx["turn_seq"],
                }
            )
            ctx["recent"] = recent[-8:]
            while len(self._sessions) > self._max_context_sessions:
                oldest = min(
                    self._sessions.items(),
                    key=lambda kv: int(kv[1].get("turn_seq", 0)),
                )[0]
                if oldest == key:
                    break
                self._sessions.pop(oldest, None)

    # ------------------------------------------------------- CA08 awareness
    def attach_awareness(self, awareness: Any, *, telemetry_refresh: Callable[[], None] | None = None) -> None:
        """Selbstbeschreibung/Inventar und die Auffrischung der signierten Telemetrie (beides optional)."""
        self._awareness = awareness
        self._telemetry_refresh = telemetry_refresh

    def _set_topic(self, key: str, topic: str | None) -> None:
        with self._context_lock:
            ctx = self._sessions.get(key)
            if ctx is None:
                if topic is None:
                    return
                ctx = {"recent": [], "last_intent": None, "last_subject": None, "turn_seq": 0}
                self._sessions[key] = ctx
                while len(self._sessions) > self._max_context_sessions:
                    self._sessions.pop(next(k for k in self._sessions if k != key), None)
            ctx["awareness_topic"] = topic

    def _refresh_telemetry(self) -> None:
        if self._telemetry_refresh is not None:
            try:
                self._telemetry_refresh()
            except Exception:  # noqa: BLE001 - ohne frischen Snapshot meldet read_status "nicht verfuegbar"
                pass

    def _awareness_turn(
        self,
        *,
        query: Any,
        principal: Any,
        utterance: str,
        turn_id: str,
        session_key: str,
        seen: dict[str, str],
        capabilities: list[dict[str, Any]],
        cancel_event: threading.Event | None,
        budget_deadline: float,
        brain_info: dict[str, Any],
        voice_output: bool,
        defer_audio: bool,
    ) -> dict[str, Any]:
        """Deterministische Auskunft. Systemangaben setzen dieselbe erfolgreiche, auditierte Lesefreigabe
        voraus wie ein Systemstatus; Fragen ueber VORTEK selbst brauchen keine Aktion."""
        brain_info["fast_path"] = True
        if query.kind == "first_question":
            seen.clear()   # die Frage nach dem Verlauf ist nicht selbst der Verlauf
        hardware = query.kind in ("hardware", "opinion")
        route = "system_awareness" if hardware else "clarification" if query.kind == "clarify" else "self_description"
        activity_events: list[dict[str, Any]] = []
        activity_id = request_id = None

        def failed(status: str, code: str) -> dict[str, Any]:
            return self._error_response(
                turn_id=turn_id, status=status, error_code=code, route=route, brain=brain_info,
                activity_id=activity_id, request_id=request_id, voice_output=voice_output)

        if hardware:
            target = next((c for c in capabilities if c.get("action_id") == "system.read_status"
                           and c.get("effect_class") == "read_only" and c.get("risk_tier") == 0), None)
            if target is None:
                return failed("rejected", "capability_not_available")
            proposal = {
                "schema": SCHEMA_ACTION_PROPOSAL_V1,
                "document_type": "action_proposal",
                "proposal_id": "prp_" + hashlib.sha256(utterance.strip().encode("utf-8")).hexdigest()[:16],
                "intent": "system_status",
                "action_id": target["action_id"],
                "action_version": target["action_version"],
                "parameters": {},
                "reason_code": "system_awareness",
                "display_summary": "Systemabfrage: Inventar",
            }
            remaining_ms = int((budget_deadline - float(self._monotonic())) * 1000.0)
            controller = ConversationController(
                engine=self._engine, registry=self._registry, brain=_OneShotBrain(proposal),
                activity_sink=self._activity_sink, formatter=self._formatter, clock=self._clock,
                max_time_ms=max(1, min(30000, remaining_ms)))
            checked = controller.run_turn(
                principal, utterance, cancel_event=cancel_event, turn_id=turn_id,
                on_activity_event=lambda event: self._presence.observe_event(
                    event, turn_id=turn_id, defer_terminal=True))
            activity_events = checked.get("activity_events") or []
            activity_id, request_id = self._activity_correlation(activity_events)
            if checked.get("status") != "completed":
                return failed(str(checked.get("status") or "failed"),
                              str(checked.get("error_code") or "capability_not_available"))
        try:
            text = self._awareness.answer(
                query, first_question=self._get_context(session_key).get("first_question"))
        except Exception:  # noqa: BLE001 - keine Ersatzauskunft
            return failed("failed", "awareness_unavailable")
        if isinstance(cancel_event, threading.Event) and cancel_event.is_set():
            return failed("cancelled", "user_cancel")
        status = "completed"
        if defer_audio:
            ready = self._presence.mark_text_ready(
                turn_id, activity_id=activity_id, request_id=request_id, cancel_event=cancel_event)
            if ready is not None and ready.get("state") == "cancelled":
                return failed("cancelled", "user_cancel")
        else:
            self._presence.finish_turn(turn_id, status=status, activity_id=activity_id, request_id=request_id)
        self._set_topic(session_key, query.topic)
        return self._base_result(
            turn_id=turn_id, status=status, text=text, intent=None, grounded=True,
            grounding={"kind": route, "topic": query.topic, "performed": False},
            executed=False, route=route, brain=brain_info, activity_events=activity_events,
            extra={"phase": "awaiting_audio" if defer_audio else "final"})

    # ------------------------------------------------------------- helpers
    def _presence_events_for_turn(self, turn_id: str) -> list[dict[str, Any]]:
        return [ev for ev in self._presence.events() if ev.get("turn_id") == turn_id]

    def _base_result(
        self,
        *,
        turn_id: str,
        status: str,
        text: str,
        intent: str | None,
        grounded: bool,
        grounding: dict[str, Any] | None,
        executed: bool,
        route: str,
        brain: dict[str, Any],
        error_code: str | None = None,
        action_result: dict[str, Any] | None = None,
        loop_guard: dict[str, Any] | None = None,
        activity_events: list[dict[str, Any]] | None = None,
        extra: dict[str, Any] | None = None,
    ) -> dict[str, Any]:
        clean_text = str(text or "")[:1200]
        doc: dict[str, Any] = {
            "schema": SCHEMA_COGNITIVE_RESPONSE_V1,
            "turn_id": turn_id,
            "status": status,
            "intent": intent,
            "text": clean_text,
            "spoken_text": clean_text,
            "spoken_reply": clean_text,
            "grounded": bool(grounded),
            "grounding": copy.deepcopy(grounding or {}),
            "executed": bool(executed),
            "action_result": copy.deepcopy(action_result),
            "loop_guard": copy.deepcopy(loop_guard),
            "activity_events": copy.deepcopy(activity_events or []),
            "route": route,
            "brain": copy.deepcopy(brain),
        }
        if error_code:
            doc["error_code"] = error_code
        if extra:
            doc.update(copy.deepcopy(extra))
        doc["presence"] = self._presence.snapshot()
        doc["presence_events"] = self._presence_events_for_turn(turn_id)
        return doc

    def _activity_correlation(self, events: list[dict[str, Any]]) -> tuple[str | None, str | None]:
        for ev in events:
            if isinstance(ev, dict) and isinstance(ev.get("activity_id"), str):
                return ev.get("activity_id"), ev.get("request_id")
        return None, None

    def _guarded_call(
        self,
        fn: Callable[[], Any],
        *,
        cancel_event: threading.Event | None,
        deadline_mono: float,
        label: str,
        abort_event: threading.Event | None = None,
        pass_dispatch: bool = False,
        begin_residency: Callable[[], Any] | None = None,
        end_residency: Callable[[Any], None] | None = None,
    ) -> Any:
        # `pass_dispatch`: `fn` erhaelt die Dispatch-Autorisierung dieser Admission
        # (None ohne Lifecycle) und reicht sie bis an die Transportgrenze weiter.
        # `abort_event` wird VOR dem Verlassen des Wartens (Cancel/Timeout) gesetzt und
        # an den Worker durchgereicht: der Worker bricht die zugehoerige Backend-Inferenz
        # aktiv ab. Der Gate-Slot bleibt trotzdem bis zum tatsaechlichen Worker-Ende belegt.
        if isinstance(cancel_event, threading.Event) and cancel_event.is_set():
            raise _TurnCancelled()
        if deadline_mono - float(self._monotonic()) <= 0:
            raise _TurnTimeout()
        # Gemeinsame, begrenzte Zulassung: kein unbegrenztes Thread-Wachstum,
        # kein Warten in einer Queue, keine Retries.
        admission = self._inference_gate.try_acquire()
        if not admission:
            raise InferenceBusyError()
        dispatch = None if admission is True else admission
        if isinstance(cancel_event, threading.Event) and cancel_event.is_set():
            self._inference_gate.mark_outcome("not_sent")   # Worker nie gestartet
            self._inference_gate.release()
            raise _TurnCancelled()
        res_state: Any = None
        if begin_residency is not None:
            try:
                res_state = begin_residency()
            except BaseException:
                self._inference_gate.mark_outcome("not_sent")
                self._inference_gate.release()
                raise
            if isinstance(res_state, dict) and res_state.get("granted") is False:
                self._inference_gate.mark_outcome("not_sent")
                self._inference_gate.release()
                if res_state.get("error") in ("user_cancel", "cancelled"):
                    raise _TurnCancelled()
                raise _ResidencyDenied(res_state)
        done = threading.Event()
        box: dict[str, Any] = {}

        def worker() -> None:
            try:
                box["value"] = fn(dispatch) if pass_dispatch else fn()
                if label in ("brain", "semantic"):
                    self._inference_gate.mark_outcome("done")
            except BrainProposalInvalidError as exc:   # Antwort vollstaendig erhalten
                if label == "brain":
                    self._inference_gate.mark_outcome("done")
                box["error"] = exc
            except BaseException as exc:  # noqa: BLE001 - an Aufrufer melden
                if label == "semantic" and getattr(exc, "code", "") == "semantic_model_invalid":
                    self._inference_gate.mark_outcome("done")   # complete reply, unusable content
                box["error"] = exc
            finally:
                # Residency erst nach bestaetigtem Worker-Ende aktualisieren
                # (Ollama-Unload/TTS-Reservierung), Slot danach freigeben.
                if end_residency is not None and res_state is not None:
                    try:
                        end_residency(res_state)
                    except Exception:
                        pass
                # Slot erst beim tatsaechlichen Worker-Ende freigeben.
                self._inference_gate.release()
                done.set()

        thread = threading.Thread(target=worker, name=f"vortek-ca05-{label}", daemon=True)
        try:
            thread.start()
        except BaseException:
            self._inference_gate.mark_outcome("not_sent")
            if end_residency is not None and res_state is not None:
                try:
                    end_residency(res_state)
                except Exception:
                    pass
            self._inference_gate.release()
            raise
        while True:
            if isinstance(cancel_event, threading.Event) and cancel_event.is_set():
                if abort_event is not None:
                    abort_event.set()
                raise _TurnCancelled()
            remaining = deadline_mono - float(self._monotonic())
            if remaining <= 0:
                if abort_event is not None:
                    abort_event.set()
                raise _TurnTimeout()
            if done.wait(min(0.01, remaining)):
                break
        # Spaete Antworten nach Abbruch werden verworfen und nie ausgewertet.
        if isinstance(cancel_event, threading.Event) and cancel_event.is_set():
            raise _TurnCancelled()
        if "error" in box:
            raise box["error"]
        return box.get("value")

    def _resolve_chat_residency_model(self) -> str | None:
        """Effective gateway/chat model for residency (NOT the brain provider model).

        The chat path goes through ask_jarvis -> gateway (default qwen3:8b).  The
        server supplies a resolver that tracks gateway default/last response model;
        a test/custom handler may expose `residency_model` or `chat_model`.  If no
        hint exists, return None so the residency uses rc.default_gpu_model.
        """
        candidates: list[Any] = [self._chat_model]
        handler = self._chat_handler
        if handler is not None:
            candidates.extend(
                [getattr(handler, "residency_model", None), getattr(handler, "chat_model", None)]
            )
        for candidate in candidates:
            value = candidate
            if callable(value):
                try:
                    value = value()
                except Exception:
                    value = None
            if isinstance(value, str) and value.strip():
                return value.strip()
        return None

    def _invoke_chat_handler(
        self,
        utterance: str,
        chat_context: dict[str, Any],
        abort_event: threading.Event,
        dispatch: Any = None,
    ) -> Any:
        handler = self._chat_handler
        kwargs: dict[str, Any] = {}
        if _accepts_cancel_event(handler):
            kwargs["cancel_event"] = abort_event
        if dispatch is not None:
            if not _accepts_keyword(handler, "dispatch"):
                dispatch.refuse()   # kann die Autorisierung nicht tragen: nicht senden
                raise RuntimeError("chat_handler_without_dispatch_authorization")
            kwargs["dispatch"] = dispatch
        return handler(utterance, chat_context, **kwargs)

    def _call_provider(
        self,
        method: str,
        args: tuple[Any, ...],
        dispatch: Any,
        cancel_event: threading.Event | None,
    ) -> Any:
        return LiveConversationRuntime._call_authorized(
            getattr(self._provider, method), args, dispatch, cancel_event)

    @staticmethod
    def _call_authorized(
        call: Callable[..., Any],
        args: tuple[Any, ...],
        dispatch: Any,
        cancel_event: threading.Event | None,
    ) -> Any:
        if dispatch is None:
            return call(*args)
        if not _accepts_keyword(call, "authorize"):
            dispatch.refuse()
            raise RuntimeError("brain_provider_without_dispatch_authorization")

        def authorize() -> bool:
            if isinstance(cancel_event, threading.Event) and cancel_event.is_set():
                dispatch.refuse()   # abgebrochen, bevor gesendet wurde
                return False
            return dispatch.consume()

        return call(*args, authorize=authorize)

    def _error_response(
        self,
        *,
        turn_id: str,
        status: str,
        error_code: str,
        route: str,
        brain: dict[str, Any],
        activity_id: str | None = None,
        request_id: str | None = None,
        voice_output: bool = False,
    ) -> dict[str, Any]:
        text = _CA05_ERROR_TEXTS.get(
            error_code,
            "Die Anfrage ist fehlgeschlagen. Es wurde keine Aktion ausgeführt.",
        )
        # Gesperrt ist nicht "beschaeftigt": Warten allein hilft dann nicht.
        if error_code == "inference_busy" and self._inference_gate.is_quarantined():
            text = _QUARANTINED_TEXT
        self._presence.finish_turn(
            turn_id,
            status=status,
            activity_id=activity_id,
            request_id=request_id,
            error_code=error_code,
            voice_output=False,
        )
        return self._base_result(
            turn_id=turn_id,
            status=status,
            text=text,
            intent=None,
            grounded=True,
            grounding={"kind": "runtime_error", "error_code": error_code, "performed": False},
            executed=False,
            route=route,
            brain=brain,
            error_code=error_code,
        )

    # --------------------------------------------------------------- turns
    def run_turn(
        self,
        principal: Any,
        utterance: str,
        *,
        cancel_event: threading.Event | None = None,
        voice_output: bool = False,
        session_key: str | None = None,
        await_audio: bool = False,
        on_turn_started: Callable[[str], None] | None = None,
        voice_turn_id: str | None = None,
    ) -> dict[str, Any]:
        seen: dict[str, str] = {}
        result = self._route_turn(
            principal, utterance, seen=seen, cancel_event=cancel_event, voice_output=voice_output,
            session_key=session_key, await_audio=await_audio, on_turn_started=on_turn_started,
            voice_turn_id=voice_turn_id)
        # Nur beantwortete Aeusserungen: Abgelehntes wird nie zurueckzitiert. Nur im Arbeitsspeicher.
        if result.get("status") == "completed" and "key" in seen:
            self._remember_first(seen["key"], utterance)
        return result

    def _remember_first(self, key: str, utterance: str) -> None:
        with self._context_lock:
            ctx = self._sessions.get(key)
            if ctx is None:
                ctx = {"recent": [], "last_intent": None, "last_subject": None, "turn_seq": 0}
                self._sessions[key] = ctx
                while len(self._sessions) > self._max_context_sessions:
                    self._sessions.pop(next(k for k in self._sessions if k != key), None)
            ctx.setdefault("first_question", " ".join(utterance.split())[:200])

    def _route_turn(
        self,
        principal: Any,
        utterance: str,
        *,
        seen: dict[str, str],
        cancel_event: threading.Event | None,
        voice_output: bool,
        session_key: str | None,
        await_audio: bool,
        on_turn_started: Callable[[str], None] | None,
        voice_turn_id: str | None,
    ) -> dict[str, Any]:
        turn_id = "turn_" + secrets.token_hex(8)
        started_mono = float(self._monotonic())
        budget_deadline = started_mono + self._turn_budget_ms / 1000.0
        brain_info: dict[str, Any] = {
            "provider": getattr(self._provider, "provider_id", type(self._provider).__name__),
            "model": getattr(self._provider, "model", None),
            "used": False,
            "fast_path": False,
        }
        provider_policy = getattr(self._provider, "inference_policy", None)
        if provider_policy is not None and hasattr(provider_policy, "as_dict"):
            brain_info["policy"] = provider_policy.as_dict()
        # CA06: Text- und Audio-Lifecycle nur auf ausdruecklichen Wunsch trennen
        # (setzt Sprachausgabe voraus); Standardverhalten bleibt CA05-kompatibel.
        defer_audio = bool(await_audio and voice_output)
        self._presence.begin_turn(turn_id)
        if callable(on_turn_started):
            # Korrelation ab Turn-Erstellung (vor Identitaet, Routing, Inferenz):
            # der Aufrufer kann ab hier abbrechen/zuordnen. Fehler im Callback
            # duerfen den Turn nicht beeinflussen.
            try:
                on_turn_started(turn_id)
            except Exception:
                pass

        # R01: Identitaet VOR Routing, Kontextzugriff, Brain und Conversation
        # ueber den bestehenden TrustedPrincipalService pruefen.
        verified, auth_error = self._verify_principal(principal)
        if verified is None:
            return self._error_response(
                turn_id=turn_id,
                status="rejected",
                error_code=auth_error or "identity_invalid",
                route="action_engine",
                brain=brain_info,
                voice_output=voice_output,
            )
        principal = verified
        if normalize_utterance(utterance) is None:
            return self._error_response(
                turn_id=turn_id,
                status="rejected",
                error_code="utterance_invalid",
                route="action_engine",
                brain=brain_info,
                voice_output=voice_output,
            )
        if isinstance(cancel_event, threading.Event) and cancel_event.is_set():
            # Abbruch hat Vorrang: offene Aktionsfreigaben dieser Sitzung werden
            # verbraucht, damit ein spaeteres "Ja" sie nicht mehr nutzen kann.
            if self._desktop_dialog is not None:
                try:
                    self._desktop_dialog.invalidate(
                        self._session_key(principal, session_key), "user_cancel"
                    )
                except Exception:
                    pass
            return self._error_response(
                turn_id=turn_id,
                status="cancelled",
                error_code="user_cancel",
                route="action_engine",
                brain=brain_info,
                voice_output=voice_output,
            )

        key = seen["key"] = self._session_key(principal, session_key)

        # RTDI-04: dialogbasierter Aktionsablauf (Wunsch -> Beschreibung ->
        # Bestaetigung/Ablehnung -> einmalige Ausfuehrung). Deterministisch,
        # ohne Modell; UI-Texte und Modellantworten koennen keine Freigabe
        # erzeugen. Ohne Desktop-Bridge bleibt alles unveraendert.
        if self._desktop_bridge is not None and self._desktop_dialog is not None:
            dialog_result = self._maybe_handle_desktop_dialog(
                principal=principal,
                utterance=utterance,
                turn_id=turn_id,
                session_key=session_key,
                cancel_event=cancel_event,
                brain_info=brain_info,
                voice_output=voice_output,
                budget_deadline=budget_deadline,
                defer_audio=defer_audio,
                voice_turn_id=voice_turn_id,
            )
            if dialog_result is not None:
                return dialog_result

        # RTDI-03: Desktop-Kontext nur bei konkretem Desktop-Bedarf und nur
        # on demand abrufen. System-/Telemetriefragen gehen unveraendert den
        # bisherigen Pfaden vor.
        desktop_intent = None
        if self._desktop_bridge is not None and not looks_like_system_query(utterance):
            desktop_intent = detect_desktop_question(utterance)
        if desktop_intent is not None:
            return self._run_desktop_turn(
                utterance=utterance,
                desktop_intent=desktop_intent,
                turn_id=turn_id,
                cancel_event=cancel_event,
                brain_info=brain_info,
                voice_output=voice_output,
                budget_deadline=budget_deadline,
            )

        context = self._get_context(key)
        role = principal.role
        capabilities = discover_capabilities(self._registry, role=role)

        if self._awareness is not None:
            query = self._awareness.classify(utterance, context.get("awareness_topic"))
            if query is not None:
                return self._awareness_turn(
                    query=query, principal=principal, utterance=utterance, turn_id=turn_id, session_key=key, seen=seen,
                    capabilities=capabilities, cancel_event=cancel_event, budget_deadline=budget_deadline,
                    brain_info=brain_info, voice_output=voice_output, defer_audio=defer_audio)
            self._set_topic(key, None)

        fast = self._router.propose(utterance, capabilities, context)
        proposal: dict[str, Any] | None = None
        tts_prepared = False
        route = "action_engine"
        if fast is not None:
            proposal, _reason = fast
            brain_info["fast_path"] = True
            route = "cognitive_fast_path"
            self._presence.mark_thinking(turn_id, source_event_type="cognitive.planning")
        elif not looks_like_system_query(utterance):
            return self._run_chat_turn(
                principal=principal,
                utterance=utterance,
                turn_id=turn_id,
                session_key=key,
                context=context,
                cancel_event=cancel_event,
                budget_deadline=budget_deadline,
                brain_info=brain_info,
                voice_output=voice_output,
                route="conversation_brain",
                defer_audio=defer_audio,
                voice_turn_id=voice_turn_id,
            )
        else:
            self._presence.mark_thinking(turn_id, source_event_type="conversation.thinking")
            brain_info["used"] = True
            # Aeusserer Backstop: ohne Policy der CA05-Wert; mit Policy das
            # Kaltstart-Budget, damit der Provider (nicht dieser Backstop) die
            # Fehlerklasse cold_start_timeout/inference_timeout bestimmt.
            outer_ms = self._brain_timeout_ms
            if provider_policy is not None and hasattr(provider_policy, "cold_start_ms"):
                outer_ms = max(outer_ms, int(provider_policy.cold_start_ms))
            brain_deadline = min(budget_deadline, float(self._monotonic()) + outer_ms / 1000.0)
            abandoned = threading.Event()
            brain_abort = threading.Event()
            residency_model = getattr(self._provider, "model", None)

            def begin_brain_residency() -> Any:
                if self._residency is None:
                    return None
                decision = self._residency.begin_inference(
                    turn_id,
                    model=residency_model,
                    voice_output=bool(voice_output),
                    cancel_event=cancel_event if isinstance(cancel_event, threading.Event) else None,
                    voice_turn_id=voice_turn_id,
                )
                brain_info["residency"] = _residency_summary(decision)
                return decision

            def end_brain_residency(state: Any) -> None:
                if self._residency is None or not isinstance(state, dict) or not state.get("granted"):
                    return
                # Brain may return None -> chat fallback.  Do not unload/reserve
                # TTS here; TTS preparation happens only after a non-None brain result.
                aborted = brain_abort.is_set() or abandoned.is_set() or (
                    isinstance(cancel_event, threading.Event) and cancel_event.is_set()
                )
                result = self._residency.end_inference(
                    turn_id,
                    model=residency_model,
                    outcome="cancelled" if aborted else "completed",
                    expect_tts=False,
                    cancel_event=brain_abort,
                )
                if isinstance(result, dict):
                    brain_info["residency_end"] = {
                        "ok": result.get("ok"),
                        "error": result.get("error"),
                        "tts_ok": None,
                        "tts_error": None,
                    }

            try:
                if hasattr(self._provider, "propose_context"):
                    value = self._guarded_call(
                        lambda dispatch: self._call_provider(
                            "propose_context",
                            (utterance, copy.deepcopy(capabilities), [], copy.deepcopy(context)),
                            dispatch,
                            cancel_event,
                        ),
                        pass_dispatch=True,
                        cancel_event=cancel_event,
                        deadline_mono=brain_deadline,
                        label="brain",
                        abort_event=brain_abort,
                        begin_residency=begin_brain_residency,
                        end_residency=end_brain_residency,
                    )
                else:
                    value = self._guarded_call(
                        lambda dispatch: self._call_provider(
                            "propose",
                            (utterance, copy.deepcopy(capabilities), []),
                            dispatch,
                            cancel_event,
                        ),
                        pass_dispatch=True,
                        cancel_event=cancel_event,
                        deadline_mono=brain_deadline,
                        label="brain",
                        abort_event=brain_abort,
                        begin_residency=begin_brain_residency,
                        end_residency=end_brain_residency,
                    )
            except _ResidencyDenied as exc:
                brain_info["used"] = False
                brain_info["residency"] = _residency_summary(exc.decision)
                return self._error_response(
                    turn_id=turn_id,
                    status="failed",
                    error_code=residency_error_code((exc.decision or {}).get("error")),
                    route="local_brain",
                    brain=brain_info,
                    voice_output=voice_output,
                )
            except InferenceBusyError:
                brain_info["used"] = False
                return self._error_response(
                    turn_id=turn_id,
                    status="failed",
                    error_code="inference_busy",
                    route="local_brain",
                    brain=brain_info,
                    voice_output=voice_output,
                )
            except _TurnCancelled:
                abandoned.set()
                return self._error_response(
                    turn_id=turn_id,
                    status="cancelled",
                    error_code="user_cancel",
                    route="local_brain",
                    brain=brain_info,
                    voice_output=voice_output,
                )
            except _TurnTimeout:
                abandoned.set()
                brain_info["timeout_class"] = ERROR_TIME_LIMIT_DEADLINE
                return self._error_response(
                    turn_id=turn_id,
                    status="cancelled",
                    error_code="brain_timeout",
                    route="local_brain",
                    brain=brain_info,
                    voice_output=voice_output,
                )
            except BrainTimeoutError as exc:
                brain_info["timeout_class"] = getattr(exc, "timeout_class", ERROR_INFERENCE_TIMEOUT)
                brain_info["phase"] = getattr(self._provider, "last_phase", None)
                return self._error_response(
                    turn_id=turn_id,
                    status="cancelled",
                    error_code="brain_timeout",
                    route="local_brain",
                    brain=brain_info,
                    voice_output=voice_output,
                )
            except BrainProposalInvalidError:
                return self._error_response(
                    turn_id=turn_id,
                    status="rejected",
                    error_code="proposal_invalid",
                    route="local_brain",
                    brain=brain_info,
                    voice_output=voice_output,
                )
            except BrainUnavailableError:
                return self._error_response(
                    turn_id=turn_id,
                    status="failed",
                    error_code="brain_unavailable",
                    route="local_brain",
                    brain=brain_info,
                    voice_output=voice_output,
                )
            except BrainProviderError as exc:
                code = exc.code if exc.code in _CA05_ERROR_TEXTS else "brain_unavailable"
                return self._error_response(
                    turn_id=turn_id,
                    status="cancelled" if code == "brain_timeout" else "failed",
                    error_code=code,
                    route="local_brain",
                    brain=brain_info,
                    voice_output=voice_output,
                )
            except Exception:
                return self._error_response(
                    turn_id=turn_id,
                    status="failed",
                    error_code="brain_unavailable",
                    route="local_brain",
                    brain=brain_info,
                    voice_output=voice_output,
                )
            if value is None:
                return self._run_chat_turn(
                    principal=principal,
                    utterance=utterance,
                    turn_id=turn_id,
                    session_key=key,
                    context=context,
                    cancel_event=cancel_event,
                    budget_deadline=budget_deadline,
                    brain_info=brain_info,
                    voice_output=voice_output,
                    route="conversation_brain",
                    defer_audio=defer_audio,
                    voice_turn_id=voice_turn_id,
                )
            if voice_output and self._residency is not None:
                if isinstance(cancel_event, threading.Event) and cancel_event.is_set():
                    brain_abort.set()
                tts_res = self._residency.ensure_tts_vram(
                    reason="brain_result_present",
                    just_used_ollama=residency_model,
                    cancel_event=brain_abort,
                    voice_turn_id=voice_turn_id,
                )
                if isinstance(tts_res, dict):
                    tts_prepared = bool(tts_res.get("ok"))
                    brain_info["residency_tts"] = {
                        "ok": bool(tts_res.get("ok")),
                        "error": tts_res.get("error"),
                        "already_reserved": bool(tts_res.get("already_reserved")),
                    }
                    if isinstance(brain_info.get("residency_end"), dict):
                        brain_info["residency_end"]["tts_ok"] = bool(tts_res.get("ok"))
                        brain_info["residency_end"]["tts_error"] = tts_res.get("error")
            proposal = value
            route = "local_brain"

        remaining_ms = int((budget_deadline - float(self._monotonic())) * 1000.0)
        if remaining_ms <= 0:
            if tts_prepared:
                self._residency.cancel_tts_reservation("turn_not_completed", voice_turn_id=voice_turn_id)
            return self._error_response(
                turn_id=turn_id,
                status="cancelled",
                error_code="time_budget",
                route=route,
                brain=brain_info,
                voice_output=voice_output,
            )
        if proposal.get("action_id") == "system.read_status":
            self._refresh_telemetry()
        controller = ConversationController(
            engine=self._engine,
            registry=self._registry,
            brain=_OneShotBrain(proposal),
            activity_sink=self._activity_sink,
            formatter=self._formatter,
            clock=self._clock,
            max_time_ms=max(1, min(30000, remaining_ms)),
        )

        def observe(event: dict[str, Any]) -> None:
            # Terminale Events werden erst nach der realen Sprach-/Antwortphase
            # abgeschlossen, damit `speaking` nie erfunden oder uebersprungen wird.
            self._presence.observe_event(
                event,
                turn_id=turn_id,
                defer_terminal=True,
            )

        result = controller.run_turn(
            principal,
            utterance,
            cancel_event=cancel_event,
            turn_id=turn_id,
            on_activity_event=observe,
        )
        activity_id, request_id = self._activity_correlation(result.get("activity_events") or [])
        status = str(result.get("status") or "failed")
        error_code = result.get("error_code")
        if tts_prepared and (status == "cancelled" or error_code in ("user_cancel", "time_budget")):
            self._residency.cancel_tts_reservation("turn_cancelled", voice_turn_id=voice_turn_id)
        awaiting_audio = bool(defer_audio and status == "completed")
        if awaiting_audio:
            # Text ist fertig, Audio noch nicht: Turn bleibt aktiv bis zu einem
            # tatsaechlichen Audio-Ereignis (oder Watchdog/Cancel).
            ready = self._presence.mark_text_ready(
                turn_id, activity_id=activity_id, request_id=request_id, cancel_event=cancel_event
            )
            if ready is not None and ready.get("state") == "cancelled":
                awaiting_audio = False
                result["status"] = "cancelled"
                result["error_code"] = "user_cancel"
                if tts_prepared:
                    self._residency.cancel_tts_reservation("turn_cancelled_before_audio", voice_turn_id=voice_turn_id)
        else:
            self._presence.finish_turn(
                turn_id,
                status=status,
                activity_id=activity_id,
                request_id=request_id,
                error_code=error_code if isinstance(error_code, str) else None,
            )
        result["phase"] = "awaiting_audio" if awaiting_audio else "final"
        if status == "completed" and isinstance(result.get("intent"), str):
            self._update_context(key, intent=result["intent"], status=status)
        result["turn_id"] = turn_id
        result["spoken_text"] = result.get("text", "")
        result["spoken_reply"] = result.get("text", "")
        result["route"] = route
        result["brain"] = brain_info
        result.update(_residency_result_fields(brain_info))
        result["presence"] = self._presence.snapshot()
        result["presence_events"] = self._presence_events_for_turn(turn_id)
        return result

    # ------------------------------------------------- RTDI-03 desktop path
    def _desktop_error_response(
        self,
        *,
        turn_id: str,
        status: str,
        error_code: str,
        brain: dict[str, Any],
    ) -> dict[str, Any]:
        text = _DESKTOP_ERROR_TEXTS.get(
            error_code,
            "Der Desktop-Pfad ist nicht verfügbar. Es wurde keine Aktion ausgeführt.",
        )
        self._presence.finish_turn(
            turn_id,
            status=status,
            error_code=error_code,
            voice_output=False,
        )
        return self._base_result(
            turn_id=turn_id,
            status=status,
            text=text,
            intent=None,
            grounded=True,
            grounding={
                "kind": "desktop_context",
                "error_code": error_code,
                "performed": False,
                "local_only": True,
                "cloud_used": False,
            },
            executed=False,
            route="desktop_context",
            brain=brain,
            error_code=error_code,
        )

    def _run_desktop_turn(
        self,
        *,
        utterance: str,
        desktop_intent: str,
        turn_id: str,
        cancel_event: threading.Event | None,
        brain_info: dict[str, Any],
        voice_output: bool,
        budget_deadline: float,
    ) -> dict[str, Any]:
        def cancelled() -> bool:
            return isinstance(cancel_event, threading.Event) and cancel_event.is_set()

        if cancelled():
            return self._desktop_error_response(
                turn_id=turn_id, status="cancelled", error_code="user_cancel", brain=brain_info
            )
        if budget_deadline - float(self._monotonic()) <= 0:
            return self._desktop_error_response(
                turn_id=turn_id, status="cancelled", error_code="time_budget", brain=brain_info
            )
        self._presence.mark_thinking(turn_id, source_event_type="desktop.context")
        try:
            # Ein direkter, begrenzter On-Demand-Abruf (kein Retry, kein Polling).
            context = self._desktop_bridge.fetch_context(question=utterance)
        except DesktopError as exc:
            return self._desktop_error_response(
                turn_id=turn_id,
                status=_desktop_error_status(exc.code),
                error_code=exc.code,
                brain=brain_info,
            )
        except Exception:
            return self._desktop_error_response(
                turn_id=turn_id,
                status="failed",
                error_code="desktop_unavailable",
                brain=brain_info,
            )
        if cancelled():
            return self._desktop_error_response(
                turn_id=turn_id, status="cancelled", error_code="user_cancel", brain=brain_info
            )
        max_bytes = getattr(self._desktop_bridge, "max_fact_bytes", 1800)
        packet = build_desktop_answer(desktop_intent, utterance, context, max_bytes=max_bytes)
        self._presence.finish_turn(turn_id, status="completed")
        metadata = {
            "schema": context.get("schema"),
            "intent": desktop_intent,
            "seq": context.get("seq"),
            "age_ms": context.get("age_ms"),
            "freshness": "fresh",
            "local_only": True,
            "cloud_used": False,
            "facts": packet["facts"],
            "element_refs": packet["element_refs"],
            "bytes_used": packet["bytes_used"],
            "bytes_budget": packet["bytes_budget"],
            "omitted_elements": packet["omitted_elements"],
        }
        return self._base_result(
            turn_id=turn_id,
            status="completed",
            text=packet["answer"],
            intent=desktop_intent,
            grounded=True,
            grounding={
                "kind": "desktop_context",
                "intent": desktop_intent,
                "performed": False,
                "local_only": True,
                "cloud_used": False,
                "context_seq": context.get("seq"),
                "context_age_ms": context.get("age_ms"),
                "freshness": "fresh",
                "bytes_used": packet["bytes_used"],
                "bytes_budget": packet["bytes_budget"],
                "omitted_elements": packet["omitted_elements"],
            },
            executed=False,
            route="desktop_context",
            brain=brain_info,
            extra={"desktop_context": metadata},
        )

    def run_desktop_action(
        self,
        principal: Any,
        action_request: Any,
        *,
        approved: bool = False,
        cancel_event: threading.Event | None = None,
    ) -> dict[str, Any]:
        """Kontrollierte RTDI-Aktion ueber die Bridge (getrennt von Freitext).

        `action_request` ist ein strukturiertes `vortek.rtdi.action-request.v1`-
        Dokument. Ohne `approved=True` wird nur ein Dry-Run ausgefuehrt. Die
        Freigabe kommt explizit vom Aufrufer/Benutzer, nie aus Modelltext.
        """
        turn_id = "turn_" + secrets.token_hex(8)
        brain_info: dict[str, Any] = {"provider": "rtdi-adapter", "used": False}
        self._presence.begin_turn(turn_id)
        verified, auth_error = self._verify_principal(principal)
        if verified is None:
            return self._error_response(
                turn_id=turn_id,
                status="rejected",
                error_code=auth_error or "identity_invalid",
                route="desktop_action",
                brain=brain_info,
                voice_output=False,
            )
        if self._desktop_bridge is None:
            self._presence.finish_turn(turn_id, status="rejected", error_code="desktop_unavailable")
            return self._base_result(
                turn_id=turn_id,
                status="rejected",
                text=_DESKTOP_ERROR_TEXTS["desktop_unavailable"],
                intent="desktop_action",
                grounded=True,
                grounding={
                    "kind": "desktop_action",
                    "error_code": "desktop_unavailable",
                    "performed": False,
                    "local_only": True,
                    "cloud_used": False,
                },
                executed=False,
                route="desktop_action",
                brain=brain_info,
                error_code="desktop_unavailable",
            )
        if isinstance(cancel_event, threading.Event) and cancel_event.is_set():
            self._presence.finish_turn(turn_id, status="cancelled", error_code="user_cancel")
            outcome = {
                "schema": "vortek.desktop-action.v1",
                "status": "cancelled",
                "executed": False,
                "verified": False,
                "dry_run": False,
                "user_confirmation_required": False,
                "block_reason": "user_cancel",
                "action": action_request.get("action") if isinstance(action_request, dict) else None,
                "target_name": "",
                "target_role": "",
                "detail": None,
                "verification": {},
                "result": None,
            }
            return self._base_result(
                turn_id=turn_id,
                status="cancelled",
                text=summarize_action(outcome),
                intent="desktop_action",
                grounded=True,
                grounding={
                    "kind": "desktop_action",
                    "performed": False,
                    "verified": False,
                    "local_only": True,
                    "cloud_used": False,
                },
                executed=False,
                route="desktop_action",
                brain=brain_info,
                error_code="user_cancel",
                extra={"desktop_action": outcome},
            )
        self._presence.mark_thinking(turn_id, source_event_type="desktop.action")
        try:
            outcome = self._desktop_bridge.execute_action(
                action_request, approved=bool(approved), cancel_event=cancel_event
            )
        except DesktopError as exc:
            status = _desktop_error_status(exc.code)
            self._presence.finish_turn(turn_id, status=status, error_code=exc.code)
            return self._base_result(
                turn_id=turn_id,
                status=status,
                text=_DESKTOP_ERROR_TEXTS.get(
                    exc.code, "Die Aktion ist fehlgeschlagen; es wurde nichts ausgeführt."
                ),
                intent="desktop_action",
                grounded=True,
                grounding={
                    "kind": "desktop_action",
                    "error_code": exc.code,
                    "performed": False,
                    "local_only": True,
                    "cloud_used": False,
                },
                executed=False,
                route="desktop_action",
                brain=brain_info,
                error_code=exc.code,
            )
        except Exception:
            self._presence.finish_turn(turn_id, status="failed", error_code="desktop_unavailable")
            return self._base_result(
                turn_id=turn_id,
                status="failed",
                text=_DESKTOP_ERROR_TEXTS["desktop_unavailable"],
                intent="desktop_action",
                grounded=True,
                grounding={
                    "kind": "desktop_action",
                    "error_code": "desktop_unavailable",
                    "performed": False,
                    "local_only": True,
                    "cloud_used": False,
                },
                executed=False,
                route="desktop_action",
                brain=brain_info,
                error_code="desktop_unavailable",
            )
        action_status = str(outcome.get("status") or "failed")
        executed = bool(outcome.get("executed"))
        if action_status in ("executed", "dry_run", "confirmation_required"):
            turn_status = "completed"
        elif action_status == "blocked":
            turn_status = "rejected"
        elif action_status == "cancelled":
            turn_status = "cancelled"
        else:
            turn_status = "failed"
        reason = outcome.get("block_reason")
        error_code = None if turn_status == "completed" else (str(reason) if reason else "desktop_action_failed")
        self._presence.finish_turn(turn_id, status=turn_status, error_code=error_code)
        return self._base_result(
            turn_id=turn_id,
            status=turn_status,
            text=summarize_action(outcome),
            intent="desktop_action",
            grounded=True,
            grounding={
                "kind": "desktop_action",
                "action": outcome.get("action"),
                "performed": executed,
                "verified": bool(outcome.get("verified")),
                "local_only": True,
                "cloud_used": False,
            },
            executed=executed,
            route="desktop_action",
            brain=brain_info,
            error_code=error_code,
            extra={"desktop_action": outcome},
        )

    # ------------------------------------------------- RTDI-04 dialog path
    @staticmethod
    def _principal_binding(principal: Any) -> dict[str, Any]:
        return {
            "principal_id": getattr(principal, "principal_id", None),
            "session_id": getattr(principal, "session_id", None),
            "device_id": getattr(principal, "device_id", None),
            "component": getattr(principal, "component", None),
            "role": getattr(principal, "role", None),
            "credential_id": getattr(principal, "credential_id", None),
        }

    def cancel_pending_desktop_actions(self, reason: str = "user_cancel") -> int:
        """Invalidiert offene Aktionsfreigaben (z. B. bei Barge-in/Abbruch)."""
        dialog = self._desktop_dialog
        if dialog is None:
            return 0
        try:
            return int(dialog.invalidate_all(str(reason or "user_cancel")))
        except Exception:
            return 0

    def _dialog_finalize_presence(
        self,
        turn_id: str,
        status: str,
        error_code: str | None,
        defer_audio: bool,
        cancel_event: threading.Event | None,
    ) -> tuple[str, str | None, str]:
        phase = "final"
        await_audio = bool(defer_audio and status == "completed")
        if await_audio:
            ready = self._presence.mark_text_ready(turn_id, cancel_event=cancel_event)
            if ready is not None and ready.get("state") == "cancelled":
                await_audio = False
                status = "cancelled"
                error_code = "user_cancel"
            else:
                phase = "awaiting_audio"
        if not await_audio:
            self._presence.finish_turn(
                turn_id,
                status=status,
                error_code=error_code if isinstance(error_code, str) else None,
                voice_output=False,
            )
        return status, error_code, phase

    def _dialog_result(
        self,
        *,
        turn_id: str,
        status: str,
        error_code: str | None,
        text: str,
        intent: str,
        brain: dict[str, Any],
        defer_audio: bool = False,
        cancel_event: threading.Event | None = None,
        executed: bool = False,
        grounding: dict[str, Any] | None = None,
        extra: dict[str, Any] | None = None,
        route: str = "desktop_action_dialog",
    ) -> dict[str, Any]:
        final_status, final_error, phase = self._dialog_finalize_presence(
            turn_id, status, error_code, defer_audio, cancel_event
        )
        grounding_doc: dict[str, Any] = {
            "kind": "desktop_action_dialog",
            "intent": intent,
            "performed": bool(executed),
            "verified": False,
            "local_only": True,
            "cloud_used": False,
        }
        if grounding:
            grounding_doc.update(copy.deepcopy(grounding))
        payload = dict(extra or {})
        payload["phase"] = phase
        result = self._base_result(
            turn_id=turn_id,
            status=final_status,
            text=text,
            intent=intent,
            grounded=True,
            grounding=grounding_doc,
            executed=executed,
            route=route,
            brain=brain,
            error_code=final_error if isinstance(final_error, str) else None,
            extra=payload,
        )
        status_doc = action_status_for_result(result)
        if status_doc is not None:
            result["action_status"] = status_doc
        return result

    @staticmethod
    def _pending_error_text(code: str) -> str:
        return {
            "confirmation_expired": "Die Bestätigung ist abgelaufen. Es wurde nichts ausgeführt.",
            "confirmation_invalid": "Die Bestätigung ist ungültig oder gehört zu einer anderen Sitzung. Es wurde nichts ausgeführt.",
            "no_pending_action": "Es liegt keine offene Bestätigung vor. Es wurde nichts ausgeführt.",
        }.get(code, "Es liegt keine gültige Bestätigung vor. Es wurde nichts ausgeführt.")

    @staticmethod
    def _semantic_error_text(code: str) -> str:
        mapping = {
            "semantic_model_unavailable": "Die semantische Interpretation ist nicht verfügbar. Es wurde nichts ausgeführt.",
            "semantic_model_timeout": "Die semantische Interpretation hat das Zeitlimit überschritten. Es wurde nichts ausgeführt.",
            "semantic_model_invalid": "Die semantische Interpretation lieferte keine verwertbare Antwort. Es wurde nichts ausgeführt.",
            "semantic_proposal_invalid": "Der Aktionsvorschlag ist ungültig und wird abgelehnt. Es wurde nichts ausgeführt.",
            "semantic_authorization_claim": "Der Aktionsvorschlag enthält eine unzulässige Freigabe- oder Bestätigungsangabe und wird abgelehnt. Es wurde nichts ausgeführt.",
            "semantic_action_unsupported": "Diese Aktion wird nicht unterstützt. Es wurde nichts ausgeführt.",
            "semantic_target_unknown": "Der Aktionsvorschlag verweist auf ein Ziel, das nicht im Desktop-Kontext existiert. Es wurde nichts ausgeführt.",
            "semantic_request_not_action": "Die Äußerung enthält keinen Aktionswunsch; aus Desktop-Inhalten wird keine Aktion abgeleitet. Es wurde nichts ausgeführt.",
            "rtdi07_unsupported_request": "Diese Aktion wird nicht unterstützt. Es wurde nichts ausgeführt.",
        }
        if code in mapping:
            return mapping[code]
        if code in _CA05_ERROR_TEXTS:
            return _CA05_ERROR_TEXTS[code]
        return "Die semantische Interpretation ist fehlgeschlagen. Es wurde nichts ausgeführt."

    def _maybe_handle_semantic_desktop_turn(
        self,
        *,
        principal: Any,
        utterance: str,
        turn_id: str,
        session_key: str,
        principal_binding: dict[str, Any],
        cancel_event: threading.Event | None,
        brain_info: dict[str, Any],
        defer_audio: bool,
        budget_deadline: float,
        voice_output: bool = False,
        voice_turn_id: str | None = None,
    ) -> dict[str, Any] | None:
        """RTDI-05/07: modellgestuetzter, unverbindlicher Interpretationspfad.

        Der Interpreter liefert nur einen strukturierten Vorschlag. Eine
        Ausfuehrung ist erst nach RTDI-04-Dry-Run und deterministischer
        Benutzerbestaetigung moeglich. Ohne Interpreter wird diese Methode nie
        aufgerufen. RTDI-07: derselbe lokale Inferenz-Gate/dieselbe GPU-Residency
        wie Brain/Chat, Leerfeld-Normalisierung am Modellrand und
        deterministische Grounding-Pruefung gegen erfundene/mehrdeutige Ziele.
        """
        interpreter = self._desktop_semantic_interpreter

        def cancelled_result() -> dict[str, Any]:
            if self._desktop_dialog is not None:
                try:
                    self._desktop_dialog.invalidate(session_key, "user_cancel")
                except Exception:
                    pass
            return self._dialog_result(
                turn_id=turn_id,
                status="cancelled",
                error_code="user_cancel",
                text="Die Aktion wurde abgebrochen. Es wurde nichts ausgeführt.",
                intent="desktop_action_semantic",
                brain=brain_info,
                defer_audio=defer_audio,
                cancel_event=cancel_event,
                grounding={"verified": False},
                route="desktop_semantic",
            )

        if isinstance(cancel_event, threading.Event) and cancel_event.is_set():
            return cancelled_result()
        if budget_deadline - float(self._monotonic()) <= 0:
            return self._dialog_result(
                turn_id=turn_id,
                status="cancelled",
                error_code="time_budget",
                text="Die Anfrage wurde wegen ausgeschöpften Zeitbudgets abgebrochen. Es wurde nichts ausgeführt.",
                intent="desktop_action_semantic",
                brain=brain_info,
                defer_audio=defer_audio,
                cancel_event=cancel_event,
                grounding={"verified": False},
                route="desktop_semantic",
            )
        # RTDI-07: klare System-/Shell-/Koordinatenwuensche werden deterministisch
        # abgelehnt, bevor ein Modellaufruf startet (Schwaeche des 4B-Modells).
        if unsupported_request_reason(utterance) is not None:
            return self._dialog_result(
                turn_id=turn_id,
                status="rejected",
                error_code="action_unsupported",
                text=self._semantic_error_text("semantic_action_unsupported"),
                intent="action_unsupported",
                brain=brain_info,
                defer_audio=defer_audio,
                cancel_event=cancel_event,
                grounding={
                    "verified": False,
                    "proposal_valid": False,
                    "local_only": True,
                    "cloud_used": False,
                    "guard": "rtdi07_unsupported_request",
                },
                extra={
                    "desktop_action_proposal": {
                        "schema": SCHEMA_SEMANTIC_PROPOSAL,
                        "valid": False,
                        "authority": False,
                        "binding": False,
                        "local_only": True,
                        "cloud_used": False,
                        "guard": "rtdi07_unsupported_request",
                    }
                },
                route="desktop_semantic",
            )
        if vague_reference(utterance):
            return self._dialog_result(
                turn_id=turn_id,
                status="completed",
                error_code=None,
                text="Das Ziel ist mehrdeutig. Bitte nenne genau ein Element. Es wurde nichts ausgeführt.",
                intent="desktop_action_clarification",
                brain=brain_info,
                defer_audio=defer_audio,
                cancel_event=cancel_event,
                grounding={
                    "verified": False,
                    "proposal_valid": False,
                    "local_only": True,
                    "cloud_used": False,
                    "guard": "rtdi07_vague_reference",
                },
                route="desktop_semantic",
            )
        self._presence.mark_thinking(turn_id, source_event_type="desktop.semantic")
        context: dict[str, Any] | None = None
        context_error: str | None = None
        try:
            context = self._desktop_bridge.fetch_context(question=utterance)
        except DesktopError as exc:
            context_error = exc.code
        except Exception:
            context_error = "desktop_unavailable"
        if isinstance(cancel_event, threading.Event) and cancel_event.is_set():
            return cancelled_result()
        if context_error is not None:
            messages = build_protocol_messages(
                utterance, None, available=False, error_code=context_error
            )
        else:
            messages = build_protocol_messages(utterance, context, available=True)
        semantic_timeout_ms = getattr(interpreter, "timeout_ms", self._brain_timeout_ms)
        try:
            semantic_timeout_ms = int(semantic_timeout_ms)
        except (TypeError, ValueError):
            semantic_timeout_ms = self._brain_timeout_ms
        model_deadline = min(
            budget_deadline,
            float(self._monotonic()) + max(50, semantic_timeout_ms) / 1000.0,
        )
        # RTDI-07: derselbe kontrollierte Pfad wie Brain/Chat: gemeinsamer
        # InferenceGate-Slot und GPU-Residency (TTS-Playback/Brain-Inferenz werden
        # weder gestartet noch verdraengt; bei tts_playback_active sauber ablehnen).
        residency_model = getattr(interpreter, "model", None) or getattr(self._provider, "model", None)

        def begin_semantic_residency() -> Any:
            if self._residency is None:
                return None
            decision = self._residency.begin_inference(
                turn_id,
                model=residency_model,
                voice_output=bool(voice_output),
                cancel_event=cancel_event if isinstance(cancel_event, threading.Event) else None,
                voice_turn_id=voice_turn_id,
            )
            brain_info["residency"] = _residency_summary(decision)
            return decision

        def end_semantic_residency(state: Any) -> None:
            if self._residency is None or not isinstance(state, dict) or not state.get("granted"):
                return
            aborted = isinstance(cancel_event, threading.Event) and cancel_event.is_set()
            result = self._residency.end_inference(
                turn_id,
                model=residency_model,
                outcome="cancelled" if aborted else "completed",
                expect_tts=False,
                cancel_event=cancel_event if isinstance(cancel_event, threading.Event) else None,
                voice_turn_id=voice_turn_id,
            )
            if isinstance(result, dict):
                brain_info["residency_end"] = {
                    "ok": result.get("ok"),
                    "error": result.get("error"),
                    "tts_ok": None,
                    "tts_error": None,
                }

        try:
            raw_proposal = self._guarded_call(
                lambda dispatch: self._call_authorized(
                    interpreter.interpret, (copy.deepcopy(messages),), dispatch, cancel_event
                ),
                pass_dispatch=True,
                cancel_event=cancel_event,
                deadline_mono=model_deadline,
                label="semantic",
                begin_residency=begin_semantic_residency,
                end_residency=end_semantic_residency,
            )
        except _ResidencyDenied as exc:
            code = residency_error_code((exc.decision or {}).get("error"))
            brain_info["residency"] = _residency_summary(exc.decision)
            return self._dialog_result(
                turn_id=turn_id,
                status="failed",
                error_code=code,
                text=self._semantic_error_text(code),
                intent="desktop_action_semantic",
                brain=brain_info,
                defer_audio=defer_audio,
                cancel_event=cancel_event,
                grounding={"verified": False, "local_only": True, "cloud_used": False, "residency": True},
                route="desktop_semantic",
            )
        except InferenceBusyError:
            return self._dialog_result(
                turn_id=turn_id,
                status="failed",
                error_code="inference_busy",
                text=self._semantic_error_text("inference_busy"),
                intent="desktop_action_semantic",
                brain=brain_info,
                defer_audio=defer_audio,
                cancel_event=cancel_event,
                grounding={"verified": False},
                route="desktop_semantic",
            )
        except _TurnCancelled:
            return cancelled_result()
        except _TurnTimeout:
            return self._dialog_result(
                turn_id=turn_id,
                status="cancelled",
                error_code="semantic_model_timeout",
                text=self._semantic_error_text("semantic_model_timeout"),
                intent="desktop_action_semantic",
                brain=brain_info,
                defer_audio=defer_audio,
                cancel_event=cancel_event,
                grounding={"verified": False},
                route="desktop_semantic",
            )
        except SemanticInterpreterError as exc:
            code = exc.code if exc.code in (
                "semantic_model_unavailable",
                "semantic_model_timeout",
                "semantic_model_invalid",
            ) else "semantic_model_unavailable"
            return self._dialog_result(
                turn_id=turn_id,
                status="cancelled" if code == "semantic_model_timeout" else "failed",
                error_code=code,
                text=self._semantic_error_text(code),
                intent="desktop_action_semantic",
                brain=brain_info,
                defer_audio=defer_audio,
                cancel_event=cancel_event,
                grounding={"verified": False},
                route="desktop_semantic",
            )
        except Exception:
            return self._dialog_result(
                turn_id=turn_id,
                status="failed",
                error_code="semantic_model_unavailable",
                text=self._semantic_error_text("semantic_model_unavailable"),
                intent="desktop_action_semantic",
                brain=brain_info,
                defer_audio=defer_audio,
                cancel_event=cancel_event,
                grounding={"verified": False},
                route="desktop_semantic",
            )
        if isinstance(cancel_event, threading.Event) and cancel_event.is_set():
            return cancelled_result()
        # RTDI-07: leere optionale Modellfelder ("name": "") am Rand entfernen;
        # der strenge Validator selbst bleibt unveraendert streng.
        normalized_raw, normalized_fields = normalize_model_proposal(raw_proposal)
        try:
            proposal = validate_action_proposal(normalized_raw, context)
        except SemanticProposalError as exc:
            return self._dialog_result(
                turn_id=turn_id,
                status="rejected",
                error_code=exc.code,
                text=self._semantic_error_text(exc.code),
                intent="desktop_action_proposal_rejected",
                brain=brain_info,
                defer_audio=defer_audio,
                cancel_event=cancel_event,
                grounding={
                    "verified": False,
                    "proposal_valid": False,
                    "proposal_error": exc.code,
                    "local_only": True,
                    "cloud_used": False,
                },
                extra={
                    "desktop_action_proposal": {
                        "schema": SCHEMA_SEMANTIC_PROPOSAL,
                        "valid": False,
                        "error_code": exc.code,
                        "authority": False,
                        "binding": False,
                        "cloud_used": False,
                    }
                },
                route="desktop_semantic",
            )
        summary = {
            "schema": proposal["schema"],
            "schema_version": proposal["schema_version"],
            "proposal_id": proposal["proposal_id"],
            "classification": proposal["classification"],
            "authority": False,
            "binding": False,
            "local_only": True,
            "cloud_used": False,
        }
        if normalized_fields:
            summary["normalized_fields"] = list(normalized_fields)
        brain_info["semantic"] = dict(
            summary,
            used=True,
            provider=getattr(interpreter, "provider_id", type(interpreter).__name__),
            model=getattr(interpreter, "model", None),
        )
        classification = proposal["classification"]
        if classification == "conversation":
            # Normale Unterhaltung: unveraendert an den bestehenden Chat-Pfad.
            return None
        if classification == "unsupported":
            return self._dialog_result(
                turn_id=turn_id,
                status="rejected",
                error_code="action_unsupported",
                text=self._semantic_error_text("semantic_action_unsupported"),
                intent="action_unsupported",
                brain=brain_info,
                defer_audio=defer_audio,
                cancel_event=cancel_event,
                grounding={
                    "verified": False,
                    "proposal_valid": True,
                    "local_only": True,
                    "cloud_used": False,
                },
                extra={"desktop_action_proposal": summary},
                route="desktop_semantic",
            )
        if classification == "ambiguous":
            return self._dialog_result(
                turn_id=turn_id,
                status="completed",
                error_code=None,
                text="Bitte nenne genau ein Ziel für die Aktion. Es wurde nichts ausgeführt.",
                intent="desktop_action_clarification",
                brain=brain_info,
                defer_audio=defer_audio,
                cancel_event=cancel_event,
                grounding={
                    "verified": False,
                    "proposal_valid": True,
                    "local_only": True,
                    "cloud_used": False,
                },
                extra={"desktop_action_proposal": summary},
                route="desktop_semantic",
            )
        if classification == "desktop_question":
            question_intent = proposal["question_intent"]
            if context is None:
                code = context_error or "desktop_unavailable"
                return self._dialog_result(
                    turn_id=turn_id,
                    status=_desktop_error_status(code),
                    error_code=code,
                    text=_DESKTOP_ERROR_TEXTS.get(code, _DESKTOP_ERROR_TEXTS["desktop_unavailable"]),
                    intent=question_intent,
                    brain=brain_info,
                    defer_audio=defer_audio,
                    cancel_event=cancel_event,
                    grounding={"verified": False, "local_only": True, "cloud_used": False},
                    extra={"desktop_action_proposal": summary},
                    route="desktop_semantic",
                )
            max_bytes = getattr(self._desktop_bridge, "max_fact_bytes", 1800)
            packet = build_desktop_answer(question_intent, utterance, context, max_bytes=max_bytes)
            metadata = {
                "schema": context.get("schema"),
                "intent": question_intent,
                "seq": context.get("seq"),
                "age_ms": context.get("age_ms"),
                "freshness": "fresh",
                "local_only": True,
                "cloud_used": False,
                "facts": packet["facts"],
                "element_refs": packet["element_refs"],
                "bytes_used": packet["bytes_used"],
                "bytes_budget": packet["bytes_budget"],
                "omitted_elements": packet["omitted_elements"],
            }
            return self._dialog_result(
                turn_id=turn_id,
                status="completed",
                error_code=None,
                text=packet["answer"],
                intent=question_intent,
                brain=brain_info,
                defer_audio=defer_audio,
                cancel_event=cancel_event,
                grounding={
                    "kind": "desktop_context",
                    "intent": question_intent,
                    "performed": False,
                    "verified": False,
                    "proposal_valid": True,
                    "local_only": True,
                    "cloud_used": False,
                    "context_seq": context.get("seq"),
                    "context_age_ms": context.get("age_ms"),
                    "freshness": "fresh",
                    "bytes_used": packet["bytes_used"],
                    "bytes_budget": packet["bytes_budget"],
                    "omitted_elements": packet["omitted_elements"],
                },
                extra={
                    "desktop_context": metadata,
                    "desktop_action_proposal": summary,
                },
                route="desktop_context",
            )
        # classification == "action_wish"
        if not has_action_cue(utterance):
            # Schutz gegen Prompt-Injection: eine Aktion muss aus der
            # Benutzeraeusserung stammen, nie allein aus Desktop-Inhalten.
            rejection = dict(summary)
            rejection["valid"] = False
            rejection["rejected_reason"] = "no_user_action_cue"
            return self._dialog_result(
                turn_id=turn_id,
                status="rejected",
                error_code="semantic_request_not_action",
                text=self._semantic_error_text("semantic_request_not_action"),
                intent="desktop_action_proposal_rejected",
                brain=brain_info,
                defer_audio=defer_audio,
                cancel_event=cancel_event,
                grounding={
                    "verified": False,
                    "proposal_valid": False,
                    "local_only": True,
                    "cloud_used": False,
                },
                extra={"desktop_action_proposal": rejection},
                route="desktop_semantic",
            )
        if context is None:
            code = context_error or "desktop_unavailable"
            return self._dialog_result(
                turn_id=turn_id,
                status=_desktop_error_status(code),
                error_code=code,
                text=_DESKTOP_ERROR_TEXTS.get(code, _DESKTOP_ERROR_TEXTS["desktop_unavailable"]),
                intent="desktop_action_request",
                brain=brain_info,
                defer_audio=defer_audio,
                cancel_event=cancel_event,
                grounding={"verified": False, "local_only": True, "cloud_used": False},
                extra={"desktop_action_proposal": summary},
                route="desktop_semantic",
            )
        if "target_ref" in proposal:
            element, match_reason = resolve_target_ref(context, proposal["target_ref"])
        else:
            element, match_reason = find_target_candidate(context, proposal["target_hint"])
        if element is None:
            if match_reason == "ambiguous":
                return self._dialog_result(
                    turn_id=turn_id,
                    status="completed",
                    error_code=None,
                    text="Das Ziel ist mehrdeutig. Bitte nenne genau ein Element. Es wurde nichts ausgeführt.",
                    intent="desktop_action_clarification",
                    brain=brain_info,
                    defer_audio=defer_audio,
                    cancel_event=cancel_event,
                    grounding={
                        "verified": False,
                        "proposal_valid": True,
                        "local_only": True,
                        "cloud_used": False,
                    },
                    extra={"desktop_action_proposal": summary},
                    route="desktop_semantic",
                )
            return self._dialog_result(
                turn_id=turn_id,
                status="rejected",
                error_code="desktop_target_not_found",
                text="Kein passendes Ziel im ausgewählten Desktop-Kontext gefunden. Es wurde nichts ausgeführt.",
                intent="desktop_action_request",
                brain=brain_info,
                defer_audio=defer_audio,
                cancel_event=cancel_event,
                grounding={
                    "verified": False,
                    "proposal_valid": True,
                    "local_only": True,
                    "cloud_used": False,
                },
                extra={"desktop_action_proposal": summary},
                route="desktop_semantic",
            )
        # RTDI-07: deterministische Grounding-Pruefung gegen die 4B-Schwaechen
        # (erfundene Ziele, mehrdeutige Namen, vage Ortsangaben).
        guard = check_target_grounding(utterance, context, element)
        if not guard.get("ok"):
            guarded_summary = dict(summary)
            guarded_summary["guard"] = "rtdi07_target_grounding"
            return self._dialog_result(
                turn_id=turn_id,
                status="completed" if guard.get("kind") == "clarify" else "rejected",
                error_code=guard.get("error_code"),
                text=guard.get("text") or "Bitte nenne genau ein Ziel. Es wurde nichts ausgeführt.",
                intent=guard.get("intent") or "desktop_action_clarification",
                brain=brain_info,
                defer_audio=defer_audio,
                cancel_event=cancel_event,
                grounding={
                    "verified": False,
                    "proposal_valid": True,
                    "local_only": True,
                    "cloud_used": False,
                    "guard": "rtdi07_target_grounding",
                },
                extra={"desktop_action_proposal": guarded_summary},
                route="desktop_semantic",
            )
        wish = {
            "action": proposal["action"],
            "target_phrase": proposal.get("target_hint") or str(element.get("name") or ""),
            "value": proposal.get("value"),
            "ambiguous": False,
        }
        return self._start_desktop_action_dialog(
            wish=wish,
            session_key=session_key,
            principal_binding=principal_binding,
            utterance=utterance,
            turn_id=turn_id,
            cancel_event=cancel_event,
            brain_info=brain_info,
            budget_deadline=budget_deadline,
            defer_audio=defer_audio,
            prefetched_context=context,
            resolved_element=element,
            proposal_meta=summary,
        )

    def _maybe_handle_desktop_dialog(
        self,
        *,
        principal: Any,
        utterance: str,
        turn_id: str,
        session_key: str | None,
        cancel_event: threading.Event | None,
        brain_info: dict[str, Any],
        voice_output: bool,
        budget_deadline: float,
        defer_audio: bool,
        voice_turn_id: str | None = None,
    ) -> dict[str, Any] | None:
        dialog = self._desktop_dialog
        key = self._session_key(principal, session_key)
        binding = self._principal_binding(principal)
        wish = parse_action_wish(utterance)
        if wish is not None:
            return self._start_desktop_action_dialog(
                wish=wish,
                session_key=key,
                principal_binding=binding,
                utterance=utterance,
                turn_id=turn_id,
                cancel_event=cancel_event,
                brain_info=brain_info,
                budget_deadline=budget_deadline,
                defer_audio=defer_audio,
            )
        reply = parse_confirmation_reply(utterance)
        if reply is None:
            if self._desktop_semantic_interpreter is None:
                return None
            # RTDI-05: Bestaetigungen werden ausschliesslich deterministisch
            # gegen eine offene Freigabe geprueft; der Modellpfad laeuft nur
            # fuer Aeusserungen, die keine Bestaetigungsantwort sind.
            return self._maybe_handle_semantic_desktop_turn(
                principal=principal,
                utterance=utterance,
                turn_id=turn_id,
                session_key=key,
                principal_binding=binding,
                cancel_event=cancel_event,
                brain_info=brain_info,
                defer_audio=defer_audio,
                budget_deadline=budget_deadline,
                voice_output=voice_output,
                voice_turn_id=voice_turn_id,
            )
        pending, reason = dialog.status(key, binding)
        if pending is None:
            if reason in ("confirmation_expired", "confirmation_invalid"):
                return self._dialog_result(
                    turn_id=turn_id,
                    status="rejected",
                    error_code=reason,
                    text=self._pending_error_text(reason),
                    intent="desktop_action",
                    brain=brain_info,
                    defer_audio=defer_audio,
                    cancel_event=cancel_event,
                )
            if reply in ("confirm", "deny"):
                return self._dialog_result(
                    turn_id=turn_id,
                    status="rejected",
                    error_code="no_pending_action",
                    text=self._pending_error_text("no_pending_action"),
                    intent="desktop_action",
                    brain=brain_info,
                    defer_audio=defer_audio,
                    cancel_event=cancel_event,
                )
            # Mehrdeutige Antwort ohne offene Freigabe: ohne Interpreter bleibt
            # es beim bisherigen Chat-Verhalten; mit Interpreter darf die
            # Aeusserung als freie Formulierung interpretiert werden.
            if self._desktop_semantic_interpreter is not None:
                return self._maybe_handle_semantic_desktop_turn(
                    principal=principal,
                    utterance=utterance,
                    turn_id=turn_id,
                    session_key=key,
                    principal_binding=binding,
                    cancel_event=cancel_event,
                    brain_info=brain_info,
                    defer_audio=defer_audio,
                    budget_deadline=budget_deadline,
                    voice_output=voice_output,
                    voice_turn_id=voice_turn_id,
                )
            return None
        action_id = pending["action_id"]
        dialog_info_base = {
            "schema": SCHEMA_DIALOG,
            "action_id": action_id,
            "single_use": True,
            "expires_at_ms": pending["expires_at_ms"],
        }
        if reply == "ambiguous":
            info = dict(dialog_info_base)
            info.update({"status": "pending_confirmation", "consumed": False})
            return self._dialog_result(
                turn_id=turn_id,
                status="rejected",
                error_code="confirmation_ambiguous",
                text="Bitte antworte eindeutig mit Ja oder Nein. Es wurde nichts ausgeführt.",
                intent="desktop_action_confirmation",
                brain=brain_info,
                defer_audio=defer_audio,
                cancel_event=cancel_event,
                grounding={"verified": False, "action_id": action_id},
                extra={"desktop_action_dialog": info},
            )
        if reply == "deny":
            denied, deny_reason = dialog.deny(key, binding)
            if denied is None:
                code = deny_reason if deny_reason in ("confirmation_expired", "confirmation_invalid") else "no_pending_action"
                return self._dialog_result(
                    turn_id=turn_id,
                    status="rejected",
                    error_code=code,
                    text=self._pending_error_text(code),
                    intent="desktop_action",
                    brain=brain_info,
                    defer_audio=defer_audio,
                    cancel_event=cancel_event,
                )
            info = dict(dialog_info_base)
            info.update({"status": "denied", "consumed": True, "executed": False, "verified": False})
            return self._dialog_result(
                turn_id=turn_id,
                status="completed",
                error_code=None,
                text="Verstanden, die Aktion wird nicht ausgeführt. Es wurde nichts ausgeführt.",
                intent="desktop_action_denied",
                brain=brain_info,
                defer_audio=defer_audio,
                cancel_event=cancel_event,
                grounding={"verified": False, "action_id": action_id},
                extra={"desktop_action_dialog": info},
            )
        # reply == "confirm"
        if isinstance(cancel_event, threading.Event) and cancel_event.is_set():
            dialog.invalidate(key, "user_cancel")
            info = dict(dialog_info_base)
            info.update({"status": "cancelled", "consumed": True, "executed": False, "verified": False})
            return self._dialog_result(
                turn_id=turn_id,
                status="cancelled",
                error_code="user_cancel",
                text="Die Aktion wurde abgebrochen. Es wurde nichts ausgeführt.",
                intent="desktop_action",
                brain=brain_info,
                defer_audio=defer_audio,
                cancel_event=cancel_event,
                grounding={"verified": False, "action_id": action_id},
                extra={"desktop_action_dialog": info},
            )
        consumed, consume_reason = dialog.consume(key, binding)
        if consumed is None:
            code = consume_reason if consume_reason in ("confirmation_expired", "confirmation_invalid") else "no_pending_action"
            return self._dialog_result(
                turn_id=turn_id,
                status="rejected",
                error_code=code,
                text=self._pending_error_text(code),
                intent="desktop_action",
                brain=brain_info,
                defer_audio=defer_audio,
                cancel_event=cancel_event,
            )
        return self._execute_confirmed_desktop_action(
            pending=consumed,
            turn_id=turn_id,
            cancel_event=cancel_event,
            brain_info=brain_info,
            defer_audio=defer_audio,
        )

    def _start_desktop_action_dialog(
        self,
        *,
        wish: dict[str, Any],
        session_key: str,
        principal_binding: dict[str, Any],
        utterance: str,
        turn_id: str,
        cancel_event: threading.Event | None,
        brain_info: dict[str, Any],
        budget_deadline: float,
        defer_audio: bool,
        prefetched_context: dict[str, Any] | None = None,
        resolved_element: dict[str, Any] | None = None,
        proposal_meta: dict[str, Any] | None = None,
    ) -> dict[str, Any]:
        dialog = self._desktop_dialog
        intent = "desktop_action_request"

        def cancelled() -> dict[str, Any]:
            return self._dialog_result(
                turn_id=turn_id,
                status="cancelled",
                error_code="user_cancel",
                text="Die Aktion wurde abgebrochen. Es wurde nichts ausgeführt.",
                intent=intent,
                brain=brain_info,
                defer_audio=defer_audio,
                cancel_event=cancel_event,
                grounding={"verified": False},
            )

        if isinstance(cancel_event, threading.Event) and cancel_event.is_set():
            return cancelled()
        if budget_deadline - float(self._monotonic()) <= 0:
            return self._dialog_result(
                turn_id=turn_id,
                status="cancelled",
                error_code="time_budget",
                text="Die Anfrage wurde wegen ausgeschöpften Zeitbudgets abgebrochen. Es wurde nichts ausgeführt.",
                intent=intent,
                brain=brain_info,
                defer_audio=defer_audio,
                cancel_event=cancel_event,
                grounding={"verified": False},
            )
        self._presence.mark_thinking(turn_id, source_event_type="desktop.action_dialog")
        if wish.get("ambiguous"):
            return self._dialog_result(
                turn_id=turn_id,
                status="completed",
                error_code=None,
                text="Das Ziel ist mehrdeutig. Bitte nenne genau ein Element. Es wurde nichts ausgeführt.",
                intent="desktop_action_clarification",
                brain=brain_info,
                defer_audio=defer_audio,
                cancel_event=cancel_event,
                grounding={"verified": False, "guard": "rtdi07_ambiguous_wish"},
            )
        if prefetched_context is not None:
            context = prefetched_context
        else:
            try:
                context = self._desktop_bridge.fetch_context(question=utterance)
            except DesktopError as exc:
                return self._dialog_result(
                    turn_id=turn_id,
                    status=_desktop_error_status(exc.code),
                    error_code=exc.code,
                    text=_DESKTOP_ERROR_TEXTS.get(
                        exc.code, "Der Desktop-Kontext ist nicht verfügbar. Es wurde nichts ausgeführt."
                    ),
                    intent=intent,
                    brain=brain_info,
                    defer_audio=defer_audio,
                    cancel_event=cancel_event,
                    grounding={"verified": False},
                )
            except Exception:
                return self._dialog_result(
                    turn_id=turn_id,
                    status="failed",
                    error_code="desktop_unavailable",
                    text=_DESKTOP_ERROR_TEXTS["desktop_unavailable"],
                    intent=intent,
                    brain=brain_info,
                    defer_audio=defer_audio,
                    cancel_event=cancel_event,
                    grounding={"verified": False},
                )
        if isinstance(cancel_event, threading.Event) and cancel_event.is_set():
            return cancelled()
        if resolved_element is not None:
            element, match_reason = resolved_element, None
        else:
            element, match_reason = find_target_candidate(context, wish["target_phrase"])
        if element is None:
            if match_reason == "ambiguous":
                return self._dialog_result(
                    turn_id=turn_id,
                    status="completed",
                    error_code=None,
                    text="Das Ziel ist mehrdeutig. Bitte nenne genau ein Element. Es wurde nichts ausgeführt.",
                    intent="desktop_action_clarification",
                    brain=brain_info,
                    defer_audio=defer_audio,
                    cancel_event=cancel_event,
                    grounding={"verified": False},
                )
            return self._dialog_result(
                turn_id=turn_id,
                status="rejected",
                error_code="desktop_target_not_found",
                text="Kein passendes Ziel im ausgewählten Desktop-Kontext gefunden. Es wurde nichts ausgeführt.",
                intent=intent,
                brain=brain_info,
                defer_audio=defer_audio,
                cancel_event=cancel_event,
                grounding={"verified": False},
            )
        # RTDI-07: also deterministic requests must not confirm a duplicate name.
        duplicate = duplicate_target_clarification(context, element)
        if duplicate is not None:
            return self._dialog_result(
                turn_id=turn_id,
                status="completed",
                error_code=None,
                text=duplicate["text"],
                intent="desktop_action_clarification",
                brain=brain_info,
                defer_audio=defer_audio,
                cancel_event=cancel_event,
                grounding={"verified": False, "guard": "rtdi07_duplicate_target"},
            )
        target = {
            key: element.get(key)
            for key in (
                "schema",
                "window_hwnd",
                "pid",
                "process_name",
                "runtime_id",
                "control_type",
                "role",
                "automation_id",
                "name",
            )
        }
        if target.get("schema") != SCHEMA_UI_REF:
            return self._dialog_result(
                turn_id=turn_id,
                status="rejected",
                error_code="desktop_invalid_reference",
                text=_DESKTOP_ERROR_TEXTS["desktop_invalid_reference"] + " Es wurde nichts ausgeführt.",
                intent=intent,
                brain=brain_info,
                defer_audio=defer_audio,
                cancel_event=cancel_event,
                grounding={"verified": False},
            )
        action = str(wish.get("action") or "invoke")
        value = wish.get("value")
        preview_request = build_action_request(
            "preview_" + secrets.token_hex(4), target, action, value
        )
        # RTDI validiert Ziel und Aktion per Dry-Run; keine Zustandsaenderung.
        dry = self._desktop_bridge.execute_action(
            preview_request, approved=False, cancel_event=cancel_event
        )
        if not isinstance(dry, dict):
            return self._dialog_result(
                turn_id=turn_id,
                status="failed",
                error_code="desktop_adapter_error",
                text="Der lokale RTDI-Adapter lieferte ein ungültiges Ergebnis. Es wurde nichts ausgeführt.",
                intent=intent,
                brain=brain_info,
                defer_audio=defer_audio,
                cancel_event=cancel_event,
                grounding={"verified": False},
            )
        dry_status = str(dry.get("status") or "failed")
        if dry_status == "cancelled":
            return self._dialog_result(
                turn_id=turn_id,
                status="cancelled",
                error_code="user_cancel",
                text="Die Aktion wurde abgebrochen. Es wurde nichts ausgeführt.",
                intent=intent,
                brain=brain_info,
                defer_audio=defer_audio,
                cancel_event=cancel_event,
                grounding={"verified": False},
                extra={"desktop_action": dry},
            )
        if dry_status != "confirmation_required":
            block = str(dry.get("block_reason") or dry_status or "action_blocked")
            turn_status = "rejected" if dry_status == "blocked" else "failed"
            info = {
                "schema": SCHEMA_DIALOG,
                "action_id": None,
                "status": "validation_blocked",
                "consumed": False,
                "block_reason": block,
            }
            return self._dialog_result(
                turn_id=turn_id,
                status=turn_status,
                error_code=block,
                text=summarize_action(dry),
                intent=intent,
                brain=brain_info,
                defer_audio=defer_audio,
                cancel_event=cancel_event,
                grounding={"verified": False},
                extra={"desktop_action": dry, "desktop_action_dialog": info},
            )
        if isinstance(cancel_event, threading.Event) and cancel_event.is_set():
            return cancelled()
        description = describe_action(preview_request, context)
        created = dialog.create(
            session_key,
            principal_binding,
            target=target,
            action=action,
            value=value,
            description=description,
            context_seq=context.get("seq"),
        )
        if isinstance(cancel_event, threading.Event) and cancel_event.is_set():
            dialog.invalidate(session_key, "user_cancel")
            return cancelled()
        info = {
            "schema": SCHEMA_DIALOG,
            "action_id": created["action_id"],
            "status": "pending_confirmation",
            "action": action,
            "target_name": str(target.get("name") or ""),
            "target_role": str(target.get("role") or ""),
            "target_automation_id": str(target.get("automation_id") or ""),
            "application": str(target.get("process_name") or ""),
            "window_title": str((context.get("foreground") or {}).get("title") or ""),
            "description": description,
            "expires_at_ms": created["expires_at_ms"],
            "ttl_ms": created["expires_at_ms"] - created["created_at_ms"],
            "single_use": True,
            "consumed": False,
            "user_confirmation_required": True,
        }
        extra_doc: dict[str, Any] = {"desktop_action": dry, "desktop_action_dialog": info}
        if proposal_meta is not None:
            extra_doc["desktop_action_proposal"] = copy.deepcopy(proposal_meta)
        result = self._dialog_result(
            turn_id=turn_id,
            status="completed",
            error_code=None,
            text=description,
            intent=intent,
            brain=brain_info,
            defer_audio=defer_audio,
            cancel_event=cancel_event,
            grounding={
                "verified": False,
                "user_confirmation_required": True,
                "action_id": created["action_id"],
                "expires_in_ms": created["expires_at_ms"] - created["created_at_ms"],
                "context_seq": context.get("seq"),
            },
            extra=extra_doc,
        )
        if result.get("status") == "cancelled":
            dialog.invalidate(session_key, "user_cancel")
        return result

    def _execute_confirmed_desktop_action(
        self,
        *,
        pending: dict[str, Any],
        turn_id: str,
        cancel_event: threading.Event | None,
        brain_info: dict[str, Any],
        defer_audio: bool,
    ) -> dict[str, Any]:
        action_id = pending["action_id"]
        base_info = {
            "schema": SCHEMA_DIALOG,
            "action_id": action_id,
            "single_use": True,
            "consumed": True,
        }

        def info_with(**update: Any) -> dict[str, Any]:
            info = dict(base_info)
            info.update(update)
            return info

        if isinstance(cancel_event, threading.Event) and cancel_event.is_set():
            return self._dialog_result(
                turn_id=turn_id,
                status="cancelled",
                error_code="user_cancel",
                text="Die Aktion wurde abgebrochen. Es wurde nichts ausgeführt.",
                intent="desktop_action",
                brain=brain_info,
                defer_audio=defer_audio,
                cancel_event=cancel_event,
                grounding={"verified": False, "action_id": action_id},
                extra={
                    "desktop_action_dialog": info_with(
                        status="cancelled", executed=False, verified=False
                    )
                },
            )
        self._presence.mark_thinking(turn_id, source_event_type="desktop.action")
        try:
            outcome = self._desktop_bridge.execute_action(
                pending["request"], approved=True, cancel_event=cancel_event
            )
        except DesktopError as exc:
            return self._dialog_result(
                turn_id=turn_id,
                status=_desktop_error_status(exc.code),
                error_code=exc.code,
                text=_DESKTOP_ERROR_TEXTS.get(
                    exc.code, "Die Aktion ist fehlgeschlagen; es wurde nichts ausgeführt."
                ),
                intent="desktop_action",
                brain=brain_info,
                defer_audio=defer_audio,
                cancel_event=cancel_event,
                grounding={"verified": False, "action_id": action_id},
                extra={
                    "desktop_action_dialog": info_with(
                        status="failed", executed=False, verified=False
                    )
                },
            )
        except Exception:
            return self._dialog_result(
                turn_id=turn_id,
                status="failed",
                error_code="desktop_unavailable",
                text=_DESKTOP_ERROR_TEXTS["desktop_unavailable"],
                intent="desktop_action",
                brain=brain_info,
                defer_audio=defer_audio,
                cancel_event=cancel_event,
                grounding={"verified": False, "action_id": action_id},
                extra={
                    "desktop_action_dialog": info_with(
                        status="failed", executed=False, verified=False
                    )
                },
            )
        if not isinstance(outcome, dict):
            return self._dialog_result(
                turn_id=turn_id,
                status="failed",
                error_code="desktop_adapter_error",
                text="Der lokale RTDI-Adapter lieferte ein ungültiges Ergebnis. Es wurde nichts ausgeführt.",
                intent="desktop_action",
                brain=brain_info,
                defer_audio=defer_audio,
                cancel_event=cancel_event,
                grounding={"verified": False, "action_id": action_id},
                extra={
                    "desktop_action_dialog": info_with(
                        status="failed", executed=False, verified=False
                    )
                },
            )
        out_status = str(outcome.get("status") or "failed")
        executed_flag = bool(outcome.get("executed"))
        verified = bool(outcome.get("verified"))
        verification = outcome.get("verification") if isinstance(outcome.get("verification"), dict) else {}
        detail = str(verification.get("detail") or "").strip()
        changed = verification.get("changed_elements")
        verified_detail = detail[:240]

        if out_status == "executed" and executed_flag and verified:
            success_text = "Die Aktion wurde ausgeführt."
            if detail:
                success_text += f" Verifiziert: {detail}"
            return self._dialog_result(
                turn_id=turn_id,
                status="completed",
                error_code=None,
                text=success_text,
                intent="desktop_action",
                brain=brain_info,
                defer_audio=defer_audio,
                cancel_event=cancel_event,
                executed=True,
                grounding={
                    "verified": True,
                    "performed": True,
                    "action_id": action_id,
                    "verification_detail": verified_detail,
                    "changed_elements": changed if isinstance(changed, list) else [],
                },
                extra={
                    "desktop_action": outcome,
                    "desktop_action_dialog": info_with(
                        status="executed", executed=True, verified=True
                    ),
                },
            )
        if out_status == "executed" or (executed_flag and not verified):
            return self._dialog_result(
                turn_id=turn_id,
                status="failed",
                error_code="desktop_action_unverified",
                text="Die Aktion wurde ausgeführt, aber die Verifikation ist fehlgeschlagen. Sie gilt nicht als erfolgreich.",
                intent="desktop_action",
                brain=brain_info,
                defer_audio=defer_audio,
                cancel_event=cancel_event,
                executed=executed_flag,
                grounding={
                    "verified": False,
                    "performed": executed_flag,
                    "action_id": action_id,
                    "verification_detail": verified_detail,
                },
                extra={
                    "desktop_action": outcome,
                    "desktop_action_dialog": info_with(
                        status="unverified", executed=executed_flag, verified=False
                    ),
                },
            )
        if out_status == "cancelled":
            reason = str(outcome.get("block_reason") or "user_cancel")
            return self._dialog_result(
                turn_id=turn_id,
                status="cancelled",
                error_code=reason,
                text="Die Aktion wurde abgebrochen. Es wurde nichts ausgeführt.",
                intent="desktop_action",
                brain=brain_info,
                defer_audio=defer_audio,
                cancel_event=cancel_event,
                grounding={"verified": False, "action_id": action_id},
                extra={
                    "desktop_action": outcome,
                    "desktop_action_dialog": info_with(
                        status="cancelled", executed=False, verified=False, block_reason=reason
                    ),
                },
            )
        if out_status == "blocked":
            reason = str(outcome.get("block_reason") or "blocked")
            invalidating = {
                "window_changed",
                "window_gone",
                "target_stale",
                "element_gone",
                "element_changed",
                "element_disabled",
                "element_offscreen",
                "sensitive_element",
                "target_changed",
            }
            dialog_status = "invalidated" if reason in invalidating else "blocked"
            return self._dialog_result(
                turn_id=turn_id,
                status="rejected",
                error_code=reason,
                text=summarize_action(outcome),
                intent="desktop_action",
                brain=brain_info,
                defer_audio=defer_audio,
                cancel_event=cancel_event,
                grounding={"verified": False, "action_id": action_id},
                extra={
                    "desktop_action": outcome,
                    "desktop_action_dialog": info_with(
                        status=dialog_status,
                        executed=False,
                        verified=False,
                        block_reason=reason,
                    ),
                },
            )
        reason = str(outcome.get("block_reason") or "desktop_action_failed")
        return self._dialog_result(
            turn_id=turn_id,
            status="failed",
            error_code=reason,
            text=summarize_action(outcome),
            intent="desktop_action",
            brain=brain_info,
            defer_audio=defer_audio,
            cancel_event=cancel_event,
            grounding={"verified": False, "action_id": action_id},
            extra={
                "desktop_action": outcome,
                "desktop_action_dialog": info_with(
                    status="failed", executed=False, verified=False, block_reason=reason
                ),
            },
        )

    def _run_chat_turn(
        self,
        *,
        principal: Any,
        utterance: str,
        turn_id: str,
        session_key: str,
        context: dict[str, Any],
        cancel_event: threading.Event | None,
        budget_deadline: float,
        brain_info: dict[str, Any],
        voice_output: bool,
        route: str,
        defer_audio: bool = False,
        voice_turn_id: str | None = None,
    ) -> dict[str, Any]:
        if not callable(self._chat_handler):
            return self._error_response(
                turn_id=turn_id,
                status="failed",
                error_code="conversation_unavailable",
                route=route,
                brain=brain_info,
                voice_output=voice_output,
            )
        self._presence.mark_thinking(turn_id, source_event_type="conversation.thinking")
        if isinstance(cancel_event, threading.Event) and cancel_event.is_set():
            return self._error_response(
                turn_id=turn_id,
                status="cancelled",
                error_code="user_cancel",
                route=route,
                brain=brain_info,
                voice_output=voice_output,
            )
        chat_context = {
            "recent": copy.deepcopy(context.get("recent") or []),
            "last_intent": context.get("last_intent"),
            "last_subject": context.get("last_subject"),
        }
        conv_policy = conversation_policy()
        brain_info["conversation_policy"] = conv_policy.as_dict()
        chat_deadline = min(budget_deadline, float(self._monotonic()) + conv_policy.inference_ms / 1000.0)
        abort_event = threading.Event()
        # Gateway/chat model, not the local brain provider model.
        residency_model = self._resolve_chat_residency_model()

        def begin_chat_residency() -> Any:
            if self._residency is None:
                return None
            decision = self._residency.begin_inference(
                turn_id,
                model=residency_model,
                voice_output=bool(voice_output),
                cancel_event=cancel_event if isinstance(cancel_event, threading.Event) else None,
                voice_turn_id=voice_turn_id,
            )
            brain_info["residency"] = _residency_summary(decision)
            return decision

        def end_chat_residency(state: Any) -> None:
            if self._residency is None or not isinstance(state, dict) or not state.get("granted"):
                return
            if isinstance(cancel_event, threading.Event) and cancel_event.is_set():
                abort_event.set()
            aborted = abort_event.is_set()
            result = self._residency.end_inference(
                turn_id,
                model=residency_model,
                outcome="cancelled" if aborted else "completed",
                expect_tts=bool(voice_output) and not aborted,
                cancel_event=abort_event,
                voice_turn_id=voice_turn_id,
            )
            if isinstance(result, dict):
                tts_doc = result.get("tts") if isinstance(result.get("tts"), dict) else {}
                brain_info["residency_end"] = {
                    "ok": result.get("ok"),
                    "error": result.get("error"),
                    "tts_ok": tts_doc.get("ok") if tts_doc else None,
                    "tts_error": tts_doc.get("error"),
                }

        def cancel_pending_tts(reason: str) -> None:
            if self._residency is not None:
                try:
                    self._residency.cancel_tts_reservation(reason, voice_turn_id=voice_turn_id)
                except Exception:
                    pass

        try:
            raw = self._guarded_call(
                lambda dispatch: self._invoke_chat_handler(utterance, chat_context, abort_event, dispatch),
                pass_dispatch=True,
                cancel_event=cancel_event,
                deadline_mono=chat_deadline,
                label="chat",
                abort_event=abort_event,
                begin_residency=begin_chat_residency,
                end_residency=end_chat_residency,
            )
        except _ResidencyDenied as exc:
            brain_info["residency"] = _residency_summary(exc.decision)
            return self._error_response(
                turn_id=turn_id,
                status="failed",
                error_code=residency_error_code((exc.decision or {}).get("error")),
                route=route,
                brain=brain_info,
                voice_output=voice_output,
            )
        except InferenceBusyError:
            return self._error_response(
                turn_id=turn_id,
                status="failed",
                error_code="inference_busy",
                route=route,
                brain=brain_info,
                voice_output=voice_output,
            )
        except _TurnCancelled:
            abort_event.set()
            return self._error_response(
                turn_id=turn_id,
                status="cancelled",
                error_code="user_cancel",
                route=route,
                brain=brain_info,
                voice_output=voice_output,
            )
        except _TurnTimeout:
            abort_event.set()
            brain_info["timeout_class"] = (
                ERROR_TIME_LIMIT_DEADLINE
                if float(self._monotonic()) >= budget_deadline
                else ERROR_INFERENCE_TIMEOUT
            )
            return self._error_response(
                turn_id=turn_id,
                status="cancelled",
                error_code="conversation_timeout",
                route=route,
                brain=brain_info,
                voice_output=voice_output,
            )
        except Exception:
            abort_event.set()
            cancel_pending_tts("chat_exception")
            return self._error_response(
                turn_id=turn_id,
                status="failed",
                error_code="conversation_unavailable",
                route=route,
                brain=brain_info,
                voice_output=voice_output,
            )

        status_code = 200
        data: Any = raw
        if isinstance(raw, tuple):
            if len(raw) >= 2:
                status_code, data = raw[0], raw[1]
                if len(raw) >= 3 and raw[2] and isinstance(data, dict) and not data.get("error"):
                    data = dict(data)
                    data["error"] = raw[2]
        # Von JARVIS abgelehnt: keine Stoerung. Die Ablehnung wird wie eine Antwort ausgesprochen (die
        # TTS-Reservierung bleibt bestehen), der Turn selbst gilt als abgelehnt.
        refusal = data.get("error") if isinstance(data, dict) else None
        denied = refusal in ("jarvis_denied", "privacy_denied")
        if denied:
            status_code = 200
            data = {"reply": _CA05_ERROR_TEXTS[refusal], "routing": {"provider": "JARVIS"},
                    "routing_reason": f"Von JARVIS abgelehnt ({refusal})"}
        if status_code != 200 or not isinstance(data, dict) or data.get("ok") is False:
            cancel_pending_tts("chat_failed")
            err = data.get("error") if isinstance(data, dict) else None
            return self._error_response(
                turn_id=turn_id,
                status="failed",
                error_code="conversation_unavailable",
                route=route,
                brain=brain_info,
                voice_output=voice_output,
                request_id=None,
            )
        reply = str(data.get("reply") or data.get("text") or "").strip()
        if not reply:
            cancel_pending_tts("chat_empty")
            return self._error_response(
                turn_id=turn_id,
                status="failed",
                error_code="conversation_empty",
                route=route,
                brain=brain_info,
                voice_output=voice_output,
            )
        spoken = str(data.get("spoken_reply") or data.get("spoken_text") or reply).strip()[:1200]
        chat_status = "rejected" if denied else "completed"
        chat_error: str | None = refusal if denied else None
        if defer_audio:
            ready = self._presence.mark_text_ready(turn_id, cancel_event=cancel_event)
            if ready is not None and ready.get("state") == "cancelled":
                defer_audio = False
                chat_status = "cancelled"
                chat_error = "user_cancel"
                cancel_pending_tts("turn_cancelled_before_audio")
        else:
            self._presence.finish_turn(
                turn_id,
                status=chat_status,
                error_code=chat_error,
            )
        return self._base_result(
            turn_id=turn_id,
            status=chat_status,
            error_code=chat_error,
            text=reply,
            intent=None,
            grounded=False,
            grounding={"kind": "conversation_brain", "performed": False},
            executed=False,
            route=route,
            brain=brain_info,
            extra={
                "phase": "awaiting_audio" if defer_audio else "final",
                "spoken_text": spoken,
                "spoken_reply": spoken,
                "conversation": {
                    "route": data.get("route"),
                    # A cloud turn names its model in the routing decision.
                    "model": (data.get("routing") or {}).get("model") or data.get("model"),
                    # As decided by the router; shown in the conversation monitor.
                    "provider": (data.get("routing") or {}).get("provider"),
                    "reason": data.get("routing_reason") or (data.get("routing") or {}).get("reason"),
                    "elapsed_ms": data.get("elapsed_ms"),
                },
                **_residency_result_fields(brain_info),
            },
        )


class ConversationBridge:
    """Kontrollierte interne Schnittstelle fuer den bestehenden Gespraechs-/Voice-Pfad.

    Kein HTTP-Endpunkt, keine direkte Handlerausfuehrung. Der Aufrufer muss
    einen geprueften Principal-Kontext liefern; ohne Principal bleibt die
    Aktionsausfuehrung fail-closed. Die Bruecke liefert deterministisch
    formatierte Antworten (`spoken_text`) fuer die Sprachausgabe und respektiert
    Barge-in/Turn-Cancellation ueber `cancel_event`.
    """

    def __init__(self, runtime: LiveConversationRuntime) -> None:
        self.runtime = runtime

    def handle_turn(
        self,
        principal: Any,
        utterance: str,
        *,
        cancel_event: threading.Event | None = None,
        voice_output: bool = True,
        session_key: str | None = None,
        await_audio: bool = False,
        on_turn_started: Callable[[str], None] | None = None,
        voice_turn_id: str | None = None,
    ) -> dict[str, Any]:
        result = self.runtime.run_turn(
            principal,
            utterance,
            cancel_event=cancel_event,
            voice_output=voice_output,
            session_key=session_key,
            await_audio=await_audio,
            on_turn_started=on_turn_started,
            voice_turn_id=voice_turn_id,
        )
        activity_events = result.get("activity_events") or []
        activity_id = next(
            (ev.get("activity_id") for ev in activity_events if isinstance(ev, dict) and ev.get("activity_id")),
            None,
        )
        return {
            "schema": "vortek.conversation-bridge.v1",
            "turn_id": result.get("turn_id"),
            "activity_id": activity_id,
            "status": result.get("status"),
            "phase": result.get("phase", "final"),
            "route": result.get("route"),
            "text": result.get("text", ""),
            "spoken_text": result.get("spoken_text", ""),
            "grounded": result.get("grounded", False),
            "executed": result.get("executed", False),
            "action_status": result.get("action_status"),
            "error_code": result.get("error_code"),
            "presence": result.get("presence"),
            "presence_events": result.get("presence_events"),
            "response": result,
        }
