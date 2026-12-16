"""Worker handover from the v1 Python worker to the Rust worker.

Only a bridge bundle carries ``handover_pins.json`` beside this file, and ``maybe_run`` does nothing unless that
file lists this worker's id, so the hook is inert in every other tree. In a bridge bundle it:

1. downloads the ``kordlet`` binary for this platform from the controller and checks it against its pin;
2. runs ``kordlet worker import-v1 --check``, which writes a v2 configuration and only reads the v1 state;
3. runs ``kordlet worker run --handover-trial`` as a child: it registers as this worker, beats once and reaches every
   enrolled project; anything but the confirmed exit code within the deadline kills it and fails the handover;
4. installs the Rust worker's service beside this one (``service install --adopt-from``, which never edits the old
   definition) and starts ``service switch``, which stops this service only once the new one committed;
5. idles; if this process is still running when the switch should have finished, the switch failed, and the normal
   Python loop resumes. A version that failed is never tried again.

Standard library only. No secret is written to ``handover.json``.
"""
from __future__ import annotations

import hashlib
import json
import os
from pathlib import Path
import platform
import shutil
import subprocess
import sys
import time
import urllib.request

PINS = Path(__file__).with_name("handover_pins.json")
CONFIRMED = 86
TRIAL_SECONDS = 600
SWITCH_SECONDS = 900


def _pins():
    try:
        pins = json.loads(PINS.read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return None
    return pins if isinstance(pins, dict) else None


def _triple():
    machine = platform.machine().lower()
    arch = {"x86_64": "x86_64", "amd64": "x86_64", "arm64": "aarch64", "aarch64": "aarch64"}.get(machine, machine)
    if sys.platform == "darwin":
        return arch + "-apple-darwin"
    if os.name == "nt":
        return arch + "-pc-windows-gnu"
    return arch + "-unknown-linux-musl"


def _state_file(config):
    return Path(config["state_dir"]) / "handover.json"


def _read_state(config):
    try:
        return json.loads(_state_file(config).read_text(encoding="utf-8"))
    except (OSError, ValueError, KeyError):
        return {}


def _write_state(config, value):
    path = _state_file(config)
    path.parent.mkdir(parents=True, exist_ok=True)
    temporary = path.with_name(path.name + ".new")
    temporary.write_text(json.dumps(value, indent=2), encoding="utf-8")
    os.replace(temporary, path)


def _sha256(path):
    digest = hashlib.sha256()
    with open(path, "rb") as stream:
        for block in iter(lambda: stream.read(1 << 20), b""):
            digest.update(block)
    return digest.hexdigest()


def _binary(config, pins):
    """The pinned binary for this platform, downloaded once."""
    triple = _triple()
    pin = pins.get("binaries", {}).get(triple)
    if not isinstance(pin, dict):
        raise RuntimeError("no pinned binary for " + triple)
    folder = Path(config["state_dir"]) / "handover"
    folder.mkdir(parents=True, exist_ok=True)
    path = folder / ("kordlet-" + str(pins.get("version")) + (".exe" if os.name == "nt" else ""))
    if not path.is_file() or _sha256(path) != pin.get("sha256"):
        token = Path(config["token_file"]).read_text(encoding="utf-8").strip()
        url = (config["controller"].rstrip("/") + "/api/v2/release/artifact/" + triple
               + "?channel=" + str(pins.get("channel", "fleet")))
        request = urllib.request.Request(url, headers={"Authorization": "Bearer " + token})
        # No redirects: the token must never follow one to another host.
        opener = urllib.request.build_opener(_NoRedirect)
        with opener.open(request, timeout=300) as response:
            data = response.read(int(pin.get("size", 0)) + 1)
        if len(data) != pin.get("size") or hashlib.sha256(data).hexdigest() != pin.get("sha256"):
            raise RuntimeError("the downloaded binary does not match its pin")
        temporary = path.with_name(path.name + ".new")
        temporary.write_bytes(data)
        os.chmod(temporary, 0o755)
        os.replace(temporary, path)
    return path


class _NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, req, fp, code, msg, headers, newurl):
        raise RuntimeError("the controller redirected the binary download")


