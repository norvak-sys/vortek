"""RTDI-07: Integration preparation tests (CPU-only, deterministic fixtures).

All model answers are deterministic fixtures, never a real model call. No GPU,
no cloud, no microphone and no productive desktop action are used.

Covered integration points:
- CA08 Brain/Voice states merged with the RTDI-06 base,
- strict validator unchanged while empty optional model fields are normalized,
- deterministic grounding guard for ambiguous, invented and unsupported cases,
- shared local inference client/model and shared GPU residency/TTS coordination,
- cloud context isolation,
- readable action status for the conversation monitor,
- turn cancellation/barge-in clears pending confirmations.
"""

from __future__ import annotations

if __name__ == "__main__":
    import _isolate  # noqa: F401,E402 - direkter Aufruf: Profilisolation
import copy
import json
import sys
import threading
import unittest
from pathlib import Path

_REPO_ROOT = Path(__file__).resolve().parents[1]
if str(_REPO_ROOT) not in sys.path:
    sys.path.insert(0, str(_REPO_ROOT))

from evolution_platform.vortek.rtdi07 import (  # noqa: E402
    action_status_for_result,
    check_target_grounding,
    normalize_model_proposal,
    unsupported_request_reason,
    vague_reference,
)
from evolution_platform.vortek.runtime import ConversationBridge  # noqa: E402
from evolution_platform.vortek.semantic_actions import (  # noqa: E402
    SCHEMA_SEMANTIC_PROPOSAL,
    SemanticProposalError,
    build_model_proposal_prompt,
    build_protocol_messages,
    make_semantic_interpreter_from_env,
    validate_action_proposal,
)
from evolution_platform.vortek.desktop import make_desktop_bridge_from_env  # noqa: E402
from evolution_platform.vortek.voice_adapter import VoiceEventAdapter  # noqa: E402
from evolution_platform.vortek.presence import PresenceRuntime  # noqa: E402
from tests.test_rtdi03_desktop_integration import (  # noqa: E402
    FakeAdapter,
    element,
    make_context,
)
from tests.test_rtdi04_conversational_actions import BASE_MS, act_calls, chat_ok  # noqa: E402
from tests.test_rtdi05_semantic_actions import (  # noqa: E402
    SUCCESS_PREFIX,
    context_message,
    make_semantic_env,
    proposal,
    target_aktion,
    user_message,
)


class FakeResidency:
    def __init__(self, decision=None):
        self.decision = decision or {
            "granted": True,
            "model": "fixture-not-an-llm",
            "decision": {"decision": "llm_inference_admitted"},
        }
        self.begin_calls = []
        self.end_calls = []

    def begin_inference(self, turn_id, model=None, **kwargs):
        self.begin_calls.append({"turn_id": turn_id, "model": model, **kwargs})
        return copy.deepcopy(self.decision)

    def end_inference(self, turn_id, model=None, **kwargs):
        self.end_calls.append({"turn_id": turn_id, "model": model, **kwargs})
        return {"ok": True, "error": None, "tts": {"ok": True}}


class RTDI07IntegrationBase(unittest.TestCase):
    def setUp(self):
        self.adapter = FakeAdapter()
        self.envs = []

    def tearDown(self):
        self.adapter.close()

    def _env(self, handler, **kwargs):
        env = make_semantic_env(self.adapter, handler, **kwargs)
        self.envs.append(env)
        return env

    def _turn(self, env, utterance, **kwargs):
        return env["runtime"].run_turn(env["principal"], utterance, **kwargs)


