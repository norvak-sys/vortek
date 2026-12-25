"""Audit path with optional SHA-256 hash chain (CA02/CA03).

Getrennt vom verlustbehafteten UI-Activity-Stream. Audit-Eintraege werden
explizit aus vertrauenswuerdigen Feldern gebaut: Principal nur aus dem
geprueften PrincipalContext, Trace nur als Korrelation, keine Tokens, keine
Rohtranskripte, keine privaten Memory-Inhalte, keine freien Modellgedanken.

CA03-Auditintegritaet:
- Jeder Record traegt `prev_hash`, `record_hash` und `integrity` (SHA-256-
  Hash-Kette). Das ist manipulationserkennbar, aber KEINE kryptografische
  Signatur und kein WORM-Schutz: Wer Schreibrechte auf die Datei hat, kann
  die Kette theoretisch neu berechnen.
- `verify_audit_chain` prueft interne Verkettung, Sequenz und Hashes.
- `JsonlAuditBackend` serialisiert Appends zusaetzlich ueber einen
  prozessuebergreifenden OS-Dateilock (Lockdatei im System-Temp), damit
  mehrere Prozesse keine Kette forken.
- Volle Datentraeger/IO-Fehler werden als `AuditError` gemeldet; die Engine
  entscheidet fail-closed.
"""

from __future__ import annotations

import contextlib
import copy
import hashlib
import json
import os
import re
import tempfile
import threading
import time
from collections import deque
from datetime import datetime, timezone
from pathlib import Path
from typing import Any, Iterator

SCHEMA_AUDIT_RECORD_V1 = "vortek.audit-record.v1"
AUDIT_CHAIN_INTEGRITY = "sha256_hash_chain_unsigned"
ZERO_HASH = "0" * 64

_ALLOWED_PRINCIPAL_KEYS = (
    "principal_id",
    "role",
    "actor",
    "session_id",
    "device_id",
    "component",
    "trust_zone",
    "auth_method",
)
_FORBIDDEN_KEY_PARTS = (
    "token",
    "secret",
    "password",
    "credential",
    "transcript",
    "prompt",
    "memory_content",
    "raw_content",
    "raw_parameters",
    "parameters",
)
_FORBIDDEN_VALUE_PREFIXES = ("vpc_", "Bearer ", "crd_")

_PATH_LOCKS: dict[str, threading.Lock] = {}
_PATH_LOCKS_GUARD = threading.Lock()


class AuditError(Exception):
    def __init__(self, code: str, detail: str = "") -> None:
        super().__init__(f"{code}:{detail}" if detail else code)
        self.code = code
        self.detail = detail


def _iso(now: datetime) -> str:
    return now.strftime("%Y-%m-%dT%H:%M:%S.%f")[:-3] + "Z"


def _assert_redacted(obj: Any, path: str = "$") -> None:
    if isinstance(obj, dict):
        for key, value in obj.items():
            low = str(key).lower()
            if any(part in low for part in _FORBIDDEN_KEY_PARTS):
                raise AuditError("audit_record_not_redacted", f"{path}.{key}")
            _assert_redacted(value, f"{path}.{key}")
    elif isinstance(obj, list):
        for idx, item in enumerate(obj):
            _assert_redacted(item, f"{path}[{idx}]")
    elif isinstance(obj, str):
        if obj.startswith(_FORBIDDEN_VALUE_PREFIXES):
            raise AuditError("audit_record_not_redacted", path)


def _principal_projection(principal: Any) -> dict[str, Any] | None:
    if principal is None:
        return None
    out: dict[str, Any] = {
        "principal_id": getattr(principal, "principal_id", "") or "legacy_local_internal",
        "role": getattr(principal, "role", "unknown"),
        "actor": getattr(principal, "actor", "unknown"),
        "session_id": getattr(principal, "session_id", ""),
        "device_id": getattr(principal, "device_id", ""),
        "component": getattr(principal, "component", ""),
        "trust_zone": getattr(principal, "trust_zone", ""),
        "auth_method": getattr(principal, "auth_method", "internal_context"),
    }
    return {k: out[k] for k in _ALLOWED_PRINCIPAL_KEYS}


def _record_hash(record: dict[str, Any]) -> str:
    body = {k: v for k, v in record.items() if k != "record_hash"}
    raw = json.dumps(body, sort_keys=True, separators=(",", ":"), ensure_ascii=False).encode("utf-8")
    return hashlib.sha256(raw).hexdigest()


