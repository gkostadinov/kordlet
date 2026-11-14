// Approvals, memory and learning in a real browser against a Rust controller (BUILD_PLAN P10-04): a tier 2
// approval decided in place, a tier 3 one sent from the inbox to its own page (which shows what the passkey would
// sign) and declined there, memory searched with the notes sessions left, and the learning lists.
import { test, expect } from "@playwright/test";

const base = process.env.KORDLET_BASE_URL ?? "";
const session = process.env.KORDLET_SESSION ?? "";

test.beforeEach(async ({ context }) => {
  const url = new URL(base);
  await context.addCookies([{ name: "kordlet_session", value: session, domain: url.hostname, path: "/" }]);
});

test("the approval page offers a passkey sign-in to a browser without a session", async ({ browser }) => {
  const fresh = await browser.newContext({ baseURL: base });
  const page = await fresh.newPage();
  await page.goto("/app/approve.html?id=ap-anything");
  const own = page.locator("#approve");
  await expect(own).toHaveAttribute("data-state", "signed-out");
  await expect(own.getByRole("button", { name: "Sign in with a passkey" })).toBeVisible();
  await fresh.close();
});

test("approvals with what they would do, memory and learning", async ({ page }) => {
  await page.goto("/app/");
  await expect(page.locator("#app")).toHaveAttribute("data-state", "ready");

  // Both approvals wait, each with its target, blast radius and payload hash.
  await page.getByRole("button", { name: "Approvals" }).click();
  const region = page.locator('[data-region="approvals"]');
  const deploy = region.locator(".approval", { hasText: "Deploy demo to staging" });
  const host = region.locator(".approval", { hasText: "Restart the host's container service" });
  await expect(region.locator(".approval")).toHaveCount(2);
  await expect(deploy).toContainText("staging/demo");
  await expect(deploy).toContainText("One environment");
  await expect(deploy.locator(".hash")).toHaveText(/^[0-9a-f]{64}$/);
  // What the controller knows comes first; the requester's words are labelled as theirs, whole.
  await expect(deploy.locator(".approval-action")).toHaveText("T2 · deploy.run");
  await expect(deploy.locator(".approval-note-label")).toContainText("Requester's note");
  await expect(deploy.locator(".approval-note")).toHaveText("+ image: demo:2\n- image: demo:1");
  await expect(host.getByRole("button", { name: "Approve with a passkey" })).toBeVisible();

  // Tier 2 is approved in place, and leaves the list.
  const decided = page.waitForResponse((r) => r.url().includes("/decide") && r.request().method() === "POST");
  await deploy.getByRole("button", { name: "Approve", exact: true }).click();
  expect((await decided).status()).toBe(200);
  await expect(region.locator(".approval", { hasText: "Deploy demo to staging" })).toHaveCount(0);

  // Tier 3 waits in the inbox, whose action opens the approval's own page.
  await page.getByRole("button", { name: /Needs you/ }).click();
  const item = page.locator(".inbox-item", { hasText: "Restart the host's container service" });
  await item.getByRole("button", { name: "Approve with a passkey" }).click();
  await expect(page).toHaveURL(/\/app\/approve\.html\?id=/);
  const own = page.locator("#approve");
  await expect(own).toHaveAttribute("data-state", "ready");
  await expect(own.getByRole("heading", { name: "Approval" })).toBeVisible();
  await expect(own).toContainText("A whole host machine");
  await expect(own).toContainText("Your passkey signs exactly this payload");
  await expect(own.locator(".hash")).toHaveText(/^[0-9a-f]{64}$/);
  await own.getByRole("button", { name: "Decline" }).click();
  await expect(own).toHaveAttribute("data-state", "decided");
  await page.reload();
  await expect(own).toContainText("This approval is declined.");

  // Memory: a search finds the fact with its trust; the note a session left waits for consolidation.
  await page.goto("/app/");
  await page.getByRole("button", { name: "Memory" }).click();
  const memory = page.locator('[data-region="memory"]');
  await memory.getByLabel("Search memory").fill("exporter");
  await memory.getByRole("button", { name: "Search" }).click();
  await expect(memory.locator(".fact")).toContainText(["the exporter of demo writes CSV files"]);
  await expect(memory.locator(".fact").first()).toContainText("Verified");
  await expect(memory.locator(".note")).toContainText("it also writes JSON now");
  await expect(memory.locator(".disputes")).toContainText("No disputes.");

  // Learning: four lists, empty on a new controller.
  await page.getByRole("button", { name: "Learning" }).click();
  const learning = page.locator('[data-region="learning"]');
  await expect(learning.getByRole("tab")).toHaveText(["Learned", "Trying", "Every change", "Reverted"]);
  await expect(learning.locator(".changes")).toContainText("Nothing here yet.");
  await expect(learning.locator(".learning-scopes")).toContainText("No eval directory is configured");
  await learning.getByRole("tab", { name: "Reverted" }).click();
  await expect(learning.getByRole("tab", { name: "Reverted" })).toHaveAttribute("aria-selected", "true");

  // Campaigns: the list, and the brief a session of one is told.
  await page.getByRole("button", { name: "Campaigns" }).click();
  const campaigns = page.locator('[data-region="campaigns"]');
  await campaigns.getByRole("button", { name: "faster-tests" }).click();
  await expect(campaigns.locator(".brief")).toContainText("Halve the test suite's wall-clock");
  await expect(campaigns.locator(".brief")).toContainText("No test is skipped to get there");

  // Machines: slots, harnesses with their permission mode, and the bypass badge.
  await page.getByRole("button", { name: "Machines" }).click();
  const machine = page.locator('[data-machine="mac-worker"]');
  await expect(machine.locator("h3")).toHaveText("MacBook");
  await expect(machine.locator(".bypass")).toBeVisible();
  await expect(machine).toContainText("claude: bypasses permission checks");
  await expect(machine).toContainText("Attested routes: not recorded yet.");
});
