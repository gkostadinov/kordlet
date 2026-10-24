"""Private capability opt-outs never relax context-only isolation."""
from pathlib import Path
import sys
import unittest
from unittest.mock import patch

from swarmhub.adapters import build_command, evidence_supported


class ContextCapabilityTests(unittest.TestCase):
    def test_false_withholds_capability_before_binary_or_help_probe(self):
        with patch("swarmhub.adapters.resolve_binary") as binary, \
             patch("swarmhub.adapters._evidence_capabilities") as probe:
            self.assertFalse(evidence_supported("codex", {"context_only_enabled": False}))
        binary.assert_not_called()
        probe.assert_not_called()

    def test_invalid_flag_values_fail_closed_without_probing(self):
        with patch("swarmhub.adapters.resolve_binary") as binary, \
             patch("swarmhub.adapters._evidence_capabilities") as probe:
            for value in (None, 0, 1, "true", "false", [], {}):
                with self.subTest(value=value):
                    self.assertFalse(evidence_supported("codex", {"context_only_enabled": value}))
        binary.assert_not_called()
        probe.assert_not_called()

    def test_default_and_true_still_require_existing_isolation_probe(self):
        with patch("swarmhub.adapters.resolve_binary", return_value=sys.executable), \
             patch("swarmhub.adapters._evidence_capabilities", return_value=True) as probe:
            self.assertTrue(evidence_supported("codex", {}))
            self.assertTrue(evidence_supported("codex", {"context_only_enabled": True}))
            self.assertEqual(probe.call_count, 2)
        with patch("swarmhub.adapters.resolve_binary", return_value=sys.executable), \
             patch("swarmhub.adapters._evidence_capabilities", side_effect=ValueError("Required isolation unavailable")):
            self.assertFalse(evidence_supported("codex", {"context_only_enabled": True}))

    def test_opt_out_does_not_change_other_harness_capability(self):
        with patch("swarmhub.adapters.resolve_binary", return_value=sys.executable), \
             patch("swarmhub.adapters._evidence_capabilities", return_value=True) as probe:
            self.assertFalse(evidence_supported("codex", {"context_only_enabled": False}))
            self.assertTrue(evidence_supported("claude", {}))
        self.assertEqual(probe.call_count, 1)
        self.assertEqual(probe.call_args.args[0], "claude")

    def test_normal_coding_stages_keep_identical_commands(self):
        with patch("swarmhub.adapters.resolve_binary", return_value="codex"), \
             patch("swarmhub.adapters._evidence_capabilities") as probe:
            for stage in ("plan", "implement", "review"):
                with self.subTest(stage=stage):
                    self.assertEqual(build_command("codex", {}, Path("/owned-worktree"), stage),
                        build_command("codex", {"context_only_enabled": False}, Path("/owned-worktree"), stage))
        probe.assert_not_called()

    def test_disabled_context_command_is_rejected_without_relaxing_isolation(self):
        with patch("swarmhub.adapters.resolve_binary", return_value="codex"), \
             patch("swarmhub.adapters._evidence_capabilities") as probe:
            with self.assertRaisesRegex(ValueError, "cannot safely answer"):
                build_command("codex", {"context_only_enabled": False}, Path("/empty"), "evidence_answer")
        probe.assert_not_called()


if __name__ == "__main__": unittest.main()
