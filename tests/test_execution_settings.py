"""Durable owner profiles retain explicit inheritance and immutable job policy."""
from copy import deepcopy
import json
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

from swarmhub.adapters import build_command, run_harness
from swarmhub.controller import Conflict, Controller
from swarmhub.execution_settings import (effective_profile, get_defaults, node_profiles, set_defaults,
    set_node_profile, validate_model, validate_profile, validate_reasoning_effort, read_local_model_catalog, MAX_MODEL_CACHE)


class ExecutionSettingsTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(); self.addCleanup(self.temp.cleanup)
        self.config = {"data_dir": self.temp.name, "projects": {"demo": {"authorization": "Fixture"}},
                       "worker_tokens": {"one": "/private/worker.key"}, "worker_projects": {"one": ["demo"]},
                       "execution_settings": {"codex_home": str(Path(self.temp.name) / "codex-home")}}
        self.c = Controller(deepcopy(self.config)); self.addCleanup(self.c.store.close)
        self.c.store.put("nodes", {"id": "one", "machine": "fixture-node", "projects": ["demo"],
                                 "enabled": False, "revoked": False, "credential_hash": "PRIVATE_NEVER_RETURN"})

    def test_fresh_defaults_options_and_unavailable_catalog_are_truthful(self):
        value = get_defaults(self.c)
        self.assertEqual(value["defaults"], {
            "codex": {"permission_mode": "full_access", "model": None, "reasoning_effort": None},
            "claude": {"permission_mode": "bypass_permissions", "model": None, "reasoning_effort": None}})
        self.assertIn("high", value["options"]["codex"]["reasoning_efforts"])
        self.assertIn("xhigh", value["options"]["claude"]["reasoning_efforts"])
        self.assertFalse(value["model_catalog"]["available"])
        self.assertEqual(effective_profile(self.c, "one", "codex"), {"permission_mode": "full_access"})

    def test_workspace_patch_is_durable_idempotent_and_keeps_unedited_provider(self):
        body = {"defaults": {"codex": {"permission_mode": "workspace_write", "model": "owner/model-v2", "reasoning_effort": "high"}},
                "idempotency_key": "defaults"}
        first = set_defaults(self.c, body)
        self.assertEqual(first, set_defaults(self.c, body))
        self.assertIsNone(first["defaults"]["claude"]["model"])
        restarted = Controller(deepcopy(self.config), store=self.c.store)
        self.assertEqual(get_defaults(restarted)["defaults"], first["defaults"])
        self.assertEqual(effective_profile(restarted, "one", "codex"), body["defaults"]["codex"])
        with self.assertRaises(Conflict):
            set_defaults(self.c, {"defaults": {"codex": {"model": "different-model"}}, "idempotency_key": "defaults"})

    def test_node_null_means_local_default_and_absent_means_workspace_inheritance(self):
        set_defaults(self.c, {"defaults": {"codex": {"model": "global-model", "reasoning_effort": "high"}}})
        first = set_node_profile(self.c, "one", {"modes": {"codex": "read_only"},
            "profiles": {"codex": {"model": None, "reasoning_effort": "low"}}, "idempotency_key": "node-profile"})
        self.assertEqual(first["node"]["execution_profiles"]["codex"], {"permission_mode": "read_only", "model": None, "reasoning_effort": "low"})
        self.assertEqual(first["node"]["effective_profiles"]["codex"], {"permission_mode": "read_only", "reasoning_effort": "low"})
        self.assertEqual(first, set_node_profile(self.c, "one", {"modes": {"codex": "read_only"},
            "profiles": {"codex": {"model": None, "reasoning_effort": "low"}}, "idempotency_key": "node-profile"}))
        # Profile replacement clears omitted model override back to inheritance.
        set_node_profile(self.c, "one", {"profiles": {"codex": {"reasoning_effort": None}}})
        self.assertEqual(effective_profile(self.c, "one", "codex"), {"permission_mode": "read_only", "model": "global-model"})
        set_node_profile(self.c, "one", {"modes": {"codex": None}, "profiles": {"codex": None}})
        self.assertEqual(node_profiles(self.c, "one")["execution_profiles"], {})
        self.assertEqual(effective_profile(self.c, "one", "codex"), {"permission_mode": "full_access", "model": "global-model", "reasoning_effort": "high"})

    def test_node_scope_credentials_disabled_state_and_active_job_are_preserved(self):
        before = self.c.store.get("nodes", "one")
        job = {"id": "active-job", "run_id": "run-fixture", "project": "demo", "status": "running", "worker_id": "one",
               "harness_profile": {"permission_mode": "workspace_write", "model": "captured-model"}}
        self.c.store.put("jobs", job)
        response = set_node_profile(self.c, "one", {"profiles": {"codex": {"model": "new-model"}}})
        after = self.c.store.get("nodes", "one")
        for key in before:
            self.assertEqual(after[key], before[key])
        self.assertEqual(self.c.store.get("jobs", job["id"]), job)
        self.assertFalse(response["node"]["enabled"])
        self.assertNotIn("PRIVATE_NEVER_RETURN", json.dumps(response))
        restarted = Controller(deepcopy(self.config), store=self.c.store)
        self.assertEqual(effective_profile(restarted, "one", "codex")["model"], "new-model")

    def test_unknown_revoked_nodes_and_unsupported_profile_fields_are_rejected(self):
        with self.assertRaises(KeyError): set_node_profile(self.c, "unknown", {"modes": {"codex": "read_only"}})
        node = self.c.store.get("nodes", "one"); node["revoked"] = True; self.c.store.put("nodes", node)
        with self.assertRaises(PermissionError): set_node_profile(self.c, "one", {"profiles": {"codex": {"model": "model"}}})
        for body in ({"defaults": {"codex": {"args": ["--danger"]}}}, {"defaults": {"other": {}}},
                     {"defaults": {"claude": {"reasoning_effort": "ultra"}}}, {"defaults": {"codex": {"binary": "/private/executable"}}}):
            with self.subTest(body=body), self.assertRaises(ValueError): set_defaults(self.c, body)
        for body in ({"profiles": {"codex": {"permission_mode": "full_access"}}}, {"modes": {"other": "read_only"}}, {"shell": "run"}):
            with self.subTest(body=body), self.assertRaises(ValueError): set_node_profile(self.c, "one", body)

    def test_validation_allows_model_ids_but_never_flags_urls_or_shell_strings(self):
        for model in ("gpt-6.1-sol", "claude-opus-4-6", "owner/model", "us.anthropic.claude-v1:0"):
            self.assertEqual(validate_model(model), model)
        for model in ("--model=other", "a b", "a;run", "$(command)", "`command`", "https://user:password@example.invalid/model", "owner/../secret", "x" * 161, {}):
            with self.subTest(model=model), self.assertRaises(ValueError): validate_model(model)
        self.assertEqual(validate_profile("claude", {"model": None, "reasoning_effort": "max"}), {"model": None, "reasoning_effort": "max"})
        with self.assertRaises(ValueError): validate_reasoning_effort("codex", False)

    def test_local_catalog_whitelists_cached_metadata_and_never_identity_or_instructions(self):
        home = Path(self.config["execution_settings"]["codex_home"]); home.mkdir()
        cache = {"fetched_at": "2026-10-24T10:00:00Z", "identity": "PRIVATE_IDENTITY_SENTINEL", "etag": "PRIVATE_ETAG_SENTINEL",
            "models": [{"slug": "gpt-fixture", "display_name": "Fixture model", "visibility": "list",
                "default_reasoning_level": "high", "supported_reasoning_levels": [{"effort": "low", "description": "PRIVATE_DESCRIPTION_SENTINEL"},
                    {"effort": "high"}, {"effort": "unknown-effort"}, {"effort": "high"}],
                "base_instructions": "PRIVATE_INSTRUCTIONS_SENTINEL", "other_field": "PRIVATE_OTHER_SENTINEL"},
                {"slug": "--override"}, {"slug": "GPT-FIXTURE"}]}
        (home / "models_cache.json").write_text(json.dumps(cache))
        catalog = read_local_model_catalog({"codex_home": str(home)})
        self.assertTrue(catalog["available"])
        self.assertTrue(catalog["cached"])
        self.assertEqual(catalog["fetched_at"], cache["fetched_at"])
        self.assertEqual(catalog["models"], [{"id": "gpt-fixture", "label": "Fixture model", "visibility": "list",
            "reasoning_efforts": ["low", "high"], "default_reasoning_effort": "high"}])
        self.assertNotIn("PRIVATE_", json.dumps(catalog))
        self.assertEqual(get_defaults(self.c)["options"]["codex"]["models"], catalog["models"])

    def test_local_catalog_missing_invalid_oversize_and_relative_home_are_unavailable(self):
        home = Path(self.config["execution_settings"]["codex_home"]); home.mkdir()
        path = home / "models_cache.json"
        for value in ("not-json", json.dumps({"identity": "PRIVATE_SENTINEL", "models": {}})):
            path.write_text(value)
            result = read_local_model_catalog({"codex_home": str(home)})
            self.assertFalse(result["available"])
            self.assertNotIn("PRIVATE_SENTINEL", json.dumps(result))
        with path.open("wb") as stream:
            stream.truncate(MAX_MODEL_CACHE + 1)
        self.assertFalse(read_local_model_catalog({"codex_home": str(home)})["available"])
        self.assertFalse(read_local_model_catalog({"codex_home": "relative/home"})["available"])


