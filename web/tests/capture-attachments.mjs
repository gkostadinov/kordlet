// Screenshots of the brainstorm composer's attachments in mission control, against the seeded demo controller
// (`kordlet-demo`, the one `cargo xtask demo` starts). It also checks the behaviour as it goes: picker, paste and drop,
// the checks made before upload, upload states, Send being held while an upload is in flight or failed, and the sent
// message's thumbnail and chip. Every image and PDF in it is made up.
//
//   node tests/capture-attachments.mjs --base <url>            KORDLET_SESSION=...  (a demo that is already running)
//   node tests/capture-attachments.mjs --demo <kordlet-demo>   starts that demo, and stops it at the end
//
//   REAL_BACKEND=1   no mocks: the uploads, the stored files and the message go to the controller's own routes
//   (unset)          the three attachment routes (upload, details, file) are served by page.route fixtures, so the
//                    UI can be checked before a controller has them. If the controller refuses the message because
//                    it does not know `attachments` yet, that one answer, and the draft read after it, are
//                    fixtures too, and the receipt says so.
//
// Screenshots and `web-receipt.json` go to KORDLET_EVIDENCE_DIR, and nothing is written anywhere else. A file name
// ends in `-fixture` or `-real` by what rendered it.

import { chromium } from "@playwright/test";
import { spawn } from "node:child_process";
import crypto from "node:crypto";
import fs from "node:fs";
import path from "node:path";
import zlib from "node:zlib";

const args = process.argv.slice(2);
const flag = (name) => {
  const i = args.indexOf(name);
  return i >= 0 ? args[i + 1] : undefined;
};
const REAL = process.env.REAL_BACKEND === "1";
const MODE = REAL ? "real" : "fixture";
const out = process.env.KORDLET_EVIDENCE_DIR ?? "";
if (!out) {
  console.error("KORDLET_EVIDENCE_DIR names the directory the screenshots are written to");
  process.exit(2);
}
fs.mkdirSync(out, { recursive: true });
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

// ------------------------------------------------------------------------------------------------ the demo controller

/** @type {import("node:child_process").ChildProcess | null} */
let demo = null;
let base = flag("--base") ?? process.env.KORDLET_BASE_URL ?? "";
let session = process.env.KORDLET_SESSION ?? "";
let workerToken = process.env.KORDLET_WORKER_TOKEN ?? "";
if (flag("--demo")) {
  demo = spawn(/** @type {string} */ (flag("--demo")), ["--port", "0"], { stdio: ["pipe", "pipe", "inherit"] });
  const first = await new Promise((resolve, reject) => {
    let text = "";
    demo?.stdout?.on("data", (d) => {
      text += d;
      if (text.includes("\n")) resolve(text.split("\n")[0]);
    });
    demo?.on("exit", () => reject(new Error("the demo exited before it was ready")));
    setTimeout(() => reject(new Error("the demo did not start in 60 s")), 60_000);
  });
  const info = JSON.parse(String(first));
  base = info.base_url;
  session = info.session;
  workerToken = info.worker_token ?? "";
}
if (!base || !session) {
  console.error("usage: KORDLET_SESSION=... KORDLET_EVIDENCE_DIR=... node tests/capture-attachments.mjs --base <url> | --demo <kordlet-demo>");
  process.exit(2);
}
const host = new URL(base).hostname;

/** Stops the demo: its standard input closes, and it is killed if it does not leave. */
async function stopDemo() {
  if (!demo) return;
  demo.stdin?.end();
  const left = new Promise((r) => demo?.once("exit", r));
  await Promise.race([left, sleep(5000)]);
  if (demo.exitCode === null) demo.kill("SIGKILL");
}

// ----------------------------------------------------------------------------------------------- made-up files

/** @param {Buffer} buf */
const crc = (buf) => {
  const n = Buffer.alloc(4);
  n.writeUInt32BE(zlib.crc32(buf) >>> 0);
  return n;
};
/** @param {string} type @param {Buffer} data */
const chunk = (type, data) => {
  const len = Buffer.alloc(4);
  len.writeUInt32BE(data.length);
  const body = Buffer.concat([Buffer.from(type, "ascii"), data]);
  return Buffer.concat([len, body, crc(body)]);
};

