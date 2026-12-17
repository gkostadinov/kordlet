//! The fake forge: a loopback endpoint that answers the GitHub REST calls Kordlet's publication code makes, and the
//! `gh` command that reaches it.
//!
//! Publication reads and writes GitHub through the REST API (`repos/<owner>/<repo>/...`): branches, their protection
//! and their creation (`git/refs`, create-only), pull requests and their merge, the comparison of two revisions, check
//! runs, commit statuses, Actions runs and jobs with their logs. The real service cannot be used in tests. v1 reaches it through the `gh` command
//! (`gh api --hostname github.com ...`) by default; it also has a token path (`swarmhub/github_api.py`, a project with a
//! token file) and a path without the command (`github_cli_fallback` off), and both of those open
//! `https://api.github.com` themselves through `urllib`, which the forge does not intercept. The forge therefore covers
//! the command path, and the test kit offers both halves of it:
//!
//! * [`ForgeServer`] holds a small model of a few repositories (branches with a commit graph, pull requests, check
//!   data) and serves it over loopback. A pull request created through it, merged through it, then compared answers
//!   as GitHub does: the merge moves the base branch to a merge commit that has both heads as parents (one parent for
//!   a squash merge). A pull request's title and body can be edited. A scripted response list overrides any route, in
//!   order, to produce the races the model alone cannot (a check that flips, a pull request edited between two reads,
//!   an outage).
//! * [`install_gh`] writes a `gh` executable beside a file that names the forge; it understands `gh api` (read,
//!   `--method`, `--input -`) and `gh auth git-credential`, and prints what the real command prints: the response body
//!   on success, and on an HTTP error the error body (which carries `"status"`) with exit code 1.
//!
//! Every request is logged with its method, path, body and answer, so a test can assert that nothing mutated.
//! Rule R7 lets only `kordlet-net` bind sockets, and its listeners are not built yet, so the endpoint is a child
//! process (see [`crate::trap`]); Rust never opens a connection to it either, tests talk to it through the `gh`
//! command like the code under test does. The `gh` command is run through the Python interpreter, so it works on every
//! platform; on Windows [`install_gh`] also writes a `gh.cmd` launcher for code that starts it through the shell
//! (a program that starts a bare `gh` without a shell, as Rust's `Command` does, finds only an `.exe` there).
//!
//! A bare repository stands in for the remote of `git push`. The forge's own model of the branches follows it when a
//! repository names the bare repository (`bare`): every request reads its branch heads and commit graph, so a branch
//! pushed with `git push` can be opened as a pull request. [`git_redirect_env`] gives the environment that sends
//! `git push https://github.com/<repo>.git` to that bare repository.
//!
//! Model (the JSON a spec holds, per repository name `owner/repo`):
//!
//! | Key | Meaning |
//! |---|---|
//! | `default_branch` | The default branch name |
//! | `bare` | Path of the bare repository that stands in for the remote. A branch whose head there differs from the one read last takes that head (and its commits join `commits`); a branch only the model has stays as written, and a merge the forge made itself stays until the next push to that branch |
//! | `branches` | Branch name to `{sha, protected, protection}`; `protection` is the body of the protection route |
//! | `new_branch` | The `{protected, protection}` a branch created through the API takes (default: unprotected), as a ruleset that covers new branches gives them |
//! | `commits` | Revision to `{parents: [revision], tree}`; used by comparisons and merges |
//! | `pulls` | Pull request rows exactly as the API returns them |
//! | `pull_defaults` | Fields given to a pull request created through the API (default: mergeable and clean) |
//! | `checks`, `statuses` | Revision to its check runs, or to `{state, statuses}` |
//! | `check_runs`, `annotations`, `workflow_runs`, `jobs`, `logs` | Rows by id; a job's log is plain text |
//! | `permissions` | The login's permissions the repository read returns (default: push and pull) |
//!
//! `script` (beside `repos`) is a list of `{match, responses}`: `match` is `"<METHOD> <path>"` (a trailing `*` matches
//! a prefix). A pattern without `?` compares the path alone, so it matches a read with any query string; a pattern that
//! contains `?` compares the path and the query string (`GET /repos/o/r/pulls?state=all*`). `responses` are
//! `{status, body}` answers used in order, the last one repeating; an answer `{"pass": true}` is the model's own, as if
//! unscripted, so a script can change only the first answers of a route. A patch (see [`ForgeServer::patch`]) may replace
//! `script` or add `repos`; a replaced script starts over, with its first answers.
//!
//! # Status: not yet wired into the scenario runner
//!
//! No conformance scenario starts the forge yet. The runner (`scenario.rs`, `rust_worker_sut.rs`) has no way to: the
//! scenarios that need a forge answer `gh api` through `[[provider_script]]` turns of the fake CLI instead, and the v1
//! tests that need a real `gh` on a worker's `PATH`, a git `insteadOf` redirect to a bare repository, or a reply that
//! carries the run id or the head of a run that does not exist yet are listed as dropped in `conformance/inventory`,
//! each with that reason. Wiring it takes an optional `[forge]` scenario section that starts a [`ForgeServer`] with an
//! inline spec, puts [`ForgeServer::bin_dir`] first on the `PATH` of the controller and the workers, applies
//! [`git_redirect_env`] to the workers' environments and accepts `bare = "<fixture repository>"`; a `forge_patch`
//! step that applies [`ForgeServer::patch`] with `${variable}` substitution from the values earlier steps saved (the
//! run id, a head); and the same substitution in `[[provider_script]]` lines. Until then the forge is exercised by the
//! unit tests below only.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::scenario::python_executable;
use crate::trap::PythonServer;

const FORGE_SERVER: &str = r##"
import hashlib, json, os, re, subprocess, sys, threading, urllib.parse
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

spec = json.load(open(sys.argv[1], encoding="utf-8"))
log_path, state_path = sys.argv[2], sys.argv[3]
lock = threading.Lock()
# `repos` and `script` are read from `spec` on every request, so a patch that replaces or adds either one is served.
script_state = {"list": None, "used": []}
bare_seen = {}  # (repository, branch) -> the head last taken from the repository's bare repository


def sha_of(*parts):
    return hashlib.sha1("|".join(parts).encode()).hexdigest()


def error(status, message):
    return status, {"message": message, "status": str(status)}


def deep_merge(dst, src):
    for key, value in src.items():
        if value is None:
            dst.pop(key, None)
        elif isinstance(value, dict) and isinstance(dst.get(key), dict):
            deep_merge(dst[key], value)
        else:
            dst[key] = value


def ancestors(repo, sha):
    seen, todo = set(), [sha]
    while todo:
        item = todo.pop()
        if item in seen:
            continue
        seen.add(item)
        todo.extend(repo.get("commits", {}).get(item, {}).get("parents", []))
    return seen


def resolve(repo, ref):
    if ref in repo.get("branches", {}):
        return repo["branches"][ref]["sha"]
    known = set(repo.get("commits", {})) | {b["sha"] for b in repo.get("branches", {}).values()}
    return ref if ref in known else None


def compare(repo, base, head):
    sa, sb = resolve(repo, base), resolve(repo, head)
    if sa is None or sb is None:
        return error(404, "Not Found")
    a, b = ancestors(repo, sa), ancestors(repo, sb)
    ahead, behind = len(b - a), len(a - b)
    status = "identical" if sa == sb else "ahead" if behind == 0 else "behind" if ahead == 0 else "diverged"
    common = sorted(a & b, key=lambda item: (-len(ancestors(repo, item)), item))
    return 200, {"status": status, "ahead_by": ahead, "behind_by": behind, "base_commit": {"sha": sa}, "merge_base_commit": {"sha": common[0] if common else sa}}


def paged(items, query):
    per = max(1, min(100, int(query.get("per_page", ["30"])[0])))
    page = max(1, int(query.get("page", ["1"])[0]))
    return items[(page - 1) * per:page * per]


