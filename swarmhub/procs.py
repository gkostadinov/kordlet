"""Process creation shared by the controller and workers."""
from pathlib import Path
import subprocess
import sys

# Workers run in the background of a Windows desktop session; without this flag
# every console child (git, codex, claude, npm, the hub launcher) flashes a window.
NO_WINDOW = getattr(subprocess, "CREATE_NO_WINDOW", 0)


def console_python(executable=None) -> str:
    """The interpreter for Python children: python.exe instead of the worker's pythonw.exe.

    A pythonw child has no console, so each console program it starts (the hub
    launcher's ssh, git, pip) opens a new window. python.exe started with
    NO_WINDOW gets a hidden console that its own children inherit.
    """
    path = Path(executable or sys.executable)
    if path.name.casefold() == "pythonw.exe" and path.with_name("python.exe").is_file():
        return str(path.with_name("python.exe"))
    return str(path)
