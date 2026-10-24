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
        self.assertEqual({t["name"] for t in tools}, {"submit_task", "submit_plan", "run_status", "ask_run", "follow_up_run", "list_nodes", "register_node", "set_node_enabled", "usage",
            "list_projects", "list_cards", "create_card", "card_status", "move_card", "set_card_mode", "set_card_ci_autofix", "project_branches", "deregister_node",
            "list_brainstorms", "create_brainstorm", "brainstorm_status", "message_brainstorm", "save_brainstorm_plan", "list_trash",
            "workspace_status", "live_agents", "agent_transcript", "steer_agent"})
        for tool in tools:
            self.assertFalse(tool["inputSchema"]["additionalProperties"])

    def test_brainstorm_tools_keep_execution_commit_and_deletion_with_the_owner(self):
        self.initialize()
        cases = [
            ('list_brainstorms', {'project': 'demo'}, ('/api/v1/brainstorms?project=demo',)),
            ('list_trash', {'project': 'demo'}, ('/api/v1/trash?project=demo',)),
            ('brainstorm_status', {'draft_id': 'brainstorm-1'}, ('/api/v1/brainstorms/brainstorm-1',)),
            ('create_brainstorm', {'project': 'demo', 'idea': 'Explore a feature', 'idempotency_key': 'draft-once'},
             ('/api/v1/brainstorms', {'project': 'demo', 'idea': 'Explore a feature', 'idempotency_key': 'draft-once'})),
        ]
        for name, arguments, expected in cases:
            with self.subTest(name=name):
                self.client.request.reset_mock()
                response = self.request('tools/call', {'name': name, 'arguments': arguments})
                self.assertFalse(response['result']['isError'])
                self.client.request.assert_called_once_with(*expected)
        for name in ('commit_brainstorm', 'delete_card', 'restore_card'):
            self.assertEqual(self.request('tools/call', {'name': name, 'arguments': {}})['error']['code'], -32602)

    def test_live_tools_read_and_steer_through_scoped_endpoints(self):
        self.initialize()
        cases = [
            ('workspace_status', {'project': 'demo'}, ('/api/v1/ask', {'text': 'status', 'project': 'demo'})),
            ('live_agents', {}, ('/api/v1/live',)),
            ('agent_transcript', {'job_id': 'job-1', 'after': 7}, ('/api/v1/jobs/job-1/transcript?after=7',)),
            ('steer_agent', {'job_id': 'job-1', 'text': 'Focus on tests', 'mode': 'interrupt', 'idempotency_key': 'steer-once'},
             ('/api/v1/jobs/job-1/steer', {'text': 'Focus on tests', 'mode': 'interrupt', 'idempotency_key': 'steer-once'})),
        ]
        for name, arguments, expected in cases:
            with self.subTest(name=name):
                self.client.request.reset_mock()
                response = self.request('tools/call', {'name': name, 'arguments': arguments})
                self.assertFalse(response['result']['isError'])
                self.client.request.assert_called_once_with(*expected)
        invalid = self.request('tools/call', {'name': 'steer_agent', 'arguments': {'job_id': 'job-1', 'text': 'x', 'mode': 'later', 'idempotency_key': 'k'}})
        self.assertEqual(invalid['error']['code'], -32602)

    def test_brainstorm_answers_are_bounded_unique_and_preserve_revision_and_key(self):
        self.initialize()
        arguments = {'draft_id': 'brainstorm-1', 'revision': 3, 'idempotency_key': 'same-answer', 'answers': [
            {'question_id': 'storage', 'text': 'local'}, {'question_id': 'platforms', 'choices': ['phone', 'desktop']}]}
        response = self.request('tools/call', {'name': 'message_brainstorm', 'arguments': arguments})
        self.assertFalse(response['result']['isError'])
        self.client.request.assert_called_once_with('/api/v1/brainstorms/brainstorm-1/messages', {
            'revision': 3, 'idempotency_key': 'same-answer', 'answers': {'storage': 'local', 'platforms': ['phone', 'desktop']}})
        for answers in ([{'question_id': 'storage'}], [{'question_id': 'storage', 'text': 'x', 'choices': ['a']}],
                        [{'question_id': 'storage', 'text': 'x'}, {'question_id': 'storage', 'text': 'y'}]):
            self.client.request.reset_mock()
            invalid = self.request('tools/call', {'name': 'message_brainstorm', 'arguments': {**arguments, 'answers': answers}})
            self.assertEqual(invalid['error']['code'], -32602)
            self.client.request.assert_not_called()

    def test_edited_brainstorm_plan_is_saved_without_executable_harness_or_commit(self):
        self.initialize()
        plan = {'summary': 'Agreed work', 'tasks': [{'id': 'one', 'title': 'One task', 'prompt': 'Implement agreed behavior',
            'depends_on': [], 'acceptance_criteria': ['Works on a phone']}]}
        arguments = {'draft_id': 'brainstorm-1', 'revision': 4, 'plan': plan, 'idempotency_key': 'save-once'}
        response = self.request('tools/call', {'name': 'save_brainstorm_plan', 'arguments': arguments})
        self.assertFalse(response['result']['isError'])
        self.client.request.assert_called_once_with('/api/v1/brainstorms/brainstorm-1', {
            'revision': 4, 'plan': plan, 'idempotency_key': 'save-once'})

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
            ("ask_run", {"run_id": "run-1", "text": "merge results"}, ("/api/v1/runs/run-1/messages", {"kind": "question", "text": "merge results"})),
            ("follow_up_run", {"run_id": "run-1", "kind": "merge", "text": "merge results", "idempotency_key": "same-action"},
             ("/api/v1/runs/run-1/messages", {"kind": "merge", "text": "merge results", "idempotency_key": "same-action"})),
            ("list_nodes", {}, ("/api/v1/nodes",)),
            ("register_node", {"id": "node-1", "machine": "ubuntu", "projects": ["demo"]}, ("/api/v1/nodes", {"id": "node-1", "machine": "ubuntu", "projects": ["demo"]})),
            ("set_node_enabled", {"id": "node-1", "enabled": False}, ("/api/v1/nodes/node-1", {"enabled": False})),
            ("usage", {}, ("/api/v1/usage",)),
        ]
        for name, args, call in cases:
            with self.subTest(name=name):
                self.request("tools/call", {"name": name, "arguments": args})
                self.assertEqual(self.client.request.call_args.args, call)

    def test_list_cards_pagination_is_optional_and_preserves_server_cursor_and_active_cards(self):
        self.initialize()
        response = {"cards": [{"id": "card-" + str(i)} for i in range(104)], "total": 1000,
                    "history_total": 996, "next_cursor": "100"}
        self.client.request.return_value = response
        result = self.request("tools/call", {"name": "list_cards", "arguments": {"project": "demo", "cursor": "0", "limit": 100}})
        self.client.request.assert_called_once_with("/api/v1/board?project=demo&cursor=0&limit=100")
        value = json.loads(result["result"]["content"][0]["text"])
        self.assertEqual(len(value["cards"]), 104)
        self.assertEqual(value["next_cursor"], "100")
        self.assertEqual(value["history_total"], 996)
        self.request("tools/call", {"name": "list_cards", "arguments": {"cursor": value["next_cursor"], "limit": 25}})
        self.assertEqual(self.client.request.call_args.args, ("/api/v1/board?cursor=100&limit=25",))

    def test_list_cards_rejects_unbounded_or_noncanonical_query_values(self):
        self.initialize()
        for arguments in ({"cursor": "-1"}, {"cursor": "1&limit=100"}, {"cursor": "1000001"}, {"cursor": "01"},
                          {"cursor": 1}, {"project": "../private"}, {"limit": 0}, {"limit": 101},
                          {"limit": True}, {"limit": "100"}, {"limit": 1.5}, {"unknown": "value"}):
            with self.subTest(arguments=arguments):
                result = self.request("tools/call", {"name": "list_cards", "arguments": arguments})
                self.assertEqual(result["error"]["code"], -32602)
        self.client.request.assert_not_called()

    def test_list_cards_can_hide_history_and_search_only_via_board_query(self):
        self.initialize()
        self.client.request.return_value = {"cards": [{"id": "active"}], "total": 12, "history_total": 11, "next_cursor": "0"}
        result = self.request("tools/call", {"name": "list_cards", "arguments": {
            "project": "demo", "include_history": False, "search": "  review & merge? β  "}})
        self.client.request.assert_called_once_with("/api/v1/board?project=demo&history=0&q=review+%26+merge%3F+%CE%B2")
        value = json.loads(result["result"]["content"][0]["text"])
        self.assertEqual(value["next_cursor"], "0")
        self.assertEqual(value["history_total"], 11)
        self.request("tools/call", {"name": "list_cards", "arguments": {
            "include_history": True, "cursor": value["next_cursor"], "search": "%_*"}})
        self.assertEqual(self.client.request.call_args.args, ("/api/v1/board?cursor=0&history=1&q=%25_%2A",))

    def test_list_cards_search_and_history_arguments_remain_typed_and_bounded(self):
        self.initialize()
        for arguments in ({"include_history": "false"}, {"include_history": 0}, {"history": "0"}, {"q": "text"},
                          {"search": ""}, {"search": "   "}, {"search": "x" * 201}, {"search": "line\ntext"},
                          {"search": "text\tvalue"}, {"search": {"path": "/v1/sessions"}}):
            with self.subTest(arguments=arguments):
                result = self.request("tools/call", {"name": "list_cards", "arguments": arguments})
                self.assertEqual(result["error"]["code"], -32602)
        self.client.request.assert_not_called()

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

    def test_bridge_event_bound_keeps_latest_job_receipts_and_sets_truncation(self):
        self.initialize()
        events = [{"id": index, "kind": "worker.progress"} for index in range(130)]
        events[-2].update(kind="job.started", data={"job_id": "latest-job"})
        events[-1].update(kind="job.succeeded", data={"job_id": "latest-job"})
        self.client.request.return_value = {"id": "run-fixture", "events": events, "events_truncated": False,
                                           "other_list": list(range(130))}
        response = self.request("tools/call", {"name": "run_status", "arguments": {"run_id": "run-fixture"}})
        value = json.loads(response["result"]["content"][0]["text"])
        self.assertEqual([event["id"] for event in value["events"]], list(range(30, 130)))
        self.assertEqual([event["kind"] for event in value["events"][-2:]], ["job.started", "job.succeeded"])
        self.assertTrue(value["events_truncated"])
        self.assertEqual(value["other_list"], list(range(100)))
        self.assertEqual(len(events), 130)

    def test_client_preserves_server_truncation_and_double_sanitizing_keeps_latest_events(self):
        from swarmhub.brain_mcp import _safe
        with tempfile.TemporaryDirectory() as directory:
            key = Path(directory) / "key"; key.write_text("private-controller-token-123456789"); key.chmod(0o600)
            client = Client({"controller": "http://127.0.0.1:8787", "token_file": str(key)})
            original = {"events": [{"id": i} for i in range(500)], "events_truncated": True}
            with patch.object(client.opener, "open", return_value=io.BytesIO(json.dumps(original).encode())):
                value = client.request("/api/v1/runs/run-fixture")
            self.assertEqual([event["id"] for event in value["events"]], list(range(400, 500)))
            self.assertTrue(value["events_truncated"])
            self.assertEqual(_safe(value), value)
        short = _safe({"events": [{"id": 1}], "events_truncated": True})
        self.assertTrue(short["events_truncated"])
        self.assertEqual(short["events"], [{"id": 1}])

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

    def test_client_allows_only_strict_board_get_query_and_reencodes_fields(self):
        with tempfile.TemporaryDirectory() as directory:
            key = Path(directory) / "key"; key.write_text("private-controller-token-123456789"); key.chmod(0o600)
            client = Client({"controller": "http://127.0.0.1:8787", "token_file": str(key)})
            response = {"cards": [{"id": "card-" + str(i)} for i in range(104)], "next_cursor": "100"}
            with patch.object(client.opener, "open", return_value=io.BytesIO(json.dumps(response).encode())) as opened:
                result = client.request("/api/v1/board?limit=100&%70roject=demo&cursor=0", method="GET")
            self.assertEqual(opened.call_args.args[0].full_url, "http://127.0.0.1:8787/api/v1/board?project=demo&cursor=0&limit=100")
            self.assertEqual(len(result["cards"]), 104)
            self.assertEqual(result["next_cursor"], "100")
            invalid = ["/api/v1/board?", "/api/v1/board?project=demo&project=other", "/api/v1/board?cursor=0&cursor=1",
                "/api/v1/board?limit=100&limit=1", "/api/v1/board?limit=0", "/api/v1/board?limit=101",
                "/api/v1/board?limit=true", "/api/v1/board?cursor=-1", "/api/v1/board?cursor=1e3",
                "/api/v1/board?cursor=1000001", "/api/v1/board?project=demo%26limit%3D100", "/api/v1/board?token=private",
                "/api/v1/board?project=demo#fragment", "/api/v1/board?project=demo%0Aheader", "/api/v1/board?project=../private",
                "/api/v1/board/?cursor=0", "/api/v1/snapshot?cursor=0", "/api/v1/runs/run-id?limit=100"]
            with patch.object(client.opener, "open") as opened:
                for path in invalid:
                    with self.subTest(path=path), self.assertRaises(ValueError):
                        client.request(path)
                for method, body in (("POST", None), ("DELETE", None), (None, {}), ("GET", {})):
                    with self.subTest(method=method, body=body), self.assertRaises(ValueError):
                        client.request("/api/v1/board?cursor=0", body, method)
            opened.assert_not_called()

    def test_client_history_and_search_queries_never_expand_to_private_api(self):
        with tempfile.TemporaryDirectory() as directory:
            key = Path(directory) / "key"; key.write_text("private-controller-token-123456789"); key.chmod(0o600)
            client = Client({"controller": "http://127.0.0.1:8787", "token_file": str(key)})
            with patch.object(client.opener, "open", return_value=io.BytesIO(b'{"cards":[],"next_cursor":"0"}')) as opened:
                result = client.request("/api/v1/board?q=++review+%26+merge%3F+%CE%B2++&history=0&limit=100&cursor=0&project=demo")
            self.assertEqual(opened.call_args.args[0].full_url,
                "http://127.0.0.1:8787/api/v1/board?project=demo&cursor=0&limit=100&history=0&q=review+%26+merge%3F+%CE%B2")
            self.assertEqual(result["next_cursor"], "0")
            invalid = ["/api/v1/board?history=true", "/api/v1/board?history=2", "/api/v1/board?history=", "/api/v1/board?history=0&history=1",
                "/api/v1/board?q=one&q=two", "/api/v1/board?q=", "/api/v1/board?q=+++", "/api/v1/board?q=" + "x" * 201,
                "/api/v1/board?q=line%0Atext", "/api/v1/board?q=text%09value", "/api/v1/board?archive=private&q=text",
                "/api/v1/sessions?q=text&history=1", "/v1/sessions?q=text", "/api/v1/runs/run-1/messages?q=private"]
            with patch.object(client.opener, "open") as opened:
                for path in invalid:
                    with self.subTest(path=path), self.assertRaises(ValueError):
                        client.request(path)
            opened.assert_not_called()


if __name__ == "__main__":
    unittest.main()
