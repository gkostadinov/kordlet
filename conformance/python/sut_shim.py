"""Conformance shim: runs the unmodified v1 package as a system under test.

Usage:
    sut_shim.py controller --config <file> [--port <n>]
    sut_shim.py worker --config <file>

The shim imports `swarmhub` from this repository without changing it. It replaces the wall clock that v1 reads
(`time.time` and the `datetime.now` its modules imported) with the real clock plus an offset that the conformance
runner writes to one control file, named by the environment variable `KORDLET_TEST_CLOCK_FILE`. The file holds one
decimal integer: the offset in microseconds. Sleeps and timeouts keep running in real time, as v1's loops expect.

In controller mode the shim starts v1's own `serve(config)` (its HTTP server and its two-second recovery clock) and
then answers JSON lines on standard input, one request per line, on the original standard output:

    {"id": 1, "op": "http", "method": "GET", "path": "/api/v1/snapshot", "headers": {...}, "body": <json or null>}
        -> {"id": 1, "ok": true, "status": 200, "body_text": "...", "content_type": "..."}
    {"id": 2, "op": "tick"}   -> runs one controller and board tick now
    {"id": 3, "op": "stop"}   -> shuts the server down and exits

Requests go over real HTTP to the loopback port v1 listens on, so every request passes v1's handler unchanged. The
first line the shim writes is {"ready": true, "port": <n>}. Anything v1 prints goes to standard error.

In worker mode the shim runs `Worker(config).run()` until it is killed.
"""
from __future__ import annotations

import argparse
import datetime as _datetime
import importlib
import json
import os
from pathlib import Path
import pkgutil
import socket
import sys
import threading
import time
import urllib.error
import urllib.request

REPO = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(REPO))

_real_time = time.time


class _ControlClock:
    """The offset the runner controls. The file is re-read whenever its size or modification time changes."""

    def __init__(self, path):
        self.path = path
        self.stamp = None
        self.offset_s = 0.0
        self.lock = threading.Lock()

    def offset(self):
        if not self.path:
            return 0.0
        try:
            info = os.stat(self.path)
        except OSError:
            return self.offset_s
        stamp = (info.st_mtime_ns, info.st_size, info.st_ino)
        if stamp != self.stamp:
            with self.lock:
                try:
                    text = Path(self.path).read_text(encoding="ascii").strip()
                    self.offset_s = int(text or "0") / 1_000_000
                    self.stamp = stamp
                except (OSError, ValueError):
                    pass
        return self.offset_s


_CLOCK = _ControlClock(os.environ.get("KORDLET_TEST_CLOCK_FILE"))


def _virtual_time():
    return _real_time() + _CLOCK.offset()


class _VirtualDatetime(_datetime.datetime):
    @classmethod
    def now(cls, tz=None):
        return _datetime.datetime.fromtimestamp(_virtual_time(), tz)

    @classmethod
    def utcnow(cls):
        return _datetime.datetime.fromtimestamp(_virtual_time(), _datetime.timezone.utc).replace(tzinfo=None)


def install_clock():
    """Patch the clock before and after importing every v1 module, so lazily imported modules see it too."""
    time.time = _virtual_time
    import swarmhub
    for info in pkgutil.iter_modules(swarmhub.__path__):
        try:
            importlib.import_module("swarmhub." + info.name)
        except Exception:  # an optional dependency (passkeys) may be missing; such a module is never used here
            pass
    for name, module in list(sys.modules.items()):
        if (name == "swarmhub" or name.startswith("swarmhub.")) and getattr(module, "datetime", None) is _datetime.datetime:
            module.datetime = _VirtualDatetime


def free_port():
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as probe:
        probe.bind(("127.0.0.1", 0))
        return probe.getsockname()[1]


