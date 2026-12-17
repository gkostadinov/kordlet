import test from "node:test";
import assert from "node:assert/strict";
import { firstAgentEvidence, quickDraft, repositoryDefault, sessionResume } from "../src/lib/evidence.ts";
test("resume text requires explicit saved-session evidence and preserves the server's shell quoting", () => {
  const session = { stage:"implement", persistent:true, resumable:true, copy_command:"Set-Location -LiteralPath 'C:\\work dir'; if ($?) { & 'codex' 'resume' 'session-id' }" };
  assert.equal(sessionResume(session).command, session.copy_command);
  assert.equal(sessionResume({ ...session, copy_command:null }).command, null);
  assert.equal(sessionResume({ ...session, resumable:false }).command, null);
  assert.equal(sessionResume({ ...session, persistent:undefined }).command, null);
});
test("context-only and ephemeral sessions never expose a resume command", () => {
  const session = { stage:"evidence_answer", persistent:true, resumable:true, copy_command:"must not appear" };
  assert.deepEqual(sessionResume(session), {command:null,label:"Context only · not saved"});
  assert.deepEqual(sessionResume({...session,stage:"plan",persistent:false}), {command:null,label:"Ephemeral · not saved"});
});
test("repository default is used only when discovery confirms that exact branch", () => {
  assert.equal(repositoryDefault({ available:true, default_branch:"trunk", branches:[{name:"trunk",protected:true}] }), "trunk");
  assert.equal(repositoryDefault({ available:false, default_branch:"main", branches:[] }), undefined);
  assert.equal(repositoryDefault({ available:true, default_branch:"main", branches:[{name:"preview",protected:false}] }), undefined);
});
test("one prompt starts autopilot without pinning all swarm tasks to a default harness", () => {
  const draft = quickDraft(
    " Build the release checklist\nInclude exact acceptance checks. ",
    "preview",
  );
  assert.equal(draft.title, "Build the release checklist");
  assert.equal(draft.autopilot, true);
  assert.ok(!("assignee" in draft));
  assert.equal(draft.target_branch, "preview");
});
test("unset defaults stay absent so the controller can resolve project policy", () => {
  assert.ok(!("target_branch" in quickDraft("Build it")));
  assert.equal(quickDraft("Build it", null).target_branch, null);
  assert.throws(() => quickDraft("  "));
});
test("first-agent timing requires a real action receipt and never uses lease assignment", () => {
  const created = "2026-10-24T01:00:00Z";
  assert.equal(firstAgentEvidence(created, undefined), null);
  assert.equal(firstAgentEvidence(created, null), null);
  const actual = firstAgentEvidence(created, "2026-10-24T01:00:03.250Z");
  assert.equal(actual.elapsed_seconds, 3.25);
  assert.equal(firstAgentEvidence("invalid", created).elapsed_seconds, null);
});

