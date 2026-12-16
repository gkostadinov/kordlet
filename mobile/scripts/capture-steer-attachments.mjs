// Screenshots of the mobile live screen's steer attachments, on Expo web (react-native-web) against a small fixture
// controller started here. Nothing real is contacted: every file, card and transcript in it is made up (they mirror
// the contrast card of `kordlet-demo`: button.png, spec.pdf, old-mockup.png), and the only network use is loopback.
//
// The kordlet-demo controller is not used directly because it prints an owner session cookie, not the bearer access
// key the mobile app signs in with. The fixture answers the same routes with the same data.
//
// The picker package (expo-document-picker) is absent from this build, so files cannot be picked here: tapping Attach
// shows the picker-missing message, which is what 07 captures. The composer with files attached is therefore NOT
// captured (the app has no test hook for picking, and none was added); the upload-then-send order and the 4-file limit
// are covered by tests/steer-attachments.test.mjs instead. The receipt says so.
//
// Prerequisites (not installed here): `cd mobile && npm ci`, and Playwright with Chromium, e.g. `npm i --no-save
// @playwright/test` outside the repo, reachable through NODE_PATH, or the one in ../web once it is installed.
//
//   1. cd mobile && npx expo start --web --port 8081          (leave it running; stop it with Ctrl-C afterwards)
//   2. cd mobile && KORDLET_EVIDENCE_DIR=/tmp/steer-attach-shots node scripts/capture-steer-attachments.mjs --app http://localhost:8081
//
// It writes 07-mobile-steer-composer.png (the composer with the Attach button and the picker-missing message),
// 08-mobile-steer-bubbles.png (the applied steer with an image thumbnail and a PDF chip, and the rejected steer with
// its reason) and 09-mobile-steer-receipt.json to KORDLET_EVIDENCE_DIR, and nothing anywhere else. The fixture
// controller listens on 127.0.0.1 on a free port and stops when the script ends.

import http from "node:http";
import { Buffer } from "node:buffer";
import { createHash } from "node:crypto";
import fs from "node:fs";
import path from "node:path";
import zlib from "node:zlib";
import { createRequire } from "node:module";

const args = process.argv.slice(2);
const app = args.includes("--app") ? args[args.indexOf("--app") + 1] : "http://localhost:8081";
const out = process.env.KORDLET_EVIDENCE_DIR ?? "";
if (!out) { console.error("KORDLET_EVIDENCE_DIR names the directory the screenshots are written to"); process.exit(2); }
fs.mkdirSync(out, { recursive: true });
const require = createRequire(path.resolve(import.meta.dirname, "../../web/package.json"));
const { chromium } = (() => { try { return require("@playwright/test"); } catch { return createRequire(import.meta.url)("@playwright/test"); } })();

