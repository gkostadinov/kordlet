// Screenshots of what a card asks of the screen (COMPUTER-USE-REQUEST-01) in the real web app: the card page's Computer
// use area and editor in each state, the app approval in Needs you and Approvals, and a machine's allow-list editor.
//
// Fixture mode (default): the real app (`web/`) is served by Playwright's request routing from this checkout and every
// `/api` call is answered from `tests/fixtures/computer-use.js`. No server is started and nothing is contacted.
//
//   KORDLET_EVIDENCE_DIR=/tmp/shots node tests/capture-computer-use.mjs
//
// Live mode: the same shots against a running controller (an owner session cookie, as capture-attachments.mjs takes
// it), with the cards to open named per state; a state without a card is skipped. Nothing is changed on it but what
// the editor shots type (they never press Save).
//
//   KORDLET_SESSION=... KORDLET_EVIDENCE_DIR=/tmp/shots node tests/capture-computer-use.mjs --base <url> \
//     --cards none=<id>,browser=<id>,desktop=<id>,pendingRequest=<id>,noCoverage=<id>,appsPending=<id>,appDeclined=<id>,note=<id>
//
// It writes four contact sheets to KORDLET_EVIDENCE_DIR, each labelled with how it was rendered ("Fixture render" or
// "Live render"): <prefix>web-card-editor.png, <prefix>web-card-states.png, <prefix>web-approvals.png and
// <prefix>web-machines.png (`--prefix`, default `fixture-` / `live-`). It prints each check it makes; a failed check
// exits 1.

import { chromium } from "@playwright/test";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { APPROVALS, CU, MACHINE, NOW_MS, card } from "./fixtures/computer-use.js";

const args = process.argv.slice(2);
const flag = (/** @type {string} */ name) => {
  const i = args.indexOf(name);
  return i >= 0 ? args[i + 1] : undefined;
};
const out = process.env.KORDLET_EVIDENCE_DIR ?? "";
const live = flag("--base") ?? process.env.KORDLET_BASE_URL ?? "";
const session = process.env.KORDLET_SESSION ?? "";
if (!out || (live && !session)) {
  console.error("usage: KORDLET_EVIDENCE_DIR=... node tests/capture-computer-use.mjs [--base <url> --cards state=id,...] [--prefix p]");
  process.exit(2);
}
const prefix = flag("--prefix") ?? (live ? "live-" : "fixture-");
const label = live ? "Live render against a local controller" : "Fixture render: the real web app with made-up data";
fs.mkdirSync(out, { recursive: true });
const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "kordlet-cu-shots-"));
const webRoot = path.resolve(import.meta.dirname, "..");
let failed = 0;
const check = (/** @type {unknown} */ ok, /** @type {string} */ text) => {
  console.log(`${ok ? "ok" : "FAILED"}: ${text}`);
  if (!ok) failed++;
};

// ------------------------------------------------------------------------------------------------ the fixtures
const STATES = /** @type {const} */ (["none", "browser", "desktop", "pendingRequest", "noCoverage", "appsPending", "appDeclined", "note"]);
const TITLES = {
  none: "Tidy the README",
  browser: "Check the sign-up page in a browser",
  desktop: "Fill in the expense report",
  pendingRequest: "Book the team offsite",
  noCoverage: "Export the slides as PDF",
  appsPending: "Draft the release notes",
  appDeclined: "Draft the release notes",
  note: "Compare the two invoices",
};
/** @type {Record<string, string>} */
const cardIds = {};
if (live) {
  for (const pair of (flag("--cards") ?? "").split(",").filter(Boolean)) {
    const [k, v] = pair.split("=");
    if (k && v) cardIds[k] = v;
  }
} else {
  for (const s of STATES) cardIds[s] = `card-${s.replace(/[A-Z]/g, (c) => `-${c.toLowerCase()}`)}`;
}
const fixtureCards = STATES.map((s) => ({
  ...card(CU[s], cardIds[s]),
  title: TITLES[s],
  revision: 1,
  assignee: { harness: "codex" },
}));
const second = { ...MACHINE, id: "w-air", machine: "air", online: false, status: "active", apps: [], computer_use_settle: { codex: { apps: false, sites: false } } };