def find_pull(repo, number):
    return next((row for row in repo.get("pulls", []) if row.get("number") == number), None)


def create_pull(name, repo, body):
    head, base = body.get("head"), body.get("base")
    if head not in repo.get("branches", {}) or base not in repo.get("branches", {}):
        return 422, {"message": "Validation Failed", "errors": [{"resource": "PullRequest", "code": "invalid"}]}
    if any(row["head"]["ref"] == head and row["base"]["ref"] == base and row.get("state") == "open" for row in repo.get("pulls", [])):
        return 422, {"message": "Validation Failed", "errors": [{"message": "A pull request already exists"}]}
    number = max([row["number"] for row in repo.get("pulls", [])] + [0]) + 1
    row = {"number": number, "html_url": "https://github.com/" + name + "/pull/" + str(number), "state": "open", "merged": False, "draft": False,
           "title": body.get("title", ""), "body": body.get("body", ""), "mergeable": True, "mergeable_state": "clean",
           "head": {"sha": repo["branches"][head]["sha"], "ref": head, "repo": {"full_name": name}},
           "base": {"sha": repo["branches"][base]["sha"], "ref": base, "repo": {"full_name": name}}}
    row.update(repo.get("pull_defaults", {}))
    repo.setdefault("pulls", []).append(row)
    return 201, row


def create_ref(name, repo, body):
    """Creates a branch at a known commit, only when it does not exist (GitHub answers 422 otherwise); a repository with
    a bare repository gets the branch there too, create-only."""
    ref, sha = body.get("ref") or "", body.get("sha") or ""
    branch = ref[len("refs/heads/"):] if ref.startswith("refs/heads/") else ""
    if not branch:
        return 422, {"message": "Reference name is invalid", "status": "422"}
    if branch in repo.get("branches", {}):
        return 422, {"message": "Reference already exists", "status": "422"}
    if not re.fullmatch(r"[0-9a-f]{40}", sha) or resolve(repo, sha) is None:
        return 422, {"message": "Object does not exist", "status": "422"}
    bare = repo.get("bare")
    if bare:
        git_out(bare, "update-ref", ref, sha, "0" * 40)
        bare_seen[(name, branch)] = sha
    created = {"protected": False}
    created.update(json.loads(json.dumps(repo.get("new_branch", {}))))
    created["sha"] = sha
    repo.setdefault("branches", {})[branch] = created
    return 201, {"ref": ref, "object": {"sha": sha, "type": "commit"}}


def merge_pull(repo, row, body):
    if row.get("merged") or row.get("state") != "open" or row.get("mergeable") is not True or row.get("mergeable_state") != "clean":
        return error(405, "Pull Request is not mergeable")
    if body.get("sha") != row["head"]["sha"]:
        return error(409, "Head branch was modified. Review and try the merge again.")
    base = repo["branches"][row["base"]["ref"]]
    merge = sha_of("merge", base["sha"], row["head"]["sha"])
    head_commit = repo.get("commits", {}).get(row["head"]["sha"], {})
    # A squash merge is one new commit on the base with the head's tree.
    parents = [base["sha"]] if body.get("merge_method") == "squash" else [base["sha"], row["head"]["sha"]]
    repo.setdefault("commits", {})[merge] = {"parents": parents, "tree": head_commit.get("tree", sha_of("tree", row["head"]["sha"]))}
    base["sha"] = merge
    row.update(merged=True, state="closed", merge_commit_sha=merge)
    return 200, {"merged": True, "sha": merge, "message": "Pull Request successfully merged"}


def git_out(bare, *args):
    env = dict(os.environ, GIT_CONFIG_NOSYSTEM="1", GIT_CONFIG_GLOBAL=os.devnull, GIT_TERMINAL_PROMPT="0")
    done = subprocess.run(["git", "--git-dir", bare] + list(args), capture_output=True, text=True, env=env, timeout=30)
    if done.returncode != 0:
        raise RuntimeError("git " + args[0] + " failed: " + done.stderr.strip()[:200])
    return done.stdout


def sync_bare(name, repo):
    """Takes branch heads (and the commits behind them) from the bare repository that stands in for the remote.

    A head is taken when the bare repository's head differs from the one seen last, so a push is visible at once and
    a merge the forge made itself (a commit the bare repository does not have) stays until the next push to that branch."""
    bare = repo.get("bare")
    if not bare:
        return
    heads = {}
    for line in git_out(bare, "for-each-ref", "--format=%(refname:lstrip=2) %(objectname)", "refs/heads").splitlines():
        branch, sha = line.rsplit(" ", 1)
        heads[branch] = sha
    moved = [branch for branch, sha in heads.items() if bare_seen.get((name, branch)) != sha]
    if not moved:
        return
    commits = repo.setdefault("commits", {})
    for line in git_out(bare, "log", "--branches", "--format=%H %T %P").splitlines():
        sha, tree, *parents = line.split()
        commits.setdefault(sha, {"parents": parents, "tree": tree})
    for branch in moved:
        bare_seen[(name, branch)] = heads[branch]
        repo.setdefault("branches", {}).setdefault(branch, {"protected": False})["sha"] = heads[branch]


def route(method, path, query, body):
    if path == "/__control/patch" and method == "POST":
        deep_merge(spec, body)
        return 200, {"ok": True}
    match = re.fullmatch(r"/repos/([^/]+/[^/]+)(/.*)?", path)
    if not match:
        return error(404, "Not Found")
    name, rest = match.group(1), match.group(2) or ""
    repo = spec.get("repos", {}).get(name)
    if repo is None:
        return error(404, "Not Found")
    sync_bare(name, repo)
    parts = [urllib.parse.unquote(p) for p in rest.split("/")[1:]] if rest else []
    if method == "GET":
        if not parts:
            return 200, {"full_name": name, "name": name.split("/")[1], "default_branch": repo.get("default_branch", "main"),
                         "permissions": repo.get("permissions", {"admin": False, "push": True, "pull": True})}
        if parts == ["branches"]:
            rows = [{"name": b, "protected": bool(v.get("protected"))} for b, v in repo.get("branches", {}).items()]
            return 200, paged(rows, query)
        if parts[0] == "branches" and len(parts) == 2:
            branch = repo.get("branches", {}).get(parts[1])
            if branch is None:
                return error(404, "Branch not found")
            return 200, {"name": parts[1], "protected": bool(branch.get("protected")), "commit": {"sha": branch["sha"]}}
        if parts[0] == "branches" and len(parts) == 3 and parts[2] == "protection":
            protection = repo.get("branches", {}).get(parts[1], {}).get("protection")
            return (200, protection) if protection is not None else error(404, "Branch not protected")
        if parts == ["pulls"]:
            wanted_state = query.get("state", ["open"])[0]
            head = query.get("head", [None])[0]
            base = query.get("base", [None])[0]
            rows = [row for row in repo.get("pulls", []) if wanted_state in ("all", row.get("state"))
                    and (head is None or head == name.split("/")[0] + ":" + row["head"]["ref"]) and (base is None or base == row["base"]["ref"])]
            return 200, paged(rows, query)
        if parts[0] == "pulls" and len(parts) == 2:
            row = find_pull(repo, int(parts[1])) if parts[1].isdigit() else None
            return (200, row) if row else error(404, "Not Found")
        if parts[:2] == ["git", "ref"] and parts[2:3] == ["heads"] and len(parts) >= 4:
            branch = repo.get("branches", {}).get("/".join(parts[3:]))
            return (200, {"ref": "refs/heads/" + "/".join(parts[3:]), "object": {"sha": branch["sha"]}}) if branch else error(404, "Not Found")
        if parts[:2] == ["git", "commits"] and len(parts) == 3:
            commit = repo.get("commits", {}).get(parts[2])
            return (200, {"sha": parts[2], "tree": {"sha": commit.get("tree", sha_of("tree", parts[2]))},
                          "parents": [{"sha": p} for p in commit.get("parents", [])]}) if commit else error(404, "Not Found")
        if parts[0] == "compare" and len(parts) == 2 and "..." in parts[1]:
            base, head = parts[1].split("...", 1)
            return compare(repo, base, head)
        if parts[0] == "commits" and len(parts) == 3 and parts[2] == "check-runs":
            rows = repo.get("checks", {}).get(parts[1], [])
            return 200, {"total_count": len(rows), "check_runs": paged(rows, query)}
        if parts[0] == "commits" and len(parts) == 3 and parts[2] == "status":
            data = repo.get("statuses", {}).get(parts[1], {"state": "pending", "statuses": []})
            return 200, {"sha": parts[1], "state": data.get("state", "pending"), "total_count": len(data.get("statuses", [])), "statuses": paged(data.get("statuses", []), query)}
        if parts[0] == "check-runs" and len(parts) == 2:
            row = repo.get("check_runs", {}).get(parts[1])
            if row is None:
                row = next((c for rows in repo.get("checks", {}).values() for c in rows if str(c.get("id")) == parts[1]), None)
            return (200, row) if row else error(404, "Not Found")
        if parts[0] == "check-runs" and len(parts) == 3 and parts[2] == "annotations":
            return 200, repo.get("annotations", {}).get(parts[1], [])
        if parts[:2] == ["actions", "runs"] and len(parts) == 3:
            row = repo.get("workflow_runs", {}).get(parts[2])
            return (200, row) if row else error(404, "Not Found")
        if parts[:2] == ["actions", "jobs"] and len(parts) == 3:
            row = repo.get("jobs", {}).get(parts[2])
            return (200, row) if row else error(404, "Not Found")
        if parts[:2] == ["actions", "jobs"] and len(parts) == 4 and parts[3] == "logs":
            text = repo.get("logs", {}).get(parts[2])
            return (200, text) if text is not None else error(404, "Not Found")
        return error(404, "Not Found")
    if method == "POST" and parts == ["pulls"]:
        return create_pull(name, repo, body)
    if method == "POST" and parts == ["git", "refs"]:
        return create_ref(name, repo, body)
    if method == "PATCH" and len(parts) == 2 and parts[0] == "pulls":
        row = find_pull(repo, int(parts[1])) if parts[1].isdigit() else None
        if row is None:
            return error(404, "Not Found")
        row.update({k: v for k, v in body.items() if k in ("title", "body")})
        return 200, row
    if method == "PUT" and len(parts) == 3 and parts[0] == "pulls" and parts[2] == "merge":
        row = find_pull(repo, int(parts[1])) if parts[1].isdigit() else None
        return merge_pull(repo, row, body) if row else error(404, "Not Found")
    return error(405, "Method Not Allowed")


