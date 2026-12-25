"""CA07-D4A: Vertrags-/Fixture-Konformitaet der Cognitive-Plattform. Offline, synthetisch.

Das Fixture `contracts/ca07_voice_integration_fixture.json` und die Voice-Vertragskopie
sind byte-identische Kopien aus dem Voice-Worktree (Hash gepinnt im Integrationsvertrag).
Keine Dienste, keine Modelle, keine Netzwerkzugriffe ausser Loopback-Fixtures.
"""

from __future__ import annotations

if __name__ == "__main__":
    import _isolate  # noqa: F401,E402 - direkter Aufruf: Profilisolation
import hashlib
import io
import json
import re
import sys
import unittest
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parent.parent
if str(REPO_ROOT) not in sys.path:
    sys.path.insert(0, str(REPO_ROOT))

from evolution_platform.server import PlatformRequestHandler  # noqa: E402
from evolution_platform.vortek import voice_adapter as va  # noqa: E402
from evolution_platform.vortek.presence import PresenceRuntime  # noqa: E402
from evolution_platform.vortek.voice_adapter import VoiceEventAdapter, is_valid_turn_id  # noqa: E402
from evolution_platform.vortek.voice_sse import VoiceEventConsumer  # noqa: E402

C = REPO_ROOT / "contracts"


def load(name):
    return json.loads((C / name).read_text(encoding="utf-8"))


def sha(name):
    # Pin ueber LF-normalisierten Inhalt (git/autocrlf darf den Hash nicht aendern).
    return hashlib.sha256((C / name).read_bytes().replace(b"\r\n", b"\n")).hexdigest()


def rel(v):
    return tuple(int(x) for x in v.split("."))


def venv(seq, etype, **data):
    return {"proto": "ferrum.voice.v1", "type": etype, "seq": seq, "ts_ms": 0, "data": data}


FX = load("ca07_voice_integration_fixture.json")
VC = load("ferrum.voice.v1.json")
IC = load("vortek.voice-integration.v1.json")


