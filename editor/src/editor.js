/**
 * birta's editor: CodeMirror 6 with markdown highlighting and an optional vim keymap.
 *
 * The page loads this file only when the reader opens the editor, as a nonce'd script. It hands
 * its API back on its own script element (`document.currentScript.birtaEditor`), so nothing on
 * the page can stand in for it through a global name. Every change to the text comes from the
 * reader's keys or from the page's `setText`: no completion, closing brackets, list continuation
 * or link-on-paste inserts text of its own.
 */
import { Compartment, EditorSelection, EditorState } from "@codemirror/state";
import {
  drawSelection,
  EditorView,
  highlightSpecialChars,
  keymap,
  lineNumbers,
} from "@codemirror/view";
import { defaultKeymap, history, historyKeymap, insertNewline } from "@codemirror/commands";
import { HighlightStyle, Language, LanguageSupport, syntaxHighlighting } from "@codemirror/language";
import { markdownLanguage } from "@codemirror/lang-markdown";
import { styleTags, Tag, tags } from "@lezer/highlight";
import { Vim, vim } from "@replit/codemirror-vim";

const FENCE = /^(?:---|\.\.\.)\s*$/;

// A list's marker alone, as the raw view colours it; `tags.list` covers the whole item
const listMark = Tag.define();
// A heading's `#`s take the heading's colour, as on GitHub
const headingMark = Tag.define();

/** Front matter at the top of a file, so its closing `---` doesn't read as a heading underline. */
const frontMatter = {
  defineNodes: [{ name: "FrontMatter", block: true, style: tags.meta }],
  props: [styleTags({ ListMark: listMark, HeaderMark: headingMark })],
  parseBlock: [
    {
      name: "FrontMatter",
      before: "HorizontalRule",
      parse(cx, line) {
        if (cx.lineStart !== 0 || line.text.trimEnd() !== "---") return false;
        while (cx.nextLine()) {
          if (FENCE.test(line.text)) {
            cx.nextLine();
            break;
          }
        }
        cx.addElement(cx.elt("FrontMatter", 0, cx.prevLineEnd()));
        return true;
      },
    },
  ],
};

// Built from the language rather than `markdown()`, which brings HTML, CSS and JS parsers along
const language = new LanguageSupport(
  new Language(markdownLanguage.data, markdownLanguage.parser.configure(frontMatter), [], "markdown"),
);

// Classes only: the page's stylesheet colours them from the theme's variables
const highlight = HighlightStyle.define([
  { tag: [tags.heading, headingMark], class: "cm-md-heading" },
  { tag: tags.emphasis, class: "cm-md-emphasis" },
  { tag: tags.strong, class: "cm-md-strong" },
  { tag: tags.strikethrough, class: "cm-md-strike" },
  { tag: [tags.link, tags.url], class: "cm-md-link" },
  { tag: tags.monospace, class: "cm-md-code" },
  { tag: tags.quote, class: "cm-md-quote" },
  { tag: listMark, class: "cm-md-list" },
  { tag: [tags.processingInstruction, tags.meta, tags.contentSeparator], class: "cm-md-meta" },
]);

/** The hooks of the editor that is open; birta shows one at a time. */
let current = null;

// Ex commands are global to the vim keymap, so they reach the open editor through `current`
Vim.defineEx("write", "w", () => current && current.save(false));
Vim.defineEx("wq", "wq", () => current && current.save(true));
Vim.defineEx("xit", "x", () => current && current.save(true));
// `:q!` is `:q` with an argument, so it too asks before unsaved text goes
Vim.defineEx("quit", "q", () => current && current.close());

/**
 * Mounts an editor in `parent`.
 *
 * @param {object} opts
 * @param {HTMLElement} opts.parent
 * @param {string} opts.text The text to edit.
 * @param {boolean} opts.vim Whether keys go through the vim keymap.
 * @param {boolean} opts.dark Whether the page shows its dark variant.
 * @param {string} opts.label The editable area's accessible name.
 * @param {() => void} opts.onChange Runs after every change to the text.
 * @param {(close: boolean) => void} opts.save `:w`, or `:wq` and `:x` with `close`.
 * @param {() => void} opts.close `:q`, which asks first when the text is unsaved.
 */
function create(opts) {
  const theme = new Compartment();
  const hooks = { save: opts.save, close: opts.close };

  function extensions(dark) {
    return [
      // Vim goes first, so it sees keys before any other binding
      opts.vim ? vim({ status: true }) : [],
      lineNumbers(),
      highlightSpecialChars(),
      history(),
      drawSelection(),
      EditorState.allowMultipleSelections.of(opts.vim),
      EditorView.lineWrapping,
      language,
      syntaxHighlighting(highlight),
      theme.of(EditorView.darkTheme.of(dark)),
      // A plain newline, Shift and Mod too: indentation the reader didn't type would land in the file
      keymap.of([
        { key: "Enter", run: insertNewline, shift: insertNewline },
        { key: "Mod-Enter", run: insertNewline },
        ...historyKeymap,
        ...defaultKeymap,
      ]),
      EditorView.contentAttributes.of({
        "aria-label": opts.label,
        spellcheck: "false",
        autocorrect: "off",
        autocapitalize: "off",
      }),
      EditorView.updateListener.of((u) => {
        if (u.docChanged) opts.onChange();
      }),
    ];
  }

  let dark = opts.dark;
  const view = new EditorView({
    parent: opts.parent,
    state: EditorState.create({ doc: opts.text, extensions: extensions(dark) }),
  });
  current = hooks;

  return {
    /** The text with LF line breaks; the server puts the file's own back on save. */
    text: () => view.state.doc.toString(),
    /** Replaces the text with no undo history, so undo can't mix the old text into the new. */
    setText(text) {
      const head = view.state.selection.main.head;
      const state = EditorState.create({ doc: text, extensions: extensions(dark) });
      view.setState(state);
      const at = Math.min(head, state.doc.length);
      view.dispatch({ selection: EditorSelection.cursor(at) });
    },
    /** Puts the cursor at the start of 1-based `line` and scrolls it to the top. */
    goToLine(line) {
      const doc = view.state.doc;
      const pos = doc.line(Math.max(1, Math.min(line, doc.lines))).from;
      view.dispatch({
        selection: EditorSelection.cursor(pos),
        effects: EditorView.scrollIntoView(pos, { y: "start" }),
      });
    },
    setDark(next) {
      dark = next;
      view.dispatch({ effects: theme.reconfigure(EditorView.darkTheme.of(next)) });
    },
    focus: () => view.focus(),
    /** Whether `node` is inside the editor, its vim panel included. */
    contains: (node) => view.dom.contains(node),
    destroy() {
      if (current === hooks) current = null;
      view.destroy();
    },
  };
}

const script = document.currentScript;
/** The whole text of the editor that holds `node`, for tests: the page renders only lines in view. */
function textOf(node) {
  const view = EditorView.findFromDOM(node);
  return view ? view.state.doc.toString() : null;
}

if (script) script.birtaEditor = Object.freeze({ create, textOf });