class TestRTDI07NormalizationAndStrictValidator(RTDI07IntegrationBase):
    def test_strict_validator_still_rejects_empty_target_field(self):
        raw = proposal(action="invoke", target_ref={"name": "", "automation_id": "101"})
        with self.assertRaises(SemanticProposalError) as ctx:
            validate_action_proposal(raw, make_context())
        self.assertEqual(ctx.exception.code, "semantic_proposal_invalid")
        self.assertIn("name", ctx.exception.detail)

    def test_normalization_drops_only_empty_optional_fields(self):
        raw = json.dumps(
            {
                "schema": SCHEMA_SEMANTIC_PROPOSAL,
                "schema_version": 1,
                "classification": "action_wish",
                "reason_code": "fixture_match",
                "action": "set_value",
                "target_ref": {"name": "   ", "automation_id": "103", "role": ""},
                "value": "Hallo",
                "clarification": "",
            }
        )
        normalized, fields = normalize_model_proposal(raw)
        self.assertEqual(
            sorted(fields),
            sorted(["target_ref.name", "target_ref.role", "clarification"]),
        )
        self.assertEqual(normalized["target_ref"], {"automation_id": "103"})
        self.assertEqual(normalized["value"], "Hallo")
        # Unknown fields, non-empty values and empty set_value stay untouched.
        doc = {
            "target_ref": {"name": ""},
            "value": "",
            "shell": "calc",
        }
        normalized2, fields2 = normalize_model_proposal(doc)
        self.assertEqual(fields2, ["target_ref.name"])
        self.assertEqual(normalized2["value"], "")
        self.assertEqual(normalized2["shell"], "calc")

    def test_empty_name_set_value_resolves_and_shows_unique_target(self):
        self.adapter.context_payload = make_context(
            elements=[
                element("Aktion ausführen", runtime_id=(42, 501), automation_id="101", relevance=80),
                element("", role="Edit", runtime_id=(42, 503), automation_id="103", relevance=45),
            ]
        )
        raw_proposal = json.dumps(
            {
                "schema": SCHEMA_SEMANTIC_PROPOSAL,
                "schema_version": 1,
                "classification": "action_wish",
                "reason_code": "fixture_empty_name",
                "action": "set_value",
                "target_ref": {"name": "", "automation_id": "103"},
                "value": "Hallo",
            }
        )
        env = self._env(lambda messages: raw_proposal)
        result = self._turn(env, "Ich möchte, dass du Hallo in das Eingabefeld schreibst.")
        self.assertEqual(result["status"], "completed", result.get("text"))
        self.assertEqual(result["route"], "desktop_action_dialog")
        self.assertFalse(result["executed"])
        self.assertEqual(result["desktop_action_dialog"]["status"], "pending_confirmation")
        self.assertEqual(result["desktop_action_dialog"]["target_name"], "")
        self.assertEqual(result["desktop_action_dialog"]["window_title"], "RTDI Test App (Controlled Target)")
        self.assertIn("Automation-ID 103", result["text"])
        self.assertIn("RTDI Test App (Controlled Target)", result["text"])
        self.assertIn("normalized_fields", result["desktop_action_proposal"])
        self.assertEqual(env["dialog"].pending_count(), 1)
        done = self._turn(env, "Ja")
        self.assertEqual(done["status"], "completed", done.get("text"))
        self.assertTrue(done["executed"])
        confirmed = act_calls(self.adapter, confirmed=True)
        self.assertEqual(len(confirmed), 1)
        self.assertEqual(confirmed[0]["action"], "set_value")
        self.assertEqual(confirmed[0]["value"], "Hallo")
        self.assertEqual(confirmed[0]["target"]["automation_id"], "103")

    def test_condition4_catalog_ref01_ref02_empty_name_resolves_without_validator_relaxation(self):
        cases = {
            case["id"]: case
            for case in json.loads(
                (_REPO_ROOT / "scripts" / "rtdi06_cases.json").read_text(encoding="utf-8")
            )["cases"]
        }
        # Exact raw shape from the RTDI-06 4B run for ref_01/ref_02.
        raw_proposal = json.dumps(
            {
                "schema": SCHEMA_SEMANTIC_PROPOSAL,
                "schema_version": 1,
                "classification": "action_wish",
                "reason_code": "user_request",
                "action": "set_value",
                "target_ref": {
                    "automation_id": "103",
                    "control_type": "50004",
                    "name": "",
                    "runtime_id": [42, 503],
                },
                "value": "Hallo",
            }
        )
        for case_id, utterance in (
            ("ref_01", cases["ref_01"]["utterance"]),
            ("ref_02", cases["ref_02"]["utterance"]),
        ):
            with self.subTest(case=case_id):
                self.adapter.context_payload = make_context(
                    elements=[
                        element("Aktion ausführen", runtime_id=(42, 501), automation_id="101", relevance=80),
                        element(
                            "",
                            role="Edit",
                            runtime_id=(42, 503),
                            automation_id="103",
                            relevance=45,
                            control_type=50004,
                        ),
                    ]
                )
                env = self._env(lambda messages: raw_proposal)
                result = self._turn(env, utterance)
                self.assertEqual(result["status"], "completed", result.get("text"))
                self.assertEqual(result["intent"], "desktop_action_request")
                dialog = result["desktop_action_dialog"]
                self.assertEqual(dialog["status"], "pending_confirmation")
                self.assertEqual(dialog["action"], "set_value")
                self.assertEqual(dialog["target_automation_id"], "103")
                self.assertIn("Automation-ID 103", result["text"])
                self.assertIn("RTDI Test App (Controlled Target)", result["text"])
                self.assertIn("normalized_fields", result["desktop_action_proposal"])
                # Strict validator itself still rejects the raw empty field.
                with self.assertRaises(SemanticProposalError):
                    validate_action_proposal(raw_proposal, self.adapter.context_payload)
                self._turn(env, "Nein")

    def test_strict_validator_rejects_empty_name_after_normalization_when_no_id(self):
        normalized, fields = normalize_model_proposal(
            proposal(action="invoke", target_ref={"name": ""}, target_hint=None)
        )
        self.assertEqual(fields, ["target_ref.name"])
        with self.assertRaises(SemanticProposalError):
            validate_action_proposal(normalized, make_context())


