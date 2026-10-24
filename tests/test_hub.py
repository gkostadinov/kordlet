import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

from swarmhub.hub import HubBridge, HubError


class HubTests(unittest.TestCase):
    def setUp(self):
        self.bridge = HubBridge("/private/agent-hub.py", "macbook-example")

    def result(self, value, code=0):
        return subprocess.CompletedProcess([], code, json.dumps(value), "SECRET STDERR")

    def test_fixed_argv_never_uses_shell(self):
        with patch("swarmhub.hub.subprocess.run", return_value=self.result({"resource": "demo:source", "agent": "macbook-example"})) as run:
            self.bridge.acquire("demo:source")
        self.assertEqual(run.call_args.args[0], [sys.executable, "/private/agent-hub.py", "resource-acquire", "--agent", "macbook-example", "--resource", "demo:source"])
        self.assertNotIn("shell", run.call_args.kwargs)
        self.assertEqual(run.call_args.kwargs["timeout"], 25)

    def test_errors_and_timeouts_do_not_retry_or_expose_streams(self):
        for output in [self.result({"error": "SECRET"}), self.result({}, 3), self.result("invalid")]:
            with self.subTest(output=output), patch("swarmhub.hub.subprocess.run", return_value=output) as run:
                with self.assertRaises(HubError) as caught:
                    self.bridge.heartbeat()
                self.assertEqual(run.call_count, 1)
                self.assertNotIn("SECRET", str(caught.exception))
        with patch("swarmhub.hub.subprocess.run", side_effect=subprocess.TimeoutExpired(["secret"], 25)) as run:
            with self.assertRaises(HubError) as caught:
                self.bridge.acquire("demo:source")
            self.assertIn("unknown", str(caught.exception))
            self.assertEqual(run.call_count, 1)

    def test_registration_is_unique_and_cannot_be_repeated(self):
        bridge = HubBridge("/private/agent-hub.py")
        with patch.object(bridge, "_run", return_value={"id": "macbook-new"}) as run:
            self.assertEqual(bridge.register("demo", "run-1"), "macbook-new")
            self.assertEqual(run.call_args.args, ("register", "--tool", "swarmhub", "--project", "demo", "--thread", "run-1"))
            with self.assertRaises(HubError):
                bridge.register("demo", "run-2")
        with self.assertRaises(HubError):
            HubBridge("/private/agent-hub.py").heartbeat()

    def test_lock_response_must_confirm_ownership_and_release(self):
        with patch.object(self.bridge, "_run", return_value={"resource": "demo:source", "agent": "other"}):
            with self.assertRaises(HubError):
                self.bridge.acquire("demo:source")
        with patch.object(self.bridge, "_run", return_value={"resource": "demo:source", "agent": "macbook-example"}):
            self.bridge.acquire("demo:source")
        self.assertIn("demo:source", self.bridge._owned)
        with patch.object(self.bridge, "_run", return_value={"released": "demo:source"}):
            self.bridge.release("demo:source")
        self.assertNotIn("demo:source", self.bridge._owned)

    def test_snapshot_is_compact_and_never_calls_transcripts(self):
        agents = [{"id": "recent", "recent": True, "tool": "codex", "private_transcript": "PRIVATE"},
                  {"id": "stale", "recent": False}]
        tasks = [{"id": "open", "status": "active", "title": "task", "description": "PRIVATE"},
                 {"id": "done", "status": "done"}]
        with patch.object(self.bridge, "_run", side_effect=[agents, tasks]) as run:
            result = self.bridge.snapshot()
        self.assertEqual([c.args for c in run.call_args_list], [("agents",), ("tasks",)])
        self.assertEqual([a["id"] for a in result["agents"]], ["recent"])
        self.assertEqual([t["id"] for t in result["tasks"]], ["open"])
        self.assertNotIn("PRIVATE", json.dumps(result))

    def test_snapshot_caps_results(self):
        with patch.object(self.bridge, "_run", side_effect=[[{"id": str(i), "recent": True} for i in range(200)], []]):
            self.assertEqual(len(self.bridge.snapshot()["agents"]), 100)

    def test_summary_publication_is_bounded_and_sanitized(self):
        for text in ("Bearer secret", "api_key=secret", "token:secret", "-----BEGIN PRIVATE KEY-----", "x" * 5000):
            with self.subTest(text=text), self.assertRaises(ValueError):
                self.bridge.publish("topic", text)
        with patch.object(self.bridge, "_run", return_value={"id": "message-1", "sender": "macbook-example", "topic": "topic", "text": "never return"}) as run:
            result = self.bridge.publish("topic", "Completed with 12 passing tests")
        self.assertEqual(result, {"id": "message-1", "topic": "topic"})
        self.assertEqual(run.call_args.args[0], "send")


class PersistentRegistrationTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(); self.addCleanup(self.temp.cleanup)
        self.receipt = Path(self.temp.name) / "registration.json"
        self.agents = []
        self.commands = []

    def execute(self, *args):
        self.commands.append(args)
        if args[0] == "protocol":
            return {"protocol": "fixture"}
        if args[0] == "agents":
            return self.agents
        if args[0] == "register":
            self.assertEqual(json.loads(self.receipt.read_text())["phase"], "intent")
            row = {"id": args[args.index("--agent") + 1], "project": args[args.index("--project") + 1],
                   "thread": args[args.index("--thread") + 1], "tool": "swarmhub"}
            self.agents.append(row)
            return row
        raise AssertionError("Unexpected command")

    def test_restart_reuses_confirmed_registration_without_new_mutation(self):
        first = HubBridge("/private/launcher.py")
        with patch.object(first, "_run", side_effect=self.execute):
            agent_id = first.register_persistent("SwarmHub", "stable-worker-thread", self.receipt)
        second = HubBridge("/private/launcher.py")
        with patch.object(second, "_run", side_effect=self.execute):
            self.assertEqual(second.register_persistent("SwarmHub", "different-process-thread", self.receipt), agent_id)
        self.assertEqual(sum(command[0] == "register" for command in self.commands), 1)
        self.assertEqual(json.loads(self.receipt.read_text())["thread"], "stable-worker-thread")
        self.assertEqual(self.receipt.stat().st_mode & 0o077, 0)

    def test_lost_response_is_reconciled_from_shared_registration(self):
        def lost(*args):
            value = self.execute(*args)
            if args[0] == "register":
                raise HubError("transport outcome unknown")
            return value
        first = HubBridge("/private/launcher.py")
        with patch.object(first, "_run", side_effect=lost), self.assertRaises(HubError):
            first.register_persistent("SwarmHub", "worker-thread", self.receipt)
        self.assertEqual(json.loads(self.receipt.read_text())["phase"], "intent")
        second = HubBridge("/private/launcher.py")
        with patch.object(second, "_run", side_effect=self.execute):
            second.register_persistent("SwarmHub", "new-process", self.receipt)
        self.assertEqual(sum(command[0] == "register" for command in self.commands), 1)
        self.assertEqual(json.loads(self.receipt.read_text())["phase"], "confirmed")

    def test_unknown_outcome_is_never_blindly_retried(self):
        def unknown(*args):
            if args[0] == "register":
                self.commands.append(args)
                raise HubError("unknown publication")
            return self.execute(*args)
        for thread in ("first-process", "second-process"):
            bridge = HubBridge("/private/launcher.py")
            with patch.object(bridge, "_run", side_effect=unknown), self.assertRaises(HubError):
                bridge.register_persistent("SwarmHub", thread, self.receipt)
        self.assertEqual(sum(command[0] == "register" for command in self.commands), 1)

    def test_failed_read_before_intent_can_recover_without_ambiguous_write(self):
        bridge = HubBridge("/private/launcher.py")
        with patch.object(bridge, "_run", side_effect=HubError("access denied")), self.assertRaises(HubError):
            bridge.register_persistent("SwarmHub", "worker-thread", self.receipt)
        self.assertEqual(json.loads(self.receipt.read_text())["phase"], "prepared")
        with patch.object(bridge, "_run", side_effect=self.execute):
            bridge.register_persistent("SwarmHub", "later-process", self.receipt)
        self.assertEqual(sum(command[0] == "register" for command in self.commands), 1)


class WorkerHubStartupTests(unittest.TestCase):
    def test_hub_outage_preserves_controller_visibility_and_only_independent_projects(self):
        from swarmhub.worker import Worker
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory); key = root / "worker.key"; key.write_text("fixture-worker-key-1234567890"); key.chmod(0o600)
            worker = Worker({"id": "fixture", "machine": "macbook", "controller": "http://127.0.0.1:8787", "token_file": str(key),
                "state_dir": str(root / "state"), "harnesses": {"codex": {}}, "hub": {"launcher": "/private/launcher.py"},
                "projects": {"shared": {"root": str(root), "hub_resource": "fixture:shared"}, "independent": {"root": str(root)}}})
            with patch("swarmhub.worker.resolve_binary", return_value="codex"), patch.object(worker, "_request", return_value={"ok": True}) as request, patch("swarmhub.hub.HubBridge.register_persistent", side_effect=HubError("access denied")):
                worker.register()
            advertised = request.call_args_list[0].args[1]
            self.assertEqual(advertised["projects"], ["independent"])
            self.assertIn("hub-unavailable", advertised["capabilities"])
            self.assertFalse(worker._hub_ready)


if __name__ == "__main__":
    unittest.main()
