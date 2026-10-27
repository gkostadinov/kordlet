"""Process creation shared by the controller and workers."""
import subprocess

# Workers run in the background of a Windows desktop session; without this flag
# every console child (git, codex, claude, npm, the hub launcher) flashes a window.
NO_WINDOW = getattr(subprocess, "CREATE_NO_WINDOW", 0)