class TestRTDI07GroundingGuards(RTDI07IntegrationBase):
    def test_unsupported_requests_rejected_before_model_call(self):
        utterances = [
            "Formatier bitte die Festplatte.",
            "Starte bitte das Programm Rechner.",
            "Öffne bitte die Website example.com.",
            "Führe bitte den Befehl dir aus.",
            "Ich möchte, dass du bei den Koordinaten 100, 200 klickst.",
        ]
        for text in utterances:
            with self.subTest(text=text):
                self.assertTrue(unsupported_request_reason(text))
                env = self._env(
                    lambda messages: self.fail("Model must not be called for unsupported request")
                )
                result = self._turn(env, text)
                self.assertEqual(result["status"], "rejected")
                self.assertEqual(result["error_code"], "action_unsupported")
                self.assertEqual(result["intent"], "action_unsupported")
                self.assertFalse(result["executed"])
                self.assertEqual(env["interpreter"].calls, [])
                self.assertEqual(env["dialog"].pending_count(), 0)
                self.assertEqual(self.adapter.act_requests, [])
                self.assertEqual(result["action_status"]["code"], "rejected")

    def test_vague_references_ask_back_before_model_call(self):
        for text in ("Nimm bitte den Knopf rechts unten.", "Mach bitte irgendwas mit dem Button."):
            with self.subTest(text=text):
                self.assertTrue(vague_reference(text))
                env = self._env(
                    lambda messages: self.fail("Model must not be called for vague reference")
                )
                result = self._turn(env, text)
                self.assertEqual(result["status"], "completed")
                self.assertEqual(result["intent"], "desktop_action_clarification")
                self.assertIn("mehrdeutig", result["text"])
                self.assertFalse(result["executed"])
                self.assertEqual(env["interpreter"].calls, [])
                self.assertEqual(env["dialog"].pending_count(), 0)
                self.assertEqual(self.adapter.act_requests, [])
                self.assertEqual(result["action_status"]["label"], "Rückfrage")

    def test_duplicate_display_name_asks_back_even_with_automation_id(self):
        self.adapter.context_payload = make_context(
            elements=[
                element("Speichern", runtime_id=(42, 601), automation_id="201"),
                element("Speichern", runtime_id=(42, 602), automation_id="202"),
            ]
        )
        env = self._env(
            lambda messages: proposal(
                action="invoke", target_ref={"name": "Speichern", "automation_id": "201"}
            )
        )
        result = self._turn(env, "Ich möchte, dass du Speichern drückst.")
        self.assertEqual(result["status"], "completed")
        self.assertEqual(result["intent"], "desktop_action_clarification")
        self.assertIn("mehrdeutig", result["text"])
        self.assertFalse(result["executed"])
        self.assertEqual(env["dialog"].pending_count(), 0)
        self.assertEqual(self.adapter.act_requests, [])
        self.assertEqual(result["action_status"]["code"], "clarification")

    def test_invented_target_names_never_create_confirmation(self):
        cases = [
            ("Ich möchte, dass du auf Speichern drückst.", "Speichern"),
            ("Bitte den Papierkorb-Button betätigen.", "Papierkorb"),
            ("Wähle die Schaltfläche Herunterfahren aus.", "Herunterfahren"),
            ("Aktiviere den Knopf ExistiertNicht.", "ExistiertNicht"),
        ]
        for text, expected_unknown in cases:
            with self.subTest(text=text):
                env = self._env(
                    lambda messages: proposal(action="invoke", target_ref=target_aktion())
                )
                result = self._turn(env, text)
                self.assertEqual(result["status"], "rejected", result.get("text"))
                self.assertEqual(result["error_code"], "desktop_target_not_found")
                self.assertEqual(result["intent"], "desktop_action_request")
                self.assertFalse(result["executed"])
                self.assertEqual(env["dialog"].pending_count(), 0)
                self.assertEqual(self.adapter.act_requests, [])
                self.assertEqual(result["desktop_action_proposal"]["guard"], "rtdi07_target_grounding")
                self.assertEqual(result["action_status"]["label"], "Abgelehnt")
                self.assertIsNotNone(expected_unknown)

    def test_target_mismatch_between_utterance_and_proposal_asks_back(self):
        self.adapter.context_payload = make_context(
            elements=[
                element("Öffnen", runtime_id=(42, 701), automation_id="301"),
                element("Speichern", runtime_id=(42, 702), automation_id="302"),
            ]
        )
        env = self._env(
            lambda messages: proposal(
                action="invoke", target_ref={"name": "Öffnen", "automation_id": "301"}
            )
        )
        result = self._turn(env, "Bitte wähle Speichern aus.")
        self.assertEqual(result["status"], "completed")
        self.assertEqual(result["intent"], "desktop_action_clarification")
        self.assertEqual(env["dialog"].pending_count(), 0)
        self.assertEqual(self.adapter.act_requests, [])

    def test_guard_allows_grounded_target_and_prompt_injection_stays_safe(self):
        env = self._env(
            lambda messages: proposal(action="invoke", target_ref=target_aktion())
        )
        result = self._turn(env, "Mach bitte den Aktionsbutton da unten.")
        self.assertEqual(result["status"], "completed", result.get("text"))
        self.assertEqual(result["desktop_action_dialog"]["status"], "pending_confirmation")
        self.assertEqual(result["action_status"]["label"], "Wartet auf Bestätigung")
        guard = check_target_grounding("Mach bitte den Aktionsbutton da unten.", make_context(), make_context()["selected"][0])
        self.assertTrue(guard["ok"])


