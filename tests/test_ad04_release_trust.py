"""AD04 release trust: signed assembly, verification, rotation, rollback and the signed start path.

Everything runs offline on throwaway trust folders and keys created per test; the operator's trust
folder is never read or written. No model, GPU, microphone or cloud.
"""

from __future__ import annotations

if __name__ == "__main__":
    import _isolate  # noqa: F401,E402 - direkter Aufruf: Profilisolation
import contextlib
import io
import json
import os
import runpy
import shutil
import socket
import subprocess
import sys
import tempfile
import unittest
from unittest import mock
from datetime import datetime, timedelta, timezone
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
for _path in (ROOT, ROOT / "scripts"):
    if str(_path) not in sys.path:
        sys.path.insert(0, str(_path))

try:
    import cryptography  # noqa: F401
    import rfc8785  # noqa: F401
    CRYPTO = os.name == "nt"
except ImportError:
    CRYPTO = False

if CRYPTO:
    import ad04_trust_admin
    import vortek_release
    import vortek_review
    from evolution_platform.vortek import attestation as att
    from evolution_platform.vortek import release as rel
    from evolution_platform.vortek.integrity import IntegrityError, load_trust_store

PY = sys.executable
FIXED = "2026-12-25T00:00:00Z"
_BASE: Path
_REPO: Path
_COMMITS: dict[str, str] = {}


def _git(*arguments: str) -> str:
    return subprocess.run(["git", "-C", str(_REPO), *arguments], check=True, capture_output=True,
                          text=True).stdout.strip()


def _commit(label: str) -> str:
    _git("add", "-A")
    _git("-c", "user.name=t", "-c", "user.email=t@invalid", "-c", "commit.gpgsign=false", "commit", "-q",
         "--allow-empty", "-m", label)
    _COMMITS[label] = _git("rev-parse", "HEAD")
    return _COMMITS[label]


def setUpModule() -> None:
    """A throwaway git repository holding the real platform code, in two registry versions."""
    global _BASE, _REPO
    if not CRYPTO:
        return
    _BASE = Path(tempfile.mkdtemp(prefix="ad04-release-"))
    _REPO = _BASE / "repo"
    for name in ("evolution_platform", "evolution_memory", "contracts"):
        shutil.copytree(ROOT / name, _REPO / name, ignore=shutil.ignore_patterns("__pycache__"))
    (_REPO / "scripts").mkdir()
    for name in ("vortek_runtime.py", "vortek_release.py", "vortek_review.py", "vortek_boot.py",
                 "ad04_trust_admin.py"):
        shutil.copyfile(ROOT / "scripts" / name, _REPO / "scripts" / name)
    subprocess.run(["git", "init", "-q", str(_REPO)], check=True)
    _git("config", "core.autocrlf", "false")
    _commit("base")
    manifest = _REPO / "contracts/vortek/manifest.v1.json"
    doc = json.loads(manifest.read_text(encoding="utf-8"))
    doc["manifest_version"] = "0.3.0"
    manifest.write_text(json.dumps(doc, indent=2), encoding="utf-8")
    _commit("manifest-0.3")


def tearDownModule() -> None:
    if CRYPTO:
        shutil.rmtree(_BASE, ignore_errors=True)


def _call(main, argv: list[str]) -> tuple[int, dict]:
    out = io.StringIO()
    with contextlib.redirect_stdout(out):
        code = main(argv)
    return code, json.loads(out.getvalue())


