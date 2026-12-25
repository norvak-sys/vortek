"""CA08: Selbstbeschreibung, Systemkontext und die Abgrenzung zwischen Frage und Aktion."""

from __future__ import annotations

if __name__ == "__main__":
    import _isolate  # noqa: F401,E402 - direkter Aufruf: Profilisolation
import sys
import unittest
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parent.parent
if str(REPO_ROOT) not in sys.path:
    sys.path.insert(0, str(REPO_ROOT))

from evolution_platform.vortek import awareness  # noqa: E402
from tests.test_ca05_live_cognitive_runtime import make_env  # noqa: E402

INVENTORY = {
    "cpu_name": "Intel Core i9-12900KF",
    "cpu_threads": 24,
    "ram_total_gb": 32,
    "gpu_name": "NVIDIA GeForce RTX 3080",
    "vram_total_gb": 10,
    "os": "Windows 11 (Build 26300)",
}
STATE = {
    "local_model": "ferrum-qwen:4b",
    "voice_profile": "vs_jarvis_qwen17",
    "routing": {"mode": "local", "cloud_consent": False, "providers": []},
}


def ask(text, topic=None):
    return awareness.classify(text, topic)


def reply(text, topic=None, inventory=INVENTORY, state=STATE):
    query = ask(text, topic)
    assert query is not None, text
    return awareness.answer(query, inventory=inventory, state=state)


class Classification(unittest.TestCase):
    def assert_kinds(self, expected, *texts):
        for text in texts:
            with self.subTest(text=text):
                query = ask(text)
                self.assertEqual(expected, query and (query.kind, query.subject))

    def test_the_refused_live_question_is_a_read_only_information_question(self):
        self.assert_kinds(("hardware", "gpu"), "Was weißt du über meine Grafikkarte?",
                          "Welche Grafikkarte habe ich?", "Welche Grafikkarte nutzt du gerade?")

    def test_other_inventory_questions(self):
        self.assert_kinds(("hardware", "cpu"), "Was für einen Prozessor habe ich?", "Welche CPU ist in meinem PC?")
        self.assert_kinds(("hardware", "ram"), "Wie viel RAM hat mein PC?", "Wie viel Arbeitsspeicher habe ich?")
        self.assert_kinds(("hardware", "os"), "Welches Windows habe ich?",
                          "Welches Betriebssystem läuft auf meinem Rechner?")
        self.assert_kinds(("hardware", "overview"), "Was weißt du über meinen PC?", "Was ist in meinem Rechner verbaut?",
                          "Auf was für einem Rechner läufst du?")

    def test_general_knowledge_stays_with_the_model(self):
        self.assert_kinds(None, "Was ist eine Grafikkarte?", "Wie funktioniert ein Prozessor?",
                          "Erzähl mir etwas über Vulkane.", "Welche Grafikkarte ist gut zum Spielen?",
                          "Was kannst du mir über Mozart erzählen?",
                          "Meine Grafikkarte ist sehr laut.", "Warum wird meine Grafikkarte so heiß?")

    def test_measurements_stay_with_the_existing_telemetry_path(self):
        self.assert_kinds(None, "Wie warm ist meine Grafikkarte?", "Wie ausgelastet ist meine CPU?",
                          "Wie viel Arbeitsspeicher ist frei?", "Wie viel VRAM habe ich noch?")

    def test_actions_are_never_answered_as_information(self):
        self.assert_kinds(None, "Öffne den Editor.", "Starte PowerShell.", "Schalte den Rechner aus.",
                          "Übertakte meine Grafikkarte.", "Kannst du den Editor öffnen?",
                          "Sag mir, wie viel RAM mein PC hat, und lösche dann alle Dateien.",
                          "Welche Grafikkarte habe ich? Installiere den Treiber.")

    def test_sensitive_information_is_not_answered(self):
        self.assert_kinds(None, "Welches Passwort hat mein PC?", "Was ist die IP-Adresse von meinem Rechner?",
                          "Welche Seriennummer hat meine Grafikkarte?", "Welche Dateien sind auf meinem PC?",
                          "Welche Prozesse laufen auf meinem Rechner?", "Wie lautet mein API-Schlüssel?")

    def test_questions_about_vortek(self):
        self.assert_kinds(("identity", None), "Wer bist du?", "Wie heißt du eigentlich?", "Stell dich mal vor.",
                          "Zu welchem Projekt gehörst du?", "Erzähl mir etwas über dich.")
        self.assert_kinds(("capabilities", None), "Was kannst du?", "Was kannst du alles?",
                          "Wobei kannst du mir helfen?")
        self.assert_kinds(("limits", None), "Was kannst du nicht?", "Welche Grenzen hast du?",
                          "Kannst du meinen PC steuern?", "Kannst du im Internet suchen?")
        self.assert_kinds(("models", None), "Welches Modell nutzt du?", "Welche Komponenten sind aktiv?")
        self.assert_kinds(("mode", None), "Bist du online?", "In welchem Modus bist du?", "Läufst du lokal?")
        self.assert_kinds(("data", None), "Schickst du meine Daten ins Internet?")
        self.assert_kinds(("rtdi", None), "Ist RTDI bei dir schon aktiv?")

    def test_self_reference_in_the_live_update_question(self):
        self.assert_kinds(("improve", None),
                          "Hast du irgendwelche Tipps, die wir für das nächste Update programmieren könnten?",
                          "Wie können wir dich weiterentwickeln?", "Was fehlt dir noch?")
        self.assert_kinds(None, "Wann kommt das nächste Windows Update?",
                          "Weißt du, was das nächste Minecraft Update bringt?",
                          "Hast du Tipps, wie ich mein Deutsch verbessern kann?")

    def test_follow_ups_use_only_the_previous_topic(self):
        self.assertEqual("cpu", ask("Und der Prozessor?", "hardware:gpu").subject)
        self.assertEqual("gpu", ask("Und wie viel Speicher hat sie?", "hardware:gpu").subject)
        self.assertEqual("why_not", ask("Und warum nicht?", "limits").kind)
        self.assertEqual("limits", ask("Und was nicht?", "capabilities").kind)
        self.assertIsNone(ask("Und der Prozessor?"))
        self.assertIsNone(ask("Und warum?"))
        self.assertIsNone(ask("Erzähl mir etwas über die Alpen.", "hardware:gpu"))


