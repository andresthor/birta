import { test, expect } from "@playwright/test";
import { spawn, ChildProcess } from "child_process";
import * as fs from "fs";
import * as os from "os";
import * as path from "path";
import { birtaEnv } from "../birta-env";

const PORT = 3473;
const BASE = `http://127.0.0.1:${PORT}`;

let proc: ChildProcess;
let dir: string;

test.beforeAll(async () => {
  dir = fs.mkdtempSync(path.join(os.tmpdir(), "birta-read-only-"));
  fs.writeFileSync(path.join(dir, "todo.md"), "# Todo\n\n- [ ] Task\n");

  const cwd = path.resolve(__dirname, "..");
  proc = spawn(
    "cargo",
    ["run", "--", "--no-open", "--read-only", "--light", "--port", String(PORT), path.join(dir, "todo.md")],
    { cwd, stdio: "pipe", env: birtaEnv() }
  );
  for (let i = 0; i < 240; i++) {
    try {
      if ((await fetch(`${BASE}/health`)).ok) return;
    } catch {
      // not ready yet
    }
    await new Promise((r) => setTimeout(r, 500));
  }
  throw new Error("birta did not start");
});

test.afterAll(() => {
  proc?.kill("SIGTERM");
  fs.rmSync(dir, { recursive: true, force: true });
});

test("checkboxes stay disabled, through live updates too", async ({ page }) => {
  let greeted = false;
  await page.routeWebSocket(/\/ws$/, (ws) => {
    const server = ws.connectToServer();
    server.onMessage((message) => {
      greeted = true;
      ws.send(message);
    });
  });

  await page.goto(BASE);
  const box = page.locator('.markdown-body input[type="checkbox"]');
  await expect.poll(() => greeted).toBe(true);
  await expect(box).toBeDisabled();

  fs.writeFileSync(path.join(dir, "todo.md"), "# Todo\n\n- [ ] Task\n- [ ] Another\n");
  await expect(box).toHaveCount(2);
  await expect(box.first()).toBeDisabled();
  await expect(box.last()).toBeDisabled();
});
