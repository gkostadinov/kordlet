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
  const image = /^\/api\/v1\/artifacts\/artifact-([123])\1{31}\/file$/.exec(p);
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