def verify_audit_chain(records: list[dict[str, Any]], *, require_genesis: bool = True) -> dict[str, Any]:
    """Prueft die SHA-256-Hash-Kette. Keine Signaturpruefung."""
    if not isinstance(records, list):
        return {"valid": False, "records": 0, "head_hash": ZERO_HASH, "genesis_anchored": False, "error": "audit_records_not_list"}
    if not records:
        return {"valid": True, "records": 0, "head_hash": ZERO_HASH, "genesis_anchored": True, "error": None}
    prev_hash = ZERO_HASH
    expected_sequence: int | None = None
    genesis_anchored = True
    for idx, rec in enumerate(records):
        if not isinstance(rec, dict):
            return {"valid": False, "records": len(records), "head_hash": prev_hash, "genesis_anchored": genesis_anchored, "error": f"audit_chain_record_invalid:{idx}"}
        rh = rec.get("record_hash")
        ph = rec.get("prev_hash")
        seq = rec.get("sequence")
        if not isinstance(rh, str) or len(rh) != 64:
            return {"valid": False, "records": len(records), "head_hash": prev_hash, "genesis_anchored": genesis_anchored, "error": f"audit_chain_hash_missing:{idx}"}
        if not isinstance(ph, str) or len(ph) != 64:
            return {"valid": False, "records": len(records), "head_hash": prev_hash, "genesis_anchored": genesis_anchored, "error": f"audit_chain_prev_missing:{idx}"}
        if not isinstance(seq, int) or isinstance(seq, bool) or seq < 1:
            return {"valid": False, "records": len(records), "head_hash": prev_hash, "genesis_anchored": genesis_anchored, "error": f"audit_chain_sequence_invalid:{idx}"}
        if idx == 0:
            genesis_anchored = ph == ZERO_HASH
            if require_genesis and not genesis_anchored:
                return {"valid": False, "records": len(records), "head_hash": prev_hash, "genesis_anchored": False, "error": "audit_chain_not_genesis"}
            expected_sequence = seq
        else:
            if ph != prev_hash:
                return {"valid": False, "records": len(records), "head_hash": prev_hash, "genesis_anchored": genesis_anchored, "error": f"audit_chain_link_mismatch:{idx}"}
            if seq != expected_sequence + 1:
                return {"valid": False, "records": len(records), "head_hash": prev_hash, "genesis_anchored": genesis_anchored, "error": f"audit_chain_sequence_mismatch:{idx}"}
            expected_sequence = seq
        expected_hash = _record_hash(rec)
        if rh != expected_hash:
            return {"valid": False, "records": len(records), "head_hash": prev_hash, "genesis_anchored": genesis_anchored, "error": f"audit_chain_hash_mismatch:{idx}"}
        prev_hash = rh
    return {"valid": True, "records": len(records), "head_hash": prev_hash, "genesis_anchored": genesis_anchored, "error": None}


def _lock_file_for(path: Path) -> Path:
    key = str(path.resolve()).encode("utf-8")
    name = hashlib.sha256(key).hexdigest() + ".lock"
    return Path(tempfile.gettempdir()) / "vortek-audit-locks" / name


def _thread_lock_for(lock_path: Path) -> threading.Lock:
    key = str(lock_path)
    with _PATH_LOCKS_GUARD:
        lock = _PATH_LOCKS.get(key)
        if lock is None:
            lock = threading.Lock()
            _PATH_LOCKS[key] = lock
        return lock


@contextlib.contextmanager
def _cross_process_lock(lock_path: Path) -> Iterator[None]:
    """Serialisiert Appends pro Audit-Datei ueber Threads und Prozesse."""
    try:
        lock_path.parent.mkdir(parents=True, exist_ok=True)
    except OSError as exc:
        raise AuditError("audit_lock_failed", str(exc)) from exc
    lock = _thread_lock_for(lock_path)
    with lock:
        try:
            fh = open(lock_path, "a+b")
        except OSError as exc:
            raise AuditError("audit_lock_failed", str(exc)) from exc
        try:
            fh.seek(0, os.SEEK_END)
            if fh.tell() == 0:
                fh.write(b"0")
                fh.flush()
            if os.name == "nt":
                import msvcrt

                fh.seek(0)
                deadline = time.monotonic() + 5.0
                while True:
                    try:
                        msvcrt.locking(fh.fileno(), msvcrt.LK_NBLCK, 1)
                        break
                    except OSError as exc:
                        if time.monotonic() >= deadline:
                            raise AuditError("audit_lock_timeout", str(exc)) from exc
                        time.sleep(0.005)
                try:
                    yield
                finally:
                    fh.seek(0)
                    try:
                        msvcrt.locking(fh.fileno(), msvcrt.LK_UNLCK, 1)
                    except OSError:
                        pass
            else:
                import fcntl

                fcntl.flock(fh.fileno(), fcntl.LOCK_EX)
                try:
                    yield
                finally:
                    fcntl.flock(fh.fileno(), fcntl.LOCK_UN)
        finally:
            fh.close()


