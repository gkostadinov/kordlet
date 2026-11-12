"""Golden cases for the pure v1 functions that no scenario can reach.

Some behaviours of v1 have no controller or worker surface: a function maps its input to a value or an exception, and
the only way to pin it is to call it. This script holds the inputs, calls v1's functions unmodified and records v1's
decision next to each input in `<name>.json`. The Rust port of each function turns the cases into a test: the same
input must give the same decision (see `conformance/inventory/FOLLOW_UPS.md`, which names the package that owns each
file).

    python3 golden.py --check    fails when a committed file differs from what v1 decides now (the tests run this)
    python3 golden.py --write    rewrites the files

A decision is `{"value": <return value>}`, or `{"raises": "<exception class>"}`: the class is part of the decision,
the message is not. Inputs name only neutral machines, paths and identifiers.
"""
from __future__ import annotations

import importlib
import json
from pathlib import Path
import sys

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE.parents[2]))

SESSION = {"harness": "codex", "session_id": "019abc-def", "cwd": "/worktrees/task", "machine": "linux-node",
           "worker": "worker-one", "stage": "implement", "persistent": True}
REF = {"session_key": "a" * 64, "machine": "host-a", "provider": "codex", "source_session_id": "source-session-id",
       "project_path": "/approved/Demo", "updated_at": "2026-10-24T10:00:00+00:00"}
BODY = "A relevant sentence. " * 30


def session_cases():
    records = [
        ("a persistent Codex session on a POSIX worktree", {}),
        ("a POSIX path with quotes, a substitution and a separator is quoted as one word",
         {"cwd": "/worktrees/task 'quotes' $(touch /tmp/never); x"}),
        ("a Claude session on a Windows worktree gets a PowerShell literal command",
         {"harness": "claude", "machine": "windows-node", "cwd": "C:\\Worktrees\\task's [1] & $thing"}),
        ("a session that disabled persistence has no resume command", {"persistent": False}),
        ("a context-only session has no resume command", {"stage": "evidence_answer", "persistent": False}),
        ("a context-only session is not resumable even when persistent", {"stage": "evidence_answer"}),
        ("an explicit POSIX platform on a POSIX path", {"platform": "posix"}),
        ("an explicit macOS platform on a POSIX path", {"platform": "macos"}),
        ("an explicit Windows platform on a Windows path", {"platform": "windows", "cwd": "D:\\work\\task"}),
        ("a Windows platform on a POSIX path is refused", {"platform": "windows"}),
        ("a POSIX platform on a Windows path is refused", {"platform": "linux", "cwd": "D:\\work\\task"}),
        ("an unknown platform is refused", {"platform": "plan9"}),
        ("a session id that is an option is refused", {"session_id": "--last"}),
        ("a session id with a shell separator is refused", {"session_id": "x;echo secret"}),
        ("a session id of 161 characters is refused", {"session_id": "x" * 161}),
        ("a session id of 160 characters is accepted", {"session_id": "x" * 160}),
        ("an empty session id is refused", {"session_id": ""}),
        ("a session id may contain dots, colons and hyphens after its first character", {"session_id": "a1.b:c-d_e"}),
        ("a relative working directory is refused", {"cwd": "relative/worktree"}),
        ("a working directory with a newline is refused", {"cwd": "/work\ncommand"}),
        ("a working directory with a delete character is refused", {"cwd": "/work\x7fdir"}),
        ("a working directory of 4096 characters is accepted", {"cwd": "/" + "d" * 4095}),
        ("a working directory of 4097 characters is refused", {"cwd": "/" + "d" * 4096}),
        ("persistence must be a boolean", {"persistent": 1}),
        ("a machine that looks like an address is refused", {"machine": "user@host:22"}),
        ("a worker with a path separator is refused", {"worker": "a/b"}),
        ("a stage with a space is refused", {"stage": "evidence answer"}),
        ("an unknown harness is refused", {"harness": "other"}),
    ]
    cases = [{"name": name, "kwargs": {**SESSION, **fields}} for name, fields in records]
    persistent = [
        ("Codex run without the flag", "codex", ["/bin/codex", "exec", "--json", "-"]),
        ("Codex run with the ephemeral flag", "codex", ["/bin/codex", "exec", "--ephemeral", "-"]),
        ("Codex run with the ephemeral flag and a value", "codex", ["/bin/codex", "exec", "--ephemeral=true", "-"]),
        ("the flag as the program name is not a flag", "codex", ["--ephemeral", "exec"]),
        ("Claude run without the flag", "claude", ["/bin/claude", "-p"]),
        ("Claude run that disabled persistence", "claude", ["/bin/claude", "-p", "--no-session-persistence"]),
        ("Claude does not read the Codex flag", "claude", ["/bin/claude", "--ephemeral"]),
        ("an unknown harness is refused", "other", ["/bin/other"]),
        ("an empty argument vector is refused", "codex", []),
        ("a non-text argument is refused", "codex", ["/bin/codex", 7]),
    ]
    return [
        {"function": "swarmhub.session_links.session_record", "cases": cases},
        {"function": "swarmhub.session_links.command_persistent",
         "cases": [{"name": name, "args": [harness, argv]} for name, harness, argv in persistent]},
        {"function": "swarmhub.session_links.valid_session_id",
         "cases": [{"name": name, "args": [value]} for name, value in (
             ("a typical id", "019abc-def"), ("one character", "a"), ("160 characters", "a" * 160),
             ("161 characters", "a" * 161), ("a leading hyphen", "-a"), ("a leading dot", ".a"),
             ("a space", "a b"), ("a slash", "a/b"), ("a number", 7), ("none", None), ("a newline at the end", "abc\n"))]},
    ]


