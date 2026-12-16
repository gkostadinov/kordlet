# The `/api/v1` contract

The controller serves `/api/v1`, the API of v1 (the Python controller Kordlet replaced), through `kordlet-compat-v1`.
The hub UI, the phone app and the workers use it. v2's own contract is `/api/v2`, described in
[`docs/v2/api.md`](docs/v2/api.md) and [`docs/v2/openapi.json`](docs/v2/openapi.json). These are the core routes and
shapes of `/api/v1`; the rest are the routes the hub UI calls.

JSON API `/api/v1`, Bearer token or passkey session; browser stores token in sessionStorage. All GET responses `no-store`.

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

Worker result always {ok:bool,summary:string,data?:dict,session_id?:string,usage?:dict,artifacts?:list,error?:string}. No raw process streams in server result; bounded redacted stream progress events okay.

Planner final output JSON: {summary:string,tasks:[{id:string,title:string,prompt:string,harness:"codex"|"claude",depends_on:[task id]}]}. Controller validates DAG max12 tasks, no commands accepted from output; creates implement jobs then mandatory trusted-command test, independent review {approved:bool,summary:string}, and deployment only when configured. On test/review failures route bounded repair back to implementation before retest/review. Deploy only after trusted tests + positive review. `answer` read-only. Agent outputs may be fenced JSON, extract carefully.
