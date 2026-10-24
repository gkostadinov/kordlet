import test from "node:test";
import assert from "node:assert/strict";
import {
  normalizeController,
  quotaRemaining,
  safeIdentifier,
  validateToken,
} from "../src/lib/security.ts";

test("remote URLs use HTTPS and never include credentials or an API path", () => {
  assert.equal(
    normalizeController(" https://team.example.com/ "),
    "https://team.example.com",
  );
  for (const address of [
    "http://team.example.com",
    "https://name:password@team.example.com",
    "https://team.example.com/api/v1",
    "https://team.example.com?token=private",
    "https://team.example.com#fragment",
    "file:///private/key",
  ]) {
    assert.throws(() => normalizeController(address));
  }
});
test("local HTTP requires both an explicit toggle and development build", () => {
  assert.equal(
    normalizeController("http://127.0.0.1:8787", true, true),
    "http://127.0.0.1:8787",
  );
  assert.throws(() =>
    normalizeController("http://127.0.0.1:8787", true, false),
  );
  assert.throws(() =>
    normalizeController("http://127.0.0.1:8787", false, true),
  );
  assert.throws(() => normalizeController("http://10.0.0.5:8787", true, true));
});
test("unknown quotas remain unknown rather than looking empty or unlimited", () => {
  assert.equal(quotaRemaining(undefined), null);
  assert.equal(quotaRemaining(null), null);
  assert.equal(quotaRemaining(NaN), null);
  assert.equal(quotaRemaining(101), null);
  assert.equal(quotaRemaining(0), 100);
  assert.equal(quotaRemaining(100), 0);
  assert.equal(quotaRemaining(47.5), 52.5);
});
test("machine identifiers and secure-record size are bounded", () => {
  assert.equal(safeIdentifier("ubuntu-vm-2"), "ubuntu-vm-2");
  assert.throws(() => safeIdentifier("../controller"));
  assert.throws(() => validateToken("short"));
  assert.throws(() => validateToken("x".repeat(1025)));
  assert.equal(validateToken("x".repeat(64)), "x".repeat(64));
});