class MemoryAuditBackend:
    """Begrenzter In-Memory-Auditpuffer mit Hash-Kette. Bei vollem Speicher
    wird abgelehnt (kein stilles Verwerfen)."""

    def __init__(self, max_records: int = 5000) -> None:
        if not isinstance(max_records, int) or max_records < 1:
            raise AuditError("audit_config_invalid", "max_records")
        self.max_records = max_records
        self._records: deque[dict[str, Any]] = deque()
        self._lock = threading.RLock()
        self._last_hash = ZERO_HASH
        self._sequence = 0

    def append_chained(self, record: dict[str, Any]) -> dict[str, Any]:
        with self._lock:
            if len(self._records) >= self.max_records:
                raise AuditError("audit_capacity_exceeded", "memory_audit_full")
            chained = copy.deepcopy(record)
            self._sequence += 1
            chained["sequence"] = self._sequence
            chained["prev_hash"] = self._last_hash
            chained["integrity"] = AUDIT_CHAIN_INTEGRITY
            chained.pop("record_hash", None)
            chained["record_hash"] = _record_hash(chained)
            self._records.append(chained)
            self._last_hash = chained["record_hash"]
            return copy.deepcopy(chained)

    def append(self, record: dict[str, Any]) -> None:
        self.append_chained(record)

    def records(self) -> list[dict[str, Any]]:
        with self._lock:
            return copy.deepcopy(list(self._records))

    def verify_chain(self, *, require_genesis: bool = True) -> dict[str, Any]:
        return verify_audit_chain(self.records(), require_genesis=require_genesis)

    def close(self) -> None:
        return None


