import { test, expect, Page } from "@playwright/test";
import { spawn, ChildProcess } from "child_process";
import * as fs from "fs";
import * as os from "os";
import * as path from "path";

const PORT = 3471;
const BASE = `http://127.0.0.1:${PORT}`;

let proc: ChildProcess;

async function startBirta(port: number, old: string, neu: string): Promise<ChildProcess> {
  const cwd = path.resolve(__dirname, "..");
  // No variant flag, so the page follows the emulated colour scheme
  const child = spawn(
    "cargo",
    ["run", "--", "--no-open", "--keep-alive", "--port", String(port), "--diff", old, neu],
    { cwd, stdio: "pipe" }
  );
  for (let i = 0; i < 240; i++) {
    try {
      if ((await fetch(`http://127.0.0.1:${port}/health`)).ok) return child;
    } catch {
      // not ready yet
    }
    await new Promise((r) => setTimeout(r, 500));
  }
  child.kill("SIGTERM");
  throw new Error("birta did not start");
}

test.beforeAll(async () => {
  proc = await startBirta(PORT, "fixtures/folder-diff/old", "fixtures/folder-diff/new");
});

test.afterAll(() => {
  proc?.kill("SIGTERM");
});

async function open(page: Page) {
  await page.goto(BASE);
  await expect(page.locator(".birta-files")).toBeVisible();
  // Cards arrive as placeholders first; the worker fills them in
  await expect(page.locator("[data-pending]")).toHaveCount(0, { timeout: 15_000 });
}

function card(page: Page, relpath: string) {
  return page.locator(`.birta-file[aria-label="${relpath}"]`);
}

const CHANGED = ["README.md", "docs/added.md", "docs/guide.md", "docs/removed.md", "img.md", "notes/table.md"];

