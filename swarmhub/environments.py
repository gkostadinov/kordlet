"""Named deployment environments (docs/environments.md).

Staging deploys automatically once verified work is merged. Production waits
for the owner's approval unless the owner asked for it directly in chat. Both
deploy the exact verified commit with enrolled commands and a revision-bound
health check; an unconfirmed outcome is reported, never replayed.
"""
from __future__ import annotations

import re

from .store import now, uid

KEYS = ("deploy_commands", "health_url", "health_commit_field", "deploy_worker")
ALIASES = {"staging": "staging", "stage": "staging", "stg": "staging", "production": "production", "prod": "production", "live": "production"}
_INTENT = re.compile(r"^\s*(please\s+)?(deploy|ship|release|push|roll\s*out|promote)\s+(it|this|that|these\s+changes|the\s+\w+)?\s*"
                     r"(to|on|onto|into)?\s*(?P<env>staging|stage|stg|production|prod|live)\b(\s+(now|please))?[\s.!?]*$", re.I)


def configured(project: dict) -> dict:
    value = project.get("environments")
    return value if isinstance(value, dict) else {}


def settings(project: dict, name: str | None) -> dict:
    """Deployment settings for one environment; None keeps the legacy project-level enrollment."""
    if not name:
        return {**{key: project.get(key) for key in KEYS}, "auto_deploy": project.get("auto_deploy")}
    env = configured(project).get(name)
    if not isinstance(env, dict):
        raise ValueError("Environment " + name + " is not enrolled for this project")
    return {**{key: env.get(key) for key in KEYS}, "auto_deploy": True}


def auto_environment(project: dict) -> str | None:
    names = [name for name, env in configured(project).items() if isinstance(env, dict) and env.get("auto") is True]
    return "staging" if "staging" in names else (names[0] if names else None)


def needs_approval(project: dict, name: str) -> bool:
    return configured(project).get(name, {}).get("approval", name == "production") is not False


def deploy_intent(text: str) -> str | None:
    match = _INTENT.match(text or "")
    return ALIASES[match.group("env").lower()] if match else None


def _message(c, run, text, **extra):
    msg = {"id": uid("msg"), "run_id": run["id"], "role": "assistant", "text": text, "created_at": now(), "status": "answered",
           "source": "controller_deploy", **extra}
    c.store.put("messages", msg)
    return msg


def block_reason(c, run, name) -> str | None:
    try:
        project = c.project(run["project"])
    except ValueError:
        return "This task's project is no longer enrolled"
    envs = configured(project)
    if name not in envs:
        return ("No " + name + " environment is enrolled for this project" +
                (" (enrolled: " + ", ".join(sorted(envs)) + ")" if envs else "; add `environments` to the project enrollment") + ".")
    values = settings(project, name)
    if not values["deploy_commands"] or not values["health_url"] or not values["health_commit_field"]:
        return "The " + name + " environment needs enrolled deploy commands and a revision-bound health check."
    if not run.get("verified_commit"):
        return "Only work that passed trusted tests and independent review can be deployed."
    if name == "production" and run.get("completion", {}).get("action") not in {"merge", "deploy"}:
        return "Production deploys require the verified change to be merged first."
    if any(j["stage"] == "deploy" and j["status"] in {"queued", "running"} for j in c.store.all("jobs", run["id"])):
        return "A deployment for this task is already in progress."
    return None


def start(c, run, name, *, actor) -> dict:
    """Queue a deploy of the exact verified commit; the caller holds the controller lock."""
    head = run["verified_commit"]
    job = c._job(run, "deploy", "Deploy the exact verified source to " + name + " using only enrolled commands, then verify the deployed revision and health.",
                 title="Deploy to " + name)
    job.update(environment=name, deploy_head=head)
    c.store.put("jobs", job)
    run["deployment"] = {"environment": name, "status": "queued", "job_id": job["id"], "head": head, "requested_by": actor, "requested_at": now()}
    c.store.put("runs", run)
    c.store.event("deploy.queued", {"job_id": job["id"], "environment": name, "head": head, "actor": actor}, run["id"])
    return job


def request(c, run, name, *, actor, owner) -> dict:
    """Handle "deploy to <env>": start now, or wait for the owner's approval for production."""
    reason = block_reason(c, run, name)
    if reason:
        return {"message": _message(c, run, "Can't deploy to " + name + ": " + reason, status="blocked")}
    project = c.project(run["project"])
    if owner or not needs_approval(project, name):
        job = start(c, run, name, actor=actor)
        return {"message": _message(c, run, f"Deploying `{run['verified_commit'][:12]}` to **{name}**. I'll report the health check here.", job_id=job["id"]),
                "job": c._public_job(job)}
    approval = {"id": uid("approval"), "environment": name, "head": run["verified_commit"], "status": "pending",
                "requested_by": actor, "created_at": now()}
    run.setdefault("approvals", []).append(approval)
    c.store.put("runs", run)
    c.store.event("approval.requested", {"approval_id": approval["id"], "environment": name, "head": approval["head"]}, run["id"])
    return {"message": _message(c, run, f"**{name.title()} deploy of `{approval['head'][:12]}` is waiting for your approval.**",
                                approval_id=approval["id"], status="awaiting_approval"), "approval": approval}


