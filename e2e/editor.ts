import { Page } from "@playwright/test";

/** The editor's host, found by place so no element of a note can stand in for it. */
export const EDITOR = "main > #edit-view #edit-text";

/** Where the editor takes keys. */
export const EDITOR_INPUT = `${EDITOR} .cm-content`;

/** The editor's whole text with LF line breaks, or `null` with no editor open. */
export function docOf(page: Page): Promise<string | null> {
  return page.evaluate((sel) => {
    const content = document.querySelector(sel);
    const script = document.querySelector('head > script[src*="/assets/editor-"]') as
      | (HTMLScriptElement & { birtaEditor?: { textOf(node: Element): string | null } })
      | null;
    if (!content || !script?.birtaEditor) return null;
    return script.birtaEditor.textOf(content);
  }, EDITOR_INPUT);
}
