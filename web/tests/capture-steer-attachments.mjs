// Screenshots of steering with files, against a running controller (the seeded `kordlet-demo`, or any controller whose
// card has a running step). It drives the real UI: attaches an image and a PDF in the steer composer (not sent), then
// looks at the transcript of the running step: a delivered steer with an image thumbnail and a PDF chip, and a
// rejected steer with its reason. Every file in it is made up. It never stops or starts a controller but its own demo.
//
//   KORDLET_EVIDENCE_DIR=/tmp/shots node tests/capture-steer-attachments.mjs --demo <kordlet-demo>
//   KORDLET_SESSION=... KORDLET_EVIDENCE_DIR=/tmp/shots node tests/capture-steer-attachments.mjs --base <url> [--card <card id>]
//
//   --demo <binary>            starts an isolated seeded loopback controller (target/debug/kordlet-demo), stops it at the end;
//                              the card is `card-contrast` ("Fix the Save button contrast"), whose running implement step
//                              holds the two steers
//   --base / KORDLET_BASE_URL  a local controller's address; KORDLET_SESSION its owner session cookie value
//   --card / KORDLET_CARD      the card to open (default card-contrast with --demo)
//   KORDLET_EVIDENCE_DIR       three PNGs and a JSON receipt are written here (default: ./steer-attachments-evidence)
//
// Needs @playwright/test and its Chromium (`cd web && npm ci && npx playwright install chromium`). Run only against a
// local kordlet-demo.

import { chromium } from "@playwright/test";
import { spawn } from "node:child_process";
import fs from "node:fs";
import path from "node:path";
import zlib from "node:zlib";

const args = process.argv.slice(2);
const flag = (name) => {
  const i = args.indexOf(name);
  return i >= 0 ? args[i + 1] : undefined;
};
let base = flag("--base") ?? process.env.KORDLET_BASE_URL ?? "";
let session = process.env.KORDLET_SESSION ?? "";
const out = process.env.KORDLET_EVIDENCE_DIR || "steer-attachments-evidence";
if (!flag("--demo") && (!base || !session)) {
  console.error("usage: KORDLET_EVIDENCE_DIR=... node tests/capture-steer-attachments.mjs --demo <kordlet-demo> | --base <url> [--card <id>]");
  process.exit(2);
}
fs.mkdirSync(out, { recursive: true });
const receipt = { render: "actual web app against local controller", data: "invented card, steer and attachment fixtures", steps: [], notes: [], screenshots: ["01-steer-composer.png", "02-steer-bubble-files.png", "03-steer-rejected.png"] };
const check = (ok, text) => {
  receipt.steps.push({ ok: !!ok, text });
  if (!ok) console.error(`FAILED: ${text}`);
};

/** A minimal one-page PDF. */
const pdf = () => Buffer.from("%PDF-1.4\n1 0 obj<</Type/Catalog/Pages 2 0 R>>endobj\n2 0 obj<</Type/Pages/Kids[3 0 R]/Count 1>>endobj\n3 0 obj<</Type/Page/Parent 2 0 R/MediaBox[0 0 200 200]>>endobj\ntrailer<</Root 1 0 R>>\n%%EOF\n");

/** A small PNG of a gradient. */
function png(w, h) {
  const crc = (buf) => {
    const n = Buffer.alloc(4);
    n.writeUInt32BE(zlib.crc32(buf) >>> 0);
    return n;
  };
  const chunk = (type, data) => {
    const len = Buffer.alloc(4);
    len.writeUInt32BE(data.length);
    const body = Buffer.concat([Buffer.from(type, "ascii"), data]);
    return Buffer.concat([len, body, crc(body)]);
  };
  const raw = Buffer.alloc((w * 3 + 1) * h);
  for (let y = 0; y < h; y++) for (let x = 0; x < w; x++) {
    const o = y * (w * 3 + 1) + 1 + x * 3;
    raw[o] = 40 + (x * 200) / w;
    raw[o + 1] = 90 + (y * 120) / h;
    raw[o + 2] = 200 - (x * 100) / w;
  }
  const ihdr = Buffer.alloc(13);
  ihdr.writeUInt32BE(w, 0);
  ihdr.writeUInt32BE(h, 4);
  ihdr[8] = 8;
  ihdr[9] = 2;
  return Buffer.concat([Buffer.from([137, 80, 78, 71, 13, 10, 26, 10]), chunk("IHDR", ihdr), chunk("IDAT", zlib.deflateSync(raw)), chunk("IEND", Buffer.alloc(0))]);
}


