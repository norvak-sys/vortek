"""A technical word alone must not turn a conversation into a telemetry action."""
if __name__ == "__main__":
    import _isolate  # noqa: F401,E402 - direkter Aufruf: Profilisolation
import unittest

from evolution_platform.vortek.runtime import GermanActionRouter, looks_like_system_query

CAPABILITIES = [{"action_id": "system.read_status", "action_version": "0.1.0", "effect_class": "read_only", "risk_tier": 0}]
CONVERSATION = (
    "Welche Programmiersprache habe ich gerade erwähnt?",
    "Kennst du das Programm?",
    "Erzähl mir was über Rust.",
    "Was ist ein Prozessor?",
    "Wie funktioniert RAM?",
    "Welche Grafikkarte würdest du mir empfehlen?",
    "Ich habe eine NVIDIA 3080.",
    "Was habe ich über meine Grafikkarte gesagt?",
    "Was ist der Unterschied zwischen RAM und VRAM?",
    "Wie ist der Status meiner Bestellung?",
    "Kannst du mir eine Geschichte über das System Erde erzählen?",
    "Der Film war stark, oder?",
    "Wie warm ist es heute?",
    "Ist das Spiel noch frei erhältlich?",
    "Wie frei ist der Wille des Menschen eigentlich?",
    "Meine Grafikkarte ist laut.",
    "Meine Grafikkarte wird sehr warm.",
    "Meine GPU ist stark ausgelastet.",
    "Warum wird meine Grafikkarte so warm?",
    "Was kann ich tun, wenn mein Prozessor heiß wird?",
    "Ich habe wenig freien Arbeitsspeicher.",
)
MACHINE = (
    ("Wie warm ist meine GPU?", "gpu_temperature"),
    ("Wie heiß ist der Prozessor?", "cpu_temperature"),
    ("Wie viel Arbeitsspeicher habe ich noch?", "ram_free"),
    ("Wie viel VRAM ist frei?", "vram_free"),
    ("VRAM?", "vram_free"),
    ("Wie stark ist meine Grafikkarte ausgelastet?", "gpu_load"),
    ("Wie ist der Systemstatus?", "system_status"),
)


class IntentRoutingTests(unittest.TestCase):
    def route(self, text, context):
        proposal = GermanActionRouter().propose(text, CAPABILITIES, context)
        return proposal[0]["intent"] if proposal else None

    def test_conversation_never_reaches_telemetry(self):
        for context in ({}, {"last_subject": "gpu"}, {"last_subject": "ram"}, {"last_subject": "system"}):
            for text in CONVERSATION:
                with self.subTest(text=text, context=context):
                    self.assertIsNone(self.route(text, context))
                    self.assertFalse(looks_like_system_query(text))

    def test_questions_about_this_machine_still_do(self):
        for text, intent in MACHINE:
            with self.subTest(text=text):
                self.assertEqual(self.route(text, {}), intent)

    def test_follow_up_about_the_machine_uses_the_context(self):
        self.assertEqual(self.route("Und wie warm ist sie?", {"last_subject": "gpu"}), "gpu_temperature")
        self.assertEqual(self.route("Ist es noch frei?", {"last_subject": "vram"}), "vram_free")
        self.assertTrue(looks_like_system_query("Bitte prüfe kurz die Werte meiner Hardware"))


if __name__ == "__main__":
    unittest.main()
