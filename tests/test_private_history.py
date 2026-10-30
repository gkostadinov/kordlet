"""Bounded, authenticated private archive reads without public transcript payloads."""
import copy
import hashlib
import json
from pathlib import Path
import subprocess
import tempfile
from types import SimpleNamespace
import unittest
from unittest.mock import patch
import urllib.error

from swarmhub.private_history import (ArchiveReader, HistoryError, HistoryPaths, MAX_CONTEXT, MAX_RESPONSE,
                                     context_ref_digest, grant_allows)


class Response:
    def __init__(self, value=None, raw=None, headers=None, status=200):
        self.raw = json.dumps(value).encode() if raw is None else raw
        self.status = status
        self.headers = {"Content-Type": "application/json", **(headers or {})}
        self.requests = []
    def __enter__(self): return self
    def __exit__(self, *_): pass
    def read(self, maximum):
        self.requests.append(maximum)
        return self.raw[:maximum]


class PrivateHistoryTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(); self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.key = self.root / "reader.key"
        self.key.write_text("private-reader-fixture-credential-123456")
        self.key.chmod(0o600)
        self.reader = ArchiveReader({"enabled": True, "token_file": str(self.key), "timeout_s": 100})
        self.ref = {"session_key": "a" * 64, "machine": "macbook", "provider": "codex", "source_session_id": "source-session-id",
                    "project_path": "/approved/Orbit", "updated_at": "2026-10-24T10:00:00+00:00"}
        self.meta = {"session_key": "a" * 64, "machine": "macbook", "provider": "codex", "source_session_id": "source-session-id",
                     "project": "/approved/Orbit", "updated_at": "2026-10-24T10:00:00Z", "message_count": 25, "title": "Approved session"}

    def page(self, count=2, text="PRIVATE_CONTEXT_SENTINEL"):
        return {"session": copy.deepcopy(self.meta), "messages": [
            {"role": "user" if i % 2 else "assistant", "order": i, "timestamp": "2026-10-24T10:00:00Z", "text": text}
            for i in range(1, count + 1)], "has_more": False}

    def test_uses_only_fixed_loopback_with_header_auth_no_redirects_or_proxies(self):
        response = Response({"items": [self.meta], "next_cursor": None, "has_more": False, "total": 1})
        with patch.object(self.reader._opener, "open", return_value=response) as opened:
            page = self.reader.list_page(node="macbook", provider="codex", limit=3)
        request = opened.call_args.args[0]
        self.assertTrue(request.full_url.startswith("http://127.0.0.1:8785/v1/sessions?"))
        self.assertNotIn(self.key.read_text(), request.full_url)
        self.assertEqual(request.get_header("Authorization"), "Bearer " + self.key.read_text())
        self.assertEqual(opened.call_args.kwargs["timeout"], 20)
        self.assertEqual(page["items"][0]["project"], "/approved/Orbit")
        self.assertEqual(response.requests, [MAX_RESPONSE + 1])
        handlers = self.reader._opener.handlers
        self.assertFalse(any(type(handler).__name__ == "HTTPRedirectHandler" for handler in handlers))
        self.assertTrue(any(type(handler).__name__ == "_NoRedirect" for handler in handlers))
        for url in ("https://127.0.0.1:8785", "http://localhost:8785", "http://127.0.0.1:8786", "https://remote.invalid"):
            with self.assertRaises(HistoryError):
                ArchiveReader({"enabled": True, "token_file": str(self.key), "url": url})

    def test_redirect_transport_or_oversize_errors_never_copy_private_response(self):
        with patch.object(self.reader._opener, "open", side_effect=urllib.error.HTTPError("http://private", 302, "PRIVATE_CONTEXT_SENTINEL", {}, None)):
            with self.assertRaises(HistoryError) as raised:
                self.reader.list_page()
            self.assertNotIn("PRIVATE_CONTEXT_SENTINEL", str(raised.exception))
        for response in (Response(raw=b"x" * (MAX_RESPONSE + 1)), Response({}, headers={"Content-Length": str(MAX_RESPONSE + 1)})):
            with patch.object(self.reader._opener, "open", return_value=response), self.assertRaises(HistoryError):
                self.reader.list_page()

    def test_invalid_metadata_row_does_not_prevent_bounded_neighbor_discovery(self):
        invalid = {**self.meta, "project": ""}
        with patch.object(self.reader, "_get", return_value={"items": [invalid, self.meta], "has_more": False}):
            self.assertEqual(len(self.reader.list_page(limit=2)["items"]), 1)
        for limit in (0, 101, True):
            with self.assertRaises(HistoryError): self.reader.list_page(limit=limit)

    def test_context_requires_exact_identity_and_never_uses_unrelated_session(self):
        for key, value in (("session_key", "b" * 64), ("machine", "windows"), ("provider", "claude"),
                           ("source_session_id", "different-session"), ("project", "/unrelated")):
            response = self.page(); response["session"][key] = value
            if key == "machine": response["session"]["project"] = "C:\\unrelated"
            with self.subTest(key=key), patch.object(self.reader, "_get", return_value=response), self.assertRaises(HistoryError):
                self.reader.read_context(self.ref)

    def test_same_project_cwd_change_requires_both_live_approved_paths(self):
        response = self.page()
        response["session"]["project"] = "/approved/Orbit"
        ref = {**self.ref, "project_path": "/approved/Orbit/apps/native_preview"}
        bindings = [{"project": "repo-one", "machine": "macbook", "path": "/approved/Orbit", "subtree": True}]
        with patch.object(self.reader, "_get", return_value=response):
            context = self.reader.read_context(ref, project="repo-one", bindings=bindings)
            self.assertEqual(context.project_path, "/approved/Orbit")
            self.assertEqual(context.proof()["project_path"], "/approved/Orbit")
            with self.assertRaises(HistoryError): self.reader.read_context(ref)
            with self.assertRaises(HistoryError): self.reader.read_context(ref, project="other-project", bindings=bindings)
            only_original = [{"project": "repo-one", "machine": "macbook", "path": ref["project_path"]}]
            with self.assertRaises(HistoryError): self.reader.read_context(ref, project="repo-one", bindings=only_original)
            only_current = [{"project": "repo-one", "machine": "macbook", "path": response["session"]["project"]}]
            with self.assertRaises(HistoryError): self.reader.read_context(ref, project="repo-one", bindings=only_current)
        cross = {**response, "session": {**response["session"], "project": "/approved/Other"}}
        with patch.object(self.reader, "_get", return_value=cross), self.assertRaises(HistoryError):
            self.reader.read_context(ref, project="repo-one", bindings=bindings)

    def test_windows_cwd_parent_move_accepts_two_exact_approved_bindings(self):
        parent = "C:\\Users\\Person\\Orbit\\build\\qa"
        original = parent + "\\apps\\desktop\\src-tauri\\src\\native_preview"
        ref = {**self.ref, "machine": "windows", "project_path": original}
        response = self.page(); response["session"].update(machine="windows", project=parent)
        bindings = [{"project": "repo-one", "machine": "windows", "path": path} for path in (original, parent)]
        with patch.object(self.reader, "_get", return_value=response):
            context = self.reader.read_context(ref, project="repo-one", bindings=bindings)
        self.assertEqual(context.project_path, parent)
        self.assertFalse(context.cache_behind)

    def test_older_observation_is_labelled_without_inventing_message_loss(self):
        response = self.page(); response["session"]["updated_at"] = "2026-10-23T10:00:00Z"
        with patch.object(self.reader, "_get", return_value=response):
            context = self.reader.read_context(self.ref)
        self.assertTrue(context.cache_behind)
        self.assertTrue(context.proof()["cache_behind"])
        self.assertEqual(context.source_updated_at, "2026-10-23T10:00:00Z")
        self.assertEqual(context.message_count, 2)
        self.assertFalse(context.truncated)
        self.assertLessEqual(len(context.text), MAX_CONTEXT)

    def test_context_is_latest_bounded_data_with_hash_only_public_proof(self):
        response = self.page(25, "PRIVATE_CONTEXT_SENTINEL " * 100)
        response["has_more"] = True
        with patch.object(self.reader, "_get", return_value=response) as requested:
            context = self.reader.read_context(self.ref)
        self.assertEqual(requested.call_args.args[1], {"direction": "backward", "limit": 25})
        self.assertLessEqual(len(context.text), MAX_CONTEXT)
        self.assertTrue(context.truncated)
        self.assertLess(context.message_count, 25)
        self.assertEqual(json.loads(context.text)[-1]["order"], 25)
        self.assertEqual(context.sha256, hashlib.sha256(context.text.encode()).hexdigest())
        self.assertNotIn("PRIVATE_CONTEXT_SENTINEL", repr(context))
        self.assertNotIn("PRIVATE_CONTEXT_SENTINEL", json.dumps(context.proof()))
        self.assertNotIn("text", context.proof())

    def test_missing_or_tool_context_fails_closed(self):
        for changes in ({"messages": []}, {"messages": [{"role": "system", "order": 1, "text": "untrusted"}]},
                        {"messages": [{"role": "user", "order": 1, "text": "x" * 4097}]}):
            response = {**self.page(), **changes}
            with patch.object(self.reader, "_get", return_value=response), self.assertRaises(HistoryError):
                self.reader.read_context(self.ref)

    def test_grants_require_project_machine_exact_path_or_explicit_boundary_subtree(self):
        binding = {"project": "repo-one", "machine": "macbook", "path": "/approved/Orbit"}
        self.assertTrue(grant_allows([binding], "repo-one", self.ref))
        self.assertFalse(grant_allows([binding], "repo-other", self.ref))
        self.assertFalse(grant_allows([{**binding, "machine": "macos-vm"}], "repo-one", self.ref))
        child = {**self.ref, "project_path": "/approved/Orbit/.claude/worktrees/one"}
        self.assertFalse(grant_allows([binding], "repo-one", child))
        self.assertTrue(grant_allows([{**binding, "subtree": True}], "repo-one", child))
        self.assertFalse(grant_allows([{**binding, "subtree": True}], "repo-one", {**self.ref, "project_path": "/approved/OrbitOther"}))
        windows = {**self.ref, "machine": "windows", "project_path": "C:\\CODE\\Orbit\\child"}
        self.assertTrue(grant_allows([{**binding, "machine": "windows", "path": "c:/code/orbit", "subtree": True}], "repo-one", windows))
        self.assertFalse(grant_allows([{**binding, "machine": "windows", "path": "c:/code/orbit-other", "subtree": True}], "repo-one", windows))

    def test_any_configured_machine_name_works_and_windows_paths_are_known_by_their_drive(self):
        studio = {**self.ref, "machine": "studio-pc", "project_path": "D:\\Work\\Orbit\\app"}
        self.assertTrue(grant_allows([{"project": "repo-one", "machine": "studio-pc", "path": "d:/work/orbit", "subtree": True}], "repo-one", studio))
        self.assertFalse(grant_allows([{"project": "repo-one", "machine": "laptop", "path": "d:/work/orbit", "subtree": True}], "repo-one", studio))
        for machine in ("Studio PC", "../macbook", "", None, "x" * 65):
            with self.assertRaises(HistoryError):
                self.reader.list_page(node=machine)

    def test_reference_digest_is_canonical_but_every_binding_field_changes_it(self):
        digest = context_ref_digest(self.ref)
        self.assertEqual(digest, context_ref_digest(dict(reversed(list(self.ref.items())))))
        self.assertNotEqual(digest, context_ref_digest({**self.ref, "project_path": "/approved/Other"}))

    def test_path_discovery_reads_only_local_git_metadata_caches_no_session_text_and_rotates(self):
        source = self.root / "Orbit"; source.mkdir()
        reader = SimpleNamespace(list_page=lambda **_: {"items": [{"project": str(source)}], "next_cursor": None})
        state = self.root / "state"; state.mkdir()
        discovery = HistoryPaths(reader, "macbook", state)
        with patch("swarmhub.private_history.subprocess.run", return_value=subprocess.CompletedProcess([], 0, "https://github.com/owner/Orbit.git\n")) as process:
            discovery.scan()
        self.assertEqual(discovery.observations(), [{"path": str(source), "github_repo": "owner/orbit"}])
        self.assertEqual(process.call_args.args[0], ["git", "-C", str(source), "remote", "get-url", "--all", "origin"])
        self.assertNotIn("fetch", process.call_args.args[0])
        cached = json.loads(discovery.cache.read_text())
        self.assertEqual(set(cached), {"node", "paths"})
        self.assertEqual(discovery.cache.stat().st_mode & 0o077, 0)
        for index in range(40): discovery.paths[str(self.root / str(index))] = "owner/repo"
        first = discovery.observations(); second = discovery.observations()
        self.assertEqual(len(first), 32)
        self.assertEqual(len(second), 32)
        self.assertNotEqual(first, second)

    def test_path_discovery_does_not_publish_credential_urls(self):
        source = self.root / "Orbit"; source.mkdir()
        reader = SimpleNamespace(list_page=lambda **_: {"items": [{"project": str(source)}], "next_cursor": None})
        discovery = HistoryPaths(reader, "macbook", self.root)
        with patch("swarmhub.private_history.subprocess.run", return_value=subprocess.CompletedProcess([], 0, "https://secret@github.com/owner/Orbit.git\n")):
            discovery.scan()
        self.assertEqual(discovery.observations(), [])


if __name__ == "__main__": unittest.main()
