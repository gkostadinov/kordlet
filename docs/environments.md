# Staging and production

A project can enroll named deployment environments. Once a task is Done, its
exact verified commit deploys to the automatic environment, normally staging.
When staging reports a healthy revision, the hub asks you to approve
production. Nothing reaches production without your tap or your own chat
request.

```json
{
  "environments": {
    "staging": {
      "auto": true,
      "deploy_commands": [["/opt/deploy/acme-web", "staging"]],
      "health_url": "https://staging.example.com/health",
      "health_commit_field": "revision",
      "deploy_worker": "ubuntu-worker"
    },
    "production": {
      "approval": true,
      "deploy_commands": [["/opt/deploy/acme-web", "production"]],
      "health_url": "https://example.com/health",
      "health_commit_field": "revision",
      "deploy_worker": "ubuntu-worker"
    }
  }
}
```

Enroll the same `environments` block in the controller's project and in the
deploying worker's local project enrollment. The worker runs only commands that
match both. `approval` defaults to `true` for `production` and `false` for any
other environment.

## Asking for a deploy

Type it in the task's chat: "deploy to staging", "ship it to prod",
"promote to production". What happens depends on who asks:

| Caller | staging | production |
| --- | --- | --- |
| Owner (browser) | deploys now | deploys now; the request is the approval |
| Brain with `runs:deploy` (Claude/Codex app via MCP) | deploys now | waits for owner approval |
| Anyone else | refused | refused |

Approvals appear in the task and in **Needs you** on Home. Approve or decline
with `POST /api/v1/runs/<id>/approvals/<approval_id>` `{"decision": "approve" | "reject"}`.
An approval is bound to the verified commit it was requested for; it cannot
deploy a different source.

## Guarantees

- Only work that passed trusted tests and independent review deploys. Production
  also requires the change to be merged.
- Each deploy records `{environment, head, status, health}` in `run.deployments`
  and reports in the chat. A failed or unconfirmed deploy is reported and never
  retried automatically. Ask again once the environment is checked.
- A task stays Done while it deploys; deploy results don't reopen it.
