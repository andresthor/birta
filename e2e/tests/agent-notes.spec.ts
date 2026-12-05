import { test, expect, Page } from "@playwright/test";
import { spawn, spawnSync, ChildProcess } from "child_process";
import * as fs from "fs";
import * as os from "os";
import * as path from "path";
import { birtaEnv } from "../birta-env";

// Not annotations.spec.ts's port, so both can run at once
const PORT = 3497;
const BASE = `http://127.0.0.1:${PORT}`;
const BEFORE = "# Notes\n\nThe very quick brown fox jumps.\n\nA second paragraph.\n";
const AFTER = "# Notes\n\nThe quick red fox jumps.\n\nA second paragraph, longer now.\n";
const env = birtaEnv();
const cwd = path.resolve(__dirname, "..");

let proc: ChildProcess;
let dir: string;
let file: string;

function cli(args: string[], input?: string) {
  const out = spawnSync("cargo", ["run", "-q", "--", ...args], { cwd, env, encoding: "utf8", input });
  if (out.status !== 0) throw new Error(out.stderr);
  return out.stdout;
}

type Listed = { id: number; kind: string; quote: string; removed: string | null };

function stored(): Listed[] {
  return JSON.parse(cli(["--annotations", file, "--json"])).annotations;
}

/** Snapshots BEFORE, writes AFTER, and notes the changes, as an agent would. */
function agentEdits(): Listed[] {
  fs.writeFileSync(file, BEFORE);
  cli(["--annotations", file, "--snapshot"]);
  fs.writeFileSync(file, AFTER);
  return JSON.parse(cli(["--annotations", file, "--note-changes", "--json"])).notes;
}

test.beforeAll(async () => {
  dir = fs.realpathSync(fs.mkdtempSync(path.join(os.tmpdir(), "birta-notes-")));
  file = path.join(dir, "notes.md");
  fs.writeFileSync(file, BEFORE);
  proc = spawn(
    "cargo",
    ["run", "--", "--no-open", "--keep-alive", "--annotate", "--light", "--port", String(PORT), file],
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
  fs.writeFileSync(file, BEFORE);
  cli(["--annotations", file, "--clear"]);
});

async function open(page: Page) {
  const listed = page.waitForResponse((r) => r.url().includes("/api/annotations/notes.md"));
  await page.goto(BASE);
  await listed;
  await expect(page.locator("#annotations-btn")).toBeVisible();
}

const highlighted = (page: Page, name: string) =>
  page.evaluate((name) => {
    const h = CSS.highlights.get(name);
    return h ? [...h].map((r) => (r as Range).toString()) : [];
  }, name);

test("an agent's notes mark exactly the changed text in their own colour", async ({ page }) => {
  await open(page);
  const notes = agentEdits();
  expect(notes.map((n) => n.quote)).toEqual(["quick", "red", ", longer now"]);

  await expect(page.locator("#annotations-count")).toHaveText("3");
  await expect.poll(() => highlighted(page, "birta-note")).toEqual(
    expect.arrayContaining(["quick", "red", ", longer now"])
  );
  expect(await highlighted(page, "birta-comment")).toEqual([]);

  const colours = await page.evaluate(() => {
    const css = getComputedStyle(document.documentElement);
    return ["note", "comment", "delete"].map((k) => css.getPropertyValue(`--birta-annotate-${k}`).trim());
  });
  expect(new Set(colours).size).toBe(3);
});

test("notes are listed apart, read-only, with deleted text and the agent's comment as text", async ({ page }) => {
  const [first] = agentEdits();
  cli(["--annotations", file, "--note-comment", String(first.id), "<b>dropped</b> a word"]);
  await open(page);
  await page.locator("#annotations-btn").click();

  const section = page.locator("#notes-section");
  await expect(section).toBeVisible();
  await expect(section.locator(".annotation-item")).toHaveCount(3);
  await expect(page.locator("#annotations-list .annotation-item")).toHaveCount(0);

  const item = section.locator(`.annotation-item[data-id="${first.id}"]`);
  await expect(item.locator(".annotation-label")).toHaveText("Note");
  await expect(item.locator(".annotation-removed")).toHaveText("very");
  await expect(item.locator(".annotation-comment")).toHaveText("<b>dropped</b> a word");
  await expect(item.locator("b")).toHaveCount(0);
  await expect(item.locator("textarea, [contenteditable]")).toHaveCount(0);
  await expect(item.locator(".annotation-remove")).toHaveText("Dismiss");
});

test("Dismiss removes one note, Dismiss all the rest, and comments stay", async ({ page }) => {
  const notes = agentEdits();
  await open(page);
  // A reader comment, which Dismiss all must leave alone
  await page.evaluate(async (rev) => {
    await fetch("/api/annotations/notes.md", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({
        kind: "comment",
        comment: "keep me",
        lines: { start: 5, end: 5 },
        quote: "second",
        rev,
      }),
    });
  }, JSON.parse(cli(["--annotations", file, "--json"])).rev as string);
  await page.locator("#annotations-btn").click();
  await expect(page.locator("#annotations-count")).toHaveText("4");

  await page.locator(`#notes-list .annotation-item[data-id="${notes[0].id}"] .annotation-remove`).click();
  await expect(page.locator("#notes-list .annotation-item")).toHaveCount(2);
  await page.locator("#notes-dismiss-all").click();
  await expect(page.locator("#notes-section")).toBeHidden();
  await expect(page.locator("#annotations-count")).toHaveText("1");
  expect(stored().map((a) => a.kind)).toEqual(["comment"]);
  expect(await highlighted(page, "birta-note")).toEqual([]);
});

