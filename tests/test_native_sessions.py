"""Native session transports: codex app-server (JSON-RPC) and Claude stream-json input.

The fakes speak the wire shapes recorded from codex-cli 0.164 and Claude Code
2.1.310 (see docs/live.md); every request a fake receives is logged for asserts.
"""
import json
import os
from pathlib import Path
import sys
import tempfile
import threading
import time
import unittest
from unittest.mock import patch

from swarmhub.adapters import (StdinFeed, _drop_nulls, _plan_schema, build_command, harness_transport, run_harness,
                               run_process, strict_schema)

THREAD = "01a17006-c0ef-7270-a43b-11e70c2ca6ab"

FAKE_CODEX = r'''#!{python}
import json, sys, time
from pathlib import Path
LOG = Path(__file__).with_suffix(".log")
args = sys.argv[1:]
MODE = Path(__file__).with_suffix(".mode").read_text().strip() if Path(__file__).with_suffix(".mode").exists() else ""
if args[:2] == ["app-server", "--help"]:
    print("Run the app server\n\nUsage: codex app-server [OPTIONS] [COMMAND]"); sys.exit(0)
if args[:1] == ["exec"]:
    with LOG.open("a") as f: f.write(json.dumps({{"exec": args}}) + "\n")
    sys.stdin.read()
    for e in [{{"type": "thread.started", "thread_id": "exec-thread-1"}},
              {{"type": "item.completed", "item": {{"id": "item_0", "type": "agent_message", "text": "exec fallback answer"}}}},
              {{"type": "turn.completed", "usage": {{"input_tokens": 3, "output_tokens": 1}}}}]:
        print(json.dumps(e), flush=True)
    sys.exit(0)
assert args == ["app-server"], args
def send(value): print(json.dumps(value), flush=True)
def note(method, params, turn=None): send({{"method": method, "params": params}})
turns, waiting, active = 0, None, None
for raw in sys.stdin:
    msg = json.loads(raw)
    with LOG.open("a") as f: f.write(raw)
    method, params, rid = msg.get("method"), msg.get("params") or {{}}, msg.get("id")
    if method == "initialize":
        send({{"id": rid, "result": {{"userAgent": "fake"}}}})
    elif method == "project/list":
        projects = Path(__file__).with_suffix(".projects")
        if MODE == "project-error" or not projects.exists():
            send({{"id": rid, "error": {{"code": -32600, "message": "experimental API not enabled"}}}}); continue
        send({{"id": rid, "result": {{"data": json.loads(projects.read_text()), "nextCursor": None}}}})
    elif method == "thread/start":
        if MODE == "thread-fail" or MODE == "project-refused" and params.get("projectId"):
            send({{"id": rid, "error": {{"code": -32603, "message": "no thread for you"}}}}); continue
        send({{"id": rid, "result": {{"thread": {{"id": "{thread}", "source": "vscode"}}}}}})
        note("thread/started", {{"thread": {{"id": "{thread}"}}}})
    elif method == "thread/name/set":
        send({{"id": rid, "result": {{}}}})
    elif method == "turn/start":
        turns += 1
        active = "turn-%d" % turns
        text = params["input"][0]["text"]
        send({{"id": rid, "result": {{"turn": {{"id": active, "status": "inProgress", "items": []}}}}}})
        note("turn/started", {{"threadId": "{thread}", "turn": {{"id": active, "status": "inProgress"}}}})
        if MODE == "approval" and turns == 1:
            send({{"id": "srv-1", "method": "item/commandExecution/requestApproval", "params": {{"threadId": "{thread}"}}}})
        note("item/started", {{"threadId": "{thread}", "turnId": active, "item": {{"type": "commandExecution", "id": "exec-%d" % turns,
             "command": "/bin/zsh -lc 'npm test'", "status": "inProgress", "aggregatedOutput": None, "exitCode": None}}}})
        note("item/commandExecution/outputDelta", {{"threadId": "{thread}", "turnId": active, "itemId": "exec-%d" % turns, "delta": "running 3 tests\n"}})
        note("turn/plan/updated", {{"threadId": "{thread}", "turnId": active, "plan": [{{"step": "Run tests", "status": "completed"}}, {{"step": "Report", "status": "inProgress"}}]}})
        if "WAIT" in text:
            waiting = text; continue
        if MODE == "helpers":
            # A helper agent's own thread reports and finishes before the main answer.
            note("turn/started", {{"threadId": "helper-thread", "turn": {{"id": "helper-turn", "status": "inProgress"}}}})
            note("item/completed", {{"threadId": "helper-thread", "turnId": "helper-turn", "item": {{"type": "agentMessage", "id": "helper-msg", "text": "Helper review: not approved"}}}})
            note("thread/tokenUsage/updated", {{"threadId": "helper-thread", "turnId": "helper-turn", "tokenUsage": {{"total": {{"inputTokens": 9999, "cachedInputTokens": 0,
                 "outputTokens": 9999, "reasoningOutputTokens": 0, "totalTokens": 19998}}, "last": {{}}}}}})
            note("turn/completed", {{"threadId": "helper-thread", "turn": {{"id": "helper-turn", "status": "completed", "items": []}}}})
            time.sleep(0.2)
        note("item/completed", {{"threadId": "{thread}", "turnId": active, "item": {{"type": "commandExecution", "id": "exec-%d" % turns,
             "command": "/bin/zsh -lc 'npm test'", "status": "completed", "aggregatedOutput": "3 passing\n", "exitCode": 0}}}})
        answer = text.split("\n\n", 1)[-1] if turns > 1 else ("{{\"summary\":\"One\",\"tasks\":[{{\"id\":\"a\",\"title\":\"A\",\"prompt\":\"do a\",\"harness\":\"codex\",\"depends_on\":[],\"requirements\":null}}]}}" if params.get("outputSchema") else "first answer")
        note("item/agentMessage/delta", {{"threadId": "{thread}", "turnId": active, "itemId": "msg-%d" % turns, "delta": answer[:3]}})
        note("item/completed", {{"threadId": "{thread}", "turnId": active, "item": {{"type": "agentMessage", "id": "msg-%d" % turns, "text": answer, "phase": "final_answer"}}}})
        note("thread/tokenUsage/updated", {{"threadId": "{thread}", "turnId": active, "tokenUsage": {{"total": {{"inputTokens": 100 * turns, "cachedInputTokens": 10 * turns,
             "outputTokens": 5 * turns, "reasoningOutputTokens": 0, "totalTokens": 105 * turns}}, "last": {{}}}}}})
        note("turn/completed", {{"threadId": "{thread}", "turn": {{"id": active, "status": "completed", "items": []}}}})
        active = None
    elif method == "turn/steer":
        if active is None or params.get("expectedTurnId") != active:
            send({{"id": rid, "error": {{"code": -32600, "message": "no active turn to steer"}}}}); continue
        send({{"id": rid, "result": {{"turnId": active}}}})
        note("item/completed", {{"threadId": "{thread}", "turnId": active, "item": {{"type": "userMessage", "id": "u-1", "content": params["input"]}}}})
        note("item/completed", {{"threadId": "{thread}", "turnId": active, "item": {{"type": "commandExecution", "id": "exec-%d" % turns,
             "command": "/bin/zsh -lc 'npm test'", "status": "completed", "aggregatedOutput": "3 passing\n", "exitCode": 0}}}})
        note("item/completed", {{"threadId": "{thread}", "turnId": active, "item": {{"type": "agentMessage", "id": "msg-s", "text": "steered: " + params["input"][0]["text"]}}}})
        note("thread/tokenUsage/updated", {{"threadId": "{thread}", "turnId": active, "tokenUsage": {{"total": {{"inputTokens": 150, "cachedInputTokens": 0,
             "outputTokens": 7, "reasoningOutputTokens": 0, "totalTokens": 157}}, "last": {{}}}}}})
        note("turn/completed", {{"threadId": "{thread}", "turn": {{"id": active, "status": "completed"}}}})
        active = None
    elif method == "turn/interrupt":
        send({{"id": rid, "result": {{}}}})
        note("turn/completed", {{"threadId": "{thread}", "turn": {{"id": active, "status": "interrupted"}}}})
        active = None
    elif rid is not None and "method" not in msg:
        pass  # a reply to our server request (logged above)
'''

