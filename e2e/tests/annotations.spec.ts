import { test, expect, Page } from "@playwright/test";
import { spawn, spawnSync, ChildProcess } from "child_process";
import * as fs from "fs";
import * as os from "os";
import * as path from "path";
import { birtaEnv } from "../birta-env";

const PORT = 3490;
const BASE = `http://127.0.0.1:${PORT}`;
const NOTE = '# Notes\n\nThe quick "brown" fox -- jumps over the **lazy** dog.\n\nA second paragraph.\n';
// One environment for the server and the CLI, so both use the same state directory
const env = birtaEnv();
const cwd = path.resolve(__dirname, "..");

let proc: ChildProcess;
let dir: string;
let file: string;

function cli(...args: string[]) {
  const out = spawnSync("cargo", ["run", "-q", "--", ...args], { cwd, env, encoding: "utf8" });
  if (out.status !== 0) throw new Error(out.stderr);
  return out.stdout;
}

function stored(name = "notes.md"): { id: number; kind: string; comment: string; quote: string }[] {
  return JSON.parse(cli("--annotations", path.join(dir, name), "--json")).annotations;
}

test.beforeAll(async () => {
  dir = fs.realpathSync(fs.mkdtempSync(path.join(os.tmpdir(), "birta-annotate-")));
  file = path.join(dir, "notes.md");
  fs.writeFileSync(file, NOTE);
  // Fetches the file's real rev first, so the request would land if the script ever ran
  const post = (target: string) =>
    `fetch('/api/annotations/${target}').then(r => r.json()).then(d => fetch('/api/annotations/${target}', ` +
    `{method: 'POST', headers: {'Content-Type': 'application/json'}, body: JSON.stringify(` +
    `{kind: 'delete', comment: '', lines: {start: 1, end: 1}, quote: 'Notes', rev: d.rev})}))`;
  // Served content that tries to annotate: neither may ever run
  fs.writeFileSync(
    path.join(dir, "hostile.md"),
    `# Hostile\n\n<script>${post("hostile.md")}</script>\n\n<img src=x onerror="${post("hostile.md")}">\n`
  );
  fs.writeFileSync(
    path.join(dir, "hostile.svg"),
    `<svg xmlns="http://www.w3.org/2000/svg"><script>${post("notes.md")}</script></svg>\n`
  );

  // No --annotate: a browser on this machine annotates by default
  proc = spawn(
    "cargo",
    ["run", "--", "--no-open", "--light", "--port", String(PORT), file],
    { cwd, stdio: "pipe", env }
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

test.beforeEach(() => {
  fs.writeFileSync(file, NOTE);
  cli("--annotations", file, "--clear");
});

/** Opens the note and waits for its first annotation listing. */
async function open(page: Page) {
  const listed = page.waitForResponse((r) => r.url().includes("/api/annotations/notes.md"));
  await page.goto(BASE);
  await listed;
  await expect(page.locator("#annotations-btn")).toBeVisible();
}

/** Selects `text` inside the first element matching `selector`, as a reader would. */
async function select(page: Page, selector: string, text: string, toolbar = true) {
  await page.evaluate(
    ([selector, text]) => {
      const root = document.querySelector(selector)!;
      const walker = document.createTreeWalker(root, NodeFilter.SHOW_TEXT);
      for (let n = walker.nextNode(); n; n = walker.nextNode()) {
        const at = (n as Text).data.indexOf(text);
        if (at === -1) continue;
        const range = document.createRange();
        range.setStart(n, at);
        range.setEnd(n, at + text.length);
        getSelection()!.removeAllRanges();
        getSelection()!.addRange(range);
        return;
      }
      throw new Error(`${text} not found`);
    },
    [selector, text]
  );
  if (toolbar) await expect(page.locator("#annotate-toolbar")).toBeVisible();
}

test("a comment is added, listed, highlighted and removed", async ({ page }) => {
  await open(page);
  await select(page, "#content p", "“brown” fox");
  await page.locator("#annotate-comment").click();
  await page.locator("#annotate-text").fill("say <b>why</b>");
  await page.locator("#annotate-submit").click();

  await expect(page.locator("#annotations-count")).toHaveText("1");
  const [annotation] = stored();
  expect(annotation).toMatchObject({ kind: "comment", comment: "say <b>why</b>", quote: '"brown" fox' });
  expect(fs.readFileSync(file, "utf8")).toBe(NOTE);
  // One range in the rendered view, one in the raw view
  expect(await page.evaluate(() => CSS.highlights.get("birta-comment")?.size)).toBe(2);

  // The comment shows as text, never as markup
  await page.locator("#annotations-btn").click();
  const item = page.locator(".annotation-item");
  await expect(item.locator(".annotation-comment")).toHaveText("say <b>why</b>");
  await expect(item.locator("b")).toHaveCount(0);

  await item.locator(".annotation-remove").click();
  await expect(page.locator("#annotations-count")).toHaveText("0");
  expect(stored()).toEqual([]);
});

test("a delete request is one click, in the raw view too", async ({ page }) => {
  await open(page);
  await page.locator('.view-btn[data-view="raw"]').click();
  await select(page, ".source-code code", "second paragraph");
  await page.locator("#annotate-delete").click();
  await expect(page.locator("#annotations-count")).toHaveText("1");
  expect(stored()).toMatchObject([{ kind: "delete", quote: "second paragraph" }]);
  expect(await page.evaluate(() => CSS.highlights.get("birta-delete")?.size)).toBe(2);
});

test("annotations stay in sync across tabs", async ({ context }) => {
  const one = await context.newPage();
  const two = await context.newPage();
  await open(one);
  await open(two);

  await select(one, "#content p", "lazy");
  await one.locator("#annotate-delete").click();
  await expect(one.locator("#annotations-count")).toHaveText("1");
  await expect(two.locator("#annotations-count")).toHaveText("1");

  await two.locator("#annotations-btn").click();
  await two.locator(".annotation-remove").click();
  await expect(one.locator("#annotations-count")).toHaveText("0");
});

test("a clear from the command line reaches an open tab", async ({ page }) => {
  await open(page);
  await select(page, "#content p", "jumps");
  await page.locator("#annotate-delete").click();
  await expect(page.locator("#annotations-count")).toHaveText("1");

  cli("--annotations", file, "--clear");
  await expect(page.locator("#annotations-count")).toHaveText("0");
  expect(await page.evaluate(() => CSS.highlights.get("birta-delete")?.size ?? 0)).toBe(0);
});

test("a stale selection is refused and keeps the typed comment", async ({ page }) => {
  await open(page);
  await select(page, "#content p", "lazy");
  await page.locator("#annotate-comment").click();
  await page.locator("#annotate-text").fill("keep me");
  fs.writeFileSync(file, NOTE.replace("lazy", "sleepy lazy"));
  await page.locator("#annotate-submit").click();
  await expect(page.locator("#annotate-error")).toContainText("Select it again");
  await expect(page.locator("#annotate-text")).toHaveValue("keep me");
  expect(stored()).toEqual([]);

  // Selecting again, with the form still open, takes the file as it is now
  await expect(page.locator("#content p").first()).toContainText("sleepy");
  await select(page, "#content p", "lazy", false);
  await expect(page.locator("#annotate-quote")).toHaveText("lazy");
  await expect(page.locator("#annotate-error")).toBeEmpty();
  await page.locator("#annotate-submit").click();
  await expect(page.locator("#annotations-count")).toHaveText("1");
  expect(stored()).toMatchObject([{ kind: "comment", comment: "keep me", quote: "lazy" }]);
});

test("a repeated word highlights where it was annotated", async ({ page }) => {
  fs.writeFileSync(file, "# Notes\n\nThe cat sat by the other cat.\n");
  await open(page);
  await page.evaluate(() => {
    const text = document.querySelector("#content p")!.firstChild as Text;
    const at = text.data.lastIndexOf("cat");
    const range = document.createRange();
    range.setStart(text, at);
    range.setEnd(text, at + 3);
    getSelection()!.removeAllRanges();
    getSelection()!.addRange(range);
  });
  await expect(page.locator("#annotate-toolbar")).toBeVisible();
  await page.locator("#annotate-delete").click();
  await expect(page.locator("#annotations-count")).toHaveText("1");
  const offset = await page.evaluate(() => {
    for (const range of CSS.highlights.get("birta-delete")!) {
      if ((range as Range).startContainer.parentElement?.closest("#content")) return (range as Range).startOffset;
    }
    return -1;
  });
  expect(offset).toBe("The cat sat by the other ".length);
});

test("context next to an emoji never splits it", async ({ page }) => {
  fs.writeFileSync(file, `# Notes\n\nx${"😀".repeat(40)} target here\n`);
  await open(page);
  await select(page, "#content p", "target");
  await page.locator("#annotate-delete").click();
  await expect(page.locator("#annotations-count")).toHaveText("1");
  expect(stored()).toMatchObject([{ kind: "delete", quote: "target" }]);
});

test("selections inside embeds are refused", async ({ page }) => {
  await open(page);
  // The CLI embeds no notes, but a page built by birta-core with a resolver has them, unnumbered
  await page.evaluate(() => {
    const embed = document.createElement("div");
    embed.className = "markdown-embed";
    embed.innerHTML = "<p>Embedded words.</p>";
    document.querySelector("#content p")!.after(embed);
  });
  await select(page, ".markdown-embed", "Embedded");
  await expect(page.locator("#annotate-note")).toContainText("embedded note");
  await expect(page.locator("#annotate-comment")).toBeHidden();
});

test("served content can't post annotations", async ({ page }) => {
  const hostile = path.join(dir, "hostile.md");
  const valid = async (name: string) => {
    const listed = await (await fetch(`${BASE}/api/annotations/${name}`)).json();
    return JSON.stringify({ kind: "delete", lines: { start: 1, end: 1 }, quote: "Notes", rev: listed.rev });
  };

  // The payload lands from birta's own page, so a refusal below is the guard, not a bad request
  await open(page);
  const control = await page.evaluate(
    async (body) =>
      (await fetch("/api/annotations/hostile.md", {
        method: "POST", headers: { "Content-Type": "application/json" }, body,
      })).status,
    await valid("hostile.md")
  );
  expect(control).toBe(201);
  cli("--annotations", hostile, "--clear");

  await page.goto(`${BASE}/view/hostile.md`);
  // The renderer shows the script as text but keeps the handler; the page's policy is what stops it
  await expect(page.locator("#content script")).toHaveCount(0);
  await expect(page.locator("#content img[onerror]")).toHaveCount(1);
  await page.goto(`${BASE}/local/hostile.svg`);

  // A page on another origin, which only a preflight-free request could reach
  await page.goto(`http://localhost:${PORT}/view/notes.md`);
  const results = await page.evaluate(
    async ([target, body]) => {
      const tries = [
        fetch(target, { method: "POST", headers: { "Content-Type": "application/json" }, body }),
        fetch(target, { method: "POST", headers: { "Content-Type": "text/plain" }, body, mode: "no-cors" }),
      ];
      return Promise.all(tries.map((t) => t.then((r) => r.type, () => "blocked")));
    },
    [`${BASE}/api/annotations/notes.md`, await valid("notes.md")]
  );
  expect(results).toEqual(["blocked", "opaque"]);
  await page.waitForTimeout(1000);
  expect(stored()).toEqual([]);
  expect(stored("hostile.md")).toEqual([]);
});

const activeRanges = (page: Page) => page.evaluate(() => CSS.highlights.get("birta-active")?.size ?? 0);

/** Clicks the middle of `text`'s own box, not of the element around it. */
async function clickText(page: Page, selector: string, text: string) {
  const { x, y } = await page.evaluate(
    ([selector, text]) => {
      const root = document.querySelector(selector)!;
      const walker = document.createTreeWalker(root, NodeFilter.SHOW_TEXT);
      for (let n = walker.nextNode(); n; n = walker.nextNode()) {
        const at = (n as Text).data.indexOf(text);
        if (at === -1) continue;
        const range = document.createRange();
        range.setStart(n, at);
        range.setEnd(n, at + text.length);
        const box = range.getBoundingClientRect();
        return { x: box.left + box.width / 2, y: box.top + box.height / 2 };
      }
      throw new Error(`${text} not found`);
    },
    [selector, text]
  );
  await page.mouse.click(x, y);
}

test("a click outside the active annotation deselects it", async ({ page }) => {
  await open(page);
  await select(page, "#content h1", "Notes");
  await page.locator("#annotate-delete").click();
  await expect(page.locator("#annotations-count")).toHaveText("1");

  const heading = page.locator("#content h1");
  const active = page.locator(".annotation-item.active");
  await clickText(page, "#content h1", "Notes");
  expect(await activeRanges(page)).toBe(2);
  await expect(page.locator("#annotations-panel")).toBeVisible();
  await expect(active).toHaveCount(1);

  // Beside the heading, on its row: a caret there snaps to the annotated text's end
  const box = (await heading.boundingBox())!;
  await page.mouse.click(box.x + 200, box.y + box.height / 2);
  expect(await activeRanges(page)).toBe(0);
  await expect(active).toHaveCount(0);
  // The click opened the side list, so the deselect closes it
  await expect(page.locator("#annotations-panel")).toBeHidden();

  // White space between paragraphs, inside the content
  await clickText(page, "#content h1", "Notes");
  expect(await activeRanges(page)).toBe(2);
  const p = (await page.locator("#content p").first().boundingBox())!;
  await page.mouse.click(p.x + 10, p.y + p.height + 4);
  expect(await activeRanges(page)).toBe(0);
  await expect(page.locator("#annotations-panel")).toBeHidden();
  expect(stored()).toHaveLength(1);
});

test("Esc closes the comment form, then deselects", async ({ page }) => {
  await open(page);
  await select(page, "#content p", "lazy");
  await page.locator("#annotate-delete").click();
  await expect(page.locator("#annotations-count")).toHaveText("1");

  // A side list the reader opened stays open after a deselect
  await page.locator("#annotations-btn").click();
  await clickText(page, "#content p", "lazy");
  expect(await activeRanges(page)).toBe(2);
  await select(page, "#content p", "quick");
  await page.locator("#annotate-comment").click();
  await expect(page.locator("#annotate-text")).toBeFocused();

  await page.keyboard.press("Escape");
  await expect(page.locator("#annotate-form")).toBeHidden();
  expect(await activeRanges(page)).toBe(2);
  await page.keyboard.press("Escape");
  expect(await activeRanges(page)).toBe(0);
  await expect(page.locator(".annotation-item.active")).toHaveCount(0);
  await expect(page.locator("#annotations-panel")).toBeVisible();

  // One press per layer: the deselect doesn't also leave reading mode
  await page.locator("#annotations-close").click();
  await page.keyboard.press("r");
  await expect(page.locator("body")).toHaveClass(/reading-mode/);
  await clickText(page, "#content p", "lazy");
  await expect(page.locator("#annotations-panel")).toBeVisible();
  await page.keyboard.press("Escape");
  expect(await activeRanges(page)).toBe(0);
  await expect(page.locator("#annotations-panel")).toBeHidden();
  await expect(page.locator("body")).toHaveClass(/reading-mode/);
  await page.keyboard.press("Escape");
  await expect(page.locator("body")).not.toHaveClass(/reading-mode/);
});

test("the comment box takes the first key and real line breaks", async ({ page, context }) => {
  await context.grantPermissions(["clipboard-read", "clipboard-write"]);
  await open(page);
  await select(page, "#content p", "lazy");
  await page.locator("#annotate-comment").click();
  // No wait: the first key follows the click at once
  await page.keyboard.type("One");
  await page.keyboard.press("Enter");
  await page.keyboard.press("Shift+Enter");
  await page.evaluate(() => navigator.clipboard.writeText("two\n\nthree"));
  await page.keyboard.press("ControlOrMeta+V");
  await page.locator("#annotate-submit").click();
  await expect(page.locator("#annotations-count")).toHaveText("1");
  expect(stored()).toMatchObject([{ comment: "One\n\ntwo\n\nthree" }]);
});

test("selecting text keeps the active annotation, and Esc closes the theme menu alone", async ({ page }) => {
  await open(page);
  await select(page, "#content p", "lazy");
  await page.locator("#annotate-delete").click();
  await expect(page.locator("#annotations-count")).toHaveText("1");

  // A double-click selects the word: the second click is a selection, not a click away
  await clickText(page, "#content p", "lazy");
  const box = (await page.locator("#content p strong").boundingBox())!;
  await page.mouse.dblclick(box.x + box.width / 2, box.y + box.height / 2);
  expect(await activeRanges(page)).toBe(2);
  await expect(page.locator("#annotations-panel")).toBeVisible();

  await page.mouse.click(5, 5);
  await page.evaluate(() => getSelection()!.removeAllRanges());
  // The toolbar trails selection changes, and an open one would take the second Esc
  await expect(page.locator("#annotate-toolbar")).toBeHidden();
  await clickText(page, "#content p", "lazy");
  await page.keyboard.press("t");
  await expect(page.locator("#theme-dropdown")).toHaveClass(/open/);
  await page.keyboard.press("Escape");
  await expect(page.locator("#theme-dropdown")).not.toHaveClass(/open/);
  expect(await activeRanges(page)).toBe(2);
  await page.keyboard.press("Escape");
  expect(await activeRanges(page)).toBe(0);
});