test("the page can't make a note", async ({ page }) => {
  await open(page);
  const rev = JSON.parse(cli(["--annotations", file, "--json"])).rev as string;
  const status = await page.evaluate(async (rev) => {
    const r = await fetch("/api/annotations/notes.md", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ kind: "note", comment: "fake", lines: { start: 3, end: 3 }, quote: "quick", rev }),
    });
    return r.status;
  }, rev);
  expect(status).toBe(403);
  expect(stored()).toEqual([]);
});

test("a note with markup marks its block, and a reader's comment inside it stays on top", async ({ page }) => {
  fs.writeFileSync(file, BEFORE);
  cli(["--annotations", file, "--snapshot"]);
  const edited = BEFORE + "\nA **bold** new line.\n";
  fs.writeFileSync(file, edited);
  const [note] = JSON.parse(cli(["--annotations", file, "--note-changes", "--json"])).notes;
  expect(note.quote).toBe("A **bold** new line.");
  await open(page);

  // The source quote can't match the page's text, so the note marks the whole paragraph
  await expect.poll(() => highlighted(page, "birta-note")).toContain("A bold new line.");

  const rev = JSON.parse(cli(["--annotations", file, "--json"])).rev as string;
  await page.evaluate(async (rev) => {
    await fetch("/api/annotations/notes.md", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ kind: "comment", comment: "mine", lines: { start: 7, end: 7 }, quote: "line", rev }),
    });
  }, rev);
  await expect(page.locator("#annotations-count")).toHaveText("2");
  const comment = stored().find((a) => a.kind === "comment")!;

  const priorities = await page.evaluate(() => [
    CSS.highlights.get("birta-note")!.priority,
    CSS.highlights.get("birta-comment")!.priority,
  ]);
  expect(priorities[0]).toBeLessThan(priorities[1]);

  // A click on the commented word opens the comment, not the note around it
  const box = await page.evaluate(() => {
    const r = [...CSS.highlights.get("birta-comment")!][0] as Range;
    const b = r.getBoundingClientRect();
    return { x: b.left + b.width / 2, y: b.top + b.height / 2 };
  });
  await page.mouse.click(box.x, box.y);
  await expect(page.locator(".annotation-item.active")).toHaveAttribute("data-id", String(comment.id));
});
