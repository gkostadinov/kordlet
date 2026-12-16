import test from "node:test";
import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { fetchEvidenceImage, sessionScreenshotEvidence } from "./evidence.js";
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
