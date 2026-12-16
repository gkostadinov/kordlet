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
