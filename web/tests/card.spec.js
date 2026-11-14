// The card page in a real browser against a Rust controller (BUILD_PLAN P10-03): open a card from the board, read
// its transcript, its changes and its time, steer it and see the delivery, then find it again with the command
// palette, and look at a landing train and the quota.
import { test, expect } from "@playwright/test";

const base = process.env.KORDLET_BASE_URL ?? "";
const session = process.env.KORDLET_SESSION ?? "";

test.beforeEach(async ({ context }) => {
  const url = new URL(base);
  await context.addCookies([{ name: "kordlet_session", value: session, domain: url.hostname, path: "/" }]);
});

test("a card's transcript, changes, time and steering, the palette, landing and quota", async ({ page }) => {
  await page.goto("/app/");
  await expect(page.locator("#app")).toHaveAttribute("data-state", "ready");

  // The card opens from the board.
  await page.getByRole("button", { name: "Board" }).click();
  await page.locator('[data-lane="implement"] .card', { hasText: "Add CSV export" }).click();
  const card = page.locator(".card-page");
  await expect(card.locator(".card-title")).toHaveText("Add CSV export");
  await expect(page).toHaveURL(/#card\/card-live$/);
  await expect(card.locator(".steps")).toContainText("Implement: running");

  // The owner pins a card to an agent from here; while the card has work running, the domain refuses the change
  // and the choice goes back to what it was.
  const agent = card.getByLabel("Agent", { exact: true });
  await expect(agent).toBeEnabled();
  const before = await agent.inputValue();
  await agent.selectOption("omp");
  await expect(card.locator(".agent-status")).toContainText("Wait for active card work");
  await expect(agent).toHaveValue(before);

  // The transcript of the running step, in order, with a tool call that opens to show its output.
  const tx = card.locator(".tx-list");
  await expect(tx.locator(".tx-entry")).toHaveCount(4);
  await expect(tx.locator(".tx-entry").first()).toContainText("Session started");
  await expect(tx).toContainText("All green.");
  const tool = tx.locator(".tx-tool", { hasText: "npm test" });
  await tool.locator(".tx-tool-head").click();
  await expect(tx.locator(".tx-tool", { hasText: "npm test" })).toContainText("3 passed");

  // The changes of this checkpoint, from its edits.
  await card.getByRole("tab", { name: "Changes" }).click();
  const file = card.locator('.diff-file[data-path="src/export.rs"]');
  await expect(file).toBeVisible();
  await file.locator("summary").click();
  await expect(file).toContainText("+ writes JSON");
  await expect(file).toContainText("- writes CSV");

  // Where the card's time went.
  await card.getByRole("tab", { name: "Time" }).click();
  await expect(card.locator(".time h3")).toContainText("Where the time went");

  // Steering goes to the running step and says what became of it.
  await card.getByRole("tab", { name: "Transcript" }).click();
  await card.getByLabel("Guidance", { exact: true }).fill("Also export JSON");
  await card.getByRole("button", { name: "Send" }).click();
  const state = card.locator(".steer-state").first();
  await expect(state).not.toHaveAttribute("data-delivery", "sending");
  await expect(state).toHaveAttribute("data-delivery", /queued|delivered|applied|rejected/);

  // Escape closes the card; the palette finds it again by a word of its title.
  await page.keyboard.press("Escape");
  await expect(card).toBeHidden();
  await page.keyboard.press("Control+k");
  const palette = page.locator(".palette");
  await expect(palette).toBeVisible();
  await palette.getByLabel("Find a card or an area").fill("CSV");
  await expect(palette.locator('[role="option"][data-kind="card"]')).toHaveText(["Add CSV export"]);
  await page.keyboard.press("Enter");
  await expect(card.locator(".card-title")).toHaveText("Add CSV export");
  await page.keyboard.press("Escape");

  // The palette also goes to an area: quota, shown in shares of windows, never in money.
  await page.keyboard.press("Control+k");
  await palette.getByLabel("Find a card or an area").fill("quota");
  await page.keyboard.press("Enter");
  const quota = page.locator('[data-region="quota"]');
  await expect(quota).toBeVisible();
  await expect(quota).toContainText("No accounts are pooled yet.");
  await expect(quota).not.toContainText("$");

  // A landing train by target.
  await page.getByRole("button", { name: "Landing" }).click();
  await page.getByLabel("Target").fill("acme/demo#main");
  await page.getByRole("button", { name: "Show train" }).click();
  await expect(page.locator('.train[data-target="acme/demo#main"]')).toContainText("Nothing waiting to land.");
});
