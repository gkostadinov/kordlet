import { test, before } from "node:test";
import assert from "node:assert/strict";

// A minimal DOM: enough for the bubble's elements (el, icon) to be built and read back.
class Node {
  constructor(tag) {
    this.tag = tag;
    this.attrs = {};
    this.children = [];
    this.text = "";
    this.listeners = {};
  }
  setAttribute(k, v) {
    this.attrs[k] = String(v);
  }
  removeAttribute(k) {
    delete this.attrs[k];
  }
  append(...kids) {
    this.children.push(...kids);
  }
  replaceChildren(...kids) {
    this.children = kids;
  }
  addEventListener(type, fn) {
    this.listeners[type] = fn;
  }
  set textContent(v) {
    this.text = String(v);
  }
  get textContent() {
    return this.text + this.children.map((c) => c.textContent).join("");
  }
  get classList() {
    return { add: (c) => this.setAttribute("class", `${this.attrs.class ?? ""} ${c}`.trim()) };
  }
  find(pred, out = []) {
    if (pred(this)) out.push(this);
    for (const c of this.children) c.find?.(pred, out);
    return out;
  }
}

let userRow;
before(async () => {
  globalThis.document = { createElement: (t) => new Node(t), createElementNS: (_ns, t) => new Node(t) };
  ({ userRow } = await import("./index.js"));
  globalThis.URL.createObjectURL ??= () => "blob:x";
});

const image = { id: "attachment-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", name: "button.png", type: "image/png", kind: "image", size: 2048, sha256: "ab" };
const pdf = { id: "attachment-bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb", name: "spec.pdf", type: "application/pdf", kind: "pdf", size: 345678, sha256: "cd" };

/** Builds the strip the way the transcript does, with a fetch recorded instead of made. */
async function files(refs, seen) {
  const { renderSent, createBlobCache } = await import("../brainstorm/sent.js");
  const cache = createBlobCache({ fetchBlob: async (base, ref) => (seen.push(`${base}/attachments/${ref.id}/file`), new Blob([new Uint8Array([1])], { type: ref.type })) });
  return renderSent("/api/v1/cards/card-1", refs, cache, () => {});
}

test("a steer without files is the bubble it always was", async () => {
  const bubble = userRow({ id: "u1", kind: "user", text: "Use the blue one", status: "applied" }, async () => assert.fail("no files"));
  assert.equal(bubble.attrs.class, "tx-user applied");
  assert.deepEqual(bubble.children.map((c) => c.attrs.class), ["tx-user-meta", "tx-user-text", "tx-user-status"]);
  assert.equal(bubble.children[1].textContent, "Use the blue one");
  assert.equal(bubble.children[2].textContent, "Delivered");
  const plain = userRow({ id: "u1", kind: "user", text: "Use the blue one", status: "applied", attachments: [] }, () => assert.fail("empty list draws nothing"));
  assert.equal(plain.children.length, 3);
});

test("an image shows as a thumbnail from the card file route and a PDF as a chip with its name and size", async () => {
  const seen = [];
  const strip = await files([image, pdf], seen);
  const bubble = userRow({ id: "u2", kind: "user", text: "The button still looks like this", status: "applied", attachments: [image, pdf] }, () => strip);
  assert.deepEqual(bubble.children.map((c) => c.attrs.class ?? c.tag), ["tx-user-meta", "tx-user-text", "sent-atts", "tx-user-status"]);
  const thumb = bubble.find((n) => n.attrs.class === "sent-thumb");
  assert.equal(thumb.length, 1);
  assert.equal(thumb[0].attrs["aria-label"], "Open button.png in a new tab (2 KB)");
  const chip = bubble.find((n) => n.attrs.class === "sent-chip");
  assert.equal(chip.length, 1);
  assert.equal(chip[0].textContent, "spec.pdf338 KB");
  await new Promise((r) => setTimeout(r, 5));
  assert.deepEqual(seen, ["/api/v1/cards/card-1/attachments/attachment-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/file"], "only the image is fetched for a preview");
  assert.equal(bubble.find((n) => n.tag === "img")[0].attrs.alt, "button.png");
});

test("a rejected steer shows its status and reason, with its files", async () => {
  const strip = await files([image], []);
  const bubble = userRow(
    { id: "u3", kind: "user", steer_id: "steer-1", text: "Use the old mockup", status: "rejected", reason: "Steering unavailable: attachment unavailable (old-mockup.png)", attachments: [image] },
    () => strip,
  );
  assert.equal(bubble.attrs.class, "tx-user rejected");
  assert.equal(bubble.children.at(-1).textContent, "Not delivered — Steering unavailable: attachment unavailable (old-mockup.png)");
});
