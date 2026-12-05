//! The sides of `birta --diff`: files or folders on disk, or at a git revision (`REV:PATH`).

use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use anyhow::{Context, bail};

use crate::diff_tree::{
    FNV_OFFSET, MAX_FILE_BYTES, MAX_FILES, RelPath, RevisionFile, Side, TreeFiles, classify,
    fnv1a_from, is_comparable, too_many_files,
};

/// One side of a diff as given on the command line.
#[derive(Debug, Clone)]
pub enum DiffInput {
    /// A file, pipe or device on disk.
    Path(PathBuf),
    /// A file's text at a git revision, which never changes.
    Revision { label: String, text: String },
    /// A folder's markdown files at a git revision, read once.
    RevisionFolder { label: String, tree: TreeFiles },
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
        let is_dir = file.is_dir();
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
        let new_hint = format!(
            "; for a new {}, compare with an empty one: birta --diff /dev/null {}",
            if is_dir { "folder" } else { "file" },
            shell_quote(path)
        );
        let object = resolve_object("HEAD", path, &label, &new_hint)?;
        let (old, new) = match (object.kind, is_dir) {
            (Kind::Blob, false) => (
                DiffInput::Revision {
                    text: read_blob(&object, &label)?,
                    label,
                },
                DiffInput::Path(file.to_path_buf()),
            ),
            (Kind::Tree, true) => (
                DiffInput::RevisionFolder {
                    tree: read_tree(&object, &label)?,
                    label,
                },
                DiffInput::Folder {
                    root: file.to_path_buf(),
                    prune: None,
                },
            ),
            (Kind::Tree, false) => bail!("{}", mixed_kinds(&label, &shown.to_string())),
            (Kind::Blob, true) => bail!("{}", mixed_kinds(&shown.to_string(), &label)),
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
            old,
            new,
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
        matches!(
            self,
            DiffInput::Folder { .. } | DiffInput::EmptyFolder | DiffInput::RevisionFolder { .. }
        )
    }

