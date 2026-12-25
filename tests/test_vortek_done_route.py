"""The voice stream reports the route that actually answered."""
if __name__ == "__main__":
    import _isolate  # noqa: F401,E402 - direkter Aufruf: Profilisolation
import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from evolution_platform.server import _done_route  # noqa: E402


class DoneRouteTests(unittest.TestCase):
    def test_route_of_the_answering_provider(self):
        result = {"route": "local_brain", "conversation": {"provider": "local", "model": "m:1", "reason": "local_default", "route": "local_chat"}}
        self.assertEqual(_done_route(result), {"provider": "local", "model": "m:1", "routeReason": "local_default"})
        self.assertEqual(_done_route({"response": result}), _done_route(result))

    def test_no_invented_values_without_a_model_answer(self):
        self.assertEqual(_done_route({"route": "action_engine"}), {"routeReason": "action_engine"})
        self.assertEqual(_done_route({}), {})


if __name__ == "__main__":
    unittest.main()
