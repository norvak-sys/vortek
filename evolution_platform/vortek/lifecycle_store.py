"""CA07-G1-C: Dauerhafte Bausteine des Inferenz-Lifecycle.

* `LifecycleOwner`  - lebenslange, nicht wartende OS-Byte-Sperre.
* `LifecycleJournal`- Zwei-Slot-Generationenspeicher (DPAPI), tmp+fsync+rename+Read-back.
* `LifecycleAudit`  - eigene hash-verkettete Senke, S/D-Klassen, Torn-Tail-Reparatur.

Garantiegrenze: zugesagt wird bei Prozessabsturz "alt oder neu, nie gemischt". Fuer
OS-Absturz und Stromausfall wird KEINE Dauerhaftigkeit des letzten Uebergangs zugesagt
(kein Verzeichnis-Flush, Geraete-Schreibcache nicht pruefbar).
"""

from __future__ import annotations

import hashlib
import json
import os
import secrets
import threading
from datetime import datetime, timezone
from pathlib import Path
from typing import Any, Callable

from .audit import AuditError, JsonlAuditBackend, verify_audit_chain

SCHEMA = "vortek.inference-lifecycle.v1"
SCHEMA_VERSION = 1
AUDIT_SCHEMA = "vortek.lifecycle-audit.v1"
DPAPI_ENTROPY = b"NORVAK-VORTEK-LIFECYCLE-V1"
STEM = "inference-lifecycle.v1"
SLOTS = ("A", "B")
MAX_SLOT_BYTES = 262_144

# Nur diese Typen sind diagnostisch; alles andere (auch Unbekanntes) ist zustandstragend.
DIAGNOSTIC_EVENTS = frozenset(
    {
        "lifecycle.start",
        "lifecycle.clean_stop",
        "lifecycle.release_completed",
        "lifecycle.release_aborted",
        "lifecycle.release_orphaned",
        "lifecycle.seal_orphaned",
        "lifecycle.audit_tail_repaired",
        "lifecycle.recovered_s_record",
    }
)

Hook = Callable[[str], None]


def _no_hook(_point: str) -> None:
    return None


class StoreError(Exception):
    def __init__(self, code: str) -> None:
        super().__init__(code)
        self.code = code


def canonical(value: Any) -> bytes:
    return json.dumps(value, sort_keys=True, separators=(",", ":"), ensure_ascii=False).encode("utf-8")


def digest(value: Any) -> str:
    return hashlib.sha256(canonical(value)).hexdigest()


# Rueckverweise auf den Audit-Record entstehen erst NACH dessen Hash. Sie gehoeren deshalb
# nie zum attestierten Zustand (sonst waere die Projektion zyklisch).
_AUDIT_BACKREFS = {"last_release": ("audit_seq", "audit_hash"), "sealed": ("audit_hash",)}


def state_projection(body: dict[str, Any]) -> dict[str, Any]:
    """Kanonische, zyklenfreie Projektion des attestierten Zustands: identisch vor und
    nach der Audit-Bindung."""
    projected = {k: v for k, v in body.items() if k not in ("audit_binding", "unaudited")}
    for key, backrefs in _AUDIT_BACKREFS.items():
        value = projected.get(key)
        if isinstance(value, dict):
            projected[key] = {k: v for k, v in value.items() if k not in backrefs}
    return projected


def state_hash(body: dict[str, Any]) -> str:
    return digest(state_projection(body))


def _is_seq(value: Any) -> bool:
    return isinstance(value, int) and not isinstance(value, bool)


def release_attested(body: dict[str, Any], records: list[dict[str, Any]]) -> bool:
    """`last_release` ist durch genau seinen Autorisierungsrecord (oder einen Checkpoint
    nach dessen Rotation) belegt."""
    release = body["last_release"]
    witness = body["witness"] or {}
    for rec in records:
        event = rec.get("event_type")
        if event == "lifecycle.checkpoint" and rec.get("attested_release") == release:
            return True
        if (
            event == "lifecycle.release_authorized"
            and rec.get("record_hash") == release.get("audit_hash")
            and rec.get("sequence") == release.get("audit_seq")
            and rec.get("epoch") == release.get("epoch")
            and rec.get("digest") == release.get("digest")
            and _is_seq(rec.get("state_seq"))
            and rec["state_seq"] <= body["state_seq"]
            and (rec.get("new_witness") or {}).get("gw") == witness.get("gw")
        ):
            return True
    return False


