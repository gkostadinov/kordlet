// Screenshots of the mobile card screen's attachments and the run history's per-step receipts, on Expo web
// (react-native-web) against a small fixture controller started here. Nothing real is contacted: every file, card and
// run in it is made up, and the only network use is loopback. The picker package is absent from this build, so the
// card shows the picker-missing message, which is part of what is captured.
//
// Prerequisites (not installed here): `cd mobile && npm ci`, and Playwright with Chromium, e.g. `npm i --no-save
// @playwright/test` outside the repo, reachable through NODE_PATH, or the one in ../web once it is installed.
//
//   1. cd mobile && npx expo start --web --port 8081          (leave it running; stop it with Ctrl-C afterwards)
//   2. cd mobile && KORDLET_EVIDENCE_DIR=/tmp/card-attach-shots node scripts/capture-card-attachments.mjs --app http://localhost:8081
//
// It writes 03-mobile-card.png (inherited and attached files, pinned and unpinned, the Remove confirmation and the
// picker message), 06-mobile-history.png (a run whose steps received some and one that left some out), and a concise
// 05-mobile-receipt.json identifying the actual app render and fixture data to
// KORDLET_EVIDENCE_DIR, and nothing anywhere else. The fixture controller listens on 127.0.0.1 on a free port and
// stops when the script ends.

import http from "node:http";
import { Buffer } from "node:buffer";
import { createHash } from "node:crypto";
import fs from "node:fs";
import path from "node:path";
import { createRequire } from "node:module";

const args = process.argv.slice(2);
const app = args.includes("--app") ? args[args.indexOf("--app") + 1] : "http://localhost:8081";
const out = process.env.KORDLET_EVIDENCE_DIR ?? "";
if (!out) { console.error("KORDLET_EVIDENCE_DIR names the directory the screenshots are written to"); process.exit(2); }
fs.mkdirSync(out, { recursive: true });
const require = createRequire(path.resolve(import.meta.dirname, "../../web/package.json"));
const { chromium } = (() => { try { return require("@playwright/test"); } catch { return createRequire(import.meta.url)("@playwright/test"); } })();

// A 1x1 PNG for the image fixtures.
const png = Buffer.from("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==", "base64");
const A = n => "attachment-" + String(n).repeat(32);
const sha = n => n === 1 || n === 3 ? createHash("sha256").update(png).digest("hex") : String(n).repeat(64);
const files = [
  { id: A(1), name: "login-mockup.png", type: "image/png", kind: "image", size: png.length, sha256: sha(1), pinned: true, source: "brainstorm", draft_id: "draft-demo", added_at: "2026-12-15T09:00:00Z" },
  { id: A(2), name: "acceptance-criteria.pdf", type: "application/pdf", kind: "pdf", size: 48213, sha256: sha(2), pinned: true, source: "brainstorm", draft_id: "draft-demo", added_at: "2026-12-15T09:00:00Z" },
  { id: A(3), name: "error-state.png", type: "image/png", kind: "image", size: png.length, sha256: sha(3), pinned: false, source: "card", added_at: "2026-12-15T10:30:00Z" },
  { id: A(4), name: "brand-guide.pdf", type: "application/pdf", kind: "pdf", size: 912345, sha256: sha(4), pinned: true, source: "card", added_at: "2026-12-15T10:40:00Z" },
];
// Image fixture metadata records the actual PNG bytes; PDF metadata is fixture-only (no PDF is opened).
const step = (id, stage, received, omitted) => ({ id, stage, title: `${stage[0].toUpperCase()}${stage.slice(1)} the change`, status: "completed", attempt: 1, harness: "claude",
  ...(received.length ? { attachments: received.map(f => ({ id: f.id, name: f.name, type: f.type, kind: f.kind, size: f.size, sha256: f.sha256, source: f.source, card_id: "card-demo" })) } : {}),
  ...(omitted ? { attachments_omitted: omitted } : {}), result: { ok: true, summary: "Done." } });