@unittest.skipUnless(CRYPTO, "needs Windows with cryptography and rfc8785")
class ReleaseCase(unittest.TestCase):
    def setUp(self) -> None:
        self.base = Path(tempfile.mkdtemp(dir=_BASE))
        self.trust, self.home = self.base / "trust", self.base / "home"
        code, result = _call(ad04_trust_admin.main, ["init", "--confirm", "--trust-dir", str(self.trust)])
        self.assertEqual(code, 0, result)
        self.key_id = result["key_id"]
        self.external = self.base / "speech-bin"
        self.external.mkdir()
        (self.external / "audiocpp_server.exe").write_bytes(b"speech server")
        self.reviewer_seed = os.urandom(32)   # throwaway, never written anywhere
        self.reviewer = self.register(self.reviewer_seed, "test-reviewer")

    # ---- helpers
    def register(self, seed: bytes, reviewer_id: str) -> dict:
        record = att.reviewer_record(rel.ed25519_public_from_seed(seed), reviewer_id)
        rel.register_reviewer(record, fingerprint=record["spki_sha256"], trust_dir=self.trust)
        return record

    def plan(self, spec: Path) -> tuple[int, dict]:
        out = Path(tempfile.mkdtemp(dir=self.base)) / "plan"
        return _call(vortek_release.main, ["plan", "--spec", str(spec), "--out", str(out)])

    def attest(self, digest: str, seed: bytes | None = None, reviewer_id: str = "test-reviewer",
               verdict: str = "APPROVED") -> Path:
        document = att.sign_attestation(digest, private_seed=seed or self.reviewer_seed, reviewer_id=reviewer_id,
                                        verdict=verdict, reviewed_at_utc=FIXED)
        path = Path(tempfile.mkdtemp(dir=self.base)) / "attestation.json"
        path.write_text(json.dumps(document), encoding="utf-8")
        return path

    def submit(self, spec: Path, attestation: Path | None, out: Path, *extra: str) -> tuple[int, dict]:
        approval = ["--attestation", str(attestation)] if attestation else []
        return self.tool("assemble", "--spec", str(spec), "--out", str(out), *approval, *extra, "--confirm")
    def spec(self, name: str = "a", commit: str = "base", gateway: bytes = b"gateway-1", **settings) -> Path:
        sources = self.base / f"src-{name}"
        sources.mkdir(exist_ok=True)
        files = {"bin/ferrum-gateway.exe": gateway, "bin/ferrum-jarvis.exe": b"jarvis",
                 "voice/voice-engine/target/release/ferrum-voice.exe": b"voice",
                 "config/gateway.toml": (ROOT / "ferrum-core/config/ferrum-gateway.live.toml").read_bytes()}
        components = [{"name": "platform", "type": "git", "repo": str(_REPO), "commit": _COMMITS[commit],
                       "approval": "test", "map": {p: f"platform/{p}" for p in
                                                   ("evolution_platform", "evolution_memory", "contracts", "scripts")}}]
        for target, data in files.items():
            source = sources / Path(target).name
            source.write_bytes(data)
            components.append({"name": Path(target).stem, "type": "file", "source": str(source), "to": target,
                               "sha256": vortek_release._sha256(data), "commit": _COMMITS[commit]})
        spec = {
            "schema": "vortek.release-spec.v1", "release_label": f"test-{name}", "components": components,
            "entry": {"platform_root": "platform", "gateway_exe": "bin/ferrum-gateway.exe",
                      "gateway_config": "config/gateway.toml", "jarvis_exe": "bin/ferrum-jarvis.exe",
                      "voice_root": "voice", "registry_signature": "registry.sig.json"},
            "settings": {"identity": "legacy", "model": "ferrum-qwen:4b", "model_digest": None,
                         "voice_profile": "vs_test", "voice_performance": "quality", "vram_model_catalog": None,
                         "rtdi_adapter_addr": None, "rtdi_semantic_model": None,
                         "tts_decoder_profile": "cuda_perf", **settings},
            "external": [{"root": str(self.external)}],
        }
        path = self.base / f"spec-{name}.json"
        path.write_text(json.dumps(spec), encoding="utf-8")
        return path

    def tool(self, *argv: str) -> tuple[int, dict]:
        return _call(vortek_release.main, [*argv, "--trust-dir", str(self.trust), "--home", str(self.home)])

    def assemble(self, name: str = "a", expect: str = "", **spec) -> Path:
        out = self.base / f"out-{name}"
        path = self.spec(name, **spec)
        code, result = self.plan(path)
        if code == 0:   # the reviewer approves exactly what the plan describes
            code, result = self.submit(path, self.attest(result["candidate_sha256"]), out)
        self.assertEqual(result.get("error_code", ""), expect, result)
        return out

    def install(self, folder: Path) -> Path:
        code, result = self.tool("install", "--release", str(folder), "--confirm")
        self.assertEqual(code, 0, result)
        return Path(result["installed"])

    def check(self, folder: Path, **options):
        with rel.verify_release(folder, trust_dir=self.trust, **options) as verified:
            return verified

    def rejects(self, folder: Path, code: str, **options) -> None:
        with self.assertRaises(IntegrityError) as caught:
            self.check(folder, **options)
        self.assertEqual(caught.exception.code, code, caught.exception.detail)

    def floor(self) -> int:
        return rel.read_release_state(self.trust)["highest_sequence"]

    def copy(self, folder: Path) -> Path:
        target = Path(tempfile.mkdtemp(dir=self.base)) / "copy"
        shutil.copytree(folder, target)
        return target


