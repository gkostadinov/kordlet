// The core loop of mission control in a real browser against a Rust controller: ask a status question, create a
// card and watch it move by patches alone, act on a blocked run from the inbox, and keep a draft across a reload.
import { test, expect } from "@playwright/test";

const base = process.env.KORDLET_BASE_URL ?? "";
const session = process.env.KORDLET_SESSION ?? "";

test.beforeEach(async ({ context }) => {
  const url = new URL(base);
  await context.addCookies([{ name: "kordlet_session", value: session, domain: url.hostname, path: "/" }]);
});

test("ask, create a card, watch it move, act from the inbox, keep a draft", async ({ page }) => {
  await page.goto("/app/");
  await expect(page.locator("#app")).toHaveAttribute("data-state", "ready");

  // A status question is answered from live state.
  await page.getByRole("button", { name: "Chat" }).click();
  await page.getByLabel("Message").fill("How is it going?");
  await page.getByLabel("Message").press("Enter");
  await expect(page.locator(".msg-hub").last()).toContainText("Answered from live state");

  // A new card appears in its lane from the stream's patch.
  await page.getByRole("button", { name: "Board" }).click();
  await page.getByLabel("Project").fill("demo");
  await page.getByLabel("Title").fill("Made in the browser");
  await page.getByLabel("What should be done?").fill("A card the browser test creates");
  await page.getByRole("button", { name: "New card" }).click();
  const card = page.locator('[data-lane="plan"] .card', { hasText: "Made in the browser" });
  await expect(card).toBeVisible();
  const id = await card.getAttribute("data-card");

  // A change made elsewhere arrives as a patch: a card made through the API shows up without a reload or a board
  // refetch.
  const listCalls = [];
  page.on("request", (r) => {
    if (r.url().includes("/api/v2/cards?")) listCalls.push(r.url());
  });
  const made = await page.evaluate(async () => {
    const r = await fetch("/api/v2/cards", {
      method: "POST",
      headers: { "content-type": "application/json", "idempotency-key": "made-elsewhere-01" },
      body: JSON.stringify({ project: "demo", title: "Made elsewhere", description: "Through the API", lane: "backlog" }),
    });
    return r.status;
  });
  expect(made).toBe(201);
  await expect(page.locator('[data-lane="backlog"] .card', { hasText: "Made elsewhere" })).toBeVisible();
  expect(listCalls).toEqual([]);
  expect(id).toBeTruthy();

  // The blocked run waits in the inbox with one action, and the action is taken.
  await page.getByRole("button", { name: /Needs you/ }).click();
  const item = page.locator(".inbox-item", { hasText: "Fix the login page" });
  await expect(item).toBeVisible();
  await item.getByRole("button", { name: "Retry" }).click();
  await expect(page.locator(".toast").last()).toContainText("Retry: done");

  // A draft typed before a reload is still there after it.
  await page.getByRole("button", { name: "Chat" }).click();
  await page.getByLabel("Message").fill("A draft that survives");
  await page.reload();
  await expect(page.locator("#app")).toHaveAttribute("data-state", "ready");
  await page.getByRole("button", { name: "Chat" }).click();
  await expect(page.getByLabel("Message")).toHaveValue("A draft that survives");
});
