#!/usr/bin/env python3
"""Preview/install/remove a private user service, without administrator access or shell."""
from __future__ import annotations
import argparse
import csv
import hashlib
import json
import os
from pathlib import Path, PureWindowsPath
import plistlib
import re
import subprocess
import sys
import xml.etree.ElementTree as ET


def checked(value):
    if not isinstance(value, str) or not value or any(ord(c) < 32 for c in value):
        raise ValueError("Invalid service field")
    return value


def windows_identity():
    """Resolve the current token's SID; SSH shell environment can name a workgroup."""
    try:
        result = subprocess.run(["whoami.exe", "/user", "/fo", "csv", "/nh"], stdin=subprocess.DEVNULL,
                                stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True, timeout=5, check=True)
        rows = list(csv.reader(result.stdout.splitlines()))
        if len(rows) == 1 and len(rows[0]) == 2 and re.fullmatch(r"S-1-[0-9]+(?:-[0-9]+)+", rows[0][1]):
            return rows[0][1]
    except (OSError, subprocess.SubprocessError, ValueError):
        pass
    raise ValueError("Cannot identify the current Windows account; pass its explicit SID")


def absolute(value, platform):
    value = checked(value)
    path = PureWindowsPath(value) if platform == "windows" else Path(value).expanduser()
    if not path.is_absolute():
        raise ValueError("Use absolute paths")
    return str(path if platform == "windows" else path.resolve())


def systemd_arg(value, exec_argument=True):
    value = checked(value).replace("\\", "\\\\").replace('"', '\\"').replace("%", "%%")
    return '"' + (value.replace("$", "$$") if exec_argument else value) + '"'


def tunnel_command(config):
    target = config.get("ssh_target")
    if not isinstance(target, str) or target.startswith("-") or not re.fullmatch(r"[A-Za-z0-9_.@-]{1,200}", target):
        raise ValueError("Invalid trusted SSH target")
    host = config.get("remote_host", "127.0.0.1")
    if not isinstance(host, str) or not re.fullmatch(r"[A-Za-z0-9_.:-]{1,200}", host):
        raise ValueError("Invalid remote tunnel host")
    if ":" in host:
        host = "[" + host + "]"
    ports = []
    for key in ("local_port", "remote_port"):
        value = config.get(key, 8787)
        if isinstance(value, bool) or not isinstance(value, int) or not 1 <= value <= 65535:
            raise ValueError("Invalid tunnel port")
        ports.append(value)
    command = [checked(config.get("ssh_binary", "ssh")), "-N", "-T", "-o", "BatchMode=yes", "-o", "StrictHostKeyChecking=yes",
               "-o", "ExitOnForwardFailure=yes", "-o", "ConnectTimeout=10", "-o", "ServerAliveInterval=15",
               "-o", "ServerAliveCountMax=3", "-L", f"127.0.0.1:{ports[0]}:{host}:{ports[1]}"]
    if config.get("identity_file"):
        command += ["-i", checked(config["identity_file"])]
    return command + [target]