def scripted(method, target):
    script = spec.get("script", [])
    if script is not script_state["list"]:  # a patch replaced the script: its answers start over
        script_state["list"], script_state["used"] = script, [0] * len(script)
    used = script_state["used"]
    path = target.split("?", 1)[0]
    for index, entry in enumerate(script):
        pattern = entry["match"]
        # A pattern without `?` compares the path alone, so a read with any query string matches it; one with `?` compares
        # the path and the query string.
        key = method + " " + (target if "?" in pattern else path)
        if pattern == key or pattern.endswith("*") and key.startswith(pattern[:-1]):
            answers = entry["responses"]
            answer = answers[min(used[index], len(answers) - 1)]
            used[index] += 1
            if answer.get("pass"):  # answered by the model, as if unscripted
                return None
            return answer.get("status", 200), answer.get("body", {})
    return None


class Handler(BaseHTTPRequestHandler):
    def log_message(self, *args):
        return

    def handle_any(self, method):
        length = int(self.headers.get("Content-Length", "0"))
        raw = self.rfile.read(length) if length else b""
        parsed = urllib.parse.urlsplit(self.path)
        query = urllib.parse.parse_qs(parsed.query)
        try:
            body = json.loads(raw) if raw else None
        except ValueError:
            body = raw.decode("utf-8", "replace")
        with lock:
            answer = scripted(method, self.path.split("#")[0]) if not parsed.path.startswith("/__control/") else None
            was_scripted = answer is not None
            if answer is None:
                try:
                    answer = route(method, parsed.path, query, body if isinstance(body, dict) else {})
                except Exception as exc:  # a model error is a test authoring error, never a silent success
                    answer = (500, {"message": "forge model error: " + type(exc).__name__, "status": "500"})
            status, payload = answer
            with open(log_path, "a", encoding="utf-8") as out:
                out.write(json.dumps({"method": method, "path": self.path, "body": body, "status": status, "scripted": was_scripted}) + "\n")
            with open(state_path, "w", encoding="utf-8") as out:
                json.dump(spec, out)
        data = payload.encode() if isinstance(payload, str) else json.dumps(payload).encode()
        try:
            self.send_response(status)
            self.send_header("Content-Type", "text/plain" if isinstance(payload, str) else "application/json")
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)
        except OSError:
            pass

    def do_GET(self):
        self.handle_any("GET")

    def do_POST(self):
        self.handle_any("POST")

    def do_PUT(self):
        self.handle_any("PUT")

    def do_PATCH(self):
        self.handle_any("PATCH")

    def do_DELETE(self):
        self.handle_any("DELETE")


server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
server.daemon_threads = True
print(json.dumps({"port": server.server_address[1]}), flush=True)
server.serve_forever()
"##;

const GH_SHIM: &str = r##"#!/usr/bin/env python3
"""A stand-in for the GitHub command: `gh api [--hostname H] [--method M] [--input -] <path>` against the fake forge."""
import json, os, sys, urllib.error, urllib.request

here = os.path.dirname(os.path.abspath(__file__))
base = open(os.path.join(here, "gh.forge"), encoding="utf-8").read().strip()
argv = sys.argv[1:]
if argv[:2] == ["auth", "git-credential"]:
    sys.exit(0)
if not argv or argv[0] != "api":
    sys.stderr.write("fake gh: only `api` and `auth git-credential` are supported\n")
    sys.exit(2)
method, host, source, path = None, "github.com", None, None
index = 1
while index < len(argv):
    arg = argv[index]
    if arg in ("--hostname", "--method", "--input", "-X", "-H", "--header"):
        value = argv[index + 1] if index + 1 < len(argv) else ""
        if arg == "--hostname":
            host = value
        elif arg in ("--method", "-X"):
            method = value.upper()
        elif arg == "--input":
            source = value
        index += 2
        continue
    if arg.startswith("-"):
        sys.stderr.write("fake gh: unsupported flag " + arg + "\n")
        sys.exit(2)
    path = arg
    index += 1
if host != "github.com" or path is None:
    sys.stderr.write("fake gh: the host must be github.com and a path is required\n")
    sys.exit(2)
data = sys.stdin.buffer.read() if source == "-" else None
method = method or ("POST" if data is not None else "GET")


class NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, *args):
        return None


request = urllib.request.Request(base + "/" + path.lstrip("/"), data=data, method=method)
if data is not None:
    request.add_header("Content-Type", "application/json")
try:
    with urllib.request.build_opener(NoRedirect).open(request, timeout=10) as response:
        sys.stdout.buffer.write(response.read())
except urllib.error.HTTPError as error:
    body = error.read()
    try:
        value = json.loads(body)
        if isinstance(value, dict):
            value.setdefault("status", str(error.code))
            body = json.dumps(value).encode()
    except ValueError:
        body = json.dumps({"message": body.decode("utf-8", "replace")[:200], "status": str(error.code)}).encode()
    sys.stdout.buffer.write(body)
    sys.stderr.write("gh: HTTP " + str(error.code) + "\n")
    sys.exit(1)
"##;

const HEALTH_SERVER: &str = r##"
import json, sys
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

path = sys.argv[1]


