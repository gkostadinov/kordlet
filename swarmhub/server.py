"""Authenticated private controller API and bundled central chat UI."""
from __future__ import annotations

import json
import re
import base64
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
import secrets
import signal
import ssl
import threading
import time
from urllib.parse import urlsplit, parse_qs

from .config import read_secret
from .controller import Controller, Conflict
from .auth import AuthManager, AuthError, AuthRateLimited
from .board import get_board

MAX_JSON = 256 * 1024
MAX_ARTIFACT_JSON = 29 * 1024 * 1024


class Server(ThreadingHTTPServer):
    daemon_threads = True
    allow_reuse_address = True

    def __init__(self, address, controller):
        self.controller = controller
        self.auth = AuthManager(controller.store, controller.config)
        self.admin_token = read_secret(controller.config["token_file"])
        self.worker_tokens = {k: read_secret(v) for k, v in controller.config.get("worker_tokens", {}).items()}
        self.brain_tokens = {k: {**v, "credential": read_secret(v["token_file"])}
                             for k, v in controller.config.get("brain_tokens", {}).items()}
        super().__init__(address, Handler)


class Handler(BaseHTTPRequestHandler):
    server_version = "SwarmHub/0.1"

    def log_message(self, format, *args):
        # Never emit path/query/header/body material to unattended service logs.
        return

    def _reply(self, status, value, content_type="application/json; charset=utf-8", headers=None):
        data = value if isinstance(value, (bytes, bytearray)) else json.dumps(value, ensure_ascii=False, allow_nan=False).encode() if content_type.startswith("application/json") else value
        self.send_response(status)
        self.send_header("Content-Type", content_type)
        self.send_header("Content-Length", str(len(data)))
        self.send_header("Cache-Control", "no-store")
        self.send_header("X-Content-Type-Options", "nosniff")
        self.send_header("Referrer-Policy", "no-referrer")
        self.send_header("Content-Security-Policy", "default-src 'self'; script-src 'self'; style-src 'self'; connect-src 'self'; img-src 'self' data: blob:; frame-ancestors 'none'; base-uri 'none'; form-action 'self'")
        for key, value in (headers or {}).items():
            self.send_header(key, value)
        self.end_headers()
        self.wfile.write(data)

    def _identity(self):
        auth = self.headers.get("Authorization", "")
        if not auth and self.server.auth.session_identity(self.headers.get("Cookie", "")) == "admin":
            return "admin", None
        if not auth.startswith("Bearer ") or len(auth) > 9000:
            raise PermissionError("Authentication required")
        token = auth[7:]
        if secrets.compare_digest(token, self.server.admin_token):
            return "admin", None
        for worker_id, expected in self.server.worker_tokens.items():
            if secrets.compare_digest(token, expected):
                with self.server.controller.lock, self.server.controller.store.transaction():
                    node = self.server.controller.store.get("nodes", worker_id)
                    if node and node.get("revoked"):
                        raise PermissionError("Node credential revoked")
                return "worker", worker_id
        for name, settings in self.server.brain_tokens.items():
            if secrets.compare_digest(token, settings["credential"]):
                return "brain", name
        node_id = self.server.controller.node_identity(token)
        if node_id:
            return "worker", node_id
        raise PermissionError("Authentication required")

    def _origin(self):
        origin = self.headers.get("Origin")
        if origin and urlsplit(origin).netloc != self.headers.get("Host"):
            raise PermissionError("Cross-origin access denied")
        if origin and self.server.auth.enabled and origin != self.server.auth.origin:
            raise PermissionError("Origin does not match this workspace")

    def _auth_response(self, result):
        result = dict(result)
        token = result.pop("session_token", None)
        headers = {}
        if token:
            secure = "; Secure" if self.server.auth.origin.startswith("https://") else ""
            headers["Set-Cookie"] = "kordlet_session=" + token + "; HttpOnly; SameSite=Strict; Path=/; Max-Age=" + str(self.server.auth.session_seconds) + secure
            result["authenticated"] = True
        return self._reply(200, result, headers=headers)

    def _auth_route(self, method, path):
        auth = self.server.auth
        cookie = self.headers.get("Cookie", "")
        route = path.split("/")[4:]
        if method == "GET" and route == ["status"]:
            return self._reply(200, auth.status(cookie))
        auth.throttle(self.client_address[0], "/".join(route))
        if method == "POST" and route == ["logout"]:
            result = auth.logout(cookie)
            return self._reply(200, result, headers={"Set-Cookie": "kordlet_session=; Path=/; HttpOnly; SameSite=Strict; Max-Age=0"})
        if method == "POST" and route[:1] == ["login"]:
            body = self._body()
            if route == ["login", "begin"]:
                return self._reply(200, auth.begin_login(body))
            if route == ["login", "complete"]:
                return self._auth_response(auth.complete_login(body))
        role, _ = self._identity()
        if role != "admin":
            raise PermissionError("Workspace owner authentication required")
        if method == "POST" and route[:1] == ["register"]:
            body = self._body()
            if route == ["register", "begin"]:
                return self._reply(200, auth.begin_registration(body))
            if route == ["register", "complete"]:
                return self._auth_response(auth.complete_registration(body))
        if method == "GET" and route == ["devices"]:
            return self._reply(200, auth.devices(cookie))
        if method == "DELETE" and len(route) == 2:
            if route[0] == "passkeys":
                return self._reply(200, auth.revoke_passkey(route[1]))
            if route[0] == "sessions":
                return self._reply(200, auth.revoke_session(route[1]))
        return self._reply(404, {"error": "Unknown authentication route"})

    def _body(self, artifact=False):
        if self.headers.get("Transfer-Encoding"):
            raise ValueError("Transfer-Encoding is not supported")
        if self.headers.get_content_type() != "application/json":
            raise ValueError("Content-Type must be application/json")
        try:
            length = int(self.headers.get("Content-Length", "0"))
        except ValueError:
            raise ValueError("Invalid Content-Length") from None
        if length < 0 or length > (MAX_ARTIFACT_JSON if artifact else MAX_JSON):
            raise ValueError("Request body too large")
        self.connection.settimeout(30)
        raw = self.rfile.read(length)
        if len(raw) != length:
            raise ValueError("Incomplete request")
        value = json.loads(raw, parse_constant=lambda x: (_ for _ in ()).throw(ValueError("Non-finite JSON"))) if raw else {}
        if not isinstance(value, dict):
            raise ValueError("Body must be a JSON object")
        return value

    def do_GET(self):
        self._handle("GET")

    def do_POST(self):
        self._handle("POST")

    def do_DELETE(self):
        self._handle("DELETE")

    def _brain_scope(self, name, scope, project=None):
        settings = self.server.brain_tokens[name]
        if scope not in settings.get("scopes", []):
            raise PermissionError("Brain credential lacks scope: " + scope)
        if project and project not in settings.get("projects", []):
            raise PermissionError("Project is outside brain credential scope")

    def _brain_node(self, name, node_id):
        node = next((n for n in self.server.controller.nodes()["nodes"] if n["id"] == node_id), None)
        if not node:
            raise KeyError("Unknown node")
        allowed = self.server.brain_tokens[name].get("projects", [])
        if not set(node["projects"]) <= set(allowed):
            raise PermissionError("Node is outside brain project scope")

    def _brain_auto(self, name, project, autopilot=True, action=None):
        if autopilot:
            policy = self.server.controller.project(project)
            action = action or policy.get("completion_action", "deploy" if policy.get("auto_deploy") else "merge")
            if action in {"merge", "deploy"} and policy.get("auto_merge"):
                self._brain_scope(name, "cards:merge", project)
            if action == "deploy" and policy.get("auto_deploy"):
                self._brain_scope(name, "runs:deploy", project)

    def _action_view(self, value, role, name):
        if role == "brain":
            value.update(can_delete=False, can_restore=False)
            scopes = self.server.brain_tokens[name].get("scopes", [])
            for kind, scope in (("task", "runs:create"), ("merge", "cards:merge")):
                action = value.get("followup_actions", {}).get(kind)
                if action is not None and scope not in scopes:
                    action.update(available=False, reason="This caller is not authorized for this action")
        return value

    def _live_route(self, c, method, route, query, role, name):
        from . import live
        if role not in {"admin", "brain"} or role == "brain" and route == ["stream"]:
            raise PermissionError("Live agent feeds require owner access")
        allowed = self.server.brain_tokens[name].get("projects", []) if role == "brain" else None
        def scoped(project, scope="runs:read"):
            if role == "brain":
                self._brain_scope(name, scope, project)
        def owned(table, entity_id, scope="runs:read"):
            with c.lock:
                value = c.store.get(table, entity_id)
            if not value:
                raise KeyError("Unknown " + table[:-1])
            scoped(value.get("project"), scope)
        def number(name):
            try:
                return max(0, int(query.get(name, ["0"])[0]))
            except ValueError:
                raise ValueError(name + " must be an integer")
        if method == "GET" and route == ["live"]:
            payload = live.live(c)
            if role == "brain":
                scoped(None)
                payload["active"] = [job for job in payload["active"] if job["project"] in allowed]
                payload["recent"] = [job for job in payload["recent"] if job["project"] in allowed]
                for worker in payload["workers"]:
                    worker["jobs"] = [job for job in worker["jobs"] if job["project"] in allowed]
            return self._reply(200, payload)
        if method == "GET" and route == ["stream"]:
            return self._stream(c, number("events_after") if "events_after" in query else None,
                                number("transcript_after") if "transcript_after" in query else None)
        if method == "POST" and route == ["ask"]:
            body = self._body()
            if role == "brain":
                body["project"] = body.get("project") or (allowed[0] if len(allowed) == 1 else None)
                if not body["project"]:
                    raise ValueError("Name one of your permitted projects")
                scoped(body["project"])
            return self._reply(200, live.ask(c, body))
        markdown = query.get("format", [""])[0] == "md"
        download = {"Content-Disposition": 'attachment; filename="kordlet-' + re.sub(r"[^A-Za-z0-9_.-]", "", route[1])[:80] + '.md"'} if len(route) > 1 else {}
        if method == "GET" and len(route) == 3 and route[0] == "jobs" and route[2] == "transcript":
            owned("jobs", route[1])
            if markdown:
                return self._reply(200, live.transcript_markdown(c, job_id=route[1]).encode(), "text/markdown; charset=utf-8", download)
            return self._reply(200, live.job_transcript(c, route[1], number("after"), number("limit") or 500))
        if method == "GET" and len(route) == 3 and route[0] == "runs" and route[2] == "transcript":
            owned("runs", route[1])
            if markdown:
                return self._reply(200, live.transcript_markdown(c, run_id=route[1]).encode(), "text/markdown; charset=utf-8", download)
            return self._reply(200, live.run_transcript(c, route[1], number("after"), number("limit") or 500))
        if method == "POST" and len(route) == 3 and route[0] == "jobs" and route[2] == "steer":
            owned("jobs", route[1], "runs:message")
            return self._reply(200, live.steer(c, route[1], self._body()))
        return self._reply(404, {"error": "Unknown route"})

    def _stream(self, c, events_after, transcript_after):
        """Server-sent events: new events, transcript entries and live summaries for about five minutes."""
        from . import live
        with c.lock, c.store.transaction():
            if events_after is None:
                events_after = c.store.db.execute("SELECT COALESCE(MAX(id), 0) FROM events").fetchone()[0]
            if transcript_after is None:
                transcript_after = c.store.transcript_seq()
        self.send_response(200)
        for key, value in (("Content-Type", "text/event-stream; charset=utf-8"), ("Cache-Control", "no-store"), ("X-Accel-Buffering", "no"),
                           ("X-Content-Type-Options", "nosniff"), ("Connection", "close")):
            self.send_header(key, value)
        self.end_headers()
        def send(kind, value):
            self.wfile.write(("event: " + kind + "\ndata: " + json.dumps(value, ensure_ascii=False, allow_nan=False) + "\n\n").encode())
            self.wfile.flush()
        deadline, ping, live_at, live_print = time.monotonic() + 300, time.monotonic(), 0.0, None
        try:
            send("hello", {"events_after": events_after, "transcript_after": transcript_after, "server_time": time.time()})
            while time.monotonic() < deadline and not getattr(self.server, "stopping", False):
                with c.lock, c.store.transaction():
                    events = [e for e in c.store.events(after=events_after, limit=500)]
                    entries = c.store.transcript(after=transcript_after, limit=500)
                if events:
                    events_after = events[-1]["id"]
                    shown = [e for e in events if e["kind"] != "worker.progress"]
                    if shown:
                        send("events", {"events": shown, "events_after": events_after})
                if entries:
                    transcript_after = entries[-1]["seq"]
                    send("transcript", {"entries": entries, "transcript_after": transcript_after})
                if (events or entries or time.monotonic() - live_at > 10) and time.monotonic() - live_at >= 2:
                    payload = live.live(c)
                    printed = live.fingerprint({k: v for k, v in payload.items() if k != "server_time"} | {"active": [
                        {**job, "elapsed_s": None} for job in payload["active"]], "workers": [{**w, "last_seen_s": None, "jobs": []} for w in payload["workers"]]})
                    live_at = time.monotonic()
                    if printed != live_print:
                        live_print = printed
                        send("live", payload)
                if time.monotonic() - ping > 15:
                    self.wfile.write(b": ping\n\n"); self.wfile.flush(); ping = time.monotonic()
                if not events and not entries:
                    c.store.wait_change(1.0)
        except (BrokenPipeError, ConnectionResetError, TimeoutError, OSError):
            pass
        except Exception:
            # Headers are already sent; end this stream and let the client reconnect.
            pass
        self.close_connection = True

    def _handle(self, method):
        try:
            self._origin()
            parsed = urlsplit(self.path)
            path = parsed.path
            if path.startswith("/api/v1/auth/"):
                return self._auth_route(method, path)
            if method == "GET" and path == "/health":
                from .release import version as release_version
                return self._reply(200, {"ok": True, "version": "0.1.0", "release": release_version()[:12]})
            if method == "GET" and path in {"/fonts/InterVariable.woff2", "/fonts/OFL.txt"}:
                content_type = "font/woff2" if path.endswith(".woff2") else "text/plain; charset=utf-8"
                return self._reply(200, Path(__file__).with_name("static").joinpath(path.lstrip("/")).read_bytes(), content_type)
            static = Path(__file__).with_name("static")
            if method == "GET" and (path in {"/", "/index.html", "/hub", "/hub/"} or path.startswith("/hub/")):
                # Mission control: one page at /, its modules and styles under /hub/.
                name = "index.html" if path in {"/", "/index.html", "/hub", "/hub/"} else path[len("/hub/"):]
                types = {".html": "text/html; charset=utf-8", ".css": "text/css; charset=utf-8", ".js": "text/javascript; charset=utf-8",
                         ".svg": "image/svg+xml", ".json": "application/json; charset=utf-8", ".png": "image/png"}
                target = static / "hub" / name
                if (not re.fullmatch(r"[a-z0-9][a-z0-9_.-]{0,80}", name) or ".." in name or target.suffix not in types
                        or not target.is_file()):
                    return self._reply(404, {"error": "Unknown route"})
                return self._reply(200, target.read_bytes(), types[target.suffix])
            if method == "GET" and path in {"/manifest.webmanifest", "/sw.js", "/icon.svg"}:
                content_type = {"/manifest.webmanifest": "application/manifest+json", "/sw.js": "text/javascript; charset=utf-8",
                                "/icon.svg": "image/svg+xml"}[path]
                return self._reply(200, static.joinpath(path.lstrip("/")).read_bytes(), content_type)
            role, worker = self._identity()
            parts = path.strip("/").split("/")
            if parts[:2] != ["api", "v1"]:
                return self._reply(404, {"error": "Unknown route"})
            route = parts[2:]
            c = self.server.controller
            from . import projects
            from . import session_history
            from . import execution_settings
            if route == ["execution", "defaults"]:
                if role != "admin":
                    raise PermissionError("Execution defaults require owner access")
                if method == "GET":
                    return self._reply(200, execution_settings.get_defaults(c))
                if method == "POST":
                    return self._reply(200, execution_settings.set_defaults(c, self._body()))
            if len(route) == 3 and route[0] == "nodes" and route[2] == "permissions" and method == "POST":
                if role != "admin":
                    raise PermissionError("Worker execution settings require owner access")
                return self._reply(200, execution_settings.set_node_profile(c, route[1], self._body()))
            if len(route) == 3 and route[0] == "projects" and route[2] == "directories":
                if role != "admin":
                    raise PermissionError("Directory mappings require owner access")
                c.project(route[1])
                if method == "POST":
                    body = self._body()
                    if set(body) != {"machine", "path"}:
                        raise ValueError("Directory mapping accepts machine and path only")
                    projects.add_history_binding(c, route[1], body["machine"], body["path"])
                    with c.lock, c.store.transaction():
                        c.store.set_setting("session_history:cursor", None)
                    importer = getattr(c, "_session_history", None)
                    if importer:
                        importer.next_poll = 0
                    session_history.poll(c)
                if method in {"GET", "POST"}:
                    with c.lock:
                        return self._reply(200, {"bindings": c.project(route[1]).get("history_directories", [])})
            if method == "GET" and len(route) == 3 and route[0] == "workers" and route[2] == "history-grants":
                if role != "worker" or route[1] != worker:
                    raise PermissionError("Worker credential does not match history enrollment")
                return self._reply(200, session_history.grants(c, worker))
            if method == "GET" and len(route) == 3 and route[0] == "workers" and route[2] == "projects":
                if role != "worker" or route[1] != worker:
                    raise PermissionError("Worker credential does not match project enrollment")
                return self._reply(200, projects.manifests(c, worker))
            if route[:1] == ["workers"] and method == "POST":
                body = self._body(artifact=route[-1:] == ["artifacts"])
                if role != "worker":
                    raise PermissionError("Worker-scoped credential required")
                if route == ["workers", "register"]:
                    result = c.register_worker(body, worker)
                    projects.record_worker_status(c, worker, body.get("project_enrollment", {}))
                    session_history.record_paths(c, worker, body.get("history_paths", []))
                    return self._reply(200, result)
                if len(route) != 3 or route[1] != worker:
                    raise PermissionError("Worker credential does not match path")
                action = route[2]
                from . import live
                methods = {"heartbeat": c.heartbeat, "complete": c.complete, "events": c.worker_event, "artifacts": c.upload_artifact,
                           "transcript": lambda worker_id, value: live.record(c, worker_id, value)}
                if action == "claim":
                    return self._reply(200, c.claim(worker, lane="interactive" if body.get("lane") == "interactive" else None))
                if action in methods:
                    result = methods[action](worker, body)
                    if action == "heartbeat":
                        projects.record_worker_status(c, worker, body.get("project_enrollment", {}))
                        session_history.record_paths(c, worker, body.get("history_paths", []))
                    return self._reply(200, result)
                return self._reply(404, {"error": "Unknown worker route"})
            if method == "GET" and len(route) in {2, 3} and route[0] == "artifacts" and (len(route) == 2 or route[2] == "file"):
                if role == "brain":
                    with c.lock, c.store.transaction():
                        metadata = c._artifact_meta(route[1])
                    self._brain_scope(worker, "runs:read", metadata["project"])
                artifact = c.download_artifact(route[1], worker if role == "worker" else None)
                if len(route) == 3:
                    return self._reply(200, base64.b64decode(artifact["data"]), artifact.get("mime", "application/octet-stream"))
                return self._reply(200, artifact)
            if method == "GET" and route in (["release"], ["release", "bundle"]):
                # Workers follow the code the controller runs (swarmhub/release.py).
                if role not in {"admin", "worker"}:
                    raise PermissionError("Release downloads require a worker or owner credential")
                from . import release
                if route == ["release"]:
                    return self._reply(200, release.info())
                data, digest = release.bundle()
                return self._reply(200, data, "application/gzip", {"X-Kordlet-Bundle-SHA256": digest})
            if role not in {"admin", "brain"}:
                raise PermissionError("Controller credential required")
            board = get_board(c)
            if route[:1] == ["brainstorms"]:
                from .brainstorm import get_brainstorms
                manager = get_brainstorms(c)
                def draft_view(value):
                    return {**value, **({"can_commit": False, "commit_requires_owner": True,
                        "retry": {**value.get("retry", {}), "available": False, "reason": "Only the owner may retry a failed planning round"}} if role == "brain" else {})}
                def context():
                    return {"actor": "brain:" + worker if role == "brain" else "operator",
                            "owner": role == "admin", "task": True,
                            "merge": role == "admin", "deploy": role == "admin"}
                if method == "GET" and len(route) == 1:
                    query = parse_qs(parsed.query)
                    if set(query) - {"project", "deleted"} or any(len(values) != 1 for values in query.values()):
                        raise ValueError("Invalid brainstorm query")
                    project = query.get("project", [None])[0]
                    if role == "brain":
                        self._brain_scope(worker, "runs:read", project)
                    allowed = self.server.brain_tokens[worker].get("projects", []) if role == "brain" else None
                    value = manager.list(project=project, allowed_projects=allowed, deleted=query.get("deleted", ["0"])[0] == "1")
                    value["drafts"] = [draft_view(draft) for draft in value.get("drafts", [])]
                    return self._reply(200, value)
                if method == "POST" and len(route) == 1:
                    body = self._body()
                    if role == "brain":
                        project = body.get("project")
                        if not isinstance(project, str) or not project:
                            raise PermissionError("Brain requests require an explicit project")
                        self._brain_scope(worker, "runs:create", project)
                        if body.get("autopilot", False) is not False:
                            raise PermissionError("Automatic task settings require owner access")
                    return self._reply(200, draft_view(manager.create(body, action_context=context())))
                if len(route) == 3 and route[2] == "commit" and method == "POST":
                    if role != "admin":
                        raise PermissionError("Only the owner can explicitly add a brainstorm plan to To do")
                    return self._reply(200, manager.commit(route[1], self._body(), action_context=context()))
                if len(route) == 3 and route[2] == "retry" and method == "POST":
                    if role != "admin":
                        raise PermissionError("Only the owner may explicitly retry a failed planning round")
                    return self._reply(200, manager.retry(route[1], self._body(), action_context=context()))
                if len(route) == 3 and route[2] in {"delete", "restore"} and method == "POST":
                    if role != "admin":
                        raise PermissionError("Only the owner may delete or restore a brainstorm")
                    self._body()
                    action = manager.delete if route[2] == "delete" else manager.restore
                    return self._reply(200, action(route[1], {}, action_context=context()))
                if len(route) in {2, 3}:
                    with c.lock:
                        project = manager._raw(route[1])["project"]
                    if method == "GET" and len(route) == 2:
                        if role == "brain":
                            self._brain_scope(worker, "runs:read", project)
                        return self._reply(200, draft_view(manager.get(route[1])))
                    if method == "POST" and len(route) == 2:
                        body = self._body()
                        if role == "brain":
                            self._brain_scope(worker, "runs:create", project)
                            if set(body) - {"plan", "revision", "idempotency_key"}:
                                raise PermissionError("Brain credentials can edit draft plans; task settings require the owner")
                        return self._reply(200, draft_view(manager.update(route[1], body)))
                    if method == "POST" and len(route) == 3 and route[2] == "messages":
                        if role == "brain":
                            self._brain_scope(worker, "runs:message", project)
                        return self._reply(200, draft_view(manager.message(route[1], self._body())))
                return self._reply(404, {"error": "Unknown brainstorm route"})
            if method == "POST" and len(route) == 3 and route[0] == "projects" and route[2] in {"delete", "restore"}:
                if role != "admin":
                    raise PermissionError("Only the owner may delete or restore a project")
                self._body()
                return self._reply(200, (projects.archive if route[2] == "delete" else projects.restore)(c, route[1]))
            if route[:1] == ["projects"] and (len(route) == 1 or len(route) == 2):
                if role != "admin":
                    if method != "GET":
                        raise PermissionError("Project setup requires owner access")
                    self._brain_scope(worker, "runs:read")
                    value = projects.list_projects(c)
                    allowed = self.server.brain_tokens[worker].get("projects", [])
                    value["projects"] = [p for p in value["projects"] if p["id"] in allowed]
                    return self._reply(200, value)
                if method == "GET" and len(route) == 1:
                    query = parse_qs(parsed.query)
                    return self._reply(200, projects.list_projects(c, archived=query.get("archived", ["0"])[0] == "1"))
                if method == "POST":
                    body = self._body()
                    if route == ["projects", "preview"]:
                        return self._reply(200, projects.preview(c, body))
                    if route == ["projects", "import"]:
                        result = projects.import_catalog(c, body)
                        importer = getattr(c, "_session_history", None)
                        if importer:
                            importer.next_poll = 0
                        session_history.poll(c)
                        return self._reply(200, result)
                    if len(route) == 1:
                        return self._reply(200, projects.create(c, body))
                    return self._reply(200, projects.update(c, route[1], body))
            if method == "GET" and route == ["board"]:
                query = parse_qs(parsed.query)
                if set(query) - {"project", "cursor", "limit", "history", "q"} or any(len(values) != 1 for values in query.values()):
                    raise ValueError("Invalid board query")
                history = query.get("history", ["1" if query.get("q", [""])[0].strip() else "0"])[0]
                if history not in {"0", "1"}:
                    raise ValueError("History visibility must be 0 or 1")
                project = query.get("project", [None])[0]
                if role == "brain":
                    self._brain_scope(worker, "runs:read", project)
                allowed = self.server.brain_tokens[worker].get("projects", []) if role == "brain" else None
                value = board.board(project, cursor=query.get("cursor", [None])[0], limit=query.get("limit", [100])[0],
                                    allowed_projects=allowed, include_history=history == "1", search=query.get("q", [None])[0])
                if role == "brain":
                    allowed = self.server.brain_tokens[worker].get("projects", [])
                    value["cards"] = [self._action_view(card, role, worker) for card in value.get("cards", []) if card["project"] in allowed]
                    value["brainstorms"] = [{**draft, "can_commit": False, "commit_requires_owner": True,
                        "retry": {**draft.get("retry", {}), "available": False, "reason": "Only the owner may retry a failed planning round"}}
                        for draft in value.get("brainstorms", []) if draft["project"] in allowed]
                return self._reply(200, value)
            if method == "GET" and len(route) == 3 and route[0] == "projects" and route[2] == "branches":
                if role == "brain":
                    self._brain_scope(worker, "runs:read", route[1])
                return self._reply(200, board.branches(route[1]))
            if method == "GET" and route == ["trash"]:
                from .task_management import get_tasks
                query = parse_qs(parsed.query)
                if set(query) - {"project"} or any(len(values) != 1 for values in query.values()):
                    raise ValueError("Invalid Trash query")
                project = query.get("project", [None])[0]
                if role == "brain":
                    self._brain_scope(worker, "runs:read", project)
                allowed = self.server.brain_tokens[worker].get("projects", []) if role == "brain" else None
                value = get_tasks(c).trash(project=project, allowed_projects=allowed)
                value["cards"] = [self._action_view(card, role, worker) for card in value.get("cards", [])]
                return self._reply(200, value)
            if method == "POST" and len(route) == 3 and route[0] == "cards" and route[2] in {"delete", "restore"}:
                if role != "admin":
                    raise PermissionError("Task deletion and restoration require an explicit owner action")
                from .task_management import get_tasks
                manager = get_tasks(c)
                action = manager.delete if route[2] == "delete" else manager.restore
                return self._reply(200, action(route[1], self._body()))
            if route[:1] == ["cards"]:
                if method == "POST":
                    body = self._body()
                    if role == "brain":
                        card = None if len(route) == 1 else board.card(route[1])
                        project = body.get("project") if card is None else card["project"]
                        if not isinstance(project, str) or not project:
                            raise PermissionError("Brain requests require an explicit project")
                        self._brain_scope(worker, "runs:create", project)
                        autopilot = body.get("autopilot", True if card is None else card["autopilot"])
                        action = card.get("completion_action", "merge") if card else None
                        self._brain_auto(worker, project, autopilot, action)
                        if body.get("ci_autofix") is True:
                            policy = c.project(project)
                            ci_action = action or policy.get("completion_action", "deploy" if policy.get("auto_deploy") else "merge")
                            if ci_action in {"merge", "deploy"}:
                                self._brain_scope(worker, "cards:merge", project)
                            if ci_action == "deploy":
                                self._brain_scope(worker, "runs:deploy", project)
                        if body.get("lane") == "done":
                            if action in {"merge", "deploy"}:
                                self._brain_scope(worker, "cards:merge", project)
                            if action == "deploy":
                                self._brain_scope(worker, "runs:deploy", project)
                    if len(route) == 1:
                        body["_actor"] = "brain:" + worker if role == "brain" else "operator"
                        body["_terminal_permissions"] = {"merge": role == "admin" or "cards:merge" in self.server.brain_tokens[worker].get("scopes", []),
                                                         "deploy": role == "admin" or "runs:deploy" in self.server.brain_tokens[worker].get("scopes", [])}
                        return self._reply(200, board.create_card(body))
                    if len(route) == 2:
                        return self._reply(200, board.update_card(route[1], body))
                    if len(route) == 3 and route[2] == "move":
                        return self._reply(200, board.move_card(route[1], body))
                if method == "GET" and len(route) == 2:
                    card = board.card(route[1])
                    if role == "brain":
                        self._brain_scope(worker, "runs:read", card["project"])
                    return self._reply(200, self._action_view(card, role, worker))
            if route[:1] == ["nodes"]:
                if role == "brain":
                    self._brain_scope(worker, "nodes:manage")
                actor = "brain:" + worker if role == "brain" else "operator"
                if method == "GET" and len(route) == 1:
                    nodes = c.nodes()
                    for node in nodes["nodes"]:
                        node.update(execution_settings.node_profiles(c, node["id"]))
                    if role == "brain":
                        allowed = self.server.brain_tokens[worker].get("projects", [])
                        nodes["nodes"] = [n for n in nodes["nodes"] if set(n["projects"]) <= set(allowed)]
                    return self._reply(200, nodes)
                if method == "POST":
                    body = self._body()
                    if len(route) == 1:
                        if role == "brain":
                            for project in body.get("projects", []):
                                self._brain_scope(worker, "nodes:manage", project)
                        return self._reply(200, c.enroll_node(body, actor))
                    if len(route) == 2:
                        if role == "brain":
                            self._brain_node(worker, route[1])
                        return self._reply(200, c.set_node(route[1], body, actor))
                if method == "DELETE" and len(route) == 2:
                    if role == "brain":
                        self._brain_node(worker, route[1])
                    return self._reply(200, c.deregister_node(route[1], actor))
            if route[:1] in (["live"], ["stream"], ["ask"]) or route[:1] == ["jobs"] or (len(route) == 3 and route[0] == "runs" and route[2] == "transcript"):
                return self._live_route(c, method, route, parse_qs(parsed.query), role, worker)
            if method == "POST" and len(route) == 4 and route[0] == "runs" and route[2] == "approvals":
                if role != "admin":
                    raise PermissionError("Only the owner can approve deployments")
                from .environments import decide
                return self._reply(200, decide(c, route[1], route[3], self._body(), actor="operator"))
            if route == ["usage"] and method == "GET":
                if role == "brain":
                    self._brain_scope(worker, "usage:read")
                return self._reply(200, c.usage(self.server.brain_tokens[worker].get("projects", []) if role == "brain" else None))
            if method == "GET":
                if role == "brain":
                    if len(route) >= 2 and route[0] == "runs":
                        run = c.get_run(route[1])
                        self._brain_scope(worker, "runs:read", run["project"])
                    elif route == ["events"]:
                        raise PermissionError("Use scoped run details for events")
                    else:
                        self._brain_scope(worker, "runs:read")
                if route == ["snapshot"]:
                    snapshot = c.snapshot()
                    snapshot["projects"] = projects.list_projects(c)["projects"]
                    if role == "admin":
                        with c.lock:
                            snapshot["history"] = c.store.setting(session_history.STATUS_KEY, {"availability": "disabled"})
                    if role == "brain":
                        projects = self.server.brain_tokens[worker].get("projects", [])
                        snapshot["runs"] = [r for r in snapshot["runs"] if r["project"] in projects]
                        snapshot["projects"] = [p for p in snapshot["projects"] if p["id"] in projects]
                        snapshot["workers"] = [{**w, "projects": [p for p in w["projects"] if p in projects]}
                                               for w in snapshot["workers"] if set(w["projects"]) & set(projects)]
                        with c.lock:
                            visible_jobs = [job for job in c.store.all("jobs") if job.get("project") in projects]
                        snapshot["queue"] = {status: sum(job["status"] == status for job in visible_jobs)
                                             for status in ("queued", "running", "blocked")}
                        repositories = {str(c.config.get("projects", {}).get(project, {}).get("github_repo", "")).casefold() for project in projects}
                        for item in snapshot["workers"]:
                            item["active_jobs"] = sum(job["status"] == "running" and job.get("worker_id") == item["id"] for job in visible_jobs)
                            item["publication_scopes"] = [scope for scope in item.get("publication_scopes", []) if scope.get("repo") in repositories]
                    return self._reply(200, snapshot)
                if len(route) == 2 and route[0] == "runs":
                    return self._reply(200, self._action_view(c.get_run(route[1]), role, worker))
                if route == ["events"]:
                    query = parse_qs(parsed.query)
                    return self._reply(200, c.events(int(query.get("after", ["0"])[0]), query.get("run_id", [None])[0]))
            if method == "POST":
                body = self._body()
                if route == ["runs"]:
                    if role == "brain":
                        self._brain_scope(worker, "runs:create", body.get("project"))
                        self._brain_auto(worker, body.get("project"))
                        if c.project(body.get("project")).get("auto_deploy"):
                            self._brain_scope(worker, "runs:deploy", body.get("project"))
                        body["source"] = "brain:" + worker
                    scopes = self.server.brain_tokens[worker].get("scopes", []) if role == "brain" else []
                    body["_terminal_permissions"] = {"merge": role == "admin" or "cards:merge" in scopes,
                                                     "deploy": role == "admin" or "runs:deploy" in scopes}
                    return self._reply(200, c.submit(body))
                if route == ["control"]:
                    if role != "admin":
                        raise PermissionError("Controller credential required")
                    return self._reply(200, c.control(body))
                if len(route) == 3 and route[0] == "runs":
                    if route[2] == "reconcile-publication":
                        if role != "admin":
                            raise PermissionError("Administrator credential required for publication reconciliation")
                        from .publication import reconcile
                        return self._reply(200, reconcile(c, route[1], body))
                    if route[2] == "repair":
                        if role != "admin":
                            raise PermissionError("Administrator credential required for explicit repair")
                        return self._reply(200, c.repair(route[1], body))
                    if route[2] == "retry":
                        if role != "admin":
                            raise PermissionError("Administrator credential required for explicit retry")
                        return self._reply(200, c.retry(route[1], body))
                    if route[2] == "update-destination":
                        if role != "admin":
                            raise PermissionError("Administrator credential required to bring a task up to date")
                        from .ci_recovery import start_destination_update
                        return self._reply(200, start_destination_update(c, route[1], body))
                    if route[2] == "messages":
                        from .followups import request_kind
                        intent = request_kind(body)
                        project = c.get_run(route[1])["project"]
                        if role == "brain":
                            self._brain_scope(worker, "runs:message", project)
                            if intent == "task":
                                self._brain_scope(worker, "runs:create", project)
                                self._brain_auto(worker, project)
                            elif intent == "merge":
                                self._brain_scope(worker, "cards:merge", project)
                        scopes = self.server.brain_tokens[worker].get("scopes", []) if role == "brain" else []
                        context = {"task": role == "admin" or "runs:create" in scopes,
                                   "merge": role == "admin" or "cards:merge" in scopes,
                                   "deploy": role == "admin" or "runs:deploy" in scopes,
                                   "owner": role == "admin", "actor": "brain:" + worker if role == "brain" else "operator"}
                        return self._reply(200, c.message(route[1], body, action_context=context))
                    if route[2] == "cancel":
                        if role != "admin":
                            raise PermissionError("Controller credential required")
                        return self._reply(200, c.cancel(route[1]))
            return self._reply(404, {"error": "Unknown route"})
        except AuthRateLimited as exc:
            return self._reply(429, {"error": str(exc)}, headers={"Retry-After": "60"})
        except AuthError as exc:
            return self._reply(400, {"error": str(exc)})
        except PermissionError as exc:
            return self._reply(403, {"error": str(exc)})
        except Conflict as exc:
            return self._reply(409, {"error": str(exc)})
        except KeyError:
            return self._reply(404, {"error": "Not found"})
        except (ValueError, TypeError, OverflowError) as exc:
            return self._reply(400, {"error": str(exc)[:300]})
        except (BrokenPipeError, ConnectionResetError):
            return
        except Exception:
            return self._reply(500, {"error": "Internal controller error; inspect private service diagnostics"})