class TestContractArtifacts(unittest.TestCase):
    def test_k01_pinned_hashes_match_the_shared_files(self):
        self.assertEqual(IC["requires"]["voice_contract"]["sha256"], sha("ferrum.voice.v1.json"))
        self.assertEqual(IC["requires"]["shared_fixture"]["sha256"], sha("ca07_voice_integration_fixture.json"))

    def test_k02_release_alignment_is_real_not_cosmetic(self):
        self.assertEqual(FX["voice_contract_release"], VC["release"])
        self.assertGreaterEqual(rel(VC["release"]), rel(IC["requires"]["voice_contract"]["release_min"]))
        self.assertEqual(rel(VC["release"])[0], IC["requires"]["voice_contract"]["release_major"])
        self.assertEqual(VC["proto"], "ferrum.voice.v1")
        self.assertTrue(VC["versioning"]["backward_compatible"])

    def test_k03_integration_contract_is_jointly_accepted(self):
        self.assertEqual(IC["status"], "jointly_accepted")
        self.assertNotEqual(IC["release"], VC["release"])  # getrennte Versionsraeume

    def test_k04_turn_id_rules_are_identical_everywhere(self):
        self.assertEqual(FX["turn_id"]["pattern"], IC["turn_ids"]["pattern"])
        self.assertEqual(va.ID_RE.pattern, IC["turn_ids"]["pattern"])
        self.assertIn(IC["turn_ids"]["pattern"].strip("^$"), VC["turn_ids"]["uniqueness"])
        self.assertEqual(sorted(FX["turn_id"]["forbidden_prefixes"]), sorted(IC["turn_ids"]["forbidden_prefixes"]))
        self.assertTrue(FX["turn_id"]["same_as_request_id"])

    def test_k05_consumed_and_ignored_events_exist_in_the_voice_contract(self):
        events = set(VC["events"])
        ch = IC["event_channel"]
        for kind in ch["consumed_events"]:
            self.assertIn(kind, events)
        for key in ch["ignored_by_design"]:
            self.assertIn(key.split(" ")[0], events)
        # was die Plattform wirklich verarbeitet == was der Vertrag nennt
        self.assertEqual(
            sorted({va.EVENT_PLAYBACK, va.EVENT_BARGE_IN, va.EVENT_TURN, va.EVENT_ERROR, "voice.snapshot"}),
            sorted(ch["consumed_events"]),
        )

    def test_k06_cognitive_provider_constants_match(self):
        cog, fx = VC["brain_adapters"]["cognitive"], FX["cognitive"]
        self.assertEqual(cog["provider"], fx["provider"])
        self.assertIn("/v1/jarvis/ask", cog["transport"])
        self.assertEqual(fx["route"], IC["route"]["path"])
        self.assertEqual(sorted(fx["request_fields"]), sorted(IC["route"]["request"]["fields"]))
        self.assertGreaterEqual(fx["token_min_len"], 24)
        self.assertTrue(fx["no_fallback"] and fx["no_retry"])
        self.assertEqual(fx["sse_proto"], IC["route"]["response_proto"])

    def test_k07_forbidden_body_keys_match_the_implementation(self):
        self.assertEqual(
            sorted(IC["route"]["request"]["forbidden_body_keys"]),
            sorted(PlatformRequestHandler._JARVIS_FORBIDDEN_BODY_KEYS),
        )

    def test_k08_documented_http_status_matches_implementation(self):
        doc = IC["route"]["http_status"]
        for code, status in PlatformRequestHandler._JARVIS_REJECT_STATUS.items():
            names = doc[str(status)]
            self.assertTrue(
                any(n == code or (n.endswith("*") and code.startswith(n[:-1])) or code.startswith("identity") for n in names)
                or code in ("invalid_credential", "credential_expired", "credential_revoked", "capability_not_available"),
                f"{code} -> {status} nicht dokumentiert",
            )


class TestTurnIdVectors(unittest.TestCase):
    def test_i01_fixture_samples_are_valid(self):
        for sample in FX["turn_id"]["samples"]:
            self.assertTrue(is_valid_turn_id(sample), sample)

    def test_i02_boundaries_and_forbidden_vectors(self):
        self.assertTrue(is_valid_turn_id("a" * 64))
        self.assertTrue(is_valid_turn_id("a.b:c-d_e"))
        for bad in ("a" * 65, "", "a b", "ä", "a/b", None, 7, "vpc_x", "crd_x", "Bearer x"):
            self.assertFalse(is_valid_turn_id(bad), repr(bad))
        for pre in FX["turn_id"]["forbidden_prefixes"]:
            self.assertFalse(is_valid_turn_id(pre + "abc"), pre)