class JsonlAuditBackend:
    """Dauerhafter Append-only-JSONL-Auditpfad mit Hash-Kette, Rotation,
    Aufbewahrung und prozessuebergreifendem Append-Lock.

    - Speicherbegrenzung: max_file_bytes je Datei, max_files inkl. aktiver Datei.
    - Aufbewahrung: rotierte Dateien aelter als retention_days werden entfernt.
    - Hash-Kette: `prev_hash` verweist auf den vorherigen Record (auch ueber
      Rotationsgrenzen, solange der Vorgaenger noch aufbewahrt wird).
    - Fehlerverhalten: IO-Fehler werden als AuditError gemeldet; kein stilles
      Ignorieren. Der Aufrufer (Engine) entscheidet fail-closed.
    """

    def __init__(
        self,
        path: Path | str,
        *,
        max_file_bytes: int = 1_000_000,
        max_files: int = 3,
        retention_days: int = 30,
        clock=None,
    ) -> None:
        if not isinstance(max_file_bytes, int) or max_file_bytes < 256:
            raise AuditError("audit_config_invalid", "max_file_bytes")
        if not isinstance(max_files, int) or max_files < 1:
            raise AuditError("audit_config_invalid", "max_files")
        if not isinstance(retention_days, int) or retention_days < 1:
            raise AuditError("audit_config_invalid", "retention_days")
        self.path = Path(path)
        self.max_file_bytes = max_file_bytes
        self.max_files = max_files
        self.retention_days = retention_days
        self._clock = clock or (lambda: datetime.now(timezone.utc))
        self._lock = threading.RLock()
        try:
            self.path.parent.mkdir(parents=True, exist_ok=True)
        except OSError as exc:
            raise AuditError("audit_init_failed", str(exc)) from exc

    def _rotated(self, index: int) -> Path:
        return self.path.with_name(self.path.name + f".{index}")

    def _rotate(self) -> None:
        if self.max_files <= 1:
            # Nur aktive Datei erlaubt: alte Datei wird beim Rotieren verworfen.
            if self.path.exists():
                self.path.unlink()
            return
        oldest = self._rotated(self.max_files - 1)
        if oldest.exists():
            oldest.unlink()
        for idx in range(self.max_files - 2, 0, -1):
            src = self._rotated(idx)
            if src.exists():
                src.replace(self._rotated(idx + 1))
        if self.path.exists():
            self.path.replace(self._rotated(1))

    def _prune_retention(self) -> None:
        now_ts = self._clock().timestamp()
        cutoff = now_ts - self.retention_days * 86400
        candidates = [self._rotated(i) for i in range(1, self.max_files)]
        for p in candidates:
            try:
                if p.exists() and p.stat().st_mtime < cutoff:
                    p.unlink()
            except OSError:
                continue

    def _files_old_to_new(self) -> list[Path]:
        files = [self._rotated(i) for i in range(self.max_files - 1, 0, -1)]
        files.append(self.path)
        return files

    def _read_all_unlocked(self) -> list[dict[str, Any]]:
        out: list[dict[str, Any]] = []
        for p in self._files_old_to_new():
            if not p.exists():
                continue
            try:
                for line in p.read_text(encoding="utf-8").splitlines():
                    if not line.strip():
                        continue
                    try:
                        rec = json.loads(line)
                    except json.JSONDecodeError as exc:
                        raise AuditError("audit_log_corrupt", str(p)) from exc
                    if not isinstance(rec, dict):
                        raise AuditError("audit_log_corrupt", str(p))
                    out.append(rec)
            except OSError as exc:
                raise AuditError("audit_read_failed", str(exc)) from exc
        return out

    def _chain_tail_unlocked(self) -> tuple[str, int]:
        records = self._read_all_unlocked()
        if not records:
            return ZERO_HASH, 0
        verification = verify_audit_chain(records, require_genesis=False)
        if not verification["valid"]:
            raise AuditError("audit_chain_corrupt", str(verification.get("error")))
        tail = records[-1]
        tail_hash = tail.get("record_hash")
        seq = tail.get("sequence")
        if not isinstance(tail_hash, str) or len(tail_hash) != 64:
            raise AuditError("audit_log_unchained", str(self.path))
        if not isinstance(seq, int) or isinstance(seq, bool) or seq < 1:
            raise AuditError("audit_log_unchained", str(self.path))
        return tail_hash, seq

    def append_chained(self, record: dict[str, Any]) -> dict[str, Any]:
        lock_path = _lock_file_for(self.path)
        with self._lock:
            with _cross_process_lock(lock_path):
                try:
                    prev_hash, prev_seq = self._chain_tail_unlocked()
                except AuditError:
                    raise
                chained = copy.deepcopy(record)
                chained["sequence"] = prev_seq + 1
                chained["prev_hash"] = prev_hash
                chained["integrity"] = AUDIT_CHAIN_INTEGRITY
                chained.pop("record_hash", None)
                chained["record_hash"] = _record_hash(chained)
                line = json.dumps(chained, sort_keys=True, separators=(",", ":"), ensure_ascii=False) + "\n"
                raw = line.encode("utf-8")
                if len(raw) > self.max_file_bytes:
                    raise AuditError("audit_record_too_large", str(len(raw)))
                try:
                    if self.path.exists() and self.path.stat().st_size > 0:
                        if self.path.stat().st_size + len(raw) > self.max_file_bytes:
                            self._rotate()
                    with self.path.open("ab") as fh:
                        fh.write(raw)
                        fh.flush()
                        os.fsync(fh.fileno())
                    self._prune_retention()
                except AuditError:
                    raise
                except OSError as exc:
                    raise AuditError("audit_write_failed", str(exc)) from exc
                return copy.deepcopy(chained)

    def append(self, record: dict[str, Any]) -> None:
        self.append_chained(record)

    def records(self) -> list[dict[str, Any]]:
        lock_path = _lock_file_for(self.path)
        with self._lock:
            with _cross_process_lock(lock_path):
                return copy.deepcopy(self._read_all_unlocked())

    def verify_chain(self, *, require_genesis: bool = False) -> dict[str, Any]:
        return verify_audit_chain(self.records(), require_genesis=require_genesis)

    def close(self) -> None:
        return None