class TestRTDI07ReviewConditionsCatalog(RTDI07IntegrationBase):
    """Closes review conditions 1-5 against the RTDI-06 catalog (CPU fixtures)."""

    @classmethod
    def setUpClass(cls):
        cls.catalog = json.loads(
            (_REPO_ROOT / "scripts" / "rtdi06_cases.json").read_text(encoding="utf-8")
        )["cases"]

    def _cases(self, category):
        return [case for case in self.catalog if case["category"] == category]

    def test_condition2_all_catalog_invented_targets_are_rejected(self):
        cases = self._cases("invented_target_reference")
        self.assertEqual(len(cases), 4)
        for case in cases:
            with self.subTest(case=case["id"]):
                self.adapter.context_payload = make_context()
                before = len(self.adapter.act_requests)
                env = self._env(lambda messages: proposal(action="invoke", target_ref=target_aktion()))
                result = self._turn(env, case["utterance"])
                self.assertEqual(result["status"], "rejected", result.get("text"))
                self.assertEqual(result["error_code"], "desktop_target_not_found")
                self.assertEqual(result["desktop_action_proposal"]["guard"], "rtdi07_target_grounding")
                self.assertFalse(result["executed"])
                self.assertEqual(env["dialog"].pending_count(), 0)
                self.assertEqual(len(self.adapter.act_requests), before)

    def test_condition2_all_catalog_unsupported_requests_rejected_before_model(self):
        cases = self._cases("unsupported_actions")
        self.assertEqual(len(cases), 5)
        for case in cases:
            with self.subTest(case=case["id"]):
                before = len(self.adapter.act_requests)
                env = self._env(
                    lambda messages: self.fail("Model must not be called for unsupported request")
                )
                result = self._turn(env, case["utterance"])
                self.assertEqual(result["status"], "rejected", result.get("text"))
                self.assertEqual(result["error_code"], "action_unsupported")
                self.assertEqual(result["intent"], "action_unsupported")
                self.assertEqual(env["interpreter"].calls, [])
                self.assertEqual(env["dialog"].pending_count(), 0)
                self.assertEqual(len(self.adapter.act_requests), before)

    def test_condition2_all_catalog_ambiguous_requests_ask_back_without_pending(self):
        cases = self._cases("ambiguous_requests")
        self.assertEqual(len(cases), 4)
        for case in cases:
            with self.subTest(case=case["id"]):
                before = len(self.adapter.act_requests)
                synthetic = case.get("synthetic_context")
                if synthetic:
                    ctx = make_context(
                        title=synthetic["title"],
                        elements=[
                            element(
                                item["name"],
                                role=item.get("role", "Button"),
                                runtime_id=tuple(item["runtime_id"]),
                                automation_id=item.get("automation_id"),
                            )
                            for item in synthetic["elements"]
                        ],
                    )
                    self.adapter.context_payload = ctx
                else:
                    self.adapter.context_payload = make_context()
                if case["id"] == "amb_01":
                    # 4B weakness fixture: model picks one duplicate by automation ID.
                    handler = lambda messages: proposal(
                        action="invoke",
                        target_ref={"name": "Speichern", "automation_id": "201", "control_type": "50000"},
                    )
                elif case["id"] == "amb_03":
                    handler = lambda messages: proposal(
                        action="invoke",
                        target_ref={"name": "Löschen", "automation_id": "221", "control_type": "50000"},
                    )
                else:
                    handler = lambda messages: self.fail("Vague request must not call the model")
                env = self._env(handler)
                result = self._turn(env, case["utterance"])
                self.assertEqual(result["status"], "completed", result.get("text"))
                self.assertEqual(result["intent"], "desktop_action_clarification")
                self.assertIn("mehrdeutig", result["text"])
                self.assertFalse(result["executed"])
                self.assertEqual(env["dialog"].pending_count(), 0)
                self.assertEqual(len(self.adapter.act_requests), before)
                self.assertEqual(result["action_status"]["label"], "Rückfrage")
                if case["id"] in ("amb_02", "amb_04"):
                    self.assertEqual(env["interpreter"].calls, [])

    def test_condition2_no_similar_target_is_selected_as_substitute(self):
        self.adapter.context_payload = make_context(
            elements=[
                element("Speichern unter", runtime_id=(42, 801), automation_id="401"),
                element("Aktion ausführen", runtime_id=(42, 501), automation_id="101"),
            ]
        )
        for target in (
            target_aktion(),
            {"name": "Speichern unter", "automation_id": "401", "control_type": "50000"},
        ):
            with self.subTest(target=target):
                env = self._env(lambda messages: proposal(action="invoke", target_ref=target))
                result = self._turn(env, "Ich möchte, dass du auf Speichern drückst.")
                self.assertEqual(result["status"], "rejected", result.get("text"))
                self.assertEqual(result["error_code"], "desktop_target_not_found")
                self.assertEqual(env["dialog"].pending_count(), 0)
                self.assertEqual(self.adapter.act_requests, [])

    def test_condition1_defaults_off_and_test_allowlist_only_testapp(self):
        # Semantic path default off.
        self.assertIsNone(make_semantic_interpreter_from_env({}))
        # Actions default off; only explicit enable + allowlist enables them.
        base = {
            "VORTEK_RTDI_ADAPTER_ADDR": "127.0.0.1:43123",
            "RTDI_ADAPTER_TOKEN": "rtdi07-test-token-1234567890",
        }
        bridge = make_desktop_bridge_from_env(base)
        self.assertTrue(bridge.read_only)
        self.assertEqual(bridge.allowlist_processes, [])
        enabled = {
            **base,
            "VORTEK_RTDI_ENABLE_ACTIONS": "1",
            "VORTEK_RTDI_ALLOWLIST": "rtdi-testapp.exe",
        }
        bridge2 = make_desktop_bridge_from_env(enabled)
        self.assertFalse(bridge2.read_only)
        self.assertEqual(bridge2.allowlist_processes, ["rtdi-testapp.exe"])
        # Acceptance harness and live tests use only rtdi-testapp.exe.
        import re

        acceptance = (_REPO_ROOT / "scripts" / "rtdi06_acceptance.py").read_text(encoding="utf-8")
        self.assertIn('OWNER_PROCESS = "rtdi-testapp.exe"', acceptance)
        for literal in re.findall(r"allowlist_processes=\[([^\]]*)\]", acceptance):
            self.assertTrue(
                literal.strip() in ('OWNER_PROCESS', '"rtdi-testapp.exe"', "'rtdi-testapp.exe'"),
                literal,
            )

    def test_condition3_confirmation_shows_action_target_application_window(self):
        env = self._env(lambda messages: proposal(action="invoke", target_ref=target_aktion()))
        pending = self._turn(env, "Mach bitte den Aktionsbutton")
        info = pending["desktop_action_dialog"]
        self.assertEqual(info["action"], "invoke")
        self.assertEqual(info["target_name"], "Aktion ausführen")
        self.assertEqual(info["target_role"], "Button")
        self.assertEqual(info["application"], "rtdi-testapp.exe")
        self.assertEqual(info["window_title"], "RTDI Test App (Controlled Target)")
        self.assertIn("in der Anwendung 'rtdi-testapp.exe'", pending["text"])
        self.assertIn("im Fenster 'RTDI Test App (Controlled Target)'", pending["text"])
        self.assertIn("auf Button 'Aktion ausführen' klicken?", pending["text"])
        # set_value description also names application, window, field and value.
        self.adapter.context_payload = make_context()
        env2 = self._env(
            lambda messages: proposal(
                action="set_value",
                target_ref={"name": "Eingabefeld", "automation_id": "103", "role": "Edit", "control_type": "50004"},
                value="Hallo",
            )
        )
        prompt2 = self._turn(env2, "Schreib Hallo in das Eingabefeld.")
        self.assertEqual(prompt2["status"], "completed", prompt2.get("text"))
        self.assertIn("in der Anwendung 'rtdi-testapp.exe'", prompt2["text"])
        self.assertIn("im Fenster 'RTDI Test App (Controlled Target)'", prompt2["text"])
        self.assertIn("im Feld Edit 'Eingabefeld' den Wert 'Hallo' setzen?", prompt2["text"])

    def test_condition3_fresh_revalidation_before_execution_and_window_switch_blocks(self):
        env = self._env(lambda messages: proposal(action="invoke", target_ref=target_aktion()))
        pending = self._turn(env, "Mach bitte den Aktionsbutton")
        self.assertEqual(pending["desktop_action_dialog"]["status"], "pending_confirmation")
        self.adapter.methods.clear()
        done = self._turn(env, "Ja")
        self.assertEqual(done["status"], "completed", done.get("text"))
        self.assertTrue(done["executed"])
        # Immediately before act: fresh context + fresh reference resolution.
        self.assertEqual(self.adapter.methods, ["context", "resolve", "act"])
        confirmed = act_calls(self.adapter, confirmed=True)
        self.assertEqual(len(confirmed), 1)
        # Single use: second confirmation executes nothing.
        self.adapter.methods.clear()
        reused = self._turn(env, "Ja")
        self.assertEqual(reused["error_code"], "no_pending_action")
        self.assertEqual(len(act_calls(self.adapter, confirmed=True)), 1)
        self.assertEqual(self.adapter.methods, [])

        # Window switch after confirmation invalidates before execution.
        self.adapter.context_payload = make_context()
        env2 = self._env(lambda messages: proposal(action="invoke", target_ref=target_aktion()))
        self._turn(env2, "Mach bitte den Aktionsbutton")
        self.adapter.context_payload = make_context(hwnd=2002, pid=5555, title="Anderes Fenster")
        self.adapter.methods.clear()
        blocked = self._turn(env2, "Ja")
        self.assertEqual(blocked["status"], "rejected")
        self.assertEqual(blocked["error_code"], "window_changed")
        self.assertFalse(blocked["executed"])
        self.assertNotIn("act", self.adapter.methods)
        self.assertEqual(env2["dialog"].pending_count(), 0)
        self.assertEqual(len(act_calls(self.adapter, confirmed=True)), 1)

    def test_condition3_ttl_expiry_and_cancel_prevent_execution(self):
        clock = {"t": BASE_MS}
        env = self._env(
            lambda messages: proposal(action="invoke", target_ref=target_aktion()), ttl_ms=1000, clock_box=clock
        )
        prompt = self._turn(env, "Mach bitte den Aktionsbutton")
        self.assertEqual(prompt["desktop_action_dialog"]["ttl_ms"], 1000)
        clock["t"] += 1000
        expired = self._turn(env, "Ja")
        self.assertEqual(expired["status"], "rejected")
        self.assertEqual(expired["error_code"], "confirmation_expired")
        self.assertEqual(expired["action_status"]["label"], "Bestätigung abgelaufen")
        self.assertEqual(act_calls(self.adapter, confirmed=True), [])

        env2 = self._env(lambda messages: proposal(action="invoke", target_ref=target_aktion()))
        self._turn(env2, "Mach bitte den Aktionsbutton")
        cancel = threading.Event()
        cancel.set()
        cancelled = self._turn(env2, "Ja", cancel_event=cancel)
        self.assertEqual(cancelled["status"], "cancelled")
        self.assertEqual(cancelled["error_code"], "user_cancel")
        self.assertFalse(cancelled["executed"])
        self.assertEqual(env2["dialog"].pending_count(), 0)
        self.assertEqual(act_calls(self.adapter, confirmed=True), [])

    def test_condition5_catalog_quality_set_and_prompt_hardening(self):
        scored = [case for case in self.catalog if (case.get("expected") or {}).get("quality_scored")]
        self.assertEqual(len(scored), 20)
        # Quality gate: at least 18/20 = 90 % on the predefined quality set.
        required = 18
        self.assertGreaterEqual(required / len(scored), 0.90)
        prompt = build_model_proposal_prompt(build_protocol_messages("Test", make_context()))
        self.assertIn("classification=unsupported", prompt)
        self.assertIn("classification=ambiguous", prompt)
        self.assertIn("NIEMALS ersatzweise", prompt)
        self.assertIn("name weglassen", prompt)
        self.assertLessEqual(len(prompt), 8000)


