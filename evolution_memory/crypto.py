"""Windows-DPAPI-Schlüsselverwaltung & sicherer 256-Bit-Raw-Key (E07A).

- Erzeugt kryptografisch zufällige 256-Bit-Master-Keys via CSPRNG (secrets).
- Schützt Schlüssel lokal über Windows DPAPI (CryptProtectData / CryptUnprotectData,
  CurrentUser-Scope, CRYPTPROTECT_UI_FORBIDDEN, domänenspezifische Entropie).
- Maskiert Schlüssel in __repr__/__str__ ([REDACTED]) und überschreibt Byte-Puffer
  beim Freigeben (zeroize).
"""

from __future__ import annotations

import ctypes
import os
import re
import secrets
from ctypes import wintypes
from pathlib import Path

DPAPI_ENTROPY = b"evolution.memory.v1.sqlcipher.key"
CRYPTPROTECT_UI_FORBIDDEN = 0x01
HEX_KEY_RE = re.compile(r"^[0-9a-fA-F]{64}\Z")


class KeyManagementError(RuntimeError):
    """Fehler bei Schlüsselerzeugung, DPAPI-Schutz oder Schlüsselvalidierung."""


class _DATA_BLOB(ctypes.Structure):
    _fields_ = [
        ("cbData", wintypes.DWORD),
        ("pbData", ctypes.POINTER(ctypes.c_char)),
    ]


def _make_blob(data: bytes) -> tuple[_DATA_BLOB, ctypes.Array]:
    buf = ctypes.create_string_buffer(data, len(data))
    blob = _DATA_BLOB(len(data), buf)
    return blob, buf


def dpapi_protect(plaintext: bytes, entropy: bytes | None = DPAPI_ENTROPY) -> bytes:
    """Verschlüsselt Bytes über Windows DPAPI (CurrentUser-Scope)."""
    if os.name != "nt":
        raise KeyManagementError("dpapi_unavailable_non_windows")
    if not plaintext:
        raise KeyManagementError("dpapi_empty_plaintext")

    crypt32 = ctypes.WinDLL("crypt32", use_last_error=True)
    kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
    kernel32.LocalFree.argtypes = [wintypes.HLOCAL]
    kernel32.LocalFree.restype = wintypes.HLOCAL
    crypt32.CryptProtectData.argtypes = [
        ctypes.POINTER(_DATA_BLOB),
        wintypes.LPCWSTR,
        ctypes.POINTER(_DATA_BLOB),
        ctypes.c_void_p,
        ctypes.c_void_p,
        wintypes.DWORD,
        ctypes.POINTER(_DATA_BLOB),
    ]
    crypt32.CryptProtectData.restype = wintypes.BOOL

    in_blob, in_buf = _make_blob(plaintext)
    ent_ptr = None
    _ent_buf = None
    if entropy is not None:
        ent_blob, _ent_buf = _make_blob(entropy)
        ent_ptr = ctypes.byref(ent_blob)
    out_blob = _DATA_BLOB()

    try:
        ok = crypt32.CryptProtectData(
            ctypes.byref(in_blob),
            "Operation Evolution Memory Key v1" if entropy is not None else None,
            ent_ptr,
            None,
            None,
            CRYPTPROTECT_UI_FORBIDDEN,
            ctypes.byref(out_blob),
        )
        if not ok:
            err = ctypes.get_last_error()
            raise KeyManagementError(f"dpapi_protect_failed_winerr_{err}")
        return ctypes.string_at(out_blob.pbData, out_blob.cbData)
    finally:
        ctypes.memset(ctypes.addressof(in_buf), 0, len(in_buf))
        if out_blob.pbData:
            ctypes.memset(out_blob.pbData, 0, out_blob.cbData)
            kernel32.LocalFree(out_blob.pbData)


