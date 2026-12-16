import test from "node:test";
import assert from "node:assert/strict";
import { imageDataURI, MAX_PREVIEW_BYTES, MAX_ARTIFACT_PREVIEW_BYTES, validateImageArtifact } from "../src/lib/images.ts";

const image = { id: "artifact-" + "a".repeat(32), run_id: "run-current", kind: "image", mime: "image/png", size: 8, sha256: "b".repeat(64) };
test("image admission requires selected run, supported raster type and bounded metadata", () => {
  validateImageArtifact("run-current", image);
  assert.throws(() => validateImageArtifact("run-other", image));
  assert.throws(() => validateImageArtifact("run-current", { ...image, id: "../../credential" }));
  assert.throws(() => validateImageArtifact("run-current", { ...image, mime: "image/svg+xml" }));
  assert.throws(() => validateImageArtifact("run-current", { ...image, size: MAX_ARTIFACT_PREVIEW_BYTES + 1 }));
  assert.throws(() => validateImageArtifact("run-current", { ...image, sha256: "missing" }));
});
test("private image URIs use verified-format bytes rather than remote credential URLs", () => {
  const signature = Uint8Array.from([137,80,78,71,13,10,26,10]);
  assert.equal(imageDataURI(signature,"image/png"), "data:image/png;base64,iVBORw0KGgo=");
  const long = new Uint8Array(24580); long.set(signature);
  assert.equal(imageDataURI(long,"image/png"), "data:image/png;base64,"+Buffer.from(long).toString("base64"));
  assert.throws(() => imageDataURI(new TextEncoder().encode("<svg></svg>"),"image/png"));
  assert.throws(() => imageDataURI(signature,"text/html"));
});

test("session artifact previews admit the worker image cap while attachment previews retain their limit", () => {
  validateImageArtifact("run-current", { ...image, size: MAX_ARTIFACT_PREVIEW_BYTES });
  const bytes = new Uint8Array(MAX_PREVIEW_BYTES + 1); bytes.set([137,80,78,71,13,10,26,10]);
  assert.throws(() => imageDataURI(bytes, "image/png"), /limit/);
  assert.ok(imageDataURI(bytes, "image/png", MAX_ARTIFACT_PREVIEW_BYTES).startsWith("data:image/png;base64,"));
});