class Verification(ReleaseCase):
    def test_valid_release_is_accepted_and_recorded_only_on_commit(self) -> None:
        out = self.assemble()
        self.assertEqual(self.check(out).key_id, self.key_id)
        self.assertEqual(self.floor(), 0)
        self.check(out, commit=True)
        self.check(out, commit=True)   # restarting the same release is idempotent
        self.assertEqual(self.floor(), 1)
        self.assertNotIn("contracts/vortek/vortek.signature-envelope.v1.json",
                         [f["path"].removeprefix("platform/") for f in self.check(out).doc["files"]])

    def test_manipulated_missing_and_additional_artifacts(self) -> None:
        out = self.assemble()
        for relative in ("bin/ferrum-gateway.exe", "bin/ferrum-jarvis.exe", "config/gateway.toml",
                         "platform/evolution_platform/server.py",
                         "voice/voice-engine/target/release/ferrum-voice.exe"):
            with self.subTest(modified=relative):
                changed = self.copy(out)
                with open(changed / relative, "ab") as handle:
                    handle.write(b"x")
                self.rejects(changed, "release_artifact_modified")
        missing = self.copy(out)
        (missing / "bin/ferrum-jarvis.exe").unlink()
        self.rejects(missing, "release_artifact_missing")
        for planted in ("bin/version.dll", "platform/json.py",
                        "platform/evolution_platform/__pycache__/server.cpython-312.pyc"):
            with self.subTest(planted=planted):
                extra = self.copy(out)
                (extra / planted).parent.mkdir(exist_ok=True)
                (extra / planted).write_bytes(b"planted")
                self.rejects(extra, "release_artifact_unexpected")

    def test_junction_and_external_binaries(self) -> None:
        out = self.assemble()
        linked = self.copy(out)
        target = self.base / "elsewhere"
        target.mkdir()
        subprocess.run(["cmd", "/c", "mklink", "/J", str(linked / "platform/linked"), str(target)], check=True,
                       capture_output=True)
        self.rejects(linked, "release_reparse_point")
        (self.external / "evil.dll").write_bytes(b"planted")
        self.rejects(out, "release_artifact_unexpected")
        (self.external / "evil.dll").unlink()
        (self.external / "audiocpp_server.exe").write_bytes(b"replaced server")
        self.rejects(out, "release_artifact_modified")

    def test_manipulated_release_document(self) -> None:
        out = self.assemble()
        changed = self.copy(out)
        doc = json.loads((changed / "release.json").read_bytes())
        doc["settings"]["model"] = "other:model"
        (changed / "release.json").write_text(json.dumps(doc), encoding="utf-8")
        self.rejects(changed, "release_signature_invalid")
        # even with the digest recomputed in the signature, the Ed25519 check fails
        signature = json.loads((changed / "release.sig.json").read_bytes())
        signature["release_sha256"] = rel.release_digest(doc)
        (changed / "release.sig.json").write_text(json.dumps(signature), encoding="utf-8")
        self.rejects(changed, "integrity_signature_invalid")
        (changed / "release.sig.json").unlink()
        self.rejects(changed, "release_signature_invalid")

    def test_unknown_publisher_and_foreign_key(self) -> None:
        out = self.assemble()
        doc = json.loads((out / "release.json").read_bytes())
        seed, publisher, _ = ad04_trust_admin.load_seed(
            __import__("argparse").Namespace(trust_dir=self.trust, key=None))
        for signer, name, code in ((seed, "somebody-else", "integrity_publisher_unknown"),
                                   (os.urandom(32), publisher, "integrity_key_unknown")):
            with self.subTest(code=code):
                forged = self.copy(out)
                signature = rel.sign_release(doc, private_seed=signer, publisher_id=name, issued_at_utc=FIXED)
                (forged / "release.sig.json").write_text(json.dumps(signature), encoding="utf-8")
                self.rejects(forged, code)

    def test_files_stay_locked_while_the_release_is_in_use(self) -> None:
        out = self.assemble()
        verified = rel.verify_release(out, trust_dir=self.trust, pin=True)
        try:
            gateway = out / "bin/ferrum-gateway.exe"
            self.assertEqual(gateway.read_bytes(), b"gateway-1")
            for action in (lambda: gateway.write_bytes(b"swapped"), gateway.unlink,
                           lambda: os.rename(out / "bin", out / "bin2")):
                with self.assertRaises(PermissionError):
                    action()
        finally:
            verified.close()
        (out / "bin/ferrum-gateway.exe").write_bytes(b"gateway-1")


class TrustStore(ReleaseCase):
    def edit_store(self, change) -> None:
        path = self.trust / "trust-store.v1.json"
        doc = json.loads(path.read_bytes())
        change(doc)
        path.write_text(json.dumps(doc), encoding="utf-8")

    def test_store_manipulation_fails_closed(self) -> None:
        out = self.assemble()
        original = (self.trust / "trust-store.v1.json").read_bytes()
        self.edit_store(lambda d: d["publishers"][0]["keys"][0].update(public_key="A" * 43))
        self.rejects(out, "integrity_trust_store_invalid")
        # a whole foreign store (somebody else's key) does not make the release acceptable
        _call(ad04_trust_admin.main, ["init", "--confirm", "--trust-dir", str(self.base / "foreign")])
        shutil.copyfile(self.base / "foreign/trust-store.v1.json", self.trust / "trust-store.v1.json")
        self.rejects(out, "integrity_key_unknown")
        fixture = json.loads((ROOT / "tests/fixtures/ad04/trust_store.template.json").read_bytes())
        (self.trust / "trust-store.v1.json").write_bytes(original)
        self.check(out)
        test_keys = [k for p in fixture["publishers"] for k in p["keys"] if k["key_id"] == rel.TEST_KEY_ID]
        if test_keys:
            self.edit_store(lambda d: d["publishers"][0]["keys"].extend(test_keys))
            self.rejects(out, "release_test_key")

    def test_missing_or_damaged_release_state_is_never_a_fresh_start(self) -> None:
        out = self.assemble()
        state = self.trust / "release-state.v1.json"
        saved = state.read_bytes()
        state.write_bytes(b"{}")
        self.rejects(out, "integrity_trust_state_invalid")
        state.unlink()
        self.rejects(out, "integrity_bootstrap_required")
        state.write_bytes(saved)
        self.check(out)


