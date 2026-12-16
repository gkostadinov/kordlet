// Screenshots of a card's Attachments area and of the run history's "Attachments the steps received", against a
// running controller (the seeded `kordlet-demo`, or any controller with a card). It drives the real UI as it goes:
// picks a file, pins and unpins it, asks for a removal and keeps it, shows a refused upload, and looks at the page on
// a wide and a narrow screen. Every image in it is made up. It never stops or starts a controller.
//
//   KORDLET_EVIDENCE_DIR=/tmp/shots node tests/capture-card-attachments.mjs --demo <kordlet-demo>
//   KORDLET_SESSION=... KORDLET_EVIDENCE_DIR=/tmp/shots node tests/capture-card-attachments.mjs --base <url> [--card <card id>]
//
//   --base / KORDLET_BASE_URL   the controller's address
//   KORDLET_SESSION             the owner's session cookie value (as capture-attachments.mjs takes it)
//   --card / KORDLET_CARD       the card to open; the first card the controller lists when absent. Pick one that has
//                               run steps to see the history, and a backend with CARD-ATTACH-01 for the routes.
//   --demo                    starts an isolated seeded loopback controller, and stops it at the end
//   KORDLET_EVIDENCE_DIR       two PNGs and a JSON receipt are written here, nowhere else; actual app renders of fixtures
//
// The file it attaches is added to the card and, unless KEEP=1, removed again at the end.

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
const out = process.env.KORDLET_EVIDENCE_DIR ?? "";
if (!out || (!flag("--demo") && (!base || !session))) {
  console.error("usage: KORDLET_EVIDENCE_DIR=... node tests/capture-card-attachments.mjs --demo <kordlet-demo> | --base <url> [--card <id>]");
  process.exit(2);
}
fs.mkdirSync(out, { recursive: true });
const receipt = { render: "actual web app against local controller", data: flag("--demo") ? "invented attachment and card fixtures" : "supplied controller data", steps: [], notes: [], screenshots: ["01-web-card.png", "02-web-history.png"] };
const note = (text) => receipt.notes.push(text);
const check = (ok, text) => {
  receipt.steps.push({ ok: !!ok, text });
  if (!ok) console.error(`FAILED: ${text}`);
};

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
  const headers = { cookie: `kordlet_session=${session}`, origin: base };
  let cardId = flag("--card") ?? process.env.KORDLET_CARD ?? (demo ? "card-csv" : "");
  if (!cardId) {
    const r = await fetch(`${base}/api/v2/cards?limit=1`, { headers });
    cardId = (await r.json())?.items?.[0]?.id ?? "";
  }
  if (!cardId) throw new Error("the controller lists no card; create one or pass --card");
  browser = await chromium.launch({ headless: true });
  const context = await browser.newContext({ viewport: { width: 1280, height: 900 }, deviceScaleFactor: 2, locale: "en-US", timezoneId: "UTC", colorScheme: "light" });
  await context.addCookies([{ name: "kordlet_session", value: session, domain: host, path: "/" }]);
  const page = await context.newPage();
  await page.goto(`${base}/app/#card/${encodeURIComponent(cardId)}`);
  const area = page.locator(".card-atts");
  await area.waitFor({ timeout: 20_000 });
  const shot = async (name, locator) => locator.screenshot({ path: path.join(out, name) });
  if (demo) await area.locator(".card-att").nth(3).waitFor({ timeout: 20_000 });
  await page.waitForFunction(() => [...document.querySelectorAll(".card-att img")].every((img) => img.complete && img.naturalWidth > 0));
  if (demo) {
    check(await area.getByText("Inherited from the brainstorm", { exact: false }).count() === 2, "inherited fixtures are listed");
    check(await area.getByText("Attached here", { exact: false }).count() === 2, "direct fixtures are listed");
    check(await area.locator('.card-att[data-pinned="false"]').count() === 2, "unpinned fixtures are listed");
  }

  // A refused file: a made-up text file declared as PNG is refused by the page itself (type), nothing is sent.
  const picker = page.locator(".card-atts .att-input");
  await picker.setInputFiles({ name: "notes.txt", mimeType: "text/plain", buffer: Buffer.from("not an image") });
  check(await page.locator(".card-atts .att-problem").first().isVisible(), "an unsupported file is refused before upload with a sentence");

  // A good file.
  const name = `capture-${Date.now()}.png`;
  await picker.setInputFiles({ name, mimeType: "image/png", buffer: png(320, 200) });
  const row = page.locator(".card-att", { hasText: name });
  try {
    await row.waitFor({ timeout: 20_000 });
    await row.locator("img").waitFor({ timeout: 20_000 });
    check(true, "the attached file is listed with its preview");
    check((await row.getAttribute("data-pinned")) === "true", "a new attachment is pinned");
    check(/Attached here/.test((await row.textContent()) ?? ""), "its source says it was attached here");

    await row.getByRole("button", { name: /^Unpin/ }).click();
    await page.locator(`.card-att[data-pinned="false"]`, { hasText: name }).waitFor({ timeout: 10_000 });
    check(true, "Unpin shows the file as not pinned");
    await row.getByRole("button", { name: /^Pin/ }).click();
    await page.locator(`.card-att[data-pinned="true"]`, { hasText: name }).waitFor({ timeout: 10_000 });

    await row.getByRole("button", { name: `Remove ${name}` }).click();
    check(await row.locator(".card-att-ask").isVisible(), "Remove asks in place");
    await row.getByRole("button", { name: "Keep" }).click();
    check((await row.locator(".card-att-ask").count()) === 0, "Keep closes the question and keeps the file");
  } catch (e) {
    check(false, `the attach flow did not complete: ${e instanceof Error ? e.message : e}`);
    note("the controller may lack the card attachment routes (CARD-ATTACH-01 backend)");
  }

  // Narrow-screen containment is checked as well as the two reviewable desktop captures.
  await page.setViewportSize({ width: 390, height: 800 });
  check(await area.evaluate((el) => el.scrollWidth <= el.clientWidth), "the attachment area fits a narrow screen");

  if (process.env.KEEP !== "1" && (await row.count())) {
    await page.setViewportSize({ width: 1280, height: 900 });
    await row.getByRole("button", { name: `Remove ${name}` }).click();
    await row.locator(".card-att-confirm").click();
    await row.waitFor({ state: "detached", timeout: 10_000 });
    check(true, "the temporary uploaded file was removed again");
  }
  await page.setViewportSize({ width: 1280, height: 900 });
  await page.waitForFunction(() => [...document.querySelectorAll(".card-att img")].every((img) => img.complete && img.naturalWidth > 0));
  await shot("01-web-card.png", area);
  const received = page.locator(".step-atts");
  await received.waitFor({ state: "visible", timeout: 10_000 });
  await shot("02-web-history.png", received);
  check(await received.locator("li").count() >= 2, "the run history lists the files each step received");
} catch (e) {
  check(false, e instanceof Error ? e.message : String(e));
} finally {
  await browser?.close();
  await stopDemo();
  fs.writeFileSync(path.join(out, "04-web-receipt.json"), JSON.stringify(receipt, null, 2));
}
console.log(JSON.stringify(receipt, null, 2));
process.exit(receipt.steps.every((s) => s.ok) ? 0 : 1);
