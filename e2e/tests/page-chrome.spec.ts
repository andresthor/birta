import { test, expect, Page } from "@playwright/test";
import { spawn, execFileSync, ChildProcess } from "child_process";
import * as fs from "fs";
import * as os from "os";
import * as path from "path";
import { birtaEnv } from "../birta-env";
import { docOf, EDITOR, EDITOR_INPUT } from "../editor";

// A note can carry any id, through a heading or raw HTML, and any raw HTML GFM allows. Its ids
// take the "user-content-" prefix, as on GitHub. None of it may stand in for the page's own
// elements, cover them or act on them.

const LIVE = 3495;
const READ_ONLY = 3496;
const cwd = path.resolve(__dirname, "..");

const procs: ChildProcess[] = [];
// One home for the servers and the CLI, so both see the same annotations
const env = birtaEnv();
let dir: string;
// Every id the page's own elements carry, read from a page with all its controls
let chromeIds: string[] = [];

const REFRESH =
  "# Refresh\n\n" +
  '<meta http-equiv="refresh" content="1;url=/health">\n\n' +
  'Inline <META HTTP-EQUIV=refresh content="1;url=/health"> too.\n\n' +
  '<link rel="stylesheet" href="data:text/css,body{display:none}">\n\n' +
  '<base href="https://example.com/">\n\n' +
  "<style>body { display: none }</style>\n\n" +
  "<div>\n<style/x>body { display: none }</style>\n</div>\n\n" +
  "<title>Retitled</title>\n\n" +
  "[A link](notes.md)\n";

const OVERLAY =
  "# Overlay\n\nA line an agent noted.\n\n" +
  '<a href="https://example.com/elsewhere" style="position:fixed;inset:0;z-index:2147483647;display:block;background:#fff">This page moved.</a>\n';

const INVOKERS =
  "# Invokers\n\n" +
  '<div popover id="pop" style="inset:0;width:100vw;height:100vh;max-width:none;max-height:none;margin:0">COVER</div>\n\n' +
  '<button id="open" popovertarget="pop">open</button> ' +
  '<label for="edit-btn">edit</label> <label for="annotations-btn">annotations</label> ' +
  '<button id="modal" commandfor="edit-dialog" command="show-modal">dialog</button>\n\n' +
  '<svg width="10" height="10"><set href=" #icon-sun" attributeName="width" to="300"/>' +
  '<set href="&#35;icon-moon" attributeName="width" to="300"/></svg>\n\n' +
  "## Edit dialog title\n\n" +
  "```\n- [ ] in a fence\n```\n\n" +
  '<ul><li data-sourcepos="12:1-12:16"><input id="forged" type="checkbox" disabled></li></ul>\n\n' +
  '- [ ] a task <input id="inner" type="checkbox" disabled>\n';

const ANCHORS =
  "# Anchors\n\n[To status](#status) [To named](#named)\n\n" +
  "Filler.\n\n".repeat(150) +
  "## Status\n\n" +
  "Filler.\n\n".repeat(150) +
  "## Content\n\n" +
  "Filler.\n\n".repeat(150) +
  '<a name="named"></a>Named.\n\n' +
  "Filler.\n\n".repeat(150);

async function serve(port: number, args: string[]) {
  const proc = spawn("cargo", ["run", "--", "--no-open", "--keep-alive", "--light", "--port", String(port), ...args], {
    cwd,
    stdio: "pipe",
    env,
  });
  procs.push(proc);
  for (let i = 0; i < 240; i++) {
    try {
      if ((await fetch(`http://127.0.0.1:${port}/health`)).ok) return;
    } catch {
      // not ready yet
    }
    await new Promise((r) => setTimeout(r, 500));
  }
  throw new Error("birta did not start");
}

/** A heading and a raw HTML element for each id, both of which the note keeps. */
function clashNote(ids: string[]): string {
  const headings = ids.map((id) => `## ${id.replace(/-/g, " ")}\n`).join("\n");
  // The view toggle's copy holds a button shaped like the page's own view buttons
  const inner = (id: string) => (id === "view-toggle" ? '<button class="view-btn" data-view="raw"></button>' : "");
  const raw = ids.map((id) => `<span id="${id}">${id}${inner(id)}</span>`).join("\n");
  return `# Clash\n\nSome text to select.\n\n${headings}\n<div>\n${raw}\n</div>\n`;
}