FAKE_CLAUDE = r'''#!{python}
import json, sys, uuid
from pathlib import Path
LOG = Path(__file__).with_suffix(".log")
MODE = Path(__file__).with_suffix(".mode").read_text().strip() if Path(__file__).with_suffix(".mode").exists() else ""
args = sys.argv[1:]
if "--help" in args:
    print("  -n, --name <name>  Set a display name\n  --input-format <format>\n  --replay-user-messages\n  --session-id <uuid>"); sys.exit(0)
with LOG.open("a") as f: f.write(json.dumps({{"argv": args}}) + "\n")
session = args[args.index("--session-id") + 1] if "--session-id" in args else args[args.index("--resume") + 1] if "--resume" in args else "print-session"
def emit(value):
    value.setdefault("session_id", session); print(json.dumps(value), flush=True)
if "--input-format" not in args:
    prompt = sys.stdin.read()
    emit({{"type": "system", "subtype": "init", "model": "fake"}})
    emit({{"type": "result", "subtype": "success", "result": "print mode answer", "usage": {{"input_tokens": 1, "output_tokens": 1}}}})
    sys.exit(0)
if MODE == "die":
    sys.exit(3)
turn, waiting = 0, False
def start_turn(text):
    global turn, waiting
    turn += 1
    emit({{"type": "system", "subtype": "init", "model": "fake", "tools": ["Bash"]}})
    emit({{"type": "assistant", "message": {{"id": "msg_%d" % turn, "content": [{{"type": "tool_use", "id": "toolu_%d" % turn, "name": "Bash", "input": {{"command": "npm test"}}}}]}}}})
    if "WAIT" in text:
        waiting = True; return
    finish("answer to: " + text.split("\n\n", 1)[-1])
def finish(text, error=False):
    global waiting
    waiting = False
    emit({{"type": "user", "message": {{"content": [{{"type": "tool_result", "tool_use_id": "toolu_%d" % turn, "content": "interrupted" if error else "ok"}}]}}}})
    if error:
        emit({{"type": "result", "subtype": "error_during_execution", "is_error": True, "result": "", "usage": {{"input_tokens": 1, "output_tokens": 0}}}})
    else:
        emit({{"type": "result", "subtype": "success", "result": text, "usage": {{"input_tokens": 10, "output_tokens": 2}}, "total_cost_usd": 0.01}})
for raw in sys.stdin:
    with LOG.open("a") as f: f.write(raw)
    msg = json.loads(raw)
    if msg["type"] == "control_request":
        request = msg["request"]
        if request["subtype"] == "remote_control":
            if MODE == "rc-fail":
                emit({{"type": "control_response", "response": {{"subtype": "error", "request_id": msg["request_id"], "error": "Remote Control is not enabled for this account"}}}})
            else:
                emit({{"type": "control_response", "response": {{"subtype": "success", "request_id": msg["request_id"], "response": {{
                    "session_url": "https://claude.ai/code/session_01FAKE", "connect_url": "https://claude.ai/code?environment=",
                    "environment_id": "", "bridge_epoch": 1, "bridge_session_id": "cse_01FAKE"}}}}}})
        elif request["subtype"] == "interrupt":
            emit({{"type": "control_response", "response": {{"subtype": "success", "request_id": msg["request_id"], "response": {{"still_queued": []}}}}}})
            if waiting:
                finish("", error=True)
        continue
    text = msg["message"]["content"][0]["text"]
    if turn:
        emit({{"type": "user", "isReplay": True, "uuid": msg.get("uuid"), "message": msg["message"]}})
    if waiting:
        finish("steered: " + text.split("\n\n", 1)[-1])
    else:
        start_turn(text)
'''


