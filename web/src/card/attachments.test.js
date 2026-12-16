import { test } from "node:test";
import assert from "node:assert/strict";

import { cardBase, fetchBlob, filePath, uploadPath, upload } from "../brainstorm/attachments.js";
import { actionPath, attachmentsOf, createCardAttachmentActions, isPinned, sourceHint, stepAttachmentsText } from "./attachments.js";

const entry = (id, over = {}) => ({ id, name: `${id}.png`, type: "image/png", kind: "image", size: 10, source: "card", pinned: true, ...over });
const cardWith = (...list) => ({ id: "card-1", attachments: list });

test("card paths are the v1 card routes, and brainstorm paths are unchanged", () => {
  assert.equal(cardBase("c/1"), "/api/v1/cards/c%2F1");
  assert.equal(uploadPath(cardBase("c1"), "a b.png", "k-1"), "/api/v1/cards/c1/attachments?name=a%20b.png&idempotency_key=k-1");
  assert.equal(uploadPath(cardBase("c1"), "a.png"), "/api/v1/cards/c1/attachments?name=a.png");
  assert.equal(filePath(cardBase("c1"), "att-1"), "/api/v1/cards/c1/attachments/att-1/file");
  assert.equal(actionPath("c1", "att 1", "pin"), "/api/v1/cards/c1/attachments/att%201/pin");
  assert.equal(actionPath("c1", "att-1", "remove"), "/api/v1/cards/c1/attachments/att-1/remove");
  assert.equal(uploadPath("d1", "a.png"), "/api/v1/brainstorms/d1/attachments?name=a.png");
  assert.equal(filePath("d1", "x"), "/api/v1/brainstorms/d1/attachments/x/file");
});

test("a card file is fetched through the card file route, and only as an accepted type", async () => {
  const seen = [];
  const blob = await fetchBlob(cardBase("c1"), entry("att-1"), async (url) => (seen.push(url), new Response(new Uint8Array([1, 2]))));
  assert.deepEqual(seen, ["/api/v1/cards/c1/attachments/att-1/file"]);
  assert.equal(blob.type, "image/png");
  await assert.rejects(fetchBlob(cardBase("c1"), entry("a", { type: "text/html" }), async () => new Response("")), /not a type/);
});

test("an upload to a card posts the raw bytes with the type and the key", async () => {
  const sent = {};
  class Xhr {
    upload = {};
    open(m, u) {
      sent.open = [m, u];
    }
    setRequestHeader(k, v) {
      (sent.headers ??= {})[k] = v;
    }
    send(f) {
      sent.body = f;
      this.status = 200;
      this.responseText = JSON.stringify(entry("att-9", { card_id: "c1" }));
      this.onload();
    }
  }
  const file = { name: "shot one.png", type: "image/png", size: 4 };
  const got = await upload({ base: cardBase("c1"), key: "k-7", file, xhr: new Xhr() }).promise;
  assert.deepEqual(sent.open, ["POST", "/api/v1/cards/c1/attachments?name=shot%20one.png&idempotency_key=k-7"]);
  assert.equal(sent.headers["Content-Type"], "image/png");
  assert.equal(sent.body, file);
  assert.equal(got.id, "att-9");
});

test("an upload refusal reaches the owner in the controller's words", async () => {
  class Xhr {
    upload = {};
    open() {}
    setRequestHeader() {}
    send() {
      this.status = 400;
      this.responseText = JSON.stringify({ error: "a.png is not a valid PNG image" });
      this.onload();
    }
  }
  await assert.rejects(upload({ base: cardBase("c1"), file: { name: "a.png", type: "image/png", size: 1 }, xhr: new Xhr() }).promise, /not a valid PNG/);
});

test("attachments are read from either card shape, and unpinned is only an explicit false", () => {
  assert.deepEqual(attachmentsOf({ id: "c" }), []);
  assert.equal(attachmentsOf({ card: cardWith(entry("a")) }).length, 1);
  assert.equal(attachmentsOf(cardWith(entry("a"), null, { name: "x" })).length, 1);
  assert.equal(isPinned({ pinned: false }), false);
  assert.equal(isPinned({}), true);
  assert.equal(sourceHint({ source: "brainstorm", draft_id: "d1" }), "Inherited from the brainstorm");
  assert.equal(sourceHint({ source: "card" }), "Attached here");
});

