// The README's screenshots, GIF and video, captured from the seeded demo controller (`cargo xtask demo`, which starts
// `kordlet-demo` and runs this script). Every project, card, machine and transcript in it is made up.
//
//   node tests/capture-demo.mjs --base <url> --out <dir>   capture every asset into <dir>
//   node tests/capture-demo.mjs --base <url> --open        open mission control in a browser window instead
//
// The owner session comes from KORDLET_SESSION and the demo machine's worker token from KORDLET_WORKER_TOKEN. A card
// moves through the lanes the way a worker moves it: this script claims each stage's job as machine `atlas` over the
// worker API, completes it, and moves the card on as the owner. The GIF and the MP4 are made from Playwright's
// recordings with ffmpeg.

import { chromium } from "@playwright/test";
import { spawnSync } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";

const args = process.argv.slice(2);
const flag = (name) => {
  const i = args.indexOf(name);
  return i >= 0 ? args[i + 1] : undefined;
};
const base = flag("--base") ?? "";
const out = path.resolve(flag("--out") ?? "../docs/assets");
const open = args.includes("--open");
const session = process.env.KORDLET_SESSION ?? "";
const workerToken = process.env.KORDLET_WORKER_TOKEN ?? "";
if (!base || !session) {
  console.error("usage: KORDLET_SESSION=... KORDLET_WORKER_TOKEN=... node tests/capture-demo.mjs --base <url> [--out <dir> | --open]");
  process.exit(2);
}
const host = new URL(base).hostname;
const WIDTH = 1440;
const HEIGHT = 900;
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

// ---------------------------------------------------------------------------------------------- the API, as a worker

/** @param {string} p @param {any} body @param {"owner" | "worker"} as */
async function call(p, body, as) {
  const headers = { "content-type": "application/json" };
  if (as === "owner") Object.assign(headers, { cookie: `kordlet_session=${session}`, origin: base });
  else headers.authorization = `Bearer ${workerToken}`;
  const r = await fetch(base + p, { method: "POST", headers, body: JSON.stringify(body) });
  const text = await r.text();
  if (!r.ok) throw new Error(`${p} answered ${r.status}: ${text.slice(0, 300)}`);
  return text ? JSON.parse(text) : null;
}

const git = { git: { base_commit: "a".repeat(40), head: "a".repeat(40) } };
const RESULTS = {
  plan: {
    ok: true,
    summary: JSON.stringify({
      summary: "Plan",
      tasks: [{ id: "t1", title: "Do it", prompt: "Implement the plan", harness: "claude", depends_on: [] }],
    }),
    data: git,
  },
  implement: { ok: true, summary: "Implemented and committed", data: git },
  test: { ok: true, summary: "All tests pass", data: { ...git, commands: [{ argv: ["make", "test"], returncode: 0 }] } },
  review: { ok: true, summary: JSON.stringify({ approved: true, summary: "Reviewed the exact tested commit" }), data: git },
};
const NEXT = { plan: "implement", implement: "test", test: "review", review: "done" };

/** Claims the job a stage queued, waiting for it to be queued. */
async function claim(stage) {
  for (let i = 0; i < 50; i++) {
    const answer = await call("/api/v1/workers/atlas/claim", {}, "worker");
    if (answer?.job) {
      if (answer.job.stage !== stage) throw new Error(`claimed a ${answer.job.stage} job, expected ${stage}`);
      return answer.job;
    }
    await sleep(200);
  }
  throw new Error(`no ${stage} job was queued`);
}

/**
 * Moves a card from To do to Done, one stage at a time: queued, then working, then the next lane.
 * @param {string} card @param {{queued: number, working: number}} pace milliseconds to hold each state
 * @param {(stage: string) => Promise<void>} [onStage]
 */
async function moveThrough(card, pace, onStage = async () => {}) {
  await call(`/api/v1/cards/${card}/move`, { lane: "plan" }, "owner");
  for (const stage of ["plan", "implement", "test", "review"]) {
    await onStage(stage);
    await sleep(pace.queued);
    const job = await claim(stage);
    await sleep(pace.working);
    await call("/api/v1/workers/atlas/complete", { job_id: job.id, lease_token: job.lease_token, result: RESULTS[stage] }, "worker");
    await call(`/api/v1/cards/${card}/move`, { lane: NEXT[stage] }, "owner");
  }
  await onStage("done");
}

// ---------------------------------------------------------------------------------------------- the browser

const browser = await chromium.launch({ headless: !open });

/** A signed-in context. @param {import("@playwright/test").BrowserContextOptions} [o] */
async function signedIn(o = {}) {
  const context = await browser.newContext({
    viewport: { width: WIDTH, height: HEIGHT },
    locale: "en-US",
    timezoneId: "UTC",
    colorScheme: "light",
    ...o,
  });
  await context.addCookies([{ name: "kordlet_session", value: session, domain: host, path: "/" }]);
  const page = await context.newPage();
  await page.goto(`${base}/app/`);
  await page.waitForSelector('#app[data-state="ready"]');
  return { context, page };
}

