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
        let new_file_hint =
            format!("; for a new file, compare with an empty one: birta --diff /dev/null {shown}");
        let text = read_revision("HEAD", path, &label, &new_file_hint)?;
        Ok(DiffSpec {
            old: DiffInput::Revision { label, text },
            new: DiffInput::Path(file.to_path_buf()),
            identical_note: Some(format!(
                "No differences: {shown} matches HEAD. To see what the last commit changed, \
                 run: birta --diff HEAD~1:{shown} {shown}"
            )),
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
    let drive = rev.len() == 1 && path.starts_with(['\\', '/']);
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
    let toplevel = git(&["rev-parse", "--show-toplevel"], label)?;
    if !toplevel.status.success() {
        bail!("cannot read {label}: not in a git repository");
    }
    let toplevel = PathBuf::from(String::from_utf8_lossy(&toplevel.stdout).trim_end());

    let tree = format!("{rev}^{{tree}}");
    let verify = git(
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            "--end-of-options",
            &tree,
        ],
        label,
    )?;
    if !verify.status.success() {
        bail!("cannot read {label}: unknown revision {rev}");
    }

    let object = format!("{rev}:{}", git_path(Path::new(path), &toplevel, label)?);
    let kind = git(&["cat-file", "-t", "--end-of-options", &object], label)?;
    match String::from_utf8_lossy(&kind.stdout).trim() {
        "blob" => {}
        "tree" => {
            bail!("cannot read {label}: {path} is a folder in {rev}, and --diff compares files")
        }
        _ if kind.status.success() => bail!("cannot read {label}: {path} is not a file in {rev}"),
        _ => bail!("cannot read {label}: {path} does not exist in {rev}{missing_hint}"),
    }

    let blob = git(&["cat-file", "blob", "--end-of-options", &object], label)?;
    if !blob.status.success() {
        let stderr = String::from_utf8_lossy(&blob.stderr);
        bail!("could not read {label}: {}", stderr.trim());
    }
    String::from_utf8(blob.stdout)
        .with_context(|| format!("could not read {label}: not valid UTF-8"))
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

fn git(args: &[&str], label: &str) -> anyhow::Result<Output> {
    Command::new("git").args(args).output().map_err(|e| {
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
        assert_eq!(split("C:\\notes.md"), None);
        assert!(split_revision(Path::new("HEAD:")).is_err());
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
