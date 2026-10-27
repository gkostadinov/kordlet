"""Windows workers run in the background of a desktop session; every child process must start without a console window."""
import ast
from pathlib import Path
import tempfile
import unittest

from swarmhub.procs import console_python


class WindowlessProcessTests(unittest.TestCase):
    def test_every_process_spawn_hides_its_console(self):
        missing = []
        for path in sorted((Path(__file__).parents[1] / "swarmhub").glob("*.py")):
            for node in ast.walk(ast.parse(path.read_text())):
                if (isinstance(node, ast.Call) and isinstance(node.func, ast.Attribute) and node.func.attr in {"run", "Popen", "call", "check_output", "check_call"}
                        and isinstance(node.func.value, ast.Name) and node.func.value.id == "subprocess"):
                    keywords = {item.arg for item in node.keywords}
                    if "creationflags" not in keywords and None not in keywords:  # None: **options carries the flags
                        missing.append(f"{path.name}:{node.lineno}")
        self.assertEqual(missing, [], "Pass creationflags=NO_WINDOW (swarmhub.procs) to every subprocess call")

    def test_shared_runner_combines_process_group_and_no_window(self):
        source = (Path(__file__).parents[1] / "swarmhub" / "adapters.py").read_text()
        self.assertIn('{"creationflags": subprocess.CREATE_NEW_PROCESS_GROUP | NO_WINDOW}', source)

    def test_python_children_start_with_the_console_interpreter(self):
        # A pythonw child has no console to hand down, so its ssh/git children each opened a window.
        with tempfile.TemporaryDirectory() as temp:
            windowless, console = Path(temp) / "pythonw.exe", Path(temp) / "python.exe"
            windowless.touch()
            self.assertEqual(console_python(str(windowless)), str(windowless))
            console.touch()
            self.assertEqual(console_python(str(windowless)), str(console))
            self.assertEqual(console_python(str(console)), str(console))
        offenders = []
        for path in sorted((Path(__file__).parents[1] / "swarmhub").glob("*.py")):
            for node in ast.walk(ast.parse(path.read_text())):
                if (path.name != "procs.py" and isinstance(node, ast.Attribute) and node.attr == "executable"
                        and isinstance(node.value, ast.Name) and node.value.id == "sys"):
                    offenders.append(f"{path.name}:{node.lineno}")
        self.assertEqual(offenders, [], "Start Python children with procs.console_python(), not sys.executable")


if __name__ == "__main__":
    unittest.main()
