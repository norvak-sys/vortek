"""AD04-I01 - Signed Manifest & Action Catalog Integrity: tests.

Covers RFC 8032 / RFC 8785 vectors, positive signed verification, all negative
paths from AD04_TEST_PLAN (T01-T32), trust state locking/concurrency, audit,
server/registry integration and isolated test material only.
"""

from __future__ import annotations

if __name__ == "__main__":
    import _isolate  # noqa: F401,E402 - direkter Aufruf: Profilisolation
import copy
import json
import os
import shutil
import stat
import struct
import re
import subprocess
import sys
import tempfile
import threading
import unittest
from datetime import datetime, timedelta, timezone
from pathlib import Path
from unittest import mock

REPO_ROOT = Path(__file__).resolve().parent.parent
if str(REPO_ROOT) not in sys.path:
    sys.path.insert(0, str(REPO_ROOT))

from evolution_platform.server import create_platform_server
from evolution_platform.resource_coordinator import ResourceCoordinator
from evolution_platform.runtime_manager import UnifiedRuntimeManager
from evolution_platform.vortek.audit import AuditError, AuditLog, MemoryAuditBackend, verify_audit_chain
from evolution_platform.vortek.contracts import canonical_json_bytes
from evolution_platform.vortek.integrity import (
    DEFAULT_ENVELOPE_PATH,
    ENV_INTEGRITY_MODE,
    ENV_TRUST_STATE_PATH,
    ENV_TRUST_STORE_PATH,
    INTEGRITY_MODE_DEVELOPMENT_UNSIGNED,
    INTEGRITY_MODE_PRODUCTION,
    INTEGRITY_STATUS_DEV_UNSIGNED,
    INTEGRITY_STATUS_SIGNED,
    IntegrityError,
    b64url_decode_strict,
    b64url_encode,
    bootstrap_trust_state,
    build_signed_envelope,
    canonicalize_json,
    catalog_sha256,
    ed25519_public_from_seed,
    ed25519_sign_raw,
    ed25519_verify_raw,
    ensure_protected_directory,
    envelope_sha256,
    envelope_signing_bytes,
    key_id_from_public_key_bytes,
    load_strict_json_file,
    manifest_sha256,
    parse_strict_json_bytes,
    resolve_integrity_mode,
    spki_sha256_from_public_key_bytes,
    validate_envelope_document,
    validate_registry_documents,
    validate_trust_state_doc,
    validate_trust_store_doc,
    verify_registry_bundle,
)
from evolution_platform.vortek import integrity as integrity_mod
from evolution_platform.vortek.registry import (
    CapabilityRegistry,
    RegistryConfig,
    RegistryError,
    build_default_registry,
)

FIXED_NOW = datetime(2026, 12, 20, 13, 0, 0, tzinfo=timezone.utc)
FIXED_ISO = "2026-12-20T13:00:00Z"
FIXTURE_DIR = REPO_ROOT / "tests" / "fixtures" / "ad04"
SEED_HEX = (FIXTURE_DIR / "test_signing_key.seed").read_text(encoding="utf-8").strip()
TEST_SEED = bytes.fromhex(SEED_HEX)
OTHER_SEED = bytes.fromhex(
    "4ccd089b28ff96da9db6c346ec114e0f5b8a319f35aba624da8cf6ed4fb8a6fb"
)  # RFC 8032 TEST 2 secret (public test vector, test material only)
MANIFEST_PATH = REPO_ROOT / "contracts" / "vortek" / "manifest.v1.json"
CATALOG_PATH = REPO_ROOT / "contracts" / "vortek" / "action_catalog.json"
ENVELOPE_PATH = REPO_ROOT / "contracts" / "vortek" / "vortek.signature-envelope.v1.json"
STORE_TEMPLATE = json.loads((FIXTURE_DIR / "trust_store.template.json").read_text(encoding="utf-8"))


def _load(path: Path) -> dict:
    return parse_strict_json_bytes(Path(path).read_bytes(), label=path.name)


def _write_json(path: Path, doc: dict) -> None:
    path.write_text(json.dumps(doc, indent=2, ensure_ascii=False) + "\n", encoding="utf-8", newline="\n")



def inherited_dacl_aces(path: Path) -> list[str]:
    """Geerbte ACEs der DACL (SDDL-Flag `ID`), sprachunabhaengig. Jeder Fehler beim
    Lesen ist ein Testfehler, nie ein leeres Ergebnis."""
    with tempfile.TemporaryDirectory() as scratch:
        saved = Path(scratch) / "acl.sddl"
        proc = subprocess.run(["icacls", str(path), "/save", str(saved)],
                              capture_output=True, timeout=30)
        if proc.returncode != 0:
            raise AssertionError(f"icacls_failed:{proc.returncode}")
        lines = saved.read_bytes().decode("utf-16-le").strip().splitlines()
    match = re.search(r"D:[A-Z_]*((?:\([^)]*\))+)", lines[-1] if lines else "")
    if not match:
        raise AssertionError("dacl_missing_or_empty")
    aces = re.findall(r"\(([^)]*)\)", match.group(1))
    return [ace for ace in aces if "ID" in re.findall("..", ace.split(";")[1])]


class _FailingAuditBackend:
    def append_chained(self, record):
        raise AuditError("audit_write_failed", "disk_full")

    def records(self):
        return []

    def close(self):
        return None


class _FakeOllama:
    def list_models(self):
        return []

    def warm_model(self, model, keep_alive="2m"):
        return True, 0.0, None


def _start_platform_server():
    def forbidden(*_a, **_k):
        raise AssertionError("probe must not be called")

    rc = ResourceCoordinator(ollama=_FakeOllama(), gpu_probe=forbidden, mem_probe=forbidden, cpu_probe=forbidden)
    rt = UnifiedRuntimeManager(
        resource_coordinator=rc,
        gateway_port=1,
        voice_port=1,
        process_probe=forbidden,
        port_probe=forbidden,
        j04_probe=forbidden,
    )
    return create_platform_server(
        port=0, auth_token="test-ad04-token", resource_coordinator=rc, runtime_manager=rt
    )


def _start_ad04_server():
    server, _token = _start_platform_server()
    return server