class TestFixturePlaybackLifecycle(unittest.TestCase):
    """Die Fixture-Events fuehren die echte Presence-Zustandsmaschine."""

    def make(self, turn):
        presence = PresenceRuntime(audio_start_timeout_ms=60000)
        adapter = VoiceEventAdapter(presence)
        presence.begin_turn("rt-" + turn)
        presence.mark_text_ready("rt-" + turn)
        self.assertTrue(adapter.register_turn(turn, "rt-" + turn))
        return presence, adapter

    def sample(self, phase):
        return next(e for e in FX["playback"]["sample_events"] if e["data"]["phase"] == phase)

    def env(self, seq, ev):
        return venv(seq, ev["kind"], **ev["data"])

    def test_p01_started_then_ended_completes(self):
        started, ended = self.sample("started"), self.sample("ended")
        self.assertEqual(started["data"]["turnId"], ended["data"]["turnId"])
        presence, adapter = self.make(started["data"]["turnId"])
        adapter.handle_event(self.env(1, started))
        self.assertEqual(presence.snapshot()["state"], "speaking")
        adapter.handle_event(self.env(2, ended))
        self.assertEqual(presence.snapshot()["state"], "completed")
        self.assertEqual(adapter.mapped_turns(), 0)

    def test_p02_cancelled_without_started_is_allowed(self):
        c = self.sample("cancelled")
        self.assertIn("cancelled", FX["playback"]["allowed_without_started"])
        presence, adapter = self.make(c["data"]["turnId"])
        adapter.handle_event(self.env(1, c))
        self.assertEqual(presence.snapshot()["state"], "cancelled")

    def test_p03_error_is_an_error_not_a_cancel_and_keeps_the_code(self):
        e = self.sample("error")
        self.assertLessEqual(len(e["data"]["code"]), FX["playback"]["error_code_max_len"])
        presence, adapter = self.make(e["data"]["turnId"])
        adapter.handle_event(self.env(1, e))
        snap = presence.snapshot()
        self.assertEqual((snap["state"], snap["error_code"]), ("error", "audio_output_error"))

    def test_p04_late_or_duplicate_terminal_does_not_resurrect_the_turn(self):
        started, ended = self.sample("started"), self.sample("ended")
        presence, adapter = self.make(started["data"]["turnId"])
        adapter.handle_event(self.env(1, started))
        adapter.handle_event(self.env(2, ended))
        self.assertIsNone(adapter.handle_event(self.env(3, ended)))
        self.assertIsNone(adapter.handle_event(self.env(4, started)))
        self.assertEqual(presence.snapshot()["state"], "completed")

    def test_p05_unknown_phase_and_unknown_turn_have_no_effect(self):
        started = self.sample("started")
        presence, adapter = self.make(started["data"]["turnId"])
        self.assertIsNone(adapter.handle_event(venv(1, "voice.playback", phase="bogus", turnId=started["data"]["turnId"])))
        self.assertIsNone(adapter.handle_event(venv(2, "voice.playback", phase="started", turnId="unknown-turn")))
        self.assertEqual(presence.snapshot()["state"], "awaiting_audio")

    def test_p06_preempted_and_interrupt_events_have_no_presence_effect(self):
        started = self.sample("started")
        presence, adapter = self.make(started["data"]["turnId"])
        tc = FX["turn_correlation"]
        for i, ev in enumerate([*tc["preempted_events"], {"kind": "voice.interrupt", "data": tc["interrupt_event"]["data"]}], 1):
            adapter.handle_event(venv(i, ev["kind"], **ev["data"]))
        self.assertEqual(presence.snapshot()["state"], "awaiting_audio")
        # der dokumentierte Abbruchpfad wirkt
        adapter.handle_event(venv(9, tc["cancelled_turn_event"]["kind"], **tc["cancelled_turn_event"]["data"]))
        self.assertEqual(presence.snapshot()["state"], "cancelled")

    def test_p07_voice_error_event_with_turn_id_ends_turn_as_error(self):
        ev = FX["turn_correlation"]["error_event"]
        presence, adapter = self.make(ev["data"]["turnId"])
        adapter.handle_event(venv(1, ev["kind"], **ev["data"]))
        snap = presence.snapshot()
        self.assertEqual((snap["state"], snap["error_code"]), ("error", "brain_unavailable"))


