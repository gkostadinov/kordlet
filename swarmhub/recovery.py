"""Pure recovery decisions; this module never queues work or changes authority.

The caller persists an APPLIED decision atomically with its job transition and
passes those JSON records back as ``history``. Deferred waits may also be saved,
but never consume attempts and are always reconsidered. ``execution_identity``
must identify a particular lease/source attempt, not an HTTP poll or heartbeat.

Candidates are controller-attested eligible/healthy facts, not model output.
Checkpoints require a controller-verified bundle (or an unchanged pinned base),
bound to this run, project, cycle and exact source head. Verification remains
the caller's responsibility: a pure policy cannot read or verify artifact bytes.
"""
from __future__ import annotations

from copy import deepcopy
from datetime import datetime
import hashlib
import json
import math
import re


DEFAULT_POLICY = {
    "max_infrastructure_retries": 8, "max_code_repairs": 6, "max_replans": 1, "max_integrity_retries": 2,
    "max_identical_failures": 3, "max_elapsed_s": 72 * 3600, "max_cost_usd": 25,
    "max_wait_s": 300, "retry_after_s": 15,
    "allowed_harnesses": ["codex", "claude"], "failover_harnesses": ["codex", "claude"],
}
# Review often finds new, narrower problems each round (2026-10-29: 3, then 2, then 1 finding), so repairs
# get several rounds; a repair that changes nothing still stops early. No project or owner goes past this.
REPAIR_CYCLE_CEILING = 10
_STAGES = {"plan", "implement", "test", "review", "answer", "merge", "deploy"}
_APPLIED = {"retry", "failover", "repair", "replan"}
_INFRA = {"authentication", "quota", "model", "network", "runtime", "sandbox", "dependency", "context", "lease"}
_INTEGRITY = {"checksum_mismatch", "source_mismatch", "signature_mismatch", "reference_mismatch",
              "artifact_missing", "artifact_invalid", "dependency_lock_changed", "readonly_modified",
              "evidence_modified_source", "tests_modified_source", "invalid_worker_evidence", "identity_mismatch", "invalid_context"}
# Integrity stops that a fresh attempt, preferably elsewhere, can clear. Source,
# reference, signature and identity mismatches still stop: they may mean tampering.
_RETRYABLE_INTEGRITY = {"artifact_invalid", "artifact_missing", "checksum_mismatch", "readonly_modified",
                        "evidence_modified_source", "evidence_unverified", "integrity_failure"}
_AUTHORITY = {"scope_denied", "permission_denied", "dependency_not_authorized", "dependency_scope",
              "dependency_hooks_policy", "dependency_requirements_policy", "dependency_manager_unpinned",
              "dependency_lock_missing", "dependency_manifest_invalid", "dependency_manifest_limit"}
_TRANSPORT = {"transport", "transport_unavailable", "fetch_unavailable", "controller_unavailable", "timeout", "network"}
_INFRA_REASONS = _INFRA | _TRANSPORT | {"evidence_transport", "lease_expired", "worker_unavailable", "process_start_failed",
    "incomplete_agent_stream", "completed_cleanup_failed", "agent_failed", "disk_full", "dependency_tool_missing", "dependency_timeout",
    "dependency_install_failed", "dependency_install_incomplete", "reader_unavailable", "context_missing", "unclassified_executor_failure", "answer_generation_failed", "review_verdict_unreadable"}
_PROVIDER_CODES = {"model_not_found", "invalid_request_error", "authentication_error", "permission_error",
                   "rate_limit_error", "overloaded_error", "api_error", "server_error"}


def _code(value, default="unknown"):
    return value if isinstance(value, str) and re.fullmatch(r"[a-zA-Z0-9_.:-]{1,96}", value) else default


def _head(value):
    return value if isinstance(value, str) and re.fullmatch(r"[a-f0-9]{40}", value) else None


def _identity(value):
    return isinstance(value, str) and re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9_.-]{0,95}", value) is not None


def _number(value, name):
    if isinstance(value, bool) or not isinstance(value, (int, float)) or not math.isfinite(value) or value < 0:
        raise ValueError("Invalid recovery " + name)
    return value


def _digest(value):
    return hashlib.sha256(json.dumps(value, sort_keys=True, separators=(",", ":")).encode()).hexdigest()