def decide(c, run_id, approval_id, body, *, actor) -> dict:
    decision = body.get("decision")
    if decision not in {"approve", "reject"}:
        raise ValueError("decision must be approve or reject")
    from .controller import Conflict
    with c.lock, c.store.transaction():
        run = c.store.get("runs", run_id)
        if not run:
            raise KeyError("Unknown run")
        approval = next((a for a in run.get("approvals", []) if a["id"] == approval_id), None)
        if not approval:
            raise KeyError("Unknown approval")
        if approval["status"] != "pending":
            return {"approval": approval, "run_id": run_id}
        if approval["head"] != run.get("verified_commit"):
            raise Conflict("The verified source changed since this approval was requested")
        result = {"approval": approval, "run_id": run_id}
        if decision == "reject":
            approval.update(status="rejected", decided_at=now(), decided_by=actor)
            c.store.put("runs", run)
            result["message"] = _message(c, run, approval["environment"].title() + " deploy declined. Nothing was deployed.")
        else:
            reason = block_reason(c, run, approval["environment"])
            if reason:
                raise Conflict(reason)
            approval.update(status="approved", decided_at=now(), decided_by=actor)
            c.store.put("runs", run)
            job = start(c, run, approval["environment"], actor=actor)
            result["job"] = c._public_job(job)
            result["message"] = _message(c, run, f"Approved. Deploying `{approval['head'][:12]}` to **{approval['environment']}**.", job_id=job["id"])
        c.store.event("approval." + approval["status"], {"approval_id": approval_id, "environment": approval["environment"]}, run_id)
        return result


def after_completion(c, run):
    """Verified work deploys to the project's automatic environment (normally staging) as soon as its task is Done."""
    try:
        name = auto_environment(c.project(run["project"]))
    except ValueError:
        return None
    if not name or block_reason(c, run, name):
        return None
    job = start(c, run, name, actor="kordlet")
    _message(c, run, f"Task done. Deploying `{run['verified_commit'][:12]}` to **{name}** automatically.", job_id=job["id"])
    return job


def finished(c, run, job):
    """A deploy job reported success; accept only exact revision-bound health evidence."""
    name = job["environment"]
    health = job["result"].get("data", {}).get("health", {})
    values = settings(c.project(run["project"]), name)
    ok = health.get("ok") is True and health.get("url") == values["health_url"] and health.get("revision") == job.get("deploy_head")
    record = {"environment": name, "head": job.get("deploy_head"), "job_id": job["id"], "status": "healthy" if ok else "unverified",
              "health": {key: health.get(key) for key in ("ok", "url", "revision", "status") if key in health}, "completed_at": now()}
    run.setdefault("deployments", []).append(record)
    run["deployment"] = {**run.get("deployment", {}), "status": record["status"], "completed_at": record["completed_at"]}
    c.store.put("runs", run)
    c.store.event("deploy." + record["status"], {"job_id": job["id"], "environment": name, "head": record["head"]}, run["id"])
    if not ok:
        _message(c, run, f"The {name} deploy command finished, but the health check did not confirm revision `{str(job.get('deploy_head'))[:12]}`. "
                         "Check the environment before deploying again.", status="blocked")
        return
    _message(c, run, f"**Live on {name}:** `{record['head'][:12]}` is deployed and healthy ({values['health_url']}).")
    project = c.project(run["project"])
    if name == auto_environment(project) and "production" in configured(project) and not block_reason(c, run, "production"):
        request(c, run, "production", actor="kordlet", owner=False)


def failed(c, run, job, *, lost=False):
    name = job["environment"]
    summary = "The worker disconnected during the deploy; its outcome is unknown." if lost else str(job.get("result", {}).get("summary") or "Deploy failed")[:1200]
    run.setdefault("deployments", []).append({"environment": name, "head": job.get("deploy_head"), "job_id": job["id"],
                                              "status": "unknown" if lost else "failed", "summary": summary, "completed_at": now()})
    run["deployment"] = {**run.get("deployment", {}), "status": "unknown" if lost else "failed", "completed_at": now()}
    c.store.put("runs", run)
    c.store.event("deploy.failed", {"job_id": job["id"], "environment": name, "lost": lost}, run["id"])
    _message(c, run, f"**Deploy to {name} did not complete.** {summary}\nNothing is retried automatically; check {name} before asking again.", status="blocked")
