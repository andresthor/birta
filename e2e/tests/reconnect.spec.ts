import { test, expect } from "@playwright/test";
import { spawn, ChildProcess } from "child_process";
import * as fs from "fs";
import * as os from "os";
import * as path from "path";
import { birtaEnv } from "../birta-env";

const PORT = 3470;
const BASE = `http://127.0.0.1:${PORT}`;

let proc: ChildProcess;
let dir: string;

test.beforeAll(async () => {
  dir = fs.mkdtempSync(path.join(os.tmpdir(), "birta-reconnect-"));
  fs.writeFileSync(path.join(dir, "start.md"), "# Start\n\n[Other](other.md)\n\n- [ ] Task\n");
  fs.writeFileSync(path.join(dir, "other.md"), "# Other\n\nbefore\n");

  const cwd = path.resolve(__dirname, "..");
  // Fixed variant: a variant mismatch makes every reconnect refetch the page anyway
  proc = spawn(
    "cargo",
    ["run", "--", "--no-open", "--keep-alive", "--light", "--port", String(PORT), path.join(dir, "start.md")],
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

test("a page catches up on edits made while it was disconnected", async ({ page }) => {
  let offline = false;
  const drops: (() => Promise<void>)[] = [];
  await page.routeWebSocket(/\/ws$/, (ws) => {
    if (offline) {
      ws.close();
      return;
    }
    const server = ws.connectToServer();
    drops.push(async () => {
      await server.close();
      await ws.close();
    });
  });

  await page.goto(`${BASE}/view/other.md`);
  await expect(page.locator(".markdown-body")).toContainText("before");
  await expect.poll(() => drops.length).toBe(1);

  offline = true;
  await drops[0]();
  await expect(page.locator("#status")).toHaveClass(/visible/);

  // A second client sees the broadcast, so it is known to have gone out while the page was away
  const watcher = new WebSocket(`ws://127.0.0.1:${PORT}/ws`);
  const broadcast = new Promise<void>((resolve) => {
    watcher.onmessage = (event) => {
      const msg = JSON.parse(String(event.data));
      if (msg.path === "other.md" && msg.html.includes("after")) resolve();
    };
  });
  await new Promise((resolve) => (watcher.onopen = resolve));
  fs.writeFileSync(path.join(dir, "other.md"), "# Other\n\nafter\n");
  await broadcast;
  // One write can raise more than one broadcast; let the stragglers go out too
  await page.waitForTimeout(1500);
  watcher.close();
  await expect(page.locator(".markdown-body")).toContainText("before");

  offline = false;
  await expect(page.locator(".markdown-body")).toContainText("after", { timeout: 15_000 });
  await expect(page.locator("#status")).not.toHaveClass(/visible/);
});

test("returning to the tab reconnects at once", async ({ page }) => {
  let connections = 0;
  await page.routeWebSocket(/\/ws$/, (ws) => {
    connections++;
    ws.connectToServer();
  });

  await page.goto(BASE);
  await expect.poll(() => connections).toBe(1);

  // Pretend the tab sat in the background for a minute
  await page.evaluate(() => {
    const realNow = Date.now;
    Object.defineProperty(document, "hidden", { configurable: true, get: () => true });
    document.dispatchEvent(new Event("visibilitychange"));
    Date.now = () => realNow() + 60_000;
    Object.defineProperty(document, "hidden", { configurable: true, get: () => false });
    document.dispatchEvent(new Event("visibilitychange"));
  });

  await expect.poll(() => connections).toBe(2);
  await expect(page.locator("#status")).not.toHaveClass(/visible/);
});

test("a toggle lost on a dead socket is undone by the reconnect", async ({ page }) => {
  const drops: (() => Promise<void>)[] = [];
  let greeted = false;
  await page.routeWebSocket(/\/ws$/, (ws) => {
    const server = ws.connectToServer();
    if (drops.length === 0) {
      // Looks open, but nothing the page sends arrives
      ws.onMessage(() => {});
      server.onMessage((message) => {
        greeted = true;
        ws.send(message);
      });
    }
    drops.push(async () => {
      await server.close();
      await ws.close();
    });
  });

  await page.goto(BASE);
  const box = page.locator('.markdown-body input[type="checkbox"]');
  await expect(box).toBeEnabled();
  // The greeting re-renders the page, so toggling before it lands proves nothing
  await expect.poll(() => greeted).toBe(true);

  await box.check();
  await drops[0]();

  await expect.poll(() => drops.length, { timeout: 15_000 }).toBe(2);
  await expect(box).not.toBeChecked();
});
