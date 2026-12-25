"""CA07-G1-C: persistenter Inferenz-Lifecycle im bestehenden `InferenceGate`.

Kein zweites Gate: der Controller ist der Persistenz- und Freigabeadapter des einen
Gates. Option 1: nach unbestaetigtem Ende gibt nur eine Betreiberentscheidung (T4) frei.

Sperrordnung: `_journal_mutex` -> `gate._lock` (nie umgekehrt). Unter `gate._lock` gibt
es weder Netzwerk noch fsync; einzige I/O dort ist der eine `rename` des T4-Commits.
"""

from __future__ import annotations

import copy
import secrets
import threading
import time
from pathlib import Path
from typing import Any, Callable

from .audit import AuditError
from .gateway_strict import OUTCOME_DONE, OUTCOME_NOT_SENT, WitnessError
from .lifecycle_store import (
    DIAGNOSTIC_EVENTS,
    SCHEMA,
    SCHEMA_VERSION,
    Hook,
    LifecycleAudit,
    LifecycleJournal,
    LifecycleOwner,
    StoreError,
    _no_hook,
    digest,
    release_attested,
    seal_attested,
    state_hash,
    verify_audit_binding,
)
from .policy import PrincipalContext

OPERATOR_ROLE = "lifecycle_operator"
CHALLENGE_TTL_S = 120.0
WITNESS_MIN_INTERVAL_S = 1.0
_MAX_CHALLENGES = 4
_PERSIST_ERRORS = (OSError, StoreError, ValueError, TypeError)


class LifecycleError(Exception):
    """Abgelehnte Betreiberaktion; `code` ist die einzige Information nach aussen."""

    def __init__(self, code: str) -> None:
        super().__init__(code)
        self.code = code


class DispatchTicket:
    """Autorisierung genau EINES Sendevorgangs, ausgegeben mit der Admission an genau den
    zugelassenen Aufrufer. Zustaende: open -> consumed | refused."""

    __slots__ = ("_controller", "entry", "epoch", "state", "outcome")

    def __init__(self, controller: "LifecycleController", entry: dict[str, Any], epoch: int) -> None:
        self._controller = controller
        self.entry = entry
        self.epoch = epoch
        self.state = "open"
        self.outcome: str | None = None

    def consume(self) -> bool:
        """Unmittelbar an der Transportgrenze. True = jetzt genau einmal senden."""
        return self._controller.consume(self)

    def refuse(self) -> bool:
        """Verbrennt das Ticket. True = es wurde nachweislich nie gesendet."""
        return self._controller.refuse(self)


