//! The sides of `birta --diff`: files or folders on disk, or files at a git revision (`REV:PATH`).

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
    /// A folder on disk. `prune` is a folder inside `root`, in `root`'s path
    /// form, that is the other side's root and is left out of this one.
    Folder {
        root: PathBuf,
        prune: Option<PathBuf>,
    },
    /// `/dev/null` opposite a folder: no files at all.
    EmptyFolder,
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
            [old, new] => {
                let (old, new) = pair(Parsed::new(old)?, Parsed::new(new)?)?;
                Ok(DiffSpec {
                    old,
                    new,
                    identical_note: None,
                })
            }
            _ => bail!("--diff takes one or two files"),
        }
    }

    fn against_head(file: &Path) -> anyhow::Result<Self> {
        let shown = file.display();
        if file.is_dir() {
            bail!(
                "--diff with one argument takes a file; to compare folders, name both: \
                 birta --diff OLD NEW"
            );
        }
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
        let text = match read_revision("HEAD", path, &label, &new_file_hint)? {
            Object::Blob(text) => text,
            Object::Tree => bail!("{}", mixed_kinds(&label, &shown.to_string())),
        };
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
        Parsed::new(arg)?.into_input()
    }

    pub(crate) fn is_folder(&self) -> bool {
        matches!(self, DiffInput::Folder { .. } | DiffInput::EmptyFolder)
    }

    /// The side as named on the command line.
    pub(crate) fn name(&self) -> String {
        match self {
            DiffInput::Revision { label, .. } => label.clone(),
            DiffInput::Path(path) | DiffInput::Folder { root: path, .. } => {
                path.display().to_string()
            }
            DiffInput::EmptyFolder => DEV_NULL.to_string(),
        }
    }
}

/// Column labels and page title for two sides: `X (old)`/`X (new)` titled `X`
/// when the names match, else the names themselves titled `old ↔ new`.
pub(crate) fn labels_and_title(old_name: String, new_name: String) -> ([String; 2], String) {
    if old_name == new_name {
        // As with `git difftool`, whose OLD is a temp copy of the same file
        let labels = [format!("{old_name} (old)"), format!("{new_name} (new)")];
        (labels, new_name)
    } else {
        let title = format!("{old_name} \u{2194} {new_name}");
        ([old_name, new_name], title)
    }
}

/// One side as typed, before the two sides are checked against each other.
enum Parsed {
    Input(DiffInput),
    /// A folder at a git revision: reported, never read.
    RevisionTree {
        label: String,
    },
}

impl Parsed {
    fn new(arg: &Path) -> anyhow::Result<Self> {
        if arg.is_dir() {
            return Ok(Parsed::Input(DiffInput::Folder {
                root: arg.to_path_buf(),
                prune: None,
            }));
        }
        if arg.exists() {
            return Ok(Parsed::Input(DiffInput::Path(arg.to_path_buf())));
        }
        match split_revision(arg)? {
            Some((rev, path)) => {
                let label = utf8(arg)?.to_string();
                match read_revision(rev, path, &label, "")? {
                    Object::Blob(text) => Ok(Parsed::Input(DiffInput::Revision { label, text })),
                    Object::Tree => Ok(Parsed::RevisionTree { label }),
                }
            }
            None => bail!("file not found: {}", arg.display()),
        }
    }

    fn is_folder(&self) -> bool {
        match self {
            Parsed::RevisionTree { .. } => true,
            Parsed::Input(input) => input.is_folder(),
        }
    }

    fn name(&self) -> String {
        match self {
            Parsed::RevisionTree { label } => label.clone(),
            Parsed::Input(input) => input.name(),
        }
    }

    fn into_input(self) -> anyhow::Result<DiffInput> {
        match self {
            Parsed::Input(input) => Ok(input),
            Parsed::RevisionTree { label } => {
                bail!(
                    "cannot read {label}: comparing folders at a git revision is not supported yet"
                )
            }
        }
    }
}

pub(crate) const DEV_NULL: &str = "/dev/null";

/// Check the two sides against each other: both files or both folders, with
/// `/dev/null` standing in for an empty folder and nested roots pruned.
fn pair(mut old: Parsed, mut new: Parsed) -> anyhow::Result<(DiffInput, DiffInput)> {
    let is_dev_null = |side: &Parsed| matches!(side, Parsed::Input(DiffInput::Path(p)) if p == Path::new(DEV_NULL));
    if old.is_folder() && is_dev_null(&new) {
        new = Parsed::Input(DiffInput::EmptyFolder);
    } else if new.is_folder() && is_dev_null(&old) {
        old = Parsed::Input(DiffInput::EmptyFolder);
    }
    match (old.is_folder(), new.is_folder()) {
        (true, false) => bail!("{}", mixed_kinds(&old.name(), &new.name())),
        (false, true) => bail!("{}", mixed_kinds(&new.name(), &old.name())),
        _ => {}
    }
    let (mut old, mut new) = (old.into_input()?, new.into_input()?);
    if let (
        DiffInput::Folder {
            root: old_root,
            prune: old_prune,
        },
        DiffInput::Folder {
            root: new_root,
            prune: new_prune,
        },
    ) = (&mut old, &mut new)
    {
        let canonical = |root: &Path| {
            root.canonicalize()
                .with_context(|| format!("could not read {}", root.display()))
        };
        let (old_canonical, new_canonical) = (canonical(old_root)?, canonical(new_root)?);
        if old_canonical == new_canonical {
            bail!(
                "both sides are the same folder: {}",
                old_canonical.display()
            );
        }
        if let Ok(inner) = new_canonical.strip_prefix(&old_canonical) {
            *old_prune = Some(old_root.join(inner));
        } else if let Ok(inner) = old_canonical.strip_prefix(&new_canonical) {
            *new_prune = Some(new_root.join(inner));
        }
    }
    Ok((old, new))
}