/** @param {import("@playwright/test").Page} page @param {string} area */
async function go(page, area) {
  await page.locator(`nav [data-go="${area}"]`).click();
  await page.waitForTimeout(600);
}

/** Goes to an area with the caption that belongs to it: the old caption leaves before the page changes. */
async function scene(page, area, text) {
  await caption(page, "");
  await go(page, area);
  await caption(page, text);
}

/** Puts a caption at the bottom of the page, for the video. @param {import("@playwright/test").Page} page */
async function caption(page, text) {
  await page.evaluate((t) => {
    let node = document.getElementById("demo-caption");
    if (!node) {
      node = document.createElement("div");
      node.id = "demo-caption";
      node.style.cssText =
        "position:fixed;left:50%;bottom:28px;transform:translateX(-50%);z-index:9999;padding:10px 18px;" +
        "border-radius:10px;background:rgba(20,20,30,.86);color:#fff;font:600 17px/1.3 system-ui,sans-serif;" +
        "box-shadow:0 6px 24px rgba(0,0,0,.25);pointer-events:none;transition:opacity .3s";
      document.body.append(node);
    }
    node.textContent = t;
    node.style.opacity = t ? "1" : "0";
  }, text);
}

/**
 * Rings the card that moves, so the eye follows it. The recording contexts bypass the page's CSP for this style and
 * the caption; the screenshots are taken without either. @param {import("@playwright/test").Page} page
 */
async function ring(page, card) {
  await page.addStyleTag({
    content: `[data-card="${card}"]{box-shadow:0 0 0 3px #6d5ce8,0 8px 24px rgba(109,92,232,.25)!important;transition:box-shadow .2s}`,
  });
}

/** Closes the open card page. @param {import("@playwright/test").Page} page */
async function closeCard(page) {
  const close = page.locator(".card-page .close");
  if (await close.isVisible()) await close.click();
  await page.waitForTimeout(300);
}

function ffmpeg(...a) {
  const r = spawnSync("ffmpeg", ["-hide_banner", "-loglevel", "error", "-y", ...a], { stdio: "inherit" });
  if (r.status !== 0) throw new Error(`ffmpeg ${a.join(" ")} failed`);
}

if (open) {
  const { page } = await signedIn();
  console.log(`Mission control is open at ${base}/app/ — close the window to stop the demo.`);
  await page.waitForEvent("close", { timeout: 0 });
  await browser.close();
  process.exit(0);
}

fs.mkdirSync(out, { recursive: true });
const shot = (page, name, o = {}) => page.screenshot({ path: path.join(out, name), ...o });

// 1. Screenshots, at twice the pixel density, before anything changes the seeded state.
{
  const { context, page } = await signedIn({ deviceScaleFactor: 2 });
  await go(page, "board");
  await shot(page, "board.png", { clip: { x: 0, y: 0, width: WIDTH, height: 500 } });

  await page.locator('[data-lane="implement"] .card', { hasText: "Export invoices as CSV" }).click();
  await page.locator(".card-page .tx-list .tx-entry").first().waitFor();
  await page.waitForTimeout(800);
  // The opening of the session, not just its tail: the plan, a reasoning step and the first tool calls.
  await page.locator(".card-page .tx-scroll").evaluate((n) => n.scrollTo(0, 0));
  await page.locator(".card-page .tx-reason").first().evaluate((n) => n.setAttribute("open", ""));
  await page.waitForTimeout(300);
  await shot(page, "card.png");
  await closeCard(page);

  await go(page, "inbox");
  await shot(page, "needs-you.png", { clip: { x: 0, y: 0, width: WIDTH, height: 420 } });
  await go(page, "approvals");
  await shot(page, "approvals.png", { clip: { x: 0, y: 0, width: 940, height: 620 } });
  await go(page, "machines");
  await shot(page, "machines.png", { clip: { x: 0, y: 0, width: 1090, height: 506 } });
  await go(page, "chat");
  await page.getByLabel("Message").fill("How is it going?");
  await page.getByLabel("Message").press("Enter");
  await page.locator(".msg-hub").last().waitFor();
  await page.waitForTimeout(500);
  await shot(page, "chat.png", { clip: { x: 0, y: 0, width: WIDTH, height: 474 } });
  await context.close();
}

const scratch = fs.mkdtempSync(path.join(os.tmpdir(), "kordlet-demo-"));

