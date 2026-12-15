// A card held as a likely duplicate: its lane is on the board, its evidence reads in words, and starting it anyway is
// the owner's move to Plan.
import { test } from "node:test";
import assert from "node:assert/strict";
import { BOARD_LANES, LANES, TEMPLATE_LANES, boardRows, heldEvidence, laneCards, laneName, profileLabel, stepLabel } from "./model.js";
import { createClient } from "./protocol.js";

const card = (/** @type {Record<string, unknown>} */ o = {}) =>
  /** @type {any} */ ({
    id: "card-2",
    project: "demo",
    title: "Add CSV export",
    lane: "held",
    revision: 0,
    created_at: "2026-11-15T00:00:00Z",
    updated_at: "2026-11-15T00:00:00Z",
    ...o,
  });

test("the held lane comes first and has a name", () => {
  assert.deepEqual(BOARD_LANES, ["held", ...LANES]);
  assert.equal(laneName("held"), "Held: possible duplicate");
});

test("a held card's evidence reads in words and other cards have none", () => {
  const held = card({
    dedupe: {
      kind: "plan.dedupe",
      checked_head: "abcdef0123456789",
      searched: ["main brain: searched git log"],
      overlaps: [{ card_id: "card-1", title_similarity: 0.75, shared_files: ["src/export.py"] }],
      verdict: "hold",
    },
  });
  assert.deepEqual(heldEvidence(held), {
    overlaps: ["card-1 (75% same title, shares src/export.py)"],
    searched: ["main brain: searched git log"],
    head: "abcdef012345",
  });
  assert.equal(heldEvidence(card({ dedupe: { checked_head: null } }))?.head, "unknown");
  assert.equal(heldEvidence(card({ lane: "backlog" })), null);
});

test("starting a held card anyway is a keyed move to plan", async () => {
  /** @type {any[]} */
  const seen = [];
  const api = createClient({
    fetch: /** @type {any} */ (
      async (/** @type {string} */ url, /** @type {any} */ init) => {
        seen.push({ url, init });
        return new Response(JSON.stringify(card({ lane: "plan" })), { status: 200 });
      }
    ),
  });
  const moved = await api.moveCard("card-2", "plan");
  assert.equal(moved.lane, "plan");
  assert.equal(seen[0].url, "/api/v2/cards/card-2/move");
  assert.equal(seen[0].init.method, "POST");
  assert.deepEqual(JSON.parse(seen[0].init.body), { lane: "plan" });
  assert.ok(seen[0].init.headers["idempotency-key"]);
});

test("the template lane table is the one the template files declare, without their inbox", async () => {
  const { readFile, readdir } = await import("node:fs/promises");
  const dir = new URL("../../templates/", import.meta.url);
  /** @type {Record<string, string[]>} */
  const declared = {};
  for (const name of (await readdir(dir)).filter((n) => n.endsWith(".toml"))) {
    const text = await readFile(new URL(name, dir), "utf8");
    const id = /^id\s*=\s*"([^"]+)"/m.exec(text)?.[1] ?? name.replace(/\.toml$/, "");
    const lanes = /^lanes\s*=\s*\[([^\]]*)\]/m.exec(text)?.[1] ?? "";
    if (id === "code-change") continue;
    declared[id] = [...lanes.matchAll(/"([^"]+)"/g)].map((m) => m[1]).filter((l) => l !== "inbox");
  }
  assert.deepEqual(TEMPLATE_LANES, declared);
  for (const lanes of Object.values(TEMPLATE_LANES)) {
    for (const lane of lanes) assert.notEqual(laneName(lane), lane, `${lane} has a name`);
  }
});

test("every card is on the board in exactly one lane, a template card in its template's row", () => {
  const cards = [
    card({ id: "c1", lane: "plan" }),
    card({ id: "c2", lane: "build", template: "experiment" }),
    card({ id: "c3", lane: "gather", template: "research" }),
    card({ id: "c4", lane: "backlog", template: "code-change" }),
    card({ id: "c5", lane: "elsewhere", template: "research" }),
    card({ id: "c6", lane: "draft", template: "unknown-template" }),
  ];
  const rows = boardRows(cards);
  assert.deepEqual(
    rows.map((r) => r.template),
    [null, "experiment", "research", "unknown-template"],
  );
  assert.deepEqual(rows[0].lanes, BOARD_LANES, "v1's lanes are unchanged");
  assert.deepEqual(rows[1].lanes, ["backlog", "design", "build", "run", "analyse", "done"]);
  assert.deepEqual(rows[2].lanes, ["backlog", "gather", "analyse", "accept", "elsewhere", "done"], "an unknown lane goes before Done");
  assert.deepEqual(rows[3].lanes, ["backlog", "draft", "done"]);
  for (const c of cards) {
    const places = rows.flatMap((r) => r.lanes.filter((l) => laneCards(cards, r.template, l).some((x) => x.id === c.id)));
    assert.equal(places.length, 1, `${c.id} is in one lane`);
  }
  assert.deepEqual(laneCards(cards, null, "backlog").map((c) => c.id), ["c4"], "code-change is v1's row");
  assert.deepEqual(boardRows([card({ lane: "plan" })]).map((r) => r.label), ["Code changes"]);
});

test("a step names the model and effort it ran with, and says when the router chose them", () => {
  const base = { id: "job-1", stage: "implement", status: "running", attempt: 1, cycle: 0 };
  assert.equal(stepLabel(base), "Implement: running");
  assert.equal(profileLabel({ ...base, model: "claude-opus-5-5", reasoning_effort: "xhigh" }), "opus-5-5 xhigh");
  assert.equal(profileLabel({ ...base, model: "sonnet", reasoning_effort: "medium", auto_profile: true }), "sonnet medium (auto)");
  assert.equal(profileLabel({ ...base, reasoning_effort: "high" }), "high");
});