def seal_attested(body: dict[str, Any], records: list[dict[str, Any]]) -> bool:
    """`sealed` ist durch genau seinen Seal-Record (oder einen Checkpoint danach) belegt."""
    seal = body["sealed"]
    for rec in records:
        event = rec.get("event_type")
        if event == "lifecycle.checkpoint" and rec.get("attested_seal") == seal:
            return True
        if (
            event == "lifecycle.sealed"
            and rec.get("record_hash") == seal.get("audit_hash")
            and rec.get("target_version") == seal.get("target_version")
            and rec.get("witness") == body["witness"]
            and _is_seq(rec.get("state_seq"))
            and rec["state_seq"] <= body["state_seq"]
            and _is_seq(rec.get("epoch"))
            and rec["epoch"] <= body["epoch"]
        ):
            return True
    return False


_AUTHORIZATIONS = {
    "lifecycle.release_authorized": ("last_release", "lifecycle.release_orphaned"),
    "lifecycle.sealed": ("sealed", "lifecycle.seal_orphaned"),
}


def verify_audit_binding(
    body: dict[str, Any], records: list[dict[str, Any]]
) -> tuple[str | None, list[tuple[str, str]]]:
    """Gemeinsamer Startup-Validator (Strict und Legacy), HF03 §1.3 B1-B4.

    Rueckgabe: (Problemcode | None, verwaiste Autorisierungen als (D-Typ, Record-Hash)).
    """
    orphans: list[tuple[str, str]] = []
    binding = body["audit_binding"]
    if not records:
        return "audit_missing", orphans
    if not binding:
        return "audit_binding_missing", orphans
    index = next(
        (
            i
            for i, rec in enumerate(records)
            if rec.get("record_hash") == binding.get("record_hash")
            and rec.get("sequence") == binding.get("seq")
            and rec.get("state_seq") == binding.get("state_seq")
        ),
        None,
    )
    if index is None:
        return "audit_truncated", orphans
    current, current_hash = body["state_seq"], state_hash(body)
    previous = binding.get("state_seq", 0)
    current_orphans = 0
    for rec in records[index + 1 :]:
        event = rec.get("event_type")
        if rec.get("record_class") == "D" and str(event).startswith("lifecycle."):
            continue
        seq = rec.get("state_seq")
        if not _is_seq(seq):
            return "lifecycle_state_stale", orphans
        if event in _AUTHORIZATIONS:
            field, orphan_type = _AUTHORIZATIONS[event]
            committed = body[field]
            if not (committed and committed.get("audit_hash") == rec.get("record_hash")):
                prior = rec.get("prev_state_seq")
                if not _is_seq(prior) or prior > current:
                    return "lifecycle_state_stale", orphans
                current_orphans += prior == current   # ueberholte sind unbegrenzt
                if current_orphans > 1:
                    return "lifecycle_orphan_conflict", orphans
                orphans.append((orphan_type, str(rec.get("record_hash"))))
                continue  # verwaist: autorisiert nie etwas
        if not previous < seq <= current or (seq == current and rec.get("state_hash") != current_hash):
            return "lifecycle_state_stale", orphans
        previous = seq
    if body["quarantine"] is None:
        if body["last_release"] and not release_attested(body, records):
            return "lifecycle_release_unattested", orphans
        if body["sealed"] and not seal_attested(body, records):
            return "lifecycle_seal_unattested", orphans
    bound = records[index]
    if binding.get("state_seq") == current and bound.get("state_hash") != current_hash:
        return "audit_state_mismatch", orphans
    return None, orphans


def verify_sealed_for_legacy(state_dir: Path, audit_path: Path | None) -> str | None:
    """Darf der geschuetzte Legacy-Start ueber dieses Journal laufen? Nur lesend (kein
    Reparieren, kein Schreiben). None = ja."""
    status, body = LifecycleJournal(state_dir).load()
    if status != "ok" or not body:
        return f"journal_{status}"
    if not body["sealed"] or body["quarantine"] is not None or body["inflight"] or body["unaudited"]:
        return "journal_not_sealed"
    if not body["clean"]:   # Seal allein belegt kein Ende der Strict-Sitzung (HF03 §4.5)
        return "journal_not_stopped"
    if audit_path is None or not audit_path.exists():
        return "audit_missing"
    try:
        records = LifecycleAudit(audit_path).records()
    except (AuditError, OSError, ValueError):
        return "audit_invalid"
    problem, _orphans = verify_audit_binding(body, records)
    if problem:
        return problem
    # "sealed+attested+stopped": der Abschlusseintrag muss zu genau diesem Stand gehoeren.
    if not any(
        r.get("event_type") == "lifecycle.clean_stop" and r.get("state_seq") == body["state_seq"]
        for r in records
    ):
        return "clean_stop_missing"
    return None


