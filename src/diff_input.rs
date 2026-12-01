//! The sides of `birta --diff`: files on disk, or files at a git revision (`REV:PATH`).

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use anyhow::{Context, bail};

/// One side of a diff as given on the command line.
#[derive(Debug, Clone)]
pub enum DiffInput {
    /// A file, pipe or device on disk.
    Path(PathBuf),
    /// A file's text at a git revision, which never changes.
    Revision { label: String, text: String },
}

impl From<PathBuf> for DiffInput {
    fn from(path: PathBuf) -> Self {
        DiffInput::Path(path)
    }
}

/// The two sides to compare, and the note to show when they match.
#[derive(Debug, Clone)]
pub struct DiffSpec {
    pub old: DiffInput,
    pub new: DiffInput,
    /// Replaces the generic "No differences." note.
    pub identical_note: Option<String>,
}

impl DiffSpec {
    /// Resolve `--diff` arguments: `OLD NEW`, or a single `FILE` compared with `HEAD:FILE`.
    pub fn from_args(args: &[PathBuf]) -> anyhow::Result<Self> {
        match args {
            [file] => Self::against_head(file),
            [old, new] => Ok(DiffSpec {
                old: DiffInput::parse(old)?,
                new: DiffInput::parse(new)?,
                identical_note: None,
            }),
            _ => bail!("--diff takes one or two files"),
        }
    }

    fn against_head(file: &Path) -> anyhow::Result<Self> {
        let shown = file.display();
        if !file.exists() {
            if split_revision(file)?.is_some() {
                bail!(
                    "--diff with one argument compares a working file with HEAD; \
                     to compare a revision, name both sides: birta --diff {shown} <FILE>"
                );
            }
            bail!("file not found: {shown}");
        }
        let path = utf8(file)?;
        let label = format!("HEAD:{path}");
        let new_file_hint = format!(
            "; for a new file, compare with an empty one: birta --diff /dev/null {}",
            shell_quote(path)
        );
        let text = read_revision("HEAD", path, &label, &new_file_hint)?;
        let identical_note = if has_parent_commit(file) {
            format!(
                "No differences: {shown} matches HEAD. To see what the last commit changed, \
                 run: birta --diff {} {}",
                shell_quote(&format!("HEAD~1:{path}")),
                shell_quote(path)
            )
        } else {
            format!("No differences: {shown} matches HEAD, the repository's only commit.")
        };
        Ok(DiffSpec {
            old: DiffInput::Revision { label, text },
            new: DiffInput::Path(file.to_path_buf()),
            identical_note: Some(identical_note),
        })
    }
}

impl DiffInput {
    /// A path that exists on disk wins over `REV:PATH`, so file names with colons still work.
    pub fn parse(arg: &Path) -> anyhow::Result<Self> {
        if arg.exists() {
            return Ok(DiffInput::Path(arg.to_path_buf()));
        }
        match split_revision(arg)? {
            Some((rev, path)) => {
                let label = utf8(arg)?.to_string();
                let text = read_revision(rev, path, &label, "")?;
                Ok(DiffInput::Revision { label, text })
            }
            None => bail!("file not found: {}", arg.display()),
        }
    }
}

/// Split `REV:PATH`. `None` means `arg` is a plain path.
fn split_revision(arg: &Path) -> anyhow::Result<Option<(&str, &str)>> {
    let Some((rev, path)) = arg.to_str().and_then(|s| s.split_once(':')) else {
        return Ok(None);
    };
    // A Windows drive (`C:\notes.md`), or git's index form (`:notes.md`)
    let drive = cfg!(windows) && rev.len() == 1 && path.starts_with(['\\', '/']);
    if rev.is_empty() || drive {
        return Ok(None);
    }
    if path.is_empty() {
        bail!(
            "{} names no file: use REV:PATH, e.g. HEAD~1:notes.md",
            arg.display()
        );
    }
    Ok(Some((rev, path)))
}

fn utf8(path: &Path) -> anyhow::Result<&str> {
    path.to_str()
        .with_context(|| format!("{} is not valid UTF-8", path.display()))
}