def classify_failure(job):
    """Classify normalized receipts without storing messages, paths or prompts."""
    result = job.get("result", {})
    if not isinstance(result, dict):
        raise ValueError("Recovery requires a normalized result object")
    data = result.get("data", {}) if isinstance(result.get("data"), dict) else {}
    failure = data.get("failure", {}) if isinstance(data.get("failure"), dict) else {}
    category = _code(failure.get("category"))
    reason = _code(failure.get("reason", result.get("error")))
    stage = job.get("stage")
    if result.get("ok") is True:
        category, reason = "success", "stage_succeeded"
    elif reason in {"cancelled", "dependency_cancelled"} and job.get("status") == "failed":
        # The worker stopped or its lease ran out. An owner's cancel leaves the step cancelled, not failed.
        category, reason = (("authority", "publication_reconciliation_required") if stage in {"merge", "deploy"}
                            else ("infrastructure", "worker_unavailable"))
    elif reason in {"cancelled", "dependency_cancelled"}:
        category, reason = "cancelled", "operator_cancelled"
    elif stage in {"implement", "test"} and (reason == "dependency_merge_conflict"
            or str(result.get("summary", "")).startswith("Dependency merge conflict")):
        # Parallel steps changed the same lines. Workers before 2026-10-29 reported this as authority_required.
        category, reason = "code", "dependency_merge_conflict"
    elif stage in {"merge", "deploy"}:
        category, reason = "authority", "publication_reconciliation_required"
    elif reason in _INTEGRITY or category == "integrity" or str(result.get("summary", "")).startswith("Invalid worker evidence:"):
        category = "integrity"
    elif reason in _AUTHORITY or category in {"authority", "configuration", "policy"} or job.get("dispatch_blocked"):
        category = "authority"
    elif category == "evidence":
        # An ambiguous verification error must not be treated as a network retry.
        category = "infrastructure" if reason in _TRANSPORT else "integrity"
        reason = "evidence_transport" if category == "infrastructure" else "evidence_unverified"
    elif category in _INFRA:
        category, reason = "infrastructure", reason if reason != "unknown" else _code(failure.get("category"))
    elif reason in {"lease_expired", "worker_unavailable", "process_start_failed", "incomplete_agent_stream", "completed_cleanup_failed", "timeout", "agent_failed",
                    "review_verdict_unreadable"}:
        category = "infrastructure"
    elif category == "unknown" and reason not in {"unknown", "command_failed", "invalid_plan"}:
        category, reason = "infrastructure", "unclassified_executor_failure"
    elif category in {"code", "test", "review", "plan"} or stage in {"test", "review"} or reason == "invalid_plan":
        category = "code"
        reason = "invalid_plan" if stage == "plan" else "code_findings"
    else:
        category, reason = "infrastructure", "unclassified_executor_failure"
    # Questions, including imported history, never acquire coding authority.
    if stage == "answer" and category == "code":
        category, reason = "infrastructure", "answer_generation_failed"
    failure_kind = _code(failure.get("category"))
    if failure_kind not in _INFRA | {"evidence", "integrity", "authority", "configuration", "policy", "code", "test", "review", "plan"}:
        failure_kind = "unknown"
    if category == "infrastructure" and reason not in _INFRA_REASONS:
        reason = failure_kind if failure_kind in _INFRA else "unclassified_executor_failure"
    elif category == "integrity" and reason not in _INTEGRITY | {"evidence_unverified"}:
        reason = "integrity_failure"
    elif category == "authority" and reason not in _AUTHORITY | {"publication_reconciliation_required"}:
        reason = "authority_required"
    codes = [record.get("returncode") for record in data.get("commands", [])[:30]
             if isinstance(record, dict) and isinstance(record.get("returncode"), int)] if isinstance(data.get("commands"), list) else []
    provider_code = _code(failure.get("provider_code"))
    signature = {"category": category, "reason": reason, "stage": stage,
                 "failure_kind": failure_kind,
                 "provider_code": provider_code if provider_code in _PROVIDER_CODES else "unknown", "exit_codes": codes}
    return {**signature, "fingerprint": _digest(signature)}


def billed_cost(usage):
    """Pay-per-use spend of one attempt, or None when the provider reported no cost.

    Claude reports an API-price estimate even on a subscription login, which bills nothing
    per token (2026-10-29: a $25 limit stopped a task on such estimates alone). Workers
    report real spend as billed_cost_usd; an estimate without it counts as nothing spent.
    """
    if not isinstance(usage, dict):
        return None
    if "billed_cost_usd" in usage:
        return usage["billed_cost_usd"]
    return 0 if "total_cost_usd" in usage else None