def default_state_dir() -> Path | None:
    explicit = os.environ.get("NORVAK_LIFECYCLE_DIR")
    if explicit:
        return Path(explicit)
    base = os.environ.get("LOCALAPPDATA")
    return Path(base) / "NORVAK" / "State" if base else None


def slot_path(state_dir: Path, slot: str) -> Path:
    return state_dir / f"{STEM}.{slot}"


def journal_present(state_dir: Path) -> bool:
    return any(slot_path(state_dir, s).exists() for s in SLOTS)


def _default_protect(data: bytes) -> bytes:
    from evolution_memory.crypto import dpapi_protect

    return dpapi_protect(data, entropy=DPAPI_ENTROPY)


def _default_unprotect(data: bytes) -> bytes:
    from evolution_memory.crypto import dpapi_unprotect

    return dpapi_unprotect(data, entropy=DPAPI_ENTROPY)


# --------------------------------------------------------------------- owner
_HELD: set[str] = set()
_HELD_GUARD = threading.Lock()


class LifecycleOwner:
    """Exklusive Eigentuemerschaft ueber die gesamte Prozesslaufzeit. Ein Versuch, kein Warten."""

    def __init__(self, state_dir: Path) -> None:
        self.state_dir = state_dir
        self.nonce = secrets.token_hex(16)
        self.path = state_dir / f"{STEM}.lock"
        self._fh: Any = None
        self._key = os.path.normcase(str(self.path.resolve(strict=False)))

    @property
    def held(self) -> bool:
        return self._fh is not None

    def acquire(self) -> bool:
        with _HELD_GUARD:
            if self._key in _HELD:
                return False
            try:
                self.state_dir.mkdir(parents=True, exist_ok=True)
                fh = open(self.path, "a+b")
            except OSError:
                return False
            try:
                fh.seek(0, os.SEEK_END)
                if fh.tell() == 0:
                    fh.write(b"0")
                    fh.flush()
                fh.seek(0)
                if os.name == "nt":
                    import msvcrt

                    msvcrt.locking(fh.fileno(), msvcrt.LK_NBLCK, 1)
                else:  # pragma: no cover - Zielsystem ist Windows
                    import fcntl

                    fcntl.flock(fh.fileno(), fcntl.LOCK_EX | fcntl.LOCK_NB)
            except OSError:
                fh.close()
                return False
            self._fh = fh
            _HELD.add(self._key)
        try:  # rein diagnostisch, nie Entscheidungsgrundlage
            (self.state_dir / f"{STEM}.owner.json").write_text(
                json.dumps({"owner_nonce": self.nonce, "pid": os.getpid()}), encoding="utf-8"
            )
        except OSError:
            pass
        return True

    def still_valid(self) -> bool:
        """Erkennt, dass die Sperrdatei unter dem Handle ausgetauscht oder entfernt wurde."""
        if self._fh is None:
            return False
        try:
            a, b = os.fstat(self._fh.fileno()), os.stat(self.path)
        except OSError:
            return False
        return (a.st_ino, a.st_dev) == (b.st_ino, b.st_dev)

    def release(self) -> None:
        with _HELD_GUARD:
            fh, self._fh = self._fh, None
            if fh is None:
                return
            _HELD.discard(self._key)
        try:
            if os.name == "nt":
                import msvcrt

                fh.seek(0)
                msvcrt.locking(fh.fileno(), msvcrt.LK_UNLCK, 1)
        except OSError:
            pass
        finally:
            fh.close()