class AuditLog:
    """Schreibt validierte, redigierte Audit-Records mit Hash-Kette in ein Backend."""

    def __init__(self, backend: Any | None = None, *, clock=None) -> None:
        self._backend = backend or MemoryAuditBackend()
        self._clock = clock or (lambda: datetime.now(timezone.utc))
        self._lock = threading.Lock()
        self._sequence = 0
        self._last_hash = ZERO_HASH
        self._closed = False

    @property
    def backend(self) -> Any:
        return self._backend

    def write(
        self,
        *,
        event_type: str,
        activity_id: str,
        request_id: str,
        principal: Any,
        action_id: str,
        action_version: str,
        action_state: str,
        status: str,
        trace: dict[str, Any] | None = None,
        decision_reason: str | None = None,
        duration_ms: int | None = None,
        error_code: str | None = None,
        budget: dict[str, Any] | None = None,
        verified_progress: dict[str, Any] | None = None,
    ) -> dict[str, Any]:
        if event_type not in (
            "policy.decided",
            "action.started",
            "action.result",
            "action.failed",
            "loop.stopped",
            "integrity.verified",
        ):
            raise AuditError("audit_event_invalid", event_type)
        with self._lock:
            if self._closed:
                raise AuditError("audit_closed")
            record: dict[str, Any] = {
                "schema": SCHEMA_AUDIT_RECORD_V1,
                "audit_id": "aud_" + os.urandom(8).hex(),
                "occurred_at_utc": _iso(self._clock()),
                "event_type": event_type,
                "activity_id": activity_id,
                "request_id": request_id,
                "principal": _principal_projection(principal),
                "trace": (
                    {k: trace[k] for k in ("trace_id", "span_id", "correlation_id") if k in trace}
                    if isinstance(trace, dict)
                    else {}
                ),
                "action": {
                    "action_id": action_id,
                    "action_version": action_version,
                    "state": action_state,
                },
                "status": status,
                "redacted": True,
            }
            if decision_reason is not None:
                record["decision_reason"] = str(decision_reason)[:80]
            if duration_ms is not None:
                record["duration_ms"] = max(0, int(duration_ms))
            if error_code is not None:
                record["error_code"] = str(error_code)[:64]
            if budget is not None:
                record["budget"] = copy.deepcopy(budget)
            if verified_progress is not None:
                record["verified_progress"] = copy.deepcopy(verified_progress)
            return self._persist_record_locked(record)

    def write_integrity_decision(
        self,
        *,
        decision: str,
        reason_code: str | None,
        mode: str,
        publisher_id: str | None = None,
        key_id: str | None = None,
        manifest_version: str | None = None,
        catalog_version: str | None = None,
        manifest_sha256: str | None = None,
        catalog_sha256: str | None = None,
        envelope_sha256: str | None = None,
        integrity_status: str | None = None,
        signature_verified: bool | None = None,
        trust_state_committed: bool | None = None,
    ) -> dict[str, Any]:
        """AD04: Audit-Eintrag fuer Integritaetsentscheidungen ohne Secrets."""
        if decision not in ("accepted", "rejected"):
            raise AuditError("audit_integrity_decision_invalid", str(decision))
        with self._lock:
            if self._closed:
                raise AuditError("audit_closed")
            record: dict[str, Any] = {
                "schema": SCHEMA_AUDIT_RECORD_V1,
                "audit_id": "aud_" + os.urandom(8).hex(),
                "occurred_at_utc": _iso(self._clock()),
                "event_type": "integrity.verified",
                "activity_id": "integrity",
                "request_id": "integrity",
                "principal": None,
                "trace": {},
                "action": {
                    "action_id": "integrity.verify",
                    "action_version": "1",
                    "state": decision,
                },
                "status": decision,
                "redacted": True,
                "integrity_decision": {
                    "decision": decision,
                    "reason_code": (str(reason_code)[:64] if reason_code is not None else None),
                    "mode": str(mode)[:48],
                    "publisher_id": (str(publisher_id)[:48] if publisher_id is not None else None),
                    "key_id": (str(key_id)[:64] if key_id is not None else None),
                    "manifest_version": (str(manifest_version)[:64] if manifest_version is not None else None),
                    "catalog_version": (str(catalog_version)[:64] if catalog_version is not None else None),
                    "manifest_sha256": manifest_sha256,
                    "catalog_sha256": catalog_sha256,
                    "envelope_sha256": envelope_sha256,
                    "integrity_status": (str(integrity_status)[:48] if integrity_status is not None else None),
                    "signature_verified": (bool(signature_verified) if signature_verified is not None else None),
                    "trust_state_committed": (
                        bool(trust_state_committed) if trust_state_committed is not None else None
                    ),
                },
            }
            if reason_code is not None:
                record["decision_reason"] = str(reason_code)[:80]
                record["error_code"] = str(reason_code)[:64]
            return self._persist_record_locked(record)

    _IDENTITY_REJECTION_REASONS = frozenset(
        {
            "identity_missing",
            "identity_invalid",
            "invalid_credential",
            "credential_expired",
            "credential_revoked",
            "session_mismatch",
            "device_mismatch",
            "role_unknown",
            "rate_limited",
        }
    )

    def write_identity_rejection(
        self,
        *,
        channel: str,
        reason_code: str | None,
        credential_presented: bool,
        format_valid: bool,
        turn_ref: str | None = None,
    ) -> dict[str, Any]:
        """CA07-A: Audit fuer abgelehnte Identitaetspruefungen an einem Eintrittskanal.

        Enthaelt bewusst NUR: Kanal, normalisierten Ablehnungsgrund, ob ueberhaupt
        ein Nachweis vorlag, ob dessen Format plausibel war, und eine
        zeichen-/laengenbegrenzte Turn-Referenz. Nie: Nachweis (auch nicht
        teilweise/gehasht), Session-/Geraete-IDs, Transkript, Fehlertexte.
        """
        reason = reason_code if reason_code in self._IDENTITY_REJECTION_REASONS else "identity_invalid"
        ref = None
        if isinstance(turn_ref, str) and re.fullmatch(r"[A-Za-z0-9._:-]{1,64}", turn_ref):
            if not turn_ref.startswith(_FORBIDDEN_VALUE_PREFIXES):
                ref = turn_ref
        with self._lock:
            if self._closed:
                raise AuditError("audit_closed")
            record: dict[str, Any] = {
                "schema": SCHEMA_AUDIT_RECORD_V1,
                "audit_id": "aud_" + os.urandom(8).hex(),
                "occurred_at_utc": _iso(self._clock()),
                "event_type": "identity.rejected",
                "activity_id": "identity",
                "request_id": ref or "identity",
                "principal": None,
                "trace": {},
                "action": {"action_id": "identity.verify", "action_version": "1", "state": "rejected"},
                "status": "rejected",
                "redacted": True,
                "decision_reason": reason,
                "error_code": reason,
                "identity_rejection": {
                    "channel": str(channel)[:32] if isinstance(channel, str) else "unknown",
                    "reason_code": reason,
                    "evidence_presented": bool(credential_presented),
                    "evidence_format_valid": bool(format_valid),
                },
            }
            return self._persist_record_locked(record)

    def _persist_record_locked(self, record: dict[str, Any]) -> dict[str, Any]:
        _assert_redacted(record)
        append_chained = getattr(self._backend, "append_chained", None)
        if callable(append_chained):
            stored = append_chained(record)
            if not isinstance(stored, dict):
                stored = copy.deepcopy(record)
            return copy.deepcopy(stored)

        # Fallback fuer einfache Test-/Custom-Backends ohne Chain-Unterstuetzung.
        self._sequence += 1
        fallback = copy.deepcopy(record)
        fallback["sequence"] = self._sequence
        fallback["prev_hash"] = self._last_hash
        fallback["integrity"] = AUDIT_CHAIN_INTEGRITY
        fallback.pop("record_hash", None)
        fallback["record_hash"] = _record_hash(fallback)
        self._backend.append(fallback)
        self._last_hash = fallback["record_hash"]
        return copy.deepcopy(fallback)

    def records(self, limit: int | None = None) -> list[dict[str, Any]]:
        records = self._backend.records()
        if limit is not None:
            if limit <= 0:
                return []
            records = records[-limit:]
        return records

    def verify_chain(self, *, require_genesis: bool = True) -> dict[str, Any]:
        verify = getattr(self._backend, "verify_chain", None)
        if callable(verify):
            return verify(require_genesis=require_genesis)
        return verify_audit_chain(self.records(), require_genesis=require_genesis)

    def count(self) -> int:
        return len(self._backend.records())

    def close(self) -> None:
        with self._lock:
            self._closed = True
        close_fn = getattr(self._backend, "close", None)
        if callable(close_fn):
            close_fn()
