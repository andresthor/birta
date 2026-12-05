<p align="center">
  <img src="assets/readme/birta-logo.png" width="120" alt="birta logo"/>
</p>

<h3 align="center">
  birta
</h3>

<p align="center">
  <em>from the Icelandic word for brighten and publish</em>
</p>

<p align="center">
  <sub>Live-reloading preview in your browser with GitHub-style rendering</sub>
</p>

<p align="center">
  <a href="https://crates.io/crates/birta">
    <img src="https://img.shields.io/crates/v/birta?style=for-the-badge&colorA=363a4f&colorB=a3d5d4" alt="crates.io"/>
  </a>
  &nbsp;
  <a href="https://github.com/hugvit/homebrew-tap">
    <img src="https://img.shields.io/badge/homebrew-tap-ffdd98?style=for-the-badge&colorA=363a4f" alt="Homebrew"/>
  </a>
  &nbsp;
  <a href="https://github.com/hugvit/birta/blob/main/LICENSE">
    <img src="https://img.shields.io/github/license/hugvit/birta?style=for-the-badge&colorA=363a4f&colorB=c4d9a7" alt="License"/>
  </a>
</p>

<!-- TODO: Add hero screenshot
<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="https://raw.githubusercontent.com/hugvit/birta/main/assets/readme/screenshot-dark.png"/>
    <source media="(prefers-color-scheme: light)" srcset="https://raw.githubusercontent.com/hugvit/birta/main/assets/readme/screenshot-light.png"/>
    <img src="https://raw.githubusercontent.com/hugvit/birta/main/assets/readme/screenshot-light.png" width="700" alt="birta preview"/>
  </picture>
</p>
-->

&nbsp;

## Features

- **GitHub-style rendering** — full GFM compliance via comrak, including tables, task lists, footnotes, alerts, and math
- **Live reload** — file changes push to the browser instantly over WebSocket
- **Raw mode** — toggle between rendered preview and syntax-highlighted source with line numbers
- **Live diff** — `birta --diff old.md new.md` shows a highlighted source diff, side by side or unified, and updates as either file changes; either side can be a git revision (`HEAD~1:notes.md`), and two folders get one page of changed files
- **11 bundled themes** — github, catppuccin, dracula, gruvbox, nord, rose-pine, tokyo-night, and more, with runtime hot-swap
- **Syntax highlighting** — server-side via syntect with bat's syntax set (TOML, TypeScript, Dockerfile, Nix and more), in code blocks and code views alike, with per-theme tmTheme support
- **Reading mode** — distraction-free viewing with scroll progress indicator
- **Single binary** — no runtime dependencies, no Node.js, no Python
- **Directory navigation** — relative markdown links are clickable, letting you browse across files in a project
- **Text files as code** — a link to `LICENSE`, `Cargo.toml` or a script opens as a GitHub-style code view with line numbers; binary files download
- **Static export** — render a self-contained, portable HTML bundle of a file and everything it links to, with assets copied in — no server required
- **Interactive checkboxes** — click task list items in the browser to toggle them in the source file (off with `--read-only`)
- **Obsidian syntax** — `![[image.png]]` embeds (with `|300` sizing) render as images; `#tags` render as tags with `--tags`
- **Stdin support** — pipe markdown from any source: `cat notes.md | birta -`

&nbsp;

## Quick Start

```bash
cargo install birta
birta README.md
```

Your browser opens with a live preview. Edit the file — the browser updates automatically.

&nbsp;

## Installation

<details open>
<summary>Cargo</summary>

```bash
cargo install birta
```

</details>

<details>
<summary>Homebrew</summary>

```bash
brew install hugvit/tap/birta
```

</details>

<details>
<summary>From source</summary>

```bash
git clone https://github.com/hugvit/birta.git
cd birta
cargo install --path .
```

</details>

&nbsp;

## Usage

Preview a file with the default theme (github):

```bash
birta README.md
```

Use a specific theme in light mode:

```bash
birta --theme catppuccin --light README.md
```

View the raw markdown source with syntax highlighting:

```bash
birta --raw README.md
```

