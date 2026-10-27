import contextlib
import io
import json
from pathlib import Path
import plistlib
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch
import xml.etree.ElementTree as ET

from scripts.install_service import apply, build_plan, main, runner_source, systemd_arg, tunnel_command, windows_identity


class ServiceInstallTests(unittest.TestCase):
    def plan(self, platform="linux", home="/home/test user", **changes):
        options = dict(kind="worker", name="kordlet-worker", source="/source with space/Kordlet", config="/private settings/worker.json", python="/python path/bin/python3", platform=platform, home=home, uid=501)
        options.update(changes)
        return build_plan(**options)

    def test_macos_plist_preserves_arguments_and_restarts_without_shell(self):
        plan = self.plan("macos", "/Users/test user")
        value = plistlib.loads(plan["content"])
        self.assertEqual(value["ProgramArguments"], ["/python path/bin/python3", "-u", plan["runner_path"]])
        self.assertEqual(value["WorkingDirectory"], "/source with space/Kordlet")
        self.assertTrue(value["RunAtLoad"])
        self.assertTrue(value["KeepAlive"])
        self.assertEqual(value["Umask"], 0o077)
        self.assertEqual(value["StandardOutPath"], plan["log_path"])
        self.assertNotIn("shell", value)

    def test_systemd_escapes_specifiers_dollar_and_quotes(self):
        self.assertEqual(systemd_arg('/path with "quotes"/100%/$literal'), '"/path with \\"quotes\\"/100%%/$$literal"')
        plan = self.plan()
        unit = plan["content"].decode()
        self.assertIn('ExecStart="/python path/bin/python3" "-u"', unit)
        self.assertIn("Restart=always", unit)
        self.assertIn("KillMode=control-group", unit)
        self.assertIn("UMask=0077", unit)
        self.assertEqual(plan["install_commands"][0], ["systemctl", "--user", "daemon-reload"])

    def test_windows_task_uses_interactive_least_privilege_and_quoted_argv(self):
        plan = build_plan("worker", "kordlet-worker", r"C:\Source Files\Kordlet", r"C:\Private Settings\worker.json", r"C:\Program Files\Python\python.exe", platform="windows", home=r"C:\Users\Test User", username=r"DESKTOP\Test User")
        task = ET.fromstring(plan["content"])
        ns = {"t": "http://schemas.microsoft.com/windows/2004/02/mit/task"}
        self.assertEqual(task.find(".//t:Command", ns).text, r"%SystemRoot%\System32\conhost.exe")
        arguments = task.find(".//t:Arguments", ns).text
        self.assertTrue(arguments.startswith('--headless "C:\\Program Files\\Python\\python.exe" -u '), arguments)  # windowless console
        self.assertIn('"C:\\Users\\Test User\\', arguments)
        windowless = build_plan("worker", "kordlet-worker", r"C:\Kordlet", r"C:\worker.json", r"C:\Python\pythonw.exe", platform="windows", home=r"C:\Users\Test", username="Test")
        self.assertIn(r"--headless C:\Python\python.exe -u", ET.fromstring(windowless["content"]).find(".//t:Arguments", ns).text)
        self.assertEqual(task.find(".//t:LogonType", ns).text, "InteractiveToken")
        self.assertEqual(task.find(".//t:RunLevel", ns).text, "LeastPrivilege")
        self.assertEqual(task.find(".//t:MultipleInstancesPolicy", ns).text, "IgnoreNew")
        self.assertIsNotNone(task.find(".//t:RestartOnFailure", ns))
        self.assertNotIn("/RP", " ".join(plan["install_commands"][0]))
        self.assertNotIn("/F", plan["install_commands"][0])
        self.assertEqual(plan["before_install"], [["schtasks.exe", "/End", "/TN", "kordlet-worker"]])

    def test_windows_identity_uses_actual_sid_instead_of_ssh_workgroup_environment(self):
        import subprocess
        with patch("scripts.install_service.subprocess.run", return_value=subprocess.CompletedProcess([], 0, '"EXAMPLE\\user","S-1-5-21-123-456-789-1001"\n')) as run:
            self.assertEqual(windows_identity(), "S-1-5-21-123-456-789-1001")
            self.assertEqual(run.call_args.args[0], ["whoami.exe", "/user", "/fo", "csv", "/nh"])
        with patch("scripts.install_service.subprocess.run", return_value=subprocess.CompletedProcess([], 0, "invalid")):
            with self.assertRaises(ValueError):
                windows_identity()

    def test_dry_run_does_not_read_configs_or_mutate_service_manager(self):
        with tempfile.TemporaryDirectory() as directory, patch("scripts.install_service._run", side_effect=AssertionError("manager called")):
            output = io.StringIO()
            with contextlib.redirect_stdout(output):
                code = main(["--kind", "controller", "--name", "kordlet-test", "--source", directory + "/missing source", "--config", directory + "/missing private.json", "--python", sys.executable])
            self.assertEqual(code, 0)
            self.assertNotIn("content", json.loads(output.getvalue()))
            self.assertEqual(list(Path(directory).iterdir()), [])

    def test_install_remove_private_files_and_refuse_changed_definition(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            source = root / "source space"; (source / "swarmhub").mkdir(parents=True)
            (source / "swarmhub/__main__.py").write_text("# fixture")
            config = root / "private.json"; config.write_text('{"secret":"never copied into service"}')
            plan = self.plan(source=str(source), config=str(config), python=sys.executable, home=str(root / "home"))
            with patch("scripts.install_service._run") as run:
                apply(plan)
                self.assertEqual(run.call_count, 3)
                self.assertTrue(json.loads((Path(plan["state_dir"]) / "receipt.json").read_text())["activated"])
                self.assertEqual(Path(plan["runner_path"]).stat().st_mode & 0o077, 0)
                self.assertNotIn("never copied", Path(plan["runner_path"]).read_text())
                definition = Path(plan["definition_path"])
                original = definition.read_bytes()
                definition.write_bytes(original + b"# human change\n")
                with self.assertRaises(ValueError):
                    apply(plan)
                definition.write_bytes(original)
                apply(plan, remove=True)
                self.assertFalse(definition.exists())
                self.assertTrue(Path(plan["log_path"]).exists())

    def test_new_macos_install_does_not_bootout_an_unowned_label(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory); (root / "swarmhub").mkdir()
            (root / "swarmhub/__main__.py").write_text("# fixture")
            config = root / "worker.json"; config.write_text("{}")
            plan = self.plan("macos", str(root / "home"), source=str(root), config=str(config), python=sys.executable)
            with patch("scripts.install_service._run") as run:
                apply(plan)
                self.assertEqual([c.args[0][1] for c in run.call_args_list], ["enable", "bootstrap"])
                run.reset_mock(); apply(plan)
                self.assertEqual(run.call_args_list[0].args[0][1], "bootout")

    def test_failed_macos_activation_never_grants_ownership_of_loaded_label(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory); (root / "swarmhub").mkdir()
            (root / "swarmhub/__main__.py").write_text("# fixture")
            config = root / "worker.json"; config.write_text("{}")
            plan = self.plan("macos", str(root / "home"), source=str(root), config=str(config), python=sys.executable)
            with patch("scripts.install_service._run", side_effect=[None, RuntimeError("bootstrap refused")]):
                with self.assertRaises(RuntimeError):
                    apply(plan)
            with patch("scripts.install_service._run") as run:
                with self.assertRaises(ValueError):
                    apply(plan, remove=True)
                run.assert_not_called()

    def test_generated_runner_compiles_with_quoted_paths_and_controller_lock(self):
        plan = self.plan(kind="controller", source="/source with 'quotes' and $dollar")
        compile(plan["runner"], "generated-runner", "exec")
        self.assertIn(b"LOCK_EX|fcntl.LOCK_NB", plan["runner"])
        self.assertIn(b"msvcrt.LK_NBLCK", plan["runner"])

    def test_runner_keeps_log_descriptor_and_replaces_missing_windows_streams(self):
        plan = self.plan()
        self.assertNotIn(b"os.close(fd)", plan["runner"])
        self.assertIn(b"sys.stdout=log_stream; sys.stderr=log_stream", plan["runner"])
        self.assertIn(b"sys.stdin=open(os.devnull,'r')", plan["runner"])

    @unittest.skipIf(sys.platform == "win32", "Closed-fd launcher is exercised by real Windows service QA")
    def test_runner_logs_with_all_inherited_standard_descriptors_closed(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory); package = root / "source/swarmhub"; package.mkdir(parents=True)
            (package / "__init__.py").write_text("")
            (package / "__main__.py").write_text("import sys\ndef main(args):\n print('runner stdout'); print('runner stderr',file=sys.stderr); return 0\n")
            config = root / "worker.json"; config.write_text("{}")
            plan = self.plan(source=str(package.parent), config=str(config), python=sys.executable, home=str(root / "home"))
            Path(plan["state_dir"]).mkdir(parents=True)
            Path(plan["runner_path"]).write_bytes(plan["runner"])
            code = "import os,runpy\nfor fd in (0,1,2): os.close(fd)\nrunpy.run_path(" + repr(plan["runner_path"]) + ",run_name='__main__')"
            result = subprocess.run([sys.executable, "-c", code], stdout=subprocess.PIPE, stderr=subprocess.PIPE, timeout=10)
            self.assertEqual(result.returncode, 0)
            log = Path(plan["log_path"]).read_text()
            self.assertIn("runner stdout", log); self.assertIn("runner stderr", log)

    def test_linux_runner_owns_cwd_and_keeps_venv_interpreter_path(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            binary = root / "venv/bin/python"
            binary.parent.mkdir(parents=True)
            binary.symlink_to(sys.executable)
            plan = self.plan(python=str(binary))
        self.assertIn(('ExecStart="' + str(binary) + '"').encode(), plan["content"])
        self.assertNotIn(b"WorkingDirectory=", plan["content"])
        self.assertIn(b"os.chdir(source)", plan["runner"])

    def test_tunnel_uses_loopback_and_verified_noninteractive_ssh(self):
        command = tunnel_command({"ssh_target": "user@approved-host", "local_port": 8787, "remote_port": 8788})
        self.assertIn("127.0.0.1:8787:127.0.0.1:8788", command)
        self.assertIn("StrictHostKeyChecking=yes", command)
        self.assertIn("ExitOnForwardFailure=yes", command)
        self.assertIn("BatchMode=yes", command)
        for config in ({"ssh_target": "-oProxyCommand=bad"}, {"ssh_target": "host", "remote_host": "host space"}, {"ssh_target": "host", "local_port": True}):
            with self.assertRaises(ValueError):
                tunnel_command(config)

    def test_controls_and_relative_paths_are_rejected(self):
        with self.assertRaises(ValueError):
            self.plan(name="kordlet\nExecStart=bad")
        with self.assertRaises(ValueError):
            self.plan(source="relative/path")



class RunnerReloadTests(unittest.TestCase):
    def test_worker_runner_reloads_new_code_after_exit_75(self):
        import subprocess, sys, tempfile
        from pathlib import Path
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp); source = root / "src" / "swarmhub"; source.mkdir(parents=True)
            (source / "__init__.py").write_text("")
            marker = root / "marker.txt"
            v2 = "def main(argv):\n    open(%r, 'w').write('v2 ' + ' '.join(argv))\n    return 0\n" % str(marker)
            (source / "__main__.py").write_text("import pathlib\ndef main(argv):\n    pathlib.Path(__file__).write_text(%r)\n    return 75\n" % v2)
            runner = root / "run.py"
            runner.write_bytes(runner_source("worker", str(root / "src"), str(root / "worker.json"), str(root / "service.log")))
            result = subprocess.run([sys.executable, "-B", str(runner)], capture_output=True, timeout=30)
            self.assertEqual(result.returncode, 0, (root / "service.log").read_text())
            self.assertEqual(marker.read_text(), "v2 worker --config " + str(root / "worker.json"))


if __name__ == "__main__":
    unittest.main()
