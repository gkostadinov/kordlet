// Screenshots of what a card asks of the screen (COMPUTER-USE-REQUEST-01) in the phone app, on Expo web
// (react-native-web) in Chromium at phone width: the card screen's Computer use section and editor in each state, the
// app approval in Needs you, and a machine's allow-list editor on the Machines tab.
//
// Fixture mode (default): a small fixture controller on 127.0.0.1 (a free port) answers from
// `web/tests/fixtures/computer-use.js`; nothing else is contacted. Live mode (`--controller <url> --token <key>`)
// connects to a running controller instead and opens the cards named per state (`--cards state=id,...`).
//
// Expo: with `--start-expo` the script starts the installed Expo CLI using this Node executable (in mobile/, CI=1, no
// browser), waits at most 240 s for it, and stops it (its whole process group) when it ends, however it ends.
// Otherwise it uses the one at `--app` (default http://localhost:8081).
//
//   cd mobile && KORDLET_EVIDENCE_DIR=/tmp/shots node scripts/capture-computer-use.mjs --start-expo
//
// Playwright comes from ../web (`cd web && npm ci`). It writes four contact sheets to KORDLET_EVIDENCE_DIR, each
// labelled with how it was rendered: <prefix>phone-card-editor.png, <prefix>phone-card-states.png,
// <prefix>phone-inbox.png and <prefix>phone-machines.png (`--prefix`, default `fixture-` / `live-`). A failed check
// exits 1.

import http from "node:http";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { spawn } from "node:child_process";
import { createRequire } from "node:module";
import { APPROVALS, CU, MACHINE, NOW_MS, card } from "../../web/tests/fixtures/computer-use.js";

const args = process.argv.slice(2);
const flag = (name) => (args.includes(name) ? args[args.indexOf(name) + 1] : undefined);
const out = process.env.KORDLET_EVIDENCE_DIR ?? "";
if (!out) { console.error("KORDLET_EVIDENCE_DIR names the directory the screenshots are written to"); process.exit(2); }
const liveController = flag("--controller") ?? "";
const liveToken = flag("--token") ?? process.env.KORDLET_TOKEN ?? "";
const prefix = flag("--prefix") ?? (liveController ? "live-" : "fixture-");
const label = liveController ? "Live render (phone app on Expo web) against a local controller" : "Fixture render: the real phone app on Expo web with made-up data";
fs.mkdirSync(out, { recursive: true });
const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "kordlet-cu-phone-"));
const mobileRoot = path.resolve(import.meta.dirname, "..");
const require = createRequire(path.resolve(mobileRoot, "../web/package.json"));
const { chromium } = require("@playwright/test");
let failed = 0;
const check = (ok, text) => { console.log(`${ok ? "ok" : "FAILED"}: ${text}`); if (!ok) failed++; };
const wait = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

// ------------------------------------------------------------------------------------------------ the fixtures
const STATES = ["none", "browser", "desktop", "pendingRequest", "noCoverage", "appsPending", "appDeclined", "note"];
const TITLES = {
  none: "Tidy the README", browser: "Check the sign-up page in a browser", desktop: "Fill in the expense report",
  pendingRequest: "Book the team offsite", noCoverage: "Export the slides as PDF", appsPending: "Draft the release notes",
  appDeclined: "Draft the release notes", note: "Compare the two invoices",
};
const cardIds = {};
if (liveController) {
  for (const pair of (flag("--cards") ?? "").split(",").filter(Boolean)) { const [k, v] = pair.split("="); if (k && v) cardIds[k] = v; }
} else for (const s of STATES) cardIds[s] = `card-${s.replace(/[A-Z]/g, (c) => `-${c.toLowerCase()}`)}`;
const v1Card = (s) => ({
  ...card(CU[s], cardIds[s]), title: TITLES[s], description: "", summary: "", assignee: { harness: "codex" }, target_branch: "main",
  autopilot: false, run_id: null, available_transitions: ["plan"], lane: "implement", status: "running",
});
const node = { id: "w-studio", machine: "studio", status: "enabled", enabled: true, online: true, harnesses: ["codex", "claude"], projects: ["demo"], active_jobs: 0,
  permission_modes: { codex: "workspace_write", claude: "accept_edits" } };