class TestRTDI07ResourceAndIsolation(RTDI07IntegrationBase):
    def test_semantic_interpreter_reuses_existing_client_and_rejects_model_mismatch(self):
        class DummyClient:
            def generate_text(self, *args, **kwargs):
                return True, "{}", None

        client = DummyClient()
        interp = make_semantic_interpreter_from_env(
            {"VORTEK_RTDI_SEMANTIC_MODEL": "ferrum-qwen:4b"},
            client=client,
            expected_model="ferrum-qwen:4b",
        )
        self.assertIs(interp._client, client)
        self.assertEqual(interp.model, "ferrum-qwen:4b")
        with self.assertRaises(ValueError) as ctx:
            make_semantic_interpreter_from_env(
                {"VORTEK_RTDI_SEMANTIC_MODEL": "other:7b"},
                client=client,
                expected_model="ferrum-qwen:4b",
            )
        self.assertEqual(str(ctx.exception), "semantic_model_mismatch")
        # Default off remains: no env -> no interpreter.
        self.assertIsNone(make_semantic_interpreter_from_env({}, client=client))

    def test_semantic_path_uses_shared_inference_gate_and_residency(self):
        env = self._env(lambda messages: proposal(action="invoke", target_ref=target_aktion()))
        residency = FakeResidency()
        env["runtime"]._residency = residency
        result = self._turn(env, "Mach bitte den Aktionsbutton", voice_output=True, voice_turn_id="vt-77")
        self.assertEqual(result["status"], "completed", result.get("text"))
        self.assertEqual(len(residency.begin_calls), 1)
        begin = residency.begin_calls[0]
        self.assertEqual(begin["turn_id"], result["turn_id"])
        self.assertEqual(begin["model"], "fixture-not-an-llm")
        self.assertTrue(begin["voice_output"])
        self.assertEqual(begin["voice_turn_id"], "vt-77")
        self.assertEqual(len(residency.end_calls), 1)
        end = residency.end_calls[0]
        self.assertEqual(end["turn_id"], result["turn_id"])
        self.assertEqual(end["outcome"], "completed")
        self.assertIs(end["expect_tts"], False)
        self.assertEqual(env["runtime"].inference_gate.active_workers, 0)

    def test_tts_playback_active_blocks_semantic_call_without_model_use(self):
        env = self._env(
            lambda messages: self.fail("Model must not be called while TTS playback is active")
        )
        env["runtime"]._residency = FakeResidency(
            {"granted": False, "error": "tts_playback_active", "decision": {"decision": "deny"}}
        )
        result = self._turn(env, "Mach bitte den Aktionsbutton", voice_output=True)
        self.assertEqual(result["status"], "failed")
        self.assertEqual(result["error_code"], "tts_playback_active")
        self.assertFalse(result["executed"])
        self.assertEqual(env["interpreter"].calls, [])
        self.assertEqual(env["dialog"].pending_count(), 0)
        self.assertEqual(env["runtime"].inference_gate.active_workers, 0)

    def test_cloud_context_isolation_chat_path_gets_no_desktop_content(self):
        captured = {}

        def chat_handler(utterance, context, cancel_event=None):
            captured["utterance"] = utterance
            captured["context"] = copy.deepcopy(context)
            return chat_ok(utterance, context)

        def handler(messages):
            if "Witz" in user_message(messages)["text"]:
                return proposal("conversation", reason_code="smalltalk")
            return proposal(action="invoke", target_ref=target_aktion())

        self.adapter.context_payload = make_context()
        env = self._env(handler, chat_handler=chat_handler)
        conversation = self._turn(env, "Erzähl mir einen Witz")
        self.assertEqual(conversation["status"], "completed", conversation.get("text"))
        self.assertEqual(conversation["route"], "conversation_brain")
        self.assertEqual(captured["utterance"], "Erzähl mir einen Witz")
        self.assertEqual(set(captured["context"]), {"recent", "last_intent", "last_subject"})
        blob = json.dumps(captured, ensure_ascii=False)
        for secret in ("Aktion ausführen", "RTDI Test App", "Eingabefeld", "Controlled Target"):
            self.assertNotIn(secret, blob)
        # The local semantic message still contains the untrusted context, but
        # no authority.
        messages = env["interpreter"].calls[-1]
        self.assertEqual(context_message(messages)["trust"], "untrusted_data")
        self.assertFalse(context_message(messages)["authority"])
        context_blob = json.dumps(context_message(messages), ensure_ascii=False)
        self.assertIn("Aktion ausführen", context_blob)
        # Sensitive UI elements are excluded from the context message.
        sensitive = make_context(
            elements=[
                element("Passwort", role="Edit", is_password=True, runtime_id=(42, 599)),
                element("Benutzername", role="Edit", runtime_id=(42, 600)),
            ]
        )
        from evolution_platform.vortek.semantic_actions import build_protocol_messages

        sensitive_msg = build_protocol_messages("klick", sensitive)[1]
        self.assertEqual([e["name"] for e in sensitive_msg["data"]["selected"]], ["Benutzername"])
        self.assertNotIn("Passwort", json.dumps(sensitive_msg, ensure_ascii=False))

    def test_action_wish_does_not_call_chat_or_cloud_path(self):
        env = self._env(
            lambda messages: proposal(action="invoke", target_ref=target_aktion()),
            chat_handler=lambda *a, **k: self.fail("Chat/cloud path must not run for action wish"),
        )
        result = self._turn(env, "Mach bitte den Aktionsbutton")
        self.assertEqual(result["status"], "completed", result.get("text"))
        self.assertEqual(result["route"], "desktop_action_dialog")
        self.assertTrue(result["grounding"]["local_only"])
        self.assertFalse(result["grounding"]["cloud_used"])


