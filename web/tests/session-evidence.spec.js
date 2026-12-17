import { test, expect } from "@playwright/test";
import fs from "node:fs";
import path from "node:path";
import { fixtureJSON, images } from "./fixtures/session-evidence.js";
const root = path.resolve(import.meta.dirname, "..");
export async function fixtureRoute(route) {
  const url = new URL(route.request().url()), p = url.pathname;
  if (p.startsWith("/app/")) {
    const file = path.join(root, p.slice(5) || "index.html");
    if (!file.startsWith(root) || !fs.existsSync(file) || fs.statSync(file).isDirectory()) return route.fulfill({ status: 404 });
    return route.fulfill({ contentType: file.endsWith(".js") ? "text/javascript" : file.endsWith(".css") ? "text/css" : "text/html", body: fs.readFileSync(file) });
  }
  if (p === "/api/v2/stream") return;
  const image = /^\/api\/v1\/artifacts\/artifact-([1-8])\1{31}\/file$/.exec(p);
  if (image) { const bytes = images[Number(image[1]) - 1]; return route.fulfill({ contentType: "image/png", headers: { "cache-control": "no-store", "content-length": String(bytes.length) }, body: bytes }); }
  return route.fulfill({ contentType: "application/json", body: JSON.stringify(fixtureJSON(p) ?? { items: [], entries: [], next: null }) });
}
test("fixture card shows chronological advisory session images, original receipts and counts; empty session remains optional", async ({ context, page }) => {
  await context.route("http://localhost:43999/**", fixtureRoute);
  await page.goto("http://localhost:43999/app/#card/card-evidence-with");
  await page.getByRole("tab", { name: "Evidence", exact: true }).click();
  const evidence = page.getByRole("region", { name: "Session screenshots", exact: true });
  await expect(evidence).toContainText("8 seen · 3 kept · 5 skipped");
  await expect(evidence.locator("h5")).toHaveText(["session-001.png", "session-002.png", "session-003.png"]);
  await evidence.getByRole("button", { name: "View session-001.png" }).click();
  await expect(evidence.getByRole("img")).toBeVisible();
  await evidence.locator("summary").first().click();
  await expect(evidence.locator("pre").first()).toContainText('"label": "live_capture"');
  await expect(evidence).toContainText("not independent captures");
  await page.goto("http://localhost:43999/app/#card/card-evidence-none");
  await page.getByRole("tab", { name: "Evidence", exact: true }).click();
  await expect(evidence).toContainText("0 seen · 0 kept · 0 skipped");
  await expect(evidence).toContainText("Screenshots are optional");
  await expect(evidence.getByRole("img")).toHaveCount(0);
});
test("fixture cards keep a cancelled attempt's and an owner-stopped, retried attempt's screenshots visible with counts that match them", async ({ context, page }) => {
  await context.route("http://localhost:43999/**", fixtureRoute);
  const evidence = page.getByRole("region", { name: "Session screenshots", exact: true });
  for (const [state, groups] of Object.entries({ cancelled: [["implement · attempt 1", "6 seen · 2 kept · 4 skipped", 2]], stopped: [["implement · attempt 1", "3 seen · 2 kept · 1 skipped", 2], ["implement · attempt 2", "2 seen · 1 kept · 1 skipped", 1]] })) {
    await page.goto(`http://localhost:43999/app/#card/card-evidence-${state}`);
    await page.getByRole("tab", { name: "Evidence", exact: true }).click();
    const steps = evidence.locator(".session-evidence-step");
    await expect(steps).toHaveCount(groups.length);
    for (const [i, [heading, counts, images]] of groups.entries()) {
      await expect(steps.nth(i).locator("h4")).toHaveText(heading);
      await expect(steps.nth(i).locator(".session-evidence-counts")).toHaveText(counts);
      await expect(steps.nth(i).locator("h5")).toHaveCount(images);
    }
    await expect(evidence).not.toContainText("No session screenshots kept");
    await expect(evidence).not.toContainText("not available in this view");
    await steps.first().getByRole("button", { name: /^View / }).first().click();
    await expect(steps.first().getByRole("img")).toBeVisible();
  }
});
