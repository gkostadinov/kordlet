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
    const color = y < 28 ? [33, 50, 67] : x < 90 ? [223, 229, 234] : y > 115 && y < 144 && x > 115 && x < 115 + ((n - 1) % 4 + 1) * 85 ? (n > 3 ? [145, 75, 37] : [37, 115, 145]) : y > 60 && y < 80 && x > 115 && x < 115 + n * 30 ? [90, 120, 90] : [246, 248, 250];
    rows.set(color, offset);
  }
  return Buffer.concat([Buffer.from([137,80,78,71,13,10,26,10]), chunk("IHDR", header), chunk("IDAT", deflateSync(rows)), chunk("IEND", Buffer.alloc(0))]);
}
// Images 1-3: a finished session; 4-5: a cancelled attempt; 6-7: an attempt stopped for the owner; 8: its retry.
export const images = [1, 2, 3, 4, 5, 6, 7, 8].map(image);
const HEAD = "a".repeat(40), now = "2026-12-16T09:10:00Z";
export const STATES = ["with", "none", "cancelled", "stopped"];
const TITLES = { with: "Review the checkout flow", none: "Review without screenshots", cancelled: "Fixture: cancelled session kept screenshots", stopped: "Fixture: owner-stopped session, then retried" };
/** What each state's evidence view must show: per attempt, its counts and its images' names in time order. */
export const EXPECTED = {
  with: [{ heading: "implement · attempt 1", counts: "8 seen · 3 kept · 5 skipped", names: ["session-001.png", "session-002.png", "session-003.png"] }],
  none: [{ heading: "implement · attempt 1", counts: "0 seen · 0 kept · 0 skipped", names: [] }],
  cancelled: [{ heading: "implement · attempt 1", counts: "6 seen · 2 kept · 4 skipped", names: ["session-screenshot-000000000001.png", "session-screenshot-000000000002.png"] }],
  stopped: [{ heading: "implement · attempt 1", counts: "3 seen · 2 kept · 1 skipped", names: ["session-screenshot-000000000001.png", "session-screenshot-000000000002.png"] },
    { heading: "implement · attempt 2", counts: "2 seen · 1 kept · 1 skipped", names: ["session-screenshot-000000000001.png"] }],
};
export function evidenceCard(state) {
  return { id: `card-evidence-${state}`, project: "demo", title: TITLES[state], description: "Fixture: session screenshot evidence", lane: "review", status: "running", assignee: { harness: "codex" }, target_branch: "main", autopilot: false, run_id: `run-evidence-${state}`, available_transitions: [], active_jobs: [], summary: "", created_at: now, updated_at: now, revision: 1, computer_use: { state: "in_force", request: { level: "browser", apps: [], sites: [], set_by: "owner", set_at: now } } };
}
/** The stored metadata and receipts of a session's kept images (numbers index `images`), at minutes from 09:00. */
function session(runId, jobId, attempt, numbers, minutes) {
  const artifacts = numbers.map((n, i) => ({ id: "artifact-" + String(n).repeat(32), name: `session-screenshot-${String(i + 1).padStart(12, "0")}.png`, kind: "image", mime: "image/png", size: images[n - 1].length, sha256: hash(images[n - 1]), run_id: runId, job_id: jobId, project: "demo", suffix: ".png", machine: "Fixture machine" }));
  const receipts = artifacts.map((a, i) => {
    const time = `2026-12-16T09:${String(minutes[i]).padStart(2, "0")}:00Z`;
    const r = { kind: "screenshot", schema_ver: 1, subject: jobId, target: null, inputs: [], observed: { source: "agent_session", label: "live_capture", tool: "browser.screenshot", requested_level: "browser", session_time: time, session_id: `fixture-session-${attempt}`, file: a.name, bytes: a.size, sequence: i + 1 }, artifacts: [a.sha256], status: "captured", not_established: "Advisory: does not prove checks passed or an independent capture.", scope: { commit: HEAD, attempt }, produced_by: { worker: "worker-fixture", machine: "fixture" }, at_us: Date.parse(time) * 1000, signature: null };
    return { id: hash(canonical(r)), ...r };
  });
  return { artifacts, receipts };
}
/** As the fixed controller serves them: a cancel keeps its images' validated kind and mime beside v1's fields, and
 * a retried step's run lists the stopped attempt's kept images, labelled with that attempt, after the current ones. */
