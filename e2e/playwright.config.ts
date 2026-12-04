import { defineConfig } from "@playwright/test";
import { birtaEnv } from "./birta-env";

export default defineConfig({
  testDir: "./tests",
  timeout: 30_000,
  retries: 0,
  use: {
    baseURL: "http://127.0.0.1:3456",
  },
  webServer: {
    command:
      "cargo run -- --no-open --port 3456 fixtures/test.md",
    url: "http://127.0.0.1:3456/health",
    reuseExistingServer: !process.env.CI,
    timeout: 120_000,
    cwd: __dirname,
    env: birtaEnv() as Record<string, string>,
  },
  projects: [
    {
      name: "chromium",
      use: { browserName: "chromium" },
    },
  ],
});
