// A card held as a likely duplicate: its lane is on the board, its evidence reads in words, and starting it anyway is
// the owner's move to Plan.
import { test } from "node:test";
import assert from "node:assert/strict";
import { BOARD_LANES, LANES, heldEvidence, laneName } from "./model.js";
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