function laterRun(state) {
  const id = `run-evidence-${state}`, jobId = `job-evidence-${state}`, base = { id: jobId, stage: "implement", title: "Check the checkout flow", harness: "codex", started_at: "2026-12-16T09:00:00Z" };
  let jobs, artifacts;
  if (state === "cancelled") {
    const kept = session(id, jobId, 1, [4, 5], [1, 4]);
    const listed = kept.artifacts.map((a, i) => ({ ...a, source: "agent_session", receipt_id: kept.receipts[i].id }));
    jobs = [{ ...base, status: "cancelled", attempt: 1, completed_at: now, result: { ok: false, summary: "Session cancelled; advisory screenshots retained", artifacts: listed, data: { git: { head: HEAD }, session_screenshots: { seen: 6, kept: 2, skipped: 4, receipts: kept.receipts } } } }];
    artifacts = listed;
  } else {
    const stopped = session(id, jobId, 1, [6, 7], [1, 3]), retried = session(id, jobId, 2, [8], [7]);
    const first = { ok: false, summary: "Stopped: the owner took the screen.", artifacts: stopped.artifacts.map(({ id, sha256 }) => ({ id, sha256 })), data: { git: { head: HEAD }, session_screenshots: { seen: 3, kept: 2, skipped: 1, receipts: stopped.receipts } } };
    jobs = [{ ...base, status: "succeeded", attempt: 2, completed_at: now, attempt_history: [{ attempt: 1, reason: "screen_unavailable", worker_id: "worker-fixture", summary: first.summary, result: first }],
      result: { ok: true, summary: "Fixture implementation completed after the retry.", artifacts: retried.artifacts, data: { git: { head: HEAD }, session_screenshots: { seen: 2, kept: 1, skipped: 1, receipts: retried.receipts } } } }];
    artifacts = [...retried.artifacts, ...stopped.artifacts.map(a => ({ ...a, attempt: 1 }))];
  }
  return { id, card_id: `card-evidence-${state}`, project: "demo", title: TITLES[state], cycle: 0, status: state === "cancelled" ? "cancelled" : "completed", created_at: now, updated_at: now, jobs, artifacts, events: [], messages: [], steps: jobs.map(({ result, attempt_history, ...job }) => ({ ...job, cycle: 0, summary: result.summary })) };
}
export function evidenceRun(state) {
  if (state === "cancelled" || state === "stopped") return laterRun(state);
  const id = `run-evidence-${state}`, jobId = `job-evidence-${state}`;
  const artifacts = state === "with" ? images.slice(0, 3).map((bytes, i) => ({ id: "artifact-" + String(i + 1).repeat(32), name: `session-${String(i + 1).padStart(3, "0")}.png`, kind: "image", mime: "image/png", size: bytes.length, sha256: hash(bytes), run_id: id, job_id: jobId, worker_id: "worker-fixture", machine: "Fixture machine" })) : [];
  const receipts = artifacts.map((a, i) => {
    const r = { kind: "screenshot", schema_ver: 1, subject: jobId, target: null, inputs: [], observed: { source: "agent_session", label: "live_capture", tool: "browser.screenshot", requested_level: "browser", session_time: `2026-12-16T09:0${i}:00Z`, session_id: "fixture-session", file: a.name, bytes: a.size, sequence: i + 1 }, artifacts: [a.sha256], status: "captured", not_established: "Advisory: does not prove checks passed or an independent capture.", scope: { commit: HEAD, attempt: 1 }, produced_by: { worker: "worker-fixture", machine: "fixture" }, at_us: Date.parse(`2026-12-16T09:0${i}:00Z`) * 1000, signature: null };
    return { id: hash(canonical(r)), ...r };
  });
  const jobs = [{ id: jobId, stage: "implement", title: "Check the checkout flow", status: "completed", harness: "codex", attempt: 1, started_at: "2026-12-16T09:00:00Z", completed_at: now, result: { ok: true, summary: "Fixture implementation completed.", data: { git: { head: HEAD }, session_screenshots: { seen: state === "with" ? 8 : 0, kept: artifacts.length, skipped: state === "with" ? 5 : 0, receipts: receipts.slice().reverse() } } } }];
  return { id, card_id: `card-evidence-${state}`, project: "demo", title: TITLES[state], cycle: 0, status: "completed", created_at: now, updated_at: now, jobs, artifacts, events: [], messages: [], steps: jobs.map(({ result, ...job }) => ({ ...job, cycle: 0, status: "succeeded", summary: result.summary })) };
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