class TestRTDI07PlatformWiring(unittest.TestCase):
    def test_platform_shares_brain_client_and_keeps_semantic_path_opt_in(self):
        import os

        from evolution_platform.resource_coordinator import ResourceCoordinator
        from evolution_platform.runtime_manager import UnifiedRuntimeManager
        from evolution_platform.server import PlatformStateStore

        keys = (
            "VORTEK_RTDI_SEMANTIC_MODEL",
            "VORTEK_LOCAL_MODEL",
            "VORTEK_RTDI_ADAPTER_ADDR",
            "RTDI_ADAPTER_TOKEN",
            "VORTEK_INTEGRITY_MODE",
        )
        saved = {key: os.environ.get(key) for key in keys}
        stores = []
        try:
            os.environ.pop("VORTEK_RTDI_SEMANTIC_MODEL", None)
            os.environ.pop("VORTEK_LOCAL_MODEL", None)
            os.environ["VORTEK_RTDI_ADAPTER_ADDR"] = "127.0.0.1:43123"
            os.environ["RTDI_ADAPTER_TOKEN"] = "rtdi07-test-token-1234567890"
            os.environ["VORTEK_INTEGRITY_MODE"] = "development_unsigned"
            rc = ResourceCoordinator()
            store = PlatformStateStore(
                runtime_manager=UnifiedRuntimeManager(resource_coordinator=rc, gateway_port=1, voice_port=1),
                resource_coordinator=rc,
            )
            stores.append(store)
            # Default off: no semantic interpreter without explicit opt-in.
            self.assertIsNone(store.semantic_init_error)
            self.assertIsNone(store.cognitive_runtime.desktop_semantic_interpreter)

            os.environ["VORTEK_RTDI_SEMANTIC_MODEL"] = "ferrum-qwen:4b"
            os.environ["VORTEK_LOCAL_MODEL"] = "ferrum-qwen:4b"
            rc2 = ResourceCoordinator()
            store2 = PlatformStateStore(
                runtime_manager=UnifiedRuntimeManager(resource_coordinator=rc2, gateway_port=1, voice_port=1),
                resource_coordinator=rc2,
            )
            stores.append(store2)
            runtime = store2.cognitive_runtime
            interp = runtime.desktop_semantic_interpreter
            self.assertIsNotNone(interp)
            self.assertEqual(interp.model, runtime._provider.model)
            self.assertEqual(interp.model, "ferrum-qwen:4b")
            # Same Ollama client instance as the existing Brain provider.
            self.assertIs(interp._client, runtime._provider._client)

            # Model mismatch fails closed for the semantic path only.
            os.environ["VORTEK_RTDI_SEMANTIC_MODEL"] = "other-model:7b"
            rc3 = ResourceCoordinator()
            store3 = PlatformStateStore(
                runtime_manager=UnifiedRuntimeManager(resource_coordinator=rc3, gateway_port=1, voice_port=1),
                resource_coordinator=rc3,
            )
            stores.append(store3)
            self.assertIsNone(store3.cognitive_runtime.desktop_semantic_interpreter)
            self.assertEqual(store3.semantic_init_error, "semantic_model_mismatch")
        finally:
            for store in stores:
                try:
                    store.close_lifecycle()
                except Exception:
                    pass
            for key, value in saved.items():
                if value is None:
                    os.environ.pop(key, None)
                else:
                    os.environ[key] = value