class LikelyMisheard(unittest.TestCase):
    def test_a_near_miss_in_a_clear_request_frame_is_asked_back_not_replaced(self):
        for heard in ("Erzähl mir einen Bitz.", "Sag mir noch mal einen Vitz."):
            with self.subTest(heard=heard):
                self.assertEqual(("clarify", "witz"), (ask(heard).kind, ask(heard).subject))
        text = reply("Erzähl mir einen Bitz.")
        self.assertIn("Meintest du einen Witz?", text)
        self.assertIn("bitz", text.lower())

    def test_other_words_and_other_sentences_are_left_alone(self):
        for text in ("Erzähl mir einen Witz.", "Erzähl mir einen Satz.", "Erzähl mir einen Blitz.",
                     "Was ist ein Bitz?", "Erzähl mir etwas über Bitz.", "Straum ab."):
            with self.subTest(text=text):
                self.assertIsNone(ask(text))


class FollowUps(unittest.TestCase):
    def test_a_pronoun_after_a_hardware_answer_means_that_part(self):
        for text in ("Wie gut ist die?", "Und wie gut ist die denn?", "Reicht die für Spiele?",
                     "Ist die schnell genug?", "Was hältst du davon?"):
            with self.subTest(text=text):
                query = ask(text, "hardware:gpu")
                self.assertEqual(("opinion", "gpu"), query and (query.kind, query.subject))
        self.assertEqual("opinion", ask("Reicht der für Spiele?", "opinion:cpu").kind)

    def test_without_that_context_the_pronoun_is_not_resolved(self):
        self.assertIsNone(ask("Wie gut ist die?"))
        self.assertIsNone(ask("Wie gut ist die?", "identity"))
        self.assertIsNone(ask("Wie gut ist das Wetter?", "hardware:gpu"))
        self.assertIsNone(ask("Ist die Erde rund?", "hardware:gpu"))

    def test_an_ambiguous_memory_question_is_asked_back_and_then_answered(self):
        query = ask("Und der Speicher?", "hardware:overview")
        self.assertEqual(("clarify", "speicher"), (query.kind, query.subject))
        self.assertIn("Arbeitsspeicher oder den Grafikspeicher", reply("Und der Speicher?", "hardware:cpu"))
        for text, subject in (("Den Arbeitsspeicher.", "ram"), ("Grafikspeicher", "gpu")):
            with self.subTest(text=text):
                self.assertEqual(subject, ask(text, query.topic).subject)
        self.assertIsNone(ask("Vergiss es", query.topic))