pub(crate) fn mixed_kinds(folder: &str, file: &str) -> String {
    format!(
        "--diff compares two files or two folders, not a folder and a file: \
         {folder} is a folder, {file} is a file"
    )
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

/// What `REV:PATH` names: a file's text, or a folder, which is not read.
enum Object {
    Blob(String),
    Tree,
}

/// Read `path` (relative to the current directory) as of `rev`. `missing_hint`
/// is appended to the error when the revision has no such file.
fn read_revision(rev: &str, path: &str, label: &str, missing_hint: &str) -> anyhow::Result<Object> {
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
        "tree" => return Ok(Object::Tree),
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
        .map(Object::Blob)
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

    fn from(old: &Path, new: &Path) -> anyhow::Result<DiffSpec> {
        DiffSpec::from_args(&[old.to_path_buf(), new.to_path_buf()])
    }

    fn folder(input: &DiffInput) -> (&Path, Option<&Path>) {
        match input {
            DiffInput::Folder { root, prune } => (root, prune.as_deref()),
            other => panic!("not a folder: {other:?}"),
        }
    }

    /// A temp dir holding folders `a`, `b` and `a/inner`, and a file `f.md`.
    fn tree() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("a/inner")).unwrap();
        std::fs::create_dir(dir.path().join("b")).unwrap();
        std::fs::write(dir.path().join("f.md"), "# F\n").unwrap();
        dir
    }

    #[test]
    fn a_directory_parses_as_a_folder() {
        let dir = tree();
        let a = dir.path().join("a");
        let parsed = DiffInput::parse(&a).unwrap();
        assert_eq!(folder(&parsed), (a.as_path(), None));
        let spec = from(&a, &dir.path().join("b")).unwrap();
        assert_eq!(folder(&spec.old), (a.as_path(), None));
        assert_eq!(folder(&spec.new).1, None);
        let file = DiffInput::parse(&dir.path().join("f.md")).unwrap();
        assert!(matches!(file, DiffInput::Path(_)));
    }

    #[test]
    fn a_folder_and_a_file_do_not_mix() {
        let dir = tree();
        let (a, f) = (dir.path().join("a"), dir.path().join("f.md"));
        let message = |old: &Path, new: &Path| from(old, new).unwrap_err().to_string();
        let expected = format!(
            "--diff compares two files or two folders, not a folder and a file: \
             {} is a folder, {} is a file",
            a.display(),
            f.display()
        );
        assert_eq!(message(&a, &f), expected);
        assert_eq!(message(&f, &a), expected);
    }

    #[test]
    fn dev_null_opposite_a_folder_is_an_empty_folder() {
        let dir = tree();
        let a = dir.path().join("a");
        let null = Path::new("/dev/null");
        let spec = from(null, &a).unwrap();
        assert!(matches!(spec.old, DiffInput::EmptyFolder));
        assert_eq!(folder(&spec.new), (a.as_path(), None));
        let spec = from(&a, null).unwrap();
        assert!(matches!(spec.new, DiffInput::EmptyFolder));
        let spec = from(null, &dir.path().join("f.md")).unwrap();
        assert!(matches!(spec.old, DiffInput::Path(_)));
    }

    #[test]
    fn the_same_folder_twice_is_an_error() {
        let dir = tree();
        let a = dir.path().join("a");
        let expected = format!(
            "both sides are the same folder: {}",
            a.canonicalize().unwrap().display()
        );
        assert_eq!(from(&a, &a).unwrap_err().to_string(), expected);
        assert_eq!(
            from(&a, &dir.path().join("b/../a/"))
                .unwrap_err()
                .to_string(),
            expected
        );
        #[cfg(unix)]
        {
            let link = dir.path().join("link");
            std::os::unix::fs::symlink(&a, &link).unwrap();
            assert_eq!(from(&link, &a).unwrap_err().to_string(), expected);
        }
    }

    #[test]
    fn a_nested_root_is_pruned_from_the_outer_side() {
        let dir = tree();
        let (a, inner) = (dir.path().join("a"), dir.path().join("a/inner"));
        let spec = from(&a, &inner).unwrap();
        assert_eq!(folder(&spec.old), (a.as_path(), Some(inner.as_path())));
        assert_eq!(folder(&spec.new), (inner.as_path(), None));
        let spec = from(&inner, &a).unwrap();
        assert_eq!(folder(&spec.old), (inner.as_path(), None));
        assert_eq!(folder(&spec.new), (a.as_path(), Some(inner.as_path())));
    }

    #[test]
    fn a_sibling_with_a_shared_prefix_is_not_nested() {
        let dir = tree();
        std::fs::create_dir(dir.path().join("ab")).unwrap();
        let spec = from(&dir.path().join("a"), &dir.path().join("ab")).unwrap();
        assert_eq!(folder(&spec.old).1, None);
        assert_eq!(folder(&spec.new).1, None);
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