test("one card per changed file, and the list links to each", async ({ page }) => {
  await open(page);

  const paths = await page.locator(".birta-file .birta-file-path").allTextContents();
  expect(paths).toEqual(CHANGED);
  await expect(page.locator(".birta-files-list li")).toHaveCount(CHANGED.length);

  await expect(card(page, "docs/added.md")).toHaveAttribute("data-status", "added");
  await expect(card(page, "docs/removed.md")).toHaveAttribute("data-status", "removed");
  await expect(card(page, "img.md").locator(".birta-file-note")).toHaveText("Binary file not shown.");
  await expect(card(page, "img.md").locator(".birta-diff")).toHaveCount(0);
  // Unchanged and hidden files get no card
  await expect(card(page, "docs/same.md")).toHaveCount(0);
  await expect(page.locator(".birta-file-path", { hasText: ".hidden" })).toHaveCount(0);

  for (const relpath of ["notes/table.md", "README.md", "docs/removed.md"]) {
    const link = page.locator(".birta-files-list a", { hasText: relpath });
    const href = await link.getAttribute("href");
    expect(href).toMatch(/^#diff-[0-9a-f]{16}$/);
    await link.click();
    await expect(page.locator(href!)).toBeInViewport();
    await expect(page.locator(href!)).toHaveAttribute("aria-label", relpath);
  }
});

test("a collapsed card stays collapsed after a reload", async ({ page }) => {
  await open(page);
  const guide = card(page, "docs/guide.md");
  await expect(guide).toHaveAttribute("open", "");

  await guide.locator(".birta-file-head").click();
  await expect(guide).not.toHaveAttribute("open");

  await page.reload();
  await open(page);
  await expect(card(page, "docs/guide.md")).not.toHaveAttribute("open");
  await expect(card(page, "README.md")).toHaveAttribute("open", "");
});

test("expand all and collapse all", async ({ page }) => {
  await open(page);
  const cards = page.locator(".birta-file");
  await expect(cards).toHaveCount(CHANGED.length);

  await page.locator('[data-action="collapse-all"]').click();
  await expect(page.locator(".birta-file[open]")).toHaveCount(0);

  await page.locator('[data-action="expand-all"]').click();
  await expect(page.locator(".birta-file[open]")).toHaveCount(CHANGED.length);
});

// Split starts the new side's cells halfway across; unified starts every cell at the left edge
async function layouts(page: Page): Promise<string[]> {
  return page.evaluate(() =>
    [...document.querySelectorAll(".birta-file .birta-diff")].map((diff) => {
      const box = diff.getBoundingClientRect();
      const cells = [...diff.querySelectorAll(".diff-cell")].map((c) => c.getBoundingClientRect());
      const shifted = cells.some((c) => c.width > 0 && c.left - box.left > box.width / 4);
      return shifted ? "split" : "unified";
    })
  );
}

test("auto layout: unified on a phone, split on a wide window", async ({ page }) => {
  // content-visibility skips layout for off-screen bodies, so measure with it off
  const measure = async () => {
    await page.addStyleTag({ content: ".birta-file-body { content-visibility: visible !important; }" });
    return layouts(page);
  };

  await page.setViewportSize({ width: 390, height: 800 });
  await open(page);
  const narrow = await measure();
  expect(narrow.length).toBe(5);
  expect(new Set(narrow)).toEqual(new Set(["unified"]));

  await page.setViewportSize({ width: 1280, height: 800 });
  const wide = await measure();
  expect(new Set(wide)).toEqual(new Set(["split"]));
});

const COLOURS = {
  light: { head: "rgb(246, 248, 250)", border: "rgb(209, 217, 224)", add: "rgb(26, 127, 55)", del: "rgb(209, 36, 47)" },
  dark: { head: "rgb(21, 27, 35)", border: "rgb(61, 68, 77)", add: "rgb(63, 185, 80)", del: "rgb(248, 81, 73)" },
};

for (const scheme of ["light", "dark"] as const) {
  test(`github ${scheme}: card head, border and counts`, async ({ page }) => {
    await page.emulateMedia({ colorScheme: scheme });
    await open(page);
    await expect(page.locator("html")).toHaveAttribute("data-theme", scheme);
    // Let the background-color transition settle
    await page.waitForTimeout(300);

    const styles = await page.evaluate(() => {
      const card = document.querySelector('.birta-file[aria-label="README.md"]')!;
      const head = card.querySelector(".birta-file-head")!;
      const css = (el: Element, prop: string) => getComputedStyle(el).getPropertyValue(prop);
      return {
        head: css(head, "background-color"),
        border: css(card, "border-top-color"),
        add: css(head.querySelector(".birta-add")!, "color"),
        del: css(head.querySelector(".birta-del")!, "color"),
        barAdd: css(document.querySelector(".birta-files-bar .birta-add")!, "color"),
        barDel: css(document.querySelector(".birta-files-bar .birta-del")!, "color"),
      };
    });
    const want = COLOURS[scheme];
    expect(styles).toEqual({ ...want, barAdd: want.add, barDel: want.del });
  });
}

test.describe("a card over 1,000 changed lines", () => {
  const BIG_PORT = 3472;
  const BIG_BASE = `http://127.0.0.1:${BIG_PORT}`;
  let bigProc: ChildProcess;
  let tmp: string;

  test.beforeAll(async () => {
    tmp = fs.mkdtempSync(path.join(os.tmpdir(), "birta-folder-diff-"));
    fs.cpSync(path.resolve(__dirname, "../fixtures/folder-diff"), tmp, { recursive: true });
    const lines = (word: string) =>
      Array.from({ length: 600 }, (_, i) => `${word} line ${i}`).join("\n") + "\n";
    fs.writeFileSync(path.join(tmp, "old", "big.md"), lines("old"));
    fs.writeFileSync(path.join(tmp, "new", "big.md"), lines("new"));
    bigProc = await startBirta(BIG_PORT, path.join(tmp, "old"), path.join(tmp, "new"));
  });

  test.afterAll(() => {
    bigProc?.kill("SIGTERM");
    if (tmp) fs.rmSync(tmp, { recursive: true, force: true });
  });

  test("starts collapsed on a fresh load", async ({ page }) => {
    await page.goto(BIG_BASE);
    await expect(page.locator("[data-pending]")).toHaveCount(0, { timeout: 15_000 });
    await expect(card(page, "big.md")).not.toHaveAttribute("open");
    await expect(card(page, "README.md")).toHaveAttribute("open", "");
  });

  test("collapses when its placeholder is filled in", async ({ page }) => {
    // Hold the socket's greeting so the card can be put back to its placeholder first
    const held: (string | Buffer)[] = [];
    let flush = () => {};
    await page.routeWebSocket(`ws://127.0.0.1:${BIG_PORT}/ws`, (ws) => {
      const server = ws.connectToServer();
      let holding = true;
      server.onMessage((message) => (holding ? held.push(message) : ws.send(message)));
      ws.onMessage((message) => server.send(message));
      flush = () => {
        holding = false;
        held.splice(0).forEach((message) => ws.send(message));
      };
    });
    // Rendered in full, so the page loads with no placeholders while the greeting is held
    const pending = async () => (await (await fetch(BIG_BASE)).text()).includes("data-pending>");
    await expect.poll(pending, { timeout: 15_000 }).toBe(false);
    await page.goto(BIG_BASE);
    await expect.poll(() => held.length).toBeGreaterThan(0);

    const id = await card(page, "big.md").getAttribute("data-file-id");
    await page.evaluate((id) => {
      const big = document.getElementById(`diff-${id}`) as HTMLDetailsElement;
      big.querySelector(".birta-file-body")!.innerHTML =
        '<div class="birta-file-note" data-pending>Loading diff\u2026</div>';
      big.setAttribute("data-rev", "0000000000000000");
      big.open = true;
    }, id);
    await expect(card(page, "big.md")).toHaveAttribute("open", "");

    flush();
    await expect(card(page, "big.md").locator("[data-pending]")).toHaveCount(0);
    await expect(card(page, "big.md")).not.toHaveAttribute("open");
    // The server's default is not the reader's choice, so it is not stored
    await page.waitForTimeout(100);
    const stored = await page.evaluate(() => sessionStorage.getItem("birta-collapsed") || "[]");
    expect(JSON.parse(stored)).not.toContain(id);
  });
});