class TestSnapshotSequenceConsistency(unittest.TestCase):
    """CA07-D4C: Voice 7ae38f2 liefert snapshot.seq als exakte Broadcast-Grenze
    (Abo + Snapshot atomar unter events_lock). Der Konsument prueft strikt:
    erstes Live-Event == snapshot.seq + 1, danach lueckenfrei."""

    def make(self):
        got, losses = [], []
        c = VoiceEventConsumer(url="http://127.0.0.1:1/e", token="t", handler=got.append, on_loss=losses.append)
        return c, got, losses

    def test_q01_first_live_event_must_be_exactly_snapshot_plus_one(self):
        c, got, losses = self.make()
        self.assertEqual(c.ingest(venv(10, "voice.snapshot", state="idle")), "snapshot")
        self.assertEqual(c.ingest(venv(11, "voice.turn", phase="start", turnId="v1")), "delivered")
        self.assertEqual(c.ingest(venv(12, "voice.playback", phase="started", turnId="v1")), "delivered")
        self.assertEqual(losses, [])
        self.assertTrue(c.is_reliable())

    def test_q02_initial_gap_is_event_loss_not_a_baseline(self):
        c, got, losses = self.make()
        c.ingest(venv(10, "voice.snapshot", state="idle"))
        self.assertEqual(c.ingest(venv(12, "voice.turn", phase="start", turnId="v1")), "gap")
        self.assertEqual(losses, ["seq_gap"])
        self.assertFalse(c.is_reliable())
        self.assertEqual(got, [])
        # grosse Luecke wie beim alten (stale) Snapshot-Verhalten: ebenfalls Verlust
        c2, got2, losses2 = self.make()
        c2.ingest(venv(10, "voice.snapshot", state="idle"))
        self.assertEqual(c2.ingest(venv(57, "voice.turn", phase="start", turnId="v1")), "gap")
        self.assertEqual(losses2, ["seq_gap"])

    def test_q03_events_not_newer_than_the_snapshot_boundary_are_duplicates(self):
        c, got, losses = self.make()
        c.ingest(venv(10, "voice.snapshot", state="idle"))
        self.assertEqual(c.ingest(venv(10, "voice.state", state="idle")), "duplicate")
        self.assertEqual(c.ingest(venv(9, "voice.state", state="idle")), "duplicate")
        self.assertEqual(c.ingest(venv(11, "voice.turn", phase="start", turnId="v1")), "delivered")
        self.assertEqual([e["seq"] for e in got], [11])
        self.assertEqual(losses, [])

    def test_q04_later_gap_and_snapshot_in_stream_are_losses(self):
        c, got, losses = self.make()
        c.ingest(venv(10, "voice.snapshot", state="idle"))
        c.ingest(venv(11, "voice.turn", phase="start", turnId="v1"))
        self.assertEqual(c.ingest(venv(13, "voice.playback", phase="started", turnId="v1")), "gap")
        self.assertEqual(losses, ["seq_gap"])
        c2, _g, l2 = self.make()
        c2.ingest(venv(10, "voice.snapshot", state="idle"))
        c2.ingest(venv(11, "voice.turn", phase="start", turnId="v1"))
        self.assertEqual(c2.ingest(venv(11, "voice.snapshot", state="idle")), "snapshot")  # gleiche seq
        self.assertEqual(l2, ["snapshot_resync"])
        # nach dem Resync gilt die neue Grenze wieder strikt
        self.assertEqual(c2.ingest(venv(30, "voice.turn", phase="start", turnId="v2")), "gap")

    def test_q05_reconnect_after_loss_requires_a_fresh_snapshot_and_is_strict_again(self):
        c, got, losses = self.make()
        c.ingest(venv(10, "voice.snapshot", state="idle"))
        c.ingest(venv(13, "voice.turn", phase="final", turnId="v1"))  # Verlust
        self.assertFalse(c.is_reliable())
        self.assertEqual(c.ingest(venv(14, "voice.turn", phase="x", turnId="v1")), "invalid")
        c.ingest(venv(5, "voice.snapshot", state="idle"))  # frische Grenze nach Reconnect
        self.assertTrue(c.is_reliable())
        self.assertEqual(c.ingest(venv(6, "voice.turn", phase="start", turnId="v2")), "delivered")
        self.assertEqual(c.ingest(venv(8, "voice.turn", phase="final", turnId="v2")), "gap")

    def test_q06_loss_cancels_active_turns_deterministically(self):
        """Verlust bei initialer Luecke bricht gemappte Turns ab (on_loss -> cancel_all)."""
        presence = PresenceRuntime(audio_start_timeout_ms=60000)
        adapter = VoiceEventAdapter(presence)
        cancel = __import__("threading").Event()
        presence.begin_turn("rt-1")
        presence.mark_text_ready("rt-1")
        self.assertTrue(adapter.register_turn("v-loss", "rt-1", cancel))
        c = VoiceEventConsumer(
            url="http://127.0.0.1:1/e", token="t", handler=adapter.handle_event, on_loss=adapter.cancel_all
        )
        c.ingest(venv(10, "voice.snapshot", state="idle"))
        self.assertEqual(c.ingest(venv(12, "voice.playback", phase="started", turnId="v-loss")), "gap")
        self.assertTrue(cancel.is_set())
        self.assertEqual(presence.snapshot()["state"], "error")
        self.assertEqual(adapter.mapped_turns(), 0)

    def test_q07_no_lower_bound_leftovers(self):
        c, _g, _l = self.make()
        self.assertNotIn("baseline_pending", c.status())
        self.assertNotIn("baseline_adopted", c.counters)


