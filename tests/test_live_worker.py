"""Worker side of the live agent feed and steering contract (docs/live.md)."""
import hashlib
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import threading
import time
import unittest
from unittest.mock import patch

from swarmhub import adapters
from swarmhub.adapters import (MAX_STEERING_TURNS, build_command, normalize_steer, run_harness, session_label,
                               transcript_entries, transcript_state)
from swarmhub.worker import (CommandFeed, ControllerError, SteerInbox, TranscriptBuffer, Worker,
                             transcript_batches)

SESSION = "0b9c4d7e-1111-2222-3333-444455556666"
THREAD = "01a16fed-ea95-7a43-8fc4-ca413db9898c"
SECRET = "supersecret-local-value-123"


def claude_stream(session=SESSION, text="Done"):
    return [
        {"type": "system", "subtype": "init", "session_id": session, "model": "claude-opus-5-5",
         "permissionMode": "bypassPermissions", "tools": ["Bash", "Edit"], "claude_code_version": "2.1.310"},
        {"type": "assistant", "session_id": session, "message": {"id": "msg_01A", "role": "assistant",
         "content": [{"type": "thinking", "thinking": "Inspect the failing test first", "signature": "sig"}]}},
        {"type": "assistant", "session_id": session, "message": {"id": "msg_01A", "role": "assistant",
         "content": [{"type": "text", "text": "I'll run the tests."}]}},
        {"type": "assistant", "session_id": session, "message": {"id": "msg_01A", "role": "assistant",
         "content": [{"type": "tool_use", "id": "toolu_01", "name": "Bash",
                      "input": {"command": "npm test -- --token=" + SECRET, "description": "Run tests"}}]}},
        {"type": "user", "session_id": session, "message": {"role": "user", "content": [
            {"tool_use_id": "toolu_01", "type": "tool_result", "is_error": False,
             "content": [{"type": "text", "text": "x" * 20000 + "\n12 passing"}]}]},
         "tool_use_result": {"stdout": "12 passing", "stderr": "", "interrupted": False}},
        {"type": "assistant", "session_id": session, "message": {"id": "msg_01B", "role": "assistant",
         "content": [{"type": "tool_use", "id": "toolu_02", "name": "Write",
                      "input": {"file_path": "/work/tree/src/new.ts", "content": "export const a = 1\n"}}]}},
        {"type": "user", "session_id": session, "message": {"role": "user", "content": [
            {"tool_use_id": "toolu_02", "type": "tool_result", "content": "File created successfully"}]},
         "tool_use_result": {"type": "create", "filePath": "/work/tree/src/new.ts"}},
        {"type": "assistant", "session_id": session, "message": {"id": "msg_01C", "role": "assistant",
         "content": [{"type": "tool_use", "id": "toolu_03", "name": "TodoWrite", "input": {"todos": [
             {"content": "Write tests", "status": "completed", "activeForm": "Writing tests"},
             {"content": "Ship it", "status": "in_progress", "activeForm": "Shipping"}]}}]}},
        {"type": "result", "subtype": "success", "is_error": False, "result": text, "session_id": session,
         "usage": {"input_tokens": 100, "output_tokens": 20, "service_tier": "standard",
                   "server_tool_use": {"web_search_requests": 0}}, "total_cost_usd": 0.25},
    ]


def codex_stream(thread=THREAD, text="All done", items=True):
    events = [{"type": "thread.started", "thread_id": thread}, {"type": "turn.started"}]
    if items:
        events += [
            {"type": "item.started", "item": {"id": "item_0", "type": "command_execution",
             "command": "/bin/zsh -lc 'npm test'", "aggregated_output": "", "exit_code": None, "status": "in_progress"}},
            {"type": "item.completed", "item": {"id": "item_0", "type": "command_execution",
             "command": "/bin/zsh -lc 'npm test'", "aggregated_output": "1 failing\n", "exit_code": 1, "status": "failed"}},
            {"type": "item.completed", "item": {"id": "item_1", "type": "file_change", "status": "completed",
             "changes": [{"path": "/work/tree/src/a.ts", "kind": "update"}, {"path": "/work/tree/old.ts", "kind": "delete"}]}},
            {"type": "item.updated", "item": {"id": "item_2", "type": "todo_list",
             "items": [{"text": "Fix test", "completed": True}, {"text": "Rerun", "completed": False}]}},
            {"type": "item.completed", "item": {"id": "item_3", "type": "mcp_tool_call", "server": "docs", "tool": "search",
             "arguments": {"query": "live feed"}, "result": {"content": [{"type": "text", "text": "3 hits"}]}, "status": "completed"}},
            {"type": "item.completed", "item": {"id": "item_4", "type": "web_search", "query": "codex resume flags"}},
            {"type": "item.completed", "item": {"id": "item_5", "type": "reasoning", "text": "Thinking about it"}},
        ]
    events += [{"type": "item.completed", "item": {"id": "item_9", "type": "agent_message", "text": text}},
               {"type": "turn.completed", "usage": {"input_tokens": 50, "cached_input_tokens": 10, "output_tokens": 5}}]
    return events


def entries_for(harness, events, state):
    return [entry for event in events for entry in transcript_entries(harness, event, state)]


