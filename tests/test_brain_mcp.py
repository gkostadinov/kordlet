import io
import json
from pathlib import Path
import tempfile
import unittest
from unittest.mock import Mock, patch
import urllib.error

from swarmhub.brain_mcp import BrainMCP, Client, ControllerError, MAX_LINE, serve


class BrainMCPTests(unittest.TestCase):
    def setUp(self):
        self.client = Mock()
        self.client.request.return_value = {"ok": True}
        self.server = BrainMCP(self.client)

    def request(self, method, params=None, request_id=1):
        return self.server.handle({"jsonrpc": "2.0", "id": request_id, "method": method, "params": params or {}})

    def initialize(self, version="2025-03-26"):
        result = self.request("initialize", {"protocolVersion": version, "clientInfo": {"name": "test", "version": "1"}, "capabilities": {}})
        self.server.handle({"jsonrpc": "2.0", "method": "notifications/initialized"})
        return result

    def test_protocol_negotiation_and_notifications(self):
        self.assertEqual(self.initialize("2024-11-05")["result"]["protocolVersion"], "2024-11-05")
        self.assertEqual(self.request("ping")["result"], {})
        self.assertIsNone(self.server.handle({"jsonrpc": "2.0", "method": "notifications/cancelled", "params": {"requestId": 99}}))
        self.assertEqual(self.request("initialize")["error"]["code"], -32600)

    def test_calls_before_handshake_are_rejected(self):
        self.assertEqual(self.request("tools/list")["error"]["code"], -32002)
        self.client.request.assert_not_called()

    def test_only_bounded_named_tools_are_exposed(self):
        self.initialize()
        tools = self.request("tools/list")["result"]["tools"]
        self.assertEqual({t["name"] for t in tools}, {"submit_task", "submit_plan", "run_status", "ask_run", "list_nodes", "register_node", "set_node_enabled", "usage",
            "list_projects", "list_cards", "create_card", "card_status", "move_card", "set_card_mode", "project_branches", "deregister_node"})
        for tool in tools:
            self.assertFalse(tool["inputSchema"]["additionalProperties"])

    def test_submit_includes_idempotency_and_external_source(self):
        self.initialize()
        arguments = {"project": "demo", "idea": "Implement feature", "brain_harness": "claude", "idempotency_key": "logical-request"}
        result = self.request("tools/call", {"name": "submit_task", "arguments": arguments})
        self.assertFalse(result["result"]["isError"])
        self.client.request.assert_called_once_with("/api/v1/runs", {**arguments, "source": "external-brain-mcp"})

    def test_all_tools_map_only_to_their_fixed_controller_routes(self):
        self.initialize()
        cases = [
            ("list_projects", {}, ("/api/v1/snapshot",)),
            ("list_cards", {}, ("/api/v1/board",)),
            ("card_status", {"card_id": "card-1"}, ("/api/v1/cards/card-1",)),
            ("move_card", {"card_id": "card-1", "lane": "test"}, ("/api/v1/cards/card-1/move", {"lane": "test"})),
            ("set_card_mode", {"card_id": "card-1", "autopilot": False}, ("/api/v1/cards/card-1", {"autopilot": False})),
            ("project_branches", {"project": "demo"}, ("/api/v1/projects/demo/branches",)),
            ("run_status", {"run_id": "run-1"}, ("/api/v1/runs/run-1",)),
            ("ask_run", {"run_id": "run-1", "text": "details"}, ("/api/v1/runs/run-1/messages", {"text": "details"})),
            ("list_nodes", {}, ("/api/v1/nodes",)),
            ("register_node", {"id": "node-1", "machine": "ubuntu", "projects": ["demo"]}, ("/api/v1/nodes", {"id": "node-1", "machine": "ubuntu", "projects": ["demo"]})),
            ("set_node_enabled", {"id": "node-1", "enabled": False}, ("/api/v1/nodes/node-1", {"enabled": False})),
            ("usage", {}, ("/api/v1/usage",)),
        ]
        for name, args, call in cases:
            with self.subTest(name=name):
                self.request("tools/call", {"name": name, "arguments": args})
                self.assertEqual(self.client.request.call_args.args, call)

    def test_brain_can_revoke_an_idle_node_through_fixed_delete_route(self):
        self.initialize()
        result = self.request("tools/call", {"name": "deregister_node", "arguments": {"id": "node-1"}})
        self.assertFalse(result["result"]["isError"])
        self.client.request.assert_called_once_with("/api/v1/nodes/node-1", method="DELETE")

    def test_external_brain_can_create_a_board_card_without_another_planner(self):
        self.initialize()
        plan = {"summary": "Two harnesses", "tasks": [
            {"id": "feature", "title": "Feature", "prompt": "Implement", "harness": "claude", "depends_on": []}]}
        args = {"project": "demo", "description": "Build feature", "idempotency_key": "external-board",
                "base_commit": "a" * 40, "external_plan": plan}
        result = self.request("tools/call", {"name": "create_card", "arguments": args})
        self.assertFalse(result["result"]["isError"])
        self.client.request.assert_called_once_with("/api/v1/cards", args)

    def test_numeric_token_evidence_is_preserved_while_secret_strings_are_redacted(self):
        from swarmhub.brain_mcp import _safe
        self.assertEqual(_safe({"input_tokens": 320, "access_token": "private", "token_file": "/private/key"}),
                         {"input_tokens": 320, "access_token": "[redacted]", "token_file": "[redacted]"})

    def test_submit_plan_preserves_explicit_dag_and_external_brain(self):
        self.initialize()
        plan = {"summary": "Implement small feature", "tasks": [{"id": "feature", "title": "Implement", "prompt": "Authorized scope", "harness": "claude", "depends_on": []}]}
        args = {"project": "demo", "idea": "Feature", "brain_harness": "codex", "base_commit": "a" * 40,
                "plan": plan, "idempotency_key": "same-plan"}
        result = self.request("tools/call", {"name": "submit_plan", "arguments": args})
        self.assertFalse(result["result"]["isError"])
        path, body = self.client.request.call_args.args
        self.assertEqual(path, "/api/v1/runs")
        self.assertEqual(body["external_plan"], plan)
        self.assertNotIn("plan", body)
        self.assertEqual(body["brain_harness"], "codex")
        args["base_commit"] = "INVALID" * 6
        self.assertEqual(self.request("tools/call", {"name": "submit_plan", "arguments": args})["error"]["code"], -32602)

    def test_invalid_arguments_cannot_construct_paths_or_shell_commands(self):
        self.initialize()
        for name, arguments in [("run_status", {"run_id": "../tokens"}), ("set_node_enabled", {"id": "a", "enabled": "true"}),
                                ("submit_task", {"project": "demo", "idea": "task"}), ("usage", {"shell": "echo secret"}), ([], {})]:
            with self.subTest(name=name):
                self.assertEqual(self.request("tools/call", {"name": name, "arguments": arguments})["error"]["code"], -32602)
        self.client.request.assert_not_called()

    def test_controller_rejection_is_a_tool_error(self):
        self.initialize()
        self.client.request.side_effect = ControllerError("Controller rejected request (HTTP 403)")
        result = self.request("tools/call", {"name": "usage"})
        self.assertTrue(result["result"]["isError"])

    def test_stdout_is_newline_json_only_and_notifications_have_no_response(self):
        messages = [{"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
            "protocolVersion": "2025-03-26", "clientInfo": {"name": "test"}, "capabilities": {}}},
            {"jsonrpc": "2.0", "method": "notifications/initialized"},
            {"jsonrpc": "2.0", "id": 2, "method": "tools/list"}]
        output = io.StringIO()
        serve(self.server, io.BytesIO("\n".join(json.dumps(m) for m in messages).encode()), output)
        lines = output.getvalue().splitlines()
        self.assertEqual(len(lines), 2)
        self.assertEqual([json.loads(line)["id"] for line in lines], [1, 2])

    def test_oversized_input_stops_without_executing_later_text(self):
        output = io.StringIO()
        serve(self.server, io.BytesIO(b"x" * (MAX_LINE + 1) + b"\n{}\n"), output)
        self.assertEqual(len(output.getvalue().splitlines()), 1)
        self.client.request.assert_not_called()

    def test_client_redacts_raw_secrets_and_limits_remote_transport(self):
        with tempfile.TemporaryDirectory() as directory:
            key = Path(directory) / "key"
            token = "private-controller-token-123456789"
            key.write_text(token)
            key.chmod(0o600)
            client = Client({"controller": "http://127.0.0.1:8787", "token_file": str(key)})
            reply = {"token": token, "text": "result " + token, "credential_path": "/private/node.json"}
            with patch.object(client.opener, "open", return_value=io.BytesIO(json.dumps(reply).encode())):
                result = client.request("/api/v1/nodes")
            self.assertNotIn(token, json.dumps(result))
            self.assertEqual(result["credential_path"], "/private/node.json")
            with self.assertRaises(ValueError):
                Client({"controller": "http://remote.example", "token_file": str(key)})
            error = urllib.error.HTTPError("http://127.0.0.1:8787", 403, "PRIVATE", {}, io.BytesIO(b"PRIVATE"))
            with patch.object(client.opener, "open", side_effect=error):
                with self.assertRaises(ControllerError) as caught:
                    client.request("/api/v1/nodes")
            self.assertNotIn("PRIVATE", str(caught.exception))


if __name__ == "__main__":
    unittest.main()