class Versions(ReleaseCase):
    def test_older_release_and_same_number_with_other_content_are_refused(self) -> None:
        first = self.assemble("a")
        self.install(first)
        second = self.assemble("b", gateway=b"gateway-2")
        self.check(second, commit=True)
        self.assertEqual(self.floor(), 2)
        self.rejects(first, "integrity_downgrade_denied")
        out = self.base / "out-c"
        spec = self.spec("c", gateway=b"gateway-3")
        code, result = self.submit(spec, self.attest(self.plan(spec)[1]["candidate_sha256"]), out,
                                   "--sequence", "2")
        self.assertEqual(result["error_code"], "integrity_replay_denied", result)
        self.assertFalse(out.exists())
        self.assertFalse(out.with_name("out-c.partial").exists())

    def test_a_budget_profile_that_the_voice_tree_does_not_ship_is_refused(self) -> None:
        self.assemble("a", expect="release_document_invalid", tts_decoder_profile="windowed")
        self.assertFalse((self.base / "out-a").exists())

    def test_unapproved_artifact_and_dirty_source_never_enter_a_release(self) -> None:
        spec = self.spec("a")
        approval = self.attest(self.plan(spec)[1]["candidate_sha256"])
        (self.base / "src-a/ferrum-jarvis.exe").write_bytes(b"rebuilt without approval")
        code, result = self.submit(spec, approval, self.base / "out-a")
        self.assertEqual(result["error_code"], "release_artifact_modified", result)
        dirty = _REPO / "evolution_platform/server.py"
        saved = dirty.read_bytes()
        dirty.write_bytes(saved + b"\n# unfinished work\n")
        try:
            out = self.assemble("b")
            self.assertNotIn(b"unfinished work", (out / "platform/evolution_platform/server.py").read_bytes())
        finally:
            dirty.write_bytes(saved)

    def test_plan_is_byte_identical_and_needs_no_key(self) -> None:
        spec = self.spec("a")
        results = [self.tool("plan", "--spec", str(spec), "--out", str(self.base / f"plan{i}"))[1] for i in (1, 2)]
        self.assertEqual(results[0]["candidate_sha256"], results[1]["candidate_sha256"])
        self.assertEqual((self.base / "plan1/candidate.v1.json").read_bytes(),
                         (self.base / "plan2/candidate.v1.json").read_bytes())
        self.assertEqual((self.base / "plan1/release.plan.json").read_bytes(),
                         (self.base / "plan2/release.plan.json").read_bytes())

    def test_registry_signature_is_reused_for_unchanged_documents(self) -> None:
        first = self.assemble("a")
        self.install(first)
        second = self.assemble("b", gateway=b"gateway-2")
        self.assertEqual((first / "registry.sig.json").read_bytes(), (second / "registry.sig.json").read_bytes())
        third = self.assemble("c", commit="manifest-0.3")
        self.assertNotEqual((first / "registry.sig.json").read_bytes(), (third / "registry.sig.json").read_bytes())


class Rollback(ReleaseCase):
    def platform_accepts(self, folder: Path) -> str:
        return vortek_release._registry_error(folder, {"platform_root": "platform"}, self.trust,
                                              folder / "registry.sig.json")

    def commit_registry(self, folder: Path) -> None:
        from evolution_platform.vortek.integrity import verify_registry_bundle
        contracts = folder / "platform/contracts/vortek"
        verify_registry_bundle(manifest_path=contracts / "manifest.v1.json",
                               catalog_path=contracts / "action_catalog.json",
                               envelope_path=folder / "registry.sig.json", mode="production",
                               trust_store_path=self.trust / "trust-store.v1.json",
                               trust_state_path=self.trust / "trust-state.v1.json")

    def rollback(self, commit_old: str, commit_new: str) -> dict:
        first = self.install(self.assemble("a", commit=commit_old))
        self.check(first, commit=True)
        self.commit_registry(first)
        second = self.install(self.assemble("b", commit=commit_new, gateway=b"gateway-2"))
        self.check(second, commit=True)
        self.commit_registry(second)
        self.rejects(first, "integrity_downgrade_denied")
        code, result = self.tool("rollback", "--to", "1", "--confirm")
        self.assertEqual(code, 0, result)
        third = self.home / "releases/3"
        checked = self.check(third, commit=True)
        self.assertEqual(checked.doc["rollback_of"], 1)
        self.assertEqual((third / "bin/ferrum-gateway.exe").read_bytes(), b"gateway-1")
        self.assertEqual(self.platform_accepts(third), "")
        self.commit_registry(third)
        self.rejects(second, "integrity_downgrade_denied")
        self.assertEqual(json.loads((self.home / "current.json").read_bytes()), {"release": 3})
        return result

    def test_authorised_rollback_with_the_same_registry(self) -> None:
        self.assertFalse(self.rollback("base", "base")["registry_floor_reset"])

    def test_authorised_rollback_across_a_registry_version(self) -> None:
        self.assertTrue(self.rollback("base", "manifest-0.3")["registry_floor_reset"])

    def test_rollback_needs_confirmation_and_the_key(self) -> None:
        self.install(self.assemble("a"))
        code, result = self.tool("rollback", "--to", "1")
        self.assertEqual(result["error_code"], "integrity_bootstrap_required")
        (self.trust / "signing-key.v1.dpapi").rename(self.base / "key-on-another-drive")
        code, result = self.tool("rollback", "--to", "1", "--confirm")
        self.assertEqual(code, 1, result)
        self.assertEqual(sorted(p.name for p in (self.home / "releases").iterdir()), ["1"])