Distraction-free reading:

```bash
birta --reading-mode --no-header README.md
```

Open any text file as code: line numbers, syntax highlighting by name or `#!` line, and a Raw button, as on GitHub:

```bash
birta Cargo.toml
birta LICENSE
```

The same view opens when a page links to a file that isn't markdown. birta treats a file as text when its first 8 KiB are UTF-8 with no NUL byte, and never runs it: HTML and SVG show as source. Files up to 256 KiB are highlighted, and larger ones up to 5 MiB and 100,000 lines show as plain text. Bigger or binary files download, and images open as images. Markdown keeps the same bounds: its raw view is plain above 256 KiB, and a markdown file over 5 MiB or 100,000 lines downloads rather than renders. A text file reloads live while a tab shows it, like a markdown page.

Preview from stdin:

```bash
cat notes.md | birta -
```

Export a self-contained static bundle (crawls relative `.md` links, copies assets):

```bash
birta --static README.md                 # writes a temp birta-README/ folder and opens it
birta --static --out ./site README.md    # writes the bundle to ./site
```

The bundle mirrors your source tree as `.html` files with relative links, so it works offline and can be zipped or moved. A linked text file becomes a code page beside it (`LICENSE` as `LICENSE.html`, `app.toml` as `app.toml.html`), and a text file can be the entry too. Links inside a text file are not followed. A text file and a markdown file that would land on the same page, such as `LICENSE` and `LICENSE.md`, stop the export with a collision error. An embedded SVG up to 1 MiB is inlined into its page as an image, and a link to one shows its source. Only inert files are copied into the bundle: images, fonts, audio, video, PDFs, office documents and archives, and only when their first bytes are binary. A browser could run script in anything else opened on its own (`.html`, `.svg`, `.xml`, extensionless files, or a text file behind an image's extension), so those are left out with a warning. Re-exporting an older bundle changes some URLs: a text entry is now `notes.txt.html`, not `notes.html`, and linked text files are pages rather than raw copies; export into an empty folder to drop the old files.

Diff two files, live: the view updates when either file changes:

```bash
birta --diff old.md new.md
birta --diff-layout unified --diff old.md new.md   # auto (default), unified or split
```

`auto` shows the diff side by side when the window is wide enough and unified when it's narrow. Put other flags before `--diff`, since it takes the next one or two arguments as its files.

Either side can be a file at a git revision, written `REV:PATH` with the path relative to the current directory. A file that exists on disk wins, so names with a colon still work. Only working files reload live; a revision side is fixed.

```bash
birta --diff notes.md                         # uncommitted changes: HEAD:notes.md against notes.md
birta --diff HEAD~1:notes.md notes.md         # what the last commit changed, plus any uncommitted edits
birta --diff HEAD~1:notes.md HEAD:notes.md    # exactly what the last commit changed
birta --diff main:docs/guide.md docs/guide.md # against another branch
```

For an agent showing someone what it just committed, the `HEAD~1` form is the one to use: once the file is committed, `birta --diff notes.md` finds nothing to show and says so. It also stays live, so further edits show up as they land:

```bash
git commit -am "Rewrite the setup section" && birta --diff HEAD~1:README.md README.md
```

Use birta as a `git difftool` for markdown:

```bash
git difftool -x 'birta --diff' -y -- README.md
```

Or set it up once in `~/.gitconfig` and run `git difftool -t birta -y -- '*.md'`:

```ini
[difftool "birta"]
    cmd = birta --diff "$LOCAL" "$REMOTE"
```

Git opens one file at a time: birta exits a few seconds after you close its tab, and then the next file opens. To see every changed file on one page, add `-d` (`git difftool -d -t birta`): git then passes two temporary folders, and keeps them until birta exits.

**Folders.** Give `--diff` two folders to get one page shaped like GitHub's "Files changed": a summary bar with Expand all and Collapse all, a list of changed files, and one collapsible card per file. A card you collapse stays collapsed when the page reloads.

```bash
birta --diff old/ new/
birta --diff /dev/null docs/   # an empty side: every file shows as added
birta --diff docs              # uncommitted changes in a folder: HEAD:docs against docs
birta --diff HEAD~1:docs docs  # what the last commit changed in a folder, plus any uncommitted edits
birta --diff HEAD~1:docs HEAD:docs
```

A folder at a git revision (`REV:DIR`) is read once and never reloads; the folder on disk does. On disk, `.gitignore` applies, so with `birta --diff docs` an untracked file shows as added, an ignored one is left out, and a tracked file that is now ignored is still compared. The revision side follows the same rules: markdown only, hidden files and folders skipped, the same limits. Symlinks and submodules in it are left out. Its files are read with git's checkout conversions, so a CRLF checkout shows no line-ending changes.

- Only markdown is compared: `.md` and `.markdown`, in any case. Other files are counted in one note, not listed.
- Hidden files and folders below the roots (`.git`, `.obsidian`, `.github`) are skipped, and so are secret-shaped names (see [What birta serves](#usage)). Inside a git repo, `.gitignore` applies.
- Symlinked folders are not followed. A symlinked markdown file is read only when it links to a markdown file, which may be outside the folder, as on `git difftool -d`'s working-tree side. A link to any other file shows as unreadable.
- A file that is hidden or ignored on one side only is still compared, so it does not show as added or removed.
- Renames are not detected: a moved file shows as removed and added.
- Both sides must be folders, or both files. `/dev/null` opposite a folder is an empty folder.
- The page reloads live: a file added, removed or edited on either side updates its card, and the rest stay as they are. Edits behind `git difftool -d`'s symlinks count too. If a folder is deleted, the page keeps the last comparison and says so, and goes live again once the folder is back.

| Limit | Value | Over the limit |
|---|---|---|
| Markdown files per side | 10,000 | birta stops with an error; compare a subfolder |
| Size per file | 256 KiB | The card says the diff is not shown |
| Changed files with a rendered diff | 200 | Later cards show only their counts and a note |
| Diff HTML on the page | 24 MiB | The same as above |
| Changed lines in one file | 1,000 | The card starts collapsed |

Binary files, files that are not UTF-8 and files birta cannot read get a card with a note instead of a diff. Large folders render in the background: the page opens at once and fills in as each diff is ready.

Keep birta running when no tab is open, for example to read from a phone that drops the connection when it sleeps:

```bash
birta --keep-alive --port 8080 notes.md
```

birta then stops only on Ctrl-C or SIGTERM. An open page reconnects by itself and shows any changes it missed. birta listens on `127.0.0.1` only, so put a proxy such as Tailscale Serve in front of it to reach it from another device. The proxy must pass the original `Host` header through: birta refuses live updates to a page whose origin doesn't match it.

birta answers only requests addressed to an IP address, `localhost` (or a `*.localhost` name) or a Tailscale name (`*.ts.net`). This stops a web page from reaching it by pointing its own domain at `127.0.0.1` (DNS rebinding). `*.ts.net` is trusted because only Tailscale publishes those names, at its own addresses; that also trusts the admins of any tailnet this machine is in, so pin yours with `--allow-host .tailXXXX.ts.net` to narrow it. Behind a proxy with another name, allow that name; a leading dot allows every name below it:

```bash
birta --allow-host notes.example.org --keep-alive notes.md
birta --allow-host .example.org --keep-alive notes.md
```

`--allow-host` is a flag only, with no config key, so each extra name is chosen for one run.

Serve files that readers must not change:

```bash
birta --read-only --keep-alive notes.md
```

Checkboxes then show but can't be clicked, and birta refuses toggle requests, its only way of writing to a file. Readers still share the display: a theme or light/dark change, or an editor's scroll, reaches every open tab. Set `read_only = true` in the config to make it the default.

**What birta serves.** birta serves the folder of the file you open, so its links and images work. It refuses (404) anything below that folder with a hidden name, such as `.github/` or `.gitignore`. The file you named is served even when it is hidden, and the folder itself may sit inside a hidden one: `birta .context/plan.md` works. To open hidden paths up, use `--allow-hidden`. It is a flag only, with no config key, so serving hidden files is always a choice made for one run:

```bash
birta --allow-hidden README.md   # README links to .github/workflows/ci.yml
```

Secret-shaped paths are refused even then, and birta won't start on one: `.env*`, `.git` (folder or file), `.git-credentials`, `.ssh`, `.gnupg`, `.aws`, `.docker`, `.kube`, `.config/gh`, `.netrc`, `.npmrc`, `.pypirc`, `.pgpass`, `.vault-token`, `.htpasswd`, `credentials` (`.json`, `.toml`), ssh keys (`id_*` with no extension or `.pub`), and `*.pem`, `*.key`, `*.p8`, `*.p12`, `*.pfx`, `*.ppk`, `*.jks`, `*.keystore`, `*.kdbx`. The same rules apply to `--static`, which neither follows nor copies refused paths, to live reload, and to checkbox toggles, which only write to markdown files birta serves.

No file shown through birta can run code. Script in a markdown file (`<script>`, `onerror=`, `javascript:` links) is blocked by a Content Security Policy that lets only birta's own scripts run. Files opened directly (an SVG under `/local/`) are sandboxed. Pages frame only `https:` content, so an `<iframe>` of an `http:` address or a local file stays empty.

List all available themes:

```bash
birta --list-themes
```

Run `birta --help` for the full flag reference.

&nbsp;

## Themes

<!-- TODO: Add theme screenshots in accordions
<details>
<summary>GitHub (default)</summary>
<img src="https://raw.githubusercontent.com/hugvit/birta/main/assets/readme/theme-github.png" alt="GitHub theme"/>
</details>

<details>
<summary>Catppuccin</summary>
<img src="https://raw.githubusercontent.com/hugvit/birta/main/assets/readme/theme-catppuccin.png" alt="Catppuccin theme"/>
</details>

<details>
<summary>Dracula</summary>
<img src="https://raw.githubusercontent.com/hugvit/birta/main/assets/readme/theme-dracula.png" alt="Dracula theme"/>
</details>
-->

Bundled: `github` `catppuccin` `dracula` `gruvbox` `monokai` `night-owl` `nord` `one-dark` `rose-pine` `synthwave-84` `tokyo-night`

Themes with both light and dark variants get a toggle in the header. Switch themes at runtime from the dropdown — no restart needed.

Custom themes go in `~/.config/birta/themes/` as TOML files. See the [bundled themes](https://github.com/hugvit/birta/tree/main/crates/birta-core/assets/themes) for the format.

&nbsp;

## Configuration

Persistent settings live in `~/.config/birta/config.toml`:

```toml
port = 3000
front_matter = false       # show YAML front matter as plain markdown
embeds = false             # leave ![[image]] embeds as text (--no-embeds)
tags = true                # render #tags as tags (--tags)
read_only = true           # never write to served files (--read-only)

[theme]
name = "catppuccin"

[font]
body = "Georgia, serif"
mono = "JetBrains Mono, monospace"

[keybindings]
toggle_reading = "r"       # reading mode
toggle_dark = "d"          # light/dark toggle
toggle_raw = "u"           # preview/raw toggle
focus_theme = "t"          # open theme picker
```

All settings can be overridden with CLI flags. Keybindings support modifiers: `--bind toggle_raw=Alt+u`. Run `birta --help` for the complete list.

&nbsp;

## Neovim

The Neovim plugin lives in a separate repo: [birta.nvim](https://github.com/hugvit/birta.nvim)

```lua
-- lazy.nvim
{
  "hugvit/birta.nvim",
  cmd = { "Birta" },
  opts = {
    theme = "catppuccin",
  },
}
```

Most flags can be accessed through the plugin's config.
&nbsp;

## License

[MIT](LICENSE)

Release archives include [THIRD-PARTY-LICENSES](THIRD-PARTY-LICENSES) for the crates compiled into birta. After changing dependencies, regenerate it with [cargo-about](https://github.com/EmbarkStudios/cargo-about):

```sh
cargo about generate --locked --fail about.hbs -o THIRD-PARTY-LICENSES
```