def dpapi_unprotect(ciphertext: bytes, entropy: bytes | None = DPAPI_ENTROPY) -> bytearray:
    """Entschlüsselt DPAPI-geschützte Bytes in einen löschbaren bytearray-Puffer."""
    if os.name != "nt":
        raise KeyManagementError("dpapi_unavailable_non_windows")
    if not ciphertext:
        raise KeyManagementError("dpapi_empty_ciphertext")

    crypt32 = ctypes.WinDLL("crypt32", use_last_error=True)
    kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
    kernel32.LocalFree.argtypes = [wintypes.HLOCAL]
    kernel32.LocalFree.restype = wintypes.HLOCAL
    crypt32.CryptUnprotectData.argtypes = [
        ctypes.POINTER(_DATA_BLOB),
        ctypes.c_void_p,
        ctypes.POINTER(_DATA_BLOB),
        ctypes.c_void_p,
        ctypes.c_void_p,
        wintypes.DWORD,
        ctypes.POINTER(_DATA_BLOB),
    ]
    crypt32.CryptUnprotectData.restype = wintypes.BOOL

    in_blob, _in_buf = _make_blob(ciphertext)
    ent_ptr = None
    _ent_buf = None
    if entropy is not None:
        ent_blob, _ent_buf = _make_blob(entropy)
        ent_ptr = ctypes.byref(ent_blob)
    out_blob = _DATA_BLOB()

    ok = crypt32.CryptUnprotectData(
        ctypes.byref(in_blob),
        None,
        ent_ptr,
        None,
        None,
        CRYPTPROTECT_UI_FORBIDDEN,
        ctypes.byref(out_blob),
    )
    if not ok:
        err = ctypes.get_last_error()
        raise KeyManagementError(f"dpapi_unprotect_failed_winerr_{err}")
    try:
        size = int(out_blob.cbData)
        raw = bytearray(size)
        if size > 0:
            ctypes.memmove((ctypes.c_char * size).from_buffer(raw), out_blob.pbData, size)
        return raw
    finally:
        if out_blob.pbData:
            ctypes.memset(out_blob.pbData, 0, out_blob.cbData)
            kernel32.LocalFree(out_blob.pbData)


class SecureKey:
    """Kapselt einen 256-Bit-Raw-Key mit expliziter Nullung und redigierter Darstellung."""

    def __init__(self, key_bytes: bytes | bytearray) -> None:
        raw = bytearray(key_bytes)
        if len(raw) != 32:
            for i in range(len(raw)):
                raw[i] = 0
            raise KeyManagementError(f"invalid_key_length_{len(raw)}_expected_32")
        self._buf: bytearray = raw
        self._zeroed = False

    @classmethod
    def generate(cls) -> "SecureKey":
        return cls(secrets.token_bytes(32))

    @classmethod
    def from_hex(cls, hex_str: str) -> "SecureKey":
        clean = hex_str.strip()
        if not HEX_KEY_RE.match(clean):
            raise KeyManagementError("invalid_hex_key_format")
        return cls(bytes.fromhex(clean))

    def to_hex_literal(self) -> str:
        """Liefert das strikt validierte 64-Zeichen-Hex-Literal für SQLCipher PRAGMA key."""
        if self._zeroed:
            raise KeyManagementError("secure_key_already_zeroized")
        hx = self._buf.hex()
        if not HEX_KEY_RE.match(hx):
            raise KeyManagementError("invalid_key_hex_output")
        return hx

    def as_bytes(self) -> bytes:
        if self._zeroed:
            raise KeyManagementError("secure_key_already_zeroized")
        return bytes(self._buf)

    def zeroize(self) -> None:
        if not self._zeroed:
            for i in range(len(self._buf)):
                self._buf[i] = 0
            self._zeroed = True

    def __repr__(self) -> str:
        return "SecureKey([REDACTED])"

    def __str__(self) -> str:
        return "SecureKey([REDACTED])"

    def __del__(self) -> None:
        try:
            self.zeroize()
        except Exception:
            pass


class KeyManager:
    """Verwaltet den DPAPI-geschützten Master-Key außerhalb jedes Git-Repositories."""

    def __init__(self, key_file: Path) -> None:
        self.key_file = key_file

    def exists(self) -> bool:
        return self.key_file.is_file()

    def load_or_create(self) -> SecureKey:
        self.key_file.parent.mkdir(parents=True, exist_ok=True)
        if self.key_file.exists():
            return self.load()
        key = SecureKey.generate()
        try:
            protected = dpapi_protect(key.as_bytes())
            tmp = self.key_file.with_suffix(".dpapi.tmp")
            tmp.write_bytes(protected)
            os.replace(tmp, self.key_file)
        except Exception:
            key.zeroize()
            raise
        return key

    def load(self) -> SecureKey:
        if not self.key_file.is_file():
            raise KeyManagementError(f"key_file_missing:{self.key_file}")
        raw_blob = self.key_file.read_bytes()
        unprotected = dpapi_unprotect(raw_blob)
        try:
            return SecureKey(unprotected)
        finally:
            for i in range(len(unprotected)):
                unprotected[i] = 0
