import test from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import { createClient } from "../../web/core/protocol.js";
import { LEND_CHOICES, LOCKED_HINT, createScreenSender, nextClockTime, screenStatus } from "../../web/core/screen.js";
import { authHeaders } from "../src/stream/client.ts";

const at = (y, mo, d, h, mi) => new Date(y, mo - 1, d, h, mi).getTime() / 1000;
const NOW_MS = at(2026, 12, 15, 9, 5) * 1000;

test("the phone lends a screen over the v2 route with its bearer token and an Idempotency-Key it keeps until confirmed", async () => {
  const seen = [];
  const answers = [
    () => { throw new TypeError("network down"); },
    () => new Response(JSON.stringify({ ok: true, worker_id: "mac/1", screen: { lent: true, lent_until: at(2026, 12, 15, 18, 0), idle_threshold_s: 600 } })),
    () => new Response(JSON.stringify({ ok: true, worker_id: "mac/1", screen: { lent: false, lent_until: null, idle_threshold_s: 600 } })),
  ];
  const client = createClient({
    base: "https://k.example",
    headers: authHeaders({ url: "https://k.example", token: "tok-1" }),
    fetch: async (url, init) => {
      seen.push({ url, method: init.method, headers: init.headers, body: JSON.parse(init.body) });
      return answers.shift()();
    },
  });
  let n = 0;
  const sender = createScreenSender((m, p, o) => client.call(m, p, o), () => `uuid-${++n}`, () => NOW_MS);
  const until = nextClockTime("18:00", NOW_MS);
  await assert.rejects(sender.request("mac/1", { action: "lend", choice: "time", until }), /network down/);
  const screen = await sender.request("mac/1", { action: "lend", choice: "time", until });
  assert.equal(screen.lent, true);
  await sender.request("mac/1", { action: "take_back" });
  assert.deepEqual(seen.map((c) => [c.url, c.method]), Array(3).fill(["https://k.example/api/v2/machines/mac%2F1/screen", "POST"]));
  assert.deepEqual(seen.map((c) => c.headers["idempotency-key"]), ["uuid-1", "uuid-1", "uuid-2"]);
  assert.ok(seen.every((c) => c.headers.authorization === "Bearer tok-1"));
  assert.deepEqual(seen[0].body, { action: "lend", until: at(2026, 12, 15, 18, 0) });
  assert.deepEqual(seen[2].body, { action: "take_back" });
});

test("the phone shows the board's screen labels and nothing for a controller without screens", () => {
  const label = (screen) => screenStatus({ screen }, NOW_MS)?.label;
  assert.equal(label({ state: "free" }), "Free");
  assert.equal(label({ state: "in_use", card: { title: "Label the form" }, lent: true, lent_until: null }), "In use by Label the form");
  assert.equal(screenStatus({ screen: { state: "in_use", card: { title: "Label the form" }, lent: true, lent_until: null } }, NOW_MS)?.lend, "Lent until taken back");
  assert.equal(label({ state: "owner_active" }), "Owner active");
  assert.equal(label({ state: "locked" }), "Locked");
  assert.equal(label({ state: "lent", lent: true, lent_until: at(2026, 12, 15, 14, 30) }), "Lent until 14:30");
  assert.equal(label({ state: "lent", lent: true, lent_until: null }), "Lent until taken back");
  assert.equal(label({ state: "unknown" }), "Unknown");
  assert.equal(screenStatus({ id: "mac" }), null);
  assert.deepEqual(LEND_CHOICES.map((c) => c.label), ["For 1 hour", "Until a time you pick", "Until taken back"]);
});

test("the machines screen shows each screen with Lend screen and Take back while lent, and says a locked screen is never used", () => {
  const screen = fs.readFileSync(new URL("../src/app/(tabs)/machines.tsx", import.meta.url), "utf8");
  assert.match(screen, /"\/api\/v2\/machines"/);
  assert.match(screen, /createScreenSender\(/);
  assert.match(screen, /Crypto\.randomUUID\(\)/);
  assert.match(screen, /sender\?\.observe\(m\)/, "a read retires the key of a change it shows done");
  assert.match(screen, /<MachineScreen node=\{node\} machine=\{screens\.screens\[node\.id\]\}/);
  assert.match(screen, /if \(!status\) return null;/, "no screen from the controller: nothing shown");
  assert.match(screen, /title="Lend screen"/);
  assert.match(screen, /\{status\.lent && \(\s*<Button\s*title="Take back"/);
  assert.match(screen, /LEND_CHOICES\.map/);
  assert.match(screen, /nextClockTime\(time\)/);
  assert.match(screen, /\{LOCKED_HINT\}/);
  assert.equal(LOCKED_HINT, "A locked screen is never used.");
  assert.match(screen, /acting\.current\) return;/, "a fast second tap sends nothing");
});