def _policy(values):
    values = values or {}
    if not isinstance(values, dict) or not set(values) <= DEFAULT_POLICY.keys():
        raise ValueError("Unknown recovery policy field")
    policy = {**deepcopy(DEFAULT_POLICY), **deepcopy(values)}
    for key in ("max_infrastructure_retries", "max_code_repairs", "max_replans", "max_integrity_retries", "max_identical_failures"):
        if not isinstance(policy[key], int) or isinstance(policy[key], bool) or not 0 <= policy[key] <= 100:
            raise ValueError("Invalid recovery retry bound")
    for key in ("max_elapsed_s", "max_cost_usd", "max_wait_s", "retry_after_s"):
        _number(policy[key], key)
    for key in ("allowed_harnesses", "failover_harnesses"):
        if not isinstance(policy[key], list) or not set(policy[key]) <= {"codex", "claude"}:
            raise ValueError("Invalid recovery harness policy")
    return policy


def _source_head(job):
    data = job.get("result", {}).get("data", {})
    git = data.get("git", {}) if isinstance(data, dict) else {}
    return _head(job.get("source_head")) or _head(git.get("head") if isinstance(git, dict) else None)


def _checkpoint(run, job, checkpoints, source_head):
    base = _head(run.get("base_commit"))
    matches = []
    for point in checkpoints:
        if (not isinstance(point, dict) or point.get("verified") is not True or point.get("run_id") != run["id"]
                or point.get("project") != job["project"] or point.get("cycle") != job.get("cycle", 0)
                or point.get("base_commit") != base or point.get("head") != source_head
                or not _identity(point.get("job_id")) or not base or not source_head):
            continue
        if job["stage"] == "review" and (point.get("stage") != "test" or point.get("succeeded") is not True):
            continue
        if job["stage"] == "test" and (point.get("stage") != "test" or point.get("job_id") != job["id"]):
            continue
        if job["stage"] == "implement" and point.get("stage") != "implement":
            continue
        bundle = point.get("bundle")
        if source_head != base:
            if (not isinstance(bundle, dict) or not _identity(bundle.get("id"))
                    or not isinstance(bundle.get("sha256"), str) or not re.fullmatch(r"[a-f0-9]{64}", bundle["sha256"])
                    or bundle.get("base_commit") != base or bundle.get("head") != source_head):
                continue
        safe = {key: point[key] for key in ("job_id", "stage", "cycle", "base_commit", "head") if key in point}
        if source_head != base:
            safe["bundle"] = {key: bundle[key] for key in ("id", "sha256", "base_commit", "head")}
        matches.append(safe)
    # Multiple different checkpoints for one source receipt require reconciliation.
    unique = {_digest(point): point for point in matches}
    return next(iter(unique.values())) if len(unique) == 1 else None


def _candidates(run, job, candidates, policy, stage):
    requirements = job.get("requirements", {})
    eligible = []
    for candidate in candidates:
        if (not isinstance(candidate, dict) or candidate.get("eligible") is not True or candidate.get("healthy") is not True
                or candidate.get("project") != job["project"] or stage not in candidate.get("stages", [])
                or not _identity(candidate.get("worker_id"))):
            continue
        harness = candidate.get("harness")
        if stage != "test" and (harness not in policy["allowed_harnesses"] or harness not in {"codex", "claude"}):
            continue
        if stage == "test" and harness is not None:
            continue
        if requirements.get("worker_id") and candidate["worker_id"] != requirements["worker_id"]:
            continue
        if requirements.get("machines") and candidate.get("machine") not in requirements["machines"]:
            continue
        if not set(requirements.get("capabilities", [])) <= set(candidate.get("capabilities", [])):
            continue
        eligible.append(candidate)
    return sorted(eligible, key=lambda item: (item.get("busy") is True,
        item["worker_id"] == job.get("worker_id"), item.get("harness") == job.get("harness"),
        item["worker_id"], item.get("harness") or ""))