def controller(args):
    install_clock()
    from swarmhub import server as v1_server
    from swarmhub.board import get_board

    config = json.loads(Path(args.config).read_text(encoding="utf-8"))
    config["host"] = "127.0.0.1"
    config["port"] = args.port or free_port()
    created = []
    original = v1_server.Server

    class Recording(original):
        def __init__(self, *a, **kw):
            super().__init__(*a, **kw)
            created.append(self)

    v1_server.Server = Recording

    # The protocol keeps the original standard output; v1's own prints go to standard error.
    proto = os.fdopen(os.dup(1), "w", buffering=1, encoding="utf-8")
    os.dup2(2, 1)
    sys.stdout = sys.stderr
    write_lock = threading.Lock()

    def send(value):
        with write_lock:
            proto.write(json.dumps(value, ensure_ascii=False) + "\n")
            proto.flush()

    def wait_ready():
        deadline = time.monotonic() + 30
        while time.monotonic() < deadline:
            if created:
                port = created[0].server_address[1]
                try:
                    with socket.create_connection(("127.0.0.1", port), timeout=1):
                        return port
                except OSError:
                    pass
            time.sleep(0.02)
        raise RuntimeError("v1 controller did not start listening")

    def http(request):
        port = created[0].server_address[1]
        body = request.get("body")
        data = None
        headers = dict(request.get("headers") or {})
        if "raw_body" in request:
            data = request["raw_body"].encode("utf-8")
        elif body is not None:
            data = json.dumps(body, ensure_ascii=False).encode("utf-8")
            headers.setdefault("Content-Type", "application/json")
        req = urllib.request.Request("http://127.0.0.1:%d%s" % (port, request["path"]), data=data,
                                     method=request.get("method", "GET"), headers=headers)
        try:
            with urllib.request.urlopen(req, timeout=float(request.get("timeout_s", 60))) as response:
                return {"status": response.status, "body_text": response.read().decode("utf-8", "replace"),
                        "content_type": response.headers.get("Content-Type", "")}
        except urllib.error.HTTPError as error:
            text = error.read().decode("utf-8", "replace")
            content_type = error.headers.get("Content-Type", "") if error.headers else ""
            error.close()
            return {"status": error.code, "body_text": text, "content_type": content_type}

    def tick():
        c = created[0].controller
        c.tick()
        get_board(c).tick()

    def serve_requests():
        port = wait_ready()
        send({"ready": True, "port": port, "pid": os.getpid()})
        for line in sys.stdin:
            line = line.strip()
            if not line:
                continue
            request = json.loads(line)
            reply = {"id": request.get("id")}
            try:
                op = request.get("op")
                if op == "http":
                    reply.update(ok=True, **http(request))
                elif op == "tick":
                    tick()
                    reply["ok"] = True
                elif op == "ping":
                    reply.update(ok=True, now=time.time())
                elif op == "stop":
                    reply["ok"] = True
                    send(reply)
                    break
                else:
                    reply.update(ok=False, error="unknown op")
            except Exception as error:  # reported to the runner, which fails the scenario
                reply.update(ok=False, error=type(error).__name__ + ": " + str(error)[:500])
            send(reply)
        for server in created:
            server.stopping = True
            threading.Thread(target=server.shutdown, daemon=True).start()

    threading.Thread(target=serve_requests, daemon=True).start()
    try:
        v1_server.serve(config)
    except Exception as error:
        print("v1 controller stopped: " + type(error).__name__, file=sys.stderr)
    os._exit(0)


def worker(args):
    install_clock()
    from swarmhub.worker import Worker

    config = json.loads(Path(args.config).read_text(encoding="utf-8"))
    Worker(config).run()


def main():
    parser = argparse.ArgumentParser(description="Conformance shim for the v1 package")
    sub = parser.add_subparsers(dest="role", required=True)
    c = sub.add_parser("controller")
    c.add_argument("--config", required=True)
    c.add_argument("--port", type=int, default=0)
    w = sub.add_parser("worker")
    w.add_argument("--config", required=True)
    args = parser.parse_args()
    if args.role == "controller":
        controller(args)
    else:
        worker(args)


if __name__ == "__main__":
    main()