def source(*batches, delay=0.0):
    pending, started = [list(batch) for batch in batches], time.monotonic()
    def poll():
        if pending and time.monotonic() - started >= delay:
            return pending.pop(0)
        return []
    return poll


class NativeSessionTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.cwd = self.root / "work"
        self.cwd.mkdir()

    def fake(self, name, body, mode=""):
        path = self.root / name
        path.write_text(body.format(python=sys.executable, thread=THREAD))
        path.chmod(0o700)
        if mode:
            path.with_suffix(".mode").write_text(mode)
        return path

    def log(self, path):
        log = path.with_suffix(".log")
        return [json.loads(line) for line in log.read_text().splitlines()] if log.exists() else []

    def run_fake(self, harness, binary, stage, prompt, steering=None, **settings):
        events = []
        result = run_harness(harness, {"binary": str(binary), "_session_name": "Fix login", **settings}, prompt, self.cwd, stage, 120,
                             lambda kind, data: events.append((kind, data)), steering=steering)
        return result, [data for kind, data in events if kind == "transcript"], events

    @unittest.skipIf(os.name == "nt", "Executable script fixture requires POSIX shebang")
    def test_codex_app_server_queue_steer_is_native_turn_steer(self):
        codex = self.fake("codex", FAKE_CODEX)
        self.assertEqual(harness_transport("codex", {"binary": str(codex)}, "implement"), "app-server")
        steer = {"id": "steer-q", "text": "Also update the README", "mode": "queue"}
        result, transcript, events = self.run_fake("codex", codex, "implement", "Implement it WAIT", source([], [steer], delay=0.3),
                                                   model="gpt-5.5", reasoning_effort="low", permission_mode="workspace_write")
        self.assertTrue(result["ok"], result)
        self.assertIn("Also update the README", result["summary"])
        self.assertEqual((result["session_id"], result["session_persistent"]), (THREAD, True))
        self.assertEqual((result["data"]["transport"], result["data"]["steering_turns"]), ("app-server", 1))
        self.assertEqual(result["usage"], {"input_tokens": 150, "cached_input_tokens": 0, "output_tokens": 7, "reasoning_output_tokens": 0, "total_tokens": 157})
        requests = {entry.get("method"): entry for entry in self.log(codex) if "method" in entry}
        self.assertEqual(requests["initialize"]["params"]["clientInfo"]["name"], "kordlet")
        self.assertEqual({key: requests["thread/start"]["params"][key] for key in ("sandbox", "approvalPolicy", "ephemeral", "model", "cwd")},
                         {"sandbox": "workspace-write", "approvalPolicy": "never", "ephemeral": False, "model": "gpt-5.5", "cwd": str(self.cwd)})
        self.assertEqual(requests["thread/name/set"]["params"], {"threadId": THREAD, "name": "Kordlet Fix login · implement"})
        self.assertEqual(requests["turn/start"]["params"]["effort"], "low")
        self.assertNotIn("outputSchema", requests["turn/start"]["params"])
        self.assertEqual(requests["turn/steer"]["params"]["expectedTurnId"], "turn-1")
        self.assertIn("while you are working", requests["turn/steer"]["params"]["input"][0]["text"])
        self.assertEqual(len([entry for entry in self.log(codex) if entry.get("method") == "turn/start"]), 1)
        ack = [entry for entry in transcript if entry["id"] == "steer-steer-q"]
        self.assertEqual((ack[0]["kind"], ack[0]["turn"]), ("user", 1))
        tool = [entry for entry in transcript if entry["id"] == "exec-1"]
        self.assertEqual((tool[0]["status"], tool[-1]["status"], tool[-1]["output"]), ("running", "ok", "3 passing\n"))
        self.assertIn("running 3 tests", "".join(entry.get("output", "") for entry in tool))
        self.assertEqual([entry["items"] for entry in transcript if entry["kind"] == "todo"][0],
                         [{"text": "Run tests", "done": True}, {"text": "Report", "done": False}])
        self.assertEqual([data for kind, data in events if kind == "session.started"], [{"harness": "codex", "session_id": THREAD}])

    @unittest.skipIf(os.name == "nt", "Executable script fixture requires POSIX shebang")
    def test_codex_helper_threads_never_end_the_session_or_supply_its_answer(self):
        codex = self.fake("codex", FAKE_CODEX, mode="helpers")
        result, transcript, _ = self.run_fake("codex", codex, "implement", "Implement it")
        self.assertTrue(result["ok"], result)
        self.assertEqual(result["summary"], "first answer")
        self.assertEqual(result["usage"]["input_tokens"], 100)
        self.assertNotIn("helper-msg", {entry["id"] for entry in transcript})
        self.assertEqual([entry["status"] for entry in transcript if entry["id"] == "exec-1"][-1], "ok")

    @unittest.skipIf(os.name == "nt", "Executable script fixture requires POSIX shebang")
    def test_codex_interrupt_uses_turn_interrupt_then_a_new_turn_on_the_same_thread(self):
        codex = self.fake("codex", FAKE_CODEX)
        steer = {"id": "steer-i", "text": "Stop and do the beta file", "mode": "interrupt"}
        result, transcript, _ = self.run_fake("codex", codex, "implement", "Implement alpha WAIT", source([], [steer], delay=0.3))
        self.assertTrue(result["ok"], result)
        self.assertIn("Stop and do the beta file", result["summary"])
        methods = [entry.get("method") for entry in self.log(codex) if "method" in entry]
        self.assertEqual(methods[methods.index("turn/interrupt"):], ["turn/interrupt", "turn/start"])
        second = [entry for entry in self.log(codex) if entry.get("method") == "turn/start"][1]
        self.assertEqual(second["params"]["threadId"], THREAD)
        self.assertIn("interrupted your previous turn", second["params"]["input"][0]["text"])
        self.assertEqual([entry["status"] for entry in transcript if entry["id"] == "exec-1"][-1], "error")  # cut short
        self.assertIn("interrupted-0", {entry["id"] for entry in transcript})
        self.assertEqual([entry["turn"] for entry in transcript if entry["id"] == "steer-steer-i"], [1])
        self.assertEqual(result["usage"]["input_tokens"], 200)  # cumulative thread usage, counted once

    @unittest.skipIf(os.name == "nt", "Executable script fixture requires POSIX shebang")
    def test_codex_plan_uses_strict_output_schema_and_drops_nulls(self):
        codex = self.fake("codex", FAKE_CODEX)
        result, _, _ = self.run_fake("codex", codex, "plan", "Plan it")
        self.assertTrue(result["ok"], result)
        self.assertEqual(result["data"]["tasks"], [{"id": "a", "title": "A", "prompt": "do a", "harness": "codex", "depends_on": []}])
        turn = [entry for entry in self.log(codex) if entry.get("method") == "turn/start"][0]
        self.assertEqual(turn["params"]["outputSchema"], strict_schema(_plan_schema()))
        start = [entry for entry in self.log(codex) if entry.get("method") == "thread/start"][0]
        self.assertEqual(start["params"]["sandbox"], "read-only")
        schema = strict_schema(_plan_schema())["properties"]["tasks"]["items"]
        self.assertEqual(set(schema["required"]), set(schema["properties"]))
        self.assertEqual(schema["properties"]["requirements"]["anyOf"][1], {"type": "null"})
        self.assertEqual(_drop_nulls({"a": None, "b": [{"c": None, "d": 1}]}), {"b": [{"d": 1}]})

    @unittest.skipIf(os.name == "nt", "Executable script fixture requires POSIX shebang")
    def test_codex_app_server_failure_before_first_turn_falls_back_to_exec(self):
        codex = self.fake("codex", FAKE_CODEX, mode="thread-fail")
        result, transcript, _ = self.run_fake("codex", codex, "implement", "Implement it")
        self.assertTrue(result["ok"], result)
        self.assertEqual(result["summary"], "exec fallback answer")
        self.assertEqual(result["data"]["transport_fallback"], "thread_start_failed")
        self.assertNotIn("transport", result["data"])
        self.assertEqual(result["session_id"], "exec-thread-1")
        self.assertTrue(any("exec" in entry for entry in self.log(codex)))
        self.assertIn("transport-fallback", {entry["id"] for entry in transcript})

    @unittest.skipIf(os.name == "nt", "Executable script fixture requires POSIX shebang")
    def test_codex_server_requests_are_declined_never_approved(self):
        codex = self.fake("codex", FAKE_CODEX, mode="approval")
        result, _, _ = self.run_fake("codex", codex, "implement", "Implement it")
        self.assertTrue(result["ok"], result)
        reply = [entry for entry in self.log(codex) if entry.get("id") == "srv-1"]
        self.assertEqual(reply, [{"id": "srv-1", "result": {"decision": "decline"}}])

    @unittest.skipIf(os.name == "nt", "Executable script fixture requires POSIX shebang")
    def test_claude_stream_json_live_steer_remote_control_and_session_id(self):
        claude = self.fake("claude", FAKE_CLAUDE)
        self.assertEqual(harness_transport("claude", {"binary": str(claude)}, "implement"), "stream-json")
        steer = {"id": "steer-q", "text": "Add a changelog line", "mode": "queue"}
        result, transcript, _ = self.run_fake("claude", claude, "implement", "Implement it WAIT", source([], [steer], delay=0.3))
        self.assertTrue(result["ok"], result)
        self.assertIn("Add a changelog line", result["summary"])
        argv = self.log(claude)[0]["argv"]
        session = argv[argv.index("--session-id") + 1]
        self.assertEqual(result["session_id"], session)
        self.assertEqual(argv[:4], ["-p", "--input-format", "stream-json", "--output-format"])
        self.assertIn("--replay-user-messages", argv)
        self.assertEqual(argv[argv.index("-n") + 1], "Kordlet Fix login · implement")
        written = [entry for entry in self.log(claude)[1:]]
        self.assertEqual(written[0]["type"], "user")  # the prompt, as a stream-json message
        self.assertEqual(written[0]["message"]["content"][0]["text"], "Implement it WAIT")
        rc = [entry for entry in written if entry["type"] == "control_request"]
        self.assertEqual(rc[0]["request"], {"subtype": "remote_control", "enabled": True, "name": "Kordlet Fix login · implement"})
        self.assertIn("while you are working", written[-1]["message"]["content"][0]["text"])
        remote = [entry for entry in transcript if entry["id"] == "remote-control"][0]
        self.assertEqual((remote["kind"], remote["status"], remote["url"]), ("system", "ok", "https://claude.ai/code/session_01FAKE"))
        self.assertEqual(result["data"]["remote_url"], "https://claude.ai/code/session_01FAKE")
        self.assertEqual((result["data"]["transport"], result["data"]["steering_turns"]), ("stream-json", 1))
        self.assertEqual([entry["kind"] for entry in transcript if entry["id"] == "steer-steer-q"], ["user"])
        self.assertEqual(len([entry for entry in transcript if entry["kind"] == "result"]), 1)  # one turn, steered live

    @unittest.skipIf(os.name == "nt", "Executable script fixture requires POSIX shebang")
    def test_claude_interrupt_control_request_then_guidance(self):
        claude = self.fake("claude", FAKE_CLAUDE)
        steer = {"id": "steer-i", "text": "Use the v2 API", "mode": "interrupt"}
        result, transcript, _ = self.run_fake("claude", claude, "implement", "Implement it WAIT", source([], [steer], delay=0.3),
                                              remote_control=False)
        self.assertTrue(result["ok"], result)
        self.assertEqual(result["summary"], "answer to: Use the v2 API")
        written = [entry for entry in self.log(claude)[1:]]
        self.assertEqual([entry["type"] for entry in written], ["user", "control_request", "user"])
        self.assertEqual(written[1]["request"], {"subtype": "interrupt"})
        self.assertIn("interrupted your previous turn", written[2]["message"]["content"][0]["text"])
        results = [entry for entry in transcript if entry["kind"] == "result"]
        self.assertEqual([(entry["id"], entry["status"]) for entry in results], [("result-0", "error"), ("result-1", "ok")])
        self.assertIn("interrupted-0", {entry["id"] for entry in transcript})
        self.assertEqual(result["usage"]["input_tokens"], 11)
        self.assertNotIn("remote-control", {entry["id"] for entry in transcript})

    @unittest.skipIf(os.name == "nt", "Executable script fixture requires POSIX shebang")
    def test_claude_message_written_as_turn_ends_starts_the_next_turn(self):
        claude = self.fake("claude", FAKE_CLAUDE, mode="rc-fail")
        steer = {"id": "steer-late", "text": "One more thing", "mode": "queue"}
        result, transcript, _ = self.run_fake("claude", claude, "implement", "Implement it", source([steer]))
        self.assertTrue(result["ok"], result)
        self.assertEqual(result["summary"], "answer to: One more thing")
        self.assertEqual(result["data"]["steering_turns"], 1)
        remote = [entry for entry in transcript if entry["id"] == "remote-control"][0]
        self.assertEqual(remote["status"], "error")  # non-fatal
        self.assertIn("not enabled for this account", remote["text"])
        self.assertNotIn("remote_url", result["data"])

    @unittest.skipIf(os.name == "nt", "Executable script fixture requires POSIX shebang")
    def test_claude_stream_that_dies_before_init_falls_back_to_print_mode(self):
        claude = self.fake("claude", FAKE_CLAUDE, mode="die")
        result, transcript, _ = self.run_fake("claude", claude, "implement", "Implement it")
        self.assertTrue(result["ok"], result)
        self.assertEqual(result["summary"], "print mode answer")
        self.assertEqual(result["data"]["transport_fallback"], "session_exited_before_start")
        stream, printed = [entry["argv"] for entry in self.log(claude)]
        self.assertIn("--input-format", stream)
        self.assertNotIn("--input-format", printed)

    def test_transport_selection_keeps_exec_for_isolated_stages_and_explicit_choices(self):
        codex = self.fake("codex", FAKE_CODEX)
        claude = self.fake("claude", FAKE_CLAUDE)
        for stage in ("brainstorm", "evidence_answer", "test"):
            self.assertEqual(harness_transport("codex", {"binary": str(codex)}, stage), "exec")
            self.assertEqual(harness_transport("claude", {"binary": str(claude)}, stage), "exec")
        self.assertEqual(harness_transport("codex", {"binary": str(codex), "transport": "exec"}, "implement"), "exec")
        self.assertEqual(harness_transport("codex", {"binary": str(codex), "args": ["--enable", "x"]}, "implement"), "exec")
        self.assertEqual(harness_transport("claude", {"binary": str(claude), "transport": "print"}, "review"), "exec")
        self.assertEqual(harness_transport("codex", {"binary": sys.executable}, "implement"), "exec")  # no app-server
        self.assertEqual(harness_transport("codex", {"binary": "/missing/codex", "transport": "app-server"}, "plan"), "app-server")
        with patch("swarmhub.adapters.resolve_binary", return_value=str(codex)):
            self.assertEqual(build_command("codex", {}, self.cwd, "review", None, "app-server"), [str(codex), "app-server"])
            with self.assertRaises(ValueError):
                build_command("codex", {}, self.cwd, "brainstorm", None, "app-server")
            with self.assertRaises(ValueError):
                build_command("codex", {}, self.cwd, "implement", None, "stream-json")

    def test_stdin_feed_keeps_stdin_open_until_closed(self):
        feed = StdinFeed()
        lines = []
        def received(channel, line):
            lines.append(line)
            if line == "one":
                feed.write("two")
            elif line == "two":
                feed.close()
        outcome = run_process([sys.executable, "-c", "import sys\nfor line in sys.stdin: print(line.strip(), flush=True)"], self.cwd,
                              stdin="one\n", stdin_feed=feed, on_line=received, timeout_s=10)
        self.assertEqual((outcome["returncode"], outcome["error"], lines), (0, None, ["one", "two"]))


if __name__ == "__main__":
    unittest.main()
