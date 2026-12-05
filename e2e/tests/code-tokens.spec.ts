import { test, expect, Page } from "@playwright/test";
import { spawn, ChildProcess } from "child_process";
import * as path from "path";
import { birtaEnv } from "../birta-env";

// Syntect names token spans after their scope atoms (`entity name tag toml`), so any
// page rule keyed on a bare `.tag`, `.anchor`, `.status` or `.container` would style
// code tokens. Every token must lay out like plain text in its code container.

const TOKENS = "pre code span, .source-code span, .birta-diff .diff-text span";

async function styledTokens(page: Page): Promise<string[]> {
  return page.evaluate((selector) => {
    const bad: string[] = [];
    for (const span of document.querySelectorAll<HTMLElement>(selector)) {
      if (span.closest(".diff-num, .diff-sign") || span.matches(".diff-num, .diff-sign")) continue;
      // Marks inside diffs carry their own background by design
      if (span.closest("del, ins, mark")) continue;
      const s = getComputedStyle(span);
      const parent = getComputedStyle(span.parentElement!);
      const off: string[] = [];
      if (s.backgroundColor !== "rgba(0, 0, 0, 0)") off.push(`background ${s.backgroundColor}`);
      if (s.borderTopLeftRadius !== "0px") off.push(`radius ${s.borderTopLeftRadius}`);
      if (s.fontSize !== parent.fontSize) off.push(`font-size ${s.fontSize} vs ${parent.fontSize}`);
      if (s.display !== "inline") off.push(`display ${s.display}`);
      if (s.float !== "none") off.push(`float ${s.float}`);
      if (s.position !== "static") off.push(`position ${s.position}`);
      if (s.opacity !== "1") off.push(`opacity ${s.opacity}`);
      if (s.marginLeft !== "0px" || s.paddingLeft !== "0px" || s.paddingRight !== "0px")
        off.push(`box ${s.marginLeft}/${s.paddingLeft}/${s.paddingRight}`);
      if (s.borderTopWidth !== "0px") off.push(`border ${s.borderTopWidth}`);
      if (off.length) bad.push(`"${span.className}" ${span.textContent}: ${off.join(", ")}`);
    }
    return bad;
  }, TOKENS);
}

async function tokenCount(page: Page): Promise<number> {
  return page.locator(TOKENS).count();
}

for (const colorScheme of ["light", "dark"] as const) {
  test.describe(`github ${colorScheme}`, () => {
    test.use({ colorScheme });

    test("code block tokens look like code, not chrome", async ({ page }) => {
      await page.goto("/view/code-tokens.md");
      // The fixture's colliding tokens: TOML keys and tables, YAML anchors, a regex anchor,
      // HTML tags, an Apache redirect status and a GDScript container type
      for (const cls of ["tag", "anchor", "status", "container"]) {
        expect(await page.locator(`pre code span.${cls}`).count(), cls).toBeGreaterThan(0);
      }
      expect(await styledTokens(page)).toEqual([]);
    });

    test("markdown source view tokens look like code", async ({ page }) => {
      await page.goto("/view/code-tokens.md");
      await page.locator('#view-toggle .view-btn[data-view="raw"]').click();
      await expect(page.locator("#source-view")).toBeVisible();
      expect(await tokenCount(page)).toBeGreaterThan(0);
      expect(await styledTokens(page)).toEqual([]);
    });

    test("code file view tokens look like code", async ({ page }) => {
      await page.goto("/view/code-tokens.toml");
      await expect(page.locator("#source-view")).toBeVisible();
      expect(await page.locator(".source-code span.tag").count()).toBeGreaterThan(0);
      expect(await styledTokens(page)).toEqual([]);
    });
  });
}

test.describe("diff", () => {
  const PORT = 3481;
  let proc: ChildProcess;

  test.beforeAll(async () => {
    const cwd = path.resolve(__dirname, "..");
    proc = spawn(
      "cargo",
      [
        "run", "--", "--no-open", "--keep-alive", "--port", String(PORT),
        "--diff", "fixtures/code-tokens-diff/old.md", "fixtures/code-tokens-diff/new.md",
      ],
      { cwd, stdio: "pipe", env: birtaEnv() }
    );
    for (let i = 0; i < 240; i++) {
      try {
        if ((await fetch(`http://127.0.0.1:${PORT}/health`)).ok) return;
      } catch {
        // not ready yet
      }
      await new Promise((r) => setTimeout(r, 500));
    }
    throw new Error("birta did not start");
  });

  test.afterAll(() => {
    proc?.kill("SIGTERM");
  });

  for (const colorScheme of ["light", "dark"] as const) {
    test(`diff tokens look like code (${colorScheme})`, async ({ page }) => {
      await page.emulateMedia({ colorScheme });
      await page.goto(`http://127.0.0.1:${PORT}/`);
      await expect(page.locator(".birta-diff").first()).toBeVisible();
      // Inline HTML in the markdown source carries `entity name tag html`
      expect(await page.locator(".diff-text span.tag").count()).toBeGreaterThan(0);
      expect(await styledTokens(page)).toEqual([]);
    });
  }
});
