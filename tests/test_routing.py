import io
import json
import os
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch
import urllib.error

from swarmhub.routing import DEFAULT_MODEL, ENDPOINT, JevRouter, make_router


class RoutingTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.key = Path(self.temp.name) / "key"
        self.key.write_text("private-fixture-key", encoding="utf-8")
        self.key.chmod(0o600)
        self.router = JevRouter({"enabled": True, "key_file": str(self.key)})
        self.workers = [{"id": "b", "machine": "linux", "harnesses": ["codex"]},
                        {"id": "a", "machine": "mac", "harnesses": ["codex", "claude"]}]
        self.job = {"stage": "implement", "title": "Add feature", "prompt": "Implement scope", "harness": "codex", "project": "demo"}

    def response(self, choice="w001", confidence=0.8):
        probabilities = {"w000": 0.1, "w001": 0.9}
        return {"model": DEFAULT_MODEL, "answers": {"route": {"type": "choice", "choice": choice,
                "confidence": confidence, "probabilities": probabilities}}, "usage": {"input_tokens": 20, "output_tokens": 5}}

    def test_no_worker_is_an_error(self):
        with self.assertRaises(ValueError):
            self.router.choose(self.job, [])
        with self.assertRaises(ValueError):
            self.router.choose({**self.job, "harness": "unknown"}, self.workers)

    def test_one_worker_never_calls_network_or_reads_key(self):
        self.key.unlink()
        with patch.object(self.router, "_call", side_effect=AssertionError("network")):
            result = self.router.choose(self.job, self.workers[:1])
        self.assertEqual(result["worker_id"], "b")
        self.assertEqual(result["reason"], "single_eligible_worker")

    def test_disabled_routing_is_stable_and_does_not_read_credentials(self):
        router = JevRouter({"enabled": False})
        with patch.object(router, "_call", side_effect=AssertionError("network")):
            self.assertEqual(router.choose(self.job, self.workers)["worker_id"], "a")
            self.assertEqual(router.choose(self.job, list(reversed(self.workers)))["worker_id"], "a")

    def test_typeds_choice_can_only_select_an_eligible_worker(self):
        with patch.object(self.router, "_call", return_value=self.response()) as call:
            result = self.router.choose(self.job, self.workers)
        self.assertEqual(result["worker_id"], "b")
        self.assertEqual(result["source"], "jev")
        self.assertEqual(result["usage"]["input_tokens"], 20)
        self.assertEqual(call.call_args.args[0]["model"], DEFAULT_MODEL)

    def test_uncertainty_escalates_with_deterministic_fallback(self):
        response = self.response(confidence=0.0)
        response["answers"]["route"]["probabilities"] = {"w000": .5, "w001": .5}
        with patch.object(self.router, "_call", return_value=response):
            result = self.router.choose(self.job, self.workers)
        self.assertEqual(result["worker_id"], "a")
        self.assertEqual(result["source"], "deterministic")
        self.assertIn("escalation_required:jev_low_confidence", result["reason"])

    def test_invalid_answers_never_route_from_provider_or_leak(self):
        samples = [{}, {"model": "bad model"}, self.response(choice="attacker"), self.response(confidence=True),
                   self.response(confidence=float("nan"))]
        invalid_distribution = self.response()
        invalid_distribution["answers"]["route"]["probabilities"]["unexpected"] = 0.1
        samples.append(invalid_distribution)
        invalid_usage = self.response()
        invalid_usage["usage"]["input_tokens"] = True
        samples.append(invalid_usage)
        for response in samples:
            with self.subTest(response=response), patch.object(self.router, "_call", return_value=response):
                result = self.router.choose(self.job, self.workers)
                self.assertEqual(result["source"], "deterministic")
                self.assertIn("escalation_required", result["reason"])
                self.assertNotIn("attacker", json.dumps(result))

    def test_provider_failure_does_not_leak_exception(self):
        with patch.object(self.router, "_call", side_effect=urllib.error.URLError("private-fixture-key")):
            result = self.router.choose(self.job, self.workers)
        self.assertNotIn("private-fixture-key", json.dumps(result))

    def test_bounded_state_redacts_common_credentials_and_omits_other_fields(self):
        job = {**self.job, "prompt": "password=unsafe Bearer abc token:xyz " + "x" * 20000,
               "private_transcript": "NEVER_SEND", "key_file": "/secret/path"}
        with patch.object(self.router, "_call", return_value=self.response()) as call:
            self.router.choose(job, self.workers)
        payload = json.dumps(call.call_args.args[0])
        self.assertNotIn("unsafe", payload)
        self.assertNotIn("abc", payload)
        self.assertNotIn("NEVER_SEND", payload)
        self.assertLess(len(payload), 12000)

    def test_private_file_required(self):
        if os.name != "posix":
            self.skipTest("POSIX permissions")
        self.key.chmod(0o644)
        with self.assertRaises(ValueError):
            self.router._key()

    def test_bounded_retry_and_authentication(self):
        error = urllib.error.HTTPError("https://api.typesafe.ai/v1/systemone", 429, "limited", {"Retry-After": "999"}, io.BytesIO())
        response = io.BytesIO(json.dumps(self.response()).encode())
        with patch.object(self.router._opener, "open", side_effect=[error, response]) as opener, patch("swarmhub.routing.time.sleep") as sleep:
            result = self.router.choose(self.job, self.workers)
        self.assertEqual(result["source"], "jev")
        self.assertEqual(opener.call_count, 2)
        self.assertEqual(sleep.call_args.args, (5,))
        request = opener.call_args.args[0]
        self.assertEqual(request.get_header("Authorization"), "Bearer private-fixture-key")

    def test_redirect_and_nontransient_error_never_retry(self):
        error = urllib.error.HTTPError("https://api.typesafe.ai/v1/systemone", 302, "redirect", {"Location": "https://attacker.invalid"}, io.BytesIO(b"secret-body"))
        with patch.object(self.router._opener, "open", side_effect=error) as opener:
            result = self.router.choose(self.job, self.workers)
        self.assertEqual(opener.call_count, 1)
        self.assertEqual(result["source"], "deterministic")

    def test_oversized_provider_response_is_rejected(self):
        with patch.object(self.router._opener, "open", return_value=io.BytesIO(b" " * 70000)):
            result = self.router.choose(self.job, self.workers)
        self.assertEqual(result["source"], "deterministic")

    def test_laya_native_confidence_is_normalized_and_traced(self):
        result = self.response(confidence=0.531)
        result["model"] = "laya-rl-agent"
        result["routing"] = {"model": "multilingual", "reason": "do not persist provider prose"}
        result["usage"].update(truncated=False, state_tokens_dropped=0)
        with patch.object(self.router, "_call", return_value=result):
            decision = self.router.choose(self.job, self.workers)
        self.assertAlmostEqual(decision["confidence"], .8)
        self.assertEqual(decision["raw_confidence"], .531)
        self.assertEqual(decision["checkpoint"], "multilingual")
        self.assertEqual(decision["returned_model"], "laya-rl-agent")
        self.assertEqual(decision["requested_model"], DEFAULT_MODEL)
        self.assertEqual(decision["distribution"], {"w000": .1, "w001": .9})
        self.assertGreaterEqual(decision["latency_ms"], 0)
        self.assertNotIn("provider prose", json.dumps(decision))

    def test_truncation_escalates_even_when_confident(self):
        response = self.response()
        response["usage"]["truncated"] = True
        with patch.object(self.router, "_call", return_value=response):
            result = self.router.choose(self.job, self.workers)
        self.assertEqual(result["source"], "deterministic")
        self.assertEqual(result["reason"], "escalation_required:provider_truncated")

    def test_endpoint_swap_uses_same_request_wire_contract(self):
        router = make_router({"router": {"enabled": True, "endpoint": "http://127.0.0.1:8000/v1/systemone"}})
        with patch.object(router._opener, "open", return_value=io.BytesIO(json.dumps(self.response()).encode())) as opener:
            result = router.choose(self.job, self.workers)
        self.assertEqual(result["source"], "systemone")
        request = opener.call_args.args[0]
        self.assertEqual(request.full_url, "http://127.0.0.1:8000/v1/systemone")
        self.assertIsNone(request.get_header("Authorization"))
        self.assertEqual(set(json.loads(request.data)), {"model", "state", "questions"})

    def test_factory_accepts_old_jev_settings_and_prefers_router(self):
        self.assertEqual(make_router({"jev": {"model": "jev-1.13.0"}}).model, "jev-1.13.0")
        self.assertEqual(make_router({"router": {"model": "english"}, "jev": {"model": "jev-1.13.0"}}).model, "english")

    def test_endpoint_rejects_insecure_or_credential_urls(self):
        for endpoint in ("http://external.invalid/v1/systemone", "https://user:password@example.com/api", "https://example.com/api?token=abc", "file:///secret"):
            with self.subTest(endpoint=endpoint), self.assertRaises(ValueError):
                make_router({"router": {"endpoint": endpoint}})

    def test_rounding_tolerance_is_allowed_but_invalid_totals_are_not(self):
        response = self.response()
        response["answers"]["route"]["probabilities"] = {"w000": .1000, "w001": .8999}
        with patch.object(self.router, "_call", return_value=response):
            self.assertEqual(self.router.choose(self.job, self.workers)["source"], "jev")
        response["answers"]["route"]["probabilities"] = {"w000": .1, "w001": .88}
        with patch.object(self.router, "_call", return_value=response):
            self.assertEqual(self.router.choose(self.job, self.workers)["source"], "deterministic")


if __name__ == "__main__":
    unittest.main()