class AdapterProfileTests(unittest.TestCase):
    def command(self, harness, settings, stage="implement"):
        with patch("swarmhub.adapters.resolve_binary", return_value="/trusted/" + harness), patch("swarmhub.adapters.evidence_supported", return_value=True):
            return build_command(harness, settings, Path("/work/tree"), stage)

    def test_model_and_effort_use_trusted_argv_without_permission_conflicts(self):
        command = self.command("codex", {"model": "gpt-6.1-sol", "reasoning_effort": "high"})
        self.assertEqual(command[command.index("--model") + 1], "gpt-6.1-sol")
        self.assertIn('model_reasoning_effort="high"', command)
        self.assertIn("--dangerously-bypass-approvals-and-sandbox", command)
        self.assertNotIn("--sandbox", command)
        command = self.command("claude", {"model": "opus", "reasoning_effort": "max"})
        self.assertEqual(command[command.index("--effort") + 1], "max")
        self.assertEqual(command[command.index("--model") + 1], "opus")

    def test_evidence_uses_model_effort_but_keeps_no_tools_and_ephemeral(self):
        for harness, mode in (("codex", "full_access"), ("claude", "bypass_permissions")):
            command = self.command(harness, {"permission_mode": mode, "model": "owner-model", "reasoning_effort": "high"}, "evidence_answer")
            self.assertEqual(command[command.index("--model") + 1], "owner-model")
            self.assertFalse(any("bypass" in value or "danger" in value for value in command))
            if harness == "codex": self.assertIn("--ephemeral", command)
            else: self.assertEqual(command[command.index("--tools") + 1], "")

    def test_legacy_override_arguments_cannot_stack_over_owner_model_or_effort(self):
        for args in (["--model", "other"], ["-mother"], ["--effort=low"], ["--reasoning-effort", "low"]):
            with self.subTest(args=args), self.assertRaisesRegex(ValueError, "reasoning_effort"):
                self.command("codex", {"model": "owner-model", "reasoning_effort": "high", "args": args})

    def test_metadata_distinguishes_requested_alias_and_returned_model(self):
        def process(argv, cwd, **options):
            for event in ({"type": "system", "subtype": "init", "model": "claude-real-model"},
                          {"type": "result", "subtype": "success", "result": "done"}):
                options["on_line"]("stdout", json.dumps(event))
            return {"returncode": 0, "error": None, "duration_s": .1}
        with patch("swarmhub.adapters.resolve_binary", return_value="/trusted/claude"), patch("swarmhub.adapters.run_process", side_effect=process):
            result = run_harness("claude", {"model": "opus", "reasoning_effort": "high"}, "request", Path("/work/tree"), "implement")
        self.assertEqual(result["data"]["requested_model"], "opus")
        self.assertEqual(result["data"]["returned_model"], "claude-real-model")
        self.assertEqual(result["data"]["requested_reasoning_effort"], "high")


if __name__ == "__main__": unittest.main()
