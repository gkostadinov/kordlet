# Owner-requested source repair

`POST /api/v1/runs/{run_id}/repair` starts one new implementation cycle to address an executed, failed test or review. This requires the controller owner's authenticated session or admin credential. Worker credentials and scoped external brains cannot request it.

```json
{
  "job_id": "job-failed-review",
  "idempotency_key": "repair-this-finding-once",
  "instructions": "Follow the repository design system and fix the recorded findings without weakening checks."
}
```

`instructions` is optional and limited to 12,000 characters. Reuse the same key and body after a lost response. The response includes `run_id`, the new `job_id`, `new_cycle`, and snapshots of `run` and `job`.

The failed stage must belong to the run's current cycle, with successful implementation prerequisites and a complete test source checkpoint. A failed review uses the exact successful test on which it depended. Changed source requires the stored test bundle, bound to that run and test job, with a matching SHA-256 checksum. An unchanged checkpoint can use its original pinned base commit. Missing or damaged evidence is rejected before work is queued.

The new job retains the original human request, base commit, frozen source context, merge destination, card and automatic/manual mode. Explicit card assignment controls its harness and worker pin. Otherwise the enrolled repair harness or run brain is used. Repository `AGENTS.md` and `DESIGN_SYSTEM.md` remain applicable. Old jobs, failure receipts and artifacts remain unchanged; pending read-only questions are preserved.

This action can continue after the automatic repair budget is exhausted. It permits at most three owner-requested repair cycles in one repair lineage and never advances the total cycle number past five. It does not reset the automatic budget. The normal trusted tests and independent review run after implementation, following the existing automatic/manual lane behavior.

Active workflow jobs, older-cycle failures, imported conversation history, and runs that attempted a merge or deployment cannot use this endpoint. Publication outcomes require separate reconciliation. The repair prompt forbids merge, push, deployment, bypassing independent review and weakening checks; it creates no publication job.

Use `/retry` to repeat a failed execution of the same stage and checkpoint. Use `/repair` when the source itself needs a new implementation cycle to address failed test or review evidence.