def reference_cases():
    changed = [{"name": f"changing `{field}` changes the digest and stays valid", "args": [{**REF, field: value}]}
               for field, value in (("session_key", "b" * 64), ("machine", "host-b"), ("provider", "claude"),
                                    ("source_session_id", "other-session"), ("project_path", "/approved/Other"),
                                    ("updated_at", "2026-10-24T10:00:01+00:00"))]
    invalid = [
        ("a missing field", {key: value for key, value in REF.items() if key != "updated_at"}),
        ("an extra field", {**REF, "title": "not a binding field"}),
        ("a session key that is not 64 hexadecimal digits", {**REF, "session_key": "A" * 64}),
        ("a short session key", {**REF, "session_key": "a" * 63}),
        ("a provider that is not supported", {**REF, "provider": "other"}),
        ("a machine name with a capital letter", {**REF, "machine": "Host-A"}),
        ("a machine name of 65 characters", {**REF, "machine": "h" * 65}),
        ("a source session id of 513 characters", {**REF, "source_session_id": "s" * 513}),
        ("a source session id with a control character", {**REF, "source_session_id": "s\nid"}),
        ("an empty source session id", {**REF, "source_session_id": ""}),
        ("a relative project path", {**REF, "project_path": "Demo"}),
        ("a timestamp without a zone", {**REF, "updated_at": "2026-10-24T10:00:00"}),
        ("a timestamp that is not a date", {**REF, "updated_at": "yesterday"}),
        ("a reference that is not an object", ["a" * 64]),
    ]
    digests = [{"name": "the reference", "args": [REF]},
               {"name": "the same reference with its keys in reverse order", "args": [dict(reversed(list(REF.items())))]},
               {"name": "a Z suffix is a different text and so a different digest", "args": [{**REF, "updated_at": "2026-10-24T10:00:00Z"}]}]
    digests += changed + [{"name": "invalid: " + name, "args": [value]} for name, value in invalid]
    paths = [
        ("a POSIX path is normalised", "host-a", "/approved/Demo/../Demo//app/"),
        ("a Windows path is lower-cased and slashes are unified", "host-a", "C:/CODE/Demo\\child"),
        ("a Windows path with a dot segment", "host-a", "C:\\Code\\.\\Demo"),
        ("a path with a drive but no root is not Windows-absolute", "host-a", "C:Demo"),
        ("a relative path is refused", "host-a", "approved/Demo"),
        ("a path with a control character is refused", "host-a", "/approved/\nDemo"),
        ("a path of 4096 characters", "host-a", "/" + "p" * 4095),
        ("a path of 4097 characters is refused", "host-a", "/" + "p" * 4096),
        ("a machine name that is not a node name is refused", "Host A", "/approved/Demo"),
        ("a path that is not text is refused", "host-a", None),
    ]
    binding = {"project": "repo-one", "machine": "host-a", "path": "/approved/Demo"}
    child = {**REF, "project_path": "/approved/Demo/.claude/worktrees/one"}
    windows = {**REF, "machine": "host-w", "project_path": "C:\\CODE\\Demo\\child"}
    grants = [
        ("an exact binding allows its path", [binding], "repo-one", REF),
        ("another project is refused", [binding], "repo-other", REF),
        ("another machine is refused", [{**binding, "machine": "host-b"}], "repo-one", REF),
        ("a child path needs a subtree binding", [binding], "repo-one", child),
        ("a subtree binding allows a child path", [{**binding, "subtree": True}], "repo-one", child),
        ("a subtree binding stops at the path boundary", [{**binding, "subtree": True}], "repo-one", {**REF, "project_path": "/approved/DemoOther"}),
        ("a subtree flag that is not a boolean is ignored", [{**binding, "subtree": "yes"}], "repo-one", child),
        ("a Windows subtree binding matches without case or slash style",
         [{**binding, "machine": "host-w", "path": "c:/code/demo", "subtree": True}], "repo-one", windows),
        ("a Windows subtree binding stops at the path boundary",
         [{**binding, "machine": "host-w", "path": "c:/code/demo-other", "subtree": True}], "repo-one", windows),
        ("a binding with an invalid path is skipped", [{**binding, "path": "relative"}, binding], "repo-one", REF),
        ("bindings that are not a list allow nothing", {"project": "repo-one"}, "repo-one", REF),
        ("an invalid reference is refused before any binding is read", [binding], "repo-one", {**REF, "provider": "other"}),
    ]
    return [
        {"function": "swarmhub.private_history.context_ref_digest", "cases": digests},
        {"function": "swarmhub.private_history.project_path",
         "cases": [{"name": name, "args": [machine, value]} for name, machine, value in paths]},
        {"function": "swarmhub.private_history.grant_allows",
         "cases": [{"name": name, "args": [bindings, project, ref]} for name, bindings, project, ref in grants]},
    ]