class Handler(BaseHTTPRequestHandler):
    def log_message(self, *args):
        return

    def do_GET(self):
        try:
            revision = open(path, encoding="utf-8").read().strip()
        except OSError:
            revision = ""
        body = json.dumps({"revision": revision} if revision else {"state": "starting"}).encode()
        self.send_response(200 if revision else 503)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)


server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
server.daemon_threads = True
print(json.dumps({"port": server.server_address[1]}), flush=True)
server.serve_forever()
"##;

/// A deployed environment's health address for deploy tests: `GET` answers `{"revision": <the file's text>}` with 200
/// while [`HealthServer::revision_file`] holds a revision (a fake deploy command writes it), and 503 before. Like the
/// forge it is a loopback child process (this crate binds no socket).
pub struct HealthServer {
    server: PythonServer,
    file: PathBuf,
}

impl HealthServer {
    /// Starts the address; its files live in `dir`, the revision file empty.
    pub fn start(dir: &Path) -> Result<HealthServer, String> {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        let file = dir.join("deployed-revision");
        std::fs::write(&file, "").map_err(|e| e.to_string())?;
        let server =
            PythonServer::start(dir, "health", HEALTH_SERVER, &[&file.to_string_lossy()]).map_err(|e| e.to_string())?;
        Ok(HealthServer { server, file })
    }

    /// The health URL.
    pub fn url(&self) -> String {
        format!("http://127.0.0.1:{}/health", self.server.port())
    }

    /// The file the reported revision is read from.
    pub fn revision_file(&self) -> &Path {
        &self.file
    }
}

/// A git remote over smart HTTP for push tests: `git http-backend` behind a loopback child process, serving every bare
/// repository below `root` at `/<name>.git` (receive-pack on). A remote reached this way runs its own hooks in the
/// server, never in the process that pushes, as a real remote does; a test that needs an `https://` URL rewrites it to
/// [`GitHttpServer::url`] with an `insteadOf` rule in the pushing child's environment.
pub struct GitHttpServer {
    server: PythonServer,
}

impl GitHttpServer {
    /// Serves the bare repositories below `root`; the server's files live in `dir`.
    pub fn start(dir: &Path, root: &Path) -> Result<GitHttpServer, String> {
        let server = PythonServer::start(dir, "git-http", GIT_HTTP_SERVER, &[&root.to_string_lossy()])
            .map_err(|e| e.to_string())?;
        Ok(GitHttpServer { server })
    }

    /// The base URL (`http://127.0.0.1:<port>/`); a repository `<root>/x.git` is `<url>x.git`.
    pub fn url(&self) -> String {
        format!("http://127.0.0.1:{}/", self.server.port())
    }
}

const GIT_HTTP_SERVER: &str = r##"
import json, os, subprocess, sys
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

root = sys.argv[1]


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.0"

    def log_message(self, *args):
        return

    def do_GET(self):
        self.backend()

    def do_POST(self):
        self.backend()

    def backend(self):
        path, _, query = self.path.partition("?")
        length = int(self.headers.get("Content-Length") or 0)
        body = self.rfile.read(length) if length else b""
        env = {
            "PATH": os.environ.get("PATH", ""),
            "HOME": os.environ.get("HOME", ""),
            "GIT_PROJECT_ROOT": root,
            "GIT_HTTP_EXPORT_ALL": "1",
            "GIT_CONFIG_NOSYSTEM": "1",
            "REQUEST_METHOD": self.command,
            "PATH_INFO": path,
            "QUERY_STRING": query,
            "CONTENT_TYPE": self.headers.get("Content-Type", ""),
            "CONTENT_LENGTH": str(len(body)),
            "HTTP_CONTENT_ENCODING": self.headers.get("Content-Encoding", ""),
            "GIT_PROTOCOL": self.headers.get("Git-Protocol", ""),
            "REMOTE_USER": "test",
            "REMOTE_ADDR": "127.0.0.1",
        }
        out = subprocess.run(["git", "http-backend"], input=body, env=env, capture_output=True).stdout
        sep = b"\r\n\r\n" if b"\r\n\r\n" in out else b"\n\n"
        head, _, rest = out.partition(sep)
        status, headers = 200, []
        for line in head.decode("latin-1").splitlines():
            name, _, value = line.partition(":")
            if name.lower() == "status":
                status = int(value.split()[0])
            elif name:
                headers.append((name, value.strip()))
        self.send_response(status)
        for name, value in headers:
            self.send_header(name, value)
        self.send_header("Content-Length", str(len(rest)))
        self.end_headers()
        self.wfile.write(rest)


server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
server.daemon_threads = True
print(json.dumps({"port": server.server_address[1]}), flush=True)
server.serve_forever()
"##;

/// One request the forge received.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ForgeRequest {
    pub method: String,
    /// The path with its query string.
    pub path: String,
    /// The JSON body, the text of a body that is not JSON, or null.
    pub body: Value,
    pub status: u16,
    /// Whether a scripted answer replaced the model's.
    pub scripted: bool,
}

impl ForgeRequest {
    /// Whether the request could change anything on the forge.
    pub fn is_mutation(&self) -> bool {
        self.method != "GET" && !self.path.starts_with("/__control/")
    }
}

/// What a run of the `gh` command printed.
#[derive(Debug, Clone, PartialEq)]
pub struct GhOutput {
    pub stdout: String,
    pub code: i32,
}

impl GhOutput {
    /// The standard output as JSON.
    pub fn json(&self) -> Value {
        serde_json::from_str(&self.stdout).unwrap_or(Value::Null)
    }
}

/// A repository with one protected default branch whose single commit is `head`, ready to extend with more branches,
/// commits and pull requests. Returns the whole spec (`{"repos": {<name>: ...}}`).
pub fn basic_spec(repo: &str, default_branch: &str, head: &str) -> Value {
    json!({"repos": {repo: {
        "default_branch": default_branch,
        "branches": {default_branch: {"sha": head, "protected": true}},
        "commits": {head: {"parents": [], "tree": tree_of(head)}},
        "pulls": []}}})
}

fn tree_of(commit: &str) -> String {
    use sha2::{Digest, Sha256};
    hex::encode(Sha256::digest(format!("tree|{commit}").as_bytes()))[..40].to_string()
}

/// Writes a `gh` executable into `dir` that forwards `gh api` to the forge at `forge_url`, and returns its path.
pub fn install_gh(dir: &Path, forge_url: &str) -> std::io::Result<PathBuf> {
    std::fs::create_dir_all(dir)?;
    let path = dir.join("gh");
    let shebang = python_executable();
    let script = GH_SHIM.replacen("#!/usr/bin/env python3", &format!("#!{}", shell_safe(&shebang)), 1);
    std::fs::write(&path, script)?;
    std::fs::write(dir.join("gh.forge"), forge_url)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))?;
    }
    #[cfg(windows)]
    {
        // Windows runs no shebang: a launcher beside the script lets `cmd` and PATHEXT lookups find `gh`.
        std::fs::write(
            dir.join("gh.cmd"),
            format!("@echo off\r\n\"{}\" \"%~dp0gh\" %*\r\n", python_executable()),
        )?;
    }
    Ok(path)
}

/// The environment that makes `git` send `https://github.com/<repo>.git` to a bare repository, for each `(repo, bare)`
/// pair, for code that pushes to the fixed GitHub host (`GIT_CONFIG_COUNT` and one `GIT_CONFIG_KEY_n` and
/// `GIT_CONFIG_VALUE_n` per pair: an `insteadOf` rewrite). Set these on the process under test; it must not use
/// `GIT_CONFIG_COUNT` itself.
pub fn git_redirect_env(redirects: &[(&str, &Path)]) -> Vec<(String, String)> {
    let mut env = vec![("GIT_CONFIG_COUNT".to_string(), redirects.len().to_string())];
    for (n, (repo, bare)) in redirects.iter().enumerate() {
        env.push((
            format!("GIT_CONFIG_KEY_{n}"),
            format!("url.{}.insteadOf", bare.to_string_lossy()),
        ));
        env.push((
            format!("GIT_CONFIG_VALUE_{n}"),
            format!("https://github.com/{repo}.git"),
        ));
    }
    env
}

