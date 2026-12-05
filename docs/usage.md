# Usage

Run `birta --help` for the full flag reference. Diffs have their own page: [diff.md](diff.md). What birta serves and refuses is in [security.md](security.md).

## Viewing

- **Raw mode:** toggle between rendered preview and syntax-highlighted source with line numbers.
- **Reading mode:** distraction-free viewing with scroll progress indicator.
- **Directory navigation:** relative markdown links are clickable, letting you browse across files in a project.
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

## Text files as code

A link to `LICENSE`, `Cargo.toml` or a script opens as a GitHub-style code view with line numbers; binary files download.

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

Render a self-contained, portable HTML bundle of a file and everything it links to, with assets copied in — no server required. It crawls relative `.md` links and copies assets:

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