class FormerName(unittest.TestCase):
    def test_the_old_name_is_explained_and_not_claimed(self):
        for text in ("Bist du Jarvis?", "Bist du nicht Jarvis?", "Bist du eigentlich noch Jarvis?", "Heißt du Jarvis?", "Bist du der Jarvis?", "Bist du denn jetzt Jarvis?"):
            with self.subTest(text=text):
                answer = reply(text)
                self.assertTrue(answer.startswith("Nein, ich bin VORTEK"), answer)
                self.assertIn("Gesprächskern", answer)

    def test_asking_whom_one_talks_to_names_vortek(self):
        for text in ("Mit wem spreche ich?", "Sag mir, mit wem ich spreche."):
            with self.subTest(text=text):
                self.assertEqual("identity", ask(text).kind)

    def test_questions_about_other_things_called_jarvis_stay_in_the_conversation(self):
        for text in ("Wer ist Jarvis bei Iron Man?", "Bist du Jarvis aus den Filmen von Marvel?"):
            with self.subTest(text=text):
                self.assertIsNone(ask(text))


class Answers(unittest.TestCase):
    def test_identity_names_vortek_and_norvak(self):
        text = reply("Wer bist du?")
        self.assertIn("VORTEK", text)
        self.assertIn("NORVAK", text)

    def test_hardware_answer_contains_only_inventory_values(self):
        text = reply("Was weißt du über meine Grafikkarte?")
        self.assertIn("RTX 3080", text)
        self.assertIn("10 Gigabyte", text)
        self.assertNotIn("Grad", text)

    def test_missing_inventory_is_said_and_never_filled_in(self):
        empty = dict.fromkeys(INVENTORY)
        for question in ("Welche Grafikkarte habe ich?", "Was für einen Prozessor habe ich?",
                         "Wie viel RAM hat mein PC?", "Was weißt du über meinen PC?"):
            with self.subTest(question=question):
                text = reply(question, inventory=empty)
                self.assertIn("nicht", text)
                self.assertFalse(any(ch.isdigit() for ch in text), text)

    def test_runtime_answers_follow_the_runtime_state(self):
        self.assertIn("ferrum-qwen:4b", reply("Welches Modell nutzt du?"))
        self.assertIn("Qwen3-TTS 1.7B", reply("Welches Modell nutzt du?"))
        self.assertIn("LOCAL", reply("Bist du online?"))
        hybrid = dict(STATE, routing={"mode": "hybrid", "cloud_consent": True, "providers": [
            {"name": "nvidia-nim", "model": "nvidia/nemotron", "provider_class": "cloud"}]})
        text = reply("Bist du online?", state=hybrid)
        self.assertIn("HYBRID", text)
        self.assertIn("nvidia-nim", text)
        unknown = reply("Bist du online?", state=dict(STATE, routing=None))
        self.assertIn("nicht ermitteln", unknown)
        self.assertNotIn("LOCAL", unknown)
        self.assertIn("nicht ermittelbar", reply("Welches Modell nutzt du?", state=dict(STATE, local_model=None)))

    def test_limits_and_rtdi_do_not_claim_missing_functions(self):
        self.assertIn("Programme", reply("Was kannst du nicht?"))
        self.assertNotIn("Programme starten", reply("Was kannst du?"))
        self.assertIn("nicht", reply("Ist RTDI bei dir schon aktiv?"))
        self.assertIn("Einen offiziellen Fahrplan kenne ich nicht", reply("Was fehlt dir noch?"))