class LifecycleController:
    def __init__(
        self,
        gate: Any,
        *,
        state_dir: Path,
        audit_path: Path | None,
        probe: Callable[[], dict[str, Any]],
        platform_version: str = "",
        clock: Callable[[], float] = time.monotonic,
        protect: Callable[[bytes], bytes] | None = None,
        unprotect: Callable[[bytes], bytes] | None = None,
        hook: Hook = _no_hook,
        audit_options: dict[str, Any] | None = None,
    ) -> None:
        if gate.max_workers != 1:
            raise ValueError("lifecycle_requires_single_worker")
        self.gate = gate
        self._probe = probe
        self._clock = clock
        self._hook = hook
        self._version = str(platform_version)[:32]
        self._journal_mutex = threading.RLock()
        self.owner = LifecycleOwner(state_dir)
        self.journal = LifecycleJournal(state_dir, protect=protect, unprotect=unprotect, hook=hook,
                                        owner=self.owner)
        self.audit: LifecycleAudit | None = None

        self._seq = 0
        self._inflight: list[dict[str, Any]] = []
        self._ticket: DispatchTicket | None = None
        self._last_s_seq = 0
        self._release_attested = False
        self._seal_attested = False
        self.witness: dict[str, Any] | None = None
        self._sealed: dict[str, Any] | None = None
        self._last_release: dict[str, Any] | None = None
        self._binding: dict[str, Any] | None = None
        self._unaudited: list[dict[str, Any]] = []
        self._last_body: dict[str, Any] | None = None
        self._challenges: dict[str, dict[str, Any]] = {}
        self._challenge_lock = threading.Lock()
        self._checkpoint_due = False
        self._orphans: list[tuple[str, str]] = []

        # Jede dieser Markierungen schliesst die Admission.
        self.initialized = False
        self.readonly: str | None = None
        self.release_fence = False
        self.seal_fence = False
        self.witness_pending = True
        self.audit_degraded = False
        self.journal_degraded = False
        self.audit_unavailable: str | None = None
        self._witness_last_at: float | None = None
        self._witness_running = False

        gate.attach_lifecycle(self)
        try:
            self._open_audit(audit_path, audit_options or {})
            if self.owner.acquire():
                self._load()
        except Exception as exc:  # noqa: BLE001 - Start darf nie oeffnen
            self.readonly = "lifecycle_init_failed"
            gate.quarantine(f"lifecycle_init_failed:{type(exc).__name__}")

    # ================================================================ start
    def _open_audit(self, audit_path: Path | None, options: dict[str, Any]) -> None:
        if audit_path is None:
            self.audit_unavailable = "audit_not_durable"
            return
        try:
            audit = LifecycleAudit(audit_path, hook=self._hook, **options)
        except (AuditError, OSError, ValueError):
            self.audit_unavailable = "audit_unavailable"
            return
        if not audit.config_safe:
            self.audit_unavailable = "audit_config_unsafe"
            return
        self.audit = audit

    def _read_audit(self, problems: list[str]) -> list[dict[str, Any]] | None:
        if self.audit is None:
            return None
        try:
            return self.audit.records()
        except AuditError:
            pass
        if self.audit.repair_torn_tail():
            try:
                records = self.audit.records()
                problems.append("audit_tail_repaired")
                return records
            except AuditError:
                pass
        self.audit_unavailable = "audit_unavailable"
        self.audit = None
        return None

    def _load(self) -> None:
        status, body = self.journal.load()
        self.journal.discard_tmp()
        problems: list[str] = []
        records = self._read_audit(problems)
        if status == "newer_schema":
            self.readonly = "lifecycle_schema_downgrade"
            problems.append(self.readonly)
        elif status == "missing":
            problems.append("lifecycle_state_missing")
        elif status != "ok":
            problems.append(f"journal_{status}")

        for rec in records or []:
            if rec.get("record_class") != "D" and isinstance(rec.get("state_seq"), int):
                self._last_s_seq = max(self._last_s_seq, rec["state_seq"])
        max_seq = body["state_seq"] if body else 0
        max_epoch = body["epoch"] if body else 0
        for rec in records or []:
            if isinstance(rec.get("state_seq"), int):
                max_seq = max(max_seq, rec["state_seq"])
            if isinstance(rec.get("epoch"), int):
                max_epoch = max(max_epoch, rec["epoch"])
        if body and status == "ok" and records is not None:
            problem = self._verify_binding(body, records)
            if problem:
                problems.append(problem)
            else:   # nur Belegtes darf ein Checkpoint spaeter weiter attestieren
                self._release_attested = bool(body["last_release"]) and release_attested(body, records)
                self._seal_attested = bool(body["sealed"]) and seal_attested(body, records)
        self._seq = max_seq
        with self.gate._lock:
            self.gate._epoch = max_epoch + 1

        if body:
            self._inflight = copy.deepcopy(body["inflight"])
            self.witness = copy.deepcopy(body["witness"])
            self._sealed = copy.deepcopy(body["sealed"])
            self._last_release = copy.deepcopy(body["last_release"])
            self._binding = copy.deepcopy(body["audit_binding"])
            self._unaudited = copy.deepcopy(body["unaudited"])
            self._last_body = copy.deepcopy(body)
            persisted = body["quarantine"]
            if persisted:
                self.gate.restore_quarantine(persisted)
            if status == "ok" and not body["clean"]:
                problems.append("unclean_shutdown")
            if self._inflight:
                problems.append("inflight_after_restart")
            if self._sealed:
                problems.append("rollback_return")
            if status == "ok" and self.witness is None:
                problems.append("witness_missing")
        if self.audit_unavailable:
            problems.append(self.audit_unavailable)
        for reason in problems:
            self.gate.quarantine(reason)   # noch ohne Schreibzugriff (initialized=False)

        self.initialized = status == "ok"
        if self.readonly or not self.initialized:
            return
        # Neuer Lauf: erst ab jetzt gilt der Zustand als "nicht sauber beendet".
        if not self._persist():
            return
        if problems:
            self.on_report()
        for item in list(self._unaudited):
            if self._append_state("lifecycle.restrictive", intent="restrictive"):
                self._append("lifecycle.recovered_s_record", for_state_seq=item.get("state_seq"))
                self._unaudited.remove(item)
        self._append("lifecycle.start", state_seq=self._seq, owner_nonce=self.owner.nonce,
                     writer=self._version)
        for kind, record_hash in self._orphans[-4:]:   # sichtbar machen, nie autorisieren
            self._append(kind, state_seq=self._seq, orphan_record_hash=record_hash)
        if not self._checkpoint():
            self._checkpoint_due = True

    def _verify_binding(self, body: dict[str, Any], records: list[dict[str, Any]]) -> str | None:
        problem, orphans = verify_audit_binding(body, records)
        self._orphans.extend(orphans)
        return problem

    # ========================================================== persistence
    def _writable(self) -> bool:
        if self.readonly or not self.owner.held:
            return False
        if not self.owner.still_valid():
            self.readonly = "lifecycle_lock_lost"
            self.gate.quarantine(self.readonly)
            return False
        return True

    def _body(self, *, clean: bool = False, **overrides: Any) -> dict[str, Any]:
        quarantine = self.gate.quarantine_info()
        if quarantine is not None:
            quarantine = {
                "reason": quarantine["reason"],
                "overflow": bool(quarantine.get("overflow")),
                "reports": [
                    {"epoch": r["epoch"], "reason": r["reason"], "turn": r.get("turn")}
                    for r in quarantine["reports"]
                ],
            }
        body = {
            "schema": SCHEMA,
            "schema_version": SCHEMA_VERSION,
            "min_schema": 1,
            "writer": {"platform_version": self._version, "owner_nonce": self.owner.nonce},
            "identity_mode": "strict",
            "state_seq": self._seq + 1,
            "epoch": self.gate.quarantine_epoch,
            "clean": clean,
            "inflight": copy.deepcopy(self._inflight),
            "quarantine": quarantine,
            "witness": copy.deepcopy(self.witness),
            "sealed": copy.deepcopy(self._sealed),
            "last_release": copy.deepcopy(self._last_release),
            "audit_binding": copy.deepcopy(self._binding),
            "unaudited": copy.deepcopy(self._unaudited[-8:]),
        }
        body.update(overrides)
        return body

    def _persist(self, *, clean: bool = False) -> bool:
        """Schreibt den aktuellen Stand. Ohne T4-Provisionierung wird nichts angelegt."""
        with self._journal_mutex:
            if not self._writable():
                return False
            if not self.initialized:
                return True
            body = None
            try:
                if not self.journal.unchanged():
                    self.readonly = "lifecycle_state_tampered"
                    self.gate.quarantine(self.readonly)
                    return False
                body = self._body(clean=clean)
                self.journal.write(body)
            except _PERSIST_ERRORS:
                # Der Fehler kann NACH dem Veroeffentlichen liegen: Sequenz gilt als vergeben,
                # sonst traegt der naechste Stand dieselbe und gilt als Manipulation.
                if body is not None:
                    self._seq = max(self._seq, body["state_seq"])
                self.journal_degraded = True
                return False
            self._seq = body["state_seq"]
            self._last_body = body
            self.journal_degraded = False
            return True

    def _bind(self, record: dict[str, Any]) -> None:
        self._binding = {
            "seq": record["sequence"],
            "record_hash": record["record_hash"],
            "state_seq": record["state_seq"],
        }

    def _append(self, event_type: str, **fields: Any) -> dict[str, Any] | None:
        with self._journal_mutex:
            if self.audit is None or not self._writable():
                return None
            # Vor dem Schreiben merken: ein Append kann die Zeile hinterlassen und trotzdem
            # scheitern. Die Sequenz gilt dann als vergeben.
            if event_type not in DIAGNOSTIC_EVENTS and isinstance(fields.get("state_seq"), int):
                self._last_s_seq = max(self._last_s_seq, fields["state_seq"])
            try:
                record, rotated = self.audit.append(event_type, **fields)
            except (AuditError, OSError):
                self.audit_degraded = True
                return None
            if rotated and event_type != "lifecycle.checkpoint":
                self._checkpoint_due = True
            return record

    def _flush_checkpoint(self) -> bool:
        """False = Neubindung steht noch aus; die Markierung bleibt dann bestehen."""
        with self._journal_mutex:
            if not self._checkpoint_due:
                return True
            if not self._checkpoint():
                return False
            self._checkpoint_due = False
            return True

    def _state_fields(self, body: dict[str, Any]) -> dict[str, Any]:
        return {"state_seq": body["state_seq"], "state_hash": state_hash(body), "epoch": body["epoch"]}

    def _append_state(self, event_type: str, **fields: Any) -> bool:
        """S-Eintrag zum zuletzt geschriebenen Stand, danach Journal neu binden."""
        with self._journal_mutex:
            if not self.initialized or self._last_body is None:
                return False
            # S-Sequenzen wachsen streng: notfalls zuerst einen neuen Journalstand schreiben.
            if self._last_body["state_seq"] <= self._last_s_seq and not self._persist():
                return False
            record = self._append(
                event_type, prev_state_seq=self._last_body["state_seq"],
                **self._state_fields(self._last_body), **fields,
            )
            if record is None:
                return False
            self._bind(record)
            return self._persist()

    def _checkpoint(self) -> bool:
        """True nur, wenn Record UND Neubindung im Journal dauerhaft sind."""
        return self._append_state(
            "lifecycle.checkpoint",
            intent="restrictive",
            attested_release=copy.deepcopy(self._last_release) if self._release_attested else None,
            attested_seal=copy.deepcopy(self._sealed) if self._seal_attested else None,
        )

    def on_report(self) -> None:
        """L1d: nach der bereits wirksamen Meldung im Speicher (restriktiv: Journal zuerst)."""
        with self._journal_mutex:
            if not self.initialized or not self._persist():
                return
            self._unaudited.append({"state_seq": self._seq, "kind": "restrictive"})
            del self._unaudited[:-8]
            if not self._persist():
                return
            marker = self._unaudited[-1]
            if self._append_state("lifecycle.restrictive", intent="restrictive"):
                if marker in self._unaudited:
                    self._unaudited.remove(marker)
                self.audit_degraded = False
                self._persist()
                self._flush_checkpoint()
            else:
                self.audit_degraded = True

    # ============================================================ admission
    def _blocked_reason(self) -> str | None:
        if not self.owner.held:
            return "lifecycle_owned_by_other"
        if self.readonly:
            return self.readonly
        if self.audit_unavailable:
            return self.audit_unavailable
        if not self.initialized:
            return "lifecycle_uninitialized"
        if self._sealed or self.seal_fence:
            return "lifecycle_sealed"
        if self.release_fence:
            return "release_in_progress"
        if self.audit_degraded:
            return "audit_degraded"
        if self.journal_degraded:
            return "journal_degraded"
        return None

    def ready(self) -> bool:
        """Ereignisgetrieben beim Zulassungsversuch; Zeit allein oeffnet nie."""
        if not self._writable():
            return False
        if self.journal_degraded:
            self._persist()
        # VOR der Sperrpruefung: sonst haelt `audit_degraded` die eigene Behebung auf.
        if (self.audit_degraded or self._checkpoint_due) and not self._reconcile_audit():
            return False
        if self._blocked_reason() or self.gate.is_quarantined():
            return False
        if self.witness_pending:
            self._evaluate_witness()
        return not self.witness_pending and not self.gate.is_quarantined()

    def _reconcile_audit(self) -> bool:
        """Ereignisgetrieben beim Zulassungsversuch: Audit und Journal wieder in Einklang
        bringen. Erst der vollstaendige Erfolg beendet die Degradierung; Quarantaene,
        Fences und Zeuge bleiben unberuehrt."""
        with self._journal_mutex:
            if not (self.audit_degraded or self._checkpoint_due):
                return True
            if (self.audit is None or self._last_body is None or not self.initialized or self.journal_degraded
                    or self.release_fence or self.seal_fence or not self._writable()):
                return False
            # Ein gescheiterter Append kann seine Zeile hinterlassen haben: zuerst abgleichen.
            try:
                records = self.audit.records()
            except (AuditError, OSError):
                return False
            problem, _orphans = verify_audit_binding(self._last_body, records)
            if problem:
                if not self.gate.is_quarantined():
                    self.gate.quarantine(problem)
                return False
            for marker in list(self._unaudited):
                seq = marker.get("state_seq")
                covered = any(
                    r.get("event_type") == "lifecycle.restrictive" and r.get("state_seq", 0) >= seq
                    for r in records
                )
                if not covered and not self._append_state("lifecycle.restrictive", intent="restrictive"):
                    return False
                self._append("lifecycle.recovered_s_record", for_state_seq=seq)
                if marker in self._unaudited:
                    self._unaudited.remove(marker)
            if not self._checkpoint():   # Record, neue Bindung, Read-back
                return False
            self._checkpoint_due = False
            self.audit_degraded = False
            return True

    def _evaluate_witness(self) -> None:
        with self.gate._lock:
            now = self._clock()
            if self._witness_running or (
                self._witness_last_at is not None and now - self._witness_last_at < WITNESS_MIN_INTERVAL_S
            ):
                return
            self._witness_running, self._witness_last_at = True, now
        try:
            try:
                seen = self._probe()
            except WitnessError as exc:
                if exc.kind != "unreachable":
                    self.gate.quarantine(exc.kind)
                return
            problem = self._compare(seen)
            if problem:
                self.gate.quarantine(problem)
            else:
                self.witness_pending = False
        finally:
            with self.gate._lock:
                self._witness_running = False

    def _compare(self, seen: dict[str, Any]) -> str | None:
        base = self.witness
        if not base:
            return "witness_missing"
        if seen["gw"] != base.get("gw"):
            return "witness_discontinuity"
        if seen["asks"] < base.get("ask_seq_last", 0):
            return "witness_regressed"
        if seen["asks"] > base.get("ask_seq_last", 0):
            return "foreign_inference_suspected"
        if seen["jv"] is not None and base.get("jv") is not None and seen["jv"] != base["jv"]:
            return "witness_discontinuity_jarvis"
        return None

    def begin(self) -> DispatchTicket | None:
        """L0d: PENDING dauerhaft, BEVOR irgendetwas gesendet wird. Das Ticket geht nur
        an den Aufrufer dieser Admission."""
        with self._journal_mutex:
            epoch = self.gate.quarantine_epoch
            entry = {"request_ref": secrets.token_hex(12), "phase": "PENDING", "turn_ref": None}
            self._inflight.append(entry)
            if not self._persist():
                self._inflight.remove(entry)
                return None
            if (
                self.gate.quarantine_epoch != epoch
                or self.gate.is_quarantined()
                or self._blocked_reason()
            ):
                self._inflight.remove(entry)  # nie gesendet
                self._persist()
                return None
            self._ticket = DispatchTicket(self, entry, epoch)
            return self._ticket

    # ------------------------------------------------- Dispatch-Autorisierung
    def _authorizable(self, ticket: DispatchTicket) -> bool:
        """Nur unter `gate._lock`; liest ausschliesslich Speicher."""
        return (
            ticket.outcome is None
            and self._blocked_reason() is None
            and self.gate._quarantine is None
            and self.gate._epoch == ticket.epoch
        )

    def owns(self, ticket: Any) -> bool:
        return isinstance(ticket, DispatchTicket) and ticket is self._ticket

    def dispatchable(self, ticket: DispatchTicket) -> bool:
        """Vorpruefung ohne Verbrauch."""
        writable = self._writable()
        with self.gate._lock:
            return writable and self.owns(ticket) and ticket.state == "open" and self._authorizable(ticket)

    def consume(self, ticket: DispatchTicket) -> bool:
        """Einmalig und atomar gegen Unsicherheitsmeldungen (beide unter `gate._lock`) (C-3)."""
        writable = self._writable()
        with self.gate._lock:
            if not self.owns(ticket) or ticket.state != "open":
                return False
            if writable and self._authorizable(ticket):
                ticket.state = "consumed"
                return True
            ticket.state = "refused"
            ticket.outcome = ticket.outcome or OUTCOME_NOT_SENT
            return False

    def refuse(self, ticket: DispatchTicket) -> bool:
        with self.gate._lock:
            if not self.owns(ticket) or ticket.state == "consumed":
                return False
            ticket.state = "refused"
            ticket.outcome = ticket.outcome or OUTCOME_NOT_SENT
            return True

    def mark_ticket(self, ticket: DispatchTicket, outcome: str) -> None:
        if self.owns(ticket) and ticket.outcome is None:
            ticket.outcome = outcome

    def precheck(self) -> bool:
        """Zeuge unmittelbar vor dem Ask. False = nicht senden."""
        try:
            seen = self._probe()
        except WitnessError as exc:
            if exc.kind != "unreachable":
                self.gate.quarantine(exc.kind)
            return False
        problem = self._compare(seen)
        if problem:
            self.gate.quarantine(problem)
            return False
        return True

    def accept(self, ref: dict[str, Any]) -> bool:
        """Erste Turn-Referenz des laufenden Asks."""
        base = self.witness or {}
        problem = None
        if ref["gw"] != base.get("gw"):
            problem = "identity_mismatch"
        elif base.get("jv") is not None and ref["jv"] is not None and ref["jv"] != base["jv"]:
            problem = "witness_discontinuity_jarvis"
        elif ref["ask_seq"] > base.get("ask_seq_last", 0) + 1:
            problem = "foreign_inference_suspected"
        elif ref["ask_seq"] <= base.get("ask_seq_last", 0):
            problem = "witness_regressed"
        with self._journal_mutex:
            if self._ticket is None:
                return False
            self._ticket.entry.update(phase="ACCEPTED", turn_ref=copy.deepcopy(ref))
            if problem is None:
                self.witness = {"gw": ref["gw"], "jv": ref["jv"] or base.get("jv"),
                                "ask_seq_last": ref["ask_seq"]}
            stored = self._persist()
        if problem:
            self.gate.quarantine(problem, turn=ref)
        elif not stored:
            self.gate.quarantine("persist_degraded", turn=ref)
        return problem is None and stored

    def account_consumed_seq(self) -> None:
        """Ein vom Gateway belegtes `not_sent` kann genau eine askSeq verbraucht haben."""
        try:
            seen = self._probe()
        except WitnessError as exc:
            self.gate.quarantine(f"witness_unverified:{exc.kind}")
            return
        base = self.witness or {}
        if seen["gw"] == base.get("gw") and seen["asks"] - base.get("ask_seq_last", 0) in (0, 1):
            with self._journal_mutex:
                self.witness = {**base, "ask_seq_last": seen["asks"]}
                self._persist()
        else:
            self.gate.quarantine("foreign_inference_suspected")

    def cancelling(self) -> None:
        with self._journal_mutex:
            if self._ticket is not None:
                self._ticket.entry["phase"] = "CANCELLING"
                self._persist()

    def mark(self, outcome: str) -> None:
        ticket = self._ticket
        if ticket is not None and ticket.outcome is None:
            ticket.outcome = outcome

    def finish(self) -> None:
        """Vom Gate beim Release, BEVOR der Slot frei wird. I-INF: nur `done` oder ein
        positiv belegtes `not_sent` entfernen den Inflight-Eintrag."""
        ticket, self._ticket = self._ticket, None
        if ticket is None:
            return
        if ticket.outcome in (OUTCOME_DONE, OUTCOME_NOT_SENT):
            with self._journal_mutex:
                if ticket.entry in self._inflight:
                    self._inflight.remove(ticket.entry)
                self._persist()
        else:
            self.gate.quarantine("backend_end_unconfirmed", turn=ticket.entry.get("turn_ref"))

    # ================================================================== T4
    def _require_operator(self, principal: Any) -> str:
        if (
            not isinstance(principal, PrincipalContext)
            or principal.role != OPERATOR_ROLE
            or principal.auth_method != "server_credential"
            or principal.trust_zone != "local_process"
            or not principal.principal_id
        ):
            raise LifecycleError("operator_required")
        return principal.principal_id

    def _require_owner(self) -> None:
        if not self.owner.held:
            raise LifecycleError("lifecycle_owned_by_other")
        if not self._writable():
            raise LifecycleError(self.readonly or "lifecycle_readonly")
        if self.audit is None:
            raise LifecycleError(self.audit_unavailable or "audit_unavailable")

    def _digest(self, observed: dict[str, Any]) -> tuple[int, str]:
        info = self.gate.quarantine_info() or {}
        epoch = self.gate.quarantine_epoch
        return epoch, digest(
            {
                "epoch": epoch,
                "reports": [
                    {"epoch": r["epoch"], "reason": r["reason"], "turn": r.get("turn")}
                    for r in info.get("reports", [])
                ],
                "overflow": bool(info.get("overflow")),
                "inflight": self._inflight,
                "sealed": self._sealed,
                "observed": {k: observed.get(k) for k in ("gw", "jv", "asks")},
            }
        )

    def _observe(self) -> dict[str, Any]:
        try:
            return self._probe()
        except WitnessError as exc:
            raise LifecycleError(f"witness_unavailable:{exc.kind}") from exc

    def challenge(self, principal: Any, purpose: str = "release") -> dict[str, Any]:
        principal_id = self._require_operator(principal)
        self._require_owner()
        if purpose not in ("release", "seal"):
            raise LifecycleError("purpose_invalid")
        if purpose == "release" and not (self.gate.is_quarantined() or self._sealed):
            raise LifecycleError("nothing_to_release")
        observed = self._observe()
        with self._journal_mutex:
            epoch, value = self._digest(observed)
        info = self.gate.quarantine_info() or {}
        challenge_id = secrets.token_hex(16)
        with self._challenge_lock:
            now = self._clock()
            self._challenges = {k: v for k, v in self._challenges.items() if v["expires"] > now}
            while len(self._challenges) >= _MAX_CHALLENGES:
                self._challenges.pop(next(iter(self._challenges)))
            self._challenges[challenge_id] = {
                "principal_id": principal_id, "purpose": purpose, "epoch": epoch,
                "digest": value, "observed": observed, "expires": now + CHALLENGE_TTL_S,
            }
        return {
            "challengeId": challenge_id,
            "purpose": purpose,
            "epoch": epoch,
            "digest": value,
            "expiresInSeconds": int(CHALLENGE_TTL_S),
            "reasons": [r["reason"] for r in info.get("reports", [])],
            "inflight": copy.deepcopy(self._inflight),
            "observedGatewayInstanceId": observed["gw"],
            "note": "Betreiberentscheidung ohne Nachweis, dass das Backend beendet ist (kein T3).",
        }

    def _consume(self, principal: Any, challenge_id: Any, purpose: str) -> dict[str, Any]:
        principal_id = self._require_operator(principal)
        with self._challenge_lock:
            item = self._challenges.pop(challenge_id, None) if isinstance(challenge_id, str) else None
        if item is None:
            raise LifecycleError("challenge_unknown")
        if item["principal_id"] != principal_id or item["purpose"] != purpose:
            raise LifecycleError("challenge_mismatch")
        if self._clock() >= item["expires"]:
            raise LifecycleError("challenge_expired")
        return item

    def release(self, principal: Any, challenge_id: Any, epoch: Any, value: Any) -> dict[str, Any]:
        item = self._consume(principal, challenge_id, "release")
        if epoch != item["epoch"] or value != item["digest"]:
            raise LifecycleError("state_changed")
        self._require_owner()
        if self.gate.active_workers:
            raise LifecycleError("inference_active")
        observed = self._observe()
        if any(observed[k] != item["observed"][k] for k in ("gw", "jv", "asks")):
            raise LifecycleError("witness_changed")
        with self._journal_mutex:
            self._ensure_slots()
            if self.journal_degraded and not self._persist():
                raise LifecycleError("journal_degraded")
            if self._digest(observed) != (item["epoch"], item["digest"]):
                raise LifecycleError("state_changed")
            self._supersede_authorizations()
            self.release_fence = True
            try:
                return self._commit_release(principal, challenge_id, item, observed)
            finally:
                self.release_fence = False

    def _supersede_authorizations(self) -> None:
        """Eine nicht vollzogene Autorisierung wird vor der naechsten ueberholt: je
        Ausgangsstand existiert hoechstens eine verwaiste (HF03 §1.3 B2c, C-2)."""
        while self._seq < self._last_s_seq:
            if not self._persist():
                raise LifecycleError("journal_degraded")

    def _ensure_slots(self) -> None:
        """T4-Initialisierung: beide Slots zuerst RESTRIKTIV anlegen."""
        if self.initialized:
            return
        try:
            self.journal.preserve_invalid()
            self.initialized = True
            for _ in range(2):
                body = self._body()
                self.journal.write(body)
                self._seq = body["state_seq"]
                self._last_body = body
        except _PERSIST_ERRORS as exc:
            self.initialized = False
            self.journal_degraded = True
            raise LifecycleError("journal_degraded") from exc

    def _commit_release(
        self, principal: Any, challenge_id: str, item: dict[str, Any], observed: dict[str, Any]
    ) -> dict[str, Any]:
        witness = {"gw": observed["gw"], "jv": observed["jv"], "ask_seq_last": observed["asks"]}
        previous_seq = self._seq
        release = {"kind": "operator", "epoch": item["epoch"], "digest": item["digest"]}
        candidate = self._body(quarantine=None, inflight=[], witness=witness, sealed=None,
                               last_release=release, unaudited=[])
        record = self._append(
            "lifecycle.release_authorized",
            intent="permissive",
            prev_state_seq=previous_seq,
            digest=item["digest"],
            challenge_id=challenge_id,
            principal_id=principal.principal_id,
            covered_inflight=copy.deepcopy(self._inflight),
            old_witness=copy.deepcopy(self.witness),
            new_witness=witness,
            **self._state_fields(candidate),
        )
        if record is None:
            raise LifecycleError("audit_write_failed")
        release = {**release, "audit_seq": record["sequence"], "audit_hash": record["record_hash"]}
        candidate = self._body(
            quarantine=None, inflight=[], witness=witness, sealed=None, last_release=release,
            unaudited=[],
            audit_binding={"seq": record["sequence"], "record_hash": record["record_hash"],
                           "state_seq": record["state_seq"]},
        )
        candidate["state_seq"] = record["state_seq"]
        try:
            if not self.journal.unchanged():
                raise StoreError("journal_changed")
            prepared = self.journal.prepare(candidate)
        except _PERSIST_ERRORS as exc:
            self.journal_degraded = True
            raise LifecycleError("journal_degraded") from exc
        self._hook("t4.before_commit")
        committed = False
        with self.gate._lock:  # L4
            if self._digest_locked(observed) == (item["epoch"], item["digest"]):
                try:
                    self.journal.publish(prepared)
                    committed = True
                except OSError:
                    self.journal_degraded = True
                if committed:
                    self.gate._quarantine = None
                    self.gate._recoveries += 1
                    self._inflight = []
                    self.witness = witness
                    self._sealed = None
                    self._last_release = release
                    self._release_attested, self._seal_attested = True, False
                    self._unaudited = []
                    self._binding = candidate["audit_binding"]
                    self._seq = candidate["state_seq"]
                    self._last_body = candidate
        if not committed:
            try:
                prepared[0].unlink()
            except OSError:
                pass
            self._append("lifecycle.release_aborted", state_seq=self._seq)
            raise LifecycleError("journal_degraded" if self.journal_degraded else "state_changed")
        self._hook("t4.after_commit")
        if not self.journal.verify_published():  # Read-back vor Oeffnen (release_fence haelt noch)
            self.journal_degraded = True
            self.gate.quarantine("journal_readback_mismatch")
            raise LifecycleError("journal_degraded")
        self.audit_degraded = False
        self.witness_pending = False
        self.seal_fence = False
        self._append("lifecycle.release_completed", state_seq=self._seq, epoch=item["epoch"])
        self._flush_checkpoint()
        return {"released": True, "epoch": item["epoch"], "stateSeq": self._seq}

    def _digest_locked(self, observed: dict[str, Any]) -> tuple[int, str]:
        """Wie `_digest`, aber bei bereits gehaltenem `gate._lock` (kein I/O)."""
        info = self.gate._quarantine or {}
        epoch = self.gate._epoch
        return epoch, digest(
            {
                "epoch": epoch,
                "reports": [
                    {"epoch": r["epoch"], "reason": r["reason"], "turn": r.get("turn")}
                    for r in info.get("reports", [])
                ],
                "overflow": bool(info.get("overflow")),
                "inflight": self._inflight,
                "sealed": self._sealed,
                "observed": {k: observed.get(k) for k in ("gw", "jv", "asks")},
            }
        )

    # ================================================================ seal
    def seal(self, principal: Any, challenge_id: Any, target_version: Any) -> dict[str, Any]:
        self._consume(principal, challenge_id, "seal")
        self._require_owner()
        if not isinstance(target_version, str) or not (1 <= len(target_version) <= 64):
            raise LifecycleError("target_version_invalid")
        if not self.initialized or self.gate.is_quarantined() or self._sealed:
            raise LifecycleError("seal_requires_released_state")
        self.seal_fence = True  # Admission zu; laufende Inferenz wird nicht abgebrochen
        if self.gate.active_workers:
            return {"sealed": False, "pending": "inference_active"}
        with self._journal_mutex:
            if self._inflight or self.gate.is_quarantined():
                raise LifecycleError("seal_requires_released_state")
            self._supersede_authorizations()
            seal = {"target_version": target_version}
            candidate = self._body(sealed=seal)
            record = self._append(
                "lifecycle.sealed", intent="restrictive", prev_state_seq=self._seq,
                target_version=target_version, principal_id=principal.principal_id,
                witness=copy.deepcopy(self.witness), **self._state_fields(candidate),
            )
            if record is None:
                raise LifecycleError("audit_write_failed")
            previous_binding = self._binding
            self._sealed = {**seal, "audit_hash": record["record_hash"]}
            self._bind(record)
            if not self._persist():  # enthaelt den Read-back
                self._sealed, self._binding = None, previous_binding
                raise LifecycleError("journal_degraded")
            self._seal_attested = True
            self._flush_checkpoint()
        return {"sealed": True, "attested": True, "targetVersion": target_version}

    def seal_abort(self, principal: Any) -> None:
        self._require_operator(principal)
        if self._sealed:
            raise LifecycleError("already_sealed")
        self.seal_fence = False

    # ============================================================== status
    def status(self) -> dict[str, Any]:
        info = self.gate.quarantine_info()
        blocked = self._blocked_reason()
        return {
            "role": "owner" if self.owner.held else "not_owner",
            "identityMode": "strict",
            "initialized": self.initialized,
            "blocked": blocked,
            "quarantined": info is not None,
            "reasons": [r["reason"] for r in info["reports"]] if info else [],
            "witnessPending": self.witness_pending,
            "epoch": self.gate.quarantine_epoch,
            "stateSeq": self._seq,
            "sealed": bool(self._sealed),
            "inflight": len(self._inflight),
        }

    # =============================================================== close
    def close(self) -> None:
        """Geordnetes Ende: Admission sofort zu; Abschluss und Sperrfreigabe erst,
        nachdem der letzte zugelassene Worker finalisiert hat."""
        self.gate.retire(self._finalize_close)

    def _finalize_close(self) -> None:
        """`clean` nur ohne offene Inferenz."""
        with self._journal_mutex:
            if self.owner.held and self.initialized and not self.readonly:
                clean = not self._inflight and self.gate.active_workers == 0
                if self._persist(clean=clean) and clean:
                    self._append("lifecycle.clean_stop", state_seq=self._seq)
            self.initialized = False
            self.owner.release()

    def abandon(self) -> None:
        """Nur Tests: Prozessende ohne sauberen Abschluss (Sperre weg, kein Marker)."""
        self.owner.release()