def decide_recovery(run, job, *, now, history=(), candidates=(), checkpoints=(), policy=None):
    """Return one JSON decision from trusted facts; inputs are never mutated.

    Each applied history entry is this decision plus ``applied: true``. A wait
    uses ``applied: false`` and can be reevaluated with new fleet/transport facts.
    Costs are observed provider costs only; missing costs remain explicitly unknown.
    Execution identities are public job/attempt identifiers, never lease tokens.
    """
    now = _number(now, "time")
    limits = _policy(policy)
    if (not isinstance(run, dict) or not isinstance(job, dict) or job.get("run_id") != run.get("id")
            or job.get("project") != run.get("project") or job.get("stage") not in _STAGES
            or not all(_identity(value) for value in (run.get("id"), job.get("id"), job.get("project")))):
        raise ValueError("Recovery job is outside its run")
    if len(history) > 4096 or len(candidates) > 512 or len(checkpoints) > 512:
        raise ValueError("Recovery facts exceed bounds")
    classification = classify_failure(job)
    head = _source_head(job)
    execution = job.get("execution_identity") or str(job.get("id")) + ":" + str(job.get("attempt", 0))
    if not isinstance(execution, str) or not re.fullmatch(r"[A-Za-z0-9_.:-]{1,256}", execution):
        raise ValueError("Invalid recovery execution identity")
    failure_id = _digest({"run": run["id"], "job": job["id"], "execution": execution})
    relevant = [entry for entry in history if isinstance(entry, dict) and entry.get("run_id") == run["id"]]
    answer = job["stage"] == "answer"
    if answer:
        relevant = [entry for entry in relevant if entry.get("job_id") == job["id"]]
    applied = list({entry.get("failure_id"): entry for entry in relevant
                    if entry.get("applied") is True and entry.get("action") in _APPLIED}.values())
    counts = {budget: sum(entry.get("budget") == budget for entry in applied) for budget in ("infrastructure", "code", "replan")}
    # Existing repair cycles are a floor, never reset by introducing this policy.
    if not answer:
        counts["code"] = max(counts["code"], _number(run.get("cycle", 0), "cycle"))
    created = job.get("created_at", now) if answer else run.get("created_at", now)
    if isinstance(created, str):
        created = datetime.fromisoformat(created.replace("Z", "+00:00")).timestamp()
    # An owner retry restarts the clock: the owner chose to continue this task.
    clock = run.get("recovery_clock_at")
    if not answer and isinstance(clock, (int, float)) and not isinstance(clock, bool):
        created = max(_number(created, "creation time"), clock)
    elapsed = max(0, now - _number(created, "creation time"))
    observed_cost = job.get("observed_cost_usd") if answer else run.get("observed_cost_usd")
    owner = job if answer else run
    cost_complete = observed_cost is not None and owner.get("observed_cost_complete", True) is True
    usage = job.get("result", {}).get("usage", {})
    attempt_cost = billed_cost(usage)
    if attempt_cost is not None:
        attempt_cost = _number(attempt_cost, "attempt cost")
    if observed_cost is not None:
        observed_cost = _number(observed_cost, "observed cost")
    else:
        costs = {entry.get("failure_id"): _number(entry["attempt_cost_usd"], "recorded attempt cost")
                 for entry in relevant if entry.get("attempt_cost_usd") is not None}
        if attempt_cost is not None:
            costs[failure_id] = attempt_cost
        observed_cost = sum(costs.values()) if costs else None
    decision = {"version": 1, "run_id": run["id"], "job_id": job["id"], "execution_identity": execution,
                "failure_id": failure_id, "fingerprint": classification["fingerprint"], "source_head": head,
                "category": classification["category"], "action": "stop", "reason": classification["reason"],
                "budget": None, "applied": False, "at": now,
                "attempt_cost_usd": attempt_cost,
                "origin": {"worker_id": job.get("worker_id") if _identity(job.get("worker_id")) else None,
                           "harness": job.get("harness") if job.get("harness") in {"codex", "claude"} else None},
                "evidence": {"stage": job["stage"], "counts": counts, "elapsed_s": elapsed,
                             "observed_cost_usd": observed_cost, "cost_known": observed_cost is not None,
                             "cost_complete": cost_complete}}
    def finish(action, reason, budget=None, **extra):
        return {**decision, "action": action, "reason": reason, "budget": budget, **extra}
    def defer(reason, exhausted):
        waits = [entry.get("at", now) for entry in relevant if entry.get("failure_id") == failure_id and entry.get("action") == "wait"]
        first_wait = min([now, *[_number(value, "wait time") for value in waits]])
        if now - first_wait >= limits["max_wait_s"]:
            return finish("stop", exhausted)
        return finish("wait", reason, retry_after_s=limits["retry_after_s"])
    if any(entry.get("failure_id") == failure_id for entry in applied):
        return finish("none", "failure_already_handled")
    if classification["category"] in {"success", "cancelled"} or run.get("status") == "cancelled":
        return finish("none", classification["reason"])
    if job.get("status") not in {"failed", "blocked", "lost"}:
        return finish("none", "stage_not_failed")
    if job["stage"] != "answer" and (run.get("status") == "completed" or job.get("cycle", 0) != run.get("cycle", 0)):
        return finish("none", "workflow_failure_superseded")
    if job["stage"] != "answer" and (run.get("history_only") or run.get("kind") == "session_history"):
        return finish("stop", "history_execution_not_authorized")
    if classification["category"] == "authority":
        return decision
    if classification["category"] == "integrity" and (classification["reason"] not in _RETRYABLE_INTEGRITY
            or sum(entry.get("category") == "integrity" for entry in applied) >= limits["max_integrity_retries"]):
        return decision
    if job["stage"] != "answer" and run.get("publication_attempted"):
        return finish("stop", "publication_reconciliation_required")
    if elapsed >= limits["max_elapsed_s"]:
        return finish("stop", "elapsed_budget_exhausted")
    if observed_cost is not None and observed_cost >= limits["max_cost_usd"]:
        return finish("stop", "cost_budget_exhausted")
    identical = [entry for entry in applied if entry.get("fingerprint") == classification["fingerprint"] and entry.get("source_head") == head]
    if len(identical) >= limits["max_identical_failures"] and classification["category"] == "code":
        return finish("stop", "no_source_or_failure_progress")
    category = classification["category"]
    if category == "code":
        manual = run.get("autopilot") is False or run.get("execution_mode") == "lane" and run.get("autopilot") is not True
        if manual:
            return finish("stop", "manual_lane_code_action_required")
        if job["stage"] == "plan":
            if run.get("implementation_started"):
                return finish("stop", "replan_requires_source_reconciliation")
            if counts["replan"] >= limits["max_replans"]:
                return finish("stop", "replan_budget_exhausted")
            action, budget, stage, checkpoint = "replan", "replan", "plan", None
        else:
            if counts["code"] >= limits["max_code_repairs"]:
                return finish("stop", "code_repair_budget_exhausted")
            if classification["reason"] == "dependency_merge_conflict":
                # No combined source exists yet: Test gets a new step that merges the steps and resolves the
                # conflict; an implementation step that left it unresolved runs again.
                action, budget, stage, checkpoint = "repair" if job["stage"] == "test" else "retry", "code", "implement", None
            else:
                checkpoint = _checkpoint(run, job, checkpoints, head)
                if checkpoint is None:
                    return finish("stop", "verified_exact_checkpoint_required")
                action, budget, stage = "repair", "code", "implement"
    else:
        if counts["infrastructure"] >= limits["max_infrastructure_retries"]:
            return finish("stop", "infrastructure_budget_exhausted")
        if classification["reason"] == "lease_expired" and (
                job.get("lease_fenced") is not True or job["stage"] == "implement" and job.get("outcome_reconciled") is not True):
            return defer("lease_reconciliation_required", "lease_reconciliation_wait_budget_exhausted")
        if (job["stage"] == "implement" and classification["reason"] in {"timeout", "completed_cleanup_failed"}
                and job.get("outcome_reconciled") is not True):
            return defer("source_outcome_reconciliation_required", "source_reconciliation_wait_budget_exhausted")
        action, budget, stage, checkpoint = "retry", "infrastructure", job["stage"], None
    pool = _candidates(run, job, candidates, limits, stage)
    if category in {"infrastructure", "integrity"}:
        current = (job.get("worker_id"), job.get("harness"))
        current_harness = job.get("harness")
        pool = [candidate for candidate in pool if candidate.get("harness") == current_harness
                or candidate.get("harness") in limits["failover_harnesses"]]
        # A known bad account/runtime must not be selected again unchanged.
        if (classification["failure_kind"] in {"authentication", "quota", "model", "sandbox", "runtime"}
                or classification["reason"] == "dependency_tool_missing"):
            pool = [candidate for candidate in pool if (candidate["worker_id"], candidate.get("harness")) != current]
        tried = {(entry.get(key, {}).get("worker_id"), entry.get(key, {}).get("harness"))
                 for entry in identical for key in ("origin", "target") if isinstance(entry.get(key), dict)}
        tried.add(current)
        pool.sort(key=lambda item: (item.get("busy") is True,
            (item["worker_id"], item.get("harness")) in tried,
            item["worker_id"] == job.get("worker_id"), item.get("harness") == job.get("harness"),
            item["worker_id"], item.get("harness") or ""))
    if not pool or pool[0].get("busy") is True:
        return defer("eligible_worker_busy" if pool else "eligible_worker_unavailable", "eligible_worker_wait_budget_exhausted")
    chosen = pool[0]
    if (category in {"infrastructure", "integrity"} and len(identical) >= limits["max_identical_failures"]
            and (chosen["worker_id"], chosen.get("harness")) in tried):
        return finish("stop", "no_worker_or_failure_progress")
    target = {"worker_id": chosen["worker_id"], "harness": chosen.get("harness"), "stage": stage}
    if action == "retry" and (chosen["worker_id"], chosen.get("harness")) != (job.get("worker_id"), job.get("harness")):
        action = "failover"
    extra = {"target": target}
    if checkpoint is not None:
        extra["checkpoint"] = checkpoint
    return finish(action, "bounded_" + action, budget, **extra)