def _install_dir(binary, version, folder):
    """A launcher install: ``kordlet`` at the root, the version under ``versions/``, the version on trial."""
    install = folder / "install"
    (install / "versions" / version).mkdir(parents=True, exist_ok=True)
    shutil.copy2(binary, install / ("kordlet.exe" if os.name == "nt" else "kordlet"))
    shutil.copy2(binary, install / "versions" / version / ("kordlet.exe" if os.name == "nt" else "kordlet"))
    (install / "current.json").write_text(json.dumps({"current": version, "previous": None, "pending": None,
                                                      "committed": None, "failed": []}), encoding="utf-8")
    return install


def _run(config, config_path, pins):
    version = str(pins.get("version"))
    trial_seconds = int(pins.get("trial_seconds", TRIAL_SECONDS))
    switch_seconds = int(pins.get("switch_seconds", SWITCH_SECONDS))
    services = pins.get("services", {}).get(config["id"], {})
    old = services.get("old", "kordlet-worker")
    new = services.get("new", old + "-v2")
    binary = _binary(config, pins)
    quiet = {"stdin": subprocess.DEVNULL, "capture_output": True, "text": True}
    imported = subprocess.run([str(binary), "worker", "import-v1", "--config", str(config_path), "--check"],
                              timeout=120, **quiet)
    if imported.returncode:
        raise RuntimeError("import-v1 failed")
    v2_config = json.loads(imported.stdout)["config"]
    trial = subprocess.Popen([str(binary), "worker", "run", "--handover-trial", "--config", v2_config],
                             stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    try:
        code = trial.wait(timeout=trial_seconds)
    except subprocess.TimeoutExpired:
        trial.kill()
        trial.wait()
        raise RuntimeError("the trial did not confirm within the deadline")
    if code != CONFIRMED:
        raise RuntimeError("the trial exited with " + str(code))
    install = _install_dir(binary, version, Path(config["state_dir"]) / "handover")
    command = [str(binary), "service", "install", "--role", "worker", "--name", new, "--adopt-from", old,
               "--install", str(install), "--apply"]
    if os.name == "nt":
        command += ["--sid", _windows_sid()]
    installed = subprocess.run(command + ["--", "--config", v2_config], timeout=120, **quiet)
    if installed.returncode:
        raise RuntimeError("service install failed")
    _write_state(config, {"version": version, "status": "switching", "from": old, "to": new})
    subprocess.Popen([str(binary), "service", "switch", "--from", old, "--to", new],
                     stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    # On success the switch stops this service, and with it this process. Still here afterwards means it failed.
    deadline = time.monotonic() + switch_seconds
    while time.monotonic() < deadline:
        time.sleep(1)
    raise RuntimeError("the switch did not complete")


def _windows_sid():
    result = subprocess.run(["whoami.exe", "/user", "/fo", "csv", "/nh"], stdin=subprocess.DEVNULL,
                            capture_output=True, text=True, timeout=5, check=True)
    return result.stdout.strip().split(",")[-1].strip('"')


def maybe_run(config, config_path):
    """Run the handover once for a worker this bridge names; return to the normal loop otherwise or on failure."""
    pins = _pins()
    if not pins or config.get("id") not in pins.get("workers", []):
        return
    version = str(pins.get("version"))
    # A version is tried once. "switching" means a switch was started: it either stopped this service (and this is
    # a later start, for example after a revert) or failed; neither is a reason to run it again.
    if _read_state(config).get("version") == version and _read_state(config).get("status") in {
            "failed", "adopted", "switching", "reverted"}:
        return
    try:
        _run(config, config_path, pins)
    except Exception as exc:  # the normal Python loop always resumes
        _write_state(config, {"version": version, "status": "failed", "reason": type(exc).__name__ + ": " + str(exc)[:200]})