// 2. The GIF: one card from To do to Done on the board, cropped to the lanes.
{
  const { context, page } = await signedIn({ bypassCSP: true, recordVideo: { dir: scratch, size: { width: WIDTH, height: HEIGHT } } });
  await go(page, "board");
  await ring(page, "card-dark-mode");
  const started = Date.now();
  await page.waitForTimeout(1200);
  await moveThrough("card-dark-mode", { queued: 700, working: 1300 });
  await page.waitForTimeout(2000);
  const seconds = (Date.now() - started) / 1000;
  const video = page.video();
  await context.close();
  const webm = await video.path();
  const lead = Math.max(0, (await durationOf(webm)) - seconds);
  // The lanes, without the new-card form above them; 10 frames a second, one palette for the whole clip.
  ffmpeg(
    "-ss", lead.toFixed(2), "-i", webm,
    "-vf", "crop=1440:330:0:245,fps=10,scale=960:-1:flags=lanczos,split[a][b];[a]palettegen=max_colors=96:stats_mode=diff[p];[b][p]paletteuse=dither=bayer:bayer_scale=4:diff_mode=rectangle",
    path.join(out, "card-flow.gif"),
  );
}

// 3. The video: a short tour of mission control.
{
  const { context, page } = await signedIn({ bypassCSP: true, recordVideo: { dir: scratch, size: { width: WIDTH, height: HEIGHT } } });
  const started = Date.now();
  await go(page, "board");
  await caption(page, "The board: every card, in its lane, live");
  await page.waitForTimeout(2500);
  await ring(page, "card-webhooks");
  await caption(page, "Agents on your machines take a card from plan to done");
  await moveThrough("card-webhooks", { queued: 600, working: 1200 }, async (stage) => {
    await caption(page, stage === "done" ? "Tested, reviewed, done" : `${stage[0].toUpperCase()}${stage.slice(1)}`);
  });
  await page.waitForTimeout(1500);

  await caption(page, "Open a card to watch its agent work");
  await page.locator('[data-lane="implement"] .card', { hasText: "Export invoices as CSV" }).click();
  await page.locator(".card-page .tx-list .tx-entry").first().waitFor();
  const scroller = page.locator(".card-page .tx-scroll");
  await scroller.evaluate((n) => n.scrollTo(0, 0));
  await page.waitForTimeout(1800);
  await caption(page, "Reasoning, tool calls, edits and test runs as they happen");
  for (let i = 0; i < 8; i++) {
    await scroller.evaluate((n) => n.scrollBy({ top: 140, behavior: "smooth" }));
    await page.waitForTimeout(450);
  }
  await page.waitForTimeout(1200);
  await caption(page, "Guide the running agent without stopping it");
  await page.getByLabel("Guidance", { exact: true }).click();
  await page.keyboard.type("Add a header row option for spreadsheets", { delay: 35 });
  await page.waitForTimeout(1500);
  await page.keyboard.press("ControlOrMeta+a");
  await page.keyboard.press("Backspace");
  await closeCard(page);

  await scene(page, "inbox", "Needs you: only what waits on you");
  await page.waitForTimeout(2500);
  await caption(page, "Approve a staging deploy in place");
  await page.locator(".inbox-item", { hasText: "Deploy storefront to staging" }).getByRole("button", { name: "Approve" }).click();
  await page.waitForTimeout(2200);
  await caption(page, "Production waits for your passkey");
  await page.waitForTimeout(2200);

  await scene(page, "approvals", "Every approval shows exactly what it would do");
  await page.waitForTimeout(3000);

  await scene(page, "machines", "Machines: each in bypass or system mode, switched from here");
  await page.waitForTimeout(3200);

  await scene(page, "chat", "Ask how it is going: answered at once from live state");
  await page.getByLabel("Message").click();
  await page.keyboard.type("How is it going?", { delay: 45 });
  await page.keyboard.press("Enter");
  await page.waitForTimeout(3500);
  await caption(page, "");
  await page.waitForTimeout(500);
  const seconds = (Date.now() - started) / 1000;
  const video = page.video();
  await context.close();
  const webm = await video.path();
  const lead = Math.max(0, (await durationOf(webm)) - seconds);
  ffmpeg(
    "-ss", lead.toFixed(2), "-i", webm,
    "-vf", "scale=1280:-2:flags=lanczos,fps=30",
    "-c:v", "libx264", "-preset", "slow", "-crf", "26", "-pix_fmt", "yuv420p", "-movflags", "+faststart", "-an",
    path.join(out, "demo.mp4"),
  );
}

await browser.close();
fs.rmSync(scratch, { recursive: true, force: true });
console.log(`Wrote ${fs.readdirSync(out).sort().join(", ")} to ${out}`);

/** The length of a recording in seconds, from ffprobe (a WebM from Playwright has no duration in its header). */
async function durationOf(file) {
  const r = spawnSync("ffprobe", ["-v", "error", "-count_packets", "-select_streams", "v:0",
    "-show_entries", "stream=nb_read_packets,r_frame_rate", "-of", "json", file], { encoding: "utf8" });
  if (r.status !== 0) return 0;
  const s = JSON.parse(r.stdout).streams?.[0];
  if (!s) return 0;
  const [n, d] = String(s.r_frame_rate).split("/").map(Number);
  return Number(s.nb_read_packets) / (n / (d || 1));
}
