import { test, expect, Page } from "@playwright/test";
import { spawn, ChildProcess } from "child_process";
import * as fs from "fs";
import * as os from "os";
import * as path from "path";
import { birtaEnv } from "../birta-env";

const PORT = 3474;
const BASE = `http://127.0.0.1:${PORT}`;

let proc: ChildProcess;
let dir: string;
let file: string;

test.beforeAll(async () => {
  dir = fs.mkdtempSync(path.join(os.tmpdir(), "birta-checkbox-"));
  file = path.join(dir, "todo.md");
  fs.writeFileSync(file, "# Todo\n\n- [ ] one\n- [ ] two\n");

  const cwd = path.resolve(__dirname, "..");
  proc = spawn(
    "cargo",
    ["run", "--", "--no-open", "--light", "--port", String(PORT), file],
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

/** Routes the socket so frames to the page can be held back, as on a slow link. */
async function holdableSocket(page: Page) {
  const held: string[] = [];
  const socket = { greeted: false, holding: false, held, release: () => {} };
  await page.routeWebSocket(/\/ws$/, (ws) => {
    const server = ws.connectToServer();
    server.onMessage((message) => {
      socket.greeted = true;
      if (socket.holding) held.push(String(message));
      else ws.send(message);
    });
    socket.release = () => {
      socket.holding = false;
      for (const message of held.splice(0)) ws.send(message);
    };
  });
  return socket;
}

test("two quick toggles both land", async ({ page }) => {
  fs.writeFileSync(file, "# Todo\n\n- [ ] one\n- [ ] two\n");
  const socket = await holdableSocket(page);
  await page.goto(BASE);
  // The greeting re-renders the page, so toggling before it lands proves nothing
  await expect.poll(() => socket.greeted).toBe(true);

  const boxes = page.locator('.markdown-body input[type="checkbox"]');
  const rev = () => page.evaluate(() => (window as unknown as { currentRev: string }).currentRev);
  const first = await rev();
  await boxes.first().check();
  await expect.poll(() => fs.readFileSync(file, "utf8")).toBe("# Todo\n\n- [x] one\n- [ ] two\n");
  // The answer to a toggle carries the new revision, which the next toggle names
  await expect.poll(rev).not.toBe(first);
  await boxes.last().check();
  await expect.poll(() => fs.readFileSync(file, "utf8")).toBe("# Todo\n\n- [x] one\n- [x] two\n");
  await expect(boxes.first()).toBeChecked();
  await expect(boxes.last()).toBeChecked();
});

test("a toggle from a stale page is refused and the page catches up", async ({ page }) => {
  fs.writeFileSync(file, "# Todo\n\n- [ ] one\n");
  const socket = await holdableSocket(page);
  await page.goto(BASE);
  await expect.poll(() => socket.greeted).toBe(true);
  const boxes = page.locator('.markdown-body input[type="checkbox"]');
  await expect(boxes).toHaveCount(1);

  // The file changes, but the page never hears of it: line 3 is now another task
  socket.holding = true;
  const changed = "# Todo\n\n- [ ] added\n- [ ] one\n";
  fs.writeFileSync(file, changed);
  await expect.poll(() => socket.held.some((m) => m.includes("added"))).toBe(true);
  const before = socket.held.length;

  await boxes.first().check();
  // The server answers this tab alone with the file as it is
  await expect.poll(() => socket.held.length).toBeGreaterThan(before);
  expect(fs.readFileSync(file, "utf8")).toBe(changed);

  socket.release();
  await expect(boxes).toHaveCount(2);
  await expect(boxes.first()).not.toBeChecked();
  await expect(boxes.last()).not.toBeChecked();
  await expect(page.locator(".markdown-body")).toContainText("added");

  // Caught up, the same click now writes the line it shows
  await boxes.last().check();
  await expect.poll(() => fs.readFileSync(file, "utf8")).toBe("# Todo\n\n- [ ] added\n- [x] one\n");
});
