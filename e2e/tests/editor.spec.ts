import { test, expect, Page } from "@playwright/test";
import { execFileSync, spawn, ChildProcess } from "child_process";
import * as fs from "fs";
import * as os from "os";
import * as path from "path";
import { birtaEnv } from "../birta-env";
import { docOf, EDITOR, EDITOR_INPUT } from "../editor";

// The CodeMirror editor itself: its script, vim, and keys that must stay in it.
// edit.spec.ts covers saving, conflicts and refusals with vim off.

const NOTE = "# Notes\n\nFirst line.\n";
const cwd = path.resolve(__dirname, "..");
const BUNDLE = /\/assets\/editor-[0-9a-f]{16}\.js$/;

const procs: ChildProcess[] = [];
let dir: string;
let file: string;

/** Starts birta on `port`; `config` goes in its own config file, under a fresh home. */
async function serve(port: number, args: string[], config = "", stdin?: string) {
  const env = birtaEnv();
  if (config) {
    const confDir = path.join(env.HOME!, ".config", "birta");
    fs.mkdirSync(confDir, { recursive: true });
    fs.writeFileSync(path.join(confDir, "config.toml"), config);
  }
  const proc = spawn("cargo", ["run", "--", "--no-open", "--keep-alive", "--light", "--port", String(port), ...args], {
    cwd,
    stdio: "pipe",
    env,
  });
  if (stdin !== undefined) proc.stdin!.end(stdin);
  procs.push(proc);
  for (let i = 0; i < 240; i++) {
    try {
      if ((await fetch(`http://127.0.0.1:${port}/health`)).ok) return `http://127.0.0.1:${port}`;
    } catch {
      // not ready yet
    }
    await new Promise((r) => setTimeout(r, 500));
  }
  throw new Error("birta did not start");
}

let plain: string;
let vimmed: string;

test.beforeAll(async () => {
  dir = fs.realpathSync(fs.mkdtempSync(path.join(os.tmpdir(), "birta-editor-")));
  file = path.join(dir, "notes.md");
  fs.writeFileSync(file, NOTE);
  [plain, vimmed] = await Promise.all([serve(3500, [file]), serve(3501, [file], "editor_vim = true\n")]);
});

test.afterAll(() => {
  for (const proc of procs) proc.kill("SIGTERM");
  fs.rmSync(dir, { recursive: true, force: true });
});

test.beforeEach(() => {
  fs.writeFileSync(file, NOTE);
});

const disk = () => fs.readFileSync(file, "utf8");

/** Problems the page reports: console errors, uncaught errors and CSP violations. */
async function watchProblems(page: Page) {
  const problems: string[] = [];
  page.on("console", (m) => {
    if (m.type() === "error") problems.push(`console: ${m.text()}`);
  });
  page.on("pageerror", (e) => problems.push(`pageerror: ${e.message}`));
  await page.addInitScript(() => {
    document.addEventListener("securitypolicyviolation", (e) => {
      console.error(`csp: ${e.violatedDirective} ${e.blockedURI}`);
    });
  });
  return problems;
}

/** Every request for the editor's script. */
function watchBundle(page: Page) {
  const asked: string[] = [];
  page.on("request", (r) => {
    if (BUNDLE.test(new URL(r.url()).pathname)) asked.push(r.url());
  });
  return asked;
}

async function open(page: Page, base: string) {
  await page.goto(`${base}/view/notes.md`);
  await page.locator('#view-toggle [data-view="raw"]').click();
  await page.locator("#edit-btn").click();
  const text = page.locator(EDITOR_INPUT);
  await expect(text).toBeFocused();
  await expect.poll(() => docOf(page)).toBe(NOTE);
  return text;
}

test("the editor's script loads under the page's nonce, only once the editor opens", async ({ page }) => {
  const problems = await watchProblems(page);
  const asked = watchBundle(page);
  await page.goto(`${plain}/view/notes.md`);
  await page.locator('#view-toggle [data-view="raw"]').click();
  await expect(page.locator("#edit-btn")).toBeVisible();
  expect(asked).toEqual([]);

  await page.locator("#edit-btn").click();
  await expect(page.locator(EDITOR_INPUT)).toBeFocused();
  expect(asked).toHaveLength(1);
  const script = await page.evaluate(() => {
    const s = document.querySelector<HTMLScriptElement>('head > script[src*="/assets/editor-"]')!;
    return { nonced: s.nonce.length > 0, csp: document.querySelector('meta[http-equiv="Content-Security-Policy"]')!.getAttribute("content") };
  });
  expect(script.nonced).toBe(true);
  expect(script.csp).not.toContain("unsafe-eval");
  expect(script.csp).not.toContain("'self'");

  // The script is served for good under its hash, and is never sniffed as anything else
  const response = await page.request.get(asked[0]);
  expect(response.headers()["content-type"]).toBe("text/javascript; charset=utf-8");
  expect(response.headers()["cache-control"]).toContain("immutable");
  expect(response.headers()["x-content-type-options"]).toBe("nosniff");

  // A second open uses the script already loaded
  await page.locator("#edit-cancel").click();
  await page.locator("#edit-btn").click();
  await expect(page.locator(EDITOR_INPUT)).toBeFocused();
  expect(asked).toHaveLength(1);
  expect(problems).toEqual([]);
});