class TestStrictContractText(unittest.TestCase):
    def test_k09_integration_contract_1_3_0_documents_strict_sequence_and_incomplete_stream(self):
        self.assertEqual(IC["release"], "1.3.0")
        rules = " ".join(IC["event_channel"]["sequence_rules"])
        self.assertIn("snapshot.seq + 1", rules)
        self.assertNotIn("UNTERGRENZE", rules)
        sse = IC["route"]["sse_rules"]
        self.assertTrue(any("brain_stream_incomplete" in r for r in sse))
        obs = IC["adapter_observations"]["brain_stream_incomplete"]
        self.assertIn("retryable=false", obs)
        self.assertIn("kein Retry", obs)
        self.assertNotIn("ended_without_done", IC["known_limits"])
        self.assertEqual(IC["status"], "jointly_accepted")

    def test_k10_voice_contract_public_schema_stays_1_8_0(self):
        self.assertEqual(VC["release"], "1.8.0")
        self.assertEqual(IC["requires"]["voice_contract"]["release_min"], "1.8.0")
        self.assertEqual(IC["requires"]["voice_engine_behavior"]["reference_commit"], "7ae38f2b6abdd918c0bd88f693bc66a7da8074c7")

    def test_k11_open_findings_are_documented(self):
        keys = IC["open_findings"]
        for k in ("voice_realtime_F2", "voice_realtime_F3", "voice_realtime_F4", "h08_unexplained_run", "backend_inference_cancel", "rt12_real_shutdown", "k2_end_to_end"):
            self.assertIn(k, keys)


class TestAssistantDoneAtomicity(unittest.TestCase):
    def test_a01_delta_and_done_are_written_in_one_write(self):
        class H:
            pass

        h = H()
        writes = []

        class W(io.BytesIO):
            def write(self, b):
                writes.append(bytes(b))
                return len(b)

        h.wfile = W()
        h._sse_frame = PlatformRequestHandler._sse_frame
        ok = PlatformRequestHandler._sse_write_frames(
            h, [("assistant.delta", {"text": "Hallo"}), ("assistant.done", {"kind": "answer"})]
        )
        self.assertTrue(ok)
        self.assertEqual(len(writes), 1)
        text = writes[0].decode("utf-8")
        self.assertLess(text.index("event: assistant.delta"), text.index("event: assistant.done"))
        self.assertEqual(len(re.findall(r"\n\n", text)), 2)

    def test_a02_write_failure_is_reported_not_raised(self):
        class H:
            pass

        class Broken:
            def write(self, b):
                raise BrokenPipeError()

            def flush(self):
                pass

        h = H()
        h.wfile = Broken()
        h._sse_frame = PlatformRequestHandler._sse_frame
        self.assertFalse(PlatformRequestHandler._sse_write_frames(h, [("assistant.done", {})]))


if __name__ == "__main__":
    unittest.main()
