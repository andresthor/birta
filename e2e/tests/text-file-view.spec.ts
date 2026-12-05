import { test, expect } from "@playwright/test";

// Served by the default web server, whose folder is fixtures/
for (const file of ["hostile.html", "hostile.js"]) {
  test(`${file} shows as source and runs nothing`, async ({ page }) => {
    await page.goto(`/view/${file}`);
    await expect(page.locator("#source-view")).toBeVisible();
    await expect(page.locator("#source-view .source-code")).toContainText("window.PWNED");
    await expect(page.locator("#content")).toBeHidden();
    await expect(page.locator("#view-toggle")).toBeHidden();
    await expect(page.locator("#reading-toggle")).toBeHidden();
    await expect(page.locator("#raw-link")).toHaveAttribute("href", `/local/${file}`);
    await page.locator(".source-code a").first().click({ timeout: 1000 }).catch(() => {});
    await page.waitForTimeout(300);
    expect(await page.evaluate(() => (window as any).PWNED)).toBeUndefined();
  });
}

test("a text page does not leave the next markdown page in raw view", async ({ page }) => {
  await page.goto("/view/hostile.js");
  await expect(page.locator("#source-view")).toBeVisible();
  await page.goto("/view/test.md");
  await expect(page.locator("#content")).toBeVisible();
  await expect(page.locator("#source-view")).toBeHidden();
});

test("line anchors jump to a line", async ({ page }) => {
  await page.setViewportSize({ width: 1000, height: 600 });
  await page.goto("/view/long.txt#L150");
  await expect(page.locator("#L150")).toBeInViewport();
  await expect(page.locator("#L1")).not.toBeInViewport();
});

test("the raw file downloads rather than opening as a page", async ({ page }) => {
  const download = page.waitForEvent("download");
  await page.goto("/local/hostile.html").catch(() => {});
  expect((await download).suggestedFilename()).toBe("hostile.html");
});