# ------------------------------------------------------------------- journal
class LifecycleJournal:
    """Zwei Slots, jeder ein geschuetzter Blob `{seq, body, checksum}`. Hoechste gueltige
    `seq` gilt. Ein fehlender, beschaedigter oder widerspruechlicher Slot ist nie ein
    Grund, still den anderen zu uebernehmen."""

    def __init__(
        self,
        state_dir: Path,
        *,
        protect: Callable[[bytes], bytes] | None = None,
        unprotect: Callable[[bytes], bytes] | None = None,
        hook: Hook = _no_hook,
        owner: "LifecycleOwner | None" = None,
    ) -> None:
        self.state_dir = state_dir
        self.owner = owner   # ohne gehaltene Eigentuemerschaft: nur lesen
        self._protect = protect or _default_protect
        self._unprotect = unprotect or _default_unprotect
        self.hook = hook
        self.active: str | None = None
        self.expected_checksum: str | None = None

    def _read_slot(self, slot: str) -> tuple[str, dict[str, Any] | None]:
        """('missing'|'damaged'|'newer_schema'|'ok', blob)"""
        path = slot_path(self.state_dir, slot)
        try:
            if not path.exists():
                return "missing", None
            raw = path.read_bytes()
            if not raw or len(raw) > MAX_SLOT_BYTES:
                return "damaged", None
            blob = json.loads(self._unprotect(raw).decode("utf-8"))
            body = blob["body"]
            if not isinstance(body, dict) or body.get("schema") != SCHEMA:
                return "damaged", None
            version = body.get("schema_version")
            if not isinstance(version, int) or isinstance(version, bool) or version < 1:
                return "damaged", None
            if version > SCHEMA_VERSION or body.get("min_schema", 1) > SCHEMA_VERSION:
                return "newer_schema", None
            seq = blob["seq"]
            if not isinstance(seq, int) or isinstance(seq, bool) or seq < 1 or body.get("state_seq") != seq:
                return "damaged", None
            if blob["checksum"] != digest(body):
                return "damaged", None
            _validate_body(body)
            return "ok", blob
        except Exception:  # noqa: BLE001 - jede Unlesbarkeit ist ein Schaden
            return "damaged", None

    def load(self) -> tuple[str, dict[str, Any] | None]:
        """(Status, Body). Status: ok | missing | slot_missing | slot_damaged | slot_conflict |
        newer_schema. Bei nicht-`ok` ist der Body nur Anzeige-/Sequenzhinweis."""
        results = {s: self._read_slot(s) for s in SLOTS}
        kinds = [k for k, _ in results.values()]
        valid = [(s, b) for s, (k, b) in results.items() if k == "ok"]
        best = max(valid, key=lambda item: item[1]["seq"]) if valid else None
        if best:
            self.active, self.expected_checksum = best[0], best[1]["checksum"]
        body = best[1]["body"] if best else None
        if "newer_schema" in kinds:
            return "newer_schema", body
        if "damaged" in kinds:
            return "slot_damaged", body
        if kinds == ["missing", "missing"]:
            return "missing", None
        if "missing" in kinds:
            return "slot_missing", body
        a, b = valid[0][1], valid[1][1]
        if a["seq"] == b["seq"] and a["checksum"] != b["checksum"]:
            return "slot_conflict", body
        return "ok", body

    def unchanged(self) -> bool:
        """CAS: der zuletzt gelesene/geschriebene Stand ist noch der hoechste auf der Platte."""
        if self.active is None:
            return not journal_present(self.state_dir)
        kind, blob = self._read_slot(self.active)
        if kind != "ok" or blob["checksum"] != self.expected_checksum:
            return False
        other = SLOTS[1] if self.active == SLOTS[0] else SLOTS[0]
        kind2, blob2 = self._read_slot(other)
        return kind2 != "ok" or blob2["seq"] < blob["seq"]

    def prepare(self, body: dict[str, Any]) -> tuple[Path, str, str]:
        """Kandidat als tmp schreiben und fsyncen; noch nicht als Zustand sichtbar."""
        self._require_owner()
        target = SLOTS[1] if self.active == SLOTS[0] else SLOTS[0]
        checksum = digest(body)
        raw = self._protect(canonical({"seq": body["state_seq"], "body": body, "checksum": checksum}))
        tmp = self.state_dir / f"{STEM}.{secrets.token_hex(8)}.tmp"
        with open(tmp, "xb") as fh:
            fh.write(raw)
            self.hook("journal.tmp_written")
            fh.flush()
            os.fsync(fh.fileno())
        self.hook("journal.tmp_synced")
        return tmp, target, checksum

    def publish(self, prepared: tuple[Path, str, str]) -> None:
        """Sichtbar machen: ein einziger rename auf den inaktiven Slot."""
        self._require_owner()
        tmp, target, checksum = prepared
        os.replace(tmp, slot_path(self.state_dir, target))
        self.active, self.expected_checksum = target, checksum

    def _require_owner(self) -> None:
        if self.owner is None or not self.owner.held:
            raise StoreError("lifecycle_owner_required")

    def verify_published(self) -> bool:
        kind, blob = self._read_slot(self.active or "A")
        return kind == "ok" and blob["checksum"] == self.expected_checksum

    def write(self, body: dict[str, Any]) -> None:
        prepared = self.prepare(body)
        self.hook("journal.before_rename")
        self.publish(prepared)
        self.hook("journal.after_rename")
        if not self.verify_published():
            raise StoreError("journal_readback_mismatch")

    def preserve_invalid(self) -> None:
        self._require_owner()
        for slot in SLOTS:
            kind, _ = self._read_slot(slot)
            if kind not in ("damaged", "newer_schema"):
                continue
            path = slot_path(self.state_dir, slot)
            for n in range(1, 1000):
                copy = path.with_name(f"{path.name}.invalid.{n}")
                if not copy.exists():
                    copy.write_bytes(path.read_bytes())
                    break

    def discard_tmp(self) -> None:
        self._require_owner()
        for path in self.state_dir.glob(f"{STEM}.*.tmp"):
            try:
                path.unlink()
            except OSError:
                pass


