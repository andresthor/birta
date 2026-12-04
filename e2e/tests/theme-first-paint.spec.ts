import { test, expect, Page } from "@playwright/test";
import { spawn, execFileSync, ChildProcess } from "child_process";
import * as fs from "fs";
import * as os from "os";
import * as path from "path";
import { birtaEnv } from "../birta-env";

const LIGHT_BG = "rgb(255, 255, 255)";
const DARK_BG = "rgb(13, 17, 23)";
const cwd = path.resolve(__dirname, "..");
const procs: ChildProcess[] = [];
let dir: string;

async function startBirta(port: number, args: string[]): Promise<string> {
  const base = `http://127.0.0.1:${port}`;
  const proc = spawn("cargo", ["run", "--", "--no-open", "--keep-alive", "--port", String(port), ...args], {
    cwd,
    stdio: "pipe",
    env: birtaEnv(),
  });
  procs.push(proc);
  for (let i = 0; i < 240; i++) {
    try {
      if ((await fetch(`${base}/health`)).ok) return base;
    } catch {
      // not ready yet
    }
    await new Promise((r) => setTimeout(r, 500));
  }
  throw new Error("birta did not start");
}

let explicit: string;
let fileDiff: string;
let folderDiff: string;
let implicit: string;
let fixed: string;

test.beforeAll(async () => {
  dir = fs.mkdtempSync(path.join(os.tmpdir(), "birta-first-paint-"));
  fs.writeFileSync(path.join(dir, "index.md"), "# Index\n\n[Page](page.md)\n");
  fs.writeFileSync(path.join(dir, "page.md"), "# Page\n");
  [explicit, fileDiff, folderDiff, implicit, fixed] = await Promise.all([
    startBirta(3480, ["--light", path.join(dir, "index.md")]),
    startBirta(3481, ["--light", "--diff", "fixtures/folder-diff/old/README.md", "fixtures/folder-diff/new/README.md"]),
    startBirta(3482, ["--light", "--diff", "fixtures/folder-diff/old", "fixtures/folder-diff/new"]),
    startBirta(3483, [path.join(dir, "page.md")]),
    startBirta(3484, ["--theme", "dracula", path.join(dir, "page.md")]),
  ]);
});

test.afterAll(() => {
  for (const proc of procs) proc.kill("SIGTERM");
  fs.rmSync(dir, { recursive: true, force: true });
});

function expectLightMarkup(html: string) {
  expect(html).toMatch(/<html lang="en" data-theme="light">/);
  expect(html).toMatch(/<article class="markdown-body" id="content" data-theme="light">/);
}

test("an explicit variant is in the served html of every page", async ({ request }) => {
  for (const url of [explicit, `${explicit}/view/page.md`, fileDiff, folderDiff]) {
    expectLightMarkup(await (await request.get(url)).text());
  }
});

test("an explicit variant is in the static export", () => {
  const out = path.join(dir, "out");
  execFileSync(
    "cargo",
    ["run", "-q", "--", "--static", "--light", "--no-open", "--out", out, path.join(dir, "page.md")],
    { cwd, stdio: "pipe", env: birtaEnv() }
  );
  const page = fs.readdirSync(out).find((name) => name.endsWith(".html"))!;
  expectLightMarkup(fs.readFileSync(path.join(out, page), "utf8"));
});

// The earliest frame that could paint the body follows the microtasks queued when it is parsed
async function firstFrame(page: Page, url: string) {
  await page.addInitScript(() => {
    const w = window as unknown as { firstFrame?: object };
    const observer = new MutationObserver(() => {
      const body = document.getElementById("content");
      if (!body) return;
      observer.disconnect();
      queueMicrotask(() => {
        w.firstFrame = {
          root: document.documentElement.getAttribute("data-theme"),
          theme: body.getAttribute("data-theme"),
          bg: getComputedStyle(body).backgroundColor,
        };
      });
    });
    observer.observe(document, { childList: true, subtree: true });
  });
  await page.goto(url);
  await page.waitForFunction(() => "firstFrame" in window);
  return page.evaluate(() => (window as unknown as { firstFrame: object }).firstFrame);
}

test.describe("on a dark OS", () => {
  test.use({ colorScheme: "dark" });

  test("an explicit light page paints light without scripts", async ({ browser }) => {
    const context = await browser.newContext({ colorScheme: "dark", javaScriptEnabled: false });
    const page = await context.newPage();
    for (const url of [explicit, `${explicit}/view/page.md`, fileDiff, folderDiff]) {
      await page.goto(url);
      await expect(page.locator("#content")).toHaveCSS("background-color", LIGHT_BG);
    }
    await context.close();
  });

  test("an explicit light page shows no dark frame", async ({ page }) => {
    expect(await firstFrame(page, explicit)).toEqual({ root: "light", theme: "light", bg: LIGHT_BG });
  });

  test("a light variant kept from this session shows no dark frame", async ({ page }) => {
    await page.addInitScript(() => sessionStorage.setItem("birta-variant", "light"));
    expect(await firstFrame(page, implicit)).toEqual({ root: "light", theme: "light", bg: LIGHT_BG });
  });

  test("a dark variant kept from this session beats an explicit light page", async ({ page }) => {
    // Keep the page's variant_change from flipping the shared server for later tests
    await page.routeWebSocket(/\/ws$/, () => {});
    await page.addInitScript(() => sessionStorage.setItem("birta-variant", "dark"));
    expect(await firstFrame(page, explicit)).toEqual({ root: "dark", theme: "dark", bg: DARK_BG });
  });

  test("an implicit variant still follows the OS", async ({ page }) => {
    expect(await firstFrame(page, implicit)).toEqual({ root: "dark", theme: "dark", bg: DARK_BG });
  });
});

test("a dark-only theme ignores a light variant kept from this session", async ({ page }) => {
  await page.addInitScript(() => sessionStorage.setItem("birta-variant", "light"));
  const frame = (await firstFrame(page, fixed)) as { root: string; theme: string };
  expect([frame.root, frame.theme]).toEqual(["dark", "dark"]);
});

test("the variant survives a live reload and still toggles", async ({ page }) => {
  await page.goto(explicit);
  const body = page.locator("#content");
  await expect(body).toHaveAttribute("data-theme", "light");

  fs.writeFileSync(path.join(dir, "index.md"), "# Index, edited\n\n[Page](page.md)\n");
  await expect(page.locator("h1")).toHaveText("Index, edited");
  await expect(body).toHaveAttribute("data-theme", "light");

  await page.locator("#theme-toggle").click();
  await expect(page.locator("html")).toHaveAttribute("data-theme", "dark");
  await expect(body).toHaveAttribute("data-theme", "dark");
  await expect(body).toHaveCSS("background-color", DARK_BG);
  await page.locator("#theme-toggle").click();
  await expect(body).toHaveAttribute("data-theme", "light");
});