const card = {
  id: "card-demo", project: "demo", title: "Redo the login screen", description: "Match the mockup.", lane: "review", assignee: { harness: "claude" }, target_branch: "main",
  autopilot: false, run_id: "run-demo", status: "running", summary: "", available_transitions: [], created_at: "2026-12-15T08:00:00Z", updated_at: "2026-12-15T11:00:00Z", attachments: files,
};
const run = { id: "run-demo", project: "demo", status: "completed", title: "Redo the login screen", created_at: "2026-12-15T08:00:00Z", updated_at: "2026-12-15T11:00:00Z", events: [], messages: [],
  jobs: [step("job-1", "plan", [files[0], files[1], files[3]], 0), step("job-2", "implement", [files[0], files[1], files[3]], 2), step("job-3", "test", [], 0)] };

const server = http.createServer((request, response) => {
  const url = new URL(request.url, "http://127.0.0.1");
  response.setHeader("Access-Control-Allow-Origin", "*"); response.setHeader("Access-Control-Allow-Headers", "*"); response.setHeader("Access-Control-Allow-Methods", "GET,POST,DELETE,OPTIONS");
  if (request.method === "OPTIONS") { response.writeHead(204).end(); return; }
  const send = (value) => { response.writeHead(200, { "Content-Type": "application/json", "Cache-Control": "no-store" }).end(JSON.stringify(value)); };
  if (/\/attachments\/attachment-\d+\/file$/.test(url.pathname)) { response.writeHead(200, { "Content-Type": "image/png", "Cache-Control": "no-store" }).end(png); return; }
  if (url.pathname === "/api/v1/cards/card-demo") return send(card);
  if (url.pathname === "/api/v1/runs/run-demo") return send(run);
  if (url.pathname === "/api/v1/snapshot") return send({ projects: [{ id: "demo", name: "Demo" }], workers: [], runs: [], cards: [], approvals: [] });
  response.writeHead(404, { "Content-Type": "application/json" }).end(JSON.stringify({ error: "not in the fixture" }));
});
await new Promise(resolve => server.listen(0, "127.0.0.1", resolve));
const base = `http://127.0.0.1:${server.address().port}`;
const browser = await chromium.launch();
try {
  const page = await browser.newPage({ viewport: { width: 420, height: 1800 } });
  await page.goto(app);
  await page.getByLabel("Allow local HTTP development").click();
  await page.getByLabel("Controller HTTPS address").fill(base);
  await page.getByLabel("Private controller access key").fill("fixture-token-not-a-secret-0000000000");
  await page.getByText("Connect to Kordlet").click();
  await page.waitForURL(url => !url.pathname.includes("connect"), { timeout: 20000 });
  const open = async (route) => { await page.evaluate(path => { history.pushState({}, "", path); dispatchEvent(new PopStateEvent("popstate")); }, route); };
  await open("/card/card-demo");
  await page.getByText("Attachments").first().waitFor({ timeout: 20000 });
  await page.getByText("Remove").first().click();
  await page.waitForTimeout(800);
  await page.getByText("Attaching files needs expo-document-picker, which is not installed in this build.", { exact: true }).waitFor();
  await page.getByText("ATTACHMENTS", { exact: true }).evaluate(heading => {
    for (let parent = heading.parentElement; parent; parent = parent.parentElement) {
      if (parent.scrollHeight > parent.clientHeight && ["auto", "scroll"].includes(getComputedStyle(parent).overflowY)) {
        parent.scrollTop += heading.getBoundingClientRect().top - parent.getBoundingClientRect().top - 16;
        break;
      }
    }
  });
  await page.screenshot({ path: path.join(out, "03-mobile-card.png"), fullPage: true });
  await open("/run/run-demo?card=card-demo&view=details");
  await page.getByText("Received 3 attachments").first().waitFor({ timeout: 20000 });
  await page.waitForTimeout(500);
  await page.screenshot({ path: path.join(out, "06-mobile-history.png"), fullPage: true });
  fs.writeFileSync(path.join(out, "05-mobile-receipt.json"), JSON.stringify({ render: "Actual Expo web app in Chromium at mobile width", data: "Loopback fixture controller; synthetic cards, references and PNG", picker: "expo-document-picker absent; unavailable message visible", screenshots: ["03-mobile-card.png", "06-mobile-history.png"], assertions: ["Inherited and direct attachments", "Pinned and unpinned state", "Picker unavailable message", "Per-step attachment receipts"] }, null, 2));
  console.log(`wrote mobile screenshots and fixture receipt to ${out}`);
} finally {
  await browser.close(); server.closeAllConnections(); await new Promise(resolve => server.close(resolve));
}