test("a step lists the files it received and how many older ones were left out", () => {
  assert.equal(stepAttachmentsText({}), "");
  assert.equal(stepAttachmentsText({ attachments: [entry("a"), entry("b")] }), "a.png, b.png");
  assert.equal(stepAttachmentsText({ attachments: [entry("a")], attachments_omitted: 3 }), "a.png, 3 older not included");
  assert.equal(stepAttachmentsText({ attachments: [], attachments_omitted: 0 }), "");
});

/** A fake controller of one card. */
function fake(initial) {
  const calls = [];
  let list = initial;
  let fail = null;
  const call = async (method, path, o) => {
    calls.push({ method, path, body: o.body, key: o.key });
    if (fail) throw fail;
    const aid = decodeURIComponent(path.split("/")[6]);
    if (path.endsWith("/pin")) list = list.map((a) => (a.id === aid ? { ...a, pinned: o.body.pinned } : a));
    else if (path.endsWith("/remove")) list = list.filter((a) => a.id !== aid);
    return { card: { id: "card-1", attachments: list } };
  };
  return { calls, call, failWith: (e) => (fail = e), heal: () => (fail = null), setReply: (f) => (list = f) };
}

test("pin sends the flag and a key, and answers the card's list", async () => {
  const f = fake([entry("a"), entry("b")]);
  let n = 0;
  const actions = createCardAttachmentActions(f.call, () => `k-${++n}`);
  const list = await actions.pin("card-1", "a", false);
  assert.deepEqual(f.calls[0], { method: "POST", path: "/api/v1/cards/card-1/attachments/a/pin", body: { pinned: false, idempotency_key: "k-1" }, key: "k-1" });
  assert.equal(list.find((a) => a.id === "a").pinned, false);
  // The next action is a new request.
  await actions.pin("card-1", "a", true);
  assert.equal(f.calls[1].body.idempotency_key, "k-2");
});

test("a failed remove keeps its key for the retry, and a confirmed one retires it", async () => {
  const f = fake([entry("a")]);
  let n = 0;
  const actions = createCardAttachmentActions(f.call, () => `k-${++n}`);
  f.failWith(new Error("network"));
  await assert.rejects(actions.remove("card-1", "a"), /network/);
  f.heal();
  const list = await actions.remove("card-1", "a");
  assert.deepEqual(f.calls.map((c) => c.body), [{ idempotency_key: "k-1" }, { idempotency_key: "k-1" }]);
  assert.equal(f.calls[1].path, "/api/v1/cards/card-1/attachments/a/remove");
  assert.deepEqual(list, []);
  // Removed again later (it was put back): a fresh key.
  f.setReply([entry("a")]);
  await actions.remove("card-1", "a");
  assert.equal(f.calls[2].body.idempotency_key, "k-2");
});

test("a second click while a request is in flight waits for the same request", async () => {
  const f = fake([entry("a")]);
  const actions = createCardAttachmentActions(f.call, () => "k-1");
  const [x, y] = await Promise.all([actions.pin("card-1", "a", false), actions.pin("card-1", "a", false)]);
  assert.equal(f.calls.length, 1);
  assert.deepEqual(x, y);
});

test("an answer that does not show the change is refused and the key is kept", async () => {
  let n = 0;
  const actions = createCardAttachmentActions(async () => ({ card: cardWith(entry("a")) }), () => `k-${++n}`);
  await assert.rejects(actions.remove("card-1", "a"), /not confirmed/);
  await assert.rejects(actions.pin("card-1", "a", false), /not confirmed/);
  await assert.rejects(actions.remove("card-1", "a"), /not confirmed/);
  assert.equal(n, 2);
});

test("a read that shows the change done retires its key", async () => {
  const f = fake([entry("a")]);
  let n = 0;
  const actions = createCardAttachmentActions(f.call, () => `k-${++n}`);
  f.failWith(new Error("lost"));
  await assert.rejects(actions.pin("card-1", "a", false), /lost/);
  actions.observe(cardWith(entry("a", { pinned: false })));
  f.heal();
  await actions.pin("card-1", "a", false);
  assert.equal(f.calls[1].body.idempotency_key, "k-2");
});

test("an upload's key is the same for a retry of the same file until it is stored", () => {
  let n = 0;
  const actions = createCardAttachmentActions(async () => ({}), () => `k-${++n}`);
  const file = { name: "a.png", size: 5, lastModified: 1 };
  assert.equal(actions.uploadKey("card-1", file), "k-1");
  assert.equal(actions.uploadKey("card-1", file), "k-1");
  assert.equal(actions.uploadKey("card-1", { ...file, size: 6 }), "k-2");
  actions.uploaded("card-1", file);
  assert.equal(actions.uploadKey("card-1", file), "k-3");
});
