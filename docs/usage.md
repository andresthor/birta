# Usage

Run `birta --help` for the full flag reference. Diffs have their own page: [diff.md](diff.md), and so do annotations: [annotations.md](annotations.md). What birta serves and refuses is in [security.md](security.md).

## Viewing

- **Raw mode:** toggle between rendered preview and syntax-highlighted source with line numbers.
- **Reading mode:** distraction-free viewing with scroll progress indicator.
- **Directory navigation:** relative markdown links are clickable, letting you browse across files in a project.
- **Heading links:** as on GitHub, a heading's id carries `user-content-` (`## Setup` is `user-content-setup`), and so does every `id` and `name` in a note's raw HTML. Links to `#setup`, from the note, another page or the address bar, still land on the heading.
- **Syntax highlighting:** server-side via syntect with bat's syntax set (TOML, TypeScript, Dockerfile, Nix and more), in code blocks and code views alike, with per-theme tmTheme support.
- **Obsidian syntax:** `![[image.png]]` embeds (with `|300` sizing) render as images; `#tags` render as tags with `--tags`.

View the raw markdown source with syntax highlighting:

```bash
birta --raw README.md
```

Distraction-free reading:

```bash
birta --reading-mode --no-header README.md
```

## Editing in the browser

The pencil button in raw view, or `e` in either view, opens the markdown file in an editor, as GitHub's "Edit file" does: CodeMirror, with line numbers, wrapped lines and markdown highlighting in the theme's colours. Ctrl+S (⌘S on a Mac) saves and keeps editing; **Save** saves and closes. Esc or **Cancel changes** closes, and asks first when there are unsaved changes, as does leaving the page. The editor types only what you type: Enter adds a bare line break, with no indentation, list markers or closing brackets of its own.

### Vim keys

Set `editor_vim = true` in the config for vim keys in the editor; it has no flag. Esc in the text is then vim's own and never closes the editor. `:w` saves, `:wq` and `:x` save and close, and `:q` closes; `:q` and `:q!` both ask first when there are unsaved changes. Ctrl+S, **Save** and **Close** work as without vim. As in vim, `o` and `O` start the new line with the current line's indentation. A status line under the text shows the mode.

Vim stays off on a touch screen (a coarse pointer), whose keyboard has no Esc.

A save names the version of the file it started from. If the file changed on disk in the meantime, birta saves nothing and shows a bar: **Reload** takes the file as it is now and drops your changes, **Overwrite** saves your text over it, and **Copy mine** puts your text on the clipboard. While you have unsaved changes the page doesn't follow live updates or an editor's scroll; with none, the editor follows the file on disk.

A save keeps the file's line endings and byte order mark. birta asks before saving an empty file over a non-empty one, and won't open a file that isn't UTF-8 or mixes line endings: the button says why, until the file is fixed. Annotations hide while the editor is open and re-anchor after a save.

The button shows only where birta takes edits: not under `--read-only`, for `--diff`, stdin or `--static`, and, unless the config sets `remote_edits = true`, only for a browser on birta's own machine ([security.md](security.md#edits)). Change the key with `--bind edit=KEY`.

## Editing over HTTP

A tool on the same machine can read and save the markdown files birta serves. `GET /api/source/PATH` answers `{"text", "rev"}`, where `rev` is the blake3 hash of the file's bytes. `PUT` the same URL with `Content-Type: application/json` and `{"text", "base_rev"}`:

| Answer | When |
|---|---|
| `200 {"rev", "unchanged"}` | saved; `unchanged` when the text matched the file and nothing was written |
| `409 {"text", "rev"}` | the file changed on disk since `base_rev`; the body holds what is there now |
| `403` | edits are off, the client isn't on loopback, or the file is read-only to birta |
| `400` | the body isn't a save: `text` and `base_rev` are missing |
| `404` | not a markdown file birta serves |
| `410` | the file is gone |
| `413` | the body is over 10 MiB, or the saved file would be over 5 MiB or 100,000 lines |
| `415` | the body isn't `application/json` |
| `422` | the file isn't UTF-8 or isn't a regular file, the file or text mixes line endings, or the text is empty |
| `500` | the file couldn't be read or written; birta's log says why |

Every refusal carries `{"error", "code"}`, where `code` names the case (`changed`, `edits_off`, `remote`, `empty` and so on). Saving an empty text over a non-empty file needs `"allow_empty": true`. A save keeps a CRLF file's line endings and a byte order mark whether the text has them or not; a CRLF text saved over an LF file makes it CRLF.

Edits are off under `--read-only`, for `--diff`, stdin and `--static`, and are taken only from loopback unless the config sets `remote_edits = true`. See [security.md](security.md#edits).

## Text files as code

Open any text file as code: line numbers, syntax highlighting by name or `#!` line, and a Raw button, as on GitHub:

```bash
birta Cargo.toml
birta LICENSE
```

The same view opens when a page links to a file that isn't markdown. birta treats a file as text when its first 8 KiB are UTF-8 with no NUL byte, and never runs it: HTML and SVG show as source. Files up to 256 KiB are highlighted, and larger ones up to 5 MiB and 100,000 lines show as plain text. Bigger or binary files download, and images open as images. Markdown keeps the same bounds: its raw view is plain above 256 KiB, and a markdown file over 5 MiB or 100,000 lines downloads rather than renders. A text file reloads live while a tab shows it, like a markdown page.

## Stdin

Pipe markdown from any source:

```bash
cat notes.md | birta -
```

## Static export

Render a self-contained, portable HTML bundle of a file and everything it links to — no server required. It crawls relative `.md` links and copies assets:

```bash
birta --static README.md                 # writes a temp birta-README/ folder and opens it
birta --static --out ./site README.md    # writes the bundle to ./site
```

The bundle mirrors your source tree as `.html` files with relative links, so it works offline and can be zipped or moved. A linked text file becomes a code page beside it (`LICENSE` as `LICENSE.html`, `app.toml` as `app.toml.html`), and a text file can be the entry too. Links inside a text file are not followed. A text file and a markdown file that would land on the same page, such as `LICENSE` and `LICENSE.md`, stop the export with a collision error. An embedded SVG up to 1 MiB is inlined into its page as an image, and a link to one shows its source.

Only inert files are copied into the bundle: images, fonts, audio, video, PDFs, office documents and archives, and only when their first bytes are binary. A browser could run script in anything else opened on its own (`.html`, `.svg`, `.xml`, extensionless files, or a text file behind an image's extension), so those are left out with a warning.

Re-exporting an older bundle changes some URLs: a text entry is now `notes.txt.html`, not `notes.html`, and linked text files are pages rather than raw copies; export into an empty folder to drop the old files.

## Keep birta running

Keep birta running when no tab is open, for example to read from a phone that drops the connection when it sleeps:

```bash
birta --keep-alive --port 8080 notes.md
```

birta then stops only on Ctrl-C or SIGTERM. An open page reconnects by itself and shows any changes it missed. To reach it from another device through a proxy, see [security.md](security.md#reaching-birta-from-another-device).