def runner_source(kind, source, config, log, environment=None):
    return ("# Generated private Kordlet service runner; no credential values.\n"
        "import json, os, pathlib, subprocess, sys\nos.umask(0o077)\n"
        f"source={source!r}\nconfig_path={config!r}\nkind={kind!r}\nlog_path={log!r}\nos.environ.update({(environment or {})!r})\n"
        "log_stream=open(log_path,'a',encoding='utf-8',errors='replace',buffering=1)\nos.chmod(log_path,0o600)\n"
        "os.dup2(log_stream.fileno(),1); os.dup2(log_stream.fileno(),2)\nsys.stdout=log_stream; sys.stderr=log_stream\n"
        "sys.stdin=open(os.devnull,'r')\n"
        "os.chdir(source); sys.path.insert(0,source)\nos.environ['PYTHONUNBUFFERED']='1'\nos.environ['PYTHONDONTWRITEBYTECODE']='1'\n"
        "if kind=='tunnel':\n import importlib.util\n"
        " spec=importlib.util.spec_from_file_location('kordlet_service',str(pathlib.Path(source)/'scripts/install_service.py'))\n"
        " service=importlib.util.module_from_spec(spec); spec.loader.exec_module(service)\n"
        " with open(config_path,encoding='utf-8') as stream: settings=json.load(stream)\n"
        " raise SystemExit(subprocess.call(service.tunnel_command(settings),stdin=subprocess.DEVNULL,stdout=sys.stdout,stderr=sys.stderr))\n"
        "if kind=='controller':\n from swarmhub.config import load\n settings=load(config_path,'controller')\n"
        " root=pathlib.Path(settings['data_dir']); root.mkdir(parents=True,exist_ok=True,mode=0o700)\n"
        " lock=open(root/'.controller-service.lock','a+b')\n try:\n"
        "  if os.name=='nt':\n   import msvcrt\n   lock.seek(0); lock.write(b'0'); lock.flush(); lock.seek(0)\n"
        "   msvcrt.locking(lock.fileno(),msvcrt.LK_NBLCK,1)\n"
        "  else:\n   import fcntl\n   fcntl.flock(lock.fileno(),fcntl.LOCK_EX|fcntl.LOCK_NB)\n"
        " except OSError:\n  print('Controller service already owns this data directory',file=sys.stderr); raise SystemExit(1)\n"
        "from swarmhub.__main__ import main\n"
        # A worker exits 75 after installing a new release; reload its code here rather than
        # relying on the service manager (Task Scheduler does not restart a clean 75 exit).
        "while True:\n code=main([kind,'--config',config_path])\n"
        " if kind!='worker' or code!=75: raise SystemExit(code)\n"
        " for name in [n for n in sys.modules if n=='swarmhub' or n.startswith('swarmhub.')]: del sys.modules[name]\n"
        " import importlib; importlib.invalidate_caches()\n"
        " from swarmhub.__main__ import main\n").encode()


