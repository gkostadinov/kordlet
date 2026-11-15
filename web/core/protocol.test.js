// The protocol: idempotency keys, the error envelope, SSE parsing and a stream that resumes where it stopped.
import { test } from "node:test";
import assert from "node:assert/strict";
import { ApiError, createClient, follow, parseFrames } from "./protocol.js";
import { renderMarkdown } from "./markdown.js";

/** A fetch that answers from a function and records the requests. */
function fakeFetch(answer) {
  const calls = [];
  const fn = async (url, init) => {
    calls.push({ url, init });
    return answer(url, init, calls.length);
  };
  return { fn, calls };
}

test("a mutation carries an idempotency key, a retry can reuse it, and a failure is the envelope", async () => {
  const f = fakeFetch((url, init, n) =>
    n !== 3
      ? new Response(JSON.stringify({ id: "card-9", lane: "plan" }), { status: 201 })
      : new Response(JSON.stringify({ error: { code: "not_running", message: "Nothing is running" } }), { status: 409 }),
  );
  const api = createClient({ fetch: f.fn });
  const body = { project: "demo", title: "T", description: "D" };
  await api.createCard(body, "fixed-key-01");
  await api.createCard(body, "fixed-key-01");
  assert.equal(f.calls[0].init.headers["idempotency-key"], "fixed-key-01");
  assert.equal(f.calls[1].init.headers["idempotency-key"], "fixed-key-01");
  await assert.rejects(api.steer("card-9", { text: "hi", mode: "queue" }), (e) => {
    assert.ok(e instanceof ApiError);
    assert.equal(e.status, 409);
    assert.equal(e.code, "not_running");
    return true;
  });
  assert.match(f.calls[2].init.headers["idempotency-key"], /^k-/, "a fresh key when none is given");
  await api.listCards({ project: "demo", lane: "" });
  assert.equal(f.calls[3].url, "/api/v2/cards?project=demo");
  assert.equal(f.calls[3].init.headers["idempotency-key"], undefined, "reads carry no key");
});

test("SSE text becomes frames: ids, events, id-only cursor frames and the unfinished rest", () => {
  const { frames, rest } = parseFrames(
    'id: 5\nevent: card.patched\ndata: {"id":"c"}\n\n: keep-alive\n\nid: 6\n\nevent: delta\ndata: {"text":"a"}\n\nid: 7\nev',
  );
  assert.deepEqual(
    frames.map((f) => [f.id, f.event]),
    [[5, "card.patched"], [6, "seq"], [null, "delta"]],
  );
  assert.deepEqual(frames[0].data, { id: "c" });
  assert.equal(rest, "id: 7\nev");
});

test("a dropped stream reconnects after the last sequence it saw, and a resync after its last_seq", async () => {
  const encoder = new TextEncoder();
  const body = (text) => new ReadableStream({ start(c) { c.enqueue(encoder.encode(text)); c.close(); } });
  const f = fakeFetch((url, init, n) => {
    if (n === 1) return new Response(body("id: 3\nevent: card.patched\ndata: {}\n\nid: 4\n\n"), { status: 200 });
    if (n === 2) return new Response(body('event: resync\ndata: {"last_seq": 10}\n\n'), { status: 200 });
    return new Response(body("id: 11\n\n"), { status: 200 });
  });
  const ids = [];
  const stop = follow({ fetch: f.fn, after: 2, retryMs: 1, onFrame: (fr) => ids.push(fr.id ?? fr.event) });
  for (let i = 0; i < 100 && f.calls.length < 3; i++) await new Promise((r) => setTimeout(r, 5));
  stop();
  const sent = f.calls.map((c) => c.init.headers["last-event-id"]);
  assert.deepEqual(sent.slice(0, 3), ["2", "4", "10"]);
  assert.deepEqual(ids.slice(0, 3), [3, 4, "resync"]);
});

test("a session.ended frame stops the stream for good instead of reconnecting", async () => {
  const encoder = new TextEncoder();
  const body = (text) => new ReadableStream({ start(c) { c.enqueue(encoder.encode(text)); c.close(); } });
  const f = fakeFetch(() =>
    new Response(body('id: 3\n\nevent: session.ended\ndata: {"code": "session_ended", "message": "revoked"}\n\n'), { status: 200 }),
  );
  const seen = [];
  const states = [];
  follow({ fetch: f.fn, after: 2, retryMs: 1, onFrame: (fr) => seen.push(fr.event ?? fr.id), onState: (s) => states.push(s) });
  for (let i = 0; i < 100 && !states.includes("stopped"); i++) await new Promise((r) => setTimeout(r, 5));
  await new Promise((r) => setTimeout(r, 20));
  assert.equal(f.calls.length, 1, "no reconnect");
  assert.deepEqual(seen, ["seq", "session.ended"]);
  assert.deepEqual(states, ["open", "stopped"]);
});

test("markdown is escaped first, then a safe subset is rendered", () => {
  const html = renderMarkdown("# Plan\n\nUse **bold** and `<b>code</b>` and [a link](https://example.com).\n\n- one\n- two\n\n<script>x</script>");
  assert.match(html, /<h3>Plan<\/h3>/);
  assert.match(html, /<strong>bold<\/strong>/);
  assert.match(html, /<code>&lt;b&gt;code&lt;\/b&gt;<\/code>/);
  assert.match(html, /<a href="https:\/\/example.com" rel="noopener noreferrer" target="_blank">a link<\/a>/);
  assert.match(html, /<ul>\n<li>one<\/li>\n<li>two<\/li>\n<\/ul>/);
  assert.ok(!html.includes("<script>"), "no raw HTML passes");
  assert.ok(!renderMarkdown("[x](javascript:alert(1))").includes("<a "), "only http(s) links");
});
