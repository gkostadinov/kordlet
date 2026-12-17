// Actual web and Expo web renders with made-up, loopback-only session evidence. Never live captures.
// Writes one PNG per state for the web card and each phone screen, plus one JSON receipt, to KORDLET_EVIDENCE_DIR.
// --states=a,b picks fixture states (default: all), --phone-screens=card,run the phone screens (default: both).
// Starts/stops its own Expo process if --start-expo.
import { chromium } from "playwright";
import http from "node:http";
import fs from "node:fs";
import path from "node:path";
import { spawn } from "node:child_process";
import { EXPECTED, fixtureJSON, images, STATES as ALL_STATES } from "./fixtures/session-evidence.js";
const option = name => process.argv.find(a => a.startsWith(`--${name}=`))?.split("=")[1]?.split(",").filter(Boolean);
const STATES = option("states") ?? ALL_STATES, SCREENS = option("phone-screens") ?? ["card", "run"];
if (STATES.some(state => !ALL_STATES.includes(state)) || SCREENS.some(screen => !["card", "run"].includes(screen))) throw new Error("Unknown state or phone screen");
const out = process.env.KORDLET_EVIDENCE_DIR;
if (!out) throw new Error("KORDLET_EVIDENCE_DIR is required");
fs.mkdirSync(out, { recursive: true });
const web = path.resolve(import.meta.dirname, ".."), mobile = path.resolve(web, "../mobile");
const wait = ms => new Promise(resolve => setTimeout(resolve, ms));
let expo, browser, server;
const streams = new Set(), assertions = [];
const check = (condition, name) => { if (!condition) throw new Error(name); assertions.push(name); console.log(`ok: ${name}`); };
const files = [], errors = [];
try {
  browser = await chromium.launch({ headless: true });
  const context = await browser.newContext({ viewport: { width: 1280, height: 1600 }, deviceScaleFactor: 1, timezoneId: "UTC" });
  await context.route("http://localhost:43999/**", async route => {
    const p = new URL(route.request().url()).pathname;
    if (p.startsWith("/app/")) {
      const file = path.join(web, p.slice(5) || "index.html");
      if (!file.startsWith(web) || !fs.existsSync(file) || fs.statSync(file).isDirectory()) return route.fulfill({ status: 404 });
      return route.fulfill({ contentType: file.endsWith(".js") ? "text/javascript" : file.endsWith(".css") ? "text/css" : "text/html", body: fs.readFileSync(file) });
    }
    if (p === "/api/v2/stream") return;
    const m = /^\/api\/v1\/artifacts\/artifact-([1-8])\1{31}\/file$/.exec(p);
    if (m) { const bytes = images[Number(m[1]) - 1]; return route.fulfill({ contentType: "image/png", headers: { "cache-control": "no-store", "content-length": String(bytes.length) }, body: bytes }); }
    return route.fulfill({ contentType: "application/json", body: JSON.stringify(fixtureJSON(p) ?? { items: [], entries: [], next: null }) });
  });
  const page = await context.newPage();
  page.on("pageerror", error => { errors.push(error.message); console.error(error.message); });
  for (const state of STATES) {
    await page.goto(`http://localhost:43999/app/#card/card-evidence-${state}`);
    await page.getByRole("tab", { name: "Evidence", exact: true }).click();
    const area = page.locator(".session-evidence"), expected = EXPECTED[state];
    for (const group of expected) await area.getByText(group.counts, { exact: true }).waitFor();
    const groups = area.locator(".session-evidence-step");
    check(await groups.count() === expected.length, `web ${state}: one group per attempt`);
    let shown = 0;
    for (const [i, group] of expected.entries()) {
      const box = groups.nth(i);
      check(await box.locator("h4").textContent() === group.heading && await box.locator(".session-evidence-counts").textContent() === group.counts, `web ${state}: ${group.heading} counts ${group.counts}`);
      check(JSON.stringify(await box.locator("h5").allTextContents()) === JSON.stringify(group.names), `web ${state}: ${group.heading} shows its ${group.names.length} kept image(s) in time order`);
      check(Number(group.counts.split(" · ")[1].split(" ")[0]) === group.names.length && await box.locator(".session-evidence-missing").count() === 0, `web ${state}: ${group.heading} kept count matches the images shown`);
      const buttons = box.getByRole("button", { name: /^View /, exact: false });
      for (let n = await buttons.count(); n > 0; n--) await buttons.first().click().then(() => box.getByText("Image checksum verified.").nth(group.names.length - n).waitFor());
      check(await box.locator("img").count() === group.names.length, `web ${state}: ${group.heading} previews every kept image after checksum verification`);
      shown += group.names.length;
    }
    if (!shown) check(await area.getByText("Screenshots are optional.", { exact: false }).count() > 0, `web ${state}: optional empty set`);
    const file = `session-evidence-web-${state}.png`; await area.screenshot({ path: path.join(out, file) }); files.push(file);
  }
  await context.close();
  server = http.createServer((request, response) => {
    const p = new URL(request.url, "http://127.0.0.1").pathname;
    response.setHeader("Access-Control-Allow-Origin", "*"); response.setHeader("Access-Control-Allow-Headers", "*"); response.setHeader("Access-Control-Allow-Methods", "GET,OPTIONS");
    if (request.method === "OPTIONS") return response.writeHead(204).end();
    if (p === "/api/v2/stream") { response.writeHead(200, { "content-type": "text/event-stream" }); response.write(": fixture\n\n"); streams.add(response); return; }
    const m = /^\/api\/v1\/artifacts\/artifact-([1-8])\1{31}\/file$/.exec(p);
    if (m) { const bytes = images[Number(m[1]) - 1]; return response.writeHead(200, { "content-type": "image/png", "content-length": String(bytes.length), "cache-control": "no-store" }).end(bytes); }
    response.writeHead(200, { "content-type": "application/json", "cache-control": "no-store" }).end(JSON.stringify(fixtureJSON(p) ?? { items: [] }));
  });
  await new Promise(resolve => server.listen(0, "127.0.0.1", resolve));
  const controller = `http://127.0.0.1:${server.address().port}`;
  const port = 8093, app = `http://localhost:${port}`;
  if (process.argv.includes("--start-expo")) {
    expo = spawn(process.execPath, [path.join(mobile, "node_modules/expo/bin/cli"), "start", "--web", "--port", String(port)], { cwd: mobile, detached: true, stdio: ["ignore", "pipe", "pipe"], env: { ...process.env, CI: "1", BROWSER: "none", EXPO_NO_TELEMETRY: "1" } });
    expo.stdout.on("data", data => { if (data.toString().includes("error")) console.error(data.toString()); }); expo.stderr.on("data", data => console.error(data.toString()));
    const until = Date.now() + 240000; let ready = false;
    while (Date.now() < until) { if (expo.exitCode !== null) throw new Error(`Expo exited ${expo.exitCode}`); try { if ((await fetch(app)).ok) { ready = true; break; } } catch {} await wait(1000); }
    check(ready, "Expo started within 240 seconds");
  }
  const phone = await browser.newPage({ viewport: { width: 420, height: 2200 }, deviceScaleFactor: 1, timezoneId: "UTC" });
  phone.on("pageerror", error => { errors.push(error.message); console.error(error.message); });
  await phone.goto(app);
  await phone.getByLabel("Allow local HTTP development").click();
  await phone.getByLabel("Controller HTTPS address").fill(controller);
  await phone.getByLabel("Private controller access key").fill("fixture-token-not-a-secret-0000000000");
  await phone.getByText("Connect to Kordlet").click();
  await phone.waitForURL(url => !url.pathname.includes("connect"), { timeout: 30000 });
  const open = async route => { await phone.evaluate(to => { history.pushState({}, "", to); dispatchEvent(new PopStateEvent("popstate")); }, route); };
  for (const screen of SCREENS) for (const state of STATES) {
    await open("/"); await wait(100);
    await open(`/${screen}/${screen}-evidence-${state}${screen === "run" ? "?view=details" : ""}`);
    const heading = phone.getByText("SESSION SCREENSHOTS · ADVISORY", { exact: true }).first();
    await heading.waitFor({ timeout: 30000 });
    const expected = EXPECTED[state], names = expected.flatMap(group => group.names);
    for (const group of expected) {
      await phone.getByText(group.counts, { exact: true }).first().waitFor();
      check(await phone.getByText(group.heading, { exact: true }).count() === 1, `phone ${screen} ${state}: ${group.heading} with ${group.counts}`);
    }
    check(await phone.getByText(/kept screenshots? (is|are) not available in this view/).count() === 0, `phone ${screen} ${state}: every kept count is matched by its images`);
    check(names.length > 0 || await phone.getByText("Screenshots are optional.", { exact: false }).count() > 0, `phone ${screen} ${state}: counts and optional empty state`);
    if (names.length) {
      const shown = await phone.getByText(/^session-.*\.png$/).allTextContents();
      check(JSON.stringify(shown.slice(0, names.length)) === JSON.stringify(names), `phone ${screen} ${state}: ${names.length} kept image(s) per attempt in time order`);
      const views = phone.getByRole("button", { name: "View image", exact: true });
      check(await views.count() === names.length, `phone ${screen} ${state}: one view button per kept image`);
      await views.first().click();
      await phone.getByText("Image checksum verified. Loaded only for this view.").first().waitFor();
      check(await phone.getByText("screenshot · captured · live_capture", { exact: true }).count() === names.length, `phone ${screen} ${state}: receipts labelled live_capture`);
    }
    await heading.evaluate(el => { for (let p = el.parentElement; p; p = p.parentElement) if (p.scrollHeight > p.clientHeight && ["auto", "scroll"].includes(getComputedStyle(p).overflowY)) { p.scrollTop += el.getBoundingClientRect().top - p.getBoundingClientRect().top - 18; break; } });
    await wait(200);
    const file = `session-evidence-phone-${screen}-${state}.png`; await phone.screenshot({ path: path.join(out, file), fullPage: true }); files.push(file);
  }
  check(errors.length === 0, "all app renders have no uncaught browser errors");
  fs.writeFileSync(path.join(out, "session-evidence-verification.json"), JSON.stringify({ requirement: "COMPUTER-USE-EVIDENCE-01", render: "Actual web app and actual Expo web phone app in Chromium", data: "Synthetic loopback fixtures, including generated screen-like PNGs and content-addressed receipts; not live session captures", screenshots: files, assertions }, null, 2));
} finally {
  await browser?.close();
  for (const stream of streams) stream.end();
  if (server) { server.closeAllConnections(); await new Promise(resolve => server.close(resolve)); }
  if (expo && expo.exitCode === null && expo.signalCode === null) {
    try { process.kill(-expo.pid, "SIGTERM"); } catch {}
    for (let i = 0; i < 50 && expo.exitCode === null && expo.signalCode === null; i++) await wait(100);
    if (expo.exitCode === null && expo.signalCode === null) { try { process.kill(-expo.pid, "SIGKILL"); } catch {} }
    for (let i = 0; i < 20 && expo.exitCode === null && expo.signalCode === null; i++) await wait(100);
    if (expo.exitCode === null && expo.signalCode === null) throw new Error("Expo process did not stop");
    console.log("ok: owned Expo process stopped");
  }
}
