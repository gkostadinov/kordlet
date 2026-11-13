# Seed pack

Synthetic fixture repositories with scripted tasks and oracles, for running the whole self-improvement loop (mine,
propose, validate, gate, canary, rollback) with fake providers and no credentials
(`cargo test -p kordlet-eval --test loop_demo`).

Each `tasks/<id>.toml` describes one task:

- `files`: the repository at the base commit, path to content;
- `task`: the brief a session receives;
- `oracle`: the check script the accepted commit added (run with `sh`, exit 0 passes);
- `good_patch` and `careless_patch`: what the scripted provider answers. The provider answers the good patch only
  when the kit it runs with carries the guardrail the loop is expected to learn (`[G-run-tests]`), so a kit change
  has a measurable effect.

Nothing here is real project data.