    /// The side as named on the command line.
    pub(crate) fn name(&self) -> String {
        match self {
            DiffInput::Revision { label, .. } | DiffInput::RevisionFolder { label, .. } => {
                label.clone()
            }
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
    /// A folder at a git revision, read only once the other side is known to be a folder too.
    RevisionTree {
        label: String,
        object: Object,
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
                let object = resolve_object(rev, path, &label, "")?;
                match object.kind {
                    Kind::Blob => Ok(Parsed::Input(DiffInput::Revision {
                        text: read_blob(&object, &label)?,
                        label,
                    })),
                    Kind::Tree => Ok(Parsed::RevisionTree { label, object }),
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
            Parsed::RevisionTree { label, .. } => label.clone(),
            Parsed::Input(input) => input.name(),
        }
    }

    fn into_input(self) -> anyhow::Result<DiffInput> {
        match self {
            Parsed::Input(input) => Ok(input),
            Parsed::RevisionTree { label, object } => Ok(DiffInput::RevisionFolder {
                tree: read_tree(&object, &label)?,
                label,
            }),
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

#[derive(Clone, Copy)]
enum Kind {
    Blob,
    Tree,
}

/// What `REV:PATH` names, and how to reach it with git.
struct Object {
    kind: Kind,
    /// `REV:PATH` as git takes it when run in `dir`.
    name: String,
    dir: PathBuf,
    toplevel: PathBuf,
    /// The path relative to the repository root, which attributes are matched against.
    repo_path: String,
}

/// Find what `path` (relative to the current directory) names as of `rev`.
/// `missing_hint` is appended to the error when the revision has no such path.
fn resolve_object(
    rev: &str,
    path: &str,
    label: &str,
    missing_hint: &str,
) -> anyhow::Result<Object> {
    let path_ref = Path::new(path);
    let dir = git_dir(path_ref);
    let top = git(
        dir,
        &["rev-parse", "--show-toplevel", "--show-prefix"],
        label,
    )?;
    if !top.status.success() {
        bail!("cannot read {label}: no such file, and not in a git repository to read it from");
    }
    let top = String::from_utf8_lossy(&top.stdout);
    let mut lines = top.lines();
    let toplevel = PathBuf::from(lines.next().unwrap_or_default());
    let prefix = lines.next().unwrap_or_default();

    // Checked here because `--end-of-options` needs a newer git than birta does
    let tree = format!("{rev}^{{tree}}");
    let known = !rev.starts_with('-')
        && git(dir, &["rev-parse", "--verify", "--quiet", &tree], label)?
            .status
            .success();
    if !known {
        bail!("cannot read {label}: no such file, and {rev} is not a known revision");
    }

    // git runs inside a folder on disk, so the folder names itself
    let in_dir = if path_ref.is_dir() {
        "./".to_string()
    } else {
        git_path(path_ref, &toplevel, label)?
    };
    let repo_path = if path_ref.is_absolute() && !path_ref.is_dir() {
        in_dir.clone()
    } else {
        join_lexically(prefix, &in_dir)
    };
    let name = format!("{rev}:{in_dir}");
    let kind = git(dir, &["cat-file", "-t", &name], label)?;
    let kind = match String::from_utf8_lossy(&kind.stdout).trim() {
        "blob" => Kind::Blob,
        "tree" => Kind::Tree,
        _ if kind.status.success() => bail!("cannot read {label}: {path} is not a file in {rev}"),
        _ => {
            let stderr = String::from_utf8_lossy(&kind.stderr);
            if stderr.contains("outside repository") {
                bail!("cannot read {label}: {path} is outside the repository");
            }
            bail!("cannot read {label}: {path} does not exist in {rev}{missing_hint}")
        }
    };
    Ok(Object {
        kind,
        name,
        dir: dir.to_path_buf(),
        toplevel,
        repo_path,
    })
}

/// The text of `file` at git revision `rev`.
pub fn text_at_revision(rev: &str, file: &Path) -> anyhow::Result<String> {
    let path = utf8(file)?;
    let label = format!("{rev}:{path}");
    let object = resolve_object(rev, path, &label, "")?;
    match object.kind {
        Kind::Blob => read_blob(&object, &label),
        Kind::Tree => bail!("cannot read {label}: it is a folder"),
    }
}

/// A file's text at a revision.
fn read_blob(object: &Object, label: &str) -> anyhow::Result<String> {
    // `--filters` applies checkout conversions (line endings, LFS), as on disk
    let blob = git(&object.dir, &["cat-file", "--filters", &object.name], label)?;
    if !blob.status.success() {
        let stderr = String::from_utf8_lossy(&blob.stderr);
        bail!("could not read {label}: {}", stderr.trim());
    }
    String::from_utf8(blob.stdout)
        .with_context(|| format!("could not read {label}: not valid UTF-8"))
}

/// The markdown files of a tree that a walk of the same folder on disk would list.
#[derive(Debug, Default)]
struct Listing {
    /// Each file with its blob id.
    files: Vec<(RelPath, String)>,
    other_files: usize,
}

/// Parses `git ls-tree -r -z`. Symlinks and submodules are left out, and so is
/// anything below a hidden folder, as a walk on disk skips them.
fn list_tree(out: &[u8]) -> Listing {
    let mut listing = Listing::default();
    for record in out.split(|&b| b == 0).filter(|r| !r.is_empty()) {
        let Some(tab) = record.iter().position(|&b| b == b'\t') else {
            continue;
        };
        let (head, path) = (&record[..tab], &record[tab + 1..]);
        let mut head = head.split(|&b| b == b' ');
        let (Some(mode), Some(kind), Some(id)) = (head.next(), head.next(), head.next()) else {
            continue;
        };
        if !matches!(mode, b"100644" | b"100755") || kind != b"blob" {
            continue;
        }
        // An entry name may hold slashes, so a part can be empty, as in an absolute path
        if path
            .split(|&b| b == b'/')
            .any(|part| part.is_empty() || part.starts_with(b"."))
        {
            continue;
        }
        let Some(rel) = RelPath::from_git(path) else {
            continue;
        };
        if is_comparable(rel.as_path()) {
            listing
                .files
                .push((rel, String::from_utf8_lossy(id).into_owned()));
        } else {
            listing.other_files += 1;
        }
    }
    listing
}

/// A folder's markdown files at a revision: one `ls-tree` and one `cat-file --batch`.
fn read_tree(object: &Object, label: &str) -> anyhow::Result<TreeFiles> {
    // `--full-tree`, or git lists only what lies below the current directory
    let args = ["ls-tree", "-r", "-z", "--full-tree", object.name.as_str()];
    let out = git(&object.dir, &args, label)?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        bail!("could not read {label}: {}", stderr.trim());
    }
    let listing = list_tree(&out.stdout);
    if listing.files.len() > MAX_FILES {
        return Err(too_many_files(label));
    }
    let mut tree = TreeFiles {
        other_files: listing.other_files,
        ..TreeFiles::default()
    };
    let marker = end_marker();
    let mut input = Vec::new();
    let mut sent = Vec::new();
    for (rel, id) in listing.files {
        let path = match object.repo_path.as_str() {
            "" => rel.as_path().to_path_buf(),
            dir => Path::new(dir).join(rel.as_path()),
        };
        let path = path.as_os_str().as_encoded_bytes();
        // The batch protocol is one line per file
        if path.contains(&b'\n') {
            let side = Side::Unreadable("its name holds a line break".to_string());
            let file = RevisionFile {
                side,
                len: 0,
                hash: 0,
            };
            tree.files.insert(rel, file);
            continue;
        }
        input.extend_from_slice(id.as_bytes());
        input.push(b' ');
        input.extend_from_slice(path);
        input.push(b'\n');
        input.extend_from_slice(format!("{marker} end\n").as_bytes());
        sent.push(rel);
    }
    if sent.is_empty() {
        return Ok(tree);
    }

    // `--filters` applies checkout conversions (line endings, LFS), as on disk
    let mut child = Command::new("git")
        .current_dir(&object.toplevel)
        .args(["cat-file", "--batch", "--filters"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| spawn_error(&e, label))?;
    let mut stdin = child.stdin.take().context("git has no stdin")?;
    // Written from its own thread, as git answers while it reads and a full pipe would stall both
    let writer = std::thread::spawn(move || stdin.write_all(&input));
    // Drained throughout, as filters write to it for every file and a full pipe stalls git
    let stderr = child.stderr.take().context("git has no stderr")?;
    let errors = std::thread::spawn(move || last_bytes(stderr, 4096));
    let stdout = child.stdout.take().context("git has no stdout")?;
    let read = read_batch(&mut BufReader::new(stdout), sent, &marker, &mut tree);
    let _ = writer.join();
    let status = child.wait();
    let stderr = errors.join().unwrap_or_default();
    if let Err(e) = read {
        let stderr = String::from_utf8_lossy(&stderr);
        let reason = if stderr.trim().is_empty() {
            format!("{e:#}")
        } else {
            stderr.trim().to_string()
        };
        bail!("could not read {label}: {reason}");
    }
    if !status.is_ok_and(|s| s.success()) {
        bail!("could not read {label}: git cat-file failed");
    }
    Ok(tree)
}

/// An object name no repository holds, asked for after each file to mark where it ends.
///
/// With `--filters`, git's header gives the size before conversion (CRLF, LFS), not
/// the size of the bytes that follow, so it cannot frame the answer.
fn end_marker() -> String {
    let seed = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let seed = format!("{seed}:{}:{:p}", std::process::id(), &seed);
    let a = fnv1a_from(FNV_OFFSET, seed.as_bytes());
    let b = fnv1a_from(a, b"birta");
    let c = fnv1a_from(b, b"end");
    format!("{a:016x}{b:016x}{:08x}", c >> 32)
}

/// Reads one `cat-file --batch` answer per file in `sent`, each followed by
/// `marker`'s "missing" line, keeping at most [`MAX_FILE_BYTES`] plus one of
/// each, as a read on disk does.
fn read_batch(
    out: &mut impl BufRead,
    sent: Vec<RelPath>,
    marker: &str,
    tree: &mut TreeFiles,
) -> anyhow::Result<()> {
    let end = format!("{marker} missing\n").into_bytes();
    // git ends a file's bytes with a newline of its own, just before the marker's line
    let ending = [b"\n".as_slice(), &end].concat();
    let mut line = Vec::new();
    for rel in sent {
        next_line(out, &mut line)?;
        let header = String::from_utf8_lossy(&line).trim_end().to_string();
        if header.ends_with(" missing") || header.split(' ').nth(1) != Some("blob") {
            let side = Side::Unreadable(format!("git answered: {header}"));
            let file = RevisionFile {
                side,
                len: 0,
                hash: 0,
            };
            tree.files.insert(rel, file);
            next_line(out, &mut line)?;
            if line != end {
                bail!("git cat-file answered out of order");
            }
            continue;
        }
        let bytes = take_until(out, &ending)?;
        let side = classify(bytes.kept, bytes.len);
        let (len, hash) = (bytes.len, bytes.hash);
        tree.files.insert(rel, RevisionFile { side, len, hash });
    }
    Ok(())
}

/// Takes the bytes before the first `ending` and consumes it, holding only what
/// [`Taken`] keeps, one read, and the tail that may begin `ending`.
fn take_until(out: &mut impl BufRead, ending: &[u8]) -> anyhow::Result<Taken> {
    let mut taken = Taken::default();
    let mut window = Vec::new();
    loop {
        let chunk = out.fill_buf()?;
        if chunk.is_empty() {
            bail!("git cat-file stopped early");
        }
        let chunk = &chunk[..chunk.len().min(64 * 1024)];
        let (carried, read) = (window.len(), chunk.len());
        window.extend_from_slice(chunk);
        if let Some(at) = window.windows(ending.len()).position(|w| w == ending) {
            taken.take(&window[..at]);
            out.consume(at + ending.len() - carried);
            return Ok(taken);
        }
        out.consume(read);
        let done = window.len() - (ending.len() - 1).min(window.len());
        taken.take(&window[..done]);
        window.drain(..done);
    }
}

/// A file's bytes as they stream past: their count and hash, and the first
/// [`MAX_FILE_BYTES`] plus one of them.
struct Taken {
    kept: Vec<u8>,
    len: u64,
    hash: u64,
}

impl Default for Taken {
    fn default() -> Self {
        Self {
            kept: Vec::new(),
            len: 0,
            hash: FNV_OFFSET,
        }
    }
}

impl Taken {
    fn take(&mut self, bytes: &[u8]) {
        let keep = usize::try_from(MAX_FILE_BYTES + 1).unwrap_or(usize::MAX);
        let room = keep.saturating_sub(self.kept.len()).min(bytes.len());
        self.kept.extend_from_slice(&bytes[..room]);
        self.len += bytes.len() as u64;
        self.hash = fnv1a_from(self.hash, bytes);
    }
}

/// The last `keep` bytes `pipe` gives before it closes.
fn last_bytes(mut pipe: impl Read, keep: usize) -> Vec<u8> {
    let mut tail = Vec::new();
    let mut buf = [0; 8192];
    loop {
        match pipe.read(&mut buf) {
            Ok(0) => return tail,
            Ok(n) => {
                tail.extend_from_slice(&buf[..n]);
                let over = tail.len().saturating_sub(keep);
                tail.drain(..over);
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => return tail,
        }
    }
}

fn next_line(out: &mut impl BufRead, line: &mut Vec<u8>) -> anyhow::Result<()> {
    line.clear();
    out.read_until(b'\n', line)?;
    if line.is_empty() {
        bail!("git cat-file stopped early");
    }
    Ok(())
}

/// Joins `path` to the folder `prefix` and resolves `.` and `..` by name, as git does.
fn join_lexically(prefix: &str, path: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for part in prefix.split('/').chain(path.split('/')) {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            part => parts.push(part),
        }
    }
    parts.join("/")
}

/// Where to run git: a folder itself, or an absolute path's own folder, so its
/// repository is found wherever birta runs; otherwise the current directory.
fn git_dir(path: &Path) -> &Path {
    if path.is_dir() {
        return path;
    }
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
        .map_err(|e| spawn_error(&e, label))
}

fn spawn_error(e: &std::io::Error, label: &str) -> anyhow::Error {
    if e.kind() == std::io::ErrorKind::NotFound {
        anyhow::anyhow!("cannot read {label}: git is not installed or not on PATH")
    } else {
        anyhow::anyhow!("cannot read {label}: could not run git: {e}")
    }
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

    /// Runs git in `dir` with no user or system config.
    fn git_in(dir: &Path, args: &[&str]) {
        let status = Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(["-c", "commit.gpgsign=false"])
            .args(args)
            .current_dir(dir)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?}");
    }

    fn names(tree: &TreeFiles) -> Vec<String> {
        tree.files.keys().map(RelPath::display).collect()
    }

    fn revision_folder(input: &DiffInput) -> &TreeFiles {
        match input {
            DiffInput::RevisionFolder { tree, .. } => tree,
            other => panic!("not a revision folder: {other:?}"),
        }
    }

    #[test]
    fn ls_tree_records_keep_only_markdown_blobs() {
        let id = "0123456789abcdef0123456789abcdef01234567";
        let records = [
            format!("100644 blob {id}\tmy notes.md"),
            format!("100755 blob {id}\tsub/\u{fc}ber \u{1f600}.markdown"),
            format!("120000 blob {id}\tlink.md"),
            format!("160000 commit {id}\tvendor.md"),
            format!("100644 blob {id}\t.obsidian/app.md"),
            format!("100644 blob {id}\tsub/.hidden.md"),
            format!("100644 blob {id}\timage.png"),
            format!("100644 blob {id}\tREADME.MD"),
        ];
        let listing = list_tree(records.join("\0").as_bytes());
        let files: Vec<String> = listing.files.iter().map(|(rel, _)| rel.display()).collect();
        assert_eq!(
            files,
            [
                "my notes.md",
                "sub/\u{fc}ber \u{1f600}.markdown",
                "README.MD"
            ]
        );
        assert!(listing.files.iter().all(|(_, blob)| blob == id));
        assert_eq!(listing.other_files, 1);
    }

    #[test]
    fn ls_tree_records_with_odd_parts_are_left_out() {
        let id = "0123456789abcdef0123456789abcdef01234567";
        let records = [
            "/tmp/elsewhere/outside.md",
            "sub//a.md",
            "sub/../a.md",
            "../a.md",
            "sub/a.md",
        ]
        .map(|path| format!("100644 blob {id}\t{path}"));
        let listing = list_tree(records.join("\0").as_bytes());
        let files: Vec<String> = listing.files.iter().map(|(rel, _)| rel.display()).collect();
        assert_eq!(files, ["sub/a.md"]);
        assert_eq!(listing.other_files, 0);
    }

    /// Counts the heap bytes this thread holds, to bound what a read keeps.
    struct Counting;

    thread_local! {
        static HELD: std::cell::Cell<(isize, isize)> = const { std::cell::Cell::new((0, 0)) };
    }

    fn held(change: isize) {
        let _ = HELD.try_with(|held| {
            let (now, peak) = held.get();
            held.set((now + change, peak.max(now + change)));
        });
    }

    // SAFETY: every call goes straight to the system allocator; only the count is added
    unsafe impl std::alloc::GlobalAlloc for Counting {
        unsafe fn alloc(&self, layout: std::alloc::Layout) -> *mut u8 {
            held(layout.size().cast_signed());
            unsafe { std::alloc::System.alloc(layout) }
        }

        unsafe fn dealloc(&self, ptr: *mut u8, layout: std::alloc::Layout) {
            held(-layout.size().cast_signed());
            unsafe { std::alloc::System.dealloc(ptr, layout) }
        }

        unsafe fn realloc(&self, ptr: *mut u8, layout: std::alloc::Layout, size: usize) -> *mut u8 {
            held(size.cast_signed() - layout.size().cast_signed());
            unsafe { std::alloc::System.realloc(ptr, layout, size) }
        }
    }

    #[global_allocator]
    static COUNTING: Counting = Counting;

    #[test]
    fn a_long_line_is_read_in_pieces() {
        let id = "0123456789abcdef0123456789abcdef01234567";
        let marker = format!("{id}ff");
        let size = 4 * 1024 * 1024;
        let stream = format!("{id} blob {size}\n{}\n{marker} missing\n", "x".repeat(size));
        let rel = RelPath::from_git(b"long.md").unwrap();
        let mut tree = TreeFiles::default();
        let mut out = BufReader::new(stream.as_bytes());

        let start = HELD.with(|held| {
            let (now, _) = held.get();
            held.set((now, now));
            now
        });
        read_batch(&mut out, vec![rel.clone()], &marker, &mut tree).unwrap();
        let peak = HELD.with(|held| held.get().1) - start;

        let file = &tree.files[&rel];
        assert_eq!(file.side, Side::TooLarge(size as u64));
        assert_eq!(file.len, size as u64);
        assert!(peak < 1024 * 1024, "held {peak} bytes at once");
    }

    #[test]
    fn paths_join_by_name() {
        assert_eq!(join_lexically("", "./"), "");
        assert_eq!(join_lexically("docs/", "./"), "docs");
        assert_eq!(join_lexically("docs/sub/", "../a.md"), "docs/a.md");
        assert_eq!(join_lexically("docs/", "./notes/./x.md"), "docs/notes/x.md");
    }

    #[test]
    fn batch_answers_are_framed_by_the_marker_not_the_size() {
        let id = "0123456789abcdef0123456789abcdef01234567";
        let end = format!("{id}ff missing\n");
        // Sizes before conversion, as git 2.43 reports them with `--filters`
        let stream = [
            format!("{id} blob 4\na\r\nb\r\n\n{end}"),
            format!("{id} blob 2\nno newline\n{end}"),
            format!("{id} blob 0\n\n{end}"),
            format!("{id} blob 9\n{id} blob 9\n\n\n{end}"),
            format!("{id} missing\n{end}"),
        ]
        .concat();
        let rels: Vec<RelPath> = ["a.md", "b.md", "c.md", "d.md", "e.md"]
            .iter()
            .map(|name| RelPath::from_git(name.as_bytes()).unwrap())
            .collect();
        let mut tree = TreeFiles::default();
        let marker = format!("{id}ff");
        read_batch(&mut stream.as_bytes(), rels.clone(), &marker, &mut tree).unwrap();
        let side = |i: usize| tree.files[&rels[i]].side.clone();
        assert_eq!(side(0), Side::Text("a\r\nb\r\n".into()));
        assert_eq!(tree.files[&rels[0]].len, 6);
        assert_eq!(side(1), Side::Text("no newline".into()));
        assert_eq!(side(2), Side::Text(String::new()));
        assert_eq!(side(3), Side::Text(format!("{id} blob 9\n\n")));
        assert!(matches!(side(4), Side::Unreadable(_)));

        let short = format!("{id} blob 4\nab");
        let err = read_batch(&mut short.as_bytes(), rels, &marker, &mut tree).unwrap_err();
        assert!(err.to_string().contains("stopped early"), "{err}");
    }

    /// A repo with `docs/` holding `count` notes, a few files that are not
    /// compared, and one change to `docs/n0.md` in the last commit.
    fn tree_repo(count: usize) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let docs = dir.path().join("docs");
        std::fs::create_dir_all(docs.join(".obsidian")).unwrap();
        std::fs::create_dir_all(docs.join("sub")).unwrap();
        for i in 0..count {
            std::fs::write(docs.join(format!("n{i}.md")), format!("# Note {i}\n")).unwrap();
        }
        std::fs::write(docs.join("sub/deep note.md"), "# Deep\n").unwrap();
        std::fs::write(docs.join(".obsidian/app.md"), "{}").unwrap();
        std::fs::write(docs.join("photo.png"), b"\x89PNG").unwrap();
        std::fs::write(docs.join("img.md"), b"a\0b").unwrap();
        std::fs::write(docs.join("big.md"), "x".repeat(300 * 1024)).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink("n0.md", docs.join("link.md")).unwrap();
        git_in(dir.path(), &["init", "-q"]);
        git_in(dir.path(), &["add", "."]);
        git_in(dir.path(), &["commit", "-qm", "one"]);
        std::fs::write(docs.join("n0.md"), "# Note 0, edited\n").unwrap();
        git_in(dir.path(), &["commit", "-qam", "two"]);
        dir
    }

    #[test]
    fn a_folder_at_a_revision_is_read_in_one_batch() {
        let repo = tree_repo(300);
        let docs = repo.path().join("docs");
        let arg = PathBuf::from(format!("HEAD~1:{}", docs.display()));
        let started = std::time::Instant::now();
        let spec = DiffSpec::from_args(&[arg, docs.clone()]).unwrap();
        let elapsed = started.elapsed();
        // Generous: only a stall or a process per file should trip it
        assert!(elapsed < std::time::Duration::from_secs(10), "{elapsed:?}");

        let tree = revision_folder(&spec.old);
        assert_eq!(tree.files.len(), 303, "{:?}", names(tree));
        assert!(names(tree).contains(&"sub/deep note.md".to_string()));
        assert!(
            !names(tree)
                .iter()
                .any(|n| n.contains("obsidian") || n == "link.md")
        );
        assert_eq!(tree.other_files, 1);
        let side = |name: &str| &tree.files[&RelPath::from_git(name.as_bytes()).unwrap()].side;
        assert_eq!(side("n0.md"), &Side::Text("# Note 0\n".into()));
        assert_eq!(side("img.md"), &Side::Binary);
        assert_eq!(side("big.md"), &Side::TooLarge(300 * 1024));
        assert!(matches!(spec.new, DiffInput::Folder { .. }));
    }

    #[test]
    fn a_filter_that_writes_much_to_stderr_does_not_stall_the_read() {
        let repo = tree_repo(4);
        std::fs::write(repo.path().join(".gitattributes"), "*.md filter=noisy\n").unwrap();
        // About 200 KB of warnings per file, past what a pipe holds unread
        let noisy = "awk 'BEGIN { for (i = 0; i < 20000; i++) print \"warning:\" }' >&2; cat";
        git_in(repo.path(), &["config", "filter.noisy.smudge", noisy]);
        let docs = repo.path().join("docs");
        let arg = PathBuf::from(format!("HEAD:{}", docs.display()));
        let (send, receive) = std::sync::mpsc::channel();
        std::thread::spawn(move || send.send(DiffInput::parse(&arg).map_err(|e| e.to_string())));
        let input = receive
            .recv_timeout(std::time::Duration::from_secs(30))
            .expect("the read stalled")
            .unwrap();
        let tree = revision_folder(&input);
        assert_eq!(
            tree.files[&RelPath::from_git(b"n1.md").unwrap()].side,
            Side::Text("# Note 1\n".into())
        );
    }

    #[test]
    fn a_folder_gone_from_disk_is_still_read_at_a_revision() {
        let repo = tree_repo(2);
        let docs = repo.path().join("docs");
        std::fs::rename(&docs, repo.path().join("moved")).unwrap();
        let input = DiffInput::parse(Path::new(&format!("HEAD:{}", docs.display()))).unwrap();
        assert!(names(revision_folder(&input)).contains(&"n1.md".to_string()));
    }

    #[test]
    fn one_folder_compares_with_head() {
        let repo = tree_repo(2);
        let docs = repo.path().join("docs");
        let spec = DiffSpec::from_args(std::slice::from_ref(&docs)).unwrap();
        let DiffInput::RevisionFolder { label, tree } = &spec.old else {
            panic!("{:?}", spec.old);
        };
        assert_eq!(label, &format!("HEAD:{}", docs.display()));
        assert_eq!(
            tree.files[&RelPath::from_git(b"n0.md").unwrap()].side,
            Side::Text("# Note 0, edited\n".into())
        );
        assert!(matches!(&spec.new, DiffInput::Folder { root, .. } if *root == docs));
        let note = spec.identical_note.unwrap();
        assert!(note.contains("matches HEAD"), "{note}");
        assert!(
            note.contains(&format!("birta --diff HEAD~1:{}", docs.display())),
            "{note}"
        );
    }

    #[test]
    fn a_folder_that_is_its_own_repository_compares_with_its_head() {
        let repo = tree_repo(1);
        let spec = DiffSpec::from_args(&[repo.path().to_path_buf()]).unwrap();
        let tree = revision_folder(&spec.old);
        assert!(
            names(tree).contains(&"docs/n0.md".to_string()),
            "{:?}",
            names(tree)
        );
    }
}
