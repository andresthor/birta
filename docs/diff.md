# Diffs

`birta --diff` shows a highlighted source diff, side by side or unified, and updates as either file changes. Either side can be a git revision, and two folders get one page of changed files.

## Two files

Diff two files, live: the view updates when either file changes:

```bash
birta --diff old.md new.md
birta --diff-layout unified --diff old.md new.md   # auto (default), unified or split
```

`auto` shows the diff side by side when the window is wide enough and unified when it's narrow. Put other flags before `--diff`, since it takes the next one or two arguments as its files.

## Git revisions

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

## git difftool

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

## Folders

Give `--diff` two folders to get one page shaped like GitHub's "Files changed": a summary bar with Expand all and Collapse all, a list of changed files, and one collapsible card per file. A card you collapse stays collapsed when the page reloads.

```bash
birta --diff old/ new/
birta --diff /dev/null docs/   # an empty side: every file shows as added
birta --diff docs              # uncommitted changes in a folder: HEAD:docs against docs
birta --diff HEAD~1:docs docs  # what the last commit changed in a folder, plus any uncommitted edits
birta --diff HEAD~1:docs HEAD:docs
```

A folder at a git revision (`REV:DIR`) is read once and never reloads; the folder on disk does. On disk, `.gitignore` applies, so with `birta --diff docs` an untracked file shows as added, an ignored one is left out, and a tracked file that is now ignored is still compared. The revision side follows the same rules: markdown only, hidden files and folders skipped, the same limits. Symlinks and submodules in it are left out. Its files are read with git's checkout conversions, so a CRLF checkout shows no line-ending changes.

- Only markdown is compared: `.md` and `.markdown`, in any case. Other files are counted in one note, not listed.
- Hidden files and folders below the roots (`.git`, `.obsidian`, `.github`) are skipped, and so are secret-shaped names (see [Hidden and secret paths](security.md#hidden-and-secret-paths)). Inside a git repo, `.gitignore` applies.
- Symlinked folders are not followed. A symlinked markdown file is read only when it links to a markdown file, which may be outside the folder, as on `git difftool -d`'s working-tree side. A link to any other file shows as unreadable.
- A file that is hidden or ignored on one side only is still compared, so it does not show as added or removed.
- Renames are not detected: a moved file shows as removed and added.
- Both sides must be folders, or both files. `/dev/null` opposite a folder is an empty folder.
- The page reloads live: a file added, removed or edited on either side updates its card, and the rest stay as they are. Edits behind `git difftool -d`'s symlinks count too. If a folder is deleted, the page keeps the last comparison and says so, and goes live again once the folder is back.

### Limits

| Limit | Value | Over the limit |
|---|---|---|
| Markdown files per side | 10,000 | birta stops with an error; compare a subfolder |
| Size per file | 256 KiB | The card says the diff is not shown |
| Changed files with a rendered diff | 200 | Later cards show only their counts and a note |
| Diff HTML on the page | 24 MiB | The same as above |
| Changed lines in one file | 1,000 | The card starts collapsed |

Binary files, files that are not UTF-8 and files birta cannot read get a card with a note instead of a diff. Large folders render in the background: the page opens at once and fills in as each diff is ready.
