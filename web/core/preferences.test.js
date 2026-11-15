// The owner's preferences waiting for a confirm: the list, the words, and a confirm that is a keyed mutation.
import { test } from "node:test";
import assert from "node:assert/strict";
import { ApiError, createClient } from "./protocol.js";
import { confirmFailure, pendingPreferences, preferenceWords, scopeText, sourceText } from "./preferences.js";

const pref = (/** @type {Record<string, unknown>} */ o = {}) => ({
  id: "PR-0123456789ab",
  scope: "global",
  quote: "Never push to main without a review.",
  source: "message:m-41",
  status: "unconfirmed",
  fact_id: null,
  at_us: Date.UTC(2026, 10, 14) * 1000,
  ...o,
});

test("only unconfirmed preferences with an id and a quote are listed", () => {
  const answer = {
    items: [pref(), pref({ id: "PR-2", status: "confirmed" }), pref({ id: "" }), pref({ id: "PR-3", quote: "  " }), null, pref({ id: "PR-4" })],
  };
  assert.deepEqual(pendingPreferences(answer).map((p) => p.id), ["PR-0123456789ab", "PR-4"]);
  assert.deepEqual(pendingPreferences(null), []);
  assert.deepEqual(pendingPreferences({ items: "nope" }), []);
});

test("the quote leads; where it came from and where it applies are words, not locators", () => {
  const w = preferenceWords(pref(), () => "14 Nov");
  assert.equal(w.quote, "Never push to main without a review.");
  assert.equal(w.source, "From one of your messages, 14 Nov");
  assert.equal(w.scope, "Applies everywhere");
  assert.equal(sourceText("file:notes/RELEASING.md@abc"), "From your note RELEASING.md");
  assert.equal(sourceText(""), "Source not recorded");
  assert.equal(scopeText("project:demo"), "Applies to project demo");
  assert.equal(preferenceWords(pref({ at_us: 0 }), () => "never").source, "From one of your messages");
});

test("an expired preference says so and cannot be tried again; other failures can", () => {
  const expired = confirmFailure(new ApiError(409, "preference_expired", "This preference expired"));
  assert.equal(expired.expired, true);
  assert.match(expired.text, /expired before you confirmed it/);
  assert.deepEqual(confirmFailure(new Error("offline")), { text: "offline", expired: false });
});

test("a confirm is a POST to the preference with an idempotency key a retry reuses", async () => {
  /** @type {{url: string, init: any}[]} */
  const calls = [];
  const api = createClient({
    fetch: /** @type {any} */ (
      async (/** @type {string} */ url, /** @type {any} */ init) => {
        calls.push({ url, init });
        return new Response(JSON.stringify({ status: "confirmed", fact_id: "F-1" }), { status: 200 });
      }
    ),
  });
  await api.confirmPreference("PR-0123456789ab", "tap-key-0001");
  await api.confirmPreference("PR-0123456789ab", "tap-key-0001");
  assert.equal(calls[0].url, "/api/v2/memory/preferences/PR-0123456789ab/confirm");
  assert.equal(calls[0].init.method, "POST");
  assert.equal(calls[0].init.headers["idempotency-key"], "tap-key-0001");
  assert.equal(calls[1].init.headers["idempotency-key"], "tap-key-0001", "the same tap retried is the same request");
  await api.preferences();
  assert.equal(calls[2].url, "/api/v2/memory/preferences");
  assert.equal(calls[2].init.method, "GET");
  assert.equal(calls[2].init.headers["idempotency-key"], undefined, "a read is not a mutation");
});