/// A bare interpreter name needs `env` to be found; an absolute path is used as it is.
fn shell_safe(interpreter: &str) -> String {
    if interpreter.contains('/') {
        interpreter.to_string()
    } else {
        format!("/usr/bin/env {interpreter}")
    }
}

/// A running fake forge.
pub struct ForgeServer {
    server: PythonServer,
    dir: PathBuf,
    gh: PathBuf,
}

impl ForgeServer {
    /// Starts the forge for a spec (see the module documentation); its files and its `gh` live in `dir`.
    pub fn start(dir: &Path, spec: &Value) -> Result<ForgeServer, String> {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        let spec_path = dir.join("forge-spec.json");
        let log = dir.join("forge-requests.jsonl");
        let state = dir.join("forge-state.json");
        std::fs::write(&spec_path, serde_json::to_vec(spec).unwrap_or_default()).map_err(|e| e.to_string())?;
        std::fs::write(&log, "").map_err(|e| e.to_string())?;
        std::fs::write(&state, serde_json::to_vec(spec).unwrap_or_default()).map_err(|e| e.to_string())?;
        let server = PythonServer::start(
            dir,
            "forge",
            FORGE_SERVER,
            &[
                &spec_path.to_string_lossy(),
                &log.to_string_lossy(),
                &state.to_string_lossy(),
            ],
        )
        .map_err(|e| e.to_string())?;
        let url = format!("http://127.0.0.1:{}", server.port());
        let gh = install_gh(&dir.join("bin"), &url).map_err(|e| e.to_string())?;
        Ok(ForgeServer {
            server,
            dir: dir.to_path_buf(),
            gh,
        })
    }

    /// The base URL of the forge.
    pub fn url(&self) -> String {
        format!("http://127.0.0.1:{}", self.server.port())
    }

    /// The `gh` command that reaches this forge.
    pub fn gh(&self) -> &Path {
        &self.gh
    }

    /// The directory that holds the `gh` command; put it first on the `PATH` of code that starts a bare `gh`.
    pub fn bin_dir(&self) -> &Path {
        self.gh.parent().unwrap_or(&self.dir)
    }

    /// `path` (the current `PATH` when `None`) with [`ForgeServer::bin_dir`] in front, as a value for the `PATH`
    /// variable of a process under test.
    pub fn path_with_gh_first(&self, path: Option<&std::ffi::OsStr>) -> std::ffi::OsString {
        let current = path
            .map(std::ffi::OsStr::to_os_string)
            .or_else(|| std::env::var_os("PATH"));
        let mut dirs = vec![self.bin_dir().to_path_buf()];
        if let Some(current) = &current {
            dirs.extend(std::env::split_paths(current));
        }
        std::env::join_paths(dirs).unwrap_or_else(|_| self.bin_dir().as_os_str().to_os_string())
    }

    /// Runs `gh api <args>` against the forge, with `stdin` as the request body when given. The script runs through the
    /// interpreter, so the call does not depend on an executable bit or a shebang.
    pub fn api(&self, args: &[&str], stdin: Option<&str>) -> GhOutput {
        let mut cmd = Command::new(python_executable());
        cmd.arg(&self.gh)
            .arg("api")
            .args(args)
            .env("PYTHONDONTWRITEBYTECODE", "1")
            .stdin(if stdin.is_some() { Stdio::piped() } else { Stdio::null() })
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let Ok(mut child) = cmd.spawn() else {
            return GhOutput {
                stdout: String::new(),
                code: 127,
            };
        };
        if let (Some(text), Some(mut pipe)) = (stdin, child.stdin.take()) {
            use std::io::Write;
            let _ = pipe.write_all(text.as_bytes());
        }
        match child.wait_with_output() {
            Ok(out) => GhOutput {
                stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
                code: out.status.code().unwrap_or(-1),
            },
            Err(_) => GhOutput {
                stdout: String::new(),
                code: 127,
            },
        }
    }

    /// Merges a JSON patch into the forge's model (and script); a null value removes a key. Objects merge key by key,
    /// every other value (a list too, so a new `script`) replaces the old one.
    pub fn patch(&self, patch: &Value) -> Result<(), String> {
        let out = self.api(
            &[
                "--hostname",
                "github.com",
                "--method",
                "POST",
                "--input",
                "-",
                "__control/patch",
            ],
            Some(&patch.to_string()),
        );
        if out.code == 0 {
            Ok(())
        } else {
            Err(format!("the forge refused the patch: {}", out.stdout))
        }
    }

    /// Every request received so far, in order.
    pub fn requests(&self) -> Vec<ForgeRequest> {
        std::fs::read_to_string(self.dir.join("forge-requests.jsonl"))
            .unwrap_or_default()
            .lines()
            .filter_map(|l| serde_json::from_str(l).ok())
            .collect()
    }

    /// The requests that could have changed something: everything but reads and the test kit's own control calls.
    pub fn mutations(&self) -> Vec<ForgeRequest> {
        self.requests().into_iter().filter(ForgeRequest::is_mutation).collect()
    }