/** A PNG of a gradient with a sun, w x h, in the given hue. @param {number} w @param {number} h @param {[number, number, number]} tint */
function png(w, h, tint) {
  const raw = Buffer.alloc((w * 3 + 1) * h);
  for (let y = 0; y < h; y++) {
    raw[y * (w * 3 + 1)] = 0;
    for (let x = 0; x < w; x++) {
      const o = y * (w * 3 + 1) + 1 + x * 3;
      const d = Math.hypot(x - w * 0.7, y - h * 0.35) / (h * 0.28);
      const sun = d < 1 ? 1 : 0;
      for (let c = 0; c < 3; c++) {
        const sky = tint[c] * (0.55 + 0.45 * (1 - y / h)) + 30 * (x / w);
        raw[o + c] = Math.min(255, Math.round(sun ? 250 - c * 30 : sky));
      }
    }
  }
  const ihdr = Buffer.alloc(13);
  ihdr.writeUInt32BE(w, 0);
  ihdr.writeUInt32BE(h, 4);
  ihdr[8] = 8;
  ihdr[9] = 2;
  return Buffer.concat([Buffer.from([137, 80, 78, 71, 13, 10, 26, 10]), chunk("IHDR", ihdr), chunk("IDAT", zlib.deflateSync(raw)), chunk("IEND", Buffer.alloc(0))]);
}

/** A one-page PDF with an Info dictionary (so there is metadata to keep). */
function pdf() {
  const objects = [
    "<< /Type /Catalog /Pages 2 0 R >>",
    "<< /Type /Pages /Kids [3 0 R] /Count 1 >>",
    "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 200] /Contents 4 0 R /Resources << /Font << /F1 5 0 R >> >> >>",
    (() => {
      const s = "BT /F1 18 Tf 24 120 Td (Q3 storefront report) Tj ET";
      return `<< /Length ${s.length} >>\nstream\n${s}\nendstream`;
    })(),
    "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>",
    "<< /Title (Q3 storefront report) /Author (Demo Team) /Producer (Kordlet demo) >>",
  ];
  let body = "%PDF-1.4\n";
  const offsets = [];
  objects.forEach((o, i) => {
    offsets.push(body.length);
    body += `${i + 1} 0 obj\n${o}\nendobj\n`;
  });
  const xref = body.length;
  body += `xref\n0 ${objects.length + 1}\n0000000000 65535 f \n${offsets.map((o) => `${String(o).padStart(10, "0")} 00000 n \n`).join("")}`;
  body += `trailer\n<< /Size ${objects.length + 1} /Root 1 0 R /Info 6 0 R >>\nstartxref\n${xref}\n%%EOF\n`;
  return Buffer.from(body, "latin1");
}

const PHOTO = png(640, 400, [70, 120, 200]);
const SKETCH = png(480, 320, [190, 110, 70]);
const PASTED = png(320, 200, [90, 160, 110]);
const DROPPED = png(320, 200, [150, 90, 170]);
const REPORT = pdf();
const isPng = (b) => b.length > 8 && b.subarray(0, 8).equals(Buffer.from([137, 80, 78, 71, 13, 10, 26, 10]));

// ---------------------------------------------------------------------------------------------------- the API

/** @param {string} p @param {any} body @param {"owner" | "worker"} as */
async function call(p, body, as = "owner") {
  const headers = { "content-type": "application/json" };
  if (as === "owner") Object.assign(headers, { cookie: `kordlet_session=${session}`, origin: base });
  else headers.authorization = `Bearer ${workerToken}`;
  const r = await fetch(base + p, { method: "POST", headers, body: JSON.stringify(body) });
  const text = await r.text();
  if (!r.ok) throw new Error(`${p} answered ${r.status}: ${text.slice(0, 300)}`);
  return text ? JSON.parse(text) : null;
}