/** @param {import("@playwright/test").Route} route */
async function answer(route) {
  const req = route.request();
  const url = new URL(req.url());
  const p = url.pathname;
  const json = (/** @type {unknown} */ body, status = 200) => route.fulfill({ status, contentType: "application/json", body: JSON.stringify(body) });
  if (p.startsWith("/app/")) {
    const file = path.join(webRoot, p.slice("/app/".length) || "index.html");
    if (!file.startsWith(webRoot) || !fs.existsSync(file) || fs.statSync(file).isDirectory()) return route.fulfill({ status: 404, body: "" });
    const type = file.endsWith(".js") ? "text/javascript" : file.endsWith(".css") ? "text/css" : file.endsWith(".html") ? "text/html" : "application/octet-stream";
    return route.fulfill({ status: 200, contentType: type, body: fs.readFileSync(file) });
  }
  if (p === "/api/v2/stream") return; // left open: the app follows a stream that never says anything
  if (p === "/api/v2/cards" && req.method() === "GET") return json({ items: fixtureCards, next: null, seq: 1 });
  let m = /^\/api\/v2\/cards\/([^/]+)$/.exec(p);
  if (m) return json(fixtureCards.find((c) => c.id === decodeURIComponent(m[1])) ?? {}, fixtureCards.some((c) => c.id === decodeURIComponent(m[1])) ? 200 : 404);
  m = /^\/api\/v1\/cards\/([^/]+)$/.exec(p);
  if (m) {
    const c = fixtureCards.find((x) => x.id === decodeURIComponent(m[1]));
    return c ? json({ card: c }) : json({ error: "not found" }, 404);
  }
  if (/^\/api\/v2\/cards\/[^/]+\/runs$/.test(p)) return json({ items: [] });
  m = /^\/api\/v2\/cards\/([^/]+)\/computer-use$/.exec(p);
  if (m) {
    const c = fixtureCards.find((x) => x.id === decodeURIComponent(m[1]));
    const body = JSON.parse(req.postData() ?? "{}");
    return json({ ...c, computer_use: { ...CU.none, state: body.level === "none" ? "none" : "in_force", request: { ...body, set_by: "owner", set_at: new Date(NOW_MS).toISOString() } } });
  }
  if (p === "/api/v2/approvals") return json({ approvals: [APPROVALS.app, APPROVALS.request] });
  if (p === "/api/v2/stops") return json({ owner_stops: [], stops: [] });
  if (p === "/api/v2/machines") return json({ items: [MACHINE, second] });
  if (/^\/api\/v2\/machines\/[^/]+\/apps$/.test(p)) return json({ ok: true, worker_id: "w-studio", apps: MACHINE.apps });
  if (p === "/api/v2/memory/preferences") return json({ items: [] });
  return json({ error: { code: "not_found", message: "Not in the fixture" } }, 404);
}