    /// The model as it is now (`{"repos": ...}`).
    pub fn state(&self) -> Value {
        std::fs::read_to_string(self.dir.join("forge-state.json"))
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or(Value::Null)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEAD: &str = "1111111111111111111111111111111111111111";
    const SIDE: &str = "2222222222222222222222222222222222222222";

    /// Starts a forge for `spec`. The forge is a Python process, so a missing interpreter fails the test: a test that
    /// returned early would count as passed without exercising anything.
    fn start(dir: &Path, spec: &Value) -> ForgeServer {
        let interpreter = python_executable();
        assert!(
            Command::new(&interpreter)
                .arg("--version")
                .output()
                .is_ok_and(|o| o.status.success()),
            "the fake forge needs a Python 3 interpreter; `{interpreter}` does not run (set KORDLET_PYTHON to one that does)"
        );
        ForgeServer::start(dir, spec).expect("the forge starts")
    }

    /// A forge with a default branch and a source branch one commit ahead of it.
    fn forge(dir: &Path, mutate: impl FnOnce(&mut Value)) -> ForgeServer {
        let mut spec = basic_spec("owner/repo", "main", HEAD);
        {
            let repo = &mut spec["repos"]["owner/repo"];
            repo["branches"]["codex/kordlet/run-1"] = json!({"sha": SIDE, "protected": false});
            repo["commits"][SIDE] = json!({"parents": [HEAD], "tree": "3333333333333333333333333333333333333333"});
        }
        mutate(&mut spec);
        start(dir, &spec)
    }

    fn get(f: &ForgeServer, path: &str) -> GhOutput {
        f.api(&["--hostname", "github.com", path], None)
    }

    #[test]
    fn the_model_answers_repository_branch_and_comparison_reads() {
        let dir = tempfile::tempdir().expect("temp dir");
        let f = forge(dir.path(), |_| {});
        let repo = get(&f, "repos/owner/repo");
        assert_eq!((repo.code, repo.json()["default_branch"].clone()), (0, json!("main")));
        let mut branches = get(&f, "repos/owner/repo/branches?per_page=100&page=1")
            .json()
            .as_array()
            .cloned()
            .unwrap_or_default();
        branches.sort_by_key(|b| b["name"].as_str().unwrap_or_default().to_string());
        assert_eq!(
            branches,
            vec![
                json!({"name": "codex/kordlet/run-1", "protected": false}),
                json!({"name": "main", "protected": true})
            ]
        );
        let encoded = get(&f, "repos/owner/repo/branches/codex%2Fkordlet%2Frun-1").json();
        assert_eq!(encoded["commit"]["sha"], SIDE);
        assert_eq!(
            get(&f, "repos/owner/repo/branches/main/protection").code,
            1,
            "no protection is modelled"
        );
        let ahead = get(
            &f,
            &format!("repos/owner/repo/compare/{HEAD}...codex%2Fkordlet%2Frun-1"),
        )
        .json();
        assert_eq!(
            (
                ahead["status"].clone(),
                ahead["ahead_by"].clone(),
                ahead["behind_by"].clone()
            ),
            (json!("ahead"), json!(1), json!(0))
        );
        let behind = get(&f, &format!("repos/owner/repo/compare/{SIDE}...main")).json();
        assert_eq!(behind["status"], "behind");
        assert!(f.mutations().is_empty(), "reads never mutate");
    }

    #[test]
    fn errors_print_their_body_with_a_status_and_exit_nonzero_like_gh() {
        let dir = tempfile::tempdir().expect("temp dir");
        let f = forge(dir.path(), |_| {});
        let missing = get(&f, "repos/owner/repo/branches/absent");
        assert_eq!(missing.code, 1);
        assert_eq!(missing.json()["status"], "404");
        let unknown = get(&f, &format!("repos/owner/repo/compare/{HEAD}...{}", "9".repeat(40)));
        assert_eq!((unknown.code, unknown.json()["status"].clone()), (1, json!("404")));
        let other_repo = get(&f, "repos/other/repo");
        assert_eq!(other_repo.code, 1);
    }

    #[test]
    fn a_pull_request_is_created_refused_while_blocked_and_merged_into_a_merge_commit() {
        let dir = tempfile::tempdir().expect("temp dir");
        let f = forge(dir.path(), |_| {});
        let body =
            json!({"title": "Change", "body": "text", "head": "codex/kordlet/run-1", "base": "main"}).to_string();
        let created = f.api(
            &[
                "--hostname",
                "github.com",
                "--method",
                "POST",
                "--input",
                "-",
                "repos/owner/repo/pulls",
            ],
            Some(&body),
        );
        assert_eq!(created.code, 0);
        let number = created.json()["number"].clone();
        assert_eq!(number, 1);
        let again = f.api(
            &[
                "--hostname",
                "github.com",
                "--method",
                "POST",
                "--input",
                "-",
                "repos/owner/repo/pulls",
            ],
            Some(&body),
        );
        assert_eq!(
            again.code, 1,
            "a second open pull request for the same branches is refused"
        );
        let listed = get(
            &f,
            "repos/owner/repo/pulls?state=all&head=owner:codex/kordlet/run-1&base=main",
        )
        .json();
        assert_eq!(listed.as_array().map(Vec::len), Some(1));
        let merge = |sha: &str| {
            f.api(
                &[
                    "--hostname",
                    "github.com",
                    "--method",
                    "PUT",
                    "--input",
                    "-",
                    "repos/owner/repo/pulls/1/merge",
                ],
                Some(&json!({"sha": sha, "merge_method": "merge"}).to_string()),
            )
        };
        assert_eq!(
            merge(HEAD).code,
            1,
            "a merge names the head it expects, and 409 answers another one"
        );
        f.patch(&json!({"repos": {"owner/repo": {"pulls": [{"number": 1, "html_url": "https://github.com/owner/repo/pull/1", "state": "open", "merged": false,
            "draft": false, "mergeable": false, "mergeable_state": "blocked",
            "head": {"sha": SIDE, "ref": "codex/kordlet/run-1", "repo": {"full_name": "owner/repo"}}, "base": {"sha": HEAD, "ref": "main", "repo": {"full_name": "owner/repo"}}}]}}}))
            .expect("patch");
        assert_eq!(merge(SIDE).code, 1, "a blocked pull request is not mergeable");
        f.patch(&json!({"repos": {"owner/repo": {"pulls": [{"number": 1, "html_url": "https://github.com/owner/repo/pull/1", "state": "open", "merged": false,
            "draft": false, "mergeable": true, "mergeable_state": "clean",
            "head": {"sha": SIDE, "ref": "codex/kordlet/run-1", "repo": {"full_name": "owner/repo"}}, "base": {"sha": HEAD, "ref": "main", "repo": {"full_name": "owner/repo"}}}]}}}))
            .expect("patch");
        let merged = merge(SIDE);
        assert_eq!((merged.code, merged.json()["merged"].clone()), (0, json!(true)));
        let merge_commit = merged.json()["sha"].as_str().expect("merge sha").to_string();
        let row = get(&f, "repos/owner/repo/pulls/1").json();
        assert_eq!(
            (
                row["merged"].clone(),
                row["state"].clone(),
                row["merge_commit_sha"].clone()
            ),
            (json!(true), json!("closed"), json!(merge_commit))
        );
        assert_eq!(
            get(&f, "repos/owner/repo/branches/main").json()["commit"]["sha"],
            merge_commit.as_str()
        );
        let contained = get(&f, &format!("repos/owner/repo/compare/{SIDE}...main")).json();
        assert_eq!(
            (contained["status"].clone(), contained["behind_by"].clone()),
            (json!("ahead"), json!(0))
        );
        assert_eq!(
            get(&f, &format!("repos/owner/repo/git/commits/{merge_commit}")).json()["tree"]["sha"],
            "3333333333333333333333333333333333333333"
        );
        assert_eq!(
            f.mutations().len(),
            5,
            "two creations, three merge attempts and nothing else (the patches are control calls)"
        );
    }

    #[test]
    fn diverged_branches_are_compared_by_their_commit_graph() {
        let dir = tempfile::tempdir().expect("temp dir");
        let f = forge(dir.path(), |spec| {
            let repo = &mut spec["repos"]["owner/repo"];
            repo["branches"]["main"]["sha"] = json!("4444444444444444444444444444444444444444");
            repo["commits"]["4444444444444444444444444444444444444444"] =
                json!({"parents": [HEAD], "tree": "5555555555555555555555555555555555555555"});
        });
        let diverged = get(&f, &format!("repos/owner/repo/compare/{SIDE}...main")).json();
        assert_eq!(diverged["status"], "diverged");
        assert_eq!(
            (diverged["ahead_by"].clone(), diverged["behind_by"].clone()),
            (json!(1), json!(1))
        );
        assert_eq!(diverged["merge_base_commit"]["sha"], HEAD);
    }

    #[test]
    fn check_runs_statuses_and_actions_data_are_served_by_revision_and_id() {
        let dir = tempfile::tempdir().expect("temp dir");
        let check = json!({"id": 71, "name": "Engine tests", "head_sha": SIDE, "status": "completed", "conclusion": "failure",
            "details_url": "https://github.com/owner/repo/actions/runs/90/job/800"});
        let f = forge(dir.path(), |spec| {
            let repo = &mut spec["repos"]["owner/repo"];
            repo["checks"] = json!({SIDE: [check.clone()]});
            repo["statuses"] = json!({SIDE: {"state": "success", "statuses": [{"state": "success"}]}});
            repo["annotations"] = json!({"71": [{"message": "Process completed with exit code 1"}]});
            repo["workflow_runs"] =
                json!({"90": {"id": 90, "head_sha": SIDE, "status": "completed", "conclusion": "failure"}});
            repo["jobs"] = json!({"800": {"id": 800, "run_id": 90, "head_sha": SIDE, "status": "completed", "conclusion": "failure"}});
            repo["logs"] = json!({"800": "FAILED frame_fixture\nassertion failed: expected LF, got CRLF\n"});
        });
        let runs = get(
            &f,
            &format!("repos/owner/repo/commits/{SIDE}/check-runs?filter=latest&per_page=100&page=1"),
        )
        .json();
        assert_eq!(
            (runs["total_count"].clone(), runs["check_runs"][0]["id"].clone()),
            (json!(1), json!(71))
        );
        let status = get(
            &f,
            &format!("repos/owner/repo/commits/{SIDE}/status?per_page=100&page=1"),
        )
        .json();
        assert_eq!(
            (status["state"].clone(), status["total_count"].clone()),
            (json!("success"), json!(1))
        );
        assert_eq!(
            get(&f, "repos/owner/repo/check-runs/71").json()["conclusion"],
            "failure"
        );
        assert_eq!(
            get(&f, "repos/owner/repo/check-runs/71/annotations?per_page=20&page=1").json()[0]["message"],
            "Process completed with exit code 1"
        );
        assert_eq!(get(&f, "repos/owner/repo/actions/runs/90").json()["head_sha"], SIDE);
        assert_eq!(get(&f, "repos/owner/repo/actions/jobs/800").json()["run_id"], 90);
        let log = get(&f, "repos/owner/repo/actions/jobs/800/logs");
        assert_eq!(log.code, 0);
        assert!(
            log.stdout.starts_with("FAILED frame_fixture\n"),
            "a job log is plain text, not JSON: {}",
            log.stdout
        );
        assert_eq!(get(&f, "repos/owner/repo/actions/jobs/801/logs").code, 1);
    }

    #[test]
    fn scripted_answers_replace_the_model_in_order_and_the_last_one_repeats() {
        let dir = tempfile::tempdir().expect("temp dir");
        let script = json!([{"match": "GET /repos/owner/repo/pulls/7", "responses": [
            {"status": 200, "body": {"number": 7, "merged": false, "mergeable": null}},
            {"status": 200, "body": {"number": 7, "merged": true, "merge_commit_sha": "6666666666666666666666666666666666666666"}},
            {"status": 502, "body": {"message": "Bad gateway"}}]},
            {"match": "GET /repos/owner/repo/commits/*", "responses": [{"status": 500, "body": {"message": "outage"}}]}]);
        let f = forge(dir.path(), |spec| spec["script"] = script);
        let first = get(&f, "repos/owner/repo/pulls/7");
        assert_eq!((first.code, first.json()["merged"].clone()), (0, json!(false)));
        assert_eq!(get(&f, "repos/owner/repo/pulls/7").json()["merged"], true);
        for _ in 0..2 {
            let failed = get(&f, "repos/owner/repo/pulls/7");
            assert_eq!((failed.code, failed.json()["status"].clone()), (1, json!("502")));
        }
        assert_eq!(
            get(&f, &format!("repos/owner/repo/commits/{SIDE}/status")).json()["status"],
            "500"
        );
        let requests = f.requests();
        assert_eq!(requests.len(), 5);
        assert!(requests.iter().all(|r| r.scripted));
        assert_eq!(
            get(&f, "repos/owner/repo/pulls/1").code,
            1,
            "an unscripted route is still served by the model"
        );
        assert!(!f.requests().last().expect("logged").scripted);
    }

    // NEW-TARGET-BRANCH-01: a branch is created only where none exists, at a known commit, with the protection the
    // model gives new branches; a pass answer leaves a route to the model after its scripted first answers.
    #[test]
    fn a_branch_is_created_only_once_and_a_pass_answer_falls_through_to_the_model() {
        let dir = tempfile::tempdir().expect("temp dir");
        let script = json!([{"match": "GET /repos/owner/repo/branches/releases%2Fv1.8.0", "responses": [
            {"status": 503, "body": {"message": "outage"}}, {"pass": true}]}]);
        let f = forge(dir.path(), |spec| {
            spec["script"] = script;
            spec["repos"]["owner/repo"]["new_branch"] = json!({"protected": true});
        });
        let create = |name: &str, sha: &str| {
            f.api(
                &[
                    "--hostname",
                    "github.com",
                    "--method",
                    "POST",
                    "--input",
                    "-",
                    "repos/owner/repo/git/refs",
                ],
                Some(&json!({"ref": format!("refs/heads/{name}"), "sha": sha}).to_string()),
            )
        };
        let created = create("releases/v1.8.0", HEAD);
        assert_eq!(
            (created.code, created.json()["object"]["sha"].clone()),
            (0, json!(HEAD))
        );
        let again = create("releases/v1.8.0", SIDE);
        assert_eq!(
            (again.code, again.json()["status"].clone()),
            (1, json!("422")),
            "never moved"
        );
        let unknown = create("releases/v1.9.0", &"9".repeat(40));
        assert_eq!(unknown.json()["status"], "422", "only at a known commit");
        let path = "repos/owner/repo/branches/releases%2Fv1.8.0";
        assert_eq!(get(&f, path).json()["status"], "503", "scripted first");
        let read = get(&f, path).json();
        assert_eq!(
            (read["commit"]["sha"].clone(), read["protected"].clone()),
            (json!(HEAD), json!(true))
        );
        assert!(!f.requests().last().expect("logged").scripted);
    }

    #[test]
    fn the_log_records_bodies_and_the_shim_refuses_another_host_without_a_request() {
        let dir = tempfile::tempdir().expect("temp dir");
        let f = forge(dir.path(), |_| {});
        let body = json!({"title": "Change", "head": "codex/kordlet/run-1", "base": "main"});
        let created = f.api(
            &[
                "--hostname",
                "github.com",
                "--method",
                "POST",
                "--input",
                "-",
                "repos/owner/repo/pulls",
            ],
            Some(&body.to_string()),
        );
        assert_eq!(created.code, 0);
        let refused = f.api(&["--hostname", "ghe.example.com", "repos/owner/repo"], None);
        assert_eq!(refused.code, 2);
        let write = f.mutations();
        assert_eq!(write.len(), 1);
        assert_eq!(
            (write[0].method.as_str(), write[0].path.as_str(), write[0].status),
            ("POST", "/repos/owner/repo/pulls", 201)
        );
        assert_eq!(write[0].body["head"], "codex/kordlet/run-1");
        assert_eq!(f.requests().len(), 1, "the refused call never reached the forge");
        assert_eq!(f.state()["repos"]["owner/repo"]["pulls"][0]["number"], 1);
        let credential = Command::new(f.gh())
            .args(["auth", "git-credential", "get"])
            .stdin(Stdio::null())
            .output()
            .expect("runs");
        assert!(credential.status.success() && credential.stdout.is_empty());
    }

    #[test]
    fn a_patch_replaces_the_script_and_adds_repositories_the_forge_then_serves() {
        let dir = tempfile::tempdir().expect("temp dir");
        let first =
            json!([{"match": "GET /repos/owner/repo/pulls/7", "responses": [{"status": 200, "body": {"n": 1}}]}]);
        let f = start(dir.path(), &json!({"script": first}));
        assert_eq!(get(&f, "repos/owner/repo/pulls/7").json()["n"], 1);
        assert_eq!(
            get(&f, "repos/owner/repo").code,
            1,
            "a spec that began without `repos` serves no repository yet"
        );
        f.patch(
            &json!({"script": [{"match": "GET /repos/owner/repo/pulls/7", "responses": [
            {"status": 200, "body": {"n": 2}}, {"status": 200, "body": {"n": 3}}]}]}),
        )
        .expect("replace the script");
        let seen: Vec<Value> = (0..3)
            .map(|_| get(&f, "repos/owner/repo/pulls/7").json()["n"].clone())
            .collect();
        assert_eq!(
            seen,
            vec![json!(2), json!(3), json!(3)],
            "the new script answers from its first answer, the last one repeating"
        );
        f.patch(&json!({"script": [{"match": "GET /repos/owner/repo/pulls/7", "responses": [{"status": 200, "body": {"n": 4}}]}]}))
            .expect("replace again");
        assert_eq!(get(&f, "repos/owner/repo/pulls/7").json()["n"], 4);
        f.patch(&json!({"repos": {"owner/repo": {"default_branch": "trunk"}}, "script": null}))
            .expect("add a repository and drop the script");
        let repo = get(&f, "repos/owner/repo");
        assert_eq!((repo.code, repo.json()["default_branch"].clone()), (0, json!("trunk")));
        assert_eq!(
            get(&f, "repos/owner/repo/pulls/7").code,
            1,
            "with the script gone the model answers, and it has no such pull request"
        );
    }

    #[test]
    fn a_script_pattern_without_a_query_matches_any_query_and_one_with_a_query_matches_only_it() {
        let dir = tempfile::tempdir().expect("temp dir");
        let script = json!([
            {"match": "GET /repos/owner/repo/pulls?state=all*", "responses": [{"status": 200, "body": [{"number": 9}]}]},
            {"match": "GET /repos/owner/repo/branches", "responses": [{"status": 200, "body": [{"name": "scripted"}]}]}]);
        let f = forge(dir.path(), |spec| spec["script"] = script);
        let all = get(&f, "repos/owner/repo/pulls?state=all&head=owner:x&per_page=100&page=1");
        assert_eq!(
            all.json()[0]["number"],
            9,
            "the pattern's query is a prefix of this one"
        );
        let open = get(&f, "repos/owner/repo/pulls?state=open");
        assert_eq!(
            open.json(),
            json!([]),
            "another query string is not the scripted one, so the model answers"
        );
        let listed = get(&f, "repos/owner/repo/branches?per_page=100&page=1");
        assert_eq!(
            listed.json()[0]["name"],
            "scripted",
            "no `?` in the pattern: any query matches"
        );
        assert_eq!(get(&f, "repos/owner/repo/branches").json()[0]["name"], "scripted");
        let flags: Vec<bool> = f.requests().iter().map(|r| r.scripted).collect();
        assert_eq!(flags, vec![true, false, true, true]);
    }

    /// Runs git with the developer's configuration out of the way, plus `env`, and fails the test when it fails.
    fn git(at: &Path, args: &[&str], env: &[(String, String)]) -> String {
        let empty = at.join(".gitconfig-test");
        std::fs::write(&empty, "").expect("empty git configuration");
        let out = Command::new("git")
            .current_dir(at)
            .env("GIT_CONFIG_GLOBAL", &empty)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_TERMINAL_PROMPT", "0")
            .envs(env.iter().map(|(k, v)| (k.as_str(), v.as_str())))
            .args([
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.com",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .output()
            .expect("git runs");
        assert!(
            out.status.success(),
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    #[test]
    fn a_branch_pushed_to_the_bare_repository_can_be_opened_as_a_pull_request_and_merged() {
        use crate::fixture_repo::{FixtureRepo, RepoSpec};
        let dir = tempfile::tempdir().expect("temp dir");
        let repo = FixtureRepo::create(
            dir.path(),
            &RepoSpec {
                name: "demo".into(),
                branch: "main".into(),
                files: Default::default(),
                commits: vec![],
            },
        )
        .expect("a repository with a bare origin");
        let bare = repo.origin().to_path_buf();
        let base = repo.head().to_string();
        let spec = json!({"repos": {"owner/repo": {"default_branch": "main", "bare": bare.to_string_lossy(),
            "branches": {"main": {"protected": true}}, "pulls": []}}});
        let f = start(&dir.path().join("forge"), &spec);
        let checkout = repo.path();
        let main = get(&f, "repos/owner/repo/branches/main").json();
        assert_eq!(
            main["commit"]["sha"],
            base.as_str(),
            "the default branch head comes from the bare repository"
        );
        let create = || {
            f.api(
                &[
                    "--hostname",
                    "github.com",
                    "--method",
                    "POST",
                    "--input",
                    "-",
                    "repos/owner/repo/pulls",
                ],
                Some(&json!({"title": "Change", "head": "codex/kordlet/run-1", "base": "main"}).to_string()),
            )
        };
        assert_eq!(create().code, 1, "a branch nobody pushed cannot be opened");
        git(checkout, &["checkout", "-q", "-b", "codex/kordlet/run-1"], &[]);
        std::fs::write(checkout.join("change.txt"), "change\n").expect("file");
        git(checkout, &["add", "-A"], &[]);
        git(checkout, &["commit", "-q", "-m", "Change"], &[]);
        let head = git(checkout, &["rev-parse", "HEAD"], &[]);
        // The code under test pushes to the fixed host; the redirect sends that to the bare repository.
        git(
            checkout,
            &[
                "push",
                "-q",
                "https://github.com/owner/repo.git",
                "HEAD:refs/heads/codex/kordlet/run-1",
            ],
            &git_redirect_env(&[("owner/repo", bare.as_path())]),
        );
        assert_eq!(
            git(&bare, &["rev-parse", "codex/kordlet/run-1"], &[]),
            head,
            "the push reached the bare repository"
        );
        let created = create();
        assert_eq!(created.code, 0, "the pushed branch exists on the forge now");
        assert_eq!(created.json()["head"]["sha"], head.as_str());
        let ahead = get(&f, "repos/owner/repo/compare/main...codex%2Fkordlet%2Frun-1").json();
        assert_eq!(
            (ahead["status"].clone(), ahead["ahead_by"].clone()),
            (json!("ahead"), json!(1)),
            "the commit graph comes from the bare repository too"
        );
        let merged = f.api(
            &[
                "--hostname",
                "github.com",
                "--method",
                "PUT",
                "--input",
                "-",
                "repos/owner/repo/pulls/1/merge",
            ],
            Some(&json!({"sha": head, "merge_method": "merge"}).to_string()),
        );
        let merge_commit = merged.json()["sha"].as_str().expect("merge sha").to_string();
        assert_eq!(
            get(&f, "repos/owner/repo/branches/main").json()["commit"]["sha"],
            merge_commit.as_str(),
            "a merge the forge made stays when nothing was pushed since"
        );
        let mut files = std::collections::BTreeMap::new();
        files.insert("other.txt".to_string(), "x".to_string());
        let mut repo = repo;
        let moved = repo
            .advance_destination(None, &files, "Move")
            .expect("another contributor pushes");
        assert_eq!(
            get(&f, "repos/owner/repo/branches/main").json()["commit"]["sha"],
            moved.as_str(),
            "a later push to the branch is the forge's head again"
        );
    }

    #[test]
    fn the_gh_directory_goes_first_on_a_path_and_the_command_needs_no_executable_bit() {
        let dir = tempfile::tempdir().expect("temp dir");
        let f = forge(dir.path(), |_| {});
        let other = std::env::join_paths(["alpha", "beta"]).expect("a path");
        let joined = f.path_with_gh_first(Some(&other));
        let parts: Vec<PathBuf> = std::env::split_paths(&joined).collect();
        assert_eq!(parts[0], f.bin_dir());
        assert_eq!(parts[1..], [PathBuf::from("alpha"), PathBuf::from("beta")]);
        assert_eq!(f.gh().parent(), Some(f.bin_dir()));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(f.gh(), std::fs::Permissions::from_mode(0o644)).expect("drop the executable bit");
        }
        let repo = get(&f, "repos/owner/repo");
        assert_eq!(
            (repo.code, repo.json()["default_branch"].clone()),
            (0, json!("main")),
            "the shim runs through the interpreter, as it must on Windows"
        );
    }

    #[test]
    fn the_git_redirect_has_one_rewrite_per_repository() {
        let env = git_redirect_env(&[
            ("owner/one", Path::new("/bare/one")),
            ("owner/two", Path::new("/bare/two")),
        ]);
        let value = |key: &str| env.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str());
        assert_eq!(value("GIT_CONFIG_COUNT"), Some("2"));
        assert_eq!(value("GIT_CONFIG_KEY_1"), Some("url./bare/two.insteadOf"));
        assert_eq!(value("GIT_CONFIG_VALUE_0"), Some("https://github.com/owner/one.git"));
        assert_eq!(
            git_redirect_env(&[]),
            vec![("GIT_CONFIG_COUNT".to_string(), "0".to_string())]
        );
    }

    #[cfg(windows)]
    #[test]
    fn a_windows_launcher_sits_beside_the_gh_script() {
        let dir = tempfile::tempdir().expect("temp dir");
        let f = forge(dir.path(), |_| {});
        let launcher = std::fs::read_to_string(f.bin_dir().join("gh.cmd")).expect("a launcher");
        assert!(launcher.contains("%~dp0gh"), "{launcher}");
    }
}