class Keys(ReleaseCase):
    def admin(self, *argv: str) -> dict:
        code, result = _call(ad04_trust_admin.main, [*argv, "--trust-dir", str(self.trust)])
        self.assertEqual(code, 0, result)
        return result

    def test_rotation_then_retire_then_revoke(self) -> None:
        first = self.install(self.assemble("a"))
        self.check(first, commit=True)
        rotated = self.admin("rotate", "--confirm")
        self.assertNotEqual(rotated["new_key_id"], self.key_id)
        self.assertTrue(Path(rotated["old_key_file"]).is_file())
        self.check(first)                                    # both active during the transition
        second = self.install(self.assemble("b", gateway=b"gateway-2"))
        self.assertEqual(self.check(second).key_id, rotated["new_key_id"])
        self.admin("retire", "--key-id", self.key_id, "--confirm")
        self.check(first)                                    # retired: only the accepted stand
        self.check(second, commit=True)
        self.rejects(first, "integrity_downgrade_denied")
        self.admin("revoke", "--key-id", rotated["new_key_id"], "--reason", "test", "--confirm")
        self.rejects(second, "integrity_key_revoked")
        statuses = {k["key_id"]: k["status"] for k in self.admin("keys")["keys"]}
        self.assertEqual(statuses, {self.key_id: "retired", rotated["new_key_id"]: "revoked"})
        self.assertEqual(len(load_trust_store(self.trust / "trust-store.v1.json")["publishers"]), 1)

    def test_after_a_revocation_only_a_new_registry_version_is_accepted(self) -> None:
        first = self.install(self.assemble("a"))
        self.check(first, commit=True)
        from evolution_platform.vortek.integrity import verify_registry_bundle
        contracts = first / "platform/contracts/vortek"
        verify_registry_bundle(manifest_path=contracts / "manifest.v1.json",
                               catalog_path=contracts / "action_catalog.json",
                               envelope_path=first / "registry.sig.json", mode="production",
                               trust_store_path=self.trust / "trust-store.v1.json",
                               trust_state_path=self.trust / "trust-state.v1.json")
        self.admin("rotate", "--confirm")
        self.admin("revoke", "--key-id", self.key_id, "--reason", "test", "--confirm")
        self.rejects(first, "integrity_key_revoked")
        self.assemble("b", expect="integrity_replay_denied")
        self.check(self.assemble("c", commit="manifest-0.3"))

    def test_expired_key(self) -> None:
        out = self.assemble()
        self.rejects(out, "integrity_key_expired", now=datetime.now(timezone.utc) + timedelta(days=900))

    def test_no_private_key_in_release_or_output(self) -> None:
        out = self.assemble()
        seed, _publisher, _ = ad04_trust_admin.load_seed(
            __import__("argparse").Namespace(trust_dir=self.trust, key=None))
        needles = (seed, seed.hex().encode(), rel.b64url_encode(seed).encode())
        for path in out.rglob("*"):
            if path.is_file():
                self.assertFalse(any(n in path.read_bytes() for n in needles), path)


