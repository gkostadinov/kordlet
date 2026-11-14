// Browser tests of mission control. They run against a live controller the Rust test kit starts
// (crates/kordlet-testkit/tests/web_core_loop.rs), which passes its address and an owner session in the environment.
import { defineConfig } from "@playwright/test";

export default defineConfig({
  testDir: "tests",
  timeout: 60_000,
  retries: 0,
  workers: 1,
  reporter: [["list"]],
  use: {
    baseURL: process.env.KORDLET_BASE_URL,
    headless: true,
    trace: "off",
  },
  projects: [{ name: "chromium", use: { browserName: "chromium" } }],
});