def _validate_body(body: dict[str, Any]) -> None:
    for key in ("epoch", "clean", "inflight", "quarantine", "witness", "sealed", "last_release",
                "audit_binding", "unaudited", "writer"):
        if key not in body:
            raise StoreError("journal_field_missing")
    if not isinstance(body["epoch"], int) or isinstance(body["epoch"], bool) or body["epoch"] < 0:
        raise StoreError("journal_epoch_invalid")
    if not isinstance(body["clean"], bool) or not isinstance(body["inflight"], list):
        raise StoreError("journal_type_invalid")
    if not isinstance(body["unaudited"], list):
        raise StoreError("journal_type_invalid")
    for key in ("quarantine", "witness", "sealed", "last_release", "audit_binding"):
        if body[key] is not None and not isinstance(body[key], dict):
            raise StoreError("journal_type_invalid")


# --------------------------------------------------------------------- audit
class LifecycleAudit:
    """Eigene Hash-Kette. `max_files >= 3` und sehr lange Aufbewahrung; nach jeder
    Rotation folgt ein Checkpoint, damit das Bindungsziel nie in der aeltesten Datei liegt."""

    def __init__(
        self,
        path: Path,
        *,
        max_file_bytes: int = 1_000_000,
        max_files: int = 4,
        retention_days: int = 36500,
        hook: Hook = _no_hook,
    ) -> None:
        self.path = path
        self.config_safe = max_files >= 3 and retention_days >= 30
        self.hook = hook
        self._max_file_bytes = max_file_bytes
        self.backend = JsonlAuditBackend(
            path, max_file_bytes=max_file_bytes, max_files=max_files, retention_days=retention_days
        )

    def records(self) -> list[dict[str, Any]]:
        records = self.backend.records()
        result = verify_audit_chain(records, require_genesis=False)
        if not result["valid"]:
            raise AuditError("audit_chain_corrupt", str(result.get("error")))
        return records

    def append(self, event_type: str, **fields: Any) -> tuple[dict[str, Any], bool]:
        """Schreibt mit fsync. Rueckgabe: (Record, rotiert)."""
        record = {
            "schema": AUDIT_SCHEMA,
            "event_type": event_type,
            "record_class": "D" if event_type in DIAGNOSTIC_EVENTS else "S",
            "occurred_at_utc": datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%S.%fZ"),
            **fields,
        }
        self.hook(f"audit.before:{event_type}")
        before = self._size()
        stored = self.backend.append_chained(record)
        self.hook(f"audit.after:{event_type}")
        return stored, self._size() < before

    def _size(self) -> int:
        try:
            return self.path.stat().st_size
        except OSError:
            return 0

    def repair_torn_tail(self) -> bool:
        """Nur eine unvollstaendige letzte Zeile der aktiven Datei; Original bleibt als Kopie."""
        try:
            raw = self.path.read_bytes()
        except OSError:
            return False
        lines = raw.split(b"\n")
        tail = [i for i, line in enumerate(lines) if line.strip()]
        if not tail:
            return False
        bad = []
        for i in tail:
            try:
                if not isinstance(json.loads(lines[i].decode("utf-8")), dict):
                    bad.append(i)
            except (ValueError, UnicodeDecodeError):
                bad.append(i)
        if bad != [tail[-1]]:
            return False
        good = b"".join(line + b"\n" for line in lines[: bad[0]] if line.strip())
        try:
            for n in range(1, 1000):
                copy = self.path.with_name(f"{self.path.name}.torn.{n}")
                if not copy.exists():
                    with open(copy, "xb") as fh:
                        fh.write(raw)
                        fh.flush()
                        os.fsync(fh.fileno())
                    break
            else:
                return False
            tmp = self.path.with_name(self.path.name + ".repair.tmp")
            with open(tmp, "wb") as fh:
                fh.write(good)
                fh.flush()
                os.fsync(fh.fileno())
            os.replace(tmp, self.path)
            self.append("lifecycle.audit_tail_repaired", removed_bytes=len(raw) - len(good),
                        removed_sha256=hashlib.sha256(raw[len(good):]).hexdigest())
        except (OSError, AuditError):
            return False
        return True