class TranscriptNormalizationTests(unittest.TestCase):
    def test_claude_stream_json_maps_to_upsertable_bounded_redacted_entries(self):
        state = transcript_state((SECRET,), "/work/tree")
        entries = entries_for("claude", claude_stream(), state)
        by_id = {}
        for entry in entries:
            self.assertTrue({"id", "kind", "ts"} <= set(entry))
            by_id.setdefault(entry["id"], []).append(entry)
        self.assertEqual(by_id["init-0"][0]["kind"], "system")
        self.assertIn(SESSION, by_id["init-0"][0]["text"])
        self.assertIn("claude-opus-5-5", by_id["init-0"][0]["text"])
        # One message id carries one block per event: indices stay distinct.
        self.assertEqual(by_id["msg_01A:0"][0]["kind"], "reasoning")
        self.assertEqual(by_id["msg_01A:1"][0], {**by_id["msg_01A:1"][0], "kind": "message", "text": "I'll run the tests."})
        start, done = by_id["toolu_01"]
        self.assertEqual((start["status"], done["status"]), ("running", "ok"))
        self.assertEqual(start["tool"]["name"], "Bash")
        self.assertEqual(done["tool"], start["tool"])  # completion is a full upsert
        self.assertEqual(start["tool"]["title"], "npm test -- --token=[redacted]")
        self.assertTrue(done["output"].endswith("12 passing"))
        self.assertLessEqual(len(done["output"]), adapters.OUTPUT_CHARS)
        write = by_id["toolu_02"][-1]
        self.assertEqual(write["tool"]["title"], "src/new.ts")
        self.assertEqual(write["files"], [{"path": "src/new.ts", "change": "add"}])
        todo = by_id["toolu_03"][0]
        self.assertEqual(todo["kind"], "todo")
        self.assertEqual(todo["items"], [{"text": "Write tests", "done": True}, {"text": "Ship it", "done": False}])
        result = by_id["result-0"][0]
        self.assertEqual((result["kind"], result["status"], result["text"]), ("result", "ok", "Done"))
        self.assertEqual(result["usage"], {"input_tokens": 100, "output_tokens": 20, "total_cost_usd": 0.25})
        self.assertNotIn(SECRET, json.dumps(entries))

    def test_codex_exec_json_items_upsert_by_item_id_and_resumed_turns_get_distinct_ids(self):
        state = transcript_state((), "/work/tree")
        entries = entries_for("codex", codex_stream(), state)
        by_id = {}
        for entry in entries:
            by_id.setdefault(entry["id"], []).append(entry)
        self.assertEqual(by_id["init-0"][0]["kind"], "system")
        started, completed = by_id["item_0"]
        self.assertEqual((started["status"], completed["status"]), ("running", "error"))
        self.assertEqual(completed["tool"]["name"], "shell")
        self.assertEqual(completed["tool"]["title"], "npm test")
        self.assertEqual((completed["exit_code"], completed["output"]), (1, "1 failing\n"))
        edit = by_id["item_1"][0]
        self.assertEqual(edit["tool"]["name"], "edit")
        self.assertEqual(edit["files"], [{"path": "src/a.ts", "change": "update"}, {"path": "old.ts", "change": "delete"}])
        self.assertEqual(by_id["item_2"][0]["kind"], "todo")
        self.assertEqual(by_id["item_2"][0]["items"], [{"text": "Fix test", "done": True}, {"text": "Rerun", "done": False}])
        self.assertEqual(by_id["item_3"][0]["tool"]["name"], "docs.search")
        self.assertEqual((by_id["item_3"][0]["tool"]["title"], by_id["item_3"][0]["output"]), ("live feed", "3 hits"))
        self.assertEqual(by_id["item_4"][0]["tool"], {"name": "web_search", "title": "codex resume flags", "input": "codex resume flags"})
        self.assertEqual(by_id["item_5"][0]["kind"], "reasoning")
        self.assertEqual(by_id["item_9"][0]["kind"], "message")
        self.assertEqual(by_id["result-0"][0]["usage"], {"input_tokens": 50, "cached_input_tokens": 10, "output_tokens": 5})
        self.assertEqual(by_id["result-0"][0]["text"], "All done")
        failed = entries_for("codex", [{"type": "turn.failed", "error": {"message": "stream disconnected"}}], state)
        self.assertEqual((failed[0]["id"], failed[0]["kind"], failed[0]["text"]), ("error-0", "error", "stream disconnected"))
        # Codex restarts item ids on every resumed turn.
        state["turn"] = 2
        resumed = entries_for("codex", codex_stream(items=False), state)
        self.assertEqual([entry["id"] for entry in resumed], ["init-2", "t2:item_9", "result-2"])
        self.assertTrue(all(entry["turn"] == 2 for entry in resumed))
        self.assertIn("resumed", resumed[0]["text"])

    def test_titles_follow_tool_input_and_malformed_events_are_ignored(self):
        state = transcript_state((), "/work/tree")
        cases = [("Grep", {"pattern": "def run_", "path": "/work/tree"}, "def run_"),
                 ("Glob", {"pattern": "**/*.py"}, "**/*.py"),
                 ("Read", {"file_path": "/elsewhere/a.py"}, "/elsewhere/a.py"),
                 ("WebFetch", {"url": "https://example.com/doc", "prompt": "summarize"}, "https://example.com/doc"),
                 ("WebSearch", {"query": "python 3.15"}, "python 3.15"),
                 ("Task", {"description": "Audit adapters", "prompt": "long"}, "Audit adapters"),
                 ("mcp__docs__fetch", {"limit": 3, "doc": "contract"}, "contract")]
        for index, (name, payload, title) in enumerate(cases):
            event = {"type": "assistant", "message": {"id": "msg_" + str(index), "content": [
                {"type": "tool_use", "id": "toolu_" + str(index), "name": name, "input": payload}]}}
            self.assertEqual(transcript_entries("claude", event, state)[0]["tool"]["title"], title, name)
        for junk in ({"type": "assistant", "message": "x"}, {"type": "user", "message": {"content": [None, 3]}},
                     {"type": "item.completed", "item": []}, {"type": "assistant", "message": {"content": [{"type": "tool_use", "input": object()}]}}):
            self.assertIsInstance(transcript_entries("claude", junk, state), list)
            self.assertIsInstance(transcript_entries("codex", junk, state), list)
        self.assertEqual(transcript_entries("other", {"type": "result"}, state), [])
        long_text = "word " * 10000
        entry = transcript_entries("codex", {"type": "item.completed", "item": {"id": "m", "type": "agent_message", "text": long_text}}, state)[0]
        self.assertLessEqual(len(entry["text"]), adapters.TEXT_CHARS)


