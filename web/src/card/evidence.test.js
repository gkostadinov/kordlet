import test from "node:test";
import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { fetchEvidenceImage, missingText, sessionScreenshotEvidence } from "./evidence.js";
const head = "a".repeat(40), sha = "b".repeat(64);
const receipt = (at, commit = head) => ({ id: String(at), kind: "screenshot", observed: { label: "live_capture" }, scope: { commit }, at_us: at, artifacts: [sha] });
const artifact = { id: "artifact-" + "1".repeat(32), run_id: "run-1", job_id: "job-1", kind: "image", mime: "image/png", size: 3, sha256: sha, name: "session.png" };
test("advisory screenshots are ordered by session time and linked only to the same step's stored images", () => {
  const run = { jobs: [{ id: "job-1", result: { data: { git: { head }, session_screenshots: { seen: 5, kept: 2, skipped: 3, receipts: [receipt(20), receipt(10)] } } } }], artifacts: [artifact] };
  const [collection] = sessionScreenshotEvidence(run);
  assert.deepEqual(collection.images.map(image => image.receipt.at_us), [10, 20]);
  assert.equal(collection.seen, 5); assert.equal(collection.kept, 2); assert.equal(collection.skipped, 3);
  assert.ok(collection.images.every(image => !image.stale));
  assert.equal(sessionScreenshotEvidence({ ...run, artifacts: [{ ...artifact, job_id: "other" }] })[0].images.length, 0);
  run.jobs.push({ id: "job-2", result: { data: { git: { head: "c".repeat(40) } } } });
  assert.ok(sessionScreenshotEvidence(run)[0].images.every(image => image.stale));
});
test("missing and zero screenshot sets remain advisory", () => {
  assert.deepEqual(sessionScreenshotEvidence({ jobs: [] }), []);
  const [empty] = sessionScreenshotEvidence({ jobs: [{ result: { data: { session_screenshots: { seen: 0, kept: 0, skipped: 0, receipts: [] } } } }] });
  assert.equal(empty.kept, 0); assert.deepEqual(empty.images, []);
});
test("image preview verifies run identity, privacy headers, size and digest through the existing artifact route", async () => {
  const bytes = Uint8Array.from([1, 2, 3]), sha256 = createHash("sha256").update(bytes).digest("hex");
  const a = { ...artifact, sha256 };
  const get = async (url, options) => {
    assert.equal(url, `/api/v1/artifacts/${a.id}/file`);
    assert.equal(options.credentials, "same-origin"); assert.equal(options.cache, "no-store"); assert.equal(options.redirect, "error");
    return new Response(bytes, { headers: { "content-type": "image/png", "content-length": "3", "cache-control": "no-store" } });
  };
  assert.equal((await fetchEvidenceImage(a, "run-1", get)).size, 3);
  await assert.rejects(fetchEvidenceImage(a, "other", get), /metadata/);
  await assert.rejects(fetchEvidenceImage({ ...a, size: 9 * 1024 * 1024 }, "run-1", get), /metadata/);
  await assert.rejects(fetchEvidenceImage({ ...a, sha256: sha }, "run-1", get), /checksum/);
  await assert.rejects(fetchEvidenceImage(a, "run-1", async () => new Response(bytes)), /privately/);
});
test("owner-stop attempt history retains its receipts without duplicating a carried result and repeated image hashes keep their own filenames", () => {
  const first = { ...receipt(1000), id: "receipt-first", observed: { label: "live_capture", file: "first.png" } };
  const last = { ...receipt(2000), id: "receipt-last", observed: { label: "live_capture", file: "last.png" } };
  const result = { data: { session_screenshots: { seen: 2, kept: 2, skipped: 0, receipts: [last, first] } } };
  const [collection] = sessionScreenshotEvidence({ jobs: [{ id: "job-1", attempt: 2, result, attempt_history: [{ attempt: 1, result }] }], artifacts: [{ ...artifact, id: "first", name: "first.png" }, { ...artifact, id: "last", name: "last.png" }] });
  assert.equal(collection.job.attempt, 1);
  assert.deepEqual(collection.images.map(image => image.artifact.name), ["first.png", "last.png"]);
  assert.equal(sessionScreenshotEvidence({ jobs: [{ id: "job-1", attempt: 2, result, attempt_history: [{ attempt: 1, result }] }] }).length, 1);
  assert.deepEqual(sessionScreenshotEvidence({ jobs: [{ result: { data: { session_screenshots: { receipts: [null, { kind: "screenshot", observed: { label: "live_capture" }, artifacts: null }] } } } }] })[0].images, []);
});
test("a cancelled attempt's kept screenshots are shown with the counts the server records, and kept images it cannot list are counted beside them", () => {
  const receipts = [{ ...receipt(10), id: "receipt-1", observed: { label: "live_capture", file: "session-screenshot-1.png" } }, { ...receipt(20), id: "receipt-2", observed: { label: "live_capture", file: "session-screenshot-2.png" } }];
  const result = { ok: false, summary: "Session cancelled; advisory screenshots retained", data: { git: { head }, session_screenshots: { seen: 4, kept: 2, skipped: 2, receipts } } };
  const listed = receipts.map((r, i) => ({ ...artifact, id: "artifact-" + String(i + 1).repeat(32), name: r.observed.file, source: "agent_session", receipt_id: r.id }));
  const run = kinds => ({ jobs: [{ id: "job-1", attempt: 1, status: "cancelled", result: { ...result, artifacts: kinds } }], artifacts: kinds });
  const [fixed] = sessionScreenshotEvidence(run(listed));
  assert.equal(fixed.kept, 2); assert.equal(fixed.images.length, 2); assert.equal(fixed.missing, 0);
  // As a cancel stored them before its artifacts kept their kind and mime: the counts never claim images the view shows none of.
  const [before] = sessionScreenshotEvidence(run(listed.map(({ kind, mime, ...rest }) => rest)));
  assert.equal(before.images.length, 0); assert.equal(before.missing, 2);
  assert.equal(missingText(2), "2 kept screenshots are not available in this view. Screenshots are optional.");
  assert.equal(missingText(1), "1 kept screenshot is not available in this view. Screenshots are optional.");
});
test("an owner-stopped attempt's kept screenshots, listed with their attempt after a retry, belong to that attempt only", () => {
  const shot = { ...receipt(10), id: "receipt-shot", observed: { label: "live_capture", file: "session-screenshot-1.png" } };
  const stopped = { ok: false, data: { git: { head }, session_screenshots: { seen: 3, kept: 1, skipped: 2, receipts: [shot] } } };
  const retried = { ok: true, data: { git: { head }, session_screenshots: { seen: 1, kept: 1, skipped: 0, receipts: [{ ...shot, id: "receipt-retry", at_us: 30 }] } } };
  const current = { ...artifact, id: "artifact-" + "2".repeat(32), name: "session-screenshot-1.png" };
  const earlier = { ...current, id: "artifact-" + "1".repeat(32), attempt: 1 };
  const job = { id: "job-1", stage: "implement", attempt: 2, result: retried, attempt_history: [{ attempt: 1, reason: "owner_stop", result: stopped }] };
  const [first, second] = sessionScreenshotEvidence({ jobs: [job], artifacts: [current, earlier] });
  assert.equal(first.job.attempt, 1); assert.deepEqual(first.images.map(i => i.artifact.id), [earlier.id]); assert.equal(first.missing, 0);
  assert.equal(second.job.attempt, 2); assert.deepEqual(second.images.map(i => i.artifact.id), [current.id]); assert.equal(second.missing, 0);
  // Without the earlier attempt's listing its image is not borrowed from another attempt's, and the count says so.
  const alone = sessionScreenshotEvidence({ jobs: [job], artifacts: [{ ...current, attempt: 2 }] }).find(c => c.job.attempt === 1);
  assert.equal(alone.job.attempt, 1); assert.equal(alone.images.length, 0); assert.equal(alone.missing, 1);
});
