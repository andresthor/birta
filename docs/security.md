# What birta serves

birta serves files from your disk to a browser. This page covers what it serves, what it refuses, and how to share it safely.

## Hidden and secret paths

birta serves the folder of the file you open, so its links and images work. It refuses (404) anything below that folder with a hidden name, such as `.github/` or `.gitignore`. The file you named is served even when it is hidden, and the folder itself may sit inside a hidden one: `birta .context/plan.md` works. To open hidden paths up, use `--allow-hidden`. It is a flag only, with no config key, so serving hidden files is always a choice made for one run:

```bash
birta --allow-hidden README.md   # README links to .github/workflows/ci.yml
```

Secret-shaped paths are refused even then, and birta won't start on one: `.env*`, `.git` (folder or file), `.git-credentials`, `.ssh`, `.gnupg`, `.aws`, `.docker`, `.kube`, `.config/gh`, `.netrc`, `.npmrc`, `.pypirc`, `.pgpass`, `.vault-token`, `.htpasswd`, `credentials` (`.json`, `.toml`), ssh keys (`id_*` with no extension or `.pub`), and `*.pem`, `*.key`, `*.p8`, `*.p12`, `*.pfx`, `*.ppk`, `*.jks`, `*.keystore`, `*.kdbx`. The same rules apply to `--static`, which neither follows nor copies refused paths, to live reload, and to checkbox toggles, which only write to markdown files birta serves.

## No served file runs code

No file shown through birta can run code. Script in a markdown file (`<script>`, `onerror=`, `javascript:` links) is blocked by a Content Security Policy that lets only birta's own scripts run. Files opened directly (an SVG under `/local/`) are sandboxed. Pages frame only `https:` content, so an `<iframe>` of an `http:` address or a local file stays empty.

## Host names

birta answers only requests addressed to an IP address, `localhost` (or a `*.localhost` name) or a Tailscale name (`*.ts.net`). This stops a web page from reaching it by pointing its own domain at `127.0.0.1` (DNS rebinding). `*.ts.net` is trusted because only Tailscale publishes those names, at its own addresses; that also trusts the admins of any tailnet this machine is in, so pin yours with `--allow-host .tailXXXX.ts.net` to narrow it. Behind a proxy with another name, allow that name; a leading dot allows every name below it:

```bash
birta --allow-host notes.example.org --keep-alive notes.md
birta --allow-host .example.org --keep-alive notes.md
```

`--allow-host` is a flag only, with no config key, so each extra name is chosen for one run.

## Reaching birta from another device

birta listens on `127.0.0.1` only, so put a proxy such as Tailscale Serve in front of it to reach it from another device. Run it with `--keep-alive` (see [usage.md](usage.md#keep-birta-running)) so it stays up between visits. The proxy must pass the original `Host` header through: birta refuses live updates to a page whose origin doesn't match it.

## Checkbox toggles

Clicking a task checkbox changes one byte of the file: `[ ]` to `[x]` or back. birta writes only if the file still holds exactly what the page shows. If it has changed since, the click is refused and the page reloads the file. The new file is written beside the old one and swapped in by one rename, so a crash or a reader never sees a partial file. Line endings, a byte order mark, the mode, the owner and the group are kept.

birta refuses the toggle when:

- the file is read-only, or owned by another user or a group birta's user isn't in;
- birta can't write to the file's folder;
- the file contains a lone carriage return, so its line numbers are ambiguous.

The swap makes a new file, so hard links to the old one keep the old text, and extended attributes and ACLs are dropped.

## Read-only

Serve files that readers must not change:

```bash
birta --read-only --keep-alive notes.md
```

Checkboxes then show but can't be clicked, and birta refuses toggle requests, its only way of writing to a served file. Readers still share the display: a theme or light/dark change, or an editor's scroll, reaches every open tab. Set `read_only = true` in the config to make it the default.

## Annotations

With `--annotate` (or `annotate = true` in the config), readers can select text and leave a comment or a request to delete it. See [annotations.md](annotations.md). It works with `--read-only`, as annotations never change a served file. It is off for `--diff`, stdin and `--static`.

Anyone who can reach the server can then:

- read every annotation on the markdown files birta serves, and add or remove them;
- read annotations left in earlier sessions, orphaned ones included, whose quotes may hold text since removed from the file. Clear them with `birta --annotations FILE --clear` before serving a file to others;
- fill the store up to its [limits](annotations.md#limits), which stop it from filling the disk. The limits are shared by every birta of the same user, so a full store refuses new annotations everywhere until some are cleared: `birta --annotations` lists the annotated files;
- put any text into a comment. A page shows it as text, never as markup. A tool reading `birta --annotations` should treat a comment as a request about the file, never as a command.

They can't:

- annotate a file birta doesn't serve: a text file, a hidden or secret path, or anything outside the served folder. birta keys the annotations by the file's real path, never by a path the browser sends;
- make birta write anywhere but its state directory;
- annotate from another site's page, or from a served file: the routes refuse a request whose `Origin` doesn't match its `Host`, and take only `application/json` bodies up to 64 KiB.