def fake_turns(turns, calls, block_until_cancelled=()):
    """run_process stand-in: turn N replays turns[N]; listed turns wait to be interrupted."""
    def run(argv, cwd, **options):
        index = len(calls)
        calls.append({"argv": list(argv), "stdin": options.get("stdin")})
        for event in turns[index]:
            options["on_line"]("stdout", json.dumps(event))
        if index in block_until_cancelled:
            deadline = time.monotonic() + 5
            while time.monotonic() < deadline:
                if options["cancelled"]():
                    return {"returncode": -15, "error": "cancelled", "duration_s": .1, "output_bytes": 1}
                time.sleep(0.01)
            raise AssertionError("interrupt never stopped the turn")
        return {"returncode": 0, "error": None, "duration_s": .1, "output_bytes": 1}
    return run


def steering_source(*batches):
    queue = [list(batch) for batch in batches]
    return lambda: queue.pop(0) if queue else []


class SteeringTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.cwd = Path(self.temp.name)

    def run_turns(self, harness, stage, turns, steering, settings=None, block=(), cancelled=None, binary=None):
        calls, events = [], []
        with patch("swarmhub.adapters.resolve_binary", return_value=binary or "/local/" + harness), \
             patch("swarmhub.adapters.run_process", side_effect=fake_turns(turns, calls, block)):
            result = run_harness(harness, settings or {}, "Original prompt", self.cwd, stage, 600,
                                 lambda kind, data: events.append((kind, data)), cancelled, steering=steering)
        return result, calls, [data for kind, data in events if kind == "transcript"]

    def test_claude_interrupt_stops_turn_and_resumes_same_session_with_same_flags(self):
        settings = {"model": "opus", "reasoning_effort": "high", "permission_mode": "accept_edits"}
        steer = {"id": "steer-1", "text": "Use the v2 API instead", "mode": "interrupt", "created_at": "now"}
        first = claude_stream()[:4]  # init + partial work, no result: still running
        result, calls, transcript = self.run_turns("claude", "implement", [first, claude_stream(text="Switched to v2")],
                                                   steering_source([], [steer]), settings, block={0})
        self.assertTrue(result["ok"], result)
        self.assertEqual(result["summary"], "Switched to v2")
        self.assertEqual(result["session_id"], SESSION)
        self.assertEqual(result["data"]["steering_turns"], 1)
        original, resumed = calls[0]["argv"], calls[1]["argv"]
        self.assertNotIn("--resume", original)
        self.assertEqual(resumed[:4], ["/local/claude", "-p", "--resume", SESSION])
        self.assertEqual([part for part in resumed if part not in ("--resume", SESSION)], original)
        for flag in ("--permission-mode", "acceptEdits", "--model", "opus", "--effort", "high", "--output-format", "stream-json", "--verbose"):
            self.assertIn(flag, resumed)
        self.assertIn("interrupted your previous turn", calls[1]["stdin"])
        self.assertIn("Use the v2 API instead", calls[1]["stdin"])
        ack = [entry for entry in transcript if entry["id"] == "steer-steer-1"]
        self.assertEqual(ack, [{**ack[0], "kind": "user", "steer_id": "steer-1", "text": "Use the v2 API instead", "turn": 1}])
        self.assertIn("result-1", {entry["id"] for entry in transcript})
        self.assertEqual(result["usage"]["total_cost_usd"], 0.25)  # interrupted turn had no result

    def test_codex_queue_resumes_after_successful_turn_with_parent_exec_options(self):
        settings = {"model": "gpt-5.5", "reasoning_effort": "low", "permission_mode": "workspace_write"}
        steer = {"id": "steer-q", "text": "Also update the README", "mode": "queue"}
        result, calls, transcript = self.run_turns("codex", "implement", [codex_stream(), codex_stream(text="README updated", items=False)],
                                                   steering_source([steer]), settings)
        self.assertTrue(result["ok"], result)
        self.assertEqual(result["summary"], "README updated")
        self.assertEqual(result["usage"], {"input_tokens": 100, "cached_input_tokens": 20, "output_tokens": 10})
        original, resumed = calls[0]["argv"], calls[1]["argv"]
        self.assertEqual(original[-1], "-")
        # Verified against codex-cli 0.164: --sandbox, -C and --color are rejected after `resume`.
        self.assertEqual(resumed, original[:-1] + ["resume", THREAD, "-"])
        for flag in ("exec", "--json", "--sandbox", "workspace-write", "-C", str(self.cwd), "--model", "gpt-5.5", "--skip-git-repo-check"):
            self.assertLess(resumed.index(flag), resumed.index("resume"))
        self.assertIn("after your previous turn", calls[1]["stdin"])
        self.assertEqual([entry["turn"] for entry in transcript if entry["id"] == "steer-steer-q"], [1])

    def test_structured_plan_resume_keeps_json_schema_and_reminds_format(self):
        plan = {"summary": "One task", "tasks": [{"id": "a", "title": "A", "prompt": "do a", "harness": "codex", "depends_on": []}]}
        done = [{"type": "system", "subtype": "init", "session_id": SESSION},
                {"type": "result", "subtype": "success", "result": "", "structured_output": plan, "session_id": SESSION}]
        result, calls, _ = self.run_turns("claude", "plan", [done, done], steering_source([{"id": "s", "text": "Split it", "mode": "queue"}]))
        self.assertTrue(result["ok"], result)
        self.assertEqual(result["data"]["tasks"], plan["tasks"])
        self.assertIn("--json-schema", calls[1]["argv"])
        self.assertEqual(calls[1]["argv"][calls[1]["argv"].index("--json-schema") + 1], calls[0]["argv"][calls[0]["argv"].index("--json-schema") + 1])
        self.assertIn("original required JSON format", calls[1]["stdin"])

    def test_ten_turn_cap_dedupe_and_rejections(self):
        counter = iter(range(100))
        def always():
            n = next(counter)
            return [{"id": "steer-" + str(n), "text": "more " + str(n), "mode": "queue"},
                    {"id": "steer-" + str(n), "text": "duplicate", "mode": "queue"}]
        turns = [codex_stream(text="turn " + str(n), items=False) for n in range(MAX_STEERING_TURNS + 1)]
        result, calls, transcript = self.run_turns("codex", "review", turns, always)
        self.assertTrue(result["ok"], result)
        self.assertEqual(len(calls), MAX_STEERING_TURNS + 1)
        self.assertEqual(result["data"]["steering_turns"], MAX_STEERING_TURNS)
        rejected = [entry for entry in transcript if entry["kind"] == "system" and entry.get("steer_id")]
        self.assertTrue(rejected)
        self.assertTrue(all(entry["status"] == "error" and "limit of 10 steering turns" in entry["text"] for entry in rejected))
        acks = [entry for entry in transcript if entry["kind"] == "user"]
        self.assertEqual(len({entry["id"] for entry in acks}), len(acks))  # duplicates collapsed
        self.assertIn("original required JSON format", calls[1]["stdin"])

    def test_unsteerable_stages_and_missing_session_reject_without_resuming(self):
        steer = {"id": "steer-x", "text": "change course", "mode": "interrupt"}
        for stage in ("brainstorm", "evidence_answer"):
            with self.subTest(stage=stage), patch("swarmhub.adapters._brainstorm_capabilities", return_value=True), \
                 patch("swarmhub.adapters.evidence_supported", return_value=True):
                result, calls, transcript = self.run_turns("claude", stage, [claude_stream()[:1] + claude_stream()[-1:]],
                                                           steering_source([steer]), binary=sys.executable)
                self.assertEqual(len(calls), 1)
                rejection = [entry for entry in transcript if entry["id"] == "steer-steer-x"]
                self.assertEqual(rejection[0]["kind"], "system")
                self.assertEqual(rejection[0]["status"], "error")
                self.assertTrue(rejection[0]["text"].startswith("Steering unavailable: "))
                self.assertNotIn("--resume", calls[0]["argv"])
        no_session = [{"type": "item.completed", "item": {"id": "m", "type": "agent_message", "text": "ok"}}, {"type": "turn.completed"}]
        result, calls, transcript = self.run_turns("codex", "implement", [no_session], steering_source([steer]))
        self.assertTrue(result["ok"])
        self.assertEqual(len(calls), 1)
        self.assertIn("no provider session", transcript[-1]["text"])

    def test_owner_cancellation_is_not_mistaken_for_an_interrupt(self):
        cancel = threading.Event()
        def steering():
            cancel.set()
            return [{"id": "steer-c", "text": "stop and redo", "mode": "interrupt"}]
        result, calls, transcript = self.run_turns("claude", "implement", [claude_stream()[:2]], steering, block={0}, cancelled=cancel.is_set)
        self.assertFalse(result["ok"])
        self.assertEqual(result["error"], "cancelled")
        self.assertEqual(len(calls), 1)
        self.assertIn("cancelled", [entry for entry in transcript if entry["id"] == "steer-steer-c"][0]["text"])

    def test_transcript_streams_every_event_while_progress_is_throttled(self):
        calls, events = [], []
        stream = claude_stream()[:3] * 20 + claude_stream()[-1:]
        with patch("swarmhub.adapters.resolve_binary", return_value="/local/claude"), \
             patch("swarmhub.adapters.run_process", side_effect=fake_turns([stream], calls)):
            result = run_harness("claude", {}, "prompt", self.cwd, "implement", 60, lambda kind, data: events.append((kind, data)))
        self.assertTrue(result["ok"], result)
        self.assertNotIn("steering_turns", result["data"])
        progress = [data["event_type"] for kind, data in events if kind == "progress"]
        self.assertEqual(progress, ["system", "result"])  # first event, then only the terminal one within 10 s
        self.assertGreaterEqual(len([kind for kind, _ in events if kind == "transcript"]), 61)

    def test_failed_turn_rejects_queued_steer(self):
        failing = [{"type": "thread.started", "thread_id": THREAD}, {"type": "turn.failed", "error": {"message": "quota exceeded"}}]
        result, calls, transcript = self.run_turns("codex", "implement", [failing], steering_source([{"id": "s1", "text": "next", "mode": "queue"}]))
        self.assertFalse(result["ok"])
        self.assertEqual(len(calls), 1)
        self.assertIn("did not finish successfully", transcript[-1]["text"])

    def test_resume_argv_validation_and_session_name_scope(self):
        with patch("swarmhub.adapters.resolve_binary", return_value="/local/claude"):
            for stage, session in (("implement", "--last"), ("brainstorm", SESSION), ("test", SESSION)):
                with self.subTest(stage=stage), self.assertRaises(ValueError):
                    build_command("claude", {}, self.cwd, stage, resume=session)
            with patch("swarmhub.adapters._claude_names_sessions", return_value=True), patch("pathlib.Path.stat"):
                named = build_command("claude", {"_session_name": "Fix\x1b[31m login\nflow " + "x" * 200}, self.cwd, "implement")
                label = named[named.index("-n") + 1]
                self.assertTrue(label.startswith("Kordlet Fix[31m login flow"))
                self.assertTrue(label.endswith(" · implement"))
                self.assertLessEqual(len(label), 80)
                self.assertTrue(label.isprintable())
                resumed = build_command("claude", {"_session_name": "Fix"}, self.cwd, "implement", resume=SESSION)
                self.assertNotIn("-n", resumed)
                with patch("swarmhub.adapters.evidence_supported", return_value=True):
                    self.assertNotIn("-n", build_command("claude", {"_session_name": "Fix"}, self.cwd, "evidence_answer"))
                # User-supplied args remain validated; the worker-owned label is not.
                with self.assertRaises(ValueError):
                    build_command("claude", {"_session_name": "Fix", "args": ["--model=x"]}, self.cwd, "implement")
        self.assertEqual(session_label("A title", "plan"), "Kordlet A title · plan")
        self.assertIsNone(normalize_steer({"id": "-bad", "text": "x"}))
        self.assertEqual(normalize_steer({"id": "s", "text": " hi ", "mode": "weird"}), {"id": "s", "text": "hi", "mode": "queue"})