test.beforeAll(async () => {
  dir = fs.realpathSync(fs.mkdtempSync(path.join(os.tmpdir(), "birta-chrome-")));
  fs.writeFileSync(path.join(dir, "notes.md"), "# Notes\n\nPlain.\n");
  fs.writeFileSync(path.join(dir, "refresh.md"), REFRESH);
  fs.writeFileSync(path.join(dir, "overlay.md"), OVERLAY);
  fs.writeFileSync(path.join(dir, "invokers.md"), INVOKERS);
  fs.writeFileSync(path.join(dir, "anchors.md"), ANCHORS);
  await serve(LIVE, ["--annotate", path.join(dir, "notes.md")]);

  const browser = (await import("@playwright/test")).chromium;
  const b = await browser.launch();
  const page = await b.newPage();
  await page.goto(`http://127.0.0.1:${LIVE}/view/notes.md`);
  chromeIds = await page.evaluate(() =>
    Array.from(document.querySelectorAll("[id]"))
      // Source lines (L1, L2, ...) are numbered per file, not fixed controls
      .filter((el) => !document.getElementById("content")!.contains(el) && el.id !== "content" && !/^L\d+$/.test(el.id))
      .map((el) => el.id)
  );
  await b.close();
  fs.writeFileSync(path.join(dir, "clash.md"), clashNote(chromeIds));
  await serve(READ_ONLY, ["--read-only", "--no-annotate", path.join(dir, "notes.md")]);
});

test.beforeEach(() => {
  fs.writeFileSync(path.join(dir, "clash.md"), clashNote(chromeIds));
});

test.afterAll(() => {
  for (const proc of procs) proc.kill("SIGTERM");
  fs.rmSync(dir, { recursive: true, force: true });
});

function catchErrors(page: Page): string[] {
  const errors: string[] = [];
  page.on("pageerror", (e) => errors.push(e.message));
  return errors;
}

/** Ids whose note copies were moved, removed, restyled, hidden or written to by the page. */
async function touchedNoteIds(page: Page, ids: string[]): Promise<string[]> {
  return page.evaluate((ids) => {
    const content = document.getElementById("content")!;
    return ids.filter((id) => {
      const copies = Array.from(content.querySelectorAll(`[id="user-content-${id}"]`));
      const span = copies.find((el) => el.tagName === "SPAN");
      return (
        copies.length !== 2 ||
        !span ||
        span.textContent !== id ||
        content.contains(document.getElementById(id)) ||
        copies.some((el) => el.hasAttribute("style") || el.hasAttribute("hidden") || el.className.includes("visible"))
      );
    });
  }, ids);
}

test("the page found every one of its controls", () => {
  for (const id of ["status", "source-view", "edit-view", "edit-dialog", "reading-progress", "annotate-toolbar", "annotations-panel"]) {
    expect(chromeIds).toContain(id);
  }
});

test("a live note reusing the page's ids leaves its controls working", async ({ page }) => {
  const errors = catchErrors(page);
  await page.goto(`http://127.0.0.1:${LIVE}/view/clash.md`);
  await expect(page.locator("#content h1")).toHaveText("Clash");
  expect(await touchedNoteIds(page, chromeIds)).toEqual([]);

  // Reading mode shows its own progress bar
  await page.locator("body > header #reading-toggle").click();
  await expect(page.locator("body")).toHaveClass(/reading-mode/);
  await expect(page.locator("body > #reading-progress")).toHaveCSS("display", "block");
  await page.keyboard.press("Escape");
  await expect(page.locator("body")).not.toHaveClass(/reading-mode/);

  // Selecting text shows the annotation toolbar
  await page.evaluate(() => {
    const p = Array.from(document.querySelectorAll("#content p")).find((el) => el.textContent!.includes("Some text"))!;
    const range = document.createRange();
    range.selectNodeContents(p.firstChild!);
    getSelection()!.removeAllRanges();
    getSelection()!.addRange(range);
  });
  await expect(page.locator("body > #annotate-toolbar")).toBeVisible();
  await page.evaluate(() => getSelection()!.removeAllRanges());
  await expect(page.locator("body > #annotate-toolbar")).toBeHidden();

  // A note's button with the view toggle's class is not one of its buttons
  const noteButton = page.locator("#content #user-content-view-toggle .view-btn");
  await noteButton.dispatchEvent("click");
  await expect(page.locator("main > #source-view")).toBeHidden();

  // The editor opens on the file's text and reports a save in the page's own status
  await page.locator('main > .file-header #view-toggle [data-view="raw"]').click();
  await expect(page.locator("main > #source-view")).toBeVisible();
  await page.keyboard.press("e");
  const text = page.locator(EDITOR_INPUT);
  await expect.poll(() => docOf(page)).toBe(clashNote(chromeIds));
  await text.press("End");
  await text.pressSequentially(" Typed.");
  await text.press("ControlOrMeta+s");
  await expect(page.locator("body > #status")).toHaveText("Saved");
  await page.keyboard.press("Escape");
  await expect(text).toBeHidden();
  await expect(noteButton).not.toHaveClass(/active/);

  expect(await touchedNoteIds(page, chromeIds)).toEqual([]);
  expect(errors).toEqual([]);
});