class IndependentApproval(ReleaseCase):
    """Nothing is released, started or rolled back to without a registered reviewer's signature over
    exactly that content."""

    def refused(self, spec: Path, approval: Path | None, code: str, name: str = "x") -> None:
        out = self.base / f"out-{name}"
        exit_code, result = self.submit(spec, approval, out)
        self.assertEqual((exit_code, result.get("error_code")), (1, code), result)
        self.assertFalse(out.exists())
        self.assertFalse(out.with_name(out.name + ".partial").exists())

    def approved(self, name: str = "a", **spec) -> tuple[Path, str]:
        path = self.spec(name, **spec)
        code, result = self.plan(path)
        self.assertEqual(code, 0, result)
        return path, result["candidate_sha256"]

    def edit(self, spec: Path, change) -> Path:
        document = json.loads(spec.read_text(encoding="utf-8"))
        change(document)
        spec.write_text(json.dumps(document), encoding="utf-8")
        return spec

    def publisher_seed(self) -> tuple[bytes, str]:
        seed, publisher, _ = ad04_trust_admin.load_seed(
            __import__("argparse").Namespace(trust_dir=self.trust, key=None))
        return seed, publisher

    def publisher_forges(self, folder: Path, change) -> Path:
        """A release re-signed correctly by the publisher key alone, without asking the reviewer."""
        forged = self.copy(folder)
        doc = json.loads((forged / "release.json").read_bytes())
        change(forged, doc)
        doc["files"] = vortek_release._file_list(forged)
        seed, publisher = self.publisher_seed()
        signature = rel.sign_release(doc, private_seed=seed, publisher_id=publisher, issued_at_utc=FIXED)
        (forged / "release.json").write_text(json.dumps(doc), encoding="utf-8")
        (forged / "release.sig.json").write_text(json.dumps(signature), encoding="utf-8")
        return forged

    def test_approved_candidate_is_released_and_carries_its_attestation(self) -> None:
        out = self.assemble()
        attestation = json.loads((out / "attestation.v1.json").read_bytes())
        self.assertEqual(attestation["candidate_sha256"],
                         att.candidate_digest(json.loads((out / "release.json").read_bytes())))
        self.assertEqual(self.check(self.install(out)).key_id, self.key_id)

    def test_free_text_approves_nothing(self) -> None:
        spec, digest = self.approved()
        for text in ("Reviewed by anyone", "APPROVED", "unabhaengig bestaetigt"):
            with self.subTest(text=text):
                self.edit(spec, lambda d: [c.update(approval=text) for c in d["components"]])
                self.refused(spec, None, "release_attestation_missing")
                written = self.base / "approval.txt"
                written.write_text(text, encoding="utf-8")
                self.refused(spec, written, "release_attestation_invalid")

    def test_a_spec_cannot_bring_its_own_trust_anchor_or_approval(self) -> None:
        spec, digest = self.approved()
        approval = self.attest(digest)
        for key in ("reviewers", "trust_dir", "attestation", "approval"):
            with self.subTest(key=key):
                changed = self.edit(self.spec(f"own-{key}"), lambda d: d.update({key: "x"}))
                self.refused(changed, approval, "release_document_invalid", name=key)

    def test_manipulated_commit(self) -> None:
        _commit("same-files-other-commit")   # identical tree: only the commit id differs
        spec, digest = self.approved()
        approval = self.attest(digest)
        self.edit(spec, lambda d: d["components"][0].update(commit=_COMMITS["same-files-other-commit"]))
        self.refused(spec, approval, "release_attestation_candidate_mismatch")
        other, digest = self.approved("b")
        approval = self.attest(digest)
        self.edit(other, lambda d: d["components"][2].update(commit="f" * 40))
        self.refused(other, approval, "release_attestation_candidate_mismatch", name="b")

    def test_manipulated_artifact_configuration_and_external_tree(self) -> None:
        spec, digest = self.approved("a")
        approval = self.attest(digest)
        for name, change in (("artifact", {"gateway": b"gateway-2"}),
                             ("model", {"model": "other:model"}),
                             ("identity", {"identity": "v2"}),
                             ("profile", {"voice_performance": "fast"}),
                             ("catalog", {"rtdi_semantic_model": "some-model"})):
            with self.subTest(changed=name):
                code, result = self.plan(self.spec(name, **change))
                if code == 0:   # otherwise the setting itself is already invalid
                    self.refused(self.spec(name, **change), approval, "release_attestation_candidate_mismatch",
                                 name=name)
        (self.external / "audiocpp_server.exe").write_bytes(b"another speech server")
        self.refused(spec, approval, "release_attestation_candidate_mismatch", name="external")

    def test_foreign_reviewer_key(self) -> None:
        spec, digest = self.approved()
        foreign = os.urandom(32)
        self.refused(spec, self.attest(digest, foreign, "somebody-else"), "release_reviewer_unknown")
        self.refused(spec, self.attest(digest, foreign, "test-reviewer"), "release_reviewer_unknown")
        claimed = json.loads(self.attest(digest, foreign).read_text(encoding="utf-8"))
        claimed["key_id"] = self.reviewer["key_id"]   # claims the registered key, signed with another
        forged = self.base / "forged.json"
        forged.write_text(json.dumps(claimed), encoding="utf-8")
        self.refused(spec, forged, "release_attestation_invalid")

    def test_the_publisher_key_is_no_reviewer_key(self) -> None:
        spec, digest = self.approved()
        seed, publisher = self.publisher_seed()
        self.refused(spec, self.attest(digest, seed, publisher), "release_reviewer_unknown")
        with self.assertRaises(IntegrityError) as caught:
            self.register(seed, "publisher-as-reviewer")
        self.assertEqual(caught.exception.code, "release_reviewer_not_independent")
        # the other order: a registered reviewer key later added to the publisher keys
        second = os.urandom(32)
        self.register(second, "second-reviewer")
        store = json.loads((self.trust / "trust-store.v1.json").read_bytes())
        store["publishers"][0]["keys"].append(ad04_trust_admin._key_record(
            rel.ed25519_public_from_seed(second), datetime.now(timezone.utc).replace(microsecond=0)))
        (self.trust / "trust-store.v1.json").write_text(json.dumps(store), encoding="utf-8")
        self.refused(spec, self.attest(digest, second, "second-reviewer"), "release_reviewer_not_independent")

    def test_the_publisher_alone_releases_nothing(self) -> None:
        out = self.assemble()
        unapproved = self.publisher_forges(out, lambda folder, doc: (folder / "attestation.v1.json").unlink())
        self.rejects(unapproved, "release_attestation_missing")
        changed = self.publisher_forges(
            out, lambda folder, doc: (folder / "bin/ferrum-jarvis.exe").write_bytes(b"other jarvis"))
        self.rejects(changed, "release_attestation_candidate_mismatch")
        commit = self.publisher_forges(out, lambda folder, doc: doc["components"][0].update(commit="f" * 40))
        self.rejects(commit, "release_attestation_candidate_mismatch")
        budget = self.publisher_forges(out, lambda folder, doc: doc["settings"].update(model="other:model"))
        self.rejects(budget, "release_attestation_candidate_mismatch")
        code, result = self.tool("install", "--release", str(changed), "--confirm")
        self.assertEqual(result["error_code"], "release_attestation_candidate_mismatch", result)

    def test_an_attestation_of_another_candidate(self) -> None:
        first, digest = self.approved("a")
        approval = self.attest(digest)
        other, _ = self.approved("b", gateway=b"gateway-2")
        self.refused(other, approval, "release_attestation_candidate_mismatch", name="b")

    def test_exchanged_trust_anchor(self) -> None:
        out = self.assemble()
        anchor = self.trust / "reviewer-trust.v1.json"
        saved = anchor.read_bytes()
        attacker = os.urandom(32)
        record = att.reviewer_record(rel.ed25519_public_from_seed(attacker), "test-reviewer")
        anchor.write_text(json.dumps({"schema": "vortek.reviewer-trust.v1",
                                      "reviewers": [dict(record, status="active")]}), encoding="utf-8")
        self.rejects(out, "release_reviewer_anchor_changed")
        spec, digest = self.approved("b")
        self.refused(spec, self.attest(digest, attacker), "release_reviewer_anchor_changed", name="b")
        with self.assertRaises(IntegrityError) as caught:
            self.register(os.urandom(32), "one-more")   # an altered file is not adopted by the next change
        self.assertEqual(caught.exception.code, "release_reviewer_anchor_changed")
        anchor.unlink()
        self.rejects(out, "release_reviewer_anchor_changed")
        anchor.write_bytes(saved)
        self.check(out)
        planted = self.copy(out)
        shutil.copyfile(anchor, planted / "reviewer-trust.v1.json")
        self.rejects(planted, "release_artifact_unexpected")

    def test_missing_damaged_or_rejecting_attestation(self) -> None:
        out = self.assemble()
        missing = self.copy(out)
        (missing / "attestation.v1.json").unlink()
        self.rejects(missing, "release_attestation_missing")
        good = json.loads((out / "attestation.v1.json").read_bytes())
        for label, data, code in (
                ("garbage", b"not json", "release_attestation_invalid"),
                ("empty", b"{}", "release_attestation_invalid"),
                ("verdict-edited", json.dumps(dict(good, verdict="REJECTED")).encode(),
                 "release_attestation_invalid"),
                ("time-edited", json.dumps(dict(good, reviewed_at_utc="2030-01-01T00:00:00Z")).encode(),
                 "release_attestation_invalid"),
                ("other-contract", json.dumps(dict(good, approval_contract="0.9.0")).encode(),
                 "release_attestation_invalid")):
            with self.subTest(damage=label):
                changed = self.copy(out)
                (changed / "attestation.v1.json").write_bytes(data)
                self.rejects(changed, code)
        spec, digest = self.approved("b", gateway=b"gateway-2")
        self.refused(spec, self.attest(digest, verdict="REJECTED"), "release_attestation_rejected", name="b")

    def test_rollback_only_to_content_that_was_approved(self) -> None:
        first = self.install(self.assemble("a"))
        self.check(first, commit=True)
        second = self.install(self.assemble("b", gateway=b"gateway-2"))
        self.check(second, commit=True)
        saved = (first / "attestation.v1.json").read_bytes()
        for label, data, code in (("none", None, "release_attestation_missing"),
                                  ("of-b", (second / "attestation.v1.json").read_bytes(),
                                   "release_attestation_candidate_mismatch")):
            with self.subTest(attestation=label):
                (first / "attestation.v1.json").unlink(missing_ok=True)
                if data:
                    (first / "attestation.v1.json").write_bytes(data)
                code_, result = self.tool("rollback", "--to", "1", "--confirm")
                self.assertEqual(result.get("error_code"), code, result)
        (first / "attestation.v1.json").write_bytes(saved)
        rel.revoke_reviewer(self.reviewer["key_id"], trust_dir=self.trust)
        code, result = self.tool("rollback", "--to", "1", "--confirm")
        self.assertEqual(result.get("error_code"), "release_reviewer_revoked", result)
        self.rejects(second, "release_reviewer_revoked")
        self.assertEqual(sorted(p.name for p in (self.home / "releases").iterdir()), ["1", "2"])
        self.assertEqual(json.loads((self.home / "current.json").read_bytes()), {"release": 2})

    def test_reviewer_tool_from_key_to_release(self) -> None:
        key, out = self.base / "reviewer" / "review.key", self.base / "attestation.json"
        phrase = "throwaway test passphrase"
        spec, digest = self.approved()
        planned = next(self.base.glob("*/plan/candidate.v1.json"))

        def review(*argv: str) -> dict:
            return _call(vortek_review.main, [*argv, "--trust-dir", str(self.trust)])[1]

        with mock.patch.object(vortek_review, "PROMPT", lambda _p: "short"):
            self.assertFalse(review("keygen", "--key", str(key), "--reviewer-id", "r2", "--confirm")["ok"])
        self.assertFalse(key.exists())
        with mock.patch.object(vortek_review, "PROMPT", lambda _p: phrase):
            made = review("keygen", "--key", str(key), "--reviewer-id", "r2", "--confirm")
        self.assertTrue(made["ok"], made)
        self.assertIn(b"ENCRYPTED PRIVATE KEY", key.read_bytes())
        self.assertFalse(review("register", "--record", made["record"], "--fingerprint", "0" * 64,
                                "--confirm")["ok"])
        self.assertTrue(review("register", "--record", made["record"], "--fingerprint", made["fingerprint"],
                               "--confirm")["ok"])
        self.assertEqual(review("show", "--candidate", str(planned))["candidate_sha256"], digest)
        approve = ("approve", "--candidate", str(planned), "--key", str(key), "--verdict", "APPROVED",
                   "--out", str(out), "--confirm", "--expect")
        with mock.patch.object(vortek_review, "PROMPT", lambda _p: "wrong passphrase!"):
            self.assertEqual(review(*approve, digest)["detail"], "key_unreadable_or_wrong_passphrase")
        with mock.patch.object(vortek_review, "PROMPT", lambda _p: phrase):
            self.assertEqual(review(*approve, "0" * 64)["error_code"], "release_attestation_candidate_mismatch")
        # without a console there is no passphrase, so no script can approve
        with mock.patch.object(sys, "stdin", io.StringIO(phrase + "\n")):
            self.assertEqual(review(*approve, digest)["detail"], "passphrase_needs_a_console")
        self.assertFalse(out.exists())
        with mock.patch.object(vortek_review, "PROMPT", lambda _p: phrase):
            self.assertTrue(review(*approve, digest)["ok"])
        code, result = self.submit(spec, out, self.base / "out-a")
        self.assertEqual(code, 0, result)
        self.assertEqual({r["reviewer_id"] for r in review("list")["reviewers"]}, {"test-reviewer", "r2"})
        key_id = made["key_id"]
        self.assertTrue(review("revoke", "--key-id", key_id, "--confirm")["ok"])
        self.rejects(self.base / "out-a", "release_reviewer_revoked")