/// Read `path` (relative to the current directory) as of `rev`. `missing_hint`
/// is appended to the error when the revision has no such file.
fn read_revision(rev: &str, path: &str, label: &str, missing_hint: &str) -> anyhow::Result<String> {
    let path_ref = Path::new(path);
    let dir = git_dir(path_ref);
    let toplevel = git(dir, &["rev-parse", "--show-toplevel"], label)?;
    if !toplevel.status.success() {
        bail!("cannot read {label}: no such file, and not in a git repository to read it from");
    }
    let toplevel = PathBuf::from(String::from_utf8_lossy(&toplevel.stdout).trim_end());

    // Checked here because `--end-of-options` needs a newer git than birta does
    let tree = format!("{rev}^{{tree}}");
    let known = !rev.starts_with('-')
        && git(dir, &["rev-parse", "--verify", "--quiet", &tree], label)?
            .status
            .success();
    if !known {
        bail!("cannot read {label}: no such file, and {rev} is not a known revision");
    }

    let object = format!("{rev}:{}", git_path(path_ref, &toplevel, label)?);
    let kind = git(dir, &["cat-file", "-t", &object], label)?;
    match String::from_utf8_lossy(&kind.stdout).trim() {
        "blob" => {}
        "tree" => {
            bail!("cannot read {label}: {path} is a folder in {rev}, and --diff compares files")
        }
        _ if kind.status.success() => bail!("cannot read {label}: {path} is not a file in {rev}"),
        _ => {
            let stderr = String::from_utf8_lossy(&kind.stderr);
            if stderr.contains("outside repository") {
                bail!("cannot read {label}: {path} is outside the repository");
            }
            bail!("cannot read {label}: {path} does not exist in {rev}{missing_hint}")
        }
    }

    // `--filters` applies checkout conversions (line endings, LFS), as on disk
    let blob = git(dir, &["cat-file", "--filters", &object], label)?;
    if !blob.status.success() {
        let stderr = String::from_utf8_lossy(&blob.stderr);
        bail!("could not read {label}: {}", stderr.trim());
    }
    String::from_utf8(blob.stdout)
        .with_context(|| format!("could not read {label}: not valid UTF-8"))
}

/// Where to run git: an absolute path's own folder, so its repository is found
/// wherever birta runs; otherwise the current directory.
fn git_dir(path: &Path) -> &Path {
    match path.parent() {
        Some(parent) if path.is_absolute() && parent.is_dir() => parent,
        _ => Path::new("."),
    }
}

fn has_parent_commit(file: &Path) -> bool {
    let dir = git_dir(file);
    let args = ["rev-parse", "--verify", "--quiet", "HEAD~1^{commit}"];
    git(dir, &args, "HEAD~1").is_ok_and(|out| out.status.success())
}

/// Quote `text` for a POSIX shell when it needs it.
fn shell_quote(text: &str) -> String {
    let plain = |c: char| c.is_ascii_alphanumeric() || "-_./~:@+=,".contains(c);
    if !text.is_empty() && text.chars().all(plain) {
        text.to_string()
    } else {
        format!("'{}'", text.replace('\'', "'\\''"))
    }
}

/// `path` in git's object syntax: `./`-relative to the current directory, or
/// relative to the repository root when it was given as an absolute path.
fn git_path(path: &Path, toplevel: &Path, label: &str) -> anyhow::Result<String> {
    if path.is_absolute() {
        let canonical = path.parent().and_then(|p| p.canonicalize().ok());
        let in_repo = path
            .strip_prefix(toplevel)
            .ok()
            .map(Path::to_path_buf)
            .or_else(|| {
                let dir = canonical?;
                let rel = dir.strip_prefix(toplevel).ok()?;
                Some(rel.join(path.file_name()?))
            });
        let Some(rel) = in_repo else {
            bail!(
                "cannot read {label}: the file is outside the repository at {}",
                toplevel.display()
            );
        };
        return Ok(slashes(&rel));
    }
    let relative = slashes(path);
    if relative.starts_with("./") || relative.starts_with("../") {
        Ok(relative)
    } else {
        Ok(format!("./{relative}"))
    }
}

fn slashes(path: &Path) -> String {
    let text = path.to_string_lossy();
    if cfg!(windows) {
        text.replace('\\', "/")
    } else {
        text.into_owned()
    }
}

fn git(dir: &Path, args: &[&str], label: &str) -> anyhow::Result<Output> {
    Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                anyhow::anyhow!("cannot read {label}: git is not installed or not on PATH")
            } else {
                anyhow::anyhow!("cannot read {label}: could not run git: {e}")
            }
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_revision_and_path() {
        fn split(s: &str) -> Option<(&str, &str)> {
            split_revision(Path::new(s)).unwrap()
        }
        assert_eq!(split("HEAD~1:notes.md"), Some(("HEAD~1", "notes.md")));
        assert_eq!(split("main:docs/a.md"), Some(("main", "docs/a.md")));
        assert_eq!(split("notes.md"), None);
        assert_eq!(split(":notes.md"), None);
        if cfg!(windows) {
            assert_eq!(split("C:\\notes.md"), None);
        } else {
            assert_eq!(split("v:/repo/notes.md"), Some(("v", "/repo/notes.md")));
        }
        assert!(split_revision(Path::new("HEAD:")).is_err());
    }

    #[test]
    fn quotes_only_what_needs_it() {
        assert_eq!(shell_quote("HEAD~1:docs/a.md"), "HEAD~1:docs/a.md");
        assert_eq!(shell_quote("my notes.md"), "'my notes.md'");
        assert_eq!(shell_quote("it's.md"), "'it'\\''s.md'");
    }

    #[test]
    fn relative_paths_are_dot_relative() {
        let top = Path::new("/repo");
        assert_eq!(git_path(Path::new("a.md"), top, "x").unwrap(), "./a.md");
        assert_eq!(git_path(Path::new("../a.md"), top, "x").unwrap(), "../a.md");
        assert_eq!(
            git_path(Path::new("/repo/d/a.md"), top, "x").unwrap(),
            "d/a.md"
        );
        assert!(git_path(Path::new("/elsewhere/a.md"), top, "x").is_err());
    }
}
