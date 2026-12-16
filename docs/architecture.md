# Architecture and execution boundaries

The starting point is a task card. Browser, mobile, external Codex/Claude brain and other authorized integrations submit one idempotent request. The board and conversation are durable views of the same work. Moving a card requests a stage rather than merely changing its label.

```mermaid
flowchart TD
    Input[Idea from browser, phone, chat or API] --> Card[Durable Kanban card and conversation]
    Card --> Mode{Card mode}
    Mode -->|Auto| Plan[Plan: Codex or Claude brain]
    Mode -->|Manual| Lane[User requests the next eligible lane]
    Lane --> Plan
    Plan --> Graph[Validated task graph]
    Graph --> Router[Swappable Jev or Laya router]
    Router --> Codex[Codex workers: local or remote]
    Router --> Claude[Claude workers: local or remote]
    Codex --> Source[Isolated source checkpoints and bundles]
    Claude --> Source
    Source --> Tests[Trusted tests on combined source]
    Tests --> Review[Independent review of exact tested commit]
    Review --> Outcome{Trusted project completion policy}
    Outcome -->|Verify only| Done[Done with retained evidence]
    Outcome -->|Merge| Merge[Protected PR into selected real branch]
    Outcome -->|Deploy| MergeDeploy[Merge verified source]
    Merge --> Done
    MergeDeploy --> Deploy[Enrolled deploy command and revision health check]
    Deploy --> Done
    Done --> Chat[Summary, evidence and follow-up in the same conversation]
```

Manual stops after each successful stage. The next lane unlocks only after its prerequisites. Auto runs the same stages without waiting for manual moves. Switching mode during active work affects what happens next. Missing publication gates stay visible in Review and never silently select a weaker outcome.

The ingress API receives a human request, enrolled project identifier and optional brain harness. It records an idempotent run and the original request before creating work. The browser, CLI and future integrations all use this API.

The planner runs as a dedicated Codex or Claude session on an enrolled worker. Its proposed graph is validated for size, known dependencies, acyclicity and allowed harnesses. The controller schedules only jobs whose dependencies succeeded, only to fresh workers that advertise the project/harness and have capacity. A typed router ranks this eligible set; it cannot enroll workers, bypass reservations or authorize deployment.

Implementation runs in per-job Git worktrees. Workers return immutable commit/bundle evidence. Dependent jobs import their ancestor bundles; parallel results combine for testing. Merge conflicts are never resolved silently: an agent step resolves them and Test runs again. By default one implementation step does a card's whole plan and its agent runs its own subagents; `parallel_steps` keeps planned steps separate. Review and deployment must use the exact tested commit. Multi-machine workers need the same enrolled repository base commit. Local worker secrets and ignored files never enter bundles intentionally; repository secret hygiene remains required.

Trusted tests execute outside the model tool loop. Exit-code evidence must match the configured command list. Independent review returns a validated approval decision. Failed tests/review create bounded repairs; exhausted attempts stop the run. Deployment runs only configured commands on an authorized worker and reports its configured health check. Health is a point-in-time observation; long-term service monitoring is a separate integration.

Worker claims carry scoped lease tokens. Heartbeats renew ownership; completion/events/artifacts must prove that ownership. Losing the lease blocks uncertain work rather than repeating it. Deployments are never automatically replayed after an unknown outcome. Pause stops new claims; cancellation tells active workers to terminate owned process groups. Uncooperative detached processes need operator reconciliation.

The controller's journal, conversation evidence and artifacts stay private on local disk. An optional agent hub is bridged through its supported CLI, preserving claims and canonical resource locks. Private transcript collection is separate and is never exported into the operational feed. Native shared-PC admission remains a separate required worker precondition for heavy workloads; a hub lock is insufficient.

The controller keeps its state in its private data directory: the journal, transcripts and memory. Workers retain machine-specific paths, authentication and resource adapters. `kordlet admin backup` writes an online backup of the journal, the transcripts and the content store that preserves run IDs and conversations; the secret files `kordlet.toml` names are not part of it. Future ingress adapters can submit via the same idempotent API without changing the orchestration loop.