class SignedStart(ReleaseCase):
    """The installed entry point and the launcher inside the release, as separate processes."""

    def setUp(self) -> None:
        super().setUp()
        self.release = self.install(self.assemble("a"))
        self.run_dir = self.base / "run"
        with socket.socket() as one, socket.socket() as two:
            one.bind(("127.0.0.1", 0)), two.bind(("127.0.0.1", 0))
            self.ports = [str(one.getsockname()[1]), str(two.getsockname()[1])]

    def boot(self, *argv: str, **env: str) -> subprocess.CompletedProcess:
        return subprocess.run([PY, "-I", "-B", str(self.home / "bootstrap/vortek_boot.py"), *argv],
                              capture_output=True, text=True, encoding="utf-8", errors="replace", timeout=120,
                              env={**os.environ, **env})

    def preflight(self, *argv: str, **env: str) -> str:
        return self.boot("preflight", "--run-dir", str(self.run_dir), "--gateway-port", self.ports[0],
                         "--platform-port", self.ports[1], "--no-voice", *argv, **env).stdout

    def test_verify_and_local_and_hybrid_preflight(self) -> None:
        self.assertIn("ist echt", self.boot("verify").stdout)
        for extra in ((), ("--mode", "hybrid", "--cloud-consent")):
            with self.subTest(extra=extra):
                text = self.preflight(*extra)
                for check in ("ad04-trust-state", "ad04-trust-store", "ad04-signatur", "ad04-kein-testschluessel",
                              "integritaet-nicht-dauerhaft", "gateway-binary", "jarvis-binary", "gateway-modell"):
                    self.assertIn(f"[OK] {check}", text)
        self.assertEqual(self.floor(), 0, "preflight must not move the floor")
        self.assertEqual(self.boot("verify").returncode, 0, "running the launcher must not write into the release")

    def test_ambient_settings_cannot_steer_a_signed_session(self) -> None:
        text = self.preflight(VORTEK_INTEGRITY_MODE="development_unsigned",
                              VORTEK_TRUST_STORE_PATH=str(self.base / "nowhere.json"),
                              PYTHONPATH=str(self.base), FERRUM_GATEWAY_PORT="1")
        self.assertIn("[OK] integritaet-nicht-dauerhaft", text)
        self.assertIn("[OK] ad04-signatur", text)

    def test_ambient_variables_are_removed_before_a_signed_session(self) -> None:
        launcher = runpy.run_path(str(ROOT / "scripts/vortek_runtime.py"), run_name="launcher")
        keep = {"FERRUM_RUNTIME_DIR": "a", "NORVAK_LIFECYCLE_OPERATOR_TOKEN": "b", "NVIDIA_API_KEY": "c"}
        drop = {"NORVAK_LIFECYCLE_DIR": "elsewhere", "NORVAK_IDENTITY_MODE": "strict",
                "VORTEK_INTEGRITY_MODE": "development_unsigned", "PYTHONPATH": "x", "FERRUM_GATEWAY_PORT": "1"}
        with mock.patch.dict(os.environ, {**keep, **drop}):
            launcher["_drop_ambient_settings"]()
            self.assertEqual({n: os.environ.get(n) for n in drop}, dict.fromkeys(drop))
            self.assertEqual({n: os.environ.get(n) for n in keep}, keep)

    def test_unsigned_acceptance_and_overrides_are_refused(self) -> None:
        for extra in (("--dev-unsigned-acceptance",), ("--jarvis-exe", PY), ("--gateway-config", "x.toml"),
                      ("--model", "qwen3:8b"), ("--identity", "strict"), ("--allow-mock-providers",)):
            with self.subTest(extra=extra):
                done = self.boot("start", "--run-dir", str(self.run_dir), *extra)
                self.assertEqual(done.returncode, 1, done.stdout)
                self.assertIn("nicht erlaubt", done.stdout)
        done = self.boot("preflight", "--release", "C:\\elsewhere")
        self.assertEqual(done.returncode, 2)

    def test_rollback_through_the_installed_verifier(self) -> None:
        self.check(self.release, commit=True)
        second = self.install(self.assemble("b", gateway=b"gateway-2"))
        self.check(second, commit=True)
        done = self.boot("rollback", "--to", "1", "--confirm")
        self.assertEqual(done.returncode, 0, done.stdout + done.stderr)
        self.assertEqual(json.loads(done.stdout)["current"], 3)
        self.assertIn("ist echt", self.boot("verify").stdout)
        for command in (("list",), ("use", "--to", "3", "--confirm"), ("keys",), ("rotate", "--confirm"),
                        ("retire", "--key-id", self.key_id, "--confirm")):
            done = self.boot(*command)
            self.assertEqual(done.returncode, 0, f"{command}: {done.stdout}{done.stderr}")

    def test_tampered_release_never_starts_and_stop_still_works(self) -> None:
        with open(self.release / "bin/ferrum-jarvis.exe", "ab") as handle:
            handle.write(b"x")
        done = self.boot("start", "--run-dir", str(self.run_dir))
        self.assertEqual(done.returncode, 1)
        self.assertIn("release_artifact_modified", done.stdout)
        self.assertFalse((self.run_dir / "logs").exists(), "nothing may have been started")
        self.run_dir.mkdir(exist_ok=True)
        (self.run_dir / "session.json").write_text("{}", encoding="utf-8")
        done = self.boot("stop", "--run-dir", str(self.run_dir))
        self.assertTrue((self.run_dir / "stop.request").is_file(), done.stdout)
        # the installed tools work although the current release is damaged
        self.assertEqual(json.loads(self.boot("list").stdout)["current"], 1)
        self.assertEqual(json.loads(self.boot("keys").stdout)["keys"][0]["key_id"], self.key_id)


if __name__ == "__main__":
    unittest.main()
