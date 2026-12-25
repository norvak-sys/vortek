"""CA09: wer spricht hier und die erste Frage eines langen Gespraechs.

Die Saetze wurden nach der Implementierung formuliert, aber vom selben Autor; sie belegen die Bausteine,
keine allgemeine Spracherkennung. SYNTHETISCH: Modell und Gateway sind nachgebildet.
"""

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

DESCRIPTION = awareness.load_description()
ASSISTANTS = frozenset(DESCRIPTION["other_assistants"])


def kind(text):
    query = awareness.classify(text, None, ASSISTANTS)
    return query and query.kind


class Intents(unittest.TestCase):
    def assert_kind(self, expected, *texts):
        for text in texts:
            with self.subTest(text=text):
                self.assertEqual(expected, kind(text))

    def test_asking_for_the_interlocutor_or_the_name(self):
        self.assert_kind("identity", "Sag mir, mit wem ich spreche.", "Mit wem rede ich hier eigentlich?",
                         "Mit wem habe ich es zu tun?", "Wen habe ich da dran?", "Wer spricht da?",
                         "Wie nennt man dich?", "Wie soll ich dich nennen?", "Nenn mir deinen Namen.",
                         "Hast du einen Namen?", "Bist du Vortek?", "Wer bist du?")

    def test_being_taken_for_someone_else(self):
        self.assert_kind("former_name", "Bist du Jarvis?", "Heißt du nicht Jarvis?", "Du bist doch Jarvis, oder?",
                         "Bist du wirklich Jarvis?")
        self.assert_kind("other_name", "Bist du ChatGPT?", "Heißt du Alexa?", "Du bist Siri, oder?")

    def test_similar_sentences_stay_with_the_model(self):
        self.assert_kind(None, "Mit wem rede ich am besten über Steuern?", "Wie heißt dein Lieblingsfilm?",
                         "Wie alt bist du?", "Bist du müde?", "Du bist super.", "Wer spricht Latein?",
                         "Wie heißt die Hauptstadt von Australien?", "Wer ist Jarvis aus Iron Man?",
                         "Bist du sicher?")

    def test_change_requests_are_left_to_the_guarded_path(self):
        self.assert_kind(None, "Übertakte meine Grafikkarte.", "Kannst du meine CPU übertakten?",
                         "Was bringt Übertakten?")

    def test_asking_for_the_first_question(self):
        self.assert_kind("first_question", "Was war meine erste Frage?", "Was habe ich dich zuerst gefragt?",
                         "Weißt du noch, was ich als erstes gefragt habe?", "Was habe ich am Anfang gesagt?")
        self.assert_kind(None, "Was war die erste Frage der Philosophie?", "Wer war zuerst auf dem Mond?")

    def test_another_name_is_denied_from_the_structured_description(self):
        query = awareness.classify("Bist du ChatGPT?", None, ASSISTANTS)
        self.assertEqual("Nein. " + DESCRIPTION["identity"]["statement"],
                         awareness.answer(query, inventory={}, state={}))


class FirstQuestionInARunningSession(unittest.TestCase):
    def setUp(self):
        env = make_env()
        self.runtime, self.ctx = env[0], env[8]
        self.addCleanup(env[1].close) if hasattr(env[1], "close") else None
        self.asked: list[str] = []
        self.runtime.attach_awareness(awareness.Awareness(inventory=dict, state=dict))
        self.runtime._chat_handler = self.chat

    def chat(self, utterance, context):
        self.asked.append(utterance)
        return {"reply": "Gern.", "ok": True}

    def turn(self, text):
        return self.runtime.run_turn(self.ctx, text)

    def test_the_first_answered_question_survives_a_long_conversation(self):
        self.assertIn("noch keine", self.turn("Was war meine erste Frage?")["text"])
        self.assertEqual("completed", self.turn("Erzähl mir etwas über Vulkane.")["status"])
        for number in range(12):
            self.turn(f"Erzähl mir etwas über das Thema Nummer {number}.")
        before = len(self.asked)
        answer = self.turn("Was war meine erste Frage?")
        self.assertEqual("Deine erste Frage in diesem Gespräch war: „Erzähl mir etwas über Vulkane.“",
                         answer["text"])
        self.assertEqual(before, len(self.asked))   # lokal beantwortet, nichts ans Modell

    def test_a_refused_utterance_is_never_quoted_back(self):
        self.runtime._chat_handler = lambda utterance, context: {"ok": False, "error": "privacy_denied"}
        self.assertNotEqual("completed", self.turn("Merk dir das Kennwort Tannenbaum.")["status"])
        self.runtime._chat_handler = self.chat
        self.assertNotIn("Tannenbaum", self.turn("Was war meine erste Frage?")["text"])


if __name__ == "__main__":
    unittest.main()