class AD04Base(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = Path(tempfile.mkdtemp(prefix="norvak-ad04-test-"))
        ensure_protected_directory(self.tmp, code="integrity_trust_store_invalid")
        self.store_path = self.tmp / "trust-store.v1.json"
        self.state_path = self.tmp / "trust-state.v1.json"
        _write_json(self.store_path, copy.deepcopy(STORE_TEMPLATE))
        bootstrap_trust_state(trust_state_path=self.state_path, confirm=True)
        self.manifest = _load(MANIFEST_PATH)
        self.catalog = _load(CATALOG_PATH)

    def tearDown(self) -> None:
        shutil.rmtree(self.tmp, ignore_errors=True)

    # ------------------------------------------------------------- helpers
    def _reset_state(self) -> None:
        for p in (self.state_path, self.state_path.with_name("trust-state.v1.lock")):
            try:
                p.unlink()
            except FileNotFoundError:
                pass
        bootstrap_trust_state(trust_state_path=self.state_path, confirm=True)

    def _write_store(self, doc: dict, path: Path | None = None) -> Path:
        target = path or self.store_path
        _write_json(target, doc)
        return target

    def _write_docs(self, manifest: dict, catalog: dict, prefix: str = "docs") -> tuple[Path, Path]:
        d = self.tmp / prefix
        d.mkdir(exist_ok=True)
        m = d / "manifest.v1.json"
        c = d / "action_catalog.json"
        _write_json(m, manifest)
        _write_json(c, catalog)
        return m, c

    def _sign_docs(
        self,
        manifest: dict,
        catalog: dict,
        *,
        seed: bytes = TEST_SEED,
        publisher_id: str = "norvak-local",
        issued_at_utc: str = "2026-12-20T12:00:00Z",
        prefix: str = "signed",
    ) -> tuple[Path, Path, Path]:
        m, c = self._write_docs(manifest, catalog, prefix=prefix)
        env = build_signed_envelope(
            manifest,
            catalog,
            private_seed=seed,
            publisher_id=publisher_id,
            issued_at_utc=issued_at_utc,
        )
        d = self.tmp / prefix
        e = d / "vortek.signature-envelope.v1.json"
        _write_json(e, env)
        return m, c, e

    def _verify(self, **overrides):
        params = dict(
            trust_store_path=self.store_path,
            trust_state_path=self.state_path,
            now=FIXED_NOW,
        )
        params.update(overrides)
        return verify_registry_bundle(**params)

    def _assert_code(self, expected_code: str, **overrides):
        with self.assertRaises(IntegrityError) as ctx:
            self._verify(**overrides)
        self.assertEqual(ctx.exception.code, expected_code)
        return ctx.exception

    def _state_doc(self) -> dict:
        return integrity_mod._read_trust_state(self.state_path, unprotect=integrity_mod._dpapi_unprotect)


# ---------------------------------------------------------------- vectors
class TestAD04CanonicalizationVectors(unittest.TestCase):
    def test_rfc8785_section_3_2_2_and_3_2_3_vector(self):
        raw = (
            '{\n'
            '  "numbers": [333333333.33333329, 1E30, 4.50,\n'
            '              2e-3, 0.000000000000000000000000001],\n'
            '  "string": "\\u20ac$\\u000F\\u000aA\'\\u0042\\u0022\\u005c\\\\\\"\\/",\n'
            '  "literals": [null, true, false]\n'
            '}'
        ).encode("utf-8")
        obj = parse_strict_json_bytes(raw, label="rfc8785")
        expected = (
            '{"literals":[null,true,false],"numbers":[333333333.3333333,1e+30,4.5,0.002,1e-27],'
            '"string":"\u20ac$\\u000f\\nA\'B\\"\\\\\\\\\\"/"}'
        ).encode("utf-8")
        self.assertEqual(canonicalize_json(obj), expected)

    def test_rfc8785_appendix_b_number_samples(self):
        samples = [
            ("0000000000000000", "0"),
            ("8000000000000000", "0"),
            ("0000000000000001", "5e-324"),
            ("8000000000000001", "-5e-324"),
            ("7fefffffffffffff", "1.7976931348623157e+308"),
            ("ffefffffffffffff", "-1.7976931348623157e+308"),
            ("4340000000000000", "9007199254740992"),
            ("c340000000000000", "-9007199254740992"),
            ("4430000000000000", "295147905179352830000"),
            ("44b52d02c7e14af5", "9.999999999999997e+22"),
            ("44b52d02c7e14af6", "1e+23"),
            ("44b52d02c7e14af7", "1.0000000000000001e+23"),
            ("444b1ae4d6e2ef4e", "999999999999999700000"),
            ("444b1ae4d6e2ef4f", "999999999999999900000"),
            ("444b1ae4d6e2ef50", "1e+21"),
            ("3eb0c6f7a0b5ed8c", "9.999999999999997e-7"),
            ("3eb0c6f7a0b5ed8d", "0.000001"),
            ("41b3de4355555553", "333333333.3333332"),
            ("41b3de4355555554", "333333333.33333325"),
            ("41b3de4355555555", "333333333.3333333"),
            ("41b3de4355555556", "333333333.3333334"),
            ("41b3de4355555557", "333333333.33333343"),
            ("becbf647612f3696", "-0.0000033333333333333333"),
            ("43143ff3c1cb0959", "1424953923781206.2"),
        ]
        for hex_bits, expected in samples:
            value = struct.unpack(">d", bytes.fromhex(hex_bits))[0]
            self.assertEqual(canonicalize_json(value).decode("ascii"), expected, hex_bits)

    def test_rfc8785_rejects_nan_and_infinity(self):
        for value in (float("nan"), float("inf"), float("-inf")):
            with self.assertRaises(IntegrityError) as ctx:
                canonicalize_json({"x": value})
            self.assertEqual(ctx.exception.code, "integrity_document_invalid")

    def test_rfc8785_utf16_key_sorting_differs_from_codepoint_sorting(self):
        # U+E000 (BMP) vs U+1F600 (astral): UTF-16 unit of emoji 0xD83D < 0xE000.
        obj = {"\ue000": 1, "\U0001F600": 2}
        self.assertEqual(canonicalize_json(obj), '{"\U0001F600":2,"\ue000":1}'.encode("utf-8"))
        # Eigener Helper sortiert nach Codepoints und ist damit nicht RFC-8785.
        self.assertNotEqual(canonicalize_json(obj), canonical_json_bytes(obj))

    def test_rfc8785_whitespace_free_and_no_bom_or_newline(self):
        out = canonicalize_json({"b": {"z": 1, "a": 2}, "a": [True, None, "x"]})
        self.assertEqual(out, b'{"a":[true,null,"x"],"b":{"a":2,"z":1}}')
        self.assertFalse(out.endswith(b"\n"))
        self.assertFalse(out.startswith(b"\xef\xbb\xbf"))


class TestAD04Ed25519Vectors(unittest.TestCase):
    RFC8032_VECTORS = [
        (
            "9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60",
            "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a",
            "",
            "e5564300c360ac729086e2cc806e828a84877f1eb8e5d974d873e06522490155"
            "5fb8821590a33bacc61e39701cf9b46bd25bf5f0595bbe24655141438e7a100b",
        ),
        (
            "4ccd089b28ff96da9db6c346ec114e0f5b8a319f35aba624da8cf6ed4fb8a6fb",
            "3d4017c3e843895a92b70aa74d1b7ebc9c982ccf2ec4968cc0cd55f12af4660c",
            "72",
            "92a009a9f0d4cab8720e820b5f642540a2b27b5416503f8fb3762223ebdb69da"
            "085ac1e43e15996e458f3613d0f11d8c387b2eaeb4302aeeb00d291612bb0c00",
        ),
        (
            "c5aa8df43f9f837bedb7442f31dcb7b166d38535076f094b85ce3a2e0b4458f7",
            "fc51cd8e6218a1a38da47ed00230f0580816ed13ba3303ac5deb911548908025",
            "af82",
            "6291d657deec24024827e69c3abe01a30ce548a284743a445e3680d7db5ac3ac"
            "18ff9b538d16f290ae67f760984dc6594a7c15e9716ed28dc027beceea1ec40a",
        ),
        (
            "833fe62409237b9d62ec77587520911e9a759cec1d19755b7da901b96dca3d42",
            "ec172b93ad5e563bf4932c70e1245034c35467ef2efd4d64ebf819683467e2bf",
            "ddaf35a193617abacc417349ae20413112e6fa4e89a97ea20a9eeee64b55d39a"
            "2192992a274fc1a836ba3c23a3feebbd454d4423643ce80e2a9ac94fa54ca49f",
            "dc2a4459e7369633a52b1bf277839a00201009a3efbf3ecb69bea2186c26b589"
            "09351fc9ac90b3ecfdfbc7c66431e0303dca179c138ac17ad9bef1177331a704",
        ),
    ]

    def test_rfc8032_ed25519_vectors(self):
        for seed_hex, pub_hex, msg_hex, sig_hex in self.RFC8032_VECTORS:
            seed = bytes.fromhex(seed_hex)
            message = bytes.fromhex(msg_hex)
            signature = bytes.fromhex(sig_hex)
            self.assertEqual(ed25519_public_from_seed(seed).hex(), pub_hex)
            self.assertEqual(ed25519_sign_raw(seed, message), signature)
            self.assertEqual(ed25519_verify_raw(bytes.fromhex(pub_hex), message, signature), True)
            bad = bytearray(signature)
            bad[0] ^= 0x01
            self.assertFalse(ed25519_verify_raw(bytes.fromhex(pub_hex), message, bytes(bad)))
            self.assertFalse(ed25519_verify_raw(bytes.fromhex(pub_hex), message + b"x", signature))


# ----------------------------------------------------------- positive flow
class TestAD04PositiveAndManifestBinding(AD04Base):
    def test_t04_positive_signed_verification_and_registry(self):
        bundle = self._verify()
        self.assertEqual(bundle.integrity_status, INTEGRITY_STATUS_SIGNED)
        self.assertEqual(bundle.mode, INTEGRITY_MODE_PRODUCTION)
        self.assertEqual(bundle.publisher_id, "norvak-local")
        self.assertEqual(bundle.manifest_version, "0.2.0")
        self.assertEqual(bundle.catalog_version, "0.2.1")
        self.assertEqual(bundle.trust_state_generation, 1)
        expected_sha = envelope_sha256(_load(ENVELOPE_PATH))
        self.assertEqual(bundle.envelope_sha256, expected_sha)
        self.assertEqual(bundle.manifest_sha256, manifest_sha256(self.manifest))
        self.assertEqual(bundle.catalog_sha256, catalog_sha256(self.catalog))

        reg = build_default_registry(
            trust_store_path=self.store_path, trust_state_path=self.state_path, now=FIXED_NOW
        )
        summary = reg.summary()
        self.assertEqual(summary["integrity"]["status"], INTEGRITY_STATUS_SIGNED)
        self.assertEqual(summary["manifest_version"], "0.2.0")
        self.assertFalse(summary["writes_enabled"])
        self.assertEqual(len(summary["capabilities"]), 8)
        views = {v["capability_id"]: v for v in summary["capabilities"]}
        self.assertEqual(views["system.read_status"]["state"], "available")
        for cid in ("memory.write", "application.launch", "memory.read", "system.read_temperatures"):
            self.assertNotEqual(views[cid]["state"], "available", cid)

    def test_t05_manifest_tampering_rejected(self):
        manifest = copy.deepcopy(self.manifest)
        manifest["capabilities"][0]["risk_tier"] = 3
        m, c = self._write_docs(manifest, self.catalog, prefix="tamper-manifest")
        # Original-Envelope + manipuliertes Manifest -> Digest-Mismatch.
        err = self._assert_code(
            "integrity_digest_mismatch", manifest_path=m, catalog_path=c, envelope_path=ENVELOPE_PATH
        )
        self.assertEqual(err.detail, "manifest")

    def test_t06_catalog_tampering_rejected(self):
        catalog = copy.deepcopy(self.catalog)
        catalog["actions"][0]["description"] = "tampered"
        m, c, e = self._sign_docs(self.manifest, catalog, prefix="tamper-catalog")
        self._reset_state()
        err = self._assert_code(
            "integrity_digest_mismatch", manifest_path=MANIFEST_PATH, catalog_path=c, envelope_path=ENVELOPE_PATH
        )
        self.assertEqual(err.detail, "catalog")

    def test_t07_envelope_field_tampering(self):
        env = _load(ENVELOPE_PATH)
        d = self.tmp / "env-tamper"
        d.mkdir()
        cases = [
            ("manifest_version", "0.2.1", "integrity_version_mismatch"),
            ("catalog_version", "0.2.2", "integrity_version_mismatch"),
            ("key_id", "kid_" + "A" * 43, "integrity_key_unknown"),
            ("publisher_id", "other-publisher", "integrity_publisher_unknown"),
            ("issued_at_utc", "2026-12-20T12:00:01Z", "integrity_signature_invalid"),
            ("document_type", "vortek.other", "integrity_envelope_invalid"),
            ("alg", "ES256", "integrity_envelope_invalid"),
            ("canonicalization", "json", "integrity_envelope_invalid"),
            ("schema", "vortek.signature-envelope.v2", "integrity_envelope_invalid"),
        ]
        for field, value, code in cases:
            self._reset_state()
            mutated = copy.deepcopy(env)
            mutated[field] = value
            p = d / f"env-{field}.json"
            _write_json(p, mutated)
            self._assert_code(code, envelope_path=p)

    def test_t08_signature_bits_manipulated(self):
        env = _load(ENVELOPE_PATH)
        sig = bytearray(b64url_decode_strict(env["signature"], expected_len=64))
        sig[10] ^= 0xFF
        env["signature"] = b64url_encode(bytes(sig))
        p = self.tmp / "bad-sig.json"
        _write_json(p, env)
        self._assert_code("integrity_signature_invalid", envelope_path=p)

    def test_t09_wrong_key_signed_envelope(self):
        env = build_signed_envelope(
            self.manifest,
            self.catalog,
            private_seed=OTHER_SEED,
            publisher_id="norvak-local",
            issued_at_utc="2026-12-20T12:00:00Z",
        )
        p = self.tmp / "other-key.json"
        _write_json(p, env)
        self._assert_code("integrity_key_unknown", envelope_path=p)

    def test_t10_trust_store_key_id_or_spki_mismatch(self):
        for field, value in (
            ("key_id", "kid_" + "B" * 43),
            ("spki_sha256", "0" * 64),
        ):
            self._reset_state()
            store = copy.deepcopy(STORE_TEMPLATE)
            store["publishers"][0]["keys"][0][field] = value
            path = self.tmp / f"store-bad-{field}.json"
            self._write_store(store, path)
            try:
                self._verify(trust_store_path=path)
                self.fail("expected integrity_trust_store_invalid")
            except IntegrityError as exc:
                self.assertEqual(exc.code, "integrity_trust_store_invalid")

    def test_t11_unknown_publisher_in_signed_envelope(self):
        env = build_signed_envelope(
            self.manifest,
            self.catalog,
            private_seed=TEST_SEED,
            publisher_id="other-publisher",
            issued_at_utc="2026-12-20T12:00:00Z",
        )
        p = self.tmp / "unknown-pub.json"
        _write_json(p, env)
        self._assert_code("integrity_publisher_unknown", envelope_path=p)

    def test_envelope_signature_does_not_grant_action_rights(self):
        bundle = self._verify()
        reg = CapabilityRegistry(bundle.manifest_doc, bundle.catalog_doc)
        self.assertFalse(reg.summary()["writes_enabled"])
        self.assertEqual(reg.capability_view("system.read_status", role="owner")["state"], "available")
        self.assertNotEqual(reg.capability_view("memory.write", role="owner")["state"], "available")
        self.assertNotEqual(reg.capability_view("application.launch", role="owner")["state"], "available")


# ---------------------------------------------------------- trust lifecycle
class TestAD04TrustLifecycle(AD04Base):
    def test_t12_revoked_key_and_revocation_after_acceptance(self):
        self._verify()  # accept stand first
        store = copy.deepcopy(STORE_TEMPLATE)
        key = store["publishers"][0]["keys"][0]
        key["status"] = "revoked"
        key["revoked_at_utc"] = "2026-12-20T12:30:00Z"
        key["revoked_reason"] = "test compromise"
        bad_store = self._write_store(store, self.tmp / "store-revoked.json")
        self._assert_code("integrity_key_revoked", trust_store_path=bad_store)
        # Auch derselbe zuvor akzeptierte Stand wird bei erneuter Pruefung abgelehnt.
        self._assert_code("integrity_key_revoked", trust_store_path=bad_store)
        # Trust-State bleibt unveraendert (generation 1).
        self.assertEqual(self._state_doc()["publishers"]["norvak-local"]["generation"], 1)

    def test_t13_key_time_boundaries(self):
        # not_before = 2026-12-01T00:00:00Z, not_after = 2028-12-01T00:00:00Z
        not_before = datetime(2026, 12, 1, 0, 0, 0, tzinfo=timezone.utc)
        not_after = datetime(2028, 12, 1, 0, 0, 0, tzinfo=timezone.utc)
        self._reset_state()
        self._assert_code("integrity_key_not_yet_valid", now=not_before - timedelta(seconds=1))
        self._assert_code("integrity_key_expired", now=not_after)
        self._reset_state()
        bundle = self._verify(now=not_before)
        self.assertEqual(bundle.trust_state_generation, 1)
        self._reset_state()
        ok = self._verify(now=not_after - timedelta(microseconds=1))
        self.assertEqual(ok.integrity_status, INTEGRITY_STATUS_SIGNED)

    def test_t14_rotation_with_two_active_keys_and_retired_key(self):
        key2_pub = ed25519_public_from_seed(OTHER_SEED)
        key2_id = key_id_from_public_key_bytes(key2_pub)
        store = copy.deepcopy(STORE_TEMPLATE)
        key1_id = store["publishers"][0]["keys"][0]["key_id"]
        store["publishers"][0]["keys"].append(
            {
                "key_id": key2_id,
                "alg": "Ed25519",
                "public_key": b64url_encode(key2_pub),
                "spki_sha256": spki_sha256_from_public_key_bytes(key2_pub),
                "status": "active",
                "not_before_utc": "2026-12-01T00:00:00Z",
                "not_after_utc": "2028-12-01T00:00:00Z",
                "revoked_at_utc": None,
                "revoked_reason": None,
                "successor_key_id": None,
            }
        )
        self._write_store(store)

        # Stand 0.2.0 mit Schluessel 1 akzeptieren.
        self._verify()

        # Neuer Stand 0.3.0 mit Schluessel 2 (beide aktiv) wird akzeptiert.
        m3 = copy.deepcopy(self.manifest)
        c3 = copy.deepcopy(self.catalog)
        m3["manifest_version"] = "0.3.0"
        c3["registry_version"] = "0.3.0"
        pm3, pc3, pe3 = self._sign_docs(m3, c3, seed=OTHER_SEED, prefix="rot-030")
        b3 = self._verify(manifest_path=pm3, catalog_path=pc3, envelope_path=pe3)
        self.assertEqual(b3.key_id, key2_id)
        self.assertEqual(b3.trust_state_generation, 2)

        # Schluessel 1 auf retired: neuer Stand 0.4.0 mit Schluessel 1 -> abgelehnt.
        retired_store = copy.deepcopy(store)
        retired_store["publishers"][0]["keys"][0]["status"] = "retired"
        self._write_store(retired_store, self.tmp / "store-retired.json")
        m4 = copy.deepcopy(self.manifest)
        c4 = copy.deepcopy(self.catalog)
        m4["manifest_version"] = "0.4.0"
        c4["registry_version"] = "0.4.0"
        pm4, pc4, pe4 = self._sign_docs(m4, c4, seed=TEST_SEED, prefix="rot-040")
        self._assert_code(
            "integrity_key_retired",
            manifest_path=pm4,
            catalog_path=pc4,
            envelope_path=pe4,
            trust_store_path=self.tmp / "store-retired.json",
        )
        # Identischer bereits akzeptierter Stand 0.3.0 mit aktivem Schluessel 2 bleibt ok.
        b_same = self._verify(
            manifest_path=pm3,
            catalog_path=pc3,
            envelope_path=pe3,
            trust_store_path=self.tmp / "store-retired.json",
        )
        self.assertTrue(b_same.trust_state_idempotent)
        # Neuer Stand mit aktivem Schluessel 2 bleibt gueltig.
        pm4b, pc4b, pe4b = self._sign_docs(m4, c4, seed=OTHER_SEED, prefix="rot-040-key2")
        b4 = self._verify(
            manifest_path=pm4b,
            catalog_path=pc4b,
            envelope_path=pe4b,
            trust_store_path=self.tmp / "store-retired.json",
        )
        self.assertEqual(b4.trust_state_generation, 3)

    def test_t15_t16_t17_downgrade_and_replay(self):
        # Akzeptiere 0.3.0 zuerst, dann aeltere 0.2.0 -> downgrade.
        m3 = copy.deepcopy(self.manifest)
        c3 = copy.deepcopy(self.catalog)
        m3["manifest_version"] = "0.3.0"
        c3["registry_version"] = "0.3.0"
        pm3, pc3, pe3 = self._sign_docs(m3, c3, prefix="up-030")
        self._verify(manifest_path=pm3, catalog_path=pc3, envelope_path=pe3)
        self._assert_code("integrity_downgrade_denied")
        # Replay desselben aelteren Stands bleibt Downgrade.
        self._assert_code("integrity_downgrade_denied")
        # Gleiche Version 0.3.0 mit anderem Manifest-Hash -> replay_denied.
        m3b = copy.deepcopy(m3)
        m3b["identity"]["display_name"] = "Vortek Alt"
        pm3b, pc3b, pe3b = self._sign_docs(m3b, c3, prefix="same-ver-other")
        self._assert_code(
            "integrity_replay_denied", manifest_path=pm3b, catalog_path=pc3b, envelope_path=pe3b
        )
        # Gleiche Version, anderer key_id (gueltiger zweiter Schluessel) -> replay_denied.
        pub2 = ed25519_public_from_seed(OTHER_SEED)
        store = copy.deepcopy(STORE_TEMPLATE)
        store["publishers"][0]["keys"].append(
            {
                "key_id": key_id_from_public_key_bytes(pub2),
                "alg": "Ed25519",
                "public_key": b64url_encode(pub2),
                "spki_sha256": spki_sha256_from_public_key_bytes(pub2),
                "status": "active",
                "not_before_utc": "2026-12-01T00:00:00Z",
                "not_after_utc": "2028-12-01T00:00:00Z",
                "revoked_at_utc": None,
                "revoked_reason": None,
                "successor_key_id": None,
            }
        )
        store_path = self._write_store(store, self.tmp / "store-two.json")
        pm3c, pc3c, pe3c = self._sign_docs(m3, c3, seed=OTHER_SEED, prefix="same-ver-key2")
        self._assert_code(
            "integrity_replay_denied",
            manifest_path=pm3c,
            catalog_path=pc3c,
            envelope_path=pe3c,
            trust_store_path=store_path,
        )

    def test_t18_mix_and_match_rejected(self):
        m3 = copy.deepcopy(self.manifest)
        c3 = copy.deepcopy(self.catalog)
        m3["manifest_version"] = "0.3.0"
        c3["registry_version"] = "0.3.0"
        pm3, pc3, pe3 = self._sign_docs(m3, c3, prefix="mix-030")
        # Gueltiges 0.3.0-Manifest mit altem 0.2.0-Katalog gegen 0.3.0-Envelope.
        self._assert_code(
            "integrity_digest_mismatch",
            manifest_path=pm3,
            catalog_path=CATALOG_PATH,
            envelope_path=pe3,
        )
        self._assert_code(
            "integrity_digest_mismatch",
            manifest_path=MANIFEST_PATH,
            catalog_path=pc3,
            envelope_path=pe3,
        )

    def test_t19_idempotent_restart_keeps_generation(self):
        first = self._verify()
        self.assertEqual(first.trust_state_generation, 1)
        self.assertFalse(first.trust_state_idempotent)
        gen_before = self._state_doc()["publishers"]["norvak-local"]["generation"]
        restarted = self._verify()
        self.assertEqual(restarted.integrity_status, INTEGRITY_STATUS_SIGNED)
        self.assertTrue(restarted.trust_state_idempotent)
        self.assertEqual(restarted.trust_state_generation, gen_before)
        state = self._state_doc()
        self.assertEqual(state["publishers"]["norvak-local"]["generation"], 1)
        self.assertEqual(state["publishers"]["norvak-local"]["accepted_envelope_sha256"], first.envelope_sha256)

    def test_t20_missing_trust_state_requires_bootstrap(self):
        self.state_path.unlink()
        self._assert_code("integrity_bootstrap_required")
        # Kein automatisches Anlegen.
        self.assertFalse(self.state_path.exists())

    def test_t21_corrupt_trust_state_and_lock_fail_closed(self):
        original = self.state_path.read_bytes()
        # 1) Kein gueltiges DPAPI/JSON.
        self.state_path.write_bytes(b"not-a-dpapi-blob")
        self._assert_code("integrity_trust_state_invalid")
        self.assertEqual(self.state_path.read_bytes(), b"not-a-dpapi-blob")
        self.state_path.write_bytes(original)
        # 2) DPAPI ok, aber JSON/Schema kaputt (unprotect-Injektion).
        self._assert_code("integrity_trust_state_invalid", unprotect=lambda _b: b'{"schema": "wrong"}')
        # 3) Defekter Lock (Lockdatei ist Verzeichnis) -> trust_state_invalid.
        lock = self.state_path.with_name("trust-state.v1.lock")
        lock.unlink(missing_ok=True)
        lock.mkdir()
        try:
            self._assert_code("integrity_trust_state_invalid")
        finally:
            lock.rmdir()
        self.assertEqual(self._state_doc()["schema"], "vortek.trust-state.v1")

    def test_t22_trust_store_missing_corrupt_or_in_repo(self):
        self._assert_code("integrity_trust_store_invalid", trust_store_path=self.tmp / "missing.json")
        bad = self.tmp / "bad-store.json"
        bad.write_text("{not json", encoding="utf-8")
        self._assert_code("integrity_trust_store_invalid", trust_store_path=bad)
        _write_json(bad, copy.deepcopy(STORE_TEMPLATE))
        self._assert_code("integrity_trust_store_invalid", trust_store_path=MANIFEST_PATH)
        self._assert_code("integrity_trust_store_invalid", trust_store_path="relative/store.json")
        self._assert_code(
            "integrity_trust_state_invalid",
            trust_state_path=REPO_ROOT / "contracts" / "vortek" / "trust-state.v1.json",
        )
        # Symlink auf Repo (falls Betriebssystem Symlinks erlaubt).
        link = self.tmp / "store-link.json"
        try:
            os.symlink(MANIFEST_PATH, link)
        except (OSError, NotImplementedError):
            return
        self._assert_code("integrity_trust_store_invalid", trust_store_path=link)

    def test_t23_envelope_missing_extra_and_invalid_fields(self):
        env = _load(ENVELOPE_PATH)
        d = self.tmp / "env-shape"
        d.mkdir()
        missing = copy.deepcopy(env)
        del missing["issued_at_utc"]
        p1 = d / "missing.json"
        _write_json(p1, missing)
        self._assert_code("integrity_envelope_invalid", envelope_path=p1)
        extra = copy.deepcopy(env)
        extra["extra"] = True
        p2 = d / "extra.json"
        _write_json(p2, extra)
        self._assert_code("integrity_envelope_invalid", envelope_path=p2)
        self._assert_code("integrity_envelope_invalid", envelope_path=self.tmp / "no-envelope.json")
        with self.assertRaises(IntegrityError) as ctx:
            validate_envelope_document({**env, "alg": "none"})
        self.assertEqual(ctx.exception.code, "integrity_envelope_invalid")

    def test_t24_strict_json_loader(self):
        with self.assertRaises(IntegrityError) as ctx:
            parse_strict_json_bytes(b'{"a": 1, "a": 2}', label="dup")
        self.assertEqual(ctx.exception.code, "integrity_noncanonical_input")
        for raw in (b'{"a": NaN}', b'{"a": Infinity}', b'{"a": -Infinity}', b'[1, 2'):
            with self.assertRaises(IntegrityError) as ctx:
                parse_strict_json_bytes(raw, label="bad")
            self.assertEqual(ctx.exception.code, "integrity_document_invalid")
        with self.assertRaises(IntegrityError) as ctx:
            parse_strict_json_bytes(b"\xef\xbb\xbf{}", label="bom")
        self.assertEqual(ctx.exception.code, "integrity_noncanonical_input")
        deep = b"[" * 80 + b"0" + b"]" * 80
        with self.assertRaises(IntegrityError) as ctx:
            parse_strict_json_bytes(deep, label="deep")
        self.assertEqual(ctx.exception.code, "integrity_document_invalid")
        big = b'{"x":"' + b"a" * (integrity_mod.MAX_JSON_BYTES + 10) + b'"}'
        with self.assertRaises(IntegrityError) as ctx:
            parse_strict_json_bytes(big, label="big")
        self.assertEqual(ctx.exception.code, "integrity_document_invalid")
        # Ueber den Verifier: Duplikat im Manifest -> noncanonical_input.
        dup = self.tmp / "dup-manifest.json"
        dup.write_bytes(MANIFEST_PATH.read_bytes().replace(b'"manifest_version": "0.2.0",', b'"manifest_version": "0.2.0", "manifest_version": "0.2.0",', 1))
        self._assert_code("integrity_noncanonical_input", manifest_path=dup)

    def test_t25_signature_stripping_and_manifest_integrity_block(self):
        manifest = copy.deepcopy(self.manifest)
        manifest["integrity"] = {"canonicalization": "rfc8785", "signature_alg": None, "signature_ref": None}
        m, c, e = self._sign_docs_fails(manifest)
        self._assert_code("integrity_document_invalid", manifest_path=m, catalog_path=c, envelope_path=e)
        # Manipulierter integrity-Block darf keinen Vertrauenseinfluss haben:
        # Angreifer-Envelope-Pfad wird nicht geladen, Ablehnung.
        evil_env = self.tmp / "evil-envelope.json"
        _write_json(evil_env, _load(ENVELOPE_PATH))
        manifest2 = copy.deepcopy(self.manifest)
        manifest2["integrity"]["signature_ref"] = str(evil_env)
        pm, pc, pe = self._sign_docs_fails(manifest2)
        self._assert_code("integrity_document_invalid", manifest_path=pm, catalog_path=pc, envelope_path=pe)
        # Kein Rueckfall in Dev-Modus: Produktionsmodus + fehlende Dateien = Ablehnung.
        self._assert_code("integrity_envelope_invalid", envelope_path=self.tmp / "missing.json")
        # Default-Registry ohne Dev-Freigabe: Produktion erzwungen (kein Rueckfall).
        with mock.patch.dict(os.environ, {}, clear=False):
            os.environ.pop(ENV_INTEGRITY_MODE, None)
            with self.assertRaises(RegistryError) as ctx:
                build_default_registry(
                    trust_store_path=self.store_path,
                    trust_state_path=self.tmp / "missing-state.v1.json",
                    envelope_path=ENVELOPE_PATH,
                    now=FIXED_NOW,
                )
            self.assertEqual(ctx.exception.code, "integrity_bootstrap_required")

    def _sign_docs_fails(self, manifest: dict):
        m, c = self._write_docs(manifest, self.catalog, prefix=f"bad-{id(manifest)}")
        return m, c, ENVELOPE_PATH

    def test_t26_default_mode_and_invalid_mode(self):
        with mock.patch.dict(os.environ, {}, clear=False):
            os.environ.pop(ENV_INTEGRITY_MODE, None)
            self.assertEqual(resolve_integrity_mode(), INTEGRITY_MODE_PRODUCTION)
        with mock.patch.dict(os.environ, {ENV_INTEGRITY_MODE: "bogus"}, clear=False):
            with self.assertRaises(IntegrityError) as ctx:
                resolve_integrity_mode()
            self.assertEqual(ctx.exception.code, "integrity_mode_invalid")
        self._assert_code("integrity_mode_invalid", mode="development")

    def test_t27_development_unsigned_explicit_and_visible(self):
        bundle = self._verify(mode=INTEGRITY_MODE_DEVELOPMENT_UNSIGNED)
        self.assertEqual(bundle.integrity_status, INTEGRITY_STATUS_DEV_UNSIGNED)
        self.assertEqual(bundle.mode, INTEGRITY_MODE_DEVELOPMENT_UNSIGNED)
        self.assertIsNone(bundle.key_id)
        reg = build_default_registry(
            integrity_mode=INTEGRITY_MODE_DEVELOPMENT_UNSIGNED, trust_store_path=self.tmp / "none.json"
        )
        summary = reg.summary()
        self.assertEqual(summary["integrity"]["status"], INTEGRITY_STATUS_DEV_UNSIGNED)
        self.assertFalse(summary["writes_enabled"])
        views = {v["capability_id"]: v for v in summary["capabilities"]}
        self.assertEqual(views["system.read_status"]["state"], "available")
        self.assertNotEqual(views["memory.write"]["state"], "available")
        # Schema-/Semantikpruefung bleibt aktiv.
        bad = copy.deepcopy(self.manifest)
        bad["manifest_version"] = "not-semver"
        m, c = self._write_docs(bad, self.catalog, prefix="dev-bad")
        self._assert_code(
            "integrity_document_invalid",
            mode=INTEGRITY_MODE_DEVELOPMENT_UNSIGNED,
            manifest_path=m,
            catalog_path=c,
        )

    def test_t28_production_overrides_dev_env(self):
        with mock.patch.dict(os.environ, {ENV_INTEGRITY_MODE: INTEGRITY_MODE_DEVELOPMENT_UNSIGNED}, clear=False):
            self._assert_code(
                "integrity_bootstrap_required",
                mode=INTEGRITY_MODE_PRODUCTION,
                trust_state_path=self.tmp / "missing-state.json",
            )
            # Ohne explizite Angabe wirkt die explizit gesetzte Dev-Variable.
            # (Ein gesetzter Dev-Wert ist explizit; Default ohne Variable bleibt Produktion.)
            b = self._verify()
            self.assertEqual(b.integrity_status, INTEGRITY_STATUS_DEV_UNSIGNED)

    def test_t29_no_toctou_verified_snapshot_used(self):
        m, c, e = self._sign_docs(self.manifest, self.catalog, prefix="toctou")
        bundle = verify_registry_bundle(
            manifest_path=m,
            catalog_path=c,
            envelope_path=e,
            trust_store_path=self.store_path,
            trust_state_path=self.state_path,
            now=FIXED_NOW,
            commit_state=False,
        )
        # Dateien nach der Verifikation austauschen.
        tampered = copy.deepcopy(self.manifest)
        tampered["capabilities"][0]["risk_tier"] = 3
        _write_json(m, tampered)
        _write_json(c, {"schema": "tampered"})
        reg = CapabilityRegistry(bundle.manifest_doc, bundle.catalog_doc)
        self.assertEqual(reg.capability_view("system.read_status")["risk_tier"], 0)
        self.assertEqual(bundle.manifest_doc["capabilities"][0]["risk_tier"], 0)
        # Neuer Verifier-Lauf mit den getauschten Dateien lehnt ab.
        self._assert_code(
            "integrity_digest_mismatch", manifest_path=m, catalog_path=c, envelope_path=e
        )

    def test_dpapi_and_acl_protection(self):
        raw = self.state_path.read_bytes()
        self.assertNotIn(b"vortek.trust-state.v1", raw)
        self.assertFalse(raw.startswith(b"{"))
        if os.name == "nt":
            # Nur die DACL zaehlt: das Mandatory Integrity Label (SACL) darf geerbt sein.
            self.assertEqual(inherited_dacl_aces(self.tmp), [])

    def test_trust_store_validation_rejects_unknown_status_and_fields(self):
        store = copy.deepcopy(STORE_TEMPLATE)
        store["publishers"][0]["status"] = "unknown"
        with self.assertRaises(IntegrityError) as ctx:
            validate_trust_store_doc(store)
        self.assertEqual(ctx.exception.code, "integrity_trust_store_invalid")
        store = copy.deepcopy(STORE_TEMPLATE)
        store["extra"] = 1
        with self.assertRaises(IntegrityError):
            validate_trust_store_doc(store)
        state = {"schema": "vortek.trust-state.v1", "publishers": {"norvak-local": {}}}
        with self.assertRaises(IntegrityError) as ctx:
            validate_trust_state_doc(state)
        self.assertEqual(ctx.exception.code, "integrity_trust_state_invalid")

    def test_bootstrap_requires_explicit_confirmation_and_refuses_overwrite(self):
        p = self.tmp / "fresh-dir" / "trust-state.v1.json"
        with self.assertRaises(IntegrityError) as ctx:
            bootstrap_trust_state(trust_state_path=p, confirm=False)
        self.assertEqual(ctx.exception.code, "integrity_bootstrap_required")
        self.assertFalse(p.exists())
        bootstrap_trust_state(trust_state_path=p, confirm=True)
        self.assertTrue(p.exists())
        with self.assertRaises(IntegrityError) as ctx:
            bootstrap_trust_state(trust_state_path=p, confirm=True)
        self.assertEqual(ctx.exception.code, "integrity_trust_state_invalid")

    def test_competing_updates_do_not_roll_back(self):
        # Startzustand 0.2.0 akzeptieren.
        self._verify()
        m3 = copy.deepcopy(self.manifest)
        c3 = copy.deepcopy(self.catalog)
        m3["manifest_version"] = "0.3.0"
        c3["registry_version"] = "0.3.0"
        pm3, pc3, pe3 = self._sign_docs(m3, c3, prefix="conc-030")
        m4 = copy.deepcopy(self.manifest)
        c4 = copy.deepcopy(self.catalog)
        m4["manifest_version"] = "0.3.1"
        c4["registry_version"] = "0.3.1"
        pm4, pc4, pe4 = self._sign_docs(m4, c4, prefix="conc-031")

        worker = self.tmp / "worker_verify.py"
        worker.write_text(
            "import json, sys\n"
            "from datetime import datetime, timezone\n"
            f"sys.path.insert(0, {str(REPO_ROOT)!r})\n"
            "from evolution_platform.vortek.integrity import verify_registry_bundle, IntegrityError\n"
            "m, c, e, s, st = sys.argv[1:6]\n"
            "try:\n"
            "    b = verify_registry_bundle(manifest_path=m, catalog_path=c, envelope_path=e,\n"
            "        trust_store_path=s, trust_state_path=st,\n"
            "        now=datetime(2026, 12, 20, 13, 0, 0, tzinfo=timezone.utc))\n"
            "    print(json.dumps({'ok': True, 'generation': b.trust_state_generation}))\n"
            "except IntegrityError as exc:\n"
            "    print(json.dumps({'ok': False, 'code': exc.code}))\n",
            encoding="utf-8",
            newline="\n",
        )
        args_tail = [str(pm3), str(pc3), str(pe3), str(self.store_path), str(self.state_path)]
        args_new = [str(pm4), str(pc4), str(pe4), str(self.store_path), str(self.state_path)]
        p1 = subprocess.Popen([sys.executable, str(worker), *args_tail], stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
        p2 = subprocess.Popen([sys.executable, str(worker), *args_new], stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
        out1, err1 = p1.communicate(timeout=60)
        out2, err2 = p2.communicate(timeout=60)
        self.assertEqual(p1.returncode, 0, err1)
        self.assertEqual(p2.returncode, 0, err2)
        r1 = json.loads(out1.strip().splitlines()[-1])
        r2 = json.loads(out2.strip().splitlines()[-1])
        state = self._state_doc()["publishers"]["norvak-local"]
        # Kein Rollback: Endzustand ist der hoechste Stand 0.3.1.
        self.assertEqual(state["highest_manifest_version"], "0.3.1")
        self.assertEqual(state["highest_catalog_version"], "0.3.1")
        # Reihenfolge entscheidet: 0.3.1 zuerst -> gen 2, 0.3.0 danach Downgrade;
        # 0.3.0 zuerst -> gen 2, 0.3.1 danach gen 3. Nie Rollback auf 0.3.0.
        self.assertIn(state["generation"], (2, 3))
        final_gen = state["generation"]
        self.assertTrue(r2["ok"], (r1, r2))
        if not r1["ok"]:
            self.assertEqual(r1["code"], "integrity_downgrade_denied")
        else:
            self.assertEqual(final_gen, 3)
        # Konkurrierende identische Verifikationen sind idempotent.
        p3 = subprocess.Popen([sys.executable, str(worker), *args_new], stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
        p4 = subprocess.Popen([sys.executable, str(worker), *args_new], stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
        o3, e3 = p3.communicate(timeout=60)
        o4, e4 = p4.communicate(timeout=60)
        self.assertEqual(p3.returncode, 0, e3)
        self.assertEqual(p4.returncode, 0, e4)
        self.assertEqual(json.loads(o3.strip().splitlines()[-1])["generation"], final_gen)
        self.assertEqual(json.loads(o4.strip().splitlines()[-1])["generation"], final_gen)
        self.assertEqual(self._state_doc()["publishers"]["norvak-local"]["generation"], final_gen)


# ------------------------------------------- HF01 review corrections
class TestAD04HF01ReviewCorrections(AD04Base):
    # ---------------------------------------------------- R01: SemVer order
    def test_r01_semver_prerelease_ordering(self):
        key = integrity_mod._semver_key
        # Numerische Identifier werden numerisch verglichen.
        self.assertLess(key("1.0.0-rc.2"), key("1.0.0-rc.10"))
        self.assertLess(key("1.0.0-beta.2"), key("1.0.0-beta.11"))
        # SemVer-2.0.0-Praezedenzkette (Release > jedes Prerelease).
        ordered = [
            "1.0.0-alpha",
            "1.0.0-alpha.1",
            "1.0.0-alpha.beta",
            "1.0.0-beta",
            "1.0.0-beta.2",
            "1.0.0-beta.11",
            "1.0.0-rc.1",
            "1.0.0",
        ]
        for left, right in zip(ordered, ordered[1:]):
            self.assertLess(key(left), key(right), (left, right))
        # Numerische Identifier sind niedriger als alphanumerische.
        self.assertLess(key("1.0.0-1"), key("1.0.0-alpha"))
        self.assertFalse(key("1.0.0") < key("1.0.0-rc.10"))
        self.assertEqual(key("1.0.0"), key("1.0.0"))
        self.assertEqual(key("1.0.0-rc.10"), key("1.0.0-rc.10"))

    def test_r01_invalid_version_forms_fail_closed(self):
        bad_versions = [
            "1.0.0-",
            "1.0.0-rc..1",
            "1.0.0-.rc",
            "1.0.0-rc.",
            "1.0.0-01",
            "1.0.0-rc.01",
            "1.0.0+meta",
            "01.0.0",
            "1.0.0-RC_1",
            "not-semver",
            "",
            None,
        ]
        for bad in bad_versions:
            with self.assertRaises(IntegrityError, msg=repr(bad)) as ctx:
                integrity_mod._semver_key(bad)
            self.assertEqual(ctx.exception.code, "integrity_document_invalid")
        # Dokument-/Envelope-/Trust-State-Validatoren lehnen ungueltige Formen ab.
        m = copy.deepcopy(self.manifest)
        m["manifest_version"] = "1.0.0-rc..1"
        with self.assertRaises(IntegrityError) as ctx:
            validate_registry_documents(m, self.catalog)
        self.assertEqual(ctx.exception.code, "integrity_document_invalid")
        c = copy.deepcopy(self.catalog)
        c["registry_version"] = "1.0.0-rc.01"
        with self.assertRaises(IntegrityError) as ctx:
            validate_registry_documents(self.manifest, c)
        self.assertEqual(ctx.exception.code, "integrity_document_invalid")
        env = _load(ENVELOPE_PATH)
        env["manifest_version"] = "1.0.0-rc..1"
        with self.assertRaises(IntegrityError) as ctx:
            validate_envelope_document(env)
        self.assertEqual(ctx.exception.code, "integrity_envelope_invalid")
        self._verify()
        state = self._state_doc()
        state["publishers"]["norvak-local"]["highest_manifest_version"] = "1.0.0-rc..1"
        with self.assertRaises(IntegrityError) as ctx:
            validate_trust_state_doc(state)
        self.assertEqual(ctx.exception.code, "integrity_trust_state_invalid")

    def _sign_manifest_version(self, version: str, prefix: str) -> tuple[Path, Path, Path]:
        m = copy.deepcopy(self.manifest)
        c = copy.deepcopy(self.catalog)
        m["manifest_version"] = version
        return self._sign_docs(m, c, prefix=prefix)

    def test_r01_semver_antireproduction_flow(self):
        # rc.2 -> rc.10 ist erlaubt (numerischer Vergleich, nicht lexikografisch).
        p_rc2 = self._sign_manifest_version("1.0.0-rc.2", "r01-rc2")
        p_rc10 = self._sign_manifest_version("1.0.0-rc.10", "r01-rc10")
        p_rel = self._sign_manifest_version("1.0.0", "r01-rel")
        b1 = self._verify(manifest_path=p_rc2[0], catalog_path=p_rc2[1], envelope_path=p_rc2[2])
        self.assertEqual(b1.trust_state_generation, 1)
        b2 = self._verify(manifest_path=p_rc10[0], catalog_path=p_rc10[1], envelope_path=p_rc10[2])
        self.assertEqual(b2.trust_state_generation, 2)
        self.assertEqual(self._state_doc()["publishers"]["norvak-local"]["highest_manifest_version"], "1.0.0-rc.10")
        # rc.10 -> rc.2 wird abgelehnt.
        self._assert_code(
            "integrity_downgrade_denied",
            manifest_path=p_rc2[0],
            catalog_path=p_rc2[1],
            envelope_path=p_rc2[2],
        )
        # Prerelease -> Release ist erlaubt.
        b3 = self._verify(manifest_path=p_rel[0], catalog_path=p_rel[1], envelope_path=p_rel[2])
        self.assertEqual(b3.trust_state_generation, 3)
        # Release -> Prerelease wird abgelehnt.
        p_rc11 = self._sign_manifest_version("1.0.0-rc.11", "r01-rc11")
        self._assert_code(
            "integrity_downgrade_denied",
            manifest_path=p_rc11[0],
            catalog_path=p_rc11[1],
            envelope_path=p_rc11[2],
        )
        self._assert_code(
            "integrity_downgrade_denied",
            manifest_path=p_rc10[0],
            catalog_path=p_rc10[1],
            envelope_path=p_rc10[2],
        )
        # Bestehende Same-Version-/Digest-/Replay-Regeln unveraendert.
        self._verify(manifest_path=p_rel[0], catalog_path=p_rel[1], envelope_path=p_rel[2])
        m_same = copy.deepcopy(self.manifest)
        m_same["manifest_version"] = "1.0.0"
        m_same["identity"]["display_name"] = "Vortek HF01"
        p_same_other = self._sign_docs(m_same, copy.deepcopy(self.catalog), prefix="r01-same-other")
        self._assert_code(
            "integrity_replay_denied",
            manifest_path=p_same_other[0],
            catalog_path=p_same_other[1],
            envelope_path=p_same_other[2],
        )
        # beta.2 -> beta.11 ist erlaubt.
        self._reset_state()
        p_b2 = self._sign_manifest_version("1.0.0-beta.2", "r01-beta2")
        p_b11 = self._sign_manifest_version("1.0.0-beta.11", "r01-beta11")
        self.assertEqual(
            self._verify(manifest_path=p_b2[0], catalog_path=p_b2[1], envelope_path=p_b2[2]).trust_state_generation,
            1,
        )
        self.assertEqual(
            self._verify(manifest_path=p_b11[0], catalog_path=p_b11[1], envelope_path=p_b11[2]).trust_state_generation,
            2,
        )
        self._assert_code(
            "integrity_downgrade_denied",
            manifest_path=p_b2[0],
            catalog_path=p_b2[1],
            envelope_path=p_b2[2],
        )

    # ---------------------------------------- R02: trust-state commit safety
    def test_r02_incompatible_runtime_does_not_commit_state(self):
        audit = AuditLog(MemoryAuditBackend(max_records=20), clock=lambda: FIXED_NOW)
        # 1) Gueltigen Stand akzeptieren.
        first = self._verify(audit_log=audit)
        self.assertEqual(first.trust_state_generation, 1)
        state_before = self._state_doc()
        bytes_before = self.state_path.read_bytes()
        # 2) Hoehere Version mit inkompatibler min_runner_version signieren.
        m = copy.deepcopy(self.manifest)
        c = copy.deepcopy(self.catalog)
        m["manifest_version"] = "0.9.0"
        c["registry_version"] = "0.9.0"
        m["compatibility"]["min_runner_version"] = "9.9.0"
        pm, pc, pe = self._sign_docs(m, c, prefix="r02-incompat")
        # 3) Ablehnung nachweisen.
        self._assert_code(
            "integrity_runtime_incompatible",
            manifest_path=pm,
            catalog_path=pc,
            envelope_path=pe,
            audit_log=audit,
        )
        # 4) Trust-State-Integritaet und unveraenderte Generation nachweisen.
        self.assertEqual(self.state_path.read_bytes(), bytes_before)
        self.assertEqual(self._state_doc(), state_before)
        self.assertEqual(self._state_doc()["publishers"]["norvak-local"]["generation"], 1)
        records = audit.records()
        decisions = [r["integrity_decision"]["decision"] for r in records]
        self.assertEqual(decisions, ["accepted", "rejected"])
        rejected = records[1]["integrity_decision"]
        self.assertEqual(rejected["reason_code"], "integrity_runtime_incompatible")
        self.assertIs(rejected["signature_verified"], True)
        self.assertIs(rejected["trust_state_committed"], False)
        accepted = records[0]["integrity_decision"]
        self.assertIs(accepted["signature_verified"], True)
        self.assertIs(accepted["trust_state_committed"], True)
        # 5) Urspruenglichen Stand erneut erfolgreich laden.
        reloaded = self._verify(manifest_path=MANIFEST_PATH, catalog_path=CATALOG_PATH, envelope_path=ENVELOPE_PATH)
        self.assertEqual(reloaded.integrity_status, INTEGRITY_STATUS_SIGNED)
        self.assertTrue(reloaded.trust_state_idempotent)
        self.assertEqual(reloaded.trust_state_generation, 1)

    def test_r02_registry_init_errors_do_not_commit_state(self):
        self._verify()
        state_before = self._state_doc()
        # Inkompatible Runtime ueber build_default_registry -> kein Commit.
        m_bad = copy.deepcopy(self.manifest)
        c_bad = copy.deepcopy(self.catalog)
        m_bad["manifest_version"] = "0.9.0"
        c_bad["registry_version"] = "0.9.0"
        m_bad["compatibility"]["min_runner_version"] = "9.9.0"
        pm_bad, pc_bad, pe_bad = self._sign_docs(m_bad, c_bad, prefix="r02-reg-incompat")
        with self.assertRaises(RegistryError) as ctx:
            build_default_registry(
                manifest_path=pm_bad,
                catalog_path=pc_bad,
                envelope_path=pe_bad,
                trust_store_path=self.store_path,
                trust_state_path=self.state_path,
                now=FIXED_NOW,
            )
        self.assertEqual(ctx.exception.code, "integrity_runtime_incompatible")
        self.assertEqual(self._state_doc(), state_before)
        # Andere Registry-Initialisierungsfehler (hier: ungueltige Config)
        # duerfen die Generation ebenfalls nicht erhoehen.
        m3 = copy.deepcopy(self.manifest)
        c3 = copy.deepcopy(self.catalog)
        m3["manifest_version"] = "0.3.0"
        c3["registry_version"] = "0.3.0"
        pm3, pc3, pe3 = self._sign_docs(m3, c3, prefix="r02-reg-030")
        bad_cfg = RegistryConfig(enabled_actions=frozenset({"system.read_status", "no.such_action"}))
        with self.assertRaises(RegistryError) as ctx:
            build_default_registry(
                config=bad_cfg,
                manifest_path=pm3,
                catalog_path=pc3,
                envelope_path=pe3,
                trust_store_path=self.store_path,
                trust_state_path=self.state_path,
                now=FIXED_NOW,
            )
        self.assertEqual(ctx.exception.code, "integrity_registry_init_failed")
        self.assertEqual(self._state_doc(), state_before)
        # Mit gueltiger Runtime/Config wird derselbe Stand akzeptiert.
        reg = build_default_registry(
            manifest_path=pm3,
            catalog_path=pc3,
            envelope_path=pe3,
            trust_store_path=self.store_path,
            trust_state_path=self.state_path,
            now=FIXED_NOW,
        )
        self.assertEqual(reg.summary()["integrity"]["trust_state_generation"], 2)

    def test_r02_state_write_failure_leaves_no_acceptance(self):
        audit = AuditLog(MemoryAuditBackend(max_records=20), clock=lambda: FIXED_NOW)
        before = self.state_path.read_bytes()
        with mock.patch.object(
            integrity_mod,
            "_write_trust_state_atomic",
            side_effect=IntegrityError("integrity_trust_state_invalid", "state_write_failed"),
        ):
            with self.assertRaises(IntegrityError) as ctx:
                self._verify(audit_log=audit)
        self.assertEqual(ctx.exception.code, "integrity_trust_state_invalid")
        self.assertEqual(self.state_path.read_bytes(), before)
        records = audit.records()
        self.assertEqual([r["integrity_decision"]["decision"] for r in records], ["rejected"])
        rec = records[0]["integrity_decision"]
        self.assertEqual(rec["reason_code"], "integrity_trust_state_invalid")
        self.assertIs(rec["signature_verified"], True)
        self.assertIs(rec["trust_state_committed"], False)
        # Danach laedt der urspruengliche Stand normal.
        ok = self._verify(audit_log=audit)
        self.assertEqual(ok.trust_state_generation, 1)

    def test_r02_audit_failure_restores_prior_state(self):
        failing = AuditLog(_FailingAuditBackend(), clock=lambda: FIXED_NOW)
        before = self.state_path.read_bytes()
        self._assert_code("integrity_audit_failed", audit_log=failing)
        self.assertEqual(self.state_path.read_bytes(), before)
        self.assertEqual(self._state_doc()["publishers"], {})
        ok = self._verify()
        self.assertEqual(ok.trust_state_generation, 1)


# ---------------------------------------------------------- audit + server
class TestAD04AuditAndIntegration(AD04Base):
    def test_t31_audit_accept_and_reject_records_redacted_chained(self):
        audit = AuditLog(MemoryAuditBackend(max_records=50), clock=lambda: FIXED_NOW)
        bundle = self._verify(audit_log=audit)
        self.assertEqual(bundle.integrity_status, INTEGRITY_STATUS_SIGNED)
        # Reject erzeugen (Katalog manipuliert).
        catalog = copy.deepcopy(self.catalog)
        catalog["actions"][0]["description"] = "tampered"
        bad_cat = self.tmp / "bad-catalog.json"
        _write_json(bad_cat, catalog)
        with self.assertRaises(IntegrityError):
            self._verify(audit_log=audit, catalog_path=bad_cat)
        records = audit.records()
        self.assertEqual(len(records), 2)
        self.assertTrue(all(r["event_type"] == "integrity.verified" for r in records))
        self.assertTrue(all(r["redacted"] is True for r in records))
        decisions = [r["integrity_decision"]["decision"] for r in records]
        self.assertEqual(decisions, ["accepted", "rejected"])
        self.assertEqual(records[1]["integrity_decision"]["reason_code"], "integrity_digest_mismatch")
        self.assertEqual(records[0]["integrity_decision"]["key_id"], bundle.key_id)
        self.assertEqual(records[0]["integrity_decision"]["publisher_id"], "norvak-local")
        self.assertEqual(records[0]["integrity_decision"]["envelope_sha256"], bundle.envelope_sha256)
        verify = verify_audit_chain(records, require_genesis=True)
        self.assertTrue(verify["valid"], verify)
        raw = json.dumps(records)
        self.assertNotIn(SEED_HEX, raw)
        self.assertNotIn("vortek.signature-envelope.v1.json", raw)

    def test_t31_audit_failure_on_accept_is_fail_closed(self):
        failing = AuditLog(_FailingAuditBackend(), clock=lambda: FIXED_NOW)
        self._assert_code("integrity_audit_failed", audit_log=failing)
        # Kein Trust-State-Update nach Audit-Ausfall.
        state = self._state_doc()
        self.assertNotIn("norvak-local", state["publishers"])
        # Ohne Audit-Problem funktioniert die Verifikation danach normal.
        ok = self._verify()
        self.assertEqual(ok.trust_state_generation, 1)
        # Auch ein Reject mit Audit-Ausfall bleibt ein Reject mit urspruenglichem Code.
        catalog = copy.deepcopy(self.catalog)
        catalog["actions"][0]["description"] = "x"
        bad_cat = self.tmp / "bad-catalog-2.json"
        _write_json(bad_cat, catalog)
        self._assert_code("integrity_digest_mismatch", audit_log=failing, catalog_path=bad_cat)

    def test_t30_server_fail_closed_and_signed_start(self):
        # 1) Produktion mit fehlendem Trust-State -> action_init_error, keine Actions.
        env = {
            ENV_TRUST_STORE_PATH: str(self.store_path),
            ENV_TRUST_STATE_PATH: str(self.tmp / "missing-state.v1.json"),
            ENV_INTEGRITY_MODE: INTEGRITY_MODE_PRODUCTION,
        }
        with mock.patch.dict(os.environ, env, clear=False):
            server = _start_ad04_server()
            try:
                store = server.state_store
                self.assertIsNotNone(store.action_init_error)
                self.assertIn("integrity_bootstrap_required", store.action_init_error)
                self.assertIsNone(store.action_engine)
                self.assertIsNone(store.action_registry)
            finally:
                server.server_close()

        # 2) Ungueltiger Moduswert -> fail-closed.
        env_bad = dict(env)
        env_bad[ENV_INTEGRITY_MODE] = "bogus"
        with mock.patch.dict(os.environ, env_bad, clear=False):
            server = _start_ad04_server()
            try:
                store = server.state_store
                self.assertIn("integrity_mode_invalid", store.action_init_error or "")
                self.assertIsNone(store.action_engine)
            finally:
                server.server_close()

        # 3) Gueltig signierter Start in Produktion.
        env_ok = {
            ENV_TRUST_STORE_PATH: str(self.store_path),
            ENV_TRUST_STATE_PATH: str(self.state_path),
            ENV_INTEGRITY_MODE: INTEGRITY_MODE_PRODUCTION,
        }
        with mock.patch.dict(os.environ, env_ok, clear=False):
            server = _start_ad04_server()
            try:
                store = server.state_store
                self.assertIsNone(store.action_init_error)
                self.assertIsNotNone(store.action_engine)
                self.assertEqual(
                    store.action_registry.summary()["integrity"]["status"], INTEGRITY_STATUS_SIGNED
                )
                # CA03-Auditlog-Typ hat die Integritaetsentscheidung festgehalten
                # (eigener Sink, Action-Audit bleibt unvermischt).
                recs = store.integrity_audit.records()
                self.assertTrue(any(r.get("event_type") == "integrity.verified" for r in recs))
                self.assertTrue(all(r["event_type"] != "integrity.verified" for r in store.action_audit.records()))
            finally:
                server.server_close()

    def test_t32_no_new_http_route_and_dev_status_visible(self):
        env_ok = {
            ENV_TRUST_STORE_PATH: str(self.store_path),
            ENV_TRUST_STATE_PATH: str(self.state_path),
            ENV_INTEGRITY_MODE: INTEGRITY_MODE_DEVELOPMENT_UNSIGNED,
        }
        with mock.patch.dict(os.environ, env_ok, clear=False):
            server = _start_ad04_server()
            thread = threading.Thread(
                target=server.serve_forever, kwargs={"poll_interval": 0.1}, daemon=True
            )
            thread.start()
            try:
                store = server.state_store
                self.assertIsNone(store.action_init_error)
                self.assertEqual(
                    store.action_registry.summary()["integrity"]["status"], INTEGRITY_STATUS_DEV_UNSIGNED
                )
                # /v1/platform/status macht den Integritaetsstatus sichtbar.
                import http.client

                fake_sys_info = {
                    "timestamp_utc": "2026-12-20T13:00:00Z",
                    "conflict_count": 0,
                    "conflicts": [],
                    "gateway_probe": {},
                }
                with mock.patch.object(store.runtime, "inspect_system", return_value=fake_sys_info), mock.patch.object(
                    store, "refresh_telemetry_brief", lambda *_a, **_k: None
                ):
                    conn = http.client.HTTPConnection("127.0.0.1", server.server_port, timeout=5)
                    conn.request(
                        "GET",
                        "/v1/platform/status",
                        headers={"Host": f"127.0.0.1:{server.server_port}", "Authorization": "Bearer test-ad04-token"},
                    )
                    resp = conn.getresponse()
                    body = json.loads(resp.read().decode("utf-8"))
                    conn.close()
                self.assertEqual(resp.status, 200)
                self.assertEqual(body["vortek_integrity"]["status"], INTEGRITY_STATUS_DEV_UNSIGNED)
                # Keine Execute-Route (404/405), keine neue Action.
                conn = http.client.HTTPConnection("127.0.0.1", server.server_port, timeout=5)
                conn.request(
                    "POST",
                    "/v1/actions/execute",
                    body=b"{}",
                    headers={
                        "Host": f"127.0.0.1:{server.server_port}",
                        "Authorization": "Bearer test-ad04-token",
                        "Content-Type": "application/json",
                    },
                )
                resp2 = conn.getresponse()
                resp2.read()
                conn.close()
                self.assertIn(resp2.status, (404, 405))
                self.assertEqual(
                    [(h["action_id"], h["version"]) for h in store.action_registry.summary()["installed_handlers"]],
                    [("system.read_status", "0.1.0")],
                )
            finally:
                server.shutdown()
                server.server_close()
                thread.join(timeout=2.0)

    def test_cli_verify_and_bootstrap_tools(self):
        # ad04_verify.py: production mit Temp-Store/State -> Exit 0.
        cmd = [
            sys.executable,
            str(REPO_ROOT / "scripts" / "ad04_verify.py"),
            "--trust-store",
            str(self.store_path),
            "--trust-state",
            str(self.state_path),
            "--now",
            "2026-12-20T13:00:00Z",
        ]
        proc = subprocess.run(cmd, capture_output=True, text=True, timeout=60)
        self.assertEqual(proc.returncode, 0, proc.stderr)
        payload = json.loads(proc.stdout)
        self.assertTrue(payload["ok"])
        self.assertEqual(payload["status"], INTEGRITY_STATUS_SIGNED)
        # abgelehnter Fall: manipulierte Envelope -> Exit 1 + stabiler Fehlercode.
        env = _load(ENVELOPE_PATH)
        env["signature"] = b64url_encode(bytes(64))
        bad_env = self.tmp / "cli-bad-env.json"
        _write_json(bad_env, env)
        proc2 = subprocess.run(
            cmd + ["--envelope", str(bad_env)], capture_output=True, text=True, timeout=60
        )
        self.assertEqual(proc2.returncode, 1)
        self.assertEqual(json.loads(proc2.stdout)["error_code"], "integrity_signature_invalid")
        # ad04_trust_admin.py bootstrap ohne --confirm -> Exit 1.
        p = self.tmp / "cli-dir" / "trust-state.v1.json"
        proc3 = subprocess.run(
            [sys.executable, str(REPO_ROOT / "scripts" / "ad04_trust_admin.py"), "bootstrap", "--trust-state", str(p)],
            capture_output=True,
            text=True,
            timeout=60,
        )
        self.assertEqual(proc3.returncode, 1)
        self.assertEqual(json.loads(proc3.stdout)["error_code"], "integrity_bootstrap_required")
        proc4 = subprocess.run(
            [
                sys.executable,
                str(REPO_ROOT / "scripts" / "ad04_trust_admin.py"),
                "bootstrap",
                "--trust-state",
                str(p),
                "--confirm",
            ],
            capture_output=True,
            text=True,
            timeout=60,
        )
        self.assertEqual(proc4.returncode, 0, proc4.stdout + proc4.stderr)
        self.assertTrue(p.exists())

    def test_envelope_schema_contract_is_strict(self):
        schema = _load(REPO_ROOT / "contracts" / "vortek" / "vortek.signature-envelope.v1.schema.json")
        self.assertEqual(schema["additionalProperties"], False)
        self.assertEqual(schema["properties"]["alg"]["const"], "Ed25519")
        self.assertEqual(schema["properties"]["schema"]["const"], "vortek.signature-envelope.v1")
        manifest_schema = _load(REPO_ROOT / "contracts" / "vortek" / "vortek.manifest.v1.schema.json")
        self.assertIn("Ed25519", manifest_schema["properties"]["integrity"]["properties"]["signature_alg"]["enum"])


if __name__ == "__main__":
    unittest.main()