def build_plan(kind, name, source, config, python, *, platform=None, home=None, uid=None, username=None):
    platform = platform or ("windows" if os.name == "nt" else "macos" if sys.platform == "darwin" else "linux")
    if platform not in ("linux", "macos", "windows") or kind not in ("controller", "worker", "tunnel"):
        raise ValueError("Unsupported platform or service kind")
    if not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9_.-]{0,79}", checked(name)):
        raise ValueError("Invalid service name")
    source, config = (absolute(v, platform) for v in (source, config))
    # Resolving a venv executable's symlink would select system Python.
    python = absolute(python, platform) if platform == "windows" else str(Path(checked(python)).expanduser().absolute())
    path = PureWindowsPath if platform == "windows" else Path
    home = path(absolute(home or str(Path.home()), platform))
    if platform == "macos":
        state = home / "Library/Application Support/Kordlet/services" / name
        definition = home / "Library/LaunchAgents" / (name + ".plist")
    elif platform == "windows":
        state = home / "AppData/Local/Kordlet/services" / name
        definition = state / "task.xml"
    else:
        state = home / ".local/state/kordlet/services" / name
        definition = home / ".config/systemd/user" / (name + ".service")
    runner, log = state / "run.py", state / "service.log"
    argv = [python, "-u", str(runner)]
    environment = {"PYTHONUNBUFFERED": "1", "PYTHONDONTWRITEBYTECODE": "1"}
    # Build concurrency limits a project reads, e.g. VITEST_MAX_WORKERS; never secrets.
    limits = sorted(key for key in os.environ if key.endswith("_MAX_WORKERS"))
    for key in ("PATH", "CARGO_BUILD_JOBS", "RAYON_NUM_THREADS", "CMAKE_BUILD_PARALLEL_LEVEL", *limits):
        if os.environ.get(key):
            environment[key] = checked(os.environ[key])
    if platform == "linux":
        unit = name + ".service"
        content = ("# Managed by Kordlet install_service.py\n[Unit]\nDescription=Kordlet " + kind +
                   "\nStartLimitIntervalSec=0\n[Service]\nType=simple\nExecStart=" + " ".join(systemd_arg(arg) for arg in argv) +
                   "\nRestart=always\nRestartSec=5\nTimeoutStopSec=45\nKillMode=control-group\nUMask=0077\n" +
                   "".join("Environment=" + systemd_arg(k + "=" + v, False) + "\n" for k, v in environment.items()) +
                   "[Install]\nWantedBy=default.target\n").encode()
        before = []
        install = [["systemctl", "--user", "daemon-reload"], ["systemctl", "--user", "enable", unit], ["systemctl", "--user", "restart", unit]]
        remove = [["systemctl", "--user", "disable", "--now", unit]]
        after = [["systemctl", "--user", "daemon-reload"]]
    elif platform == "macos":
        domain = "gui/" + str(os.getuid() if uid is None else uid)
        content = plistlib.dumps({"Label": name, "ProgramArguments": argv, "WorkingDirectory": source,
                                 "RunAtLoad": True, "KeepAlive": True, "ThrottleInterval": 5, "ExitTimeOut": 45,
                                 "ProcessType": "Background", "Umask": 0o077, "EnvironmentVariables": environment,
                                 "StandardOutPath": str(log), "StandardErrorPath": str(log)})
        before = [["launchctl", "bootout", domain + "/" + name]]
        install = [["launchctl", "enable", domain + "/" + name], ["launchctl", "bootstrap", domain, str(definition)]]
        remove = [["launchctl", "bootout", domain + "/" + name]]
        after = []
    else:
        ns = "http://schemas.microsoft.com/windows/2004/02/mit/task"
        ET.register_namespace("", ns)
        task = ET.Element("{" + ns + "}Task", version="1.2")
        def node(parent, tag, text=None, **attrs):
            item = ET.SubElement(parent, "{" + ns + "}" + tag, attrs)
            if text is not None:
                item.text = text
            return item
        account = username or windows_identity()
        info = node(task, "RegistrationInfo"); node(info, "Description", "Kordlet user " + kind)
        trigger = node(node(task, "Triggers"), "LogonTrigger"); node(trigger, "Enabled", "true"); node(trigger, "UserId", account)
        principal = node(node(task, "Principals"), "Principal", id="Author")
        node(principal, "UserId", account); node(principal, "LogonType", "InteractiveToken"); node(principal, "RunLevel", "LeastPrivilege")
        settings = node(task, "Settings")
        for key, value in (("MultipleInstancesPolicy", "IgnoreNew"), ("DisallowStartIfOnBatteries", "false"), ("StopIfGoingOnBatteries", "false"),
                           ("AllowHardTerminate", "true"), ("StartWhenAvailable", "true"), ("Enabled", "true"), ("ExecutionTimeLimit", "PT0S")):
            node(settings, key, value)
        restart = node(settings, "RestartOnFailure"); node(restart, "Interval", "PT1M"); node(restart, "Count", "999")
        action = node(node(task, "Actions", Context="Author"), "Exec")
        # A headless console never shows a window, and every program the worker starts shares it.
        # pythonw.exe has no console to share, so its console children (ssh, git) each opened a window.
        console = str(PureWindowsPath(python).with_name("python.exe")) if PureWindowsPath(python).name.casefold() == "pythonw.exe" else python
        node(action, "Command", r"%SystemRoot%\System32\conhost.exe")
        node(action, "Arguments", subprocess.list2cmdline(["--headless", console, *argv[1:]])); node(action, "WorkingDirectory", source)
        content = ET.tostring(task, encoding="utf-16", xml_declaration=True)
        before = [["schtasks.exe", "/End", "/TN", name]]
        install = [["schtasks.exe", "/Create", "/TN", name, "/XML", str(definition)], ["schtasks.exe", "/Run", "/TN", name]]
        remove = [["schtasks.exe", "/End", "/TN", name], ["schtasks.exe", "/Delete", "/TN", name, "/F"]]
        after = []
    return {"platform": platform, "kind": kind, "name": name, "source": source, "config": config, "python": python,
            "state_dir": str(state), "definition_path": str(definition), "runner_path": str(runner), "log_path": str(log),
            "content": content, "runner": runner_source(kind, source, config, str(log), environment),
            "before_install": before, "install_commands": install, "remove_commands": remove, "after_remove": after}


