# Seed pack

Synthetic fixture repositories with scripted tasks and oracles, for running the whole self-improvement loop (mine,
propose, validate, gate, canary, rollback) with fake providers and no credentials
(`cargo test -p kordlet-eval --test loop_demo`).

Each `tasks/<id>.toml` describes one task:

- `files`: the repository at the base commit, path to content;
- `task`: the brief a session receives;
- `oracle`: the check script the accepted commit added (run with `sh`, exit 0 passes);
- `[patches] good` and `careless`: what the scripted provider answers. The provider answers the good patch only
  when the kit it runs with carries the guardrail the loop is expected to learn (`[G-run-tests]`), so a kit change
  has a measurable effect.

`improver.toml` is the scripted improver's session: the weakness it reads, a proposal the kit validator must refuse
(a script), and the guardrail it then proposes. The demo replays every card through the eval cache, runs the
improver on a fake account's surplus, gates the candidate, promotes it through the canary, trips a monitor on
regressed live cards and rolls it back, then checks the eval report (time to the decision, the power curve).

Nothing here is real project data.