/** Plays a machine answering the lead agent's round, so the draft can be replied to. Best effort. */
async function settleRound() {
  if (!workerToken) return false;
  for (let i = 0; i < 25; i++) {
    const answer = await call("/api/v1/workers/atlas/claim", {}, "worker").catch(() => null);
    if (answer?.job) {
      const job = answer.job;
      const reply = {
        summary: "Gift cards fit the checkout as one task. Send anything that shows the design you have in mind.",
        questions: [],
        plan: null,
      };
      await call("/api/v1/workers/atlas/complete", { job_id: job.id, lease_token: job.lease_token, result: { ok: true, summary: JSON.stringify(reply), data: {} } }, "worker");
      return true;
    }
    await sleep(200);
  }
  return false;
}

// ------------------------------------------------------------------------------------------------------ fixtures

const stored = /** @type {Map<string, {meta: any, bytes: Buffer}>} */ (new Map());
const fixtureNotes = /** @type {string[]} */ ([]);
/** Uploads named `slow-*` wait here until the script lets them finish. */
let gate = Promise.resolve();
let openGate = () => {};
const hold = () => {
  gate = new Promise((r) => (openGate = r));
};
/** Messages the fixture adds to the draft once the controller refused `attachments`. */
const overlay = /** @type {any[]} */ ([]);
let overlayOn = false;

/** What the server says about an upload, by the rules the contract states. @param {string} draft @param {string} name @param {string} type @param {Buffer} bytes */
function judge(draft, name, type, bytes) {
  const allowed = ["image/png", "image/jpeg", "image/webp", "image/gif", "application/pdf"];
  if (!allowed.includes(type)) return { status: 415, body: { error: `Unsupported attachment type ${type || "(none)"}` } };
  if (bytes.length > 10 * 1024 * 1024) return { status: 413, body: { error: "Attachment is larger than 10 MB" } };
  if (type === "image/png" && !isPng(bytes)) return { status: 400, body: { error: `${name} is not a valid PNG image` } };
  const pdfFile = type === "application/pdf";
  const id = `attachment-${crypto.randomBytes(16).toString("hex")}`;
  const meta = {
    id,
    draft_id: draft,
    project: "storefront",
    name,
    type,
    kind: pdfFile ? "pdf" : "image",
    size: bytes.length,
    sha256: crypto.createHash("sha256").update(bytes).digest("hex"),
    pdf_metadata_kept: pdfFile,
    ...(pdfFile ? { note: "PDF metadata was kept as uploaded." } : {}),
    created_at: new Date().toISOString(),
  };
  stored.set(id, { meta, bytes });
  return { status: 200, body: meta };
}

/** @param {import("@playwright/test").BrowserContext} context */
async function installFixtures(context) {
  await context.route(/\/api\/v1\/brainstorms\/[^/]+\/attachments(\?.*)?$/, async (route) => {
    const req = route.request();
    if (req.method() !== "POST") return route.continue();
    const url = new URL(req.url());
    const draft = decodeURIComponent(url.pathname.split("/")[4]);
    const name = url.searchParams.get("name") ?? "";
    if (name.startsWith("slow-")) await gate;
    const verdict = judge(draft, name, (req.headers()["content-type"] ?? "").split(";")[0], req.postDataBuffer() ?? Buffer.alloc(0));
    await route.fulfill({ status: verdict.status, contentType: "application/json", body: JSON.stringify(verdict.body) });
  });
  await context.route(/\/api\/v1\/brainstorms\/[^/]+\/attachments\/attachment-[0-9a-f]{32}(\/file)?$/, async (route) => {
    const url = new URL(route.request().url());
    const parts = url.pathname.split("/");
    const file = parts.at(-1) === "file";
    const hit = stored.get(file ? parts.at(-2) : parts.at(-1));
    if (!hit) return route.fulfill({ status: 404, contentType: "application/json", body: '{"error":"No such attachment"}' });
    if (file) return route.fulfill({ status: 200, contentType: hit.meta.type, body: hit.bytes });
    return route.fulfill({ status: 200, contentType: "application/json", body: JSON.stringify(hit.meta) });
  });
  // Used only when the controller does not know `attachments` yet: see the header of this file.
  await context.route(/\/api\/v1\/brainstorms\/[^/]+$/, async (route) => {
    if (!overlayOn || route.request().method() !== "GET") return route.continue();
    const real = await route.fetch();
    await route.fulfill({ response: real, json: patched(await real.json()) });
  });
  await context.route(/\/api\/v1\/brainstorms\/[^/]+\/messages$/, async (route) => {
    if (route.request().method() !== "POST") return route.continue();
    const body = JSON.parse(route.request().postData() ?? "{}");
    const real = await route.fetch();
    if (real.status() < 400 || !Array.isArray(body.attachments)) return route.fulfill({ response: real });
    const said = await real.text();
    overlayOn = true;
    fixtureNotes.push(`the message route answered ${real.status()} (${said.slice(0, 80)}), so the sent message and the draft read after it are fixtures`);
    const refs = body.attachments.map((id) => {
      const { meta } = stored.get(id) ?? { meta: {} };
      return { id, name: meta.name, type: meta.type, kind: meta.kind, size: meta.size, sha256: meta.sha256 };
    });
    overlay.push({ id: `msg-${overlay.length + 1}`, role: "user", text: body.text, created_at: new Date().toISOString(), attachments: refs });
    const draftUrl = route.request().url().replace(/\/messages$/, "");
    const draft = await (await context.request.get(draftUrl)).json();
    await route.fulfill({ status: 200, contentType: "application/json", body: JSON.stringify(patched(draft)) });
  });
}

