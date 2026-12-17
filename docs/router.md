# Interchangeable decision routers

Kordlet accepts a TypeSafe System One HTTP endpoint. Jev and Laya use the same
`POST /v1/systemone` request shape: `{model, state, questions}`. The controller
filters worker eligibility before routing; the model can only select a supplied
worker/harness option. Planning and implementation still run through Codex or
Claude. A routing model does not grant execution or deployment authorization.
A worker whose route for the step's agent just failed its sign-in or the
context-only safety check is left out of the options while another worker can
take the step ([route cautions](recovery.md#route-cautions)).

## Model and reasoning effort

With the router enabled, each plan, implementation and review step also asks it which model and reasoning
effort the step needs, in the same request as the machine. The options run from the least capable up to the
owner's profile for that agent (the workspace default, or the machine's own setting): Claude's Haiku, Sonnet,
Opus and Fable aliases below the owner's model, and the agent's effort levels from `low` up to the owner's. A
choice is taken only when the router is at least `min_confidence` sure of it, and only at or below the owner's
profile on the machine that runs the step; otherwise the owner's profile stands. Codex models carry no order of
capability, so for Codex only the effort is chosen; a provider's model id (a Bedrock or Vertex id) is never
swapped for an alias either, since the alias would resolve to that provider's own default. Brainstorms and
questions keep the owner's profile. The step records what changed as `auto_profile`, each step on the card
shows the model and effort it ran with (marked `(auto)` when the router chose them), and `route.selected`
keeps every question's options, choice, confidence and token use. A plan step is asked by the machine the
plan policy picked, so no other machine's claim waits on it. Set `choose_profile = false` in `[policy.router]`
to keep the owner's profile for every step.

## Switch by changing one endpoint

Use the `[policy.router]` table of the controller's `kordlet.toml`. A legacy
`[policy.jev]` table still works; when both exist, `router` takes precedence.
Bind each endpoint's credentials, model and context settings once, then change
only `endpoint` and restart the controller to compare providers:

```toml
[policy.router]
enabled = true
endpoint = "https://api.typesafe.ai/v1/systemone"
min_confidence = 0.65
timeout_s = 15

[policy.router.endpoint_options."https://api.typesafe.ai/v1/systemone"]
name = "jev"
model = "jev-1.14.0"
key_file = "/private/path/jev.key"

[policy.router.endpoint_options."http://127.0.0.1:8000/v1/systemone"]
name = "laya"
model = "multilingual"
request_options = { max_len = 8192, head_max_len = 2048 }
```

The Laya entry sends no key because it is on loopback; it can instead reference
its own private `key_file` when the inference server requires authentication.
Endpoint settings prevent the Jev key from being reused for another backend. Secret files must be regular files owned by the
current user with no group/world access on POSIX. No credentials belong in URLs,
source, traces or shared storage. Non-loopback HTTP requires the explicit trusted config
setting `allow_http = true`; use HTTPS across machines. Redirects are refused.

`request_options` supports only `max_len`, `head_max_len`, `lang` and `task`.
Those are optional Laya controls, scoped to its endpoint here; they are not sent
to Jev. Other compatible servers can be added with another endpoint entry.

## Laya compatibility and limits

The inspected upstream [HTTP API](https://github.com/NandhaKishorM/laya/blob/main/docs/http-api.md)
and [server implementation](https://github.com/NandhaKishorM/laya/blob/main/laya/serve.py)
already implement `/v1/systemone`. A custom proxy is unnecessary. The optional
inference service can run in a separate environment with `laya[serve]`; installing
Kordlet never installs PyTorch, Transformers, or model checkpoints. No Laya
weights were downloaded as part of this integration.

For a future local experiment, install and pin a reviewed Laya release in its
own environment, then launch its service bound to loopback:

```sh
LAYA_HOST=127.0.0.1 LAYA_PORT=8000 LAYA_PRELOAD=0 laya-serve
```

The first inference can download/load checkpoint weights and will include cold
startup time. Warm the selected checkpoint before collecting warm latency.
Laya's optional `LAYA_API_KEY` requires a Bearer key; use a separate backend key.
The full, default response is useful here because it reports the checkpoint and
input truncation. `LAYA_JEV_STRICT=1` removes these diagnostic fields; it is not
needed by this client.

Laya's `confidence` is normalized entropy; Jev's Choice `confidence` is a different
statistic. Kordlet computes a shared concentration metric directly from each
validated distribution:

`(max_probability - 1 / option_count) / (1 - 1 / option_count)`.

It preserves the backend's raw confidence separately. This makes the numeric
gate consistent; it does not establish equivalent calibration or accuracy.
Thresholds need validation on representative swarm tasks for every checkpoint.

Laya's README describes much shorter default contexts than Jev. The example pins
the multilingual checkpoint and widens its request window; review actual
`usage.truncated` results. A reported cut causes an explicit fallback, even for a
confident answer. The server's compact `model` names the decision head, while
`routing.model` identifies the checkpoint. Both are retained when present.
Upstream benchmark claims are not evidence of accuracy on your tasks.

## Traces and fallback

Each routing decision records client latency (including retries), backend name,
requested/returned models, checkpoint, candidate IDs, probability distribution,
shared/raw confidence, maximum probability, usage, truncation, selection, and
fallback reason. Provider prose, headers, credential paths, raw streams and
transcripts are omitted. Only compact task fields and worker capability metadata
are sent to the decision service. Common credential strings are redacted as
defense in depth; do not put secrets in task text.

A single eligible worker skips inference. Disabled routing, provider failures,
malformed results, uncertainty and truncation choose a deterministic eligible
worker; reasons needing escalation begin `escalation_required:`. This fallback
does not expand worker permissions. No unvalidated provider option is executed.
Each call may take `timeout_s` (1 to 30 seconds), and one choice takes at most
15 seconds in all. Transient `429`, `503` and `529` responses receive at most one
capped retry.

Primary references inspected October 24, 2026:

- [Laya README](https://github.com/NandhaKishorM/laya)
- [Laya HTTP API](https://github.com/NandhaKishorM/laya/blob/main/docs/http-api.md)
- [Laya server source](https://github.com/NandhaKishorM/laya/blob/main/laya/serve.py)
- [TypeSafe System One](https://docs.typesafe.ai/api/system-one)
- [TypeSafe confidence](https://docs.typesafe.ai/confidence)
