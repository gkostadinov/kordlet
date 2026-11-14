# Implementation contract (v1)

> This is the contract of v1, the Python package `swarmhub`. The Rust controller (v2) serves this `/api/v1` unchanged
> through its compatibility facade while the compatibility window is open. v2's own contract is `/api/v2`, described
> in [`docs/v2/api.md`](docs/v2/api.md) and [`docs/v2/openapi.json`](docs/v2/openapi.json).

Package `swarmhub`, Python >=3.10, standard library. Each module can be imported independently.
JSON API `/api/v1`, Bearer token; browser stores token in sessionStorage. All GET responses `no-store`.

Controller routes:
- GET /health -> {ok,version}; GET /api/v1/snapshot -> {runs,workers,projects,paused}
- POST /api/v1/runs {project,idea,idempotency_key,source?} -> run; GET /api/v1/runs/<id> -> run with jobs/events/messages
- POST /api/v1/runs/<id>/messages {text} -> {message,job?}; commands status/summary/details return persisted evidence; other questions create read-only answer job.
- POST /api/v1/runs/<id>/cancel {}; POST /api/v1/control {paused:bool}
- GET /api/v1/events?after=N&run_id=ID -> {events:[{id,run_id,kind,data,created_at}]}
- POST /api/v1/workers/register {id,machine,harnesses:[codex,claude],projects:[id],capacity:1} -> {worker}
- POST /api/v1/workers/<id>/heartbeat {job_id?,lease_token?} -> {ok,cancelled?}
- POST /api/v1/workers/<id>/claim {} -> {job:null|object}
- POST /api/v1/workers/<id>/complete {job_id,lease_token,result} -> {ok}
- POST /api/v1/workers/<id>/events {job_id,lease_token,kind,data} -> {ok}

Run fields: id,project,idea,source,status,summary,created_at,updated_at. Jobs: id,run_id,stage (plan|implement|test|review|deploy|answer),title,prompt,harness,project,status,depends_on (list IDs),result (dict),attempt,max_attempts,worker_id,lease_token,lease_until,context (prior completed job summaries),limits ({timeout_s}). State values queued,running,succeeded,failed,cancelled,blocked. Run additionally completed/planning.

Controller config trusted private JSON: {host,port,data_dir,token_file,worker_tokens:{worker_id:token_file},jev:{key_file,model,enabled},projects:{project_id:{name,repo_url?,base_ref?,allowed_harnesses:[codex,claude],planner_harness:codex,test_commands:[[argv]],deploy_commands:[[argv]],health_url?,auto_deploy:bool,max_parallel:2,max_attempts:2,timeout_s:1800,authorization:string}}}. No raw secret values. project `authorization` defines bounded automated deployment scope. Controller should send relevant project config in job.project_config, but no controller secrets.

Worker config trusted private JSON: {id,machine,controller,token_file,state_dir,poll_s,capacity:1,harnesses:{codex:{binary,model?,args?:[]},claude:{binary,model?,args?:[]}},projects:{project_id:{root,repo_url?,base_ref?,reservation_command?:[argv],release_command?:[argv],hub_resource?,hub_launcher?}},hub?:{launcher,agent_id}}. Worker result always {ok:bool,summary:string,data?:dict,session_id?:string,usage?:dict,artifacts?:list,error?:string}. No raw process streams in server result; bounded redacted stream progress events okay. Worker validates project mapping and remote lease and runs in dedicated per-run git worktree, shares that worktree among same-run jobs under local checkout lock. Multi-machine branches/artifacts require explicit git synchronization; until implemented pin all mutating stages of one run to its first implementing worker. Read-only jobs also need the same checkout for review.

Planner final output JSON: {summary:string,tasks:[{id:string,title:string,prompt:string,harness:"codex"|"claude",depends_on:[task id]}]}. Controller validates DAG max12 tasks, no commands accepted from output; creates implement jobs then mandatory trusted-command test, independent review {approved:bool,summary:string}, and deployment only when configured. On test/review failures route bounded repair back to implementation before retest/review. Deploy only after trusted tests + positive review. `answer` read-only. Agent outputs may be fenced JSON, extract carefully.

Modules ownership:
- root: store.py, controller.py, server.py, __main__.py, config.py, core tests.
- worker agent: worker.py, adapters.py, worker tests.
- routing agent: routing.py, hub.py, routing/hub tests. Router API `JevRouter(config).choose(job:dict,workers:list[dict])->dict {worker_id,harness,source,confidence,usage,reason}`; no network for <=1 eligible worker. Hub API `HubBridge(launcher,agent_id=None)` methods `snapshot()` (bounded compact normalized {agents,tasks,resources?}), `register(project,thread)->agent_id`, `heartbeat(status='active')`, `acquire(resource,task=None)`, `release(resource)`, `publish(topic,text)`; subprocess fixed argv, strict return/error handling, no raw transcripts.
- UI agent: static/index.html/style.css/app.js; README.md; docs/architecture.md; examples/*.json. Responsive central chat + project intake + live tasks/timeline/workers + summary/details. No framework or external CDN.