def quote_cases():
    # `BODY` repeats every 21 characters, so any 240-character window of it has many matching neighbours; `UNIQUE` does not.
    context = json.dumps([{"text": BODY}])
    unique = " ".join(f"Entry {i} states fact {i * 7}." for i in range(40))
    unique_context = json.dumps([{"text": unique}])
    other = "A different paraphrased description. " * 20
    items = [
        ("239 characters of the source are allowed", BODY[:239], context),
        ("240 characters of the source are refused", BODY[:240], context),
        ("a paraphrase prefix before 240 exact characters is refused", "Paraphrase prefix " + BODY[17:257], context),
        ("a different paraphrase is allowed", other, context),
        ("a quote of 239 characters inside a longer summary is allowed", other + unique[:239] + other, unique_context),
        ("a quote of 240 characters inside a longer summary is refused", other + unique[:240] + other, unique_context),
        ("a summary shorter than the window is never an echo", "short", context),
        ("an empty summary is never an echo", "", context),
        ("the context is compared as raw text when it is not a list", BODY[:240], json.dumps({"text": BODY})),
        ("the context is compared as raw text when it is not JSON", BODY[:240], BODY),
        ("each message text of the list is a source of its own", unique[:240], json.dumps([{"text": "unrelated"}, {"text": unique}])),
        ("entries without a text field do not stop the scan", unique[:240], json.dumps([{"role": "user"}, {"text": 7}, "x", {"text": unique}])),
        ("a source shorter than the window never matches", unique[:240], json.dumps([{"text": unique[:239]}])),
        ("the raw context text is a source too", unique[:240], "prefix " + unique + " suffix"),
    ]
    return [{"function": "swarmhub.worker._archive_quote_echo",
             "cases": [{"name": name, "args": [summary, text]} for name, summary, text in items]}]


FILES = {
    "session_links": ("P2-02", ["tests/test_session_links.py::test_rejects_unbounded_ids_relative_paths_controls_and_platform_mismatch",
                                "tests/test_session_links.py::test_actual_invocation_not_stage_assumption_controls_persistence"], session_cases),
    "private_history_reference": ("P1-20", ["tests/test_private_history.py::test_reference_digest_is_canonical_but_every_binding_field_changes_it",
                                            "tests/test_private_history.py::test_grants_require_project_machine_exact_path_or_explicit_boundary_subtree"], reference_cases),
    "quote_guard": ("P2-10", ["tests/test_worker_private_history.py::test_quote_guard_threshold_allows_short_facts_but_rejects_exact_240_characters"], quote_cases),
}


def decide(function, case):
    module, name = function.rsplit(".", 1)
    target = getattr(importlib.import_module(module), name)
    try:
        value = target(*case.get("args", []), **case.get("kwargs", {}))
        json.dumps(value, allow_nan=False)
        return {"value": value}
    except Exception as error:  # the exception class is part of v1's decision
        return {"raises": type(error).__name__}


def build(name):
    consumer, covers, make = FILES[name]
    groups = []
    for group in make():
        cases = [{**case, "expect": decide(group["function"], case)} for case in group["cases"]]
        groups.append({"function": group["function"], "cases": cases})
    return {"consumer": consumer, "covers": covers, "groups": groups}


def render(name):
    return json.dumps(build(name), indent=1, sort_keys=True, ensure_ascii=False) + "\n"


def main(argv):
    mode = argv[1] if len(argv) > 1 else "--check"
    if mode not in {"--check", "--write"}:
        print(__doc__)
        return 2
    problems = []
    for name in sorted(FILES):
        path = HERE / (name + ".json")
        text = render(name)
        if mode == "--write":
            path.write_text(text)
        elif not path.is_file() or path.read_text() != text:
            problems.append(name + ".json differs from what v1 decides now")
    for problem in problems:
        print(problem, file=sys.stderr)
    return 1 if problems else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