test("pages that take no edits never name or load the editor's script", async ({ page }) => {
  const asked = watchBundle(page);
  const other = path.join(dir, "other.md");
  fs.writeFileSync(other, "# Other\n");
  const pages = await Promise.all([
    serve(3502, ["--read-only", file]),
    serve(3503, ["--diff", file, other]),
    serve(3504, ["-"], "", "# From stdin\n"),
  ]);
  for (const base of pages) {
    const html = await (await page.goto(`${base}/`))!.text();
    expect(html).not.toContain("/assets/editor-");
    await page.keyboard.press("u");
    await page.keyboard.press("e");
    await page.waitForTimeout(300);
    await expect(page.locator(EDITOR_INPUT)).toHaveCount(0);
  }

  const out = path.join(dir, "static-out");
  execFileSync("cargo", ["run", "-q", "--", "--static", "--no-open", "--out", out, file], { cwd, env: birtaEnv() });
  for (const name of fs.readdirSync(out).filter((n) => n.endsWith(".html"))) {
    expect(fs.readFileSync(path.join(out, name), "utf8")).not.toContain("/assets/editor-");
  }

  // A page reached through a proxy is refused edits, so the button stays away and nothing loads
  await page.route("**/api/source/**", (route) =>
    route.continue({ headers: { ...route.request().headers(), "x-forwarded-for": "100.64.0.7" } })
  );
  await page.goto(`${plain}/view/notes.md`);
  await page.keyboard.press("u");
  await expect(page.locator("#edit-btn")).toBeHidden();
  await page.keyboard.press("e");
  await page.waitForTimeout(300);
  expect(asked).toEqual([]);
});

test("the page's own keys stay out of the editor", async ({ page }) => {
  const text = await open(page, plain);
  const before = await page.evaluate(() => document.documentElement.dataset.theme);
  await text.press("ControlOrMeta+End");
  // r reading mode, d dark, t themes, u raw view, e edit: all of them are text here
  await text.pressSequentially("rdtue");
  await expect.poll(() => docOf(page)).toBe(NOTE + "rdtue");
  expect(await page.evaluate(() => document.documentElement.dataset.theme)).toBe(before);
  await expect(page.locator("body")).not.toHaveClass(/reading-mode/);
  await expect(page.locator(".theme-dropdown")).not.toHaveClass(/open/);
  await expect(page.locator(EDITOR)).toBeVisible();
});

test("Enter adds a bare line break, never indentation or list markers", async ({ page }) => {
  fs.writeFileSync(file, "- item\n    code\n");
  await page.goto(`${plain}/view/notes.md`);
  await page.locator('#view-toggle [data-view="raw"]').click();
  await page.locator("#edit-btn").click();
  const text = page.locator(EDITOR_INPUT);
  await expect(text).toBeFocused();
  await text.press("End");
  await text.press("Enter");
  await text.press("ControlOrMeta+End");
  await text.press("ArrowUp");
  await text.press("End");
  await text.press("Shift+Enter");
  await text.press("ControlOrMeta+Enter");
  await text.press("ControlOrMeta+s");
  await expect.poll(disk).toBe("- item\n\n    code\n\n\n");
});

test("the theme's dark variant reaches the open editor", async ({ page }) => {
  await open(page, plain);
  const editor = page.locator(`${EDITOR} .cm-editor`);
  const look = () => editor.evaluate((el) => ({ bg: getComputedStyle(el).backgroundColor, cls: el.className }));
  const light = await look();
  await page.locator("#theme-toggle").click();
  await expect.poll(() => page.evaluate(() => document.documentElement.dataset.theme)).toBe("dark");
  const dark = await look();
  expect(dark.bg).not.toBe(light.bg);
  // CodeMirror's own dark base theme follows, for what the page's styles leave to it
  expect(dark.cls).not.toBe(light.cls);
  await expect.poll(() => docOf(page)).toBe(NOTE);
});