def _run(command, *, missing_ok=False):
    result = subprocess.run(command, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.PIPE, timeout=60, check=False)
    missing_codes = (1,) if command[:2] == ["schtasks.exe", "/End"] else (3,)
    if result.returncode and not (missing_ok and result.returncode in missing_codes):
        raise RuntimeError(f"{command[0]} failed ({result.returncode}); inspect the user service manager")


def _write(path, content):
    path.parent.mkdir(parents=True, exist_ok=True, mode=0o700)
    temporary = path.with_name(path.name + ".new")
    fd = os.open(temporary, os.O_CREAT | os.O_EXCL | os.O_WRONLY, 0o600)
    try:
        with os.fdopen(fd, "wb") as stream:
            stream.write(content); stream.flush(); os.fsync(stream.fileno())
        os.replace(temporary, path)
    finally:
        temporary.unlink(missing_ok=True)


def apply(plan, *, remove=False):
    state, definition = Path(plan["state_dir"]), Path(plan["definition_path"])
    receipt = state / "receipt.json"
    if any(path.is_symlink() for path in (definition, receipt, Path(plan["runner_path"]), Path(plan["log_path"]))):
        raise ValueError("Managed service files must not be symbolic links")
    old = json.loads(receipt.read_text()) if receipt.exists() else None
    if definition.exists() and (not old or old.get("definition_path") != str(definition) or hashlib.sha256(definition.read_bytes()).hexdigest() != old.get("sha256")):
        raise ValueError("Existing service is unowned or changed; inspect it before updating/removing")
    if remove:
        if not old:
            raise ValueError("No installed service receipt")
        if not old.get("activated") and plan["platform"] in {"macos", "windows"}:
            raise ValueError("Service activation was not confirmed; inspect manager ownership before removing")
        for command in plan["remove_commands"]:
            _run(command, missing_ok=plan["platform"] == "macos" or command[:2] == ["schtasks.exe", "/End"])
        definition.unlink(missing_ok=True)
        for command in plan["after_remove"]:
            _run(command)
        Path(plan["runner_path"]).unlink(missing_ok=True); receipt.unlink(missing_ok=True)
        return
    if not Path(plan["source"]).joinpath("swarmhub/__main__.py").is_file() or not Path(plan["config"]).is_file() or not Path(plan["python"]).is_file():
        raise ValueError("Source package, private config and Python executable must exist")
    state.mkdir(parents=True, exist_ok=True, mode=0o700); state.chmod(0o700)
    if old and old.get("activated"):
        for command in plan["before_install"]:
            _run(command, missing_ok=True)
    log = Path(plan["log_path"])
    fd = os.open(log, os.O_CREAT | os.O_APPEND | os.O_WRONLY, 0o600); os.close(fd); log.chmod(0o600)
    _write(Path(plan["runner_path"]), plan["runner"]); _write(definition, plan["content"])
    metadata = {"name": plan["name"], "kind": plan["kind"], "definition_path": str(definition),
                "sha256": hashlib.sha256(plan["content"]).hexdigest(), "activated": False}
    _write(receipt, json.dumps(metadata, indent=2).encode())
    for command in plan["install_commands"]:
        if plan["platform"] == "windows" and command[:2] == ["schtasks.exe", "/Create"] and old and old.get("activated"):
            command = command + ["/F"]
        _run(command)
    metadata["activated"] = True
    _write(receipt, json.dumps(metadata, indent=2).encode())


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--kind", required=True, choices=("controller", "worker", "tunnel"))
    for name in ("name", "source", "config", "python"):
        parser.add_argument("--" + name, required=True)
    actions = parser.add_mutually_exclusive_group()
    actions.add_argument("--install", action="store_true"); actions.add_argument("--remove", action="store_true")
    args = parser.parse_args(argv)
    try:
        plan = build_plan(args.kind, args.name, args.source, args.config, args.python)
        if args.install or args.remove:
            apply(plan, remove=args.remove)
        print(json.dumps({key: value for key, value in plan.items() if key not in ("content", "runner")}, indent=2))
        return 0
    except (OSError, ValueError, RuntimeError, subprocess.SubprocessError):
        print("Service operation failed; inspect private paths and the user service manager. No credentials were printed.", file=sys.stderr)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