// A made-up w x h PNG of two horizontal bands.
const crcTable = Array.from({ length: 256 }, (_, n) => { let c = n; for (let k = 0; k < 8; k++) c = c & 1 ? 0xedb88320 ^ (c >>> 1) : c >>> 1; return c >>> 0; });
const crc = buf => { let c = 0xffffffff; for (const b of buf) c = crcTable[(c ^ b) & 255] ^ (c >>> 8); return (c ^ 0xffffffff) >>> 0; };
const chunk = (type, data) => { const body = Buffer.concat([Buffer.from(type), data]); const len = Buffer.alloc(4); len.writeUInt32BE(data.length); const sum = Buffer.alloc(4); sum.writeUInt32BE(crc(body)); return Buffer.concat([len, body, sum]); };
function makePng(w, h, top, bottom) {
  const rows = [];
  for (let y = 0; y < h; y++) rows.push(Buffer.concat([Buffer.from([0]), Buffer.from(Array.from({ length: w }, () => (y < h / 2 ? top : bottom)).flat())]));
  const header = Buffer.alloc(13); header.writeUInt32BE(w, 0); header.writeUInt32BE(h, 4); header.set([8, 2, 0, 0, 0], 8);
  return Buffer.concat([Buffer.from([137, 80, 78, 71, 13, 10, 26, 10]), chunk("IHDR", header), chunk("IDAT", zlib.deflateSync(Buffer.concat(rows))), chunk("IEND", Buffer.alloc(0))]);
}
const buttonPng = makePng(160, 100, [40, 90, 200], [70, 120, 220]);
const mockupPng = makePng(160, 100, [190, 120, 60], [248, 236, 224]);
const A = n => `attachment-${String(n).repeat(32)}`;
const ref = (id, name, type, kind, bytes) => ({ id, name, type, kind, size: bytes.length, sha256: createHash("sha256").update(bytes).digest("hex") });
const pdfBytes = Buffer.from("%PDF-1.4\n1 0 obj<</Type/Catalog>>endobj\ntrailer<</Root 1 0 R>>\n%%EOF\n");
const button = ref(A(1), "button.png", "image/png", "image", buttonPng);
const spec = ref(A(2), "spec.pdf", "application/pdf", "pdf", pdfBytes);
const mockup = ref(A(3), "old-mockup.png", "image/png", "image", mockupPng);
const bytesOf = { [A(1)]: buttonPng, [A(3)]: mockupPng, [A(2)]: pdfBytes };
const now = Math.floor(Date.now() / 1000);
const entries = [
  { id: "s1", kind: "system", ts: now - 420, seq: 1, text: "Session started · claude on atlas · worktree card-contrast" },
  { id: "m1", kind: "message", ts: now - 380, seq: 2, text: "The Save button's label is a lighter blue than its background. I'll check the contrast ratio and pick a darker text colour." },
  { id: "steer-steer-demo-1", kind: "user", ts: now - 300, seq: 3, steer_id: "steer-demo-1", text: "The button still looks like this — make the text readable on the blue background.", status: "applied", mode: "queue", attachments: [button, spec] },
  { id: "m2", kind: "message", ts: now - 270, seq: 4, text: "Understood. White on that blue is 5.1:1, so I'll switch the label to white." },
  { id: "steer-steer-demo-2", kind: "user", ts: now - 120, seq: 5, steer_id: "steer-demo-2", text: "Compare with the old mockup too.", status: "rejected", mode: "queue", reason: "Steering unavailable: attachment unavailable (old-mockup.png)", attachments: [mockup] },
];
const requests = [];
const server = http.createServer((request, response) => {
  const url = new URL(request.url, "http://127.0.0.1");
  response.setHeader("Access-Control-Allow-Origin", "*"); response.setHeader("Access-Control-Allow-Headers", "*"); response.setHeader("Access-Control-Allow-Methods", "GET,POST,DELETE,OPTIONS");
  if (request.method === "OPTIONS") { response.writeHead(204).end(); return; }
  const send = value => { response.writeHead(200, { "Content-Type": "application/json", "Cache-Control": "no-store" }).end(JSON.stringify(value)); };
  requests.push(`${request.method} ${url.pathname}`);
  const file = url.pathname.match(/^\/api\/v1\/cards\/card-contrast\/attachments\/(attachment-\d+)\/file$/);
  if (file && bytesOf[file[1]]) { const type = file[1] === A(2) ? "application/pdf" : "image/png"; response.writeHead(200, { "Content-Type": type, "Cache-Control": "no-store" }).end(bytesOf[file[1]]); return; }
  if (url.pathname === "/api/v2/stream") { response.writeHead(200, { "Content-Type": "text/event-stream" }); response.write(": open\n\n"); return; }
  if (url.pathname === "/api/v2/cards") return send({ items: [], seq: 1 });
  if (url.pathname === "/api/v2/cards/card-contrast/runs") return send({ items: [{ id: "run-contrast", steps: [{ id: "job-implement", stage: "implement", status: "running" }] }] });
  if (url.pathname === "/api/v1/jobs/job-implement/transcript") return send({ entries: entries.filter(e => e.seq > Number(url.searchParams.get("after") ?? 0)) });
  if (url.pathname === "/api/v1/snapshot") return send({ projects: [{ id: "storefront", name: "Storefront" }], workers: [], runs: [], cards: [], approvals: [] });
  response.writeHead(404, { "Content-Type": "application/json" }).end(JSON.stringify({ error: "not in the fixture" }));
});
await new Promise(resolve => server.listen(0, "127.0.0.1", resolve));
const base = `http://127.0.0.1:${server.address().port}`;
const browser = await chromium.launch();
try {
  const page = await browser.newPage({ viewport: { width: 420, height: 1600 } });
  await page.goto(app);
  await page.getByLabel("Allow local HTTP development").click();
  await page.getByLabel("Controller HTTPS address").fill(base);
  await page.getByLabel("Private controller access key").fill("fixture-token-not-a-secret-0000000000");
  await page.getByText("Connect to Kordlet").click();
  await page.waitForURL(url => !url.pathname.includes("connect"), { timeout: 20000 });
  const open = async route => { await page.evaluate(path => { history.pushState({}, "", path); dispatchEvent(new PopStateEvent("popstate")); }, route); };
  await open("/live/card-contrast");
  await page.getByText("Compare with the old mockup too.").first().waitFor({ timeout: 20000 });
  await page.getByText("Steering unavailable: attachment unavailable (old-mockup.png)").waitFor();
  await page.getByLabel("Image button.png").first().waitFor({ timeout: 20000 });
  await page.getByText("spec.pdf").first().waitFor();
  await page.waitForTimeout(500);
  await page.screenshot({ path: path.join(out, "08-mobile-steer-bubbles.png"), fullPage: true });
  await page.getByText("Attach", { exact: true }).first().click();
  await page.getByText("Attaching files needs expo-document-picker, which is not installed in this build.", { exact: true }).waitFor();
  await page.screenshot({ path: path.join(out, "07-mobile-steer-composer.png"), clip: { x: 0, y: 0, width: 420, height: 520 } });
  fs.writeFileSync(path.join(out, "09-mobile-steer-receipt.json"), JSON.stringify({
    render: "Actual Expo web app in Chromium at mobile width", data: "Loopback fixture controller mirroring kordlet-demo's contrast card; synthetic files",
    picker: "expo-document-picker absent: files cannot be picked, so the composer shows the picker-missing message and is NOT captured with files attached (no test hook; upload-then-send and the 4-file limit are covered by tests/steer-attachments.test.mjs)",
    screenshots: ["07-mobile-steer-composer.png", "08-mobile-steer-bubbles.png"],
    assertions: ["Applied steer shows an image thumbnail (button.png) and a PDF chip (spec.pdf)", "Rejected steer shows its reason: Steering unavailable: attachment unavailable (old-mockup.png)", "Attach tap shows the picker-missing message"],
    attachment_reads: requests.filter(r => r.includes("/attachments/")).length,
  }, null, 2));
  console.log(`wrote mobile steer screenshots and fixture receipt to ${out}`);
} finally {
  await browser.close(); server.closeAllConnections(); await new Promise(resolve => server.close(resolve));
}
