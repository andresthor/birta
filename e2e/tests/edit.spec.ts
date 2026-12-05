import { test, expect, Locator, Page } from "@playwright/test";
import { spawn, ChildProcess } from "child_process";
import * as fs from "fs";
import * as os from "os";
import * as path from "path";
import { birtaEnv } from "../birta-env";

const PORT = 3491;
const BASE = `http://127.0.0.1:${PORT}`;
const NOTE = "# Notes\n\nFirst line.\n";
const cwd = path.resolve(__dirname, "..");

const procs: ChildProcess[] = [];
let dir: string;
let file: string;

async function serve(port: number, args: string[]) {
  const proc = spawn("cargo", ["run", "--", "--no-open", "--keep-alive", "--light", "--port", String(port), ...args], {
    cwd,
    stdio: "pipe",
    env: birtaEnv(),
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

test.beforeAll(async () => {
  dir = fs.realpathSync(fs.mkdtempSync(path.join(os.tmpdir(), "birta-edit-")));
  file = path.join(dir, "notes.md");
  fs.writeFileSync(file, NOTE);
  await serve(PORT, [file]);
});

test.afterAll(() => {
  for (const proc of procs) proc.kill("SIGTERM");
  fs.rmSync(dir, { recursive: true, force: true });
});

test.beforeEach(() => {
  fs.writeFileSync(file, NOTE);
});

/** Routes the socket, keeping every frame the server sent, and lets frames be held back. */
async function watchSocket(page: Page) {
  const socket = { greeted: false, holding: false, frames: [] as string[], held: [] as string[], release: () => {} };
  await page.routeWebSocket(/\/ws$/, (ws) => {
    const server = ws.connectToServer();
    server.onMessage((message) => {
      socket.greeted = true;
      socket.frames.push(String(message));
      if (socket.holding) socket.held.push(String(message));
      else ws.send(message);
    });
    socket.release = () => {
      socket.holding = false;
      for (const message of socket.held.splice(0)) ws.send(message);
    };
  });
  return socket;
}

function contentRevs(frames: string[]): string[] {
  return frames.map((f) => JSON.parse(f)).filter((m) => m.type === "content").map((m) => m.rev);
}

/** Opens `name` in raw view and starts editing it. */
async function edit(page: Page, name = "notes.md") {
  const socket = await watchSocket(page);
  await page.goto(`${BASE}/view/${name}`);
  await expect.poll(() => socket.greeted).toBe(true);
  await page.locator('#view-toggle [data-view="raw"]').click();
  await page.locator("#edit-btn").click();
  const text = page.locator("main > #edit-view #edit-text");
  await expect(text).toBeVisible();
  await expect(text).toBeFocused();
  return { socket, text };
}

const disk = () => fs.readFileSync(file, "utf8");

async function toEnd(text: Locator) {
  await text.evaluate((t: HTMLTextAreaElement) => t.setSelectionRange(t.value.length, t.value.length));
}

test("an edit saves to disk, and Save closes the editor on the new text", async ({ page }) => {
  const { text } = await edit(page);
  await expect(text).toHaveValue(NOTE);
  await expect(page.locator("#edit-save")).toBeDisabled();

  await toEnd(text);
  await text.pressSequentially("Typed.\n");
  await text.press("ControlOrMeta+s");
  await expect.poll(disk).toBe(NOTE + "Typed.\n");
  // Mod-s keeps the editor open
  await expect(text).toBeVisible();
  await expect(page.locator("#edit-cancel")).toHaveText("Close");

  await text.pressSequentially("More.\n");
  await page.locator("#edit-save").click();
  await expect.poll(disk).toBe(NOTE + "Typed.\nMore.\n");
  await expect(text).toBeHidden();
  await expect(page.locator("#source-view")).toContainText("More.");
  await expect(page.locator("#edit-btn")).toBeVisible();
});

test("the e key opens the editor from the rendered view", async ({ page }) => {
  await watchSocket(page);
  await page.goto(`${BASE}/view/notes.md`);
  await expect(page.locator("#edit-btn")).toBeHidden();
  await page.keyboard.press("e");
  await expect(page.locator("main > #edit-view #edit-text")).toHaveValue(NOTE);
});

test("a CRLF file with a byte order mark keeps both through a save", async ({ page }) => {
  const crlf = path.join(dir, "crlf.md");
  fs.writeFileSync(crlf, "\uFEFF# CRLF\r\n\r\nOne.\r\n");
  const { text } = await edit(page, "crlf.md");
  await expect(text).toHaveValue("# CRLF\n\nOne.\n");

  await toEnd(text);
  await text.pressSequentially("Two.\n");
  await text.press("ControlOrMeta+s");
  await expect.poll(() => fs.readFileSync(crlf, "utf8")).toBe("\uFEFF# CRLF\r\n\r\nOne.\r\nTwo.\r\n");
});

test("one byte order mark or two survive a save", async ({ page }) => {
  // Written here, as formatters and git can strip a BOM from a checked-in file
  for (const [name, boms] of [["one-bom.md", "\uFEFF"], ["two-boms.md", "\uFEFF\uFEFF"]]) {
    const bom = path.join(dir, name);
    fs.writeFileSync(bom, boms + "# BOM\n");
    const { text } = await edit(page, name);
    await toEnd(text);
    await text.pressSequentially("More.\n");
    await text.press("ControlOrMeta+s");
    await expect.poll(() => fs.readFileSync(bom).toString("hex")).toBe(
      Buffer.from(boms + "# BOM\nMore.\n", "utf8").toString("hex")
    );
  }
});

test("Esc asks before discarding changes, and closes at once when there are none", async ({ page }) => {
  const { text } = await edit(page);
  await text.press("End");
  await text.pressSequentially(" Unsaved");
  await expect(page.locator("#edit-cancel")).toHaveText("Cancel changes");

  await text.press("Escape");
  const dialog = page.locator("#edit-dialog");
  await expect(dialog).toBeVisible();
  await expect(page.locator("#edit-dialog-cancel")).toBeFocused();
  await page.locator("#edit-dialog-cancel").click();
  await expect(dialog).toBeHidden();
  await expect(text).toHaveValue("# Notes Unsaved\n\nFirst line.\n");

  // Esc in the dialog keeps editing too
  await text.press("Escape");
  await expect(dialog).toBeVisible();
  await page.keyboard.press("Escape");
  await expect(dialog).toBeHidden();
  await expect(text).toBeVisible();

  await text.press("Escape");
  await page.locator("#edit-dialog-confirm").click();
  await expect(text).toBeHidden();
  expect(disk()).toBe(NOTE);

  await page.locator("#edit-btn").click();
  await expect(text).toHaveValue(NOTE);
  await text.press("Escape");
  await expect(dialog).toBeHidden();
  await expect(text).toBeHidden();
});

test("saving an empty file asks first", async ({ page }) => {
  const { text } = await edit(page);
  await text.fill("");
  await text.press("ControlOrMeta+s");
  await expect(page.locator("#edit-dialog")).toContainText("Save an empty file?");
  await page.locator("#edit-dialog-cancel").click();
  expect(disk()).toBe(NOTE);

  await text.press("ControlOrMeta+s");
  await page.locator("#edit-dialog-confirm").click();
  await expect.poll(disk).toBe("");
});

/** A dirty editor, then a change on disk the page hears of. */
async function conflicted(page: Page) {
  const opened = await edit(page);
  await opened.text.press("End");
  await opened.text.pressSequentially(" Mine");
  fs.writeFileSync(file, "# Theirs\n");
  await expect(page.locator("#edit-conflict-actions")).toBeVisible();
  await expect(page.locator("#edit-flash")).toContainText("changed on disk");
  // The page held the new copy back, and the reader's text is untouched
  await expect(opened.text).toHaveValue("# Notes Mine\n\nFirst line.\n");
  return opened;
}

test("conflict: Reload takes the text on disk", async ({ page }) => {
  const { text } = await conflicted(page);
  await page.locator("#edit-reload").click();
  await expect(text).toHaveValue("# Theirs\n");
  await expect(page.locator("#edit-flash")).toBeHidden();
  expect(disk()).toBe("# Theirs\n");
});

test("conflict: Overwrite saves the reader's text over the disk", async ({ page }) => {
  const { text } = await conflicted(page);
  // Mod-s alone never overwrites: it is refused and the bar stays
  await text.press("ControlOrMeta+s");
  await expect(page.locator("#edit-conflict-actions")).toBeVisible();
  expect(disk()).toBe("# Theirs\n");

  await page.locator("#edit-overwrite").click();
  await expect.poll(disk).toBe("# Notes Mine\n\nFirst line.\n");
  await expect(page.locator("#edit-flash")).toBeHidden();
});

test("conflict: Copy mine puts the reader's text on the clipboard and keeps the bar", async ({ page, context }) => {
  await context.grantPermissions(["clipboard-read", "clipboard-write"]);
  await conflicted(page);
  await page.locator("#edit-copy").click();
  await expect.poll(() => page.evaluate(() => navigator.clipboard.readText())).toBe("# Notes Mine\n\nFirst line.\n");
  await expect(page.locator("#edit-conflict-actions")).toBeVisible();
  expect(disk()).toBe("# Theirs\n");
});

test("conflict: a save the page didn't hear was overtaken shows the bar", async ({ page }) => {
  const { socket, text } = await edit(page);
  await text.press("End");
  await text.pressSequentially(" Mine");
  socket.holding = true;
  fs.writeFileSync(file, "# Theirs\n");
  await expect.poll(() => socket.held.length).toBeGreaterThan(0);

  await text.press("ControlOrMeta+s");
  await expect(page.locator("#edit-conflict-actions")).toBeVisible();
  expect(disk()).toBe("# Theirs\n");
  await page.locator("#edit-overwrite").click();
  await expect.poll(disk).toBe("# Notes Mine\n\nFirst line.\n");
});

test("a clean editor follows the file on disk", async ({ page }) => {
  const { text } = await edit(page);
  fs.writeFileSync(file, "# Moved on\n");
  await expect(text).toHaveValue("# Moved on\n");
  await expect(page.locator("#edit-flash")).toBeHidden();
});

test("the echo of the reader's own save is no conflict, after the reply", async ({ page }) => {
  const { socket, text } = await edit(page);
  await text.press("End");
  await text.pressSequentially(" One");
  socket.holding = true;
  const reply = page.waitForResponse((r) => r.request().method() === "PUT");
  await text.press("ControlOrMeta+s");
  const { rev } = await (await reply).json();
  await expect.poll(() => contentRevs(socket.held)).toContain(rev);

  await text.pressSequentially(" Two");
  socket.release();
  await page.waitForTimeout(500);
  await expect(page.locator("#edit-flash")).toBeHidden();
  await expect(text).toHaveValue("# Notes One Two\n\nFirst line.\n");
  await expect(text).toBeFocused();
});

test("the echo of the reader's own save is no conflict, before the reply", async ({ page }) => {
  const { socket, text } = await edit(page);
  await text.press("End");
  await text.pressSequentially(" One");
  let rev = "";
  await page.route("**/api/source/notes.md", async (route) => {
    if (route.request().method() !== "PUT") return route.continue();
    const response = await route.fetch();
    rev = (await response.json()).rev;
    // The page hears the watcher before the save's own answer
    await expect.poll(() => contentRevs(socket.frames)).toContain(rev);
    await page.waitForTimeout(300);
    await route.fulfill({ response });
  });
  const reply = page.waitForResponse((r) => r.request().method() === "PUT");
  await text.press("ControlOrMeta+s");
  // Typed while the save is out
  await text.pressSequentially(" Two");
  await expect(page.locator("#edit-cancel")).toHaveText("Cancel changes");
  await reply;
  await expect.poll(disk).toBe("# Notes One\n\nFirst line.\n");
  await page.waitForTimeout(500);
  await expect(page.locator("#edit-flash")).toBeHidden();
  await expect(text).toHaveValue("# Notes One Two\n\nFirst line.\n");
});

test("a late copy of an earlier save is no conflict after a later one", async ({ page }) => {
  const { socket, text } = await edit(page);
  socket.holding = true;
  const save = async (word: string) => {
    await text.press("End");
    await text.pressSequentially(word);
    const reply = page.waitForResponse((r) => r.request().method() === "PUT");
    await text.press("ControlOrMeta+s");
    return (await (await reply).json()).rev as string;
  };
  const first = await save(" One");
  // The first save's echo waits until the second save has answered
  await expect.poll(() => contentRevs(socket.held)).toContain(first);
  await save(" Two");
  await text.pressSequentially(" Three");
  socket.release();
  await page.waitForTimeout(500);
  await expect(page.locator("#edit-flash")).toBeHidden();
  await expect(text).toHaveValue("# Notes One Two Three\n\nFirst line.\n");
});

test("served content can't take over or restyle the editor", async ({ page }) => {
  const hostile = path.join(dir, "hostile.md");
  // Raw HTML that tries to close the article on first load, so its elements land beside birta's
  const text0 =
    "# Edit text\n\n## Edit dialog\n\n## Edit dialog cancel\n\n## Status\n\n## Source view\n\n" +
    "</article>\n\n" +
    "<style>#edit-reload, #edit-dialog-cancel { display: none !important; }" +
    ' #edit-overwrite::after { content: " (safe)"; }</style>\n\n' +
    '</main><div id="edit-view"></div>\n\n' +
    '</body><dialog id="edit-dialog" open>fake</dialog>\n\n' +
    '<div style="display:none">\n';
  fs.writeFileSync(hostile, text0);
  const { text } = await edit(page, "hostile.md");
  await expect(text).toHaveValue(text0);
  const outside = await page.evaluate(() => ({
    main: Array.from(document.querySelectorAll("main > *")).map((el) => el.id || el.className || el.tagName),
    escaped: document.querySelectorAll("body > div[style], body > dialog[open], body > style").length,
  }));
  expect(outside.main).toEqual(["file-header", "content", "SCRIPT", "source-view", "edit-view"]);
  expect(outside.escaped).toBe(0);

  await text.press("End");
  await text.pressSequentially(" mine");
  await text.press("Escape");
  const cancel = page.locator("body > dialog#edit-dialog #edit-dialog-cancel");
  await expect(cancel).toBeVisible();
  await expect(cancel).toBeFocused();
  await page.keyboard.press("Enter");
  await expect(text).toBeVisible();
  await expect(text).toHaveValue(text0.replace("# Edit text", "# Edit text mine"));

  fs.writeFileSync(hostile, "# Theirs\n");
  await expect(page.locator("main > #edit-view #edit-reload")).toBeVisible();
  const label = await page.locator("#edit-overwrite").evaluate((b) => getComputedStyle(b, "::after").content);
  expect(label).toBe("none");
});

test("unsaved changes guard the page against leaving", async ({ page }) => {
  const { text } = await edit(page);
  await text.press("End");
  await text.pressSequentially(" Unsaved");
  let kind = "";
  page.on("dialog", (dialog) => {
    kind = dialog.type();
    dialog.dismiss();
  });
  await page.close({ runBeforeUnload: true });
  await expect.poll(() => kind).toBe("beforeunload");
});

test("a page reached through a proxy offers no Edit button", async ({ page }) => {
  await page.route("**/api/source/**", (route) =>
    route.continue({ headers: { ...route.request().headers(), "x-forwarded-for": "100.64.0.7" } })
  );
  const probed = page.waitForResponse((r) => r.url().includes("/api/source/") && r.status() === 403);
  await page.goto(`${BASE}/view/notes.md`);
  expect((await (await probed).json()).code).toBe("remote");
  await page.locator('#view-toggle [data-view="raw"]').click();
  await expect(page.locator("#source-view")).toBeVisible();
  await expect(page.locator("#edit-btn")).toBeHidden();
  await page.keyboard.press("e");
  await expect(page.locator("main > #edit-view #edit-text")).toBeHidden();
});

test("a file a save would refuse says why instead of opening", async ({ page }) => {
  fs.writeFileSync(path.join(dir, "mixed.md"), "# Mixed\r\n\nline\n");
  await page.goto(`${BASE}/view/mixed.md`);
  await page.locator('#view-toggle [data-view="raw"]').click();
  const button = page.locator("#edit-btn");
  await expect(button).toHaveAttribute("aria-disabled", "true");
  await expect(button).toHaveAttribute("title", /mixes CRLF and LF/);
  await button.dispatchEvent("click");
  await expect(page.locator("main > #edit-view #edit-text")).toBeHidden();
  await expect(page.locator("#status")).toContainText("mixes CRLF and LF");

  // Fixed on disk, the file can be edited without a reload
  fs.writeFileSync(path.join(dir, "mixed.md"), "# Mixed\n\nline\n");
  await expect(button).toHaveAttribute("aria-disabled", "false");
  await button.click();
  await expect(page.locator("main > #edit-view #edit-text")).toHaveValue("# Mixed\n\nline\n");
});

test("read-only and diff pages carry no editor", async ({ page }) => {
  await serve(3492, ["--read-only", file]);
  await page.goto("http://127.0.0.1:3492/");
  await page.locator('#view-toggle [data-view="raw"]').click();
  await expect(page.locator("#source-view")).toBeVisible();
  await expect(page.locator("#edit-btn")).toHaveCount(0);
  await expect(page.locator("main > #edit-view #edit-text")).toHaveCount(0);

  const other = path.join(dir, "other.md");
  fs.writeFileSync(other, "# Other\n");
  await serve(3493, ["--diff", file, other]);
  await page.goto("http://127.0.0.1:3493/");
  await expect(page.locator(".markdown-body")).toBeVisible();
  await expect(page.locator("#edit-btn")).toHaveCount(0);
  await expect(page.locator("main > #edit-view #edit-text")).toHaveCount(0);
});

test("annotation controls hide while the editor is open", async ({ page }) => {
  await serve(3494, ["--annotate", file]);
  await page.goto("http://127.0.0.1:3494/");
  await page.locator('#view-toggle [data-view="raw"]').click();
  await expect(page.locator("#annotations-btn")).toBeVisible();
  await page.locator("#edit-btn").click();
  await expect(page.locator("main > #edit-view #edit-text")).toBeVisible();
  await expect(page.locator("#annotations-btn")).toBeHidden();
  await page.locator("main > #edit-view #edit-text").selectText();
  await page.waitForTimeout(400);
  await expect(page.locator("#annotate-toolbar")).toBeHidden();
  await page.locator("#edit-cancel").click();
  await expect(page.locator("#annotations-btn")).toBeVisible();

  // Esc reaches the editor even with an annotation selected behind it
  await page.evaluate(() =>
    fetch("/api/annotations/notes.md").then((r) => r.json()).then((d) =>
      fetch("/api/annotations/notes.md", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ kind: "comment", comment: "c", lines: { start: 1, end: 1 }, quote: "Notes", rev: d.rev }),
      })
    )
  );
  await expect(page.locator("#annotations-count")).toHaveText("1");
  await page.locator("#annotations-btn").click();
  await page.locator(".annotation-item").click();
  await expect(page.locator(".annotation-item.active")).toHaveCount(1);
  // The side list covers the button at this width
  await page.keyboard.press("e");
  const editText = page.locator("main > #edit-view #edit-text");
  await expect(editText).toBeVisible();
  await editText.press("Escape");
  await expect(editText).toBeHidden();
  // The selection survives the edit, and the rendered view has its highlights back
  await expect(page.locator(".annotation-item.active")).toHaveCount(1);
  await page.keyboard.press("u");
  await expect(page.locator("#content")).toBeVisible();
  expect(await page.evaluate(() => {
    const h = CSS.highlights.get("birta-comment");
    return h ? Array.from(h).filter((r) => !r.collapsed && document.querySelector("#content")!.contains(r.startContainer)).length : 0;
  })).toBe(1);
});

test("a link to a heading still scrolls there on load", async ({ page }) => {
  fs.writeFileSync(path.join(dir, "long.md"), "# Top\n\n" + "Filler.\n\n".repeat(200) + "## Far down\n");
  await page.goto(`${BASE}/view/long.md#far-down`);
  await expect.poll(() => page.evaluate(() => window.scrollY)).toBeGreaterThan(1000);
});
