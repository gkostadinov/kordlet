// Made-up COMPUTER-USE-EVIDENCE-01 records; never production session data.
import { createHash } from "node:crypto";
import { deflateSync } from "node:zlib";
const canonical = value => JSON.stringify(value && typeof value === "object" ? Array.isArray(value) ? value.map(v => JSON.parse(canonical(v))) : Object.fromEntries(Object.keys(value).sort().map(k => [k, JSON.parse(canonical(value[k]))])) : value);
const hash = bytes => createHash("sha256").update(bytes).digest("hex");
const crc = bytes => { let c = 0xffffffff; for (const b of bytes) { c ^= b; for (let i = 0; i < 8; i++) c = (c >>> 1) ^ ((c & 1) ? 0xedb88320 : 0); } return (c ^ 0xffffffff) >>> 0; };
const chunk = (type, data) => { const name = Buffer.from(type), size = Buffer.alloc(4), check = Buffer.alloc(4); size.writeUInt32BE(data.length); check.writeUInt32BE(crc(Buffer.concat([name, data]))); return Buffer.concat([size, name, data, check]); };
// A small, clearly synthetic screen-like PNG (the app render around it is real).
function image(n) {
  const width = 480, height = 180, header = Buffer.alloc(13); header.writeUInt32BE(width); header.writeUInt32BE(height, 4); header[8] = 8; header[9] = 2;
  const rows = Buffer.alloc(height * (width * 3 + 1));
  for (let y = 0; y < height; y++) for (let x = 0; x < width; x++) {
    const offset = y * (width * 3 + 1) + 1 + x * 3;
    const color = y < 28 ? [33, 50, 67] : x < 90 ? [223, 229, 234] : y > 115 && y < 144 && x > 115 && x < 115 + n * 85 ? [37, 115, 145] : [246, 248, 250];
    rows.set(color, offset);
  }
  return Buffer.concat([Buffer.from([137,80,78,71,13,10,26,10]), chunk("IHDR", header), chunk("IDAT", deflateSync(rows)), chunk("IEND", Buffer.alloc(0))]);
}
export const images = [image(1), image(2), image(3)];
const HEAD = "a".repeat(40), now = "2026-12-16T09:10:00Z";
export const STATES = ["with", "none"];
export function evidenceCard(state) {
  return { id: `card-evidence-${state}`, project: "demo", title: state === "with" ? "Review the checkout flow" : "Review without screenshots", description: "Fixture: session screenshot evidence", lane: "review", status: "running", assignee: { harness: "codex" }, target_branch: "main", autopilot: false, run_id: `run-evidence-${state}`, available_transitions: [], active_jobs: [], summary: "", created_at: now, updated_at: now, revision: 1, computer_use: { state: "in_force", request: { level: "browser", apps: [], sites: [], set_by: "owner", set_at: now } } };
}
export function evidenceRun(state) {
  const id = `run-evidence-${state}`, jobId = `job-evidence-${state}`;
  const artifacts = state === "with" ? images.map((bytes, i) => ({ id: "artifact-" + String(i + 1).repeat(32), name: `session-${String(i + 1).padStart(3, "0")}.png`, kind: "image", mime: "image/png", size: bytes.length, sha256: hash(bytes), run_id: id, job_id: jobId, worker_id: "worker-fixture", machine: "Fixture machine" })) : [];
  const receipts = artifacts.map((a, i) => {
    const r = { kind: "screenshot", schema_ver: 1, subject: jobId, target: null, inputs: [], observed: { source: "agent_session", label: "live_capture", tool: "browser.screenshot", requested_level: "browser", session_time: `2026-12-16T09:0${i}:00Z`, session_id: "fixture-session", file: a.name, bytes: a.size, sequence: i + 1 }, artifacts: [a.sha256], status: "captured", not_established: "Advisory: does not prove checks passed or an independent capture.", scope: { commit: HEAD, attempt: 1 }, produced_by: { worker: "worker-fixture", machine: "fixture" }, at_us: Date.parse(`2026-12-16T09:0${i}:00Z`) * 1000, signature: null };
    return { id: hash(canonical(r)), ...r };
  });
  const jobs = [{ id: jobId, stage: "implement", title: "Check the checkout flow", status: "completed", harness: "codex", attempt: 1, started_at: "2026-12-16T09:00:00Z", completed_at: now, result: { ok: true, summary: "Fixture implementation completed.", data: { git: { head: HEAD }, session_screenshots: { seen: state === "with" ? 8 : 0, kept: artifacts.length, skipped: state === "with" ? 5 : 0, receipts: receipts.slice().reverse() } } } }];
  return { id, card_id: `card-evidence-${state}`, project: "demo", title: evidenceCard(state).title, cycle: 0, status: "completed", created_at: now, updated_at: now, jobs, artifacts, events: [], messages: [], steps: jobs.map(({ result, ...job }) => ({ ...job, cycle: 0, status: "succeeded", summary: result.summary })) };
}
export function fixtureJSON(pathname) {
  const cards = STATES.map(evidenceCard);
  if (pathname === "/api/v2/cards") return { items: cards, next: null, seq: 1 };
  if (pathname === "/api/v1/snapshot") return { projects: [{ id: "demo", name: "Demo" }], cards, workers: [], runs: [], approvals: [], paused: false };
  if (pathname === "/api/v1/nodes") return { nodes: [] };
  if (["/api/v2/machines", "/api/v2/memory/preferences"].includes(pathname)) return { items: [] };
  if (pathname === "/api/v2/approvals") return { approvals: [] };
  if (pathname === "/api/v2/stops") return { stops: [], owner_stops: [] };
  for (const state of STATES) {
    const c = evidenceCard(state), run = evidenceRun(state);
    if (pathname === `/api/v2/cards/${c.id}` || pathname === `/api/v1/cards/${c.id}`) return c;
    if (pathname === `/api/v2/cards/${c.id}/runs`) return { items: [run], next: null, seq: 1 };
    if (pathname === `/api/v1/runs/${run.id}`) return run;
    if (pathname.includes(`/steps/job-evidence-${state}/transcript`)) return { items: [], entries: [], next: null, seq: 1 };
  }
  return null;
}