test.describe("with vim", () => {
  test("insert, Esc to normal mode, :w saves and stays, :wq saves and closes", async ({ page }) => {
    const problems = await watchProblems(page);
    const text = await open(page, vimmed);
    await expect(page.locator(`${EDITOR} .cm-vim-panel`)).toContainText("NORMAL");
    // Normal mode: keys are commands, not text
    await text.press("G");
    await text.press("o");
    await expect(page.locator(`${EDITOR} .cm-vim-panel`)).toContainText("INSERT");
    await text.pressSequentially("Typed.");
    // Esc leaves insert mode and never closes the editor
    await text.press("Escape");
    await expect(page.locator(`${EDITOR} .cm-vim-panel`)).toContainText("NORMAL");
    await text.press("Escape");
    await expect(page.locator("#edit-dialog")).toBeHidden();
    await expect(text).toBeVisible();
    expect(disk()).toBe(NOTE);

    await text.pressSequentially(":w");
    await page.keyboard.press("Enter");
    await expect.poll(disk).toBe("# Notes\n\nFirst line.\n\nTyped.");
    await expect(page.locator(EDITOR_INPUT)).toBeVisible();

    await page.locator(EDITOR_INPUT).press("x");
    await page.locator(EDITOR_INPUT).pressSequentially(":wq");
    await page.keyboard.press("Enter");
    await expect.poll(disk).toBe("# Notes\n\nFirst line.\n\nTyped");
    await expect(page.locator(EDITOR_INPUT)).toHaveCount(0);
    await expect(page.locator("#edit-btn")).toBeVisible();
    expect(problems).toEqual([]);
  });

  test("Mod-s saves, and :q and :q! ask before dropping unsaved text", async ({ page }) => {
    const text = await open(page, vimmed);
    await text.pressSequentially("A Mine");
    await text.press("Escape");
    await text.press("ControlOrMeta+s");
    await expect.poll(disk).toBe("# Notes Mine\n\nFirst line.\n");

    await text.pressSequentially("A!");
    await text.press("Escape");
    for (const quit of [":q", ":q!"]) {
      await page.locator(EDITOR_INPUT).pressSequentially(quit);
      await page.keyboard.press("Enter");
      await expect(page.locator("#edit-dialog")).toBeVisible();
      await page.locator("#edit-dialog-cancel").click();
      await expect(page.locator(EDITOR_INPUT)).toBeVisible();
    }
    await expect.poll(() => docOf(page)).toBe("# Notes Mine!\n\nFirst line.\n");
    await page.locator(EDITOR_INPUT).pressSequentially(":q");
    await page.keyboard.press("Enter");
    await page.locator("#edit-dialog-confirm").click();
    await expect(page.locator(EDITOR_INPUT)).toHaveCount(0);
    expect(disk()).toBe("# Notes Mine\n\nFirst line.\n");
  });

  test("a conflict offers the same choices, and Overwrite writes the reader's text", async ({ page }) => {
    const text = await open(page, vimmed);
    await text.pressSequentially("A Mine");
    await text.press("Escape");
    fs.writeFileSync(file, "# Theirs\n");
    await expect(page.locator("#edit-conflict-actions")).toBeVisible();
    await page.locator(EDITOR_INPUT).pressSequentially(":w");
    await page.keyboard.press("Enter");
    await expect(page.locator("#edit-conflict-actions")).toBeVisible();
    expect(disk()).toBe("# Theirs\n");
    await page.locator("#edit-overwrite").click();
    await expect.poll(disk).toBe("# Notes Mine\n\nFirst line.\n");
  });

  test("a CRLF file keeps its line breaks through a vim save", async ({ page }) => {
    fs.writeFileSync(file, "# CRLF\r\n\r\nOne.\r\n");
    await page.goto(`${vimmed}/view/notes.md`);
    await page.locator('#view-toggle [data-view="raw"]').click();
    await page.locator("#edit-btn").click();
    const text = page.locator(EDITOR_INPUT);
    await expect(text).toBeFocused();
    await expect(page.locator("#edit-cancel")).toHaveText("Close");
    await text.pressSequentially("jjoTwo.");
    await text.press("Escape");
    await text.pressSequentially(":w");
    await page.keyboard.press("Enter");
    await expect.poll(disk).toBe("# CRLF\r\n\r\nOne.\r\nTwo.\r\n");
  });
});

test.describe("on a touch screen", () => {
  test.use({ hasTouch: true, isMobile: true, viewport: { width: 412, height: 915 } });

  test("vim stays off, so typing is text and the buttons close", async ({ page }) => {
    const text = await open(page, vimmed);
    await expect(page.locator(`${EDITOR} .cm-vim-panel`)).toHaveCount(0);
    await text.press("ControlOrMeta+End");
    await text.pressSequentially("Typed.");
    await expect.poll(() => docOf(page)).toBe(NOTE + "Typed.");
    await page.locator("#edit-save").tap();
    await expect.poll(disk).toBe(NOTE + "Typed.");
    await expect(page.locator(EDITOR_INPUT)).toHaveCount(0);
  });
});
