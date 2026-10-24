import json
from datetime import datetime, timezone
from pathlib import Path
import sys
import tempfile
import unittest
from unittest.mock import patch

from swarmhub.usage import collect, normalize_codex, normalize_claude_rate_limit, merge_account_observations


class UsageTests(unittest.TestCase):
    def test_claude_stream_uses_only_genuine_fraction_and_known_window(self):
        value = {"type": "rate_limit_event", "session_id": "private-session", "rate_limit_info": {
            "status": "allowed_warning", "rateLimitType": "five_hour", "utilization": .82,
            "resetsAt": 1900000000, "raw_auth": "NEVER_PUBLISH"}}
        result = normalize_claude_rate_limit(value)
        self.assertEqual(result["availability"], "available")
        self.assertEqual(result["source"], "harness_stream")
        self.assertEqual(result["limits"], [{"name": "five_hour", "used_percent": 82,
                                          "reset_at": 1900000000, "window_minutes": 300}])
        self.assertNotIn("NEVER_PUBLISH", json.dumps(result))
        self.assertNotIn("private-session", json.dumps(result))
        for missing in (None, True, float("nan"), -1, 1.1):
            value["rate_limit_info"]["utilization"] = missing
            self.assertEqual(normalize_claude_rate_limit(value)["availability"], "unavailable")
        value["rate_limit_info"]["utilization"] = .01
        value["rate_limit_info"]["rateLimitType"] = "private-customer-window"
        self.assertEqual(normalize_claude_rate_limit(value)["availability"], "unavailable")

    def test_unavailable_poll_does_not_erase_or_refresh_stream_observation(self):
        now_s = 1800000000
        observed = datetime.fromtimestamp(now_s - 100, timezone.utc).isoformat()
        reading = {"provider": "claude", "availability": "available", "observed_at": observed,
                   "source": "harness_stream", "limits": [{"name": "five_hour", "used_percent": 82, "reset_at": now_s + 5000}]}
        poll = {"provider": "claude", "availability": "unavailable", "observed_at": datetime.fromtimestamp(now_s, timezone.utc).isoformat(),
                "reason": "no_supported_account_reader_configured"}
        result = merge_account_observations([reading], [poll], now_s=now_s)[0]
        self.assertEqual(result["availability"], "available")
        self.assertEqual(result["observed_at"], observed)
        self.assertEqual(datetime.fromisoformat(result["fresh_until"]).timestamp(), now_s + 800)
        expired = merge_account_observations([reading], [], now_s=now_s + 801)[0]
        self.assertEqual(expired["availability"], "unavailable")
        self.assertEqual(expired["last_observed_at"], observed)
        self.assertNotIn("limits", expired)
        reading["limits"][0]["reset_at"] = now_s - 1
        self.assertEqual(merge_account_observations([reading], [], now_s=now_s)[0]["availability"], "unavailable")

    def test_disabled_executor_preserves_login_reason_without_starting_process(self):
        with patch("swarmhub.usage._spawn", side_effect=AssertionError("process")):
            result = collect({"claude": {"enabled": False, "unavailable_reason": "login_required"}})[0]
        self.assertEqual(result["availability"], "unavailable")
        self.assertEqual(result["reason"], "login_required")
    def test_codex_prefers_multi_bucket_snapshot_and_pseudonymizes_account(self):
        value = {"accountId": "private-account-identity", "rateLimits": {"primary": {"usedPercent": 99}},
                 "rateLimitsByLimitId": {"codex": {"primary": {"usedPercent": 25, "resetsAt": 1800000000, "windowDurationMins": 300},
                                                    "secondary": {"usedPercent": 75, "resetsAt": None, "windowDurationMins": None}},
                                         "other": {"primary": {"usedPercent": 0}}}}
        result = normalize_codex(value)
        self.assertEqual(result["availability"], "available")
        self.assertEqual([w["used_percent"] for w in result["limits"]], [25, 75, 0])
        self.assertIsNone(result["limits"][1]["reset_at"])
        self.assertNotIn("private-account", json.dumps(result))
        self.assertTrue(result["account_ref"].startswith("acct-"))

    def test_missing_null_or_invalid_windows_are_unavailable_never_zero(self):
        for value in ({}, {"rateLimits": None}, {"rateLimits": {"primary": {"usedPercent": None}}},
                      {"rateLimits": {"primary": {"usedPercent": True}}}, {"rateLimits": {"primary": {"usedPercent": float("nan")}}}):
            with self.subTest(value=value):
                result = normalize_codex(value)
                self.assertEqual(result["availability"], "unavailable")
                self.assertNotIn("limits", result)

    def test_account_reader_failures_never_publish_raw_error(self):
        with patch("swarmhub.usage._codex_rate_limits", side_effect=ValueError("private-token")):
            result = collect({"codex": {}, "claude": {}})
        self.assertEqual(len(result), 2)
        self.assertTrue(all(item["availability"] == "unavailable" for item in result))
        self.assertNotIn("private-token", json.dumps(result))

    def test_claude_standardized_command_is_validated_and_whitelisted(self):
        reply = {"availability": "available", "limits": [{"name": "week", "used_percent": 62.5, "window_minutes": 10080, "reset_at": 1800000000}],
                 "raw_auth": "NEVER_PUBLISH", "account_ref": "private-email@example.com"}
        with patch("swarmhub.usage._command", return_value=reply):
            result = collect({"claude": {"usage_command": ["approved-quota-helper"]}})[0]
        self.assertEqual(result["availability"], "available")
        self.assertEqual(result["limits"][0]["used_percent"], 62.5)
        self.assertNotIn("NEVER_PUBLISH", json.dumps(result))
        self.assertNotIn("private-email", json.dumps(result))

    def test_disabled_collection_never_runs_a_process(self):
        with patch("swarmhub.usage._spawn", side_effect=AssertionError("process")):
            result = collect({"harnesses": {"codex": {"usage_enabled": False}}})
        self.assertEqual(result[0]["reason"], "collection_disabled")

    def test_local_codex_rpc_handshake_uses_only_read_operation(self):
        script = '''import sys,json
for raw in sys.stdin:
 m=json.loads(raw)
 if m["method"]=="initialize":
  print(json.dumps({"id":m["id"],"result":{"userAgent":"test"}}),flush=True)
 elif m["method"]=="initialized":
  pass
 elif m["method"]=="account/rateLimits/read":
  print(json.dumps({"id":m["id"],"result":{"rateLimits":{"primary":{"usedPercent":12,"windowDurationMins":300,"resetsAt":1800000000}}}}),flush=True)
 else:
  print(json.dumps({"id":m.get("id"),"error":{"message":"unexpected operation"}}),flush=True)
'''
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "fake_codex.py"
            path.write_text(script)
            from swarmhub.usage import _spawn
            with patch("swarmhub.usage.resolve_binary", return_value="fake-codex"), patch("swarmhub.usage._spawn", side_effect=lambda _command, interactive=False: _spawn([sys.executable, str(path)], interactive)):
                result = collect({"codex": {}})[0]
        self.assertEqual(result["availability"], "available")
        self.assertEqual(result["limits"][0]["used_percent"], 12)

    def test_configured_command_is_bounded_and_no_shell_is_used(self):
        result = collect({"claude": {"usage_command": [sys.executable, "-c", "print('x'*300000)"]}})[0]
        self.assertEqual(result["availability"], "unavailable")
        result = collect({"claude": {"usage_command": "echo data"}})[0]
        self.assertEqual(result["availability"], "unavailable")

    def test_hung_reader_times_out(self):
        with patch("swarmhub.usage.TIMEOUT", .1):
            result = collect({"claude": {"usage_command": [sys.executable, "-c", "import time;time.sleep(5)"]}})[0]
        self.assertEqual(result["availability"], "unavailable")


if __name__ == "__main__":
    unittest.main()