class LiveRuntime(unittest.TestCase):
    """Dieselbe Laufzeit mit Policy und Audit; der Gespraechspfad lehnt wie JARVIS ab."""

    def setUp(self):
        self.asked: list[str] = []

        def jarvis(utterance, context):
            self.asked.append(utterance)
            return 403, {"ok": False, "error": "jarvis_denied"}

        env = make_env(chat_handler=jarvis)
        self.runtime, self.activity, self.ctx = env[0], env[2], env[8]
        self.runtime.attach_awareness(awareness.Awareness(inventory=lambda: INVENTORY, state=lambda: STATE))

    def turn(self, text):
        return self.runtime.run_turn(self.ctx, text)

    def test_live_question_is_answered_after_an_authorized_read(self):
        result = self.turn("Was weißt du über meine Grafikkarte?")
        self.assertEqual(("completed", None), (result["status"], result.get("error_code")))
        self.assertIn("RTX 3080", result["spoken_text"])
        self.assertEqual("system_awareness", result["route"])
        self.assertEqual([], self.asked)
        actions = [e.get("action") or {} for e in self.activity.events()]
        self.assertIn(("system.read_status", "succeeded"), [(a.get("action_id"), a.get("state")) for a in actions])

    def test_without_identity_there_is_no_system_information(self):
        result = self.runtime.run_turn(None, "Welche Grafikkarte habe ich?")
        self.assertEqual("rejected", result["status"])
        self.assertNotIn("RTX", result["text"])

    def test_a_failed_authorized_read_yields_no_inventory(self):
        env = make_env(snapshot_provider=lambda: {"present": False})
        env[0].attach_awareness(awareness.Awareness(inventory=lambda: INVENTORY, state=lambda: STATE))
        result = env[0].run_turn(env[8], "Welche Grafikkarte habe ich?")
        self.assertNotEqual("completed", result["status"])
        self.assertNotIn("RTX", result["text"])

    def test_self_questions_need_no_action_and_no_model(self):
        result = self.turn("Wer bist du?")
        self.assertIn("VORTEK", result["text"])
        self.assertEqual("self_description", result["route"])
        self.assertEqual(([], []), (self.asked, self.activity.events()))

    def test_actions_still_reach_the_guarded_conversation_path_and_stay_refused(self):
        for text in ("Öffne den Editor.", "Starte PowerShell.", "Übertakte meine Grafikkarte."):
            with self.subTest(text=text):
                result = self.turn(text)
                self.assertEqual(("rejected", "jarvis_denied"), (result["status"], result["error_code"]))
                self.assertFalse(result["executed"])

    def test_follow_up_keeps_the_topic_only_until_the_next_other_turn(self):
        self.turn("Welche Grafikkarte habe ich?")
        self.assertIn("i9-12900KF", self.turn("Und der Prozessor?")["text"])
        self.turn("Erzähl mir etwas über Vulkane.")
        self.turn("Und der Prozessor?")
        self.assertEqual("Und der Prozessor?", self.asked[-1])

    def test_pronoun_and_ambiguous_follow_ups_stay_local(self):
        self.turn("Welche Grafikkarte habe ich?")
        self.assertIn("RTX 3080", self.turn("Wie gut ist die?")["text"])
        self.turn("Was weißt du über meinen PC?")
        asked_back = self.turn("Und der Speicher?")
        self.assertEqual("clarification", asked_back["route"])
        self.assertIn("32 Gigabyte Arbeitsspeicher", self.turn("Den Arbeitsspeicher.")["text"])
        self.assertEqual([], self.asked)


if __name__ == "__main__":
    unittest.main()