/** The real draft with the fixture's message on it, and ready for a reply. @param {any} draft */
function patched(draft) {
  const next = { ...draft, status: draft.status === "thinking" ? "ready" : draft.status, messages: [...(draft.messages ?? []), ...overlay] };
  if (next.status === "ready") delete next.active_job;
  return next;
}

// ------------------------------------------------------------------------------------------------------- the run

const shots = /** @type {{file: string, mode: string, what: string}[]} */ ([]);
/** @param {import("@playwright/test").Locator} target @param {string} name @param {string} what */
async function shoot(target, name, what) {
  const file = `web-${name}-${MODE}.png`;
  await target.screenshot({ path: path.join(out, file) });
  shots.push({ file, mode: MODE, what });
  console.log(`shot ${file}`);
}

const browser = await chromium.launch({ headless: true });
let failure = null;
try {
  const context = await browser.newContext({ viewport: { width: 1280, height: 860 }, deviceScaleFactor: 2, locale: "en-US", timezoneId: "UTC", colorScheme: "light" });
  await context.addCookies([{ name: "kordlet_session", value: session, domain: host, path: "/" }]);
  if (!REAL) await installFixtures(context);

  // A conversation to reply to: the demo has none, so the owner starts one over the API.
  const draft = await call("/api/v1/brainstorms", { project: "storefront", idea: "Add gift cards to the storefront checkout" });
  const settled = await settleRound();
  // Without a machine to answer, the fixture run shows the draft as ready for a reply.
  if (!REAL && !settled) overlayOn = true;
  console.log(`draft ${draft.id}; a round was ${settled ? "answered by a demo machine" : "left waiting"}`);

  const page = await context.newPage();
  await page.goto(`${base}/app/`);
  await page.waitForSelector('#app[data-state="ready"]');
  await page.locator('nav [data-go="brainstorm"]').click();
  const panel = page.locator(".bs-panel:not([hidden])");
  await panel.waitFor();
  await page.locator(".bs-item", { hasText: "gift cards" }).first().click();
  const composer = panel.locator(".bs-composer");
  const send = panel.getByRole("button", { name: "Send", exact: true });
  const input = panel.getByLabel("Reply to the lead agent");
  const items = panel.locator(".att-item");
  const picker = panel.locator(".att-input");
  await page.waitForTimeout(800);

  // (a) the composer, empty.
  if (await panel.locator(".msg").count() === 0) throw new Error("the conversation shows no message");
  await shoot(panel, "composer-empty", "The reply composer with no attachments: an Attach button beside the box and the conversation above it.");

  // Picker: an image and a PDF; one more, named slow-, that the fixture keeps uploading until it is told to finish.
  if (!REAL) hold();
  await picker.setInputFiles([
    { name: "storefront-mockup.png", mimeType: "image/png", buffer: PHOTO },
    { name: "q3-report.pdf", mimeType: "application/pdf", buffer: REPORT },
  ]);
  await items.filter({ hasText: "q3-report.pdf" }).locator('[data-state="done"], .att-status:text("Ready")').first().waitFor({ timeout: 15_000 });
  if (!(await items.filter({ hasText: "q3-report.pdf" }).locator(".att-note").textContent())?.includes("PDF metadata was kept")) {
    throw new Error("the PDF chip does not carry the note that its metadata was kept");
  }
  await picker.setInputFiles([{ name: REAL ? "sketch.png" : "slow-sketch.png", mimeType: "image/png", buffer: SKETCH }]);
  await items.filter({ hasText: "sketch.png" }).waitFor();

  // Send is held while an upload is in flight (in the fixture run the slow one is held open on purpose).
  if (!REAL) {
    await input.fill("Here is the mockup and the Q3 report.");
    if (!(await send.isDisabled())) throw new Error("Send is enabled while an upload is in flight");
    if (!(await composer.locator(".bs-hint").textContent())?.includes("Wait for the uploads")) throw new Error("no hint says why Send is held");
  }

  // (b) an image thumbnail and a PDF chip, with the third still uploading in the fixture run.
  await shoot(panel, "composer-pending", REAL
    ? "Reply composer holding an image thumbnail and a PDF chip with the note that its metadata was kept; every upload went to the controller."
    : "Reply composer holding an image thumbnail, a PDF chip with the note that its metadata was kept, and a third image still uploading (Send is held).");
  openGate();
  await items.filter({ hasText: "sketch.png" }).locator(".att-status", { hasText: "Ready" }).waitFor({ timeout: 15_000 });
  await items.filter({ hasText: "sketch.png" }).getByRole("button", { name: /^Remove / }).click();

  // Paste and drop: each adds an item, which is removed again.
  await input.focus();
  await page.evaluate((b64) => {
    const dt = new DataTransfer();
    dt.items.add(new File([Uint8Array.from(atob(b64), (c) => c.charCodeAt(0))], "image.png", { type: "image/png" }));
    document.activeElement?.dispatchEvent(new ClipboardEvent("paste", { clipboardData: dt, bubbles: true, cancelable: true }));
  }, PASTED.toString("base64"));
  await items.filter({ hasText: "pasted-image-1.png" }).locator(".att-status", { hasText: "Ready" }).waitFor({ timeout: 15_000 });
  await items.filter({ hasText: "pasted-image-1.png" }).getByRole("button", { name: /^Remove / }).click();
  await page.evaluate((b64) => {
    const dt = new DataTransfer();
    dt.items.add(new File([Uint8Array.from(atob(b64), (c) => c.charCodeAt(0))], "dropped-photo.png", { type: "image/png" }));
    const zone = /** @type {HTMLElement} */ (document.querySelector(".bs-panel:not([hidden]) .bs-chat"));
    for (const type of ["dragenter", "dragover", "drop"]) zone.dispatchEvent(new DragEvent(type, { dataTransfer: dt, bubbles: true, cancelable: true }));
  }, DROPPED.toString("base64"));
  await items.filter({ hasText: "dropped-photo.png" }).locator(".att-status", { hasText: "Ready" }).waitFor({ timeout: 15_000 });
  await items.filter({ hasText: "dropped-photo.png" }).getByRole("button", { name: /^Remove / }).click();
  if ((await items.count()) !== 2) throw new Error(`expected 2 attachments after paste and drop, found ${await items.count()}`);

  // (c) errors: two refused in the browser (a type and a size) and one the server refuses (a PNG that is not one).
  await picker.setInputFiles([
    { name: "meeting-notes.docx", mimeType: "application/vnd.openxmlformats-officedocument.wordprocessingml.document", buffer: Buffer.from("not an image") },
    { name: "whole-site-recording.png", mimeType: "image/png", buffer: Buffer.alloc(11 * 1024 * 1024, 1) },
    { name: "corrupt-screenshot.png", mimeType: "image/png", buffer: Buffer.from("this is text, not a PNG") },
  ]);
  const failed = items.filter({ hasText: "corrupt-screenshot.png" });
  await failed.locator(".att-error").waitFor({ timeout: 15_000 });
  const alerts = await composer.locator(".att-problem").allTextContents();
  if (alerts.length !== 2 || !/only PNG/.test(alerts[0]) || !/limit is 10 MB/.test(alerts[1])) throw new Error(`unexpected client-side refusals: ${JSON.stringify(alerts)}`);
  if (!(await send.isDisabled())) throw new Error("Send is enabled while an upload has failed");
  await shoot(panel, "composer-error", "Two files refused by the browser (type, size) in a red alert, and one upload the server refused, with its message, Retry and Remove; Send is held.");

  // Remove the failed one: Send is free again; write the message and send it.
  await failed.getByRole("button", { name: /^Remove / }).click();
  await composer.getByRole("button", { name: "Dismiss" }).click();
  await input.fill("Here is the mockup and the Q3 report. Can the plan cover this layout?");
  if (await send.isDisabled()) throw new Error("Send is still disabled with every upload ready");
  const sendRequest = page.waitForRequest((r) => r.method() === "POST" && /\/messages$/.test(r.url()));
  await send.click();
  const posted = JSON.parse((await sendRequest).postData() ?? "{}");
  if (!Array.isArray(posted.attachments) || posted.attachments.length !== 2 || !posted.attachments.every((id) => /^attachment-[0-9a-f]{32}$/.test(id))) {
    throw new Error(`the message did not carry the two attachment ids: ${JSON.stringify(posted)}`);
  }

  // (d) the sent message.
  const sentThumb = panel.locator(".sent-image img");
  await sentThumb.first().waitFor({ timeout: 15_000 });
  await page.waitForFunction(() => [...document.querySelectorAll(".sent-image img")].every((i) => /** @type {HTMLImageElement} */ (i).naturalWidth > 0));
  if ((await panel.locator(".sent-chip").count()) < 1) throw new Error("the sent message shows no PDF chip");
  if ((await items.count()) !== 0) throw new Error("the composer still holds attachments after the send");
  await panel.locator(".bs-log").evaluate((n) => n.scrollTo(0, n.scrollHeight));
  await shoot(panel, "message-sent", "The sent message in the conversation: the image as a thumbnail fetched with the session, and the PDF as a chip with its name and size. The composer below is empty again.");

  // The chip opens the file in a new tab through a blob URL.
  const popup = page.waitForEvent("popup", { timeout: 15_000 });
  await panel.locator(".sent-chip").first().click();
  const tab = await popup;
  await tab.waitForURL(/^blob:/, { timeout: 15_000 });
  await tab.close();

  // (e) the drop zone, in dark mode, with files being dragged over it.
  await page.emulateMedia({ colorScheme: "dark" });
  await picker.setInputFiles([{ name: "checkout-flow.png", mimeType: "image/png", buffer: PHOTO }, { name: "q3-report.pdf", mimeType: "application/pdf", buffer: REPORT }]);
  await items.filter({ hasText: "q3-report.pdf" }).locator(".att-status", { hasText: "Ready" }).waitFor({ timeout: 15_000 });
  await page.evaluate(() => {
    const dt = new DataTransfer();
    dt.items.add(new File(["x"], "more.png", { type: "image/png" }));
    document.querySelector(".bs-panel:not([hidden]) .bs-chat")?.dispatchEvent(new DragEvent("dragenter", { dataTransfer: dt, bubbles: true, cancelable: true }));
  });
  if (!(await panel.locator(".bs-chat.is-dragover").count())) throw new Error("the drop zone shows no dragover state");
  await shoot(panel, "composer-dragover-dark", "Dark mode: files dragged over the conversation show a dashed drop zone, with two attachments already ready in the composer.");

  fs.writeFileSync(path.join(out, "web-receipt.json"), JSON.stringify({ shots, ...(fixtureNotes.length ? { notes: fixtureNotes } : {}) }, null, 2) + "\n");
  console.log(`wrote ${shots.length} screenshots and web-receipt.json to ${out} (${MODE})`);
} catch (e) {
  failure = e;
} finally {
  await browser.close().catch(() => {});
  await stopDemo();
}
if (failure) {
  console.error(failure);
  process.exit(1);
}