// The fixtures' times are relative to NOW_MS; they are moved to the real clock as they are sent, so "5 min ago" reads
// as written (the page's own clock is left alone: the app animates by it).
const DELTA_MS = Date.now() - NOW_MS;
function shift(value, key = "") {
  if (typeof value === "string" && /^\d{4}-\d\d-\d\dT/.test(value)) return new Date(Date.parse(value) + DELTA_MS).toISOString();
  if (typeof value === "number" && /_at$/.test(key) && value > 1e9 && value < 1e11) return value + DELTA_MS / 1000;
  if (Array.isArray(value)) return value.map((v) => shift(v));
  if (value && typeof value === "object") return Object.fromEntries(Object.entries(value).map(([k, v]) => [k, shift(v, k)]));
  return value;
}

let server = null;
const streams = new Set();
async function startFixture() {
  server = http.createServer((request, response) => {
    const url = new URL(request.url, "http://127.0.0.1");
    const p = url.pathname;
    response.setHeader("Access-Control-Allow-Origin", "*");
    response.setHeader("Access-Control-Allow-Headers", "*");
    response.setHeader("Access-Control-Allow-Methods", "GET,POST,DELETE,OPTIONS");
    if (request.method === "OPTIONS") { response.writeHead(204).end(); return; }
    const send = (value, status = 200) => response.writeHead(status, { "Content-Type": "application/json", "Cache-Control": "no-store" }).end(JSON.stringify(shift(value)));
    let body = "";
    request.on("data", (d) => { body += d; });
    request.on("end", () => {
      if (p === "/api/v2/stream") { response.writeHead(200, { "Content-Type": "text/event-stream" }); response.write(": fixture\n\n"); streams.add(response); return; }
      if (p === "/api/v1/snapshot") return send({ projects: [{ id: "demo", name: "Demo" }], workers: [node], runs: [], cards: [], approvals: [], paused: false });
      let m = /^\/api\/v1\/cards\/([^/]+)$/.exec(p);
      if (m) { const s = STATES.find((x) => cardIds[x] === decodeURIComponent(m[1])); return s ? send(v1Card(s)) : send({ error: "not in the fixture" }, 404); }
      m = /^\/api\/v2\/cards\/([^/]+)\/computer-use$/.exec(p);
      if (m) { const s = STATES.find((x) => cardIds[x] === decodeURIComponent(m[1])); const b = JSON.parse(body || "{}"); return send({ ...v1Card(s), computer_use: { ...CU.none, state: "in_force", request: { ...b, set_by: "owner", set_at: new Date().toISOString() } } }); }
      if (p === "/api/v1/nodes") return send({ nodes: [node] });
      if (p === "/api/v2/machines") return send({ items: [MACHINE] });
      if (/^\/api\/v2\/machines\/[^/]+\/apps$/.test(p)) return send({ ok: true, worker_id: "w-studio", apps: MACHINE.apps });
      if (p === "/api/v2/approvals") return send({ approvals: [APPROVALS.app, APPROVALS.request] });
      if (p === "/api/v2/stops") return send({ owner_stops: [], stops: [] });
      if (p === "/api/v2/memory/preferences") return send({ items: [] });
      if (p === "/api/v1/execution/defaults") return send({ defaults: { codex: { permission_mode: "workspace_write", model: null, reasoning_effort: null }, claude: { permission_mode: "accept_edits", model: null, reasoning_effort: null } } });
      send({ error: { code: "not_found", message: "Not in the fixture" } }, 404);
    });
  });
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  return `http://127.0.0.1:${server.address().port}`;
}

// ------------------------------------------------------------------------------------------------ Expo
let expo = null;
async function startExpo(port) {
  expo = spawn(process.execPath, [path.join(mobileRoot, "node_modules/expo/bin/cli"), "start", "--web", "--port", String(port)], {
    cwd: mobileRoot, detached: true, stdio: ["ignore", "pipe", "pipe"], env: { ...process.env, CI: "1", BROWSER: "none", EXPO_NO_TELEMETRY: "1" },
  });
  expo.stdout.on("data", () => {});
  expo.stderr.on("data", () => {});
  const url = `http://localhost:${port}`;
  const until = Date.now() + 240_000;
  while (Date.now() < until) {
    if (expo.exitCode !== null) throw new Error(`expo start exited with ${expo.exitCode}`);
    try { const r = await fetch(url); if (r.ok) return url; } catch { /* not yet */ }
    await wait(1000);
  }
  throw new Error("expo start did not answer in 240 s");
}
async function stopExpo() {
  if (!expo || expo.exitCode !== null) return;
  try { process.kill(-expo.pid, "SIGTERM"); } catch { /* gone */ }
  for (let i = 0; i < 50 && expo.exitCode === null && expo.signalCode === null; i++) await wait(100);
  if (expo.exitCode === null && expo.signalCode === null) { try { process.kill(-expo.pid, "SIGKILL"); } catch { /* gone */ } }
  check(expo.exitCode !== null || expo.signalCode !== null || (() => { try { process.kill(-expo.pid, 0); return false; } catch { return true; } })(), "the Expo dev server this script started is stopped");
}