test("a page without editor or annotations removes only its own controls", async ({ page }) => {
  const errors = catchErrors(page);
  await page.goto(`http://127.0.0.1:${READ_ONLY}/view/clash.md`);
  await expect(page.locator("#content h1")).toHaveText("Clash");
  expect(await touchedNoteIds(page, chromeIds)).toEqual([]);
  const left = await page.evaluate(() =>
    ["edit-view", "edit-dialog", "annotations-panel", "annotate-toolbar"].filter(
      (id) => document.querySelectorAll(`body > [id="${id}"], main > [id="${id}"]`).length > 0
    )
  );
  expect(left).toEqual([]);
  expect(errors).toEqual([]);
});

function exportStatic(name: string): string {
  const out = path.join(dir, `out-${name}`);
  execFileSync("cargo", ["run", "-q", "--", "--static", "--light", "--no-open", "--out", out, path.join(dir, name)], {
    cwd,
    stdio: "pipe",
    env: birtaEnv(),
  });
  const page = name.replace(/\.md$/, ".html");
  expect(fs.existsSync(path.join(out, page))).toBe(true);
  return "file://" + path.join(out, page);
}

test("a static note reusing the page's ids leaves its controls working", async ({ page }) => {
  const url = exportStatic("clash.md");
  const errors = catchErrors(page);
  await page.goto(url);
  await expect(page.locator("#content h1")).toHaveText("Clash");
  const ids = chromeIds.filter((id) => !id.startsWith("edit-") && !id.startsWith("annotat"));
  expect(await touchedNoteIds(page, ids)).toEqual([]);

  await page.locator("body > header #reading-toggle").click();
  await expect(page.locator("body > #reading-progress")).toHaveCSS("display", "block");
  await page.keyboard.press("Escape");
  await page.locator('main > .file-header #view-toggle [data-view="raw"]').click();
  await expect(page.locator("main > #source-view")).toBeVisible();

  expect(await touchedNoteIds(page, ids)).toEqual([]);
  expect(errors).toEqual([]);
});

async function expectInert(page: Page, url: string) {
  await page.goto(url);
  await expect(page.locator("#content h1")).toHaveText("Refresh");
  await page.waitForTimeout(2500);
  expect(page.url()).toBe(url);
  await expect(page.locator("#content")).toBeVisible();
  expect(await page.title()).not.toBe("Retitled");
  const tags = await page.evaluate(() => document.querySelectorAll("#content :is(meta, link, base, style, title)").length);
  expect(tags).toBe(0);
  // GFM's disallowed tags show as text, as on GitHub
  await expect(page.locator("#content")).toContainText("<style>body { display: none }</style>");
  // No base URL: a relative link still points beside the note
  const href = await page.locator("#content a", { hasText: "A link" }).evaluate((a: HTMLAnchorElement) => a.href);
  expect(href).not.toContain("example.com");
}

test("a live note's page tags don't refresh, restyle or rebase the page", async ({ page }) => {
  await expectInert(page, `http://127.0.0.1:${LIVE}/view/refresh.md`);
});

test("a static note's page tags don't refresh, restyle or rebase the page", async ({ page }) => {
  await expectInert(page, exportStatic("refresh.md"));
});

/** Controls, among `selectors`, whose middle is covered by the note. */
async function coveredControls(page: Page, selectors: string[]): Promise<string[]> {
  return page.evaluate((selectors) => {
    const content = document.getElementById("content")!;
    return selectors.filter((selector) => {
      const box = document.querySelector(selector)!.getBoundingClientRect();
      const hit = document.elementFromPoint(box.x + box.width / 2, box.y + box.height / 2);
      return !hit || content.contains(hit);
    });
  }, selectors);
}