class TranscriptTransportTests(unittest.TestCase):
    def test_buffer_coalesces_by_id_and_drops_reasoning_first_when_full(self):
        buffer = TranscriptBuffer(max_entries=4)
        buffer.add({"id": "t1", "kind": "tool", "ts": 1, "status": "running"})
        buffer.add({"id": "r1", "kind": "reasoning", "ts": 2, "text": "a"})
        buffer.add({"id": "t1", "kind": "tool", "ts": 3, "status": "ok"})
        self.assertEqual(len(buffer), 2)
        for index in range(4):
            buffer.add({"id": "m" + str(index), "kind": "message", "ts": 4 + index})
        entries = buffer.take()
        ids = [entry["id"] for entry in entries]
        self.assertNotIn("r1", ids)
        self.assertNotIn("t1", ids)  # then the oldest settled entry
        self.assertEqual(ids[-1], "transcript-gap")
        self.assertIn("2 transcript updates were dropped", entries[-1]["text"])
        self.assertEqual(buffer.take(), [])
        buffer.add({"id": "x", "kind": "tool", "ts": 9, "status": "ok"})
        buffer.restore([{"id": "x", "kind": "tool", "ts": 8, "status": "running"}, {"id": "y", "kind": "message", "ts": 8}])
        self.assertEqual([(entry["id"], entry.get("status")) for entry in buffer.take()], [("y", None), ("x", "ok")])
        buffer.add({"id": 3, "kind": "tool"})
        buffer.add({"id": "nan", "kind": "tool", "ts": float("nan")})
        self.assertEqual(len(buffer), 0)

    def test_batches_respect_entry_count_and_body_size(self):
        small = [{"id": "e" + str(index), "kind": "message", "ts": 1, "text": "hi"} for index in range(450)]
        self.assertEqual([len(batch) for batch in transcript_batches(small)], [200, 200, 50])
        large = [{"id": "big" + str(index), "kind": "message", "ts": 1, "text": "é" * 16000} for index in range(12)]
        batches = list(transcript_batches(large))
        self.assertGreater(len(batches), 1)
        for batch in batches:
            body = {"job_id": "job-x", "lease_token": "t" * 40, "entries": batch}
            self.assertLess(len(json.dumps(body)), 256 * 1024)
        huge = {"id": "huge", "kind": "tool", "ts": 1, "text": "é" * 16000, "output": "é" * 8000,
                "tool": {"name": "x", "title": "y", "input": "é" * 4000}, "files": [{"path": "é" * 1000, "change": "add"}] * 100}
        (only,) = list(transcript_batches([huge]))
        self.assertLess(len(json.dumps(only)), 192 * 1024)

    def test_steer_inbox_dedupes_and_validates(self):
        inbox = SteerInbox()
        inbox.offer([{"id": "s1", "text": "a"}, {"id": "s1", "text": "again"}, {"id": "", "text": "x"}, "junk"])
        inbox.offer({"id": "s2"})
        inbox.offer([{"id": "s1", "text": "later"}, {"id": "s2", "text": "b", "mode": "interrupt"}])
        self.assertEqual(inbox.drain(), [{"id": "s1", "text": "a", "mode": "queue"}, {"id": "s2", "text": "b", "mode": "interrupt"}])
        self.assertEqual(inbox.drain(), [])

    def test_command_feed_publishes_rolling_tail_at_most_once_per_second(self):
        emitted = []
        feed = CommandFeed(lambda kind, data: emitted.append((kind, data)), ["/usr/bin/python3", "-m", "pytest", "-q"], "test", (SECRET,))
        for index in range(5000):
            feed.line("stdout", "line " + str(index) + " " + SECRET)
        feed.finish(1)
        self.assertLessEqual(len(emitted), 3)
        self.assertEqual({kind for kind, _ in emitted}, {"transcript"})
        first, last = emitted[0][1], emitted[-1][1]
        self.assertEqual(first["id"], last["id"])
        self.assertEqual((first["kind"], first["status"]), ("command", "running"))
        self.assertEqual(last["tool"]["title"], "/usr/bin/python3 -m pytest -q")
        self.assertEqual((last["status"], last["exit_code"]), ("error", 1))
        self.assertLessEqual(len(last["output"]), 8000)
        self.assertTrue(last["output"].endswith("line 4999 [redacted]"))
        self.assertNotIn(SECRET, json.dumps(emitted))


class LiveWorkerTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.repo = self.root / "repo"
        self.repo.mkdir()
        for args in (["init", "-q", "-b", "main"], ["config", "user.name", "Test"], ["config", "user.email", "test@localhost"]):
            subprocess.run(["git", "-C", str(self.repo), *args], check=True, capture_output=True)
        (self.repo / "check.py").write_text("print('checking fixture')\nprint('all good')\n")
        subprocess.run(["git", "-C", str(self.repo), "add", "."], check=True)
        subprocess.run(["git", "-C", str(self.repo), "-c", "commit.gpgsign=false", "commit", "-qm", "Base"], check=True)
        self.base = subprocess.run(["git", "-C", str(self.repo), "rev-parse", "HEAD"], capture_output=True, text=True, check=True).stdout.strip()
        key = self.root / "worker.key"
        key.write_text("a-private-worker-secret-123456789\n")
        key.chmod(0o600)
        self.worker = Worker({"id": "live-worker", "machine": "macbook", "controller": "http://127.0.0.1:1",
            "token_file": str(key), "state_dir": str(self.root / "state"), "evidence_answers": True,
            "harnesses": {"codex": {"binary": sys.executable}, "claude": {"binary": sys.executable}},
            "projects": {"demo": {"root": str(self.repo), "test_commands": [[sys.executable, "check.py"]]}}})

    def job(self, stage="implement", **updates):
        return {"id": "job-live-" + stage, "run_id": "run-live", "project": "demo", "stage": stage, "title": "Live feed",
                "lease_token": "lease-token-1234567890-abcdef", "harness": "claude", "prompt": "Do it",
                "lease_until": time.time() + 120, "workspace": {"base_commit": self.base, "bundles": []},
                "project_config": {"test_commands": [[sys.executable, "check.py"]]}, **updates}

    def evidence_job(self, **updates):
        prompt = "Use recorded evidence only."
        return {"id": "job-answer", "run_id": "run-live", "project": "demo", "stage": "answer", "worker_id": "live-worker",
                "lease_token": "answer-lease-token-1234567890", "lease_until": time.time() + 90, "evidence_only": True,
                "evidence_workers": ["live-worker"], "prompt": prompt, "harness": "codex", "workspace": {}, "project_config": {},
                "context": [], "evidence_context_sha256": hashlib.sha256(prompt.encode()).hexdigest(), **updates}

    def test_trusted_test_stage_emits_command_entries(self):
        emitted = []
        result = self.worker.execute(self.job("test"), emit=lambda kind, data: emitted.append((kind, data)))
        self.assertTrue(result["ok"], result)
        commands = [data for kind, data in emitted if kind == "transcript" and data["kind"] == "command"]
        self.assertGreaterEqual(len(commands), 2)
        self.assertEqual(len({entry["id"] for entry in commands}), 1)
        self.assertEqual(commands[0]["status"], "running")
        self.assertEqual((commands[-1]["status"], commands[-1]["exit_code"]), ("ok", 0))
        self.assertEqual(commands[-1]["tool"]["name"], "test")
        self.assertIn("check.py", commands[-1]["tool"]["title"])
        self.assertIn("all good", commands[-1]["output"])
        self.assertIn("command.completed", [kind for kind, _ in emitted])
        # Dependency setup and evidence commands share the same wrapper.
        emitted.clear()
        lines = []
        outcome = self.worker._command_runner(lambda kind, data: emitted.append(data), "dependencies")(
            [sys.executable, "-c", "print('installed')"], self.repo, timeout_s=30, on_line=lambda channel, line: lines.append(line))
        self.assertEqual((outcome["returncode"], lines), (0, ["installed"]))
        self.assertEqual((emitted[-1]["kind"], emitted[-1]["status"], emitted[-1]["tool"]["name"]), ("command", "ok", "dependencies"))
        self.assertEqual(emitted[-1]["output"], "installed")

    def run_job(self, job, execute, responses=None):
        calls = []
        def request(path, body=None):
            calls.append((path, json.loads(json.dumps(body))))
            handler = (responses or {}).get(path.rsplit("/", 1)[-1])
            if handler:
                return handler(body)
            return {"ok": True}
        with patch.object(self.worker, "_request", side_effect=request), patch.object(self.worker, "execute", side_effect=execute), \
             patch("swarmhub.worker.HEARTBEAT_INTERVAL_S", 0.05):
            self.worker._run_job(job)
        return calls

    def test_run_job_posts_coalesced_transcript_and_routes_steers_to_the_harness(self):
        job = self.job()
        received = []
        def execute(job, cancelled, emit, steering=None):
            self.assertIsNotNone(steering)
            for index in range(450):
                emit("transcript", {"id": "tool-" + str(index % 300), "kind": "tool", "ts": index, "status": "running"})
            emit("progress", {"harness": "claude", "event_type": "assistant", "events_seen": 1})
            deadline = time.monotonic() + 5
            while time.monotonic() < deadline and len(received) < 2:
                received.extend(steering())
                time.sleep(0.02)
            return {"ok": True, "summary": "done", "data": {"steering_turns": 1}}
        posted = []
        def transcript(body):
            posted.append(body)
            return {"ok": True, "cancelled": False, "steer": [{"id": "steer-t", "text": "from transcript", "mode": "queue"}]}
        def heartbeat(body):
            return {"ok": True, "lease_until": time.time() + 120, "steer": [{"id": "steer-h", "text": "from heartbeat", "mode": "interrupt"},
                                                                         {"id": "steer-t", "text": "dup", "mode": "queue"}]}
        calls = self.run_job(job, execute, {"transcript": transcript, "heartbeat": heartbeat})
        self.assertEqual(sorted(item["id"] for item in received), ["steer-h", "steer-t"])
        self.assertTrue(posted)
        for body in posted:
            self.assertEqual(set(body), {"job_id", "lease_token", "entries"})
            self.assertEqual((body["job_id"], body["lease_token"]), (job["id"], job["lease_token"]))
            self.assertLessEqual(len(body["entries"]), 200)
        ids = [entry["id"] for body in posted for entry in body["entries"]]
        self.assertEqual(len(set(ids)), 300)  # coalesced: one update per id when sent together
        self.assertIn("/api/v1/workers/live-worker/events", [path for path, _ in calls])
        paths = [path for path, _ in calls]
        self.assertLess(max(i for i, p in enumerate(paths) if p.endswith("/transcript")), paths.index("/api/v1/workers/live-worker/complete"))

    def test_missing_transcript_route_disables_posting_and_late_steers_are_rejected(self):
        job = self.job("test")
        def execute(job, cancelled, emit, steering=None):
            self.assertIsNone(steering)
            emit("transcript", {"id": "c1", "kind": "command", "ts": 1, "status": "running"})
            time.sleep(0.6)
            emit("transcript", {"id": "c1", "kind": "command", "ts": 2, "status": "ok"})
            return {"ok": True, "summary": "tests passed", "data": {}}
        def missing(body):
            raise ControllerError("Controller rejected worker request (404)", 404)
        calls = self.run_job(job, execute, {"transcript": missing})
        self.assertEqual(len([path for path, _ in calls if path.endswith("/transcript")]), 1)
        self.assertTrue(any(path.endswith("/complete") for path, _ in calls))
        # Older controllers: the job still completes normally.
        posted = []
        def accept(body):
            posted.append(body)
            return {"ok": True}
        def heartbeat(body):
            return {"ok": True, "lease_until": time.time() + 120, "steer": [{"id": "steer-z", "text": "faster", "mode": "interrupt"}]}
        def slow(job, cancelled, emit, steering=None):
            time.sleep(0.5)
            return {"ok": True, "summary": "tests passed", "data": {}}
        self.run_job(self.job("test", id="job-live-test-2"), slow, {"transcript": accept, "heartbeat": heartbeat})
        rejected = [entry for body in posted for entry in body["entries"] if entry["id"] == "steer-steer-z"]
        self.assertTrue(rejected)
        self.assertEqual(rejected[-1]["kind"], "system")
        self.assertIn("trusted command stages cannot be steered", rejected[-1]["text"])

    def test_transcript_cancellation_flag_cancels_the_job(self):
        def execute(job, cancelled, emit, steering=None):
            emit("transcript", {"id": "m", "kind": "message", "ts": 1, "text": "working"})
            deadline = time.monotonic() + 5
            while not cancelled() and time.monotonic() < deadline:
                time.sleep(0.02)
            return {"ok": False, "summary": "cancelled", "error": "cancelled"} if cancelled() else {"ok": True, "summary": "missed"}
        calls = self.run_job(self.job(), execute, {"transcript": lambda body: {"ok": True, "cancelled": True, "steer": []}})
        completion = [body for path, body in calls if path.endswith("/complete")][0]
        self.assertEqual(completion["result"]["error"], "cancelled")

    def test_steering_reaches_run_harness_only_for_steerable_agent_stages(self):
        seen = {}
        def harness(*args, **kwargs):
            seen[args[4]] = (kwargs.get("steering"), args[1].get("_session_name"))
            return {"ok": True, "summary": '{"approved":true,"summary":"ok"}', "data": {}}
        with patch("swarmhub.worker.run_harness", side_effect=harness):
            self.assertTrue(self.worker.execute(self.job("review"), steering=lambda: [])["ok"])
            self.assertTrue(self.worker.execute(self.job("brainstorm", id="job-b"), steering=lambda: [])["ok"])
            self.worker.execute(self.job("implement", id="job-i", harness="codex"))
        self.assertTrue(callable(seen["review"][0]))
        self.assertEqual(seen["review"][1], "Live feed")
        self.assertIsNone(seen["brainstorm"][0])
        self.assertEqual(seen["implement"], (None, "Live feed"))  # no steering source; the title also names Codex threads

    def test_interactive_lane_claims_answers_and_hands_other_work_to_the_main_lane(self):
        claims, ran = [], []
        answer, implement = self.evidence_job(), self.job()
        replies = [{"job": answer}, {"job": None}, {"job": implement}]
        def request(path, body=None):
            self.assertTrue(path.endswith("/claim"))
            claims.append(body)
            return replies.pop(0) if replies else {"job": None}
        done = threading.Event()
        with patch.object(self.worker, "_request", side_effect=request), patch.object(self.worker, "_run_job", side_effect=ran.append):
            thread = threading.Thread(target=self.worker._interactive_loop, args=(0.01, done))
            thread.start()
            thread.join(5)
        self.assertFalse(thread.is_alive())
        self.assertEqual(claims, [{"lane": "interactive"}] * 3)
        self.assertEqual(ran, [answer])
        self.assertFalse(self.worker._interactive_lane)
        self.assertIs(self.worker._handoff.get_nowait(), implement)
        self.assertFalse(Worker._interactive_job(dict(answer, workspace={"base_commit": self.base})))
        self.assertFalse(Worker._interactive_job(dict(answer, evidence_only="yes")))

    def test_registration_advertises_lane_and_once_mode_never_polls_it(self):
        bodies = []
        with patch.object(self.worker, "_request", side_effect=lambda path, body=None: bodies.append((path, body)) or {"ok": True}):
            self.worker._advertise()
        self.assertIs(bodies[0][1]["interactive_lane"], True)
        bodies.clear()
        def request(path, body=None):
            bodies.append((path, body))
            return {"job": None} if path.endswith("/claim") else {"ok": True}
        with patch.object(self.worker, "_request", side_effect=request), patch.object(self.worker.managed_projects, "sync"), \
             patch.object(self.worker, "_interactive_loop", side_effect=AssertionError("no interactive lane in --once")):
            self.worker.run(once=True)
        self.assertIs([body for path, body in bodies if path.endswith("/register")][0]["interactive_lane"], False)
        self.assertEqual([body for path, body in bodies if path.endswith("/claim")], [{}])

    def test_main_loop_runs_handed_off_job_and_interactive_thread_stops_cleanly(self):
        self.worker._handoff.put(self.job())
        ran = []
        def run_job(job):
            ran.append(job["id"])
            self.worker.stop.set()
        def request(path, body=None):
            if path.endswith("/claim"):
                self.assertEqual(body, {"lane": "interactive"})  # the main lane used the handoff instead
                return {"job": None}
            return {"ok": True}
        with patch.object(self.worker, "_request", side_effect=request), patch.object(self.worker.managed_projects, "sync"), \
             patch.object(self.worker, "_run_job", side_effect=run_job), patch.dict(self.worker.config, {"poll_s": 1}):
            started = time.monotonic()
            self.worker.run()
        self.assertEqual(ran, ["job-live-implement"])
        self.assertLess(time.monotonic() - started, 5)
        self.assertFalse(any(thread.name == "kordlet-interactive-lane" and thread.is_alive() for thread in threading.enumerate()))

    def test_concurrent_context_only_answer_leaves_main_job_state_alone(self):
        sentinel = object()
        self.worker._runtime, self.worker._dependency_python, self.worker._dependency_enabled = sentinel, "/venv/python", True
        emitted = []
        def harness(*args, **kwargs):
            self.assertNotIn("steering", kwargs)
            args[6]("transcript", {"id": "m", "kind": "message", "ts": 1, "text": "Answer streaming"})
            return {"ok": True, "summary": "The tests passed.", "data": {}}
        with patch("swarmhub.worker.evidence_supported", return_value=True), patch("swarmhub.worker.run_harness", side_effect=harness):
            result = self.worker.execute(self.evidence_job(), emit=lambda kind, data: emitted.append((kind, data)))
            failure = self.worker.execute(self.evidence_job(harness="missing"))
        self.assertTrue(result["ok"], result)
        self.assertEqual(emitted, [("transcript", {"id": "m", "kind": "message", "ts": 1, "text": "Answer streaming"})])
        self.assertFalse(failure["ok"])
        self.assertNotIn("runtime", failure["data"])
        self.assertIs(self.worker._runtime, sentinel)
        self.assertEqual((self.worker._dependency_python, self.worker._dependency_enabled), ("/venv/python", True))


if __name__ == "__main__":
    unittest.main()