def serve(config: dict):
    c = Controller(config)
    server = Server((config.get("host", "127.0.0.1"), int(config.get("port", 8787))), c)
    servers = [server]
    if config.get("worker_listener"):
        listener = config["worker_listener"]
        private = Server((listener["host"], int(listener["port"])), c)
        context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        context.minimum_version = ssl.TLSVersion.TLSv1_2
        context.load_cert_chain(listener["cert_file"], listener["key_file"])
        private.socket = context.wrap_socket(private.socket, server_side=True)
        servers.append(private)
    stopped = threading.Event()
    clock_failed = threading.Event()
    def shutdown(*_):
        stopped.set()
        for item in servers:
            threading.Thread(target=item.shutdown, daemon=True).start()
    for sig in (signal.SIGTERM, signal.SIGINT):
        signal.signal(sig, shutdown)
    def clock():
        while not stopped.wait(2):
            try:
                c.tick()
                get_board(c).tick()
                from .hub_intake import poll as poll_hub
                poll_hub(c)
                from .session_history import poll as poll_history
                poll_history(c)
            except Exception:
                # Exit rather than keep accepting work without durable recovery checks.
                clock_failed.set()
                shutdown()
                return
    threading.Thread(target=clock, daemon=True).start()
    for extra in servers[1:]:
        threading.Thread(target=extra.serve_forever, kwargs={"poll_interval": 0.5}, daemon=True).start()
    print(f"Swarm Hub controller listening on {server.server_address[0]}:{server.server_address[1]}", flush=True)
    try:
        server.serve_forever(poll_interval=0.5)
    finally:
        stopped.set()
        for item in servers:
            item.server_close()
        c.store.close()
    if clock_failed.is_set():
        raise RuntimeError("Controller recovery clock failed; supervisor must restart it")