test("session screenshots preserve counts, time order, step association and stale source heads", async () => {
  const { sessionScreenshotEvidence, screenshotReceiptText } = await import("../src/lib/evidence.ts");
  const sha = "b".repeat(64), head = "a".repeat(40);
  const receipt = at_us => ({ id: "r" + at_us, kind: "screenshot", observed: { label: "live_capture", tool: "browser", requested_level: "browser" }, artifacts: [sha], scope: { commit: head }, at_us });
  const run = { jobs: [{ id: "j1", result: { data: { git: { head }, session_screenshots: { seen: 5, kept: 2, skipped: 3, receipts: [receipt(2000), receipt(1000)] } } } }], artifacts: [{ id: "a", job_id: "j1", name: "session.png", sha256: sha, kind: "image" }] };
  const [collection] = sessionScreenshotEvidence(run);
  assert.deepEqual(collection.images.map(image => image.receipt.at_us), [1000, 2000]);
  assert.equal(collection.seen, 5); assert.equal(collection.kept, 2); assert.equal(collection.skipped, 3);
  assert.ok(collection.images.every(image => !image.stale));
  assert.match(screenshotReceiptText(receipt(1000)), /1970-01-01T00:00:00.001Z · browser · browser · live_capture/);
  assert.equal(sessionScreenshotEvidence({ ...run, artifacts: [{ ...run.artifacts[0], job_id: "other" }] })[0].images.length, 0);
  run.jobs.push({ id: "j2", result: { data: { git: { head: "c".repeat(40) } } } });
  assert.ok(sessionScreenshotEvidence(run)[0].images.every(image => image.stale));
});
test("empty session screenshots are optional and safe to show", async () => {
  const { sessionScreenshotEvidence } = await import("../src/lib/evidence.ts");
  assert.deepEqual(sessionScreenshotEvidence({ jobs: [] }), []);
  const [empty] = sessionScreenshotEvidence({ jobs: [{ result: { data: { session_screenshots: { seen: 0, kept: 0, skipped: 0, receipts: [] } } } }] });
  assert.equal(empty.kept, 0); assert.deepEqual(empty.images, []);
});
test("owner-stop attempt receipts remain visible once when a retry carries its result", async () => {
  const { sessionScreenshotEvidence, screenshotReceiptText } = await import("../src/lib/evidence.ts");
  const receipts = ["last.png", "first.png"].map((file, i) => ({ id: file, kind: "screenshot", observed: { label: "live_capture", file }, artifacts: ["same-image"], scope: {}, at_us: 2000 - i * 1000 }));
  const result = { data: { session_screenshots: { seen: 2, kept: 2, skipped: 0, receipts } } };
  const run = { jobs: [{ id: "j", attempt: 2, result, attempt_history: [{ attempt: 1, result }] }], artifacts: ["first.png", "last.png"].map(name => ({ id: name, name, job_id: "j", sha256: "same-image", kind: "image" })) };
  const collections = sessionScreenshotEvidence(run);
  assert.equal(collections.length, 1); assert.equal(collections[0].job.attempt, 1);
  assert.deepEqual(collections[0].images.map(image => image.artifact.name), ["first.png", "last.png"]);
  assert.match(screenshotReceiptText({ at_us: Number.MAX_VALUE, observed: {} }), /Time unavailable/);
  assert.deepEqual(sessionScreenshotEvidence({ jobs: [{ result: { data: { session_screenshots: { receipts: [null, { kind: "screenshot", observed: { label: "live_capture" }, artifacts: null }] } } } }] })[0].images, []);
});
test("a cancelled attempt's kept screenshots are shown with the counts the server records, and kept images it cannot list are counted beside them", async () => {
  const { sessionScreenshotEvidence, missingScreenshotsText } = await import("../src/lib/evidence.ts");
  const sha = "b".repeat(64), head = "a".repeat(40);
  const receipts = [1, 2].map(n => ({ id: "receipt-" + n, kind: "screenshot", observed: { label: "live_capture", file: `session-screenshot-${n}.png` }, artifacts: [sha], scope: { commit: head }, at_us: n * 1000 }));
  const listed = receipts.map((r, i) => ({ id: "artifact-" + String(i + 1).repeat(32), name: r.observed.file, job_id: "j", run_id: "r", sha256: sha, size: 3, kind: "image", mime: "image/png", source: "agent_session", receipt_id: r.id }));
  const run = artifacts => ({ jobs: [{ id: "j", attempt: 1, status: "cancelled", result: { ok: false, artifacts, data: { git: { head }, session_screenshots: { seen: 4, kept: 2, skipped: 2, receipts } } } }], artifacts });
  const [fixed] = sessionScreenshotEvidence(run(listed));
  assert.equal(fixed.kept, 2); assert.equal(fixed.images.length, 2); assert.equal(fixed.missing, 0);
  const [before] = sessionScreenshotEvidence(run(listed.map(({ kind, mime, ...rest }) => rest)));
  assert.equal(before.images.length, 0); assert.equal(before.missing, 2);
  assert.equal(missingScreenshotsText(2), "2 kept screenshots are not available in this view. Screenshots are optional.");
  assert.equal(missingScreenshotsText(1), "1 kept screenshot is not available in this view. Screenshots are optional.");
});
test("an owner-stopped attempt's kept screenshots, listed with their attempt after a retry, belong to that attempt only", async () => {
  const { sessionScreenshotEvidence } = await import("../src/lib/evidence.ts");
  const sha = "b".repeat(64), head = "a".repeat(40);
  const shot = { id: "receipt-shot", kind: "screenshot", observed: { label: "live_capture", file: "session-screenshot-1.png" }, artifacts: [sha], scope: { commit: head }, at_us: 10 };
  const stopped = { ok: false, data: { git: { head }, session_screenshots: { seen: 3, kept: 1, skipped: 2, receipts: [shot] } } };
  const retried = { ok: true, data: { git: { head }, session_screenshots: { seen: 1, kept: 1, skipped: 0, receipts: [{ ...shot, id: "receipt-retry", at_us: 30 }] } } };
  const current = { id: "artifact-" + "2".repeat(32), name: "session-screenshot-1.png", job_id: "j", run_id: "r", sha256: sha, size: 3, kind: "image", mime: "image/png" };
  const earlier = { ...current, id: "artifact-" + "1".repeat(32), attempt: 1 };
  const job = { id: "j", stage: "implement", attempt: 2, result: retried, attempt_history: [{ attempt: 1, result: stopped }] };
  const [first, second] = sessionScreenshotEvidence({ jobs: [job], artifacts: [current, earlier] });
  assert.equal(first.job.attempt, 1); assert.deepEqual(first.images.map(i => i.artifact.id), [earlier.id]); assert.equal(first.missing, 0);
  assert.equal(second.job.attempt, 2); assert.deepEqual(second.images.map(i => i.artifact.id), [current.id]); assert.equal(second.missing, 0);
  const alone = sessionScreenshotEvidence({ jobs: [job], artifacts: [{ ...current, attempt: 2 }] }).find(c => c.job.attempt === 1);
  assert.equal(alone.job.attempt, 1); assert.equal(alone.images.length, 0); assert.equal(alone.missing, 1);
});
