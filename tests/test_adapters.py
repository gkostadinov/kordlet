import json
import os
from pathlib import Path
import sys
import tempfile
import time
import unittest

from swarmhub.adapters import build_command, redact, run_harness, run_process


class AdapterTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.root = Path(self.temp.name)

    def tearDown(self):
        self.temp.cleanup()

    def fake(self, body):
        path = self.root / "fake-harness"
        path.write_text("#!" + sys.executable + "\n" + body)
        path.chmod(0o700)
        return {"binary": str(path)}

    @unittest.skipIf(os.name == "nt", "Executable script fixture requires POSIX shebang")
    def test_codex_parses_completion_and_redacts_credentials(self):
        settings = self.fake("""import json,sys
prompt=sys.stdin.read()
print(json.dumps({'type':'thread.started','thread_id':'session-test'}))
print(json.dumps({'type':'item.completed','item':{'type':'agent_message','text':'implemented secret-local-token-123456'}}))
print(json.dumps({'type':'turn.completed','usage':{'input_tokens':123,'output_tokens':12}}))
""")
        events = []
        result = run_harness("codex", settings, "A request", self.root, "implement", 5,
                             lambda kind, value: events.append((kind, value)), secrets=("secret-local-token-123456",))
        self.assertTrue(result["ok"], result)
        self.assertEqual(result["session_id"], "session-test")
        self.assertEqual(result["usage"]["input_tokens"], 123)
        self.assertNotIn("secret-local-token", json.dumps(result))
        # The live transcript (docs/live.md) carries agent text, redacted; progress stays content-free.
        self.assertNotIn("secret-local-token", json.dumps(events))
        self.assertIn("implemented [redacted]", [value.get("text") for kind, value in events if kind == "transcript"])
        self.assertNotIn("implemented", json.dumps([value for kind, value in events if kind != "transcript"]))
        self.assertEqual([value for kind, value in events if kind == "session.started"],
                         [{"harness": "codex", "session_id": "session-test"}])
        self.assertIn("progress", [kind for kind, _ in events])
        self.assertNotIn("harness.progress", [kind for kind, _ in events])

    @unittest.skipIf(os.name == "nt", "Executable script fixture requires POSIX shebang")
    def test_failures_keep_bounded_redacted_provider_diagnostic(self):
        settings = self.fake("""import json,sys
sys.stdin.read()
print(json.dumps({'type':'error','message':'Connection failed: https://example.com/v1?token=private-query Authorization: Bearer hidden-token123'}))
print(json.dumps({'type':'turn.failed','error':{'message':'Connection failed: secret-local-token-123456'}}))
""")
        result = run_harness("codex", settings, "request", self.root, "plan", 5,
                             secrets=("secret-local-token-123456",))
        self.assertFalse(result["ok"])
        self.assertEqual(result["data"]["failure"]["category"], "network")
        self.assertEqual(result["data"]["failure"]["source"], "turn.failed")
        self.assertIn("Connection failed", result["summary"])
        self.assertNotIn("secret-local-token", json.dumps(result))
        settings = self.fake("import sys\nsys.stdin.read()\nprint('env: node: No such file or directory',file=sys.stderr)\nsys.exit(127)\n")
        result = run_harness("claude", settings, "request", self.root, "plan", 5)
        self.assertEqual(result["data"]["failure"]["category"], "runtime")

    @unittest.skipIf(os.name == "nt", "Executable script fixture requires POSIX shebang")
    def test_claude_init_receipt_precedes_result_and_is_once(self):
        settings = self.fake("""import json,sys
sys.stdin.read()
for event in [{'type':'system','subtype':'init','session_id':'test-claude'},
              {'type':'system','subtype':'init','session_id':'test-claude'},
              {'type':'result','subtype':'error_during_execution','is_error':True,'errors':['Not logged in. Run login.'],'result':''}]:
 print(json.dumps(event))
""")
        events = []
        result = run_harness("claude", settings, "request", self.root, "plan", 5,
                             lambda kind, data: events.append((kind, data)))
        self.assertEqual(len([kind for kind, _ in events if kind == "session.started"]), 1)
        self.assertEqual(events[0][0], "session.started")
        self.assertEqual(result["data"]["failure"]["category"], "authentication")

    @unittest.skipIf(os.name == "nt", "Executable script fixture requires POSIX shebang")
    def test_claude_quota_events_are_separate_from_job_token_usage(self):
        settings = self.fake("""import json,sys
sys.stdin.read()
for event in [{'type':'system','subtype':'init','session_id':'test-claude'},
              {'type':'rate_limit_event','rate_limit_info':{'status':'allowed_warning','rateLimitType':'seven_day','utilization':.75,'resetsAt':1900000000},'raw_auth':'NEVER_PUBLISH'},
              {'type':'rate_limit_event','rate_limit_info':{'status':'allowed','rateLimitType':'five_hour','resetsAt':1900000000}},
              {'type':'result','subtype':'success','result':'done','usage':{'input_tokens':42}}]:
 print(json.dumps(event))
""")
        result = run_harness("claude", settings, "request", self.root, "plan", 5)
        self.assertTrue(result["ok"])
        self.assertEqual(result["usage"], {"input_tokens": 42})
        observation = result["account_observations"][0]
        self.assertEqual(observation["limits"][0]["used_percent"], 75)
        self.assertEqual(observation["source"], "harness_stream")
        self.assertIn("fresh_until", observation)
        self.assertNotIn("NEVER_PUBLISH", json.dumps(result))

    @unittest.skipIf(os.name == "nt", "Executable script fixture requires POSIX shebang")
    def test_claude_requires_successful_final_result(self):
        settings = self.fake("""import json,sys
sys.stdin.read()
print(json.dumps({'type':'result','subtype':'success','session_id':'claude-session','result':'{\"approved\":true,\"summary\":\"reviewed\"}','usage':{'input_tokens':42},'total_cost_usd':0.02}))
""")
        result = run_harness("claude", settings, "review", self.root, "review", 5)
        self.assertTrue(result["ok"], result)
        self.assertTrue(json.loads(result["summary"])["approved"])
        self.assertEqual(result["usage"]["total_cost_usd"], 0.02)
        self.assertEqual(result["usage"]["billed_cost_usd"], 0.02)  # no sign-in report: counted as charged
        settings = self.fake("""import json,sys
sys.stdin.read()
print(json.dumps({'type':'system','subtype':'init','session_id':'claude-session','apiKeySource':'none'}))
print(json.dumps({'type':'result','subtype':'success','session_id':'claude-session','result':'{\"approved\":true,\"summary\":\"reviewed\"}','usage':{'input_tokens':42},'total_cost_usd':0.02}))
""")
        result = run_harness("claude", settings, "review", self.root, "review", 5)
        self.assertEqual(result["usage"]["total_cost_usd"], 0.02)  # still shown
        self.assertNotIn("billed_cost_usd", result["usage"])  # a subscription sign-in is not charged per token
        settings = self.fake("import json,sys\nsys.stdin.read()\nprint(json.dumps({'type':'assistant','message':{'content':[{'type':'text','text':'done'}]}}))\n")
        self.assertFalse(run_harness("claude", settings, "review", self.root, "review", 5)["ok"])

    def test_command_policy_cannot_be_overridden(self):
        settings = {"binary": sys.executable}
        command = build_command("codex", settings, self.root, "review")
        self.assertIn("read-only", command)
        self.assertNotIn("workspace-write", command)
        for option in ("--dangerously-bypass-approvals-and-sandbox", "--sandbox", "--config", "--permission-mode", "--settings"):
            with self.subTest(option=option), self.assertRaises(ValueError):
                build_command("codex", {**settings, "args": [option]}, self.root, "implement")

    def test_timeout_and_cancel_terminate_process(self):
        started = time.monotonic()
        outcome = run_process([sys.executable, "-c", "import time; time.sleep(30)"], self.root, timeout_s=0.2)
        self.assertEqual(outcome["error"], "timeout")
        self.assertIs(outcome["stopped"], True)  # confirmed gone, so a retry needs no reconciliation
        self.assertLess(time.monotonic() - started, 5)
        self.assertNotIn("stopped", run_process([sys.executable, "-c", "pass"], self.root))
        outcome = run_process([sys.executable, "-c", "import time; time.sleep(30)"], self.root, cancelled=lambda: True)
        self.assertEqual(outcome["error"], "cancelled")

    def test_process_output_is_bounded(self):
        outcome = run_process([sys.executable, "-c", "print('x'*100000)"], self.root, max_bytes=1000)
        self.assertEqual(outcome["error"], "output_limit")

    def test_agent_streams_skip_one_oversized_message_instead_of_stopping(self):
        # A helper agent's search that matched a minified file once ended a whole Codex session.
        script = "import sys; print('first'); print('x' * (3 * 1024 * 1024 + 5)); print('last')"
        seen = []
        outcome = run_process([sys.executable, "-c", script], self.root, on_line=lambda _name, text: seen.append(text), skip_long_lines=True,
                              max_bytes=64 * 1024 * 1024)
        self.assertIsNone(outcome["error"])
        self.assertEqual((seen, outcome["skipped_lines"]), (["first", "last"], 1))
        outcome = run_process([sys.executable, "-c", script], self.root, skip_long_lines=True, max_bytes=2 * 1024 * 1024)
        self.assertEqual(outcome["error"], "output_limit")  # skipped bytes still count toward the bound
        self.assertEqual(run_process([sys.executable, "-c", script], self.root)["error"], "output_limit")

    def test_redaction_handles_bearer_jwt_and_key_assignments(self):
        value = 'Authorization: Bearer secret123 API_KEY=hello_world https://name:password@example.com/'
        clean = redact(value)
        self.assertNotIn("secret123", clean)
        self.assertNotIn("hello_world", clean)
        self.assertNotIn("name:password", clean)


if __name__ == "__main__":
    unittest.main()


class MovedBinaryTests(unittest.TestCase):
    @unittest.skipIf(os.name == "nt", "Executable script fixture requires POSIX permissions")
    def test_a_configured_cli_that_moved_is_found_where_its_installer_put_it(self):
        from unittest.mock import patch
        from swarmhub.adapters import resolve_binary
        with tempfile.TemporaryDirectory() as home:
            native = Path(home) / ".local" / "bin" / "claude"
            native.parent.mkdir(parents=True)
            native.write_text("#!/bin/sh\n"); native.chmod(0o700)
            settings = {"binary": str(Path(home) / "old-npm" / "bin" / "claude")}
            with patch("swarmhub.adapters.Path.home", return_value=Path(home)), patch.dict(os.environ, {"PATH": home}):
                self.assertEqual(resolve_binary("claude", settings), str(native))
                native.unlink()
                with self.assertRaises(ValueError): resolve_binary("claude", settings)
