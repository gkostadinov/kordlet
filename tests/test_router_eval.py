import json
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

from swarmhub.router_eval import compare, read_cases
from swarmhub.routing import make_router


class RouterEvaluationTests(unittest.TestCase):
    def case(self):
        def response(model, winner, confidence):
            return {"model": model, "answers": {"route": {"choice": winner, "confidence": confidence,
                    "probabilities": {"w000": .9 if winner == "w000" else .1, "w001": .9 if winner == "w001" else .1}}},
                    "usage": {"input_tokens": 12, "output_tokens": 0}}
        return {"id": "platform-fit", "job": {"title": "Fix macOS", "harness": "codex"},
                "workers": [{"id": "a", "machine": "mac", "harnesses": ["codex"]},
                            {"id": "b", "machine": "linux", "harnesses": ["codex"]}],
                "expected_worker_id": "a", "responses": {
                    "jev": {"response": response("jev-1.14.0", "w000", .8), "latency_ms": 150},
                    "laya": {"response": response("laya-rl-agent", "w001", .53), "latency_ms": 30}}}

    def test_offline_comparison_never_uses_network(self):
        with patch("urllib.request.OpenerDirector.open", side_effect=AssertionError("network")):
            report = compare([self.case()])
        self.assertEqual(report["mode"], "offline_replay")
        self.assertEqual(report["backends"]["jev"]["selected_accuracy"], 1)
        self.assertEqual(report["backends"]["laya"]["selected_accuracy"], 0)
        self.assertEqual(report["backends"]["laya"]["latency_mean_ms"], 30)
        self.assertEqual(report["backends"]["jev"]["multiclass_brier"], .02)
        self.assertEqual(len(report["decisions"]), 2)

    def test_accepted_accuracy_is_separate_from_fallback_accuracy(self):
        case = self.case()
        case["responses"]["jev"]["response"]["answers"]["route"]["probabilities"] = {"w000": .5, "w001": .5}
        report = compare([case])
        self.assertEqual(report["backends"]["jev"]["selected_accuracy"], 1)
        self.assertIsNone(report["backends"]["jev"]["accepted_accuracy"])
        self.assertEqual(report["backends"]["jev"]["coverage"], 0)

    def test_live_requires_explicit_profiles(self):
        with self.assertRaises(ValueError):
            compare([self.case()], live=True)

    def test_endpoint_options_make_endpoint_the_only_switch(self):
        options = {"enabled": True, "endpoint_options": {
            "https://api.typesafe.ai/v1/systemone": {"key_file": "/private/jev.key", "model": "jev-1.14.0", "name": "jev"},
            "http://127.0.0.1:8000/v1/systemone": {"key_file": None, "model": "multilingual", "name": "laya", "request_options": {"max_len": 8192}}}}
        first = make_router({"router": options})
        second = make_router({"router": {**options, "endpoint": "http://127.0.0.1:8000/v1/systemone"}})
        self.assertEqual(first.config["key_file"], "/private/jev.key")
        self.assertIsNone(second._key())
        self.assertEqual(second.model, "multilingual")
        self.assertEqual(second.request_options, {"max_len": 8192})

    def test_jsonl_fixture_reader(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "fixtures.jsonl"
            path.write_text(json.dumps(self.case()) + "\n", encoding="utf-8")
            self.assertEqual(read_cases(path)[0]["id"], "platform-fit")


if __name__ == "__main__":
    unittest.main()