test("a fixed note element stays inside the article", async ({ page }) => {
  const errors = catchErrors(page);
  await page.goto(`http://127.0.0.1:${LIVE}/view/overlay.md`);
  await expect(page.locator("#content h1")).toHaveText("Overlay");
  const header = ["body > header #theme-toggle", "body > header #reading-toggle", "body > header #theme-dropdown-btn"];
  const fileHeader = ["main > .file-header #copy-md-btn", "main > .file-header #annotations-btn"];
  expect(await coveredControls(page, [...header, ...fileHeader])).toEqual([]);

  // The side list, with an agent's note in it
  const file = path.join(dir, "overlay.md");
  const cli = (args: string[]) => execFileSync("cargo", ["run", "-q", "--", "--annotations", file, ...args], { cwd, env });
  cli(["--note", "--quote", "A line an agent noted."]);
  try {
    await page.reload();
    await page.locator("main > .file-header #annotations-btn").click();
    await expect(page.locator("body > #annotations-panel #notes-section")).toBeVisible();
    const panel = ["#annotations-close", "#notes-dismiss-all", "#notes-list > li"].map((s) => `body > #annotations-panel ${s}`);
    expect(await coveredControls(page, panel)).toEqual([]);
    await page.locator("body > #annotations-panel #annotations-close").click();
  } finally {
    cli(["--clear"]);
  }

  await page.locator('main > .file-header #view-toggle [data-view="raw"]').click();
  await expect(page.locator("main > .file-header #edit-btn")).toBeVisible();
  expect(await coveredControls(page, ["main > .file-header #edit-btn", ...header])).toEqual([]);
  await page.locator("main > .file-header #edit-btn").click();
  await expect(page.locator(EDITOR)).toBeVisible();
  expect(await coveredControls(page, ["main > .file-header #edit-save", "main > .file-header #edit-cancel"])).toEqual([]);
  expect(errors).toEqual([]);
});

test("a note can't open a popover or reach the page's controls by id", async ({ page }) => {
  const errors = catchErrors(page);
  await page.goto(`http://127.0.0.1:${LIVE}/view/invokers.md`);
  await expect(page.locator("#content h1")).toHaveText("Invokers");

  await page.locator("#content #user-content-open").click();
  expect(await page.evaluate(() => document.querySelectorAll(":popover-open, [popover]").length)).toBe(0);
  for (const label of await page.locator("#content label").all()) {
    expect(await label.evaluate((l: HTMLLabelElement) => l.control)).toBeNull();
    await label.click();
  }
  await page.locator("#content #user-content-modal").click();
  // A note's own checkbox is no task toggle
  for (const id of ["forged", "inner"]) {
    await page.locator(`#content #user-content-${id}`).click();
  }
  await page.waitForTimeout(500);
  expect(fs.readFileSync(path.join(dir, "invokers.md"), "utf8")).toBe(INVOKERS);
  // An SVG animation can't reach the page's icons
  for (const icon of ["#icon-sun", "#icon-moon"]) {
    expect(await page.locator(`body > header ${icon}`).evaluate((svg: SVGSVGElement) => svg.width.animVal.value)).toBe(16);
  }

  await expect(page.locator("main > #edit-view")).toBeHidden();
  await expect(page.locator("body > #annotations-panel")).toBeHidden();
  expect(await page.locator("body > dialog#edit-dialog").evaluate((d: HTMLDialogElement) => d.open)).toBe(false);
  // The dialog's name is its own title, not the note's heading of the same name
  const title = await page.evaluate(() => {
    const id = document.querySelector("body > dialog#edit-dialog")!.getAttribute("aria-labelledby")!;
    return document.getElementById(id)!.closest("dialog") !== null;
  });
  expect(title).toBe(true);
  expect(errors).toEqual([]);
});

async function expectAnchors(page: Page, url: string) {
  // On load, a hash naming one of the page's own ids still lands on the note's heading
  await page.goto(`${url}#status`);
  await expect(page.locator("#content #user-content-status")).toBeInViewport();
  // The article's own id is "content": the browser's scroll there must not win
  await page.goto(`${url}#content`);
  await expect(page.locator("#content #user-content-content")).toBeInViewport();
  await page.goto(url);
  await expect(page.locator("#content #user-content-status")).not.toBeInViewport();
  await page.locator("#content a", { hasText: "To status" }).click();
  await expect(page.locator("#content #user-content-status")).toBeInViewport();
  // Back at the top, the same link again: no hashchange, still a jump
  await page.evaluate(() => window.scrollTo(0, 0));
  await page.locator("#content a", { hasText: "To status" }).click();
  await expect(page.locator("#content #user-content-status")).toBeInViewport();
  await page.evaluate(() => window.scrollTo(0, 0));
  await page.locator("#content a", { hasText: "To named" }).click();
  await expect(page.locator('#content [name="user-content-named"]')).toBeInViewport();
}

test("links to a live note's headings and anchors land on them", async ({ page }) => {
  const errors = catchErrors(page);
  await page.setViewportSize({ width: 1000, height: 600 });
  await expectAnchors(page, `http://127.0.0.1:${LIVE}/view/anchors.md`);
  expect(errors).toEqual([]);
});

test("links to a static note's headings and anchors land on them", async ({ page }) => {
  const errors = catchErrors(page);
  await page.setViewportSize({ width: 1000, height: 600 });
  await expectAnchors(page, exportStatic("anchors.md"));
  expect(errors).toEqual([]);
});