// ------------------------------------------------------------------------------------------------ the shots
let browser = null;
const shots = [];
try {
  const controller = liveController || (await startFixture());
  const app = args.includes("--start-expo") ? await startExpo(Number(flag("--port") ?? 8091)) : flag("--app") ?? "http://localhost:8081";
  browser = await chromium.launch({ headless: true });
  const context = await browser.newContext({ viewport: { width: 420, height: 2000 }, deviceScaleFactor: 2, locale: "en-US", timezoneId: "UTC", colorScheme: "light" });
  const page = await context.newPage();
  page.on("pageerror", (e) => console.error(`page error: ${e.message}`));
  await page.goto(app);
  if (!liveController) await page.getByLabel("Allow local HTTP development").click();
  await page.getByLabel("Controller HTTPS address").fill(controller);
  await page.getByLabel("Private controller access key").fill(liveToken || "fixture-token-not-a-secret-0000000000");
  await page.getByText("Connect to Kordlet").click();
  await page.waitForURL((u) => !u.pathname.includes("connect"), { timeout: 30_000 });
  const open = async (route) => { await page.evaluate((to) => { history.pushState({}, "", to); dispatchEvent(new PopStateEvent("popstate")); }, route); };
  /** Scrolls `top` to the top of its scroll view and shoots from it to the bottom of `bottom`. */
  const shoot = async (sheet, caption, top, bottom) => {
    await top.evaluate((el) => {
      for (let parent = el.parentElement; parent; parent = parent.parentElement) {
        if (parent.scrollHeight > parent.clientHeight && ["auto", "scroll"].includes(getComputedStyle(parent).overflowY)) {
          parent.scrollTop += el.getBoundingClientRect().top - parent.getBoundingClientRect().top - 12;
          break;
        }
      }
    });
    await page.waitForTimeout(200);
    const a = await top.boundingBox();
    const b = await bottom.boundingBox();
    const y = Math.max(0, a.y - 24);
    const file = path.join(tmp, `${shots.length}.png`);
    await page.screenshot({ path: file, clip: { x: 0, y, width: 420, height: Math.min(1990 - y, b.y + b.height + 24 - y) } });
    shots.push({ sheet, caption, file });
  };
  const section = () => page.getByText("COMPUTER USE", { exact: true }).first();
  const openCard = async (id) => {
    // Away first, so the same card opens afresh (a fresh screen, no editor left open).
    await open("/");
    await page.waitForTimeout(300);
    await open(`/card/${encodeURIComponent(id)}`);
    await section().waitFor({ timeout: 30_000 });
    await page.waitForTimeout(400);
  };

  for (const [state, caption] of [["none", "Editor, level None"], ["browser", "Editor, level Browser"], ["desktop", "Editor, level Desktop with apps and sites"]]) {
    if (!cardIds[state]) continue;
    await openCard(cardIds[state]);
    await page.getByRole("button", { name: "Change computer use" }).click();
    const apps = page.getByLabel("Apps", { exact: true });
    check((await apps.isEditable()) === (state === "desktop"), `${state}: apps are only for Desktop`);
    await shoot("editor", caption, section(), page.getByRole("button", { name: "Cancel" }));
  }
  if (cardIds.desktop) {
    await openCard(cardIds.desktop);
    await page.getByRole("button", { name: "Change computer use" }).click();
    await page.getByLabel("Sites", { exact: true }).fill("example.com\nhttps://example.com/login");
    check(await page.getByText("https://example.com/login is not an origin or host pattern").isVisible(), "a site with a path is refused inline");
    await shoot("editor", "Validation error: a site with a path", section(), page.getByRole("button", { name: "Cancel" }));
  }
  for (const [state, caption, expect] of [
    ["pendingRequest", "A request by brain:planner waits for you", "brain:planner asked for Desktop"],
    ["noCoverage", "No machine and agent covers it", "No machine has a checked Desktop level for Codex"],
    ["appsPending", "Waiting for an app approval", "Waiting for your approval to use Notes on studio"],
    ["appDeclined", "An app declined on a machine", "You declined Notes on studio"],
    ["note", "Declined in a session", "Declined site example.org in the implement step"],
  ]) {
    if (!cardIds[state]) continue;
    await openCard(cardIds[state]);
    if (!liveController) check(await page.getByText(expect, { exact: false }).first().isVisible(), `${state}: says “${expect}”`);
    await shoot("states", caption, section(), page.getByRole("button", { name: "Change computer use" }));
  }

  await open("/inbox");
  const item = page.getByText("Computer use: Notes on studio", { exact: true });
  await item.waitFor({ timeout: 30_000 });
  await page.waitForTimeout(400);
  for (const name of ["Approve once", "Approve and allow on studio", "Decline"]) check(await page.getByRole("button", { name, exact: true }).first().isVisible(), `Needs you: ${name}`);
  await shoot("inbox", "Needs you: the app approval and the request approval", item, page.getByRole("button", { name: "Decline", exact: true }).last());

  await open("/machines");
  const allow = page.getByText("APPS ALLOWED FOR EVERY CARD", { exact: true }).first();
  await allow.waitFor({ timeout: 30_000 });
  await page.getByLabel("An app to allow on studio").fill("preview.app");
  await page.getByRole("button", { name: "Add app" }).click();
  check(await page.getByText("preview.app is already allowed on studio.").isVisible(), "Machines: a duplicate app is refused before it is sent");
  await shoot("machines", "Machines: computer use, then the apps studio allows, with Remove and Add app", page.getByText("COMPUTER USE", { exact: true }).first(), page.getByText("Codex approves listed apps and sites ahead of time").first());
  await context.close();

  // ---------------------------------------------------------------------------------------- the contact sheets
  const sheetPage = await browser.newPage({ viewport: { width: 1400, height: 800 }, deviceScaleFactor: 1 });
  for (const [sheet, name, title] of [
    ["editor", "phone-card-editor.png", "Phone · card screen · Computer use editor"],
    ["states", "phone-card-states.png", "Phone · card screen · Computer use states"],
    ["inbox", "phone-inbox.png", "Phone · Needs you · app approval"],
    ["machines", "phone-machines.png", "Phone · Machines · apps allowed for every card"],
  ]) {
    const mine = shots.filter((s) => s.sheet === sheet);
    if (!mine.length) continue;
    const cells = mine.map((s) => `<figure><figcaption>${s.caption}</figcaption><img style="width: 420px" src="data:image/png;base64,${fs.readFileSync(s.file).toString("base64")}"></figure>`).join("");
    await sheetPage.setContent(`<!doctype html><html><head><style>
      body { margin: 0; padding: 24px; font: 14px -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, sans-serif; background: #ecebe6; color: #1b1c1e; width: max-content; }
      header { display: flex; gap: 16px; align-items: baseline; margin-bottom: 16px; }
      h1 { font-size: 20px; margin: 0; } .label { background: #fbf0dc; color: #a86b0c; padding: 2px 10px; border-radius: 999px; font-weight: 600; }
      .grid { display: grid; grid-template-columns: repeat(${Math.min(mine.length, 5)}, 446px); gap: 16px; align-items: start; }
      figure { margin: 0; background: #fff; border: 1px solid #d3d3cc; border-radius: 8px; padding: 12px; }
      figcaption { font-weight: 600; margin-bottom: 8px; } img { display: block; border: 1px solid #e4e4df; }
    </style></head><body><header><h1>${title}</h1><span class="label">${label}</span></header><div class="grid">${cells}</div></body></html>`);
    await sheetPage.waitForFunction(() => [...document.images].every((i) => i.complete));
    await sheetPage.screenshot({ path: path.join(out, `${prefix}${name}`), fullPage: true });
    console.log(`wrote ${path.join(out, `${prefix}${name}`)}`);
  }
} catch (e) {
  console.error(e);
  failed++;
} finally {
  await browser?.close();
  for (const r of streams) r.end();
  if (server) { server.closeAllConnections(); await new Promise((resolve) => server.close(resolve)); }
  await stopExpo();
  fs.rmSync(tmp, { recursive: true, force: true });
}
process.exit(failed ? 1 : 0);