let demo;
let browser;
const wait = (ms) => new Promise((resolve) => setTimeout(resolve, ms));
async function stopDemo() {
  if (!demo || demo.exitCode !== null) return;
  const left = new Promise((resolve) => demo.once("exit", resolve));
  demo.stdin.end();
  await Promise.race([left, wait(5_000)]);
  if (demo.exitCode === null) {
    demo.kill("SIGKILL");
    await Promise.race([left, wait(5_000)]);
  }
  check(demo.exitCode !== null || demo.signalCode !== null, "the isolated demo stopped");
}
try {
  if (flag("--demo")) {
    demo = spawn(flag("--demo"), ["--port", "0"], { stdio: ["pipe", "pipe", "inherit"] });
    const first = await new Promise((resolve, reject) => {
      let text = "";
      const timer = setTimeout(() => reject(new Error("the demo did not start in 30 s")), 30_000);
      const fail = () => { clearTimeout(timer); reject(new Error("the demo exited before it was ready")); };
      demo.once("exit", fail);
      demo.once("error", fail);
      demo.stdout.on("data", (d) => {
        text += d;
        if (text.includes("\n")) {
          clearTimeout(timer);
          demo.removeListener("exit", fail);
          demo.removeListener("error", fail);
          resolve(text.split("\n")[0]);
        }
      });
    });
    // This isolated demo's generated session stays in memory and is never placed in the receipt or logs.
    const info = JSON.parse(String(first));
    base = info.base_url;
    session = info.session;
  }
  const host = new URL(base).hostname;
  const cardId = flag("--card") ?? process.env.KORDLET_CARD ?? "card-contrast";
  browser = await chromium.launch({ headless: true });
  const context = await browser.newContext({ viewport: { width: 1280, height: 1000 }, deviceScaleFactor: 2, locale: "en-US", timezoneId: "UTC", colorScheme: "light" });
  await context.addCookies([{ name: "kordlet_session", value: session, domain: host, path: "/" }]);
  const page = await context.newPage();
  await page.goto(`${base}/app/#card/${encodeURIComponent(cardId)}`);
  const form = page.locator("form.steer");
  await form.waitFor({ timeout: 20_000 });
  // The composer is on once the running step is known.
  await page.waitForFunction(() => !document.querySelector("form.steer textarea")?.disabled, null, { timeout: 20_000 });
  const shot = (name, locator) => locator.screenshot({ path: path.join(out, name) });

  // (a) The composer with an image and a PDF attached, not sent.
  await form.locator("textarea").fill("The button still looks like this \u2014 make the text readable on the blue background.");
  await form.locator(".att-input").setInputFiles([
    { name: "button.png", mimeType: "image/png", buffer: png(320, 200) },
    { name: "spec.pdf", mimeType: "application/pdf", buffer: pdf() },
  ]);
  const strip = form.locator(".steer-files .steer-file");
  await strip.nth(1).waitFor({ timeout: 10_000 });
  await page.waitForFunction(() => [...document.querySelectorAll(".steer-files img")].every((img) => img.complete && img.naturalWidth > 0));
  check((await strip.count()) === 2, "two files are pending in the composer");
  check((await form.locator(".steer-file-pdf").count()) === 1 && (await form.locator(".steer-file-image").count()) === 1, "an image and a PDF are pending");
  await shot("01-steer-composer.png", form);

  // (b) The delivered steer in the transcript: a thumbnail and a PDF chip.
  const applied = page.locator(".tx-user.applied", { hasText: "The button still looks like this" }).first();
  await applied.waitFor({ timeout: 20_000 });
  await applied.scrollIntoViewIfNeeded();
  await applied.locator(".sent-thumb").first().waitFor({ timeout: 10_000 });
  await applied.locator(".sent-chip").first().waitFor({ timeout: 10_000 });
  await page.waitForFunction(() => [...document.querySelectorAll(".tx-user-attachments img")].every((img) => img.complete && img.naturalWidth > 0));
  check((await applied.locator(".sent-thumb").count()) >= 1 && (await applied.locator(".sent-chip").count()) >= 1, "the steer shows an image thumbnail and a PDF chip");
  await shot("02-steer-bubble-files.png", applied);

  // (c) The rejected steer with its reason.
  const rejected = page.locator(".tx-user.rejected").first();
  await rejected.waitFor({ timeout: 10_000 });
  await rejected.scrollIntoViewIfNeeded();
  await page.waitForFunction(() => [...document.querySelectorAll(".tx-user.rejected img")].every((img) => img.complete && img.naturalWidth > 0));
  check(/Not delivered/.test((await rejected.locator(".tx-user-status").textContent()) ?? "") && /attachment unavailable/.test((await rejected.textContent()) ?? ""), "the rejected steer shows its status and reason");
  await shot("03-steer-rejected.png", rejected);
} catch (e) {
  check(false, e instanceof Error ? e.message : String(e));
} finally {
  await browser?.close();
  await stopDemo();
  fs.writeFileSync(path.join(out, "04-steer-receipt.json"), JSON.stringify(receipt, null, 2));
}
console.log(JSON.stringify(receipt, null, 2));
process.exit(receipt.steps.every((s) => s.ok) ? 0 : 1);
