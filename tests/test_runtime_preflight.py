"""No installs/network: fake installed runtimes plus optional local npm-semver reads."""
import copy
import json
import os
from pathlib import Path
import sys
import tempfile
import unittest
from unittest.mock import patch

from swarmhub import runtime_preflight as rp


class RuntimePreflightTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(); self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name).resolve(); self.project = self.root / "source"; self.project.mkdir()
        self.environment = {"PATH": "/previous/bin", "CARGO_BUILD_JOBS": "3", "ACME_VITEST_MAX_WORKERS": "2",
                            "RAYON_NUM_THREADS": "4", "CMAKE_BUILD_PARALLEL_LEVEL": "3", "AUTH_FIXTURE": "private-auth-sentinel"}
        self.settings = {"search_known_roots": False, "node_paths": [], "python_paths": []}
        self.runtimes = {}; self.calls = []; self.verdicts = {}; self.failures = {}

    def node(self, version, *, npm=True, corepack=False, platform="linux", arch="x64", windows=False):
        base = self.root / ("runtime-" + version); binary = base / ("node.exe" if windows else "bin/node")
        binary.parent.mkdir(parents=True); binary.write_text("trusted installed runtime fixture")
        package = base / ("node_modules/npm" if windows else "lib/node_modules/npm")
        if npm:
            for relative in ("bin/npm-cli.js", "bin/npx-cli.js", "node_modules/semver/index.js"):
                file = package / relative; file.parent.mkdir(parents=True, exist_ok=True); file.write_text("trusted fixture")
            (package / "package.json").write_text(json.dumps({"version": "11.16.0", "engines": {"node": ">=18"}}))
        if corepack:
            file = base / ("node_modules/corepack/dist/corepack.js" if windows else "lib/node_modules/corepack/dist/corepack.js")
            file.parent.mkdir(parents=True); file.write_text("trusted fixture")
        self.runtimes[str(binary)] = {"version": version, "arch": arch, "platform": platform}
        self.settings["node_paths"].append(str(binary))
        return binary

    def python(self, version="3.12.4", *, arch="x64", platform="linux", bootstrap=True):
        binary = self.root / ("python-" + version) / "bin/python"; binary.parent.mkdir(parents=True); binary.write_text("trusted fixture")
        self.runtimes[str(binary)] = {"version": version, "arch": arch, "platform": platform, "venv": bootstrap, "ensurepip": bootstrap}
        self.settings["python_paths"].append(str(binary)); return binary

    def runner(self, argv, cwd, **kwargs):
        self.calls.append((argv, cwd, kwargs))
        failure = self.failures.get(argv[0])
        if isinstance(failure, Exception): raise failure
        if failure: return {"returncode": None, "error": failure}
        if argv[1] == "-p" or argv[1:3] == ["-I", "-S"]:
            value = json.dumps(self.runtimes[argv[0]])
        elif argv[1] == "-e":
            query = json.loads(kwargs["stdin"])
            value = {"valid": True, "node": {"contradictory": False}, "npm": {"contradictory": False},
                     "compatible": True, "npm_compatible": True, **self.verdicts.get(argv[0], {})}
            if callable(value.get("compatible")):
                value["compatible"] = value["compatible"](query)
            value = json.dumps(value)
        else:
            value = "10.2.0" if argv[1].endswith("pnpm.cjs") else "0.34.5" if "corepack" in argv[1] else "11.16.0"
        kwargs["on_line"]("stdout", value)
        return {"returncode": 0, "error": None}

    def assess(self, tools=("npm",), node=(), npm=(), python=(), **options):
        return rp.assess(rp.Requirements(frozenset(tools), tuple(node), tuple(npm), tuple(python), self.project),
                         self.settings, env=self.environment, runner=self.runner, home=self.root / "home",
                         platform=options.pop("platform", "linux"), arch="x64", **options)

    def manifest(self, body, locked=None):
        package = self.project / "apps/desktop"; package.mkdir(parents=True, exist_ok=True)
        (package / "package.json").write_text(json.dumps(body))
        (package / "package-lock.json").write_text(json.dumps({"packages": locked or {}}))
        return package

    def test_node20_path_regression_selects_compatible_existing_runtime_per_job(self):
        old = self.node("20.16.0"); modern = self.node("24.18.0")
        self.verdicts[str(old)] = {"compatible": False}
        before = copy.deepcopy(self.environment)
        result = self.assess(node=("^20.19.0 || >=22.12.0",))
        self.assertTrue(result.ready, result.reason)
        self.assertEqual(result.tools["node"], [str(modern)])
        self.assertEqual(result.command(["npm", "--prefix", "a folder", "run", "check"])[:2],
                         [str(modern), str(modern.parent.parent / "lib/node_modules/npm/bin/npm-cli.js")])
        self.assertEqual(self.environment, before)
        for key, value in before.items():
            if key != "PATH": self.assertEqual(result.environment[key], value)
        self.assertEqual(result.environment["PATH"], str(modern.parent) + os.pathsep + before["PATH"])
        self.assertFalse(result.public()["repair_code"])

    def test_direct_locked_tool_engines_enforced_but_irrelevant_optional_lock_entry_ignored(self):
        package = self.manifest({"engines": {"node": ">=18"}, "devDependencies": {"vite": "8.0.0"}}, {
            "node_modules/vite": {"engines": {"node": "^20.19.0 || >=22.12.0"}},
            "node_modules/irrelevant-optional": {"optional": True, "engines": {"node": ">=99"}}})
        (package / ".nvmrc").write_text("22.20.0\n")
        req = rp.read_requirements(self.project, [["npm", "--prefix", "apps/desktop", "run", "check"]])
        self.assertIn("^20.19.0 || >=22.12.0", req.node_ranges)
        self.assertIn("22.20.0", req.node_ranges)
        self.assertNotIn(">=99", req.node_ranges)

    def test_explicit_project_pins_are_not_silently_dropped(self):
        self.manifest({"engines": {"node": ">=24"}, "volta": {"node": "22.20.0"}, "packageManager": "npm@11.16.0"})
        (self.project / ".node-version").write_text("24.18.0")
        req = rp.read_requirements(self.project, [["npm", "--prefix", "apps/desktop", "test"]])
        result = rp.assess(req, self.settings, env=self.environment, runner=self.runner)
        self.assertEqual((result.category, result.reason), ("configuration", "project_constraints_contradictory"))
        self.assertEqual(self.calls, [])
        self.assertIn("11.16.0", req.npm_ranges)

    def test_semver_proven_contradiction_is_configuration_not_node_or_code_failure(self):
        node = self.node("24.18.0"); self.verdicts[str(node)] = {"node": {"contradictory": True}}
        result = self.assess(node=("22.20.0", ">=24"))
        self.assertFalse(result.ready)
        self.assertEqual(result.category, "configuration")
        self.assertEqual(result.reason, "project_constraints_contradictory")
        self.assertIsNone(result.install_request)

    def test_owner_binary_pin_cannot_silently_fall_back_to_another_runtime(self):
        old = self.node("20.16.0"); self.node("24.18.0"); self.settings["node_path"] = str(old)
        self.verdicts[str(old)] = {"compatible": False}
        result = self.assess(node=(">=24",))
        self.assertEqual((result.reason, result.category), ("runtime_pin_incompatible", "runtime"))
        self.assertTrue(all(call[0][0] == str(old) for call in self.calls))

    def test_windows_npm_cmd_resolves_to_selected_node_and_fixed_js_without_shell(self):
        node = self.node("24.18.0", windows=True, platform="win32")
        result = self.assess(platform="win32")
        self.assertTrue(result.ready, result.reason)
        command = result.command(["npm.cmd", "--prefix", "folder & name", "test"])
        self.assertEqual(command, [str(node), str(node.parent / "node_modules/npm/bin/npm-cli.js"), "--prefix", "folder & name", "test"])
        self.assertFalse(any(x in command for x in ("cmd.exe", "powershell.exe", "/c")))
        self.assertTrue(result.environment["PATH"].startswith(str(node.parent) + ";"))

    def test_missing_npm_and_corepack_are_explicit_setup_findings(self):
        node = self.node("24.18.0", npm=False)
        self.assertEqual(self.assess().reason, "npm_missing")
        self.settings["node_paths"] = []; self.node("24.19.0")
        result = self.assess(tools=("node", "corepack"))
        self.assertEqual(result.reason, "corepack_missing")
        self.assertFalse(result.public()["repair_code"])

    def test_pinned_corepack_package_manager_is_read_without_running_or_downloading_it(self):
        self.manifest({"packageManager": "pnpm@10.2.0", "dependencies": {"fixture": "1.0.0"}})
        req = rp.read_requirements(self.project, [["pnpm", "--dir", "apps/desktop", "test"]])
        self.assertIn("pnpm", req.tools)
        self.node("24.18.0", corepack=True)
        missing = rp.assess(req, self.settings, env=self.environment, runner=self.runner, platform="linux", arch="x64")
        self.assertEqual(missing.reason, "pinned_manager_missing")
        cli = self.root / "manager/pnpm.cjs"; cli.parent.mkdir(); cli.write_text("trusted installed manager")
        self.settings["manager_paths"] = {"pnpm@10.2.0": str(cli)}
        result = rp.assess(req, self.settings, env=self.environment, runner=self.runner, platform="linux", arch="x64")
        self.assertTrue(result.ready, result.reason)
        self.assertEqual(result.command(["pnpm", "test"])[-1], "test")
        self.assertEqual(result.command(["pnpm", "test"])[1], str(cli))
        self.assertEqual(result.command(["corepack", "pnpm", "install"])[1:], [str(cli), "install"])
        first = req.fingerprint
        self.manifest({"packageManager": "pnpm@10.3.0", "dependencies": {"fixture": "1.0.0"}})
        self.assertNotEqual(first, rp.read_requirements(self.project, [["pnpm", "--dir", "apps/desktop", "test"]]).fingerprint)
        self.assertTrue(any(call[0][-1] == "--version" and call[0][1] == str(cli) for call in self.calls))
        self.assertFalse(any("install" in call[0] or "pnpm" in call[0] for call in self.calls))

    def test_wrong_architecture_or_operating_system_is_never_ready(self):
        node = self.node("24.18.0", arch="arm64")
        self.assertEqual(self.assess().reason, "runtime_architecture_mismatch")
        self.runtimes[str(node)].update(arch="x64", platform="darwin")
        self.assertEqual(self.assess().reason, "runtime_architecture_mismatch")

    def test_probe_deadline_output_bound_and_error_never_leak_raw_diagnostics(self):
        node = self.node("24.18.0"); self.failures[str(node)] = "timeout"
        result = self.assess()
        self.assertEqual(result.reason, "runtime_probe_timeout")
        self.assertLessEqual(self.calls[0][2]["timeout_s"], 3)
        self.assertEqual(self.calls[0][2]["max_bytes"], 65536)
        self.failures[str(node)] = OSError("PRIVATE_RAW_RUNTIME_ERROR")
        result = self.assess()
        self.assertNotIn("PRIVATE_RAW_RUNTIME_ERROR", json.dumps(result.public()))
        self.assertNotIn("private-auth-sentinel", repr(result))

    def test_total_probe_budget_prevents_an_unbounded_candidate_loop(self):
        self.node("24.18.0"); self.node("24.19.0")
        clock = iter((0, 10, 20, 21, 22, 23))
        for key in self.runtimes: self.failures[key] = "timeout"
        with patch.object(rp.time, "monotonic", side_effect=lambda: next(clock)):
            result = self.assess()
        self.assertEqual(result.reason, "runtime_probe_timeout")
        self.assertEqual(len(self.calls), 1)

    def test_project_path_shim_is_never_probed_even_if_found_on_path_or_configured(self):
        shim = self.project / "node"; shim.write_text("must not execute")
        self.environment["PATH"] = str(self.project)
        self.settings["node_paths"] = [str(shim)]
        result = self.assess()
        self.assertEqual(result.reason, "node_missing")
        self.assertEqual(self.calls, [])

    def test_range_strings_are_json_data_never_executable_js_or_arguments(self):
        node = self.node("24.18.0"); self.verdicts[str(node)] = {"valid": False}
        untrusted = '>=20; require("fs").writeFileSync("DO_NOT_CREATE","bad")'
        result = self.assess(node=(untrusted,))
        self.assertEqual(result.reason, "project_engine_unsupported")
        call = next(call for call in self.calls if call[0][1] == "-e")
        self.assertNotIn(untrusted, call[0])
        self.assertEqual(json.loads(call[2]["stdin"])["node"], [untrusted])
        self.assertNotIn(untrusted, json.dumps(result.public()))

    def test_python_missing_constraint_mismatch_bootstrap_and_selected_absolute_runtime(self):
        result = self.assess(tools=("python",), python=(">=3.11,<3.13",))
        self.assertEqual(result.reason, "python_missing")
        self.python("3.10.9"); chosen = self.python("3.12.4")
        result = self.assess(tools=("python",), python=(">=3.11,<3.13",))
        self.assertTrue(result.ready, result.reason)
        self.assertEqual(result.command(["@python", "-m", "unittest"]), [str(chosen), "-m", "unittest"])
        self.runtimes[str(chosen)]["ensurepip"] = False
        self.assertTrue(self.assess(tools=("python",), python=(">=3.11,<3.13",)).ready)
        self.assertEqual(self.assess(tools=("python", "python_bootstrap"), python=(">=3.11,<3.13",)).reason, "python_bootstrap_missing")

    def test_exec_format_failure_is_an_architecture_finding(self):
        node = self.node("24.18.0"); self.failures[str(node)] = OSError(8, "fixture exec format")
        self.assertEqual(self.assess().reason, "runtime_architecture_mismatch")

    def test_python_constraints_and_source_pins_are_bounded_and_fail_closed(self):
        self.assertTrue(rp.python_satisfies("3.11.8", (">=3.10,<3.12", "!=3.11.7")))
        self.assertFalse(rp.python_satisfies("3.12.0", ("~=3.11.0",)))
        self.assertTrue(rp.python_satisfies("3.11.8", ("==3.11.*",)))
        result = self.assess(tools=("python",), python=(">=3.12,<3.11",))
        self.assertEqual(result.reason, "project_constraints_contradictory")
        result = self.assess(tools=("python",), python=("__import__('os')",))
        self.assertEqual(result.reason, "python_constraint_unsupported")

    def test_pyproject_requires_python_does_not_execute_project_code(self):
        (self.project / "pyproject.toml").write_text('[project]\nname="fixture"\nrequires-python = ">=3.11,<3.13"\n[build-system]\nrequires=[]\n')
        req = rp.read_requirements(self.project, [["@python", "-m", "unittest"]])
        self.assertIn(">=3.11,<3.13", req.python_ranges)
        self.assertIn("python", req.tools)
        self.assertEqual(self.calls, [])

    def test_missing_runtime_has_bounded_explicit_adapter_request_and_public_metadata_only(self):
        self.settings["install_adapter"] = "owner-node-lts"
        result = self.assess()
        self.assertEqual(result.category, "runtime")
        self.assertEqual(result.install_request["max_attempts"], 1)
        self.assertEqual(result.install_request["tools"], ["npm"])
        public = json.dumps(result.public())
        self.assertNotIn(str(self.root), public)
        self.assertNotIn("AUTH_FIXTURE", public)
        self.assertNotIn("private-auth-sentinel", public)

    def test_malformed_scope_config_and_cancelled_probe_are_truthful(self):
        result = rp.preflight(self.project, [["npm", "--prefix", "../escape", "test"]], self.settings)
        self.assertEqual(result.category, "configuration")
        self.settings["timeout_s"] = float("nan")
        self.assertEqual(self.assess().reason, "runtime_settings_invalid")
        self.settings.pop("timeout_s"); self.node("24.18.0")
        result = self.assess(cancelled=lambda: True)
        self.assertEqual(result.reason, "runtime_cancelled")

    def test_probes_strip_node_preloads_without_mutating_job_environment(self):
        self.node("24.18.0"); self.environment.update(NODE_OPTIONS="--require=/project/private-preload.cjs", NODE_PATH="/project/hooks")
        result = self.assess()
        self.assertTrue(result.ready, result.reason)
        for _, _, options in self.calls:
            self.assertNotIn("NODE_OPTIONS", options["env"]); self.assertNotIn("NODE_PATH", options["env"])
        self.assertIn("NODE_OPTIONS", result.environment)

    def test_absolute_enrolled_node_is_a_pin_and_conflicts_fail_closed(self):
        self.node("20.16.0"); selected = self.node("24.18.0")
        req = rp.read_requirements(self.project, [[str(selected), "--version"]])
        result = rp.assess(req, self.settings, env=self.environment, runner=self.runner, platform="linux", arch="x64")
        self.assertEqual(result.command([str(selected), "--version"])[0], str(selected))
        with self.assertRaises(rp.PreflightError): result.command([str(self.root / "other/node"), "--version"])

    def test_malformed_installed_npm_metadata_fails_closed(self):
        node = self.node("24.18.0"); file = node.parent.parent / "lib/node_modules/npm/package.json"
        for invalid in ([], {"engines": []}):
            file.write_text(json.dumps(invalid)); result = self.assess()
            self.assertFalse(result.ready); self.assertEqual(result.reason, "runtime_metadata_invalid")

    def test_absolute_manager_command_cannot_silently_replace_a_different_cli(self):
        node = self.node("24.18.0", windows=True, platform="win32")
        result = self.assess(platform="win32")
        correct = node.parent / "npm.cmd"
        self.assertEqual(result.command([str(correct), "test"])[1], str(node.parent / "node_modules/npm/bin/npm-cli.js"))
        for name in ("npm", "npx", "corepack", "pnpm", "yarn"):
            result.tools[name] = [str(node), str(self.root / "selected" / (name + ".js"))]
            with self.assertRaises(rp.PreflightError): result.command([str(self.root / "different" / name), "test"])

    def test_missing_other_trusted_command_is_not_advertised_ready_or_probed(self):
        result = rp.preflight(self.project, [["nonexistent-kordlet-tool-fixture", "test"]], self.settings,
                              env=self.environment, runner=self.runner)
        self.assertEqual(result.reason, "runtime_executable_missing")
        self.assertFalse(result.ready)
        self.assertEqual(self.calls, [])

    def test_trusted_project_script_is_stat_checked_without_executing_it(self):
        script = self.project / "check.sh"; script.write_text("exit 99"); script.chmod(0o700)
        result = rp.preflight(self.project, [["./check.sh"]], self.settings, env=self.environment, runner=self.runner)
        self.assertTrue(result.ready, result.reason)
        self.assertEqual(result.command(["./check.sh"]), [str(script)])
        self.assertEqual(self.calls, [])


class InstalledSemverTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.runtime = None
        for node in rp._paths({}, "node", Path.home(), sys.platform, None):
            _, npm = rp._script(node, "npm", "bin/npm-cli.js")
            if npm and (npm / "node_modules/semver/index.js").is_file():
                cls.runtime = (node, npm / "node_modules/semver/index.js"); break
        if cls.runtime is None:
            raise unittest.SkipTest("No existing installed npm semver; no download is attempted")

    def test_actual_installed_semver_respects_or_ranges_pins_and_contradictions(self):
        node, semver = self.runtime
        probes = rp._Probes({}, dict(os.environ), None, lambda: False)
        cases = [(("^20.19.0 || >=22.12.0",), "20.16.0", False, False),
                 (("^20.19.0 || >=22.12.0", "22.20.0"), "22.20.0", True, False),
                 (("22.20.0", ">=24"), "24.18.0", False, True),
                 (("^20 || >=24", ">=22 <24"), "22.20.0", False, True),
                 ((">=20", "24.0.0-rc.1"), "24.0.0-rc.1", False, True)]
        for ranges, version, compatible, contradictory in cases:
            with self.subTest(ranges=ranges):
                report = probes.json([node, "-e", rp._SEMVER, semver], node.parent, stdin=json.dumps({
                    "node": ranges, "npm": [], "node_version": version, "npm_version": "11.16.0"}))
                self.assertTrue(report["valid"])
                self.assertEqual(report["compatible"], compatible)
                self.assertEqual(report["node"]["contradictory"], contradictory)

    def test_actual_node_probe_does_not_execute_project_node_options_preload(self):
        node, _ = self.runtime
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory); marker = root / "must-not-exist"; preload = root / "preload.cjs"
            preload.write_text('require("node:fs").writeFileSync(' + json.dumps(str(marker)) + ',"bad");')
            environment = {**os.environ, "NODE_OPTIONS": "--require=" + str(preload), "NODE_PATH": str(root)}
            probes = rp._Probes({}, environment, None, lambda: False)
            metadata = probes.json([node, "-p", rp._NODE_PROBE], node.parent)
            self.assertIn("version", metadata)
            self.assertFalse(marker.exists())
            self.assertIn("NODE_OPTIONS", environment)


if __name__ == "__main__": unittest.main()