// ------------------------------------------------------------------------------------------------ the shots
const browser = await chromium.launch({ headless: true });
/** @type {{sheet: string, caption: string, file: string}[]} */
const shots = [];
try {
  const origin = live || "http://fixture.test";
  const context = await browser.newContext({ viewport: { width: 1280, height: 1000 }, deviceScaleFactor: 2, locale: "en-US", timezoneId: "UTC", colorScheme: "light" });
  if (live) {
    await context.addCookies([{ name: "kordlet_session", value: session, domain: new URL(live).hostname, path: "/" }]);
  } else {
    await context.route("http://fixture.test/**", answer);
    // The fixtures' times are relative to NOW_MS: the page's clock is set to it.
    await context.addInitScript(`{ const t = ${NOW_MS}; const D = Date; globalThis.Date = class extends D { constructor(...a) { super(...(a.length ? a : [t])); } static now() { return t; } }; }`);
  }
  const page = await context.newPage();
  page.on("pageerror", (e) => console.error(`page error: ${e.message}`));
  const shoot = async (/** @type {string} */ sheet, /** @type {string} */ caption, /** @type {import("@playwright/test").Locator} */ locator) => {
    const file = path.join(tmp, `${shots.length}.png`);
    await locator.scrollIntoViewIfNeeded();
    await locator.screenshot({ path: file });
    shots.push({ sheet, caption, file });
  };
  let loads = 0;
  const openCard = async (/** @type {string} */ id) => {
    // A new query each time, so the same card opens afresh rather than as a same-page hash change.
    await page.goto(`${origin}/app/?load=${++loads}#card/${encodeURIComponent(id)}`);
    const area = page.locator(".card-page .cu");
    await area.waitFor({ timeout: 20_000 });
    await page.waitForFunction(() => document.querySelector(".card-page .card-title")?.textContent !== "Loading…");
    await page.waitForTimeout(300);
    return area;
  };

  // The editor: None, Browser, Desktop with apps and sites, and a validation error.
  for (const [state, caption] of /** @type {const} */ ([
    ["none", "Editor, level None: apps and sites are off"],
    ["browser", "Editor, level Browser: sites only"],
    ["desktop", "Editor, level Desktop with apps and sites"],
  ])) {
    if (!cardIds[state]) continue;
    const area = await openCard(cardIds[state]);
    await area.locator(".cu-change").click();
    const level = await area.locator(".cu-levels input:checked").getAttribute("value");
    check(level === (live ? level : state), `${state}: the editor starts at the level in force`);
    check(await area.locator(".cu-apps-input").isDisabled() === (state !== "desktop"), `${state}: apps are only for Desktop`);
    check(await area.locator(".cu-sites-input").isDisabled() === (state === "none"), `${state}: sites are not for None`);
    await shoot("editor", caption, area);
  }
  if (cardIds.desktop) {
    const area = await openCard(cardIds.desktop);
    await area.locator(".cu-change").click();
    await area.locator(".cu-sites-input").fill("example.com\nhttps://example.com/login");
    const error = area.locator(".cu-field-error").filter({ hasText: "not an origin" });
    check(await error.isVisible(), "a site with a path is refused inline, before anything is sent");
    check(await area.locator("button[type=submit]").isDisabled(), "Save is off while the draft is refused");
    await shoot("editor", "Validation error: a site with a path", area);
  }

  // The states.
  for (const [state, caption] of /** @type {const} */ ([
    ["pendingRequest", "A request by brain:planner waits for the owner"],
    ["noCoverage", "No machine and agent covers the request"],
    ["appsPending", "Waiting for an app approval"],
    ["appDeclined", "An app declined on a machine"],
    ["note", "Declined in a session, with Add to the card and Allow on studio"],
  ])) {
    if (!cardIds[state]) continue;
    const area = await openCard(cardIds[state]);
    if (!live) {
      const text = (await area.textContent()) ?? "";
      const expect = {
        pendingRequest: "brain:planner asked for Desktop",
        noCoverage: "No machine has a checked Desktop level for Codex",
        appsPending: "Waiting for your approval to use Notes on studio",
        appDeclined: "You declined Notes on studio",
        note: "Declined site example.org in the implement step",
      }[state];
      check(text.includes(expect), `${state}: says “${expect}”`);
    }
    await shoot("states", caption, area);
  }

  // Needs you and Approvals.
  await page.goto(`${origin}/app/`);
  await page.locator('[data-go="inbox"]').click();
  const inboxItem = page.locator('.region-inbox .inbox-item[data-item^="approval-"]').first();
  await inboxItem.waitFor({ timeout: 20_000 });
  if (!live) {
    const labels = await page.locator('.region-inbox .inbox-item[data-item="approval-ap-app-1"] button').allTextContents();
    check(JSON.stringify(labels) === JSON.stringify(["Approve once", "Approve and allow on studio", "Decline"]), "Needs you: an app approval has its three decisions");
  }
  await shoot("approvals", "Needs you: the app approval and the request approval", page.locator(".region-inbox .inbox").last());
  await page.locator('[data-go="approvals"]').click();
  const appApproval = page.locator('.region-approvals .approval[data-kind="computer_use_app"]').first();
  await appApproval.waitFor({ timeout: 20_000 });
  await shoot("approvals", "Approvals: an app approval names the card, the machine and the app", appApproval);
  const reqApproval = page.locator('.region-approvals .approval[data-kind="computer_use_request"]').first();
  if (!live) check(JSON.stringify(await reqApproval.locator('ul[aria-label="Apps"] li').allTextContents()) === JSON.stringify(APPROVALS.request.computer_use.request.apps), "Approvals: every exact app entry has its own row");
  if (await reqApproval.count()) await shoot("approvals", "Approvals: a request approval shows the level, apps and sites", reqApproval);

  // Machines: the allow-list and its editor.
  await page.locator('[data-go="machines"]').click();
  const machine = page.locator(".region-machines .machine").first();
  await machine.waitFor({ timeout: 20_000 });
  await machine.locator(".allow-block").waitFor({ timeout: 20_000 });
  if (!live) {
    await machine.locator(".allow-input").fill("Preview.app");
    await machine.locator(".allow-add").click();
    check(await machine.locator(".allow-error").textContent() === "Preview.app is already allowed on studio.", "Machines: a duplicate app is refused before it is sent");
  }
  await shoot("machines", "Machines: the apps each machine allows for every card, with Remove and Add app (a duplicate refused)", page.locator(".region-machines .machines"));
  await context.close();

  // ---------------------------------------------------------------------------------------- the contact sheets
  const sheets = /** @type {const} */ ([
    ["editor", "web-card-editor.png", "Card page · Computer use editor", 2],
    ["states", "web-card-states.png", "Card page · Computer use states", 2],
    ["approvals", "web-approvals.png", "Needs you and Approvals · computer use", 1],
    ["machines", "web-machines.png", "Machines · apps allowed for every card", 1],
  ]);
  const sheetPage = await browser.newPage({ viewport: { width: 1400, height: 800 }, deviceScaleFactor: 1 });
  for (const [sheet, name, title, cols] of sheets) {
    const mine = shots.filter((s) => s.sheet === sheet);
    if (!mine.length) continue;
    const cells = mine
      .map((s) => {
        const png = fs.readFileSync(s.file);
        // Shown at its CSS size (the shots are taken at 2x), never stretched.
        const width = Math.round(png.readUInt32BE(16) / 2);
        return `<figure><figcaption>${s.caption.replace(/&/g, "&amp;").replace(/</g, "&lt;")}</figcaption><img style="width: min(100%, ${width}px)" src="data:image/png;base64,${png.toString("base64")}"></figure>`;
      })
      .join("");
    await sheetPage.setContent(`<!doctype html><html><head><style>
      body { margin: 0; padding: 24px; font: 14px -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, sans-serif; background: #ecebe6; color: #1b1c1e; width: max-content; }
      header { display: flex; gap: 16px; align-items: baseline; margin-bottom: 16px; }
      h1 { font-size: 20px; margin: 0; } .label { background: #fbf0dc; color: #a86b0c; padding: 2px 10px; border-radius: 999px; font-weight: 600; }
      .grid { display: grid; grid-template-columns: repeat(${cols}, 640px); gap: 20px; align-items: start; }
      figure { margin: 0; background: #fff; border: 1px solid #d3d3cc; border-radius: 8px; padding: 12px; }
      figcaption { font-weight: 600; margin-bottom: 8px; } img { display: block; }
      ${cols === 1 ? ".grid { grid-template-columns: max-content; } figure { max-width: 1240px; }" : ""}
    </style></head><body><header><h1>${title}</h1><span class="label">${label}</span></header><div class="grid">${cells}</div></body></html>`);
    await sheetPage.waitForFunction(() => [...document.images].every((i) => i.complete));
    await sheetPage.screenshot({ path: path.join(out, `${prefix}${name}`), fullPage: true });
    console.log(`wrote ${path.join(out, `${prefix}${name}`)}`);
  }
} finally {
  await browser.close();
  fs.rmSync(tmp, { recursive: true, force: true });
}
process.exit(failed ? 1 : 0);
