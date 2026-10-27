"""Windows workers run in the background of a desktop session; every child process must start without a console window."""
import ast
from pathlib import Path
import unittest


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


if __name__ == "__main__":
    unittest.main()