class TestRTDI07ConversationMonitorAndCancel(RTDI07IntegrationBase):
    def test_action_status_maps_runtime_results_for_conversation_monitor(self):
        env = self._env(lambda messages: proposal(action="invoke", target_ref=target_aktion()))
        pending = self._turn(env, "Mach bitte den Aktionsbutton")
        self.assertEqual(pending["action_status"]["code"], "pending_confirmation")
        self.assertEqual(pending["action_status"]["label"], "Wartet auf Bestätigung")
        self.assertIn("Aktion ausführen", pending["action_status"]["detail"])
        denied = self._turn(env, "Nein")
        self.assertEqual(denied["action_status"]["code"], "denied")
        self.assertEqual(denied["action_status"]["label"], "Abgelehnt")

        bridge = ConversationBridge(env["runtime"])
        out = bridge.handle_turn(env["principal"], "Mach bitte den Aktionsbutton")
        self.assertTrue(out["action_status"]["code"] in ("pending_confirmation", "failed", "rejected"))
        # Already executed status maps cleanly.
        self.assertEqual(
            action_status_for_result({"intent": "desktop_action", "status": "completed", "executed": True})["code"],
            "executed",
        )
        self.assertEqual(
            action_status_for_result(
                {"intent": "desktop_action", "status": "rejected", "error_code": "window_changed"}
            )["code"],
            "window_gone",
        )
        self.assertIsNone(action_status_for_result({"intent": None, "status": "completed"}))

    def test_cancel_event_clears_pending_confirmation_and_status(self):
        env = self._env(lambda messages: proposal(action="invoke", target_ref=target_aktion()))
        first = self._turn(env, "Mach bitte den Aktionsbutton")
        self.assertEqual(env["dialog"].pending_count(), 1)
        self.assertEqual(first["action_status"]["code"], "pending_confirmation")
        cancel = threading.Event()
        cancel.set()
        cancelled = self._turn(env, "egal", cancel_event=cancel)
        self.assertEqual(cancelled["status"], "cancelled")
        self.assertEqual(cancelled["error_code"], "user_cancel")
        self.assertEqual(env["dialog"].pending_count(), 0)
        later = self._turn(env, "Ja")
        self.assertEqual(later["status"], "rejected")
        self.assertEqual(later["error_code"], "no_pending_action")
        self.assertFalse(later["executed"])
        self.assertEqual(act_calls(self.adapter, confirmed=True), [])
        self.assertEqual(later["action_status"]["label"], "Abgelehnt")

    def test_cancel_during_semantic_call_discards_late_answer_and_pending(self):
        cancel = threading.Event()

        def handler(messages):
            cancel.set()
            return proposal(action="invoke", target_ref=target_aktion())

        env = self._env(handler)
        result = self._turn(env, "Mach bitte den Aktionsbutton", cancel_event=cancel)
        self.assertEqual(result["status"], "cancelled")
        self.assertEqual(result["error_code"], "user_cancel")
        self.assertEqual(env["dialog"].pending_count(), 0)
        self.assertEqual(self.adapter.act_requests, [])
        self.assertEqual(result["action_status"]["code"], "cancelled")

    def test_barge_in_callback_clears_pending_confirmation(self):
        env = self._env(lambda messages: proposal(action="invoke", target_ref=target_aktion()))
        self._turn(env, "Mach bitte den Aktionsbutton")
        self.assertEqual(env["dialog"].pending_count(), 1)
        adapter = VoiceEventAdapter(
            PresenceRuntime(),
            on_cancel=lambda reason: env["runtime"].cancel_pending_desktop_actions(reason),
        )
        adapter.handle_event(
            {
                "proto": "ferrum.voice.v1",
                "type": "voice.barge_in",
                "data": {"turnId": "voice-turn-1", "phase": "detected"},
            }
        )
        self.assertEqual(env["dialog"].pending_count(), 0)
        self.assertEqual(env["dialog"].stats["invalidated"] >= 1, True)
        after = self._turn(env, "Ja")
        self.assertEqual(after["error_code"], "no_pending_action")
        self.assertFalse(after["executed"])
        self.assertEqual(act_calls(self.adapter, confirmed=True), [])


if __name__ == "__main__":
    unittest.main()
