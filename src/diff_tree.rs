//! `--diff OLD NEW` for two folders: walking them, classifying each file, and
//! rendering one page of per-file diff cards in a background worker.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::ffi::OsString;
use std::fs::File;
use std::io::{ErrorKind, Read};
use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};

use std::fmt::Write as _;
use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, bail};
use birta_core::diff::{DiffOptions, Layout};

use crate::diff_input::{DiffInput, DiffSpec, labels_and_title, mixed_kinds};
use crate::theme::{ResolvedTheme, SyntaxTheme, Variant};
use crate::watcher::{Stamp, changed_at, stamp};

/// Markdown files per side above which a folder diff refuses to start.
pub(crate) const MAX_FILES: usize = 10_000;
/// Bytes per side of a file above which its diff is not shown.
pub(crate) const MAX_FILE_BYTES: u64 = 256 * 1024;
/// A NUL byte this early marks a file as binary, as git decides it.
pub(crate) const BINARY_WINDOW: usize = 8000;

/// A path relative to a folder root, joined with `/`.
///
/// Ordered by its bytes, which is git's path order (`a-b.md` < `a.md` < `a/b.md`),
/// not `Path`'s component order. Kept as bytes so non-UTF-8 names stay distinct.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub(crate) struct RelPath(OsString);

impl RelPath {
    fn new(rel: &Path) -> Self {
        let mut joined = OsString::new();
        for (i, part) in rel.components().enumerate() {
            if i > 0 {
                joined.push("/");
            }
            joined.push(part.as_os_str());
        }
        Self(joined)
    }

    /// A path as git lists it: raw bytes, joined with `/`. `None` unless every
    /// part is a plain name, as a tree entry may hold slashes or `..`.
    pub(crate) fn from_git(bytes: &[u8]) -> Option<Self> {
        if bytes
            .split(|&b| b == b'/')
            .any(|part| matches!(part, b"" | b"." | b".."))
        {
            return None;
        }
        #[cfg(unix)]
        let path = <std::ffi::OsStr as std::os::unix::ffi::OsStrExt>::from_bytes(bytes);
        #[cfg(not(unix))]
        let path = String::from_utf8_lossy(bytes).into_owned();
        let path = Path::new(&path);
        // On Windows a backslash or drive prefix also splits or roots a path
        path.components()
            .all(|part| matches!(part, std::path::Component::Normal(_)))
            .then(|| Self::new(path))
    }

    pub(crate) fn as_path(&self) -> &Path {
        Path::new(&self.0)
    }

    /// For display only: lossy, and the caller must still HTML-escape it.
    pub(crate) fn display(&self) -> String {
        self.0.to_string_lossy().into_owned()
    }
}

impl Ord for RelPath {
    fn cmp(&self, other: &Self) -> Ordering {
        self.0.as_encoded_bytes().cmp(other.0.as_encoded_bytes())
    }
}

impl PartialOrd for RelPath {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// The markdown files under one root, and what a watcher needs to notice changes.
#[derive(Clone, Debug, Default)]
pub(crate) struct Scan {
    pub(crate) files: BTreeMap<RelPath, Stamp>,
    /// Every directory walked, plus every `.gitignore` that can affect the walk.
    pub(crate) dirs: BTreeMap<PathBuf, Stamp>,
    pub(crate) other_files: usize,
    /// Canonical targets of symlinked markdown files, which may lie outside the root.
    pub(crate) link_targets: Vec<PathBuf>,
    /// When the newest stamp in `dirs` is old enough to trust; until then the listing may lag it.
    pub(crate) unsettled: Option<SystemTime>,
}

/// A walk that stopped early, with the folders it reached before it did.
#[derive(Debug)]
pub(crate) struct ScanError {
    pub(crate) error: anyhow::Error,
    pub(crate) reached: Scan,
}

impl std::fmt::Display for ScanError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:#}", self.error)
    }
}

impl std::error::Error for ScanError {}

/// How long a folder stamp stays too new to trust: file times come from a coarse clock.
const SETTLE: Duration = Duration::from_secs(1);

/// When the newest of `dirs`' stamps, taken by a walk that began at `since`, settles.
///
/// A folder is listed before it is stamped, so a file created in between, or within
/// the same clock tick, moves no stamp later and would stay unlisted.
fn settles_at(dirs: &BTreeMap<PathBuf, Stamp>, since: SystemTime) -> Option<SystemTime> {
    dirs.values()
        .map(|(changed, _)| *changed + SETTLE)
        .filter(|settled| *settled > since)
        .max()
}

/// Walks `root` for markdown files, leaving out `prune` (a nested other root).
///
/// Hidden entries below the root are skipped, `.gitignore` applies inside a git
/// repository, and directory symlinks are never followed.
pub(crate) fn scan(root: &Path, prune: Option<&Path>) -> Result<Scan, ScanError> {
    let since = SystemTime::now();
    let mut scan = Scan::default();
    if !root.is_dir() {
        return Err(ScanError {
            error: anyhow::anyhow!("{} is not a folder", root.display()),
            reached: scan,
        });
    }
    let mut builder = ignore::WalkBuilder::new(root);
    builder
        .hidden(true)
        .git_ignore(true)
        .parents(true)
        .git_global(false)
        .git_exclude(false)
        .ignore(false)
        .follow_links(false)
        .sort_by_file_path(|a, b| a.cmp(b));
    if let Some(prune) = prune {
        let prune = prune.to_path_buf();
        builder.filter_entry(move |entry| entry.path() != prune);
    }

    // The walker reports a symlinked root as a link, not a directory
    if let Some(stamp) = stamp(root) {
        scan.dirs.insert(root.to_path_buf(), stamp);
    }
    record_gitignore(&mut scan, root);
    // `parents(true)` reads `.gitignore` files above the root, up to the repository.
    let absolute = match root.canonicalize() {
        Ok(absolute) => absolute,
        Err(e) => {
            return Err(ScanError {
                error: e.into(),
                reached: scan,
            });
        }
    };
    for dir in absolute.ancestors() {
        if dir != absolute {
            record_gitignore(&mut scan, dir);
        }
        if dir.join(".git").exists() {
            break;
        }
    }
    // An unreadable entry leaves only itself out, so one bad file never stops the page.
    for entry in builder.build().flatten() {
        let path = entry.path();
        let Some(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_dir() {
            if let Some(stamp) = stamp(path) {
                scan.dirs.insert(path.to_path_buf(), stamp);
            }
            record_gitignore(&mut scan, path);
            continue;
        }
        if !is_comparable(path) {
            let regular = if file_type.is_symlink() {
                std::fs::metadata(path).is_ok_and(|m| m.is_file())
            } else {
                file_type.is_file()
            };
            scan.other_files += usize::from(regular);
            continue;
        }
        let Some(stamp) = file_stamp(path) else {
            continue;
        };
        if scan.files.len() == MAX_FILES {
            return Err(ScanError {
                error: too_many_files(root.display()),
                reached: scan,
            });
        }
        if file_type.is_symlink()
            && let Ok(target) = path.canonicalize()
        {
            scan.link_targets.push(target);
        }
        let rel = path.strip_prefix(root).unwrap_or(path);
        scan.files.insert(RelPath::new(rel), stamp);
    }
    scan.unsettled = settles_at(&scan.dirs, since);
    Ok(scan)
}

pub(crate) fn too_many_files(name: impl std::fmt::Display) -> anyhow::Error {
    anyhow::anyhow!("{name} has more than {MAX_FILES} markdown files; compare a subfolder")
}

/// Adds to each scan the files listed only on the other side that exist on its own disk.
///
/// A file hidden or ignored on one side only would otherwise read as added or removed.
pub(crate) fn fill_missing(
    old: &mut Scan,
    old_root: &Path,
    old_prune: Option<&Path>,
    new: &mut Scan,
    new_root: &Path,
    new_prune: Option<&Path>,
) -> anyhow::Result<()> {
    let only_new: Vec<RelPath> = new
        .files
        .keys()
        .filter(|rel| !old.files.contains_key(*rel))
        .cloned()
        .collect();
    let only_old: Vec<RelPath> = old
        .files
        .keys()
        .filter(|rel| !new.files.contains_key(*rel))
        .cloned()
        .collect();
    look_up(old, old_root, old_prune, only_new);
    look_up(new, new_root, new_prune, only_old);
    for (scan, root) in [(old, old_root), (new, new_root)] {
        if scan.files.len() > MAX_FILES {
            return Err(too_many_files(root.display()));
        }
    }
    Ok(())
}

/// Adds to a disk side's scan the files only `listed` has that exist on its disk.
fn fill_from(
    scan: &mut Scan,
    listed: &Scan,
    root: &Path,
    prune: Option<&Path>,
) -> anyhow::Result<()> {
    let only: Vec<RelPath> = listed
        .files
        .keys()
        .filter(|rel| !scan.files.contains_key(*rel))
        .cloned()
        .collect();
    look_up(scan, root, prune, only);
    if scan.files.len() > MAX_FILES {
        return Err(too_many_files(root.display()));
    }
    Ok(())
}

fn look_up(scan: &mut Scan, root: &Path, prune: Option<&Path>, rels: Vec<RelPath>) {
    for rel in rels {
        let path = root.join(rel.as_path());
        if prune.is_some_and(|prune| path.starts_with(prune)) || !real_parents(root, &rel) {
            continue;
        }
        let Some(stamp) = file_stamp(&path) else {
            continue;
        };
        if path.symlink_metadata().is_ok_and(|m| m.is_symlink())
            && let Ok(target) = path.canonicalize()
        {
            scan.link_targets.push(target);
        }
        scan.files.insert(rel, stamp);
    }
}

/// Whether every folder between `root` and `rel` is a real directory, as the walk sees it.
fn real_parents(root: &Path, rel: &RelPath) -> bool {
    let mut dir = root.to_path_buf();
    let parents = rel
        .as_path()
        .parent()
        .into_iter()
        .flat_map(Path::components);
    for part in parents {
        dir.push(part);
        if !dir.symlink_metadata().is_ok_and(|m| m.is_dir()) {
            return false;
        }
    }
    true
}

/// One side of one file, read for diffing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Side {
    Missing,
    Text(String),
    Binary,
    NotUtf8,
    TooLarge(u64),
    Unreadable(String),
}

/// Reads one side of a file, never more than [`MAX_FILE_BYTES`] plus one.
pub(crate) fn read_side(path: &Path) -> Side {
    let meta = match std::fs::metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == ErrorKind::NotFound && path.symlink_metadata().is_err() => {
            return Side::Missing;
        }
        Err(e) => return Side::Unreadable(e.to_string()),
    };
    // A FIFO or device under a markdown name would block or never end a read.
    if !meta.is_file() {
        return Side::Missing;
    }
    // A markdown name may link to any file, such as a key outside the folder
    if path.symlink_metadata().is_ok_and(|m| m.is_symlink()) {
        match path.canonicalize() {
            Ok(target) if is_comparable(&target) => {}
            Ok(_) => return Side::Unreadable(NOTE_LINK_NOT_MARKDOWN.to_string()),
            Err(e) => return Side::Unreadable(e.to_string()),
        }
    }
    read_open(path)
}

#[cfg(target_os = "linux")]
const O_NONBLOCK: i32 = 0o4000;
#[cfg(target_os = "macos")]
const O_NONBLOCK: i32 = 0x0004;

/// Opens a path that was a regular file when stat'ed.
fn open_file(path: &Path) -> std::io::Result<File> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    // The path may have become a FIFO since the stat; a blocking open would never return
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    std::os::unix::fs::OpenOptionsExt::custom_flags(&mut options, O_NONBLOCK);
    options.open(path)
}

/// Opens and classifies a path that was a regular file when stat'ed.
fn read_open(path: &Path) -> Side {
    let file = match open_file(path) {
        Ok(file) => file,
        Err(e) => return Side::Unreadable(e.to_string()),
    };
    let len = match file.metadata() {
        Ok(meta) if meta.is_file() => meta.len(),
        Ok(_) => return Side::Missing,
        Err(e) => return Side::Unreadable(e.to_string()),
    };
    let mut bytes = Vec::new();
    if let Err(e) = file.take(MAX_FILE_BYTES + 1).read_to_end(&mut bytes) {
        return Side::Unreadable(e.to_string());
    }
    classify(bytes, len)
}

/// Classifies a file of `len` bytes from its first bytes, of which it needs [`MAX_FILE_BYTES`] plus one.
pub(crate) fn classify(bytes: Vec<u8>, len: u64) -> Side {
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return Side::TooLarge(len.max(bytes.len() as u64));
    }
    if bytes[..bytes.len().min(BINARY_WINDOW)].contains(&0) {
        return Side::Binary;
    }
    String::from_utf8(bytes).map_or(Side::NotUtf8, Side::Text)
}

/// A markdown file at a git revision, read once.
#[derive(Clone, Debug)]
pub(crate) struct RevisionFile {
    pub(crate) side: Side,
    /// Size and FNV-1a hash of all its bytes, to tell it unchanged without keeping them.
    pub(crate) len: u64,
    pub(crate) hash: u64,
}

impl RevisionFile {
    /// Whether the regular file at `path` holds the same bytes.
    fn matches(&self, path: &Path) -> bool {
        if !std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.len() == self.len) {
            return false;
        }
        if let Side::Text(text) = &self.side {
            return matches!(read_side(path), Side::Text(disk) if disk == *text);
        }
        let Ok(mut file) = open_file(path) else {
            return false;
        };
        let mut buf = vec![0; 64 * 1024];
        let mut hash = FNV_OFFSET;
        loop {
            match fill(&mut file, &mut buf) {
                Ok(0) => return hash == self.hash,
                Ok(n) => hash = fnv1a_from(hash, &buf[..n]),
                Err(_) => return false,
            }
        }
    }
}

/// A folder at a git revision: its markdown files, and how many other files it holds.
#[derive(Clone, Debug, Default)]
pub struct TreeFiles {
    pub(crate) files: BTreeMap<RelPath, RevisionFile>,
    pub(crate) other_files: usize,
}

/// A markdown file a diff may show; secret-shaped names never are.
pub(crate) fn is_comparable(path: &Path) -> bool {
    let markdown = path.extension().is_some_and(|ext| {
        let ext = ext.as_encoded_bytes();
        ext.eq_ignore_ascii_case(b"md") || ext.eq_ignore_ascii_case(b"markdown")
    });
    markdown
        && !path
            .file_name()
            .is_some_and(|name| crate::safety::is_secret_file(&name.to_string_lossy()))
}

/// A regular file's stamp, or a broken symlink's own, so it still shows as unreadable.
fn file_stamp(path: &Path) -> Option<Stamp> {
    match std::fs::metadata(path) {
        Ok(meta) if meta.is_file() => stamp(path),
        Ok(_) => None,
        Err(_) => {
            let link = path.symlink_metadata().ok()?;
            link.is_symlink()
                .then(|| Some((changed_at(&link)?, link.len())))
                .flatten()
        }
    }
}

/// Brings a walk's file stamps up to date without listing anything; a file gone is dropped.
fn restat(side: &FolderSide, walk: &mut Scan) {
    if !matches!(side, FolderSide::Disk { .. }) {
        return;
    }
    walk.files.retain(
        |rel, then| match side.path(rel).and_then(|path| file_stamp(&path)) {
            Some(now) => {
                *then = now;
                true
            }
            None => false,
        },
    );
}

/// Takes the folders' current stamps as the baseline; a folder gone is dropped.
fn restamp_dirs(walk: &mut Scan, since: SystemTime) {
    walk.dirs.retain(|dir, then| match stamp(dir) {
        Some(now) => {
            *then = now;
            true
        }
        None => false,
    });
    walk.unsettled = settles_at(&walk.dirs, since);
}

/// Whether a folder changed since `walk`, or its stamp was too new to trust and has settled.
fn moved(walk: &Scan) -> bool {
    walk.unsettled.is_some_and(|at| at <= SystemTime::now())
        || walk
            .dirs
            .iter()
            .any(|(dir, then)| stamp(dir) != Some(*then))
}

fn record_gitignore(scan: &mut Scan, dir: &Path) {
    let path = dir.join(".gitignore");
    if let Some(stamp) = stamp(&path) {
        scan.dirs.insert(path, stamp);
    }
}

/// Whether two regular files hold the same bytes.
fn same_contents(a: &Path, b: &Path) -> bool {
    let (Ok(meta_a), Ok(meta_b)) = (std::fs::metadata(a), std::fs::metadata(b)) else {
        return false;
    };
    if !meta_a.is_file() || !meta_b.is_file() || meta_a.len() != meta_b.len() {
        return false;
    }
    let (Ok(mut file_a), Ok(mut file_b)) = (open_file(a), open_file(b)) else {
        return false;
    };
    let mut buf_a = vec![0; 64 * 1024];
    let mut buf_b = vec![0; 64 * 1024];
    loop {
        let (Ok(n_a), Ok(n_b)) = (fill(&mut file_a, &mut buf_a), fill(&mut file_b, &mut buf_b))
        else {
            return false;
        };
        if buf_a[..n_a] != buf_b[..n_b] {
            return false;
        }
        if n_a < buf_a.len() {
            return true;
        }
    }
}

/// Reads until `buf` is full or the file ends.
fn fill(file: &mut File, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut filled = 0;
    while filled < buf.len() {
        match file.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(filled)
}

/// Changed files per page whose diff is rendered; later ones show only their header and counts.
pub(crate) const MAX_RENDERED: usize = 200;
/// Bytes of diff HTML per page; cards past it show a note instead.
pub(crate) const MAX_PAGE_BYTES: usize = 24 * 1024 * 1024;
/// Changed lines above which a card starts collapsed.
const COLLAPSE_LINES: usize = 1000;
const PUBLISH_EVERY: Duration = Duration::from_secs(1);
const MAX_THREADS: usize = 8;

const NOTE_PENDING: &str = "Loading diff\u{2026}";
const NOTE_BINARY: &str = "Binary file not shown.";
const NOTE_NOT_UTF8: &str = "Not shown: not valid UTF-8.";
const NOTE_FAILED: &str = "Not shown: the diff failed.";
const NOTE_LINK_NOT_MARKDOWN: &str = "links to a file that is not markdown";

fn note_too_large() -> String {
    format!("Diff not shown: larger than {} KiB.", MAX_FILE_BYTES / 1024)
}

fn note_max_files() -> String {
    format!(
        "Diff not rendered: the page shows at most {MAX_RENDERED} changed files. \
         Compare a subfolder to see it."
    )
}

fn note_max_bytes() -> String {
    format!(
        "Diff not rendered: the page shows at most {} MiB of diffs. \
         Compare a subfolder to see it.",
        MAX_PAGE_BYTES / (1024 * 1024)
    )
}

/// Which syntax colours a card was rendered with; equal ids render equal HTML.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum SyntaxId {
    /// CSS classes, coloured in the browser for every variant.
    Classes,
    /// Inline colours from a theme's syntax theme.
    Theme {
        theme: String,
        variant: Variant,
        syntax: String,
    },
}

impl SyntaxId {
    /// The identity of `theme`'s active syntax colours.
    pub(crate) fn of(theme: &ResolvedTheme) -> Self {
        match &theme.active_data().syntax {
            None => SyntaxId::Classes,
            Some(syntax) => SyntaxId::Theme {
                theme: theme.name.clone(),
                variant: theme.active_variant,
                syntax: syntax.theme_name.clone(),
            },
        }
    }
}

/// Work for a folder diff's render worker. Queued jobs coalesce: the newest theme wins.
// A theme switch is rare, so its size never matters
#[allow(clippy::large_enum_variant)]
pub(crate) enum Job {
    /// Stat both folders, walk a side only if a folder stamp moved, and render what changed.
    Rescan,
    /// Render with these syntax colours; a no-op when the id is unchanged.
    Theme(Option<SyntaxTheme>, SyntaxId),
}

/// One side of a folder diff.
enum FolderSide {
    Disk {
        root: PathBuf,
        prune: Option<PathBuf>,
    },
    Empty,
    /// A folder at a git revision, which never changes, so it is never watched or re-read.
    Revision(TreeFiles),
}

impl FolderSide {
    fn from_input(input: DiffInput, other: &str) -> anyhow::Result<Self> {
        match input {
            DiffInput::Folder { root, prune } => Ok(FolderSide::Disk { root, prune }),
            DiffInput::EmptyFolder => Ok(FolderSide::Empty),
            DiffInput::RevisionFolder { tree, .. } => Ok(FolderSide::Revision(tree)),
            DiffInput::Path(_) | DiffInput::Revision { .. } => {
                bail!("{}", mixed_kinds(other, &input.name()))
            }
        }
    }

    fn scan(&self) -> Result<Scan, ScanError> {
        match self {
            FolderSide::Disk { root, prune } => scan(root, prune.as_deref()),
            FolderSide::Empty => Ok(Scan::default()),
            FolderSide::Revision(tree) => Ok(Scan {
                files: tree
                    .files
                    .iter()
                    .map(|(rel, blob)| (rel.clone(), (SystemTime::UNIX_EPOCH, blob.len)))
                    .collect(),
                other_files: tree.other_files,
                ..Scan::default()
            }),
        }
    }

    /// The file on disk; `None` for a side that is not on disk.
    fn path(&self, rel: &RelPath) -> Option<PathBuf> {
        match self {
            FolderSide::Disk { root, .. } => Some(root.join(rel.as_path())),
            FolderSide::Empty | FolderSide::Revision(_) => None,
        }
    }

    fn read(&self, rel: &RelPath) -> Side {
        match self {
            FolderSide::Disk { root, .. } => read_side(&root.join(rel.as_path())),
            FolderSide::Empty => Side::Missing,
            FolderSide::Revision(tree) => tree
                .files
                .get(rel)
                .map_or(Side::Missing, |blob| blob.side.clone()),
        }
    }

    /// Whether `rel` holds the same bytes on both sides.
    fn same_file(&self, other: &FolderSide, rel: &RelPath) -> bool {
        match (self, other) {
            (FolderSide::Revision(a), FolderSide::Revision(b)) => {
                let (Some(a), Some(b)) = (a.files.get(rel), b.files.get(rel)) else {
                    return false;
                };
                match (&a.side, &b.side) {
                    (Side::Text(a), Side::Text(b)) => a == b,
                    (Side::Text(_) | Side::Unreadable(_) | Side::Missing, _)
                    | (_, Side::Text(_) | Side::Unreadable(_) | Side::Missing) => false,
                    // Too large, binary or not UTF-8: only the hash of the bytes was kept
                    _ => (a.len, a.hash) == (b.len, b.hash),
                }
            }
            (FolderSide::Revision(tree), disk) | (disk, FolderSide::Revision(tree)) => {
                match (tree.files.get(rel), disk.path(rel)) {
                    (Some(blob), Some(path)) => blob.matches(&path),
                    _ => false,
                }
            }
            _ => match (self.path(rel), other.path(rel)) {
                (Some(a), Some(b)) => same_contents(&a, &b),
                _ => false,
            },
        }
    }

    fn vanished(&self) -> bool {
        matches!(self, FolderSide::Disk { root, .. } if !root.is_dir())
    }
}

/// A side's label: the folder's own name, as `git difftool -d` temp dirs differ only above it.
fn folder_label(input: &DiffInput) -> anyhow::Result<String> {
    match input {
        DiffInput::Folder { root, .. } => {
            let canonical = root
                .canonicalize()
                .with_context(|| format!("could not read {}", root.display()))?;
            Ok(canonical.file_name().map_or_else(
                || canonical.display().to_string(),
                |name| name.to_string_lossy().into_owned(),
            ))
        }
        other => Ok(other.name()),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Status {
    Added,
    Removed,
    Changed,
    Unchanged,
}

impl Status {
    fn as_str(self) -> &'static str {
        match self {
            Status::Added => "added",
            Status::Removed => "removed",
            Status::Changed => "changed",
            Status::Unchanged => "unchanged",
        }
    }
}

/// What a card was rendered from; a card whose key differs from its entry's is stale.
type CardKey = (Option<Stamp>, Option<Stamp>, SyntaxId, Layout);

#[derive(Clone)]
struct Card {
    key: CardKey,
    html: String,
    added: usize,
    removed: usize,
    rev: u64,
    /// Why the diff is not shown, for a side that is binary, too large and so on.
    skip: Option<String>,
    /// Past [`MAX_RENDERED`]: counts only, with a note.
    capped: bool,
}

#[derive(Clone)]
struct Entry {
    status: Status,
    old: Option<Stamp>,
    new: Option<Stamp>,
    card: Option<Card>,
}

struct FolderState {
    entries: BTreeMap<RelPath, Entry>,
    /// Each side as walked, before `fill_missing`: the baseline a wake compares stamps with.
    scan_old: Scan,
    scan_new: Scan,
    /// Canonical targets of symlinked files on either side.
    link_targets: Vec<PathBuf>,
    other_files: usize,
    freeze: Freeze,
    /// The last assembled page: the initial one, then each published one.
    page: String,
    reported: bool,
}

/// Whether the page shows a comparison it can no longer refresh, and when to try again.
enum Freeze {
    Live,
    /// A root is gone: every job checks for it, and walks both sides once it is back.
    Vanished(String),
    /// A walk failed, as over the file cap: a moved folder stamp on either side walks both.
    WalkFailed(String),
}

impl Freeze {
    fn banner(&self) -> Option<&String> {
        match self {
            Freeze::Live => None,
            Freeze::Vanished(text) | Freeze::WalkFailed(text) => Some(text),
        }
    }

    /// Which sides to walk, given which have a folder stamp that moved.
    fn sides_to_walk(&self, force: bool, moved: [bool; 2]) -> [bool; 2] {
        match self {
            _ if force => [true; 2],
            // A side that walked fine alongside the failure was never taken in
            Freeze::WalkFailed(_) if moved.contains(&true) => [true; 2],
            _ => moved,
        }
    }
}

/// What a watcher must cover: each disk root (canonical, with its label, and none
/// inside another), then the folders of linked files outside both roots.
pub(crate) type WatchPaths = (Vec<(PathBuf, String)>, Vec<PathBuf>);

/// Adds the watches a [`WatchPaths`] needs, and says whether it added any.
pub(crate) type WatchSync = Box<dyn FnMut(&WatchPaths) -> bool + Send>;

/// What a refresh did: whether it walked, and what the page showed before, if it changed that.
struct Refreshed {
    walked: bool,
    before: Option<Shown>,
}

/// The parts of the state a refresh replaces that the page draws.
struct Shown {
    entries: BTreeMap<RelPath, Entry>,
    other_files: usize,
}

/// One stale card for the worker to render.
struct Work {
    rel: RelPath,
    key: CardKey,
    status: Status,
    capped: bool,
}

/// The parts of a folder diff the render worker shares.
struct Shared {
    old: FolderSide,
    new: FolderSide,
    layout: Layout,
    labels: [String; 2],
    identical_note: Option<String>,
    nested_note: Option<String>,
    /// Each disk root, canonical as at start, with its label.
    roots: Vec<(PathBuf, String)>,
    state: Mutex<FolderState>,
    watch_sync: Mutex<Option<WatchSync>>,
    #[cfg(test)]
    scans: AtomicUsize,
    #[cfg(test)]
    diffs: AtomicUsize,
    #[cfg(test)]
    jobs: AtomicUsize,
}

/// `--diff OLD NEW` for two folders: one page of per-file cards, rendered by a background worker.
pub(crate) struct FolderDiff {
    shared: Arc<Shared>,
    title: String,
    jobs: Sender<Job>,
    inbox: Mutex<Option<Receiver<Job>>>,
}

impl FolderDiff {
    /// Scans both folders and builds a page of placeholders; nothing renders until [`start`](Self::start).
    pub(crate) fn open(spec: DiffSpec, layout: Layout) -> anyhow::Result<Self> {
        let (labels, title) = labels_and_title(folder_label(&spec.old)?, folder_label(&spec.new)?);
        let (old_name, new_name) = (spec.old.name(), spec.new.name());
        let old = FolderSide::from_input(spec.old, &new_name)?;
        let new = FolderSide::from_input(spec.new, &old_name)?;
        let nested_note = [&old, &new].into_iter().find_map(|side| match side {
            FolderSide::Disk {
                root,
                prune: Some(prune),
            } => Some(format!(
                "{} is inside {} and was left out of it",
                prune.display(),
                root.display()
            )),
            _ => None,
        });
        let state = FolderState {
            entries: BTreeMap::new(),
            scan_old: Scan::default(),
            scan_new: Scan::default(),
            link_targets: Vec::new(),
            other_files: 0,
            freeze: Freeze::Live,
            page: String::new(),
            reported: false,
        };
        let mut roots = Vec::new();
        for (side, label) in [(&old, &labels[0]), (&new, &labels[1])] {
            if let FolderSide::Disk { root, .. } = side {
                let root = root.canonicalize().unwrap_or_else(|_| root.clone());
                roots.push((root, label.clone()));
            }
        }
        let shared = Shared {
            old,
            new,
            layout,
            labels,
            identical_note: spec.identical_note,
            nested_note,
            roots,
            state: Mutex::new(state),
            watch_sync: Mutex::new(None),
            #[cfg(test)]
            scans: AtomicUsize::new(0),
            #[cfg(test)]
            diffs: AtomicUsize::new(0),
            #[cfg(test)]
            jobs: AtomicUsize::new(0),
        };
        let walks = shared.scan_sides()?;
        let filled = shared.fill_sides(&walks)?;
        shared.update_entries(walks, filled);
        {
            let mut state = shared.lock();
            state.page = shared.assemble(&state);
        }
        let (jobs, inbox) = mpsc::channel();
        // A second scan when the worker starts catches edits made since this one
        let _ = jobs.send(Job::Rescan);
        Ok(FolderDiff {
            shared: Arc::new(shared),
            title,
            jobs,
            inbox: Mutex::new(Some(inbox)),
        })
    }

    /// Spawns the render worker, which calls `publish` with each new page; later calls do nothing.
    pub(crate) fn start(
        &self,
        syntax: Option<SyntaxTheme>,
        syntax_id: SyntaxId,
        publish: impl Fn(String) + Send + 'static,
    ) -> anyhow::Result<()> {
        let Some(inbox) = self
            .inbox
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
        else {
            return Ok(());
        };
        let shared = Arc::clone(&self.shared);
        std::thread::Builder::new()
            .name("birta-folder-diff".into())
            .spawn(move || shared.run(&inbox, (syntax, syntax_id), &publish))?;
        Ok(())
    }

    /// Queues a job for the worker; it never blocks on rendering.
    pub(crate) fn request(&self, job: Job) {
        let _ = self.jobs.send(job);
    }

    /// The page title: both folder names, or one when they match.
    pub(crate) fn title(&self) -> &str {
        &self.title
    }

    /// The newest page: placeholders until the worker publishes, then the last published page.
    pub(crate) fn page(&self) -> String {
        self.shared.lock().page.clone()
    }

    /// What a watcher must cover now; later changes go to the sync given to [`watch_with`](Self::watch_with).
    pub(crate) fn watch_paths(&self) -> WatchPaths {
        self.shared.watch_paths()
    }

    /// Has the worker call `sync` before each job and after each walk, so watches follow
    /// roots that come back and links that appear.
    pub(crate) fn watch_with(&self, sync: WatchSync) {
        *self
            .shared
            .watch_sync
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(sync);
    }

    /// Folder walks and diffs so far, to check that wakes with no change cost neither.
    #[cfg(test)]
    pub(crate) fn counts(&self) -> (usize, usize, usize) {
        (
            self.shared.scans.load(AtomicOrdering::SeqCst),
            self.shared.diffs.load(AtomicOrdering::SeqCst),
            self.shared.jobs.load(AtomicOrdering::SeqCst),
        )
    }
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, FolderState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Walks one side. Listing a folder wakes the watcher, so a wake walks only when a stamp moved.
    fn walk(&self, side: &FolderSide) -> Result<Scan, ScanError> {
        #[cfg(test)]
        self.scans.fetch_add(1, AtomicOrdering::SeqCst);
        side.scan()
    }

    fn scan_sides(&self) -> anyhow::Result<(Scan, Scan)> {
        Ok((self.walk(&self.old)?, self.walk(&self.new)?))
    }

    fn watch_paths(&self) -> WatchPaths {
        let outer: Vec<&PathBuf> = self.roots.iter().map(|(root, _)| root).collect();
        let roots = self
            .roots
            .iter()
            .filter(|(root, _)| {
                !outer
                    .iter()
                    .any(|other| *other != root && root.starts_with(other))
            })
            .cloned()
            .collect();
        let dirs: BTreeSet<PathBuf> = self
            .lock()
            .link_targets
            .iter()
            .filter(|target| !outer.iter().any(|root| target.starts_with(root)))
            .filter_map(|target| target.parent().map(Path::to_path_buf))
            .collect();
        (roots, dirs.into_iter().collect())
    }

    /// Hands the current watch paths to the watcher; whether it added a watch.
    fn sync_watches(&self) -> bool {
        let paths = self.watch_paths();
        self.watch_sync
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_mut()
            .is_some_and(|sync| sync(&paths))
    }

    /// Both walks with the files only the other side listed looked up; it only stats.
    fn fill_sides(&self, walks: &(Scan, Scan)) -> anyhow::Result<(Scan, Scan)> {
        let (mut old, mut new) = walks.clone();
        match (&self.old, &self.new) {
            (
                FolderSide::Disk {
                    root: old_root,
                    prune: old_prune,
                },
                FolderSide::Disk {
                    root: new_root,
                    prune: new_prune,
                },
            ) => fill_missing(
                &mut old,
                old_root,
                old_prune.as_deref(),
                &mut new,
                new_root,
                new_prune.as_deref(),
            )?,
            // A revision lists every file it has, so only the disk side can have left one out
            (FolderSide::Revision(_), FolderSide::Disk { root, prune }) => {
                fill_from(&mut new, &old, root, prune.as_deref())?;
            }
            (FolderSide::Disk { root, prune }, FolderSide::Revision(_)) => {
                fill_from(&mut old, &new, root, prune.as_deref())?;
            }
            _ => {}
        }
        Ok((old, new))
    }

    /// Re-walks only a side whose folders or `.gitignore` files changed, and re-stats the rest.
    ///
    /// notify reports birta's own reads and listings as events, so a wake that finds
    /// no moved stamp must not open anything, or it would wake the watcher again.
    /// A failed walk keeps the entries, and takes the folders' current stamps as the baseline.
    fn refresh(&self, force: bool) -> anyhow::Result<Refreshed> {
        let since = SystemTime::now();
        let mut walks = {
            let state = self.lock();
            (state.scan_old.clone(), state.scan_new.clone())
        };
        let stale = [force || moved(&walks.0), force || moved(&walks.1)];
        let plan = self.lock().freeze.sides_to_walk(force, stale);
        let mut failed = None;
        for (i, (side, walk)) in [(&self.old, &mut walks.0), (&self.new, &mut walks.1)]
            .into_iter()
            .enumerate()
        {
            if !plan[i] {
                restat(side, walk);
                continue;
            }
            match self.walk(side) {
                Ok(scan) => *walk = scan,
                Err(e) => {
                    failed = Some((i, e));
                    break;
                }
            }
        }
        // Every folder a walk reached joins the baseline, so a change inside one is seen
        let walked_fine = |upto: usize| {
            [
                (plan[0] && upto > 0).then(|| walks.0.clone()),
                (plan[1] && upto > 1).then(|| walks.1.clone()),
            ]
        };
        let mut reached = [None, None];
        let filled = match failed {
            Some((i, e)) => {
                reached = walked_fine(i);
                reached[i] = Some(e.reached);
                Err(e.error)
            }
            None => self
                .fill_sides(&walks)
                .inspect_err(|_| reached = walked_fine(2)),
        };
        let filled = match filled {
            Ok(filled) => filled,
            Err(e) => {
                let mut state = self.lock();
                let FolderState {
                    scan_old, scan_new, ..
                } = &mut *state;
                // Retrying at once would list the folders again, and that wakes the watcher
                for (base, reached) in
                    [(scan_old, reached[0].take()), (scan_new, reached[1].take())]
                {
                    if let Some(reached) = reached {
                        base.dirs.extend(reached.dirs);
                    }
                    restamp_dirs(base, since);
                }
                return Err(e);
            }
        };
        let walked = plan.contains(&true);
        let mut before = None;
        if walked || self.entries_differ(&filled) {
            let state = self.lock();
            before = Some(Shown {
                entries: state.entries.clone(),
                other_files: state.other_files,
            });
            drop(state);
            self.update_entries(walks, filled);
        }
        Ok(Refreshed { walked, before })
    }

    fn entries_differ(&self, (old, new): &(Scan, Scan)) -> bool {
        let state = self.lock();
        let listed: BTreeSet<&RelPath> = old.files.keys().chain(new.files.keys()).collect();
        listed.len() != state.entries.len()
            || state.entries.iter().any(|(rel, e)| {
                (e.old, e.new) != (old.files.get(rel).copied(), new.files.get(rel).copied())
            })
    }

    /// Replaces the entries with those of a new scan, re-reading only files whose stamps moved.
    fn update_entries(&self, walks: (Scan, Scan), (old, new): (Scan, Scan)) {
        let previous: BTreeMap<RelPath, (Status, Option<Stamp>, Option<Stamp>)> = self
            .lock()
            .entries
            .iter()
            .map(|(rel, e)| (rel.clone(), (e.status, e.old, e.new)))
            .collect();
        let mut statuses = BTreeMap::new();
        for rel in old.files.keys().chain(new.files.keys()) {
            if statuses.contains_key(rel) {
                continue;
            }
            let stamps = (old.files.get(rel).copied(), new.files.get(rel).copied());
            let status = match (previous.get(rel), stamps) {
                (Some(&(status, o, n)), _) if (o, n) == stamps => status,
                (_, (Some(_), None)) => Status::Removed,
                (_, (None, _)) => Status::Added,
                (_, (Some(_), Some(_))) => {
                    if self.old.same_file(&self.new, rel) {
                        Status::Unchanged
                    } else {
                        Status::Changed
                    }
                }
            };
            statuses.insert(rel.clone(), (status, stamps));
        }

        let mut state = self.lock();
        let mut cards: BTreeMap<RelPath, Card> = std::mem::take(&mut state.entries)
            .into_iter()
            .filter_map(|(rel, e)| Some((rel, e.card?)))
            .collect();
        state.entries = statuses
            .into_iter()
            .map(|(rel, (status, (o, n)))| {
                let card = cards.remove(&rel).filter(|_| status != Status::Unchanged);
                let entry = Entry {
                    status,
                    old: o,
                    new: n,
                    card,
                };
                (rel, entry)
            })
            .collect();
        state.other_files = old.other_files.max(new.other_files);
        state.link_targets = old
            .link_targets
            .into_iter()
            .chain(new.link_targets)
            .collect();
        (state.scan_old, state.scan_new) = walks;
    }

    fn run(
        &self,
        inbox: &Receiver<Job>,
        mut syntax: (Option<SyntaxTheme>, SyntaxId),
        publish: &dyn Fn(String),
    ) {
        // The first job walks both sides again, to catch edits made since `open`
        let mut force = true;
        loop {
            let first = match self.until_settled() {
                Some(wait) => match inbox.recv_timeout(wait) {
                    Ok(job) => job,
                    // No event comes for a file listed late, so look once its folder stamp settles
                    Err(RecvTimeoutError::Timeout) => Job::Rescan,
                    Err(RecvTimeoutError::Disconnected) => break,
                },
                None => match inbox.recv() {
                    Ok(job) => job,
                    Err(_) => break,
                },
            };
            let mut rescan = false;
            for job in std::iter::once(first).chain(inbox.try_iter()) {
                match job {
                    Job::Rescan => rescan = true,
                    Job::Theme(theme, id) => syntax = (theme, id),
                }
            }
            self.run_job(rescan, force, (syntax.0.as_ref(), &syntax.1), publish);
            force = false;
            #[cfg(test)]
            self.jobs.fetch_add(1, AtomicOrdering::SeqCst);
        }
    }

    /// How long until a folder stamp too new to trust when walked has settled.
    fn until_settled(&self) -> Option<Duration> {
        let state = self.lock();
        // A vanished root's job returns before it walks, so it would never clear the time
        if matches!(state.freeze, Freeze::Vanished(_)) {
            return None;
        }
        let at = [state.scan_old.unsettled, state.scan_new.unsettled]
            .into_iter()
            .flatten()
            .min()?;
        Some(at.duration_since(SystemTime::now()).unwrap_or_default())
    }

    fn run_job(
        &self,
        rescan: bool,
        force: bool,
        syntax: (Option<&SyntaxTheme>, &SyntaxId),
        publish: &dyn Fn(String),
    ) {
        // A root that came back is watched before it is walked, so no edit falls in between
        self.sync_watches();
        if self.freeze_if_vanished(publish) {
            return;
        }
        // A page frozen on a vanished root is out of date whatever the job; only a walk can tell
        let mut force = force || matches!(self.lock().freeze, Freeze::Vanished(_));
        let mut before = None;
        if rescan || force {
            loop {
                match self.refresh(force) {
                    Ok(done) => {
                        before = before.or(done.before);
                        if !done.walked {
                            break;
                        }
                        self.lock().freeze = Freeze::Live;
                        // A link the walk found is watched only now; a stat pass catches edits before that
                        if !self.sync_watches() {
                            break;
                        }
                        force = false;
                    }
                    Err(e) => {
                        if self.undo_if_vanished(before, Vec::new(), publish) {
                            return;
                        }
                        self.lock().freeze = Freeze::WalkFailed(format!("{e:#}"));
                        self.publish_if_changed(publish);
                        return;
                    }
                }
            }
        }
        // Skipped files found by one pass free cap slots, so the next pass renders more
        let mut tried = HashSet::new();
        let mut replaced = Vec::new();
        loop {
            let work: Vec<Work> = self
                .stale_cards(syntax.1)
                .into_iter()
                .filter(|item| tried.insert((item.rel.clone(), item.capped)))
                .collect();
            if work.is_empty() {
                break;
            }
            replaced.extend(self.render_all(&work, syntax.0, publish));
        }
        if self.undo_if_vanished(before, replaced, publish) {
            return;
        }
        self.publish_if_changed(publish);
        self.report_once();
    }

    /// Freezes the page on the comparison from before this job if a root went away during it.
    ///
    /// A walk or read during a slow `rm -rf` sees files go one by one, which are not deletions.
    fn undo_if_vanished(
        &self,
        before: Option<Shown>,
        replaced: Vec<(RelPath, Option<Card>)>,
        publish: &dyn Fn(String),
    ) -> bool {
        if self.vanished().is_none() {
            return false;
        }
        let mut state = self.lock();
        if let Some(shown) = before {
            state.entries = shown.entries;
            state.other_files = shown.other_files;
        } else {
            for (rel, card) in replaced.into_iter().rev() {
                if let Some(entry) = state.entries.get_mut(&rel) {
                    entry.card = card;
                }
            }
        }
        drop(state);
        self.freeze_if_vanished(publish);
        true
    }

    /// The label of a disk root that no longer exists.
    fn vanished(&self) -> Option<&str> {
        [(&self.old, &self.labels[0]), (&self.new, &self.labels[1])]
            .into_iter()
            .find(|(side, _)| side.vanished())
            .map(|(_, label)| label.as_str())
    }

    /// Freezes the page on its last comparison when a root is gone.
    fn freeze_if_vanished(&self, publish: &dyn Fn(String)) -> bool {
        let Some(label) = self.vanished() else {
            return false;
        };
        // A temp dir removed under --keep-alive would otherwise read as every file deleted
        self.lock().freeze = Freeze::Vanished(format!(
            "{label} no longer exists; showing the last comparison."
        ));
        self.publish_if_changed(publish);
        true
    }

    /// The cards to render, in path order.
    fn stale_cards(&self, syntax_id: &SyntaxId) -> Vec<Work> {
        let state = self.lock();
        let changed = state
            .entries
            .iter()
            .filter(|(_, e)| e.status != Status::Unchanged);
        let mut work = Vec::new();
        let mut slots = 0;
        for (rel, entry) in changed {
            // Whether a file is skipped depends only on its bytes, so on its stamps
            let known_skip = entry.card.as_ref().is_some_and(|card| {
                card.skip.is_some() && (card.key.0, card.key.1) == (entry.old, entry.new)
            });
            let capped = !known_skip && slots >= MAX_RENDERED;
            slots += usize::from(!known_skip);
            let key = (entry.old, entry.new, syntax_id.clone(), self.layout);
            let fresh = entry.card.as_ref().is_some_and(|card| {
                card.key == key && (card.skip.is_some() || card.capped == capped)
            });
            if !fresh {
                work.push(Work {
                    rel: rel.clone(),
                    key,
                    status: entry.status,
                    capped,
                });
            }
        }
        work
    }

    /// Renders `work` on up to [`MAX_THREADS`] threads, publishing at most once per [`PUBLISH_EVERY`].
    ///
    /// Returns the cards it replaced, in order, so a job can undo them.
    fn render_all(
        &self,
        work: &[Work],
        syntax: Option<&SyntaxTheme>,
        publish: &dyn Fn(String),
    ) -> Vec<(RelPath, Option<Card>)> {
        let threads = std::thread::available_parallelism()
            .map_or(1, |n| n.get())
            .min(MAX_THREADS)
            .min(work.len());
        let next = AtomicUsize::new(0);
        let (done, finished) = mpsc::channel();
        std::thread::scope(|scope| {
            for _ in 0..threads {
                let done = done.clone();
                let next = &next;
                scope.spawn(move || {
                    while let Some(item) = work.get(next.fetch_add(1, AtomicOrdering::Relaxed)) {
                        let card = std::panic::catch_unwind(AssertUnwindSafe(|| {
                            self.render_card(item, syntax)
                        }))
                        .unwrap_or_else(|_| Some(self.failed_card(item)));
                        if done.send((item, card)).is_err() {
                            break;
                        }
                    }
                });
            }
            drop(done);
            let mut replaced = Vec::new();
            let mut last = Instant::now();
            loop {
                match finished.recv_timeout(PUBLISH_EVERY.saturating_sub(last.elapsed())) {
                    // No card: a side vanished after the scan, so the entry stays stale
                    Ok((_, None)) => {}
                    Ok((item, Some(card))) => {
                        if let Some(entry) = self.lock().entries.get_mut(&item.rel) {
                            let old = entry.card.replace(card);
                            replaced.push((item.rel.clone(), old));
                        }
                    }
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => break,
                }
                if last.elapsed() >= PUBLISH_EVERY && self.vanished().is_none() {
                    self.publish_if_changed(publish);
                    last = Instant::now();
                }
            }
            replaced
        })
    }

    fn failed_card(&self, item: &Work) -> Card {
        let html = note_html(NOTE_FAILED);
        Card {
            key: item.key.clone(),
            rev: fnv1a(html.as_bytes()),
            html,
            added: 0,
            removed: 0,
            skip: Some(NOTE_FAILED.to_string()),
            capped: item.capped,
        }
    }

    /// `None` when a side the scan saw is gone, which is not the same as an empty file.
    fn render_card(&self, item: &Work, syntax: Option<&SyntaxTheme>) -> Option<Card> {
        #[cfg(test)]
        if item.rel.display() == PANIC_FILE {
            panic!("diff failed");
        }
        let read = |side: &FolderSide, present: bool| {
            if present {
                side.read(&item.rel)
            } else {
                Side::Missing
            }
        };
        let (old_present, new_present) =
            (item.status != Status::Added, item.status != Status::Removed);
        let old = read(&self.old, old_present);
        let new = read(&self.new, new_present);
        if (old_present && old == Side::Missing) || (new_present && new == Side::Missing) {
            return None;
        }
        let skip = [&old, &new].into_iter().find_map(|side| match side {
            Side::Binary => Some(NOTE_BINARY.to_string()),
            Side::NotUtf8 => Some(NOTE_NOT_UTF8.to_string()),
            Side::TooLarge(_) => Some(note_too_large()),
            Side::Unreadable(e) => Some(format!("Not shown: could not read the file ({e}).")),
            Side::Missing | Side::Text(_) => None,
        });
        let mut card = Card {
            key: item.key.clone(),
            html: String::new(),
            added: 0,
            removed: 0,
            rev: 0,
            skip,
            capped: item.capped,
        };
        if let Some(note) = &card.skip {
            card.html = note_html(note);
        } else {
            let text = |side: &Side| match side {
                Side::Text(text) => text.clone(),
                _ => String::new(),
            };
            let mut opts = DiffOptions {
                syntax_theme: syntax,
                context: Some(3),
                layout: self.layout,
                labels: None,
                ..Default::default()
            };
            if item.capped {
                // Only the counts are shown, so skip the costly highlighting
                opts.highlight_limit = 0;
                opts.words = false;
            }
            #[cfg(test)]
            self.diffs.fetch_add(1, AtomicOrdering::SeqCst);
            let diff = birta_core::diff::diff(&text(&old), &text(&new), &opts);
            card.added = diff.stats.added;
            card.removed = diff.stats.removed;
            card.html = if item.capped {
                note_html(&note_max_files())
            } else {
                diff.html
            };
        }
        card.rev = fnv1a(card.html.as_bytes());
        Some(card)
    }

    fn publish_if_changed(&self, publish: &dyn Fn(String)) {
        let html = {
            let mut state = self.lock();
            let html = self.assemble(&state);
            if html == state.page {
                return;
            }
            state.page.clone_from(&html);
            html
        };
        publish(html);
    }

    fn report_once(&self) {
        let mut state = self.lock();
        if state.reported {
            return;
        }
        state.reported = true;
        let count = |status| {
            state
                .entries
                .values()
                .filter(|e| e.status == status)
                .count()
        };
        let skipped = skipped(&state);
        if let Some(note) = &self.identical_note
            && state
                .entries
                .values()
                .all(|e| e.status == Status::Unchanged)
        {
            eprintln!("birta: {note}");
        }
        eprintln!(
            "birta: compared {} markdown files: {} added, {} removed, {} changed, {} unchanged{}",
            state.entries.len(),
            count(Status::Added),
            count(Status::Removed),
            count(Status::Changed),
            count(Status::Unchanged),
            if skipped > 0 {
                format!("; {skipped} skipped")
            } else {
                String::new()
            },
        );
    }

    /// The page HTML that goes inside `#content`.
    fn assemble(&self, state: &FolderState) -> String {
        let changed: Vec<(&RelPath, &Entry)> = state
            .entries
            .iter()
            .filter(|(_, e)| e.status != Status::Unchanged)
            .collect();
        let mut out = String::new();
        let _ = writeln!(
            out,
            "<div class=\"birta-files\" data-files=\"{}\">",
            changed.len()
        );
        for banner in [state.freeze.banner(), self.nested_note.as_ref()]
            .into_iter()
            .flatten()
        {
            let _ = writeln!(
                out,
                "<div class=\"birta-files-banner\">{}</div>",
                escape(banner)
            );
        }
        let [old_label, new_label] = &self.labels;
        if changed.is_empty() {
            let note = self
                .identical_note
                .clone()
                .unwrap_or_else(|| format!("No differences between {old_label} and {new_label}."));
            let _ = writeln!(
                out,
                "<div class=\"birta-diff-note\">{}</div>",
                escape(&note)
            );
            out.push_str("</div>");
            return out;
        }

        let cards = changed.iter().filter_map(|(_, e)| e.card.as_ref());
        let (added, removed) = cards.fold((0, 0), |(a, r), c| (a + c.added, r + c.removed));
        let _ = writeln!(
            out,
            "<div class=\"birta-files-bar\">\
             <span class=\"birta-files-roots\">{} \u{2192} {}</span>\
             <span class=\"birta-files-count\">{} file{} changed</span>{}\
             <button type=\"button\" data-action=\"expand-all\">Expand all</button>\
             <button type=\"button\" data-action=\"collapse-all\">Collapse all</button></div>",
            escape(old_label),
            escape(new_label),
            changed.len(),
            if changed.len() == 1 { "" } else { "s" },
            stat_html(added, removed),
        );

        out.push_str("<ul class=\"birta-files-list\">\n");
        for (rel, entry) in &changed {
            let path = escape(&rel.display());
            let _ = writeln!(
                out,
                "<li data-status=\"{}\">{}<a href=\"#diff-{}\" title=\"{path}\">{path}</a>{}</li>",
                entry.status.as_str(),
                status_icon(entry.status),
                anchor(rel),
                card_stat(entry.card.as_ref()),
            );
        }
        out.push_str("</ul>\n");

        let other = if state.other_files == 1 {
            "other file not compared"
        } else {
            "other files not compared"
        };
        let parts = [
            (state.entries.len() - changed.len(), "unchanged"),
            (skipped(state), "skipped"),
            (state.other_files, other),
        ];
        let parts: Vec<String> = parts
            .iter()
            .filter(|(n, _)| *n > 0)
            .map(|(n, what)| format!("{n} {what}"))
            .collect();
        if !parts.is_empty() {
            let _ = writeln!(
                out,
                "<div class=\"birta-files-note\">{}</div>",
                parts.join(" \u{b7} ")
            );
        }

        let mut budget = MAX_PAGE_BYTES;
        for (rel, entry) in &changed {
            let id = anchor(rel);
            let path = escape(&rel.display());
            let over_budget;
            let (body, body_rev) = match &entry.card {
                None => {
                    let body =
                        format!("<div class=\"birta-file-note\" data-pending>{NOTE_PENDING}</div>");
                    let rev = fnv1a(body.as_bytes());
                    (body, rev)
                }
                Some(card) if card.skip.is_none() && !card.capped => {
                    over_budget = card.html.len() > budget;
                    if over_budget {
                        budget = 0;
                        let body = note_html(&note_max_bytes());
                        let rev = fnv1a(body.as_bytes());
                        (body, rev)
                    } else {
                        budget -= card.html.len();
                        (card.html.clone(), card.rev)
                    }
                }
                Some(card) => (card.html.clone(), card.rev),
            };
            let open = entry
                .card
                .as_ref()
                .is_none_or(|card| card.added + card.removed <= COLLAPSE_LINES);
            let stat = card_stat(entry.card.as_ref());
            // The client keeps a card whose rev is unchanged, head included
            let status = entry.status.as_str();
            let head = format!("{status}\0{stat}\0{open}\0{body_rev:016x}");
            let rev = fnv1a(head.as_bytes());
            let _ = writeln!(
                out,
                "<details class=\"birta-file\" id=\"diff-{id}\" data-file-id=\"{id}\" \
                 data-rev=\"{rev:016x}\" data-status=\"{}\" aria-label=\"{path}\"{}>\
                 <summary class=\"birta-file-head\">{CHEVRON}\
                 <span class=\"birta-file-path\" title=\"{path}\">{path}</span>{}</summary>\
                 <div class=\"birta-file-body\">{body}</div></details>",
                status,
                if open { " open" } else { "" },
                stat,
            );
        }
        out.push_str("</div>");
        out
    }
}

/// A file name that makes `render_card` panic, to test that a panic stays in its card.
#[cfg(test)]
const PANIC_FILE: &str = "birta-test-panic.md";

/// Files whose diff is not shown because a side is binary, too large and so on.
fn skipped(state: &FolderState) -> usize {
    state
        .entries
        .values()
        .filter_map(|e| e.card.as_ref())
        .filter(|card| card.skip.is_some())
        .count()
}

fn card_stat(card: Option<&Card>) -> String {
    match card {
        Some(card) if card.skip.is_none() => stat_html(card.added, card.removed),
        _ => String::new(),
    }
}

fn stat_html(added: usize, removed: usize) -> String {
    // As on GitHub, a zero side is left out unless both are zero
    let both_zero = added == 0 && removed == 0;
    let add = if added > 0 || both_zero {
        format!("<span class=\"birta-add\">+{added}</span>")
    } else {
        String::new()
    };
    let del = if removed > 0 || both_zero {
        format!("<span class=\"birta-del\">-{removed}</span>")
    } else {
        String::new()
    };
    let gap = if add.is_empty() || del.is_empty() {
        ""
    } else {
        " "
    };
    format!(
        "<span class=\"birta-files-stat\" aria-label=\"Lines changed: {added} additions &amp; \
         {removed} deletions\">{add}{gap}{del}</span>"
    )
}

fn note_html(note: &str) -> String {
    format!("<div class=\"birta-file-note\">{}</div>", escape(note))
}

/// A card's id: 16 hex digits of FNV-1a 64 over the path's bytes, stable across runs.
fn anchor(rel: &RelPath) -> String {
    format!("{:016x}", fnv1a(rel.0.as_encoded_bytes()))
}

pub(crate) const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;

pub(crate) fn fnv1a(bytes: &[u8]) -> u64 {
    fnv1a_from(FNV_OFFSET, bytes)
}

/// Continues an FNV-1a hash over more bytes.
pub(crate) fn fnv1a_from(mut hash: u64, bytes: &[u8]) -> u64 {
    for &byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(c),
        }
    }
    out
}

// Primer Octicons (MIT), 16px.
const CHEVRON: &str = "<svg class=\"birta-file-chevron\" aria-hidden=\"true\" width=\"16\" height=\"16\" viewBox=\"0 0 16 16\" fill=\"currentColor\"><path d=\"M12.78 5.22a.749.749 0 0 1 0 1.06l-4.25 4.25a.749.749 0 0 1-1.06 0L3.22 6.28a.749.749 0 1 1 1.06-1.06L8 8.939l3.72-3.719a.749.749 0 0 1 1.06 0Z\"/></svg>";

fn status_icon(status: Status) -> String {
    let (label, path) = match status {
        Status::Added => (
            "Added",
            "M2 1.75C2 .784 2.784 0 3.75 0h6.586c.464 0 .909.184 1.237.513l2.914 2.914c.329.328.513.773.513 1.237v9.586A1.75 1.75 0 0 1 13.25 16h-9.5A1.75 1.75 0 0 1 2 14.25Zm1.75-.25a.25.25 0 0 0-.25.25v12.5c0 .138.112.25.25.25h9.5a.25.25 0 0 0 .25-.25V4.664a.25.25 0 0 0-.073-.177l-2.914-2.914a.25.25 0 0 0-.177-.073Zm4.48 3.758a.75.75 0 0 1 .755.745l.01 1.497h1.497a.75.75 0 0 1 0 1.5H9v1.507a.75.75 0 0 1-1.5 0V9.005l-1.502.01a.75.75 0 0 1-.01-1.5l1.507-.01-.01-1.492a.75.75 0 0 1 .745-.755Z",
        ),
        Status::Removed => (
            "Removed",
            "M2 1.75C2 .784 2.784 0 3.75 0h6.586c.464 0 .909.184 1.237.513l2.914 2.914c.329.328.513.773.513 1.237v9.586A1.75 1.75 0 0 1 13.25 16h-9.5A1.75 1.75 0 0 1 2 14.25Zm1.75-.25a.25.25 0 0 0-.25.25v12.5c0 .138.112.25.25.25h9.5a.25.25 0 0 0 .25-.25V4.664a.25.25 0 0 0-.073-.177l-2.914-2.914a.25.25 0 0 0-.177-.073Zm4.5 6h2.242a.75.75 0 0 1 0 1.5h-2.24l-2.254.015a.75.75 0 0 1-.01-1.5Z",
        ),
        Status::Changed | Status::Unchanged => (
            "Changed",
            "M1 1.75C1 .784 1.784 0 2.75 0h7.586c.464 0 .909.184 1.237.513l2.914 2.914c.329.328.513.773.513 1.237v9.586A1.75 1.75 0 0 1 13.25 16H2.75A1.75 1.75 0 0 1 1 14.25Zm1.75-.25a.25.25 0 0 0-.25.25v12.5c0 .138.112.25.25.25h10.5a.25.25 0 0 0 .25-.25V4.664a.25.25 0 0 0-.073-.177l-2.914-2.914a.25.25 0 0 0-.177-.073ZM8 3.25a.75.75 0 0 1 .75.75v1.5h1.5a.75.75 0 0 1 0 1.5h-1.5v1.5a.75.75 0 0 1-1.5 0V7h-1.5a.75.75 0 0 1 0-1.5h1.5V4A.75.75 0 0 1 8 3.25Zm-3 8a.75.75 0 0 1 .75-.75h4.5a.75.75 0 0 1 0 1.5h-4.5a.75.75 0 0 1-.75-.75Z",
        ),
    };
    format!(
        "<svg class=\"birta-files-icon\" role=\"img\" aria-label=\"{label}\" width=\"16\" \
         height=\"16\" viewBox=\"0 0 16 16\" fill=\"currentColor\"><path d=\"{path}\"/></svg>"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::process::Command;
    use std::time::SystemTime;

    fn tree(root: &Path, files: &[(&str, &[u8])]) {
        for (rel, bytes) in files {
            let path = root.join(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, bytes).unwrap();
        }
    }

    fn names(scan: &Scan) -> Vec<String> {
        scan.files.keys().map(RelPath::display).collect()
    }

    fn git_init(dir: &Path) {
        let status = Command::new("git")
            .args(["init", "-q"])
            .current_dir(dir)
            .status()
            .unwrap();
        assert!(status.success());
    }

    #[test]
    fn only_markdown_extensions_are_eligible() {
        let dir = tempfile::tempdir().unwrap();
        tree(
            dir.path(),
            &[
                ("a.md", b"a"),
                ("README.MD", b"r"),
                ("b.markdown", b"b"),
                ("c.Markdown", b"c"),
                ("notes.txt", b"t"),
                ("main.rs", b"m"),
                ("md", b"no extension"),
            ],
        );
        let scan = scan(dir.path(), None).unwrap();
        assert_eq!(
            names(&scan),
            ["README.MD", "a.md", "b.markdown", "c.Markdown"]
        );
        assert_eq!(scan.other_files, 3);
    }

    #[test]
    fn hidden_entries_below_the_root_are_skipped() {
        let dir = tempfile::tempdir().unwrap();
        tree(
            dir.path(),
            &[
                ("a.md", b"a"),
                (".obsidian/x.md", b"x"),
                (".git/y.md", b"y"),
                ("docs/.hidden.md", b"h"),
            ],
        );
        let scan = scan(dir.path(), None).unwrap();
        assert_eq!(names(&scan), ["a.md"]);
        assert!(!scan.dirs.contains_key(&dir.path().join(".obsidian")));
    }

    #[test]
    fn a_root_named_with_a_dot_is_walked() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join(".difftool-right");
        tree(&root, &[("a.md", b"a"), ("sub/b.md", b"b")]);
        let scan = scan(&root, None).unwrap();
        assert_eq!(names(&scan), ["a.md", "sub/b.md"]);
        assert!(scan.dirs.contains_key(&root));
        assert!(scan.dirs.contains_key(&root.join("sub")));
    }

    #[test]
    fn gitignore_applies_inside_a_repository() {
        let dir = tempfile::tempdir().unwrap();
        git_init(dir.path());
        tree(
            dir.path(),
            &[
                (".gitignore", b"build/\nskip.md\n"),
                ("a.md", b"a"),
                ("skip.md", b"s"),
                ("build/out.md", b"o"),
            ],
        );
        let scan = scan(dir.path(), None).unwrap();
        assert_eq!(names(&scan), ["a.md"]);
        assert!(scan.dirs.contains_key(&dir.path().join(".gitignore")));
    }

    #[test]
    fn gitignore_in_a_parent_of_the_root_is_recorded() {
        let dir = tempfile::tempdir().unwrap();
        git_init(dir.path());
        tree(
            dir.path(),
            &[
                (".gitignore", b"skip.md\n"),
                ("docs/a.md", b"a"),
                ("docs/skip.md", b"s"),
            ],
        );
        let scan = scan(&dir.path().join("docs"), None).unwrap();
        assert_eq!(names(&scan), ["a.md"]);
        assert!(scan.dirs.contains_key(&dir.path().join(".gitignore")));
    }

    #[test]
    fn gitignore_is_not_applied_outside_a_repository() {
        let dir = tempfile::tempdir().unwrap();
        tree(
            dir.path(),
            &[
                (".gitignore", b"skip.md\n"),
                ("a.md", b"a"),
                ("skip.md", b"s"),
            ],
        );
        let scan = scan(dir.path(), None).unwrap();
        assert_eq!(names(&scan), ["a.md", "skip.md"]);
    }

    #[cfg(unix)]
    #[test]
    fn directory_symlinks_are_not_followed() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        tree(dir.path(), &[("a.md", b"a")]);
        tree(outside.path(), &[("x.md", b"x")]);
        symlink(outside.path(), dir.path().join("linked")).unwrap();
        symlink(dir.path(), dir.path().join("loop")).unwrap();
        symlink(dir.path(), dir.path().join("loop.md")).unwrap();
        let scan = scan(dir.path(), None).unwrap();
        assert_eq!(names(&scan), ["a.md"]);
        assert!(scan.link_targets.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn file_symlinks_are_read_through() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        tree(outside.path(), &[("x.md", b"outside")]);
        let target = outside.path().join("x.md");
        symlink(&target, dir.path().join("x.md")).unwrap();
        let scan = scan(dir.path(), None).unwrap();
        assert_eq!(names(&scan), ["x.md"]);
        assert_eq!(scan.link_targets, [target.canonicalize().unwrap()]);
        assert_eq!(
            read_side(&dir.path().join("x.md")),
            Side::Text("outside".into())
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_markdown_link_to_a_file_that_is_not_markdown_is_not_read() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        tree(outside.path(), &[("id_ed25519", b"secret")]);
        let link = dir.path().join("key.md");
        symlink(outside.path().join("id_ed25519"), &link).unwrap();
        let scan = scan(dir.path(), None).unwrap();
        assert_eq!(names(&scan), ["key.md"]);
        assert_eq!(
            read_side(&link),
            Side::Unreadable(NOTE_LINK_NOT_MARKDOWN.into())
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_link_found_by_look_up_is_checked_too() {
        use std::os::unix::fs::symlink;
        let old = tempfile::tempdir().unwrap();
        let new = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        tree(
            outside.path(),
            &[("id_ed25519", b"secret"), ("notes.MD", b"linkedtoken")],
        );
        // Ignored on the old side only, so the old side's copy is found by look-up
        tree(old.path(), &[(".gitignore", b"*.md\n")]);
        fs::create_dir(old.path().join(".git")).unwrap();
        tree(new.path(), &[("key.md", b"new"), ("notes.md", b"new")]);
        symlink(outside.path().join("id_ed25519"), old.path().join("key.md")).unwrap();
        symlink(outside.path().join("notes.MD"), old.path().join("notes.md")).unwrap();
        let diff = FolderDiff::open(folders(old.path(), new.path()), Layout::Auto).unwrap();
        let page = settled(&start(&diff));
        let unreadable = format!("could not read the file ({NOTE_LINK_NOT_MARKDOWN})");
        assert_eq!(page.matches(&unreadable).count(), 1);
        assert!(!page.contains("secret"));
        assert!(page.contains("linkedtoken"));
    }

    #[cfg(unix)]
    #[test]
    fn a_broken_symlink_is_listed_and_unreadable() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let link = dir.path().join("gone.md");
        symlink(dir.path().join("nowhere.md"), &link).unwrap();
        let scan = scan(dir.path(), None).unwrap();
        assert_eq!(names(&scan), ["gone.md"]);
        assert!(matches!(read_side(&link), Side::Unreadable(_)));
    }

    #[cfg(unix)]
    #[test]
    fn a_fifo_is_neither_listed_nor_read() {
        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("x.md");
        let status = Command::new("mkfifo").arg(&fifo).status().unwrap();
        assert!(status.success());
        let scan = scan(dir.path(), None).unwrap();
        assert!(scan.files.is_empty());
        assert_eq!(scan.other_files, 0);
        assert_eq!(read_side(&fifo), Side::Missing);
    }

    #[test]
    fn a_nul_inside_the_window_means_binary() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.md");
        let mut bytes = vec![b'a'; 9000];
        bytes[BINARY_WINDOW - 1] = 0;
        fs::write(&path, &bytes).unwrap();
        assert_eq!(read_side(&path), Side::Binary);

        bytes[BINARY_WINDOW - 1] = b'a';
        bytes[BINARY_WINDOW] = 0;
        fs::write(&path, &bytes).unwrap();
        assert!(matches!(read_side(&path), Side::Text(_)));
    }

    #[test]
    fn latin1_is_not_utf8() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.md");
        fs::write(&path, b"caf\xe9 au lait\n").unwrap();
        assert_eq!(read_side(&path), Side::NotUtf8);
    }

    #[test]
    fn a_large_file_is_too_large() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.md");
        fs::write(&path, vec![b'a'; 300 * 1024]).unwrap();
        assert_eq!(read_side(&path), Side::TooLarge(300 * 1024));

        fs::write(&path, vec![b'a'; MAX_FILE_BYTES as usize]).unwrap();
        assert!(matches!(read_side(&path), Side::Text(_)));
    }

    #[test]
    fn a_missing_file_is_missing() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(read_side(&dir.path().join("none.md")), Side::Missing);
    }

    #[test]
    fn prune_leaves_out_a_nested_root() {
        let dir = tempfile::tempdir().unwrap();
        tree(
            dir.path(),
            &[("a.md", b"a"), ("old/a.md", b"o"), ("older/b.md", b"b")],
        );
        let pruned = dir.path().join("old");
        let scan = scan(dir.path(), Some(&pruned)).unwrap();
        assert_eq!(names(&scan), ["a.md", "older/b.md"]);
        assert!(!scan.dirs.contains_key(&pruned));
    }

    #[test]
    fn a_file_ignored_on_one_side_is_changed_not_added() {
        let old = tempfile::tempdir().unwrap();
        let new = tempfile::tempdir().unwrap();
        git_init(old.path());
        tree(
            old.path(),
            &[(".gitignore", b"draft.md\n"), ("draft.md", b"old")],
        );
        tree(new.path(), &[("draft.md", b"new"), ("only-new.md", b"n")]);
        let mut old_scan = scan(old.path(), None).unwrap();
        let mut new_scan = scan(new.path(), None).unwrap();
        assert!(old_scan.files.is_empty());

        fill_missing(
            &mut old_scan,
            old.path(),
            None,
            &mut new_scan,
            new.path(),
            None,
        )
        .unwrap();
        assert_eq!(names(&old_scan), ["draft.md"]);
        assert_eq!(names(&new_scan), ["draft.md", "only-new.md"]);
    }

    #[test]
    fn paths_are_ordered_by_bytes() {
        let dir = tempfile::tempdir().unwrap();
        tree(
            dir.path(),
            &[("a.md", b"1"), ("a/b.md", b"2"), ("a-b.md", b"3")],
        );
        let scan = scan(dir.path(), None).unwrap();
        assert_eq!(names(&scan), ["a-b.md", "a.md", "a/b.md"]);
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_names_stay_distinct() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;
        let dir = tempfile::tempdir().unwrap();
        for name in [&b"caf\xe9.md"[..], &b"caf\xe8.md"[..]] {
            fs::write(dir.path().join(OsStr::from_bytes(name)), b"x").unwrap();
        }
        let scan = scan(dir.path(), None).unwrap();
        assert_eq!(scan.files.len(), 2);
    }

    #[test]
    fn more_than_the_limit_fails() {
        let dir = tempfile::tempdir().unwrap();
        for i in 0..=MAX_FILES {
            fs::write(dir.path().join(format!("{i}.md")), b"").unwrap();
        }
        let err = scan(dir.path(), None).unwrap_err().to_string();
        assert_eq!(
            err,
            format!(
                "{} has more than 10000 markdown files; compare a subfolder",
                dir.path().display()
            )
        );

        fs::remove_file(dir.path().join("0.md")).unwrap();
        assert_eq!(scan(dir.path(), None).unwrap().files.len(), MAX_FILES);
    }

    #[test]
    fn a_root_that_is_not_a_folder_is_not_walked() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.md");
        fs::write(&file, b"a").unwrap();
        assert!(scan(&file, None).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn lookup_does_not_follow_a_directory_symlink() {
        use std::os::unix::fs::symlink;
        let old = tempfile::tempdir().unwrap();
        let new = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        tree(old.path(), &[("notes/a.md", b"old")]);
        tree(elsewhere.path(), &[("a.md", b"outside")]);
        symlink(elsewhere.path(), new.path().join("notes")).unwrap();
        let mut old_scan = scan(old.path(), None).unwrap();
        let mut new_scan = scan(new.path(), None).unwrap();
        fill_missing(
            &mut old_scan,
            old.path(),
            None,
            &mut new_scan,
            new.path(),
            None,
        )
        .unwrap();
        assert!(new_scan.files.is_empty());
    }

    #[test]
    fn secret_shaped_markdown_is_never_compared() {
        assert!(is_comparable(Path::new("docs/notes.md")));
        assert!(is_comparable(Path::new("id_mapping.md")));
        for path in ["docs/.env.md", "x/.envrc.markdown", ".env.production.md"] {
            assert!(!is_comparable(Path::new(path)), "{path}");
        }
    }

    #[test]
    fn lookup_reaches_into_a_hidden_folder() {
        let old = tempfile::tempdir().unwrap();
        let new = tempfile::tempdir().unwrap();
        tree(old.path(), &[("a.md", b"old")]);
        tree(new.path(), &[(".hidden/a.md", b"new"), ("a.md", b"new")]);
        let mut old_scan = scan(old.path(), None).unwrap();
        let mut new_scan = scan(new.path(), None).unwrap();
        tree(old.path(), &[(".hidden/a.md", b"old")]);
        new_scan.files.insert(
            RelPath::new(Path::new(".hidden/a.md")),
            (SystemTime::UNIX_EPOCH, 0),
        );
        fill_missing(
            &mut old_scan,
            old.path(),
            None,
            &mut new_scan,
            new.path(),
            None,
        )
        .unwrap();
        assert_eq!(names(&old_scan), [".hidden/a.md", "a.md"]);
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_root_records_itself_and_its_gitignore() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        tree(
            dir.path(),
            &[("real/.gitignore", b"x\n"), ("real/a.md", b"a")],
        );
        let link = dir.path().join("link");
        symlink(dir.path().join("real"), &link).unwrap();
        let scan = scan(&link, None).unwrap();
        assert_eq!(names(&scan), ["a.md"]);
        assert!(scan.dirs.contains_key(&link));
        assert!(scan.dirs.contains_key(&link.join(".gitignore")));
    }

    /// `path` spelled relative to the working directory, which tests never change.
    fn relative(path: &Path) -> PathBuf {
        let cwd = std::env::current_dir().unwrap();
        let mut rel = PathBuf::new();
        for _ in cwd.components().skip(1) {
            rel.push("..");
        }
        rel.join(path.strip_prefix("/").unwrap())
    }

    #[test]
    fn a_relative_root_records_the_gitignore_above_it() {
        let dir = tempfile::tempdir().unwrap();
        git_init(dir.path());
        tree(
            dir.path(),
            &[
                (".gitignore", b"skip.md\n"),
                ("docs/a.md", b"a"),
                ("docs/skip.md", b"s"),
            ],
        );
        let root = relative(&dir.path().join("docs"));
        assert!(root.is_relative());
        let scan = scan(&root, None).unwrap();
        assert_eq!(names(&scan), ["a.md"]);
        let gitignore = dir.path().canonicalize().unwrap().join(".gitignore");
        assert!(scan.dirs.contains_key(&gitignore));
    }

    #[test]
    fn a_root_that_is_a_repository_ignores_gitignore_files_above_it() {
        let dir = tempfile::tempdir().unwrap();
        tree(dir.path(), &[(".gitignore", b"x\n"), ("repo/a.md", b"a")]);
        let repo = dir.path().join("repo");
        git_init(&repo);
        let scan = scan(&repo, None).unwrap();
        let above = dir.path().canonicalize().unwrap().join(".gitignore");
        assert!(!scan.dirs.contains_key(&above));
        assert!(!scan.dirs.contains_key(&dir.path().join(".gitignore")));
    }

    #[cfg(unix)]
    #[test]
    fn opening_a_fifo_does_not_block() {
        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("x.md");
        let status = Command::new("mkfifo").arg(&fifo).status().unwrap();
        assert!(status.success());
        assert_eq!(read_open(&fifo), Side::Missing);
    }

    #[test]
    fn lookup_stays_out_of_a_pruned_root() {
        let dir = tempfile::tempdir().unwrap();
        let docs = dir.path().join("docs");
        let inner = docs.join("old");
        tree(
            &docs,
            &[("old/x.md", b"inner"), ("old/old/x.md", b"nested")],
        );
        let mut outer_scan = scan(&docs, Some(&inner)).unwrap();
        let mut inner_scan = scan(&inner, None).unwrap();
        assert_eq!(names(&inner_scan), ["old/x.md", "x.md"]);
        fill_missing(
            &mut outer_scan,
            &docs,
            Some(&inner),
            &mut inner_scan,
            &inner,
            None,
        )
        .unwrap();
        assert!(outer_scan.files.is_empty());
    }

    #[test]
    fn lookup_cannot_push_a_side_over_the_limit() {
        let old = tempfile::tempdir().unwrap();
        let new = tempfile::tempdir().unwrap();
        git_init(new.path());
        tree(
            new.path(),
            &[(".gitignore", b"extra.md\n"), ("extra.md", b"e")],
        );
        for i in 0..MAX_FILES {
            fs::write(new.path().join(format!("{i}.md")), b"").unwrap();
        }
        tree(old.path(), &[("extra.md", b"e")]);
        let mut old_scan = scan(old.path(), None).unwrap();
        let mut new_scan = scan(new.path(), None).unwrap();
        let err = fill_missing(
            &mut old_scan,
            old.path(),
            None,
            &mut new_scan,
            new.path(),
            None,
        )
        .unwrap_err()
        .to_string();
        assert_eq!(
            err,
            format!(
                "{} has more than 10000 markdown files; compare a subfolder",
                new.path().display()
            )
        );
    }

    #[cfg(unix)]
    #[test]
    fn lookup_keeps_a_broken_link_ignored_on_its_side() {
        use std::os::unix::fs::symlink;
        let old = tempfile::tempdir().unwrap();
        let new = tempfile::tempdir().unwrap();
        git_init(new.path());
        tree(new.path(), &[(".gitignore", b"gone.md\n")]);
        symlink(new.path().join("nowhere.md"), new.path().join("gone.md")).unwrap();
        tree(old.path(), &[("gone.md", b"old")]);
        let mut old_scan = scan(old.path(), None).unwrap();
        let mut new_scan = scan(new.path(), None).unwrap();
        assert!(new_scan.files.is_empty());
        fill_missing(
            &mut old_scan,
            old.path(),
            None,
            &mut new_scan,
            new.path(),
            None,
        )
        .unwrap();
        assert_eq!(names(&new_scan), ["gone.md"]);
    }

    fn folders(old: &Path, new: &Path) -> DiffSpec {
        let folder = |root: &Path| DiffInput::Folder {
            root: root.to_path_buf(),
            prune: None,
        };
        DiffSpec {
            old: folder(old),
            new: folder(new),
            identical_note: None,
        }
    }

    /// Starts the worker with class-mode syntax; each published page arrives on the receiver.
    fn start(diff: &FolderDiff) -> mpsc::Receiver<String> {
        let (tx, rx) = mpsc::channel();
        diff.start(None, SyntaxId::Classes, move |page| {
            let _ = tx.send(page);
        })
        .unwrap();
        rx
    }

    fn settled(pages: &mpsc::Receiver<String>) -> String {
        loop {
            let page = pages.recv_timeout(Duration::from_secs(30)).unwrap();
            if !page.contains("data-pending") {
                return page;
            }
        }
    }

    fn jobs_done(diff: &FolderDiff, n: usize) {
        let until = Instant::now() + Duration::from_secs(30);
        while diff.shared.jobs.load(AtomicOrdering::SeqCst) < n {
            assert!(Instant::now() < until, "worker did not finish {n} jobs");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn diffs(diff: &FolderDiff) -> usize {
        diff.shared.diffs.load(AtomicOrdering::SeqCst)
    }

    fn sample() -> (tempfile::TempDir, tempfile::TempDir) {
        let old = tempfile::tempdir().unwrap();
        let new = tempfile::tempdir().unwrap();
        tree(
            old.path(),
            &[
                ("removed.md", b"gone\n"),
                ("docs/a.md", b"one\ntwo\n"),
                ("docs/b.md", b"x\n"),
                ("same.md", b"same\n"),
            ],
        );
        tree(
            new.path(),
            &[
                ("added.md", b"fresh\n"),
                ("docs/a.md", b"one\n2\n"),
                ("docs/b.md", b"y\nz\n"),
                ("same.md", b"same\n"),
            ],
        );
        (old, new)
    }

    /// The files under `root` as a folder at a git revision would hold them.
    fn revision(root: &Path) -> DiffInput {
        let walk = scan(root, None).unwrap();
        let files = walk
            .files
            .keys()
            .map(|rel| {
                let bytes = fs::read(root.join(rel.as_path())).unwrap();
                let (len, hash) = (bytes.len() as u64, fnv1a(&bytes));
                let side = classify(bytes, len);
                (rel.clone(), RevisionFile { side, len, hash })
            })
            .collect();
        DiffInput::RevisionFolder {
            label: "HEAD:docs".into(),
            tree: TreeFiles {
                files,
                other_files: walk.other_files,
            },
        }
    }

    fn revision_and_folder(old: &Path, new: &Path) -> DiffSpec {
        DiffSpec {
            old: revision(old),
            new: DiffInput::Folder {
                root: new.to_path_buf(),
                prune: None,
            },
            identical_note: None,
        }
    }

    fn revision_file(bytes: &[u8]) -> RevisionFile {
        let len = bytes.len() as u64;
        let hash = fnv1a(bytes);
        let side = classify(bytes.to_vec(), len);
        RevisionFile { side, len, hash }
    }

    fn revision_side(rel: &RelPath, file: RevisionFile) -> FolderSide {
        let files = BTreeMap::from([(rel.clone(), file)]);
        FolderSide::Revision(TreeFiles {
            files,
            other_files: 0,
        })
    }

    #[test]
    fn a_git_path_is_only_plain_names() {
        let rel = RelPath::from_git(b"sub/a.md").unwrap();
        assert_eq!(rel.display(), "sub/a.md");
        for odd in [
            "/tmp/a.md",
            "sub//a.md",
            "./a.md",
            "sub/../a.md",
            "..",
            "a.md/",
            "",
        ] {
            assert!(RelPath::from_git(odd.as_bytes()).is_none(), "{odd}");
        }
    }

    #[test]
    fn two_revisions_compare_text_by_text_and_never_call_unreadable_files_the_same() {
        let rel = RelPath::new(Path::new("a.md"));
        let same = |a: RevisionFile, b: RevisionFile| {
            revision_side(&rel, a).same_file(&revision_side(&rel, b), &rel)
        };
        assert!(same(revision_file(b"one\n"), revision_file(b"one\n")));
        let mut forged = revision_file(b"two\n");
        forged.hash = fnv1a(b"one\n");
        assert!(!same(revision_file(b"one\n"), forged));
        let unreadable = || RevisionFile {
            side: Side::Unreadable("its name holds a line break".into()),
            len: 0,
            hash: 0,
        };
        assert!(!same(unreadable(), unreadable()));
        assert!(!same(unreadable(), revision_file(b"")));
    }

    #[test]
    fn a_same_length_change_to_a_non_text_file_is_a_change() {
        let rel = RelPath::new(Path::new("a.md"));
        let big = |byte: u8| vec![byte; 300 * 1024];
        let cases: [(Vec<u8>, Vec<u8>); 2] =
            [(b"a\0b".to_vec(), b"a\0c".to_vec()), (big(b'x'), big(b'y'))];
        for (old, new) in cases {
            let disk = tempfile::tempdir().unwrap();
            fs::write(disk.path().join("a.md"), &new).unwrap();
            let disk = FolderSide::Disk {
                root: disk.path().to_path_buf(),
                prune: None,
            };
            let old_side = revision_side(&rel, revision_file(&old));
            let new_side = revision_side(&rel, revision_file(&new));
            assert!(!old_side.same_file(&new_side, &rel));
            assert!(!old_side.same_file(&disk, &rel));
            assert!(new_side.same_file(&revision_side(&rel, revision_file(&new)), &rel));
            assert!(new_side.same_file(&disk, &rel));
        }
    }

    #[test]
    fn a_revision_side_compares_by_content_and_only_the_disk_side_is_watched() {
        let (old, new) = sample();
        for dir in [&old, &new] {
            tree(
                dir.path(),
                &[("img.md", b"a\0b"), ("big.md", &[b'x'; 300 * 1024])],
            );
        }
        let diff =
            FolderDiff::open(revision_and_folder(old.path(), new.path()), Layout::Auto).unwrap();
        let new_name = new.path().file_name().unwrap().to_string_lossy();
        assert_eq!(diff.title(), format!("HEAD:docs \u{2194} {new_name}"));
        let page = settled(&start(&diff));
        for (name, status) in [
            ("removed.md", "removed"),
            ("added.md", "added"),
            ("docs/a.md", "changed"),
            ("docs/b.md", "changed"),
        ] {
            let status = format!("data-status=\"{status}\"");
            assert!(card(&page, name).1.contains(&status), "{name}: {page}");
        }
        for same in ["same.md", "img.md", "big.md"] {
            assert!(!page.contains(&format!("aria-label=\"{same}\"")), "{same}");
        }
        let (roots, links) = diff.watch_paths();
        let roots: Vec<PathBuf> = roots.into_iter().map(|(root, _)| root).collect();
        assert_eq!(roots, [new.path().canonicalize().unwrap()]);
        assert!(links.is_empty());

        jobs_done(&diff, 1);
        let before = diffs(&diff);
        fs::write(new.path().join("docs/b.md"), "y\nz\nw\n").unwrap();
        diff.request(Job::Rescan);
        jobs_done(&diff, 2);
        assert_eq!(diffs(&diff) - before, 1);
        let after = diff.page();
        for name in ["removed.md", "added.md", "docs/a.md", "docs/b.md"] {
            let moved = card(&page, name).0 != card(&after, name).0;
            assert_eq!(moved, name == "docs/b.md", "{name}");
        }
    }

    #[test]
    fn a_file_ignored_on_disk_is_not_removed_at_a_revision() {
        let (old, new) = sample();
        tree(old.path(), &[("drafts/idea.md", b"idea\n")]);
        tree(
            new.path(),
            &[(".gitignore", b"drafts/\n"), ("drafts/idea.md", b"idea\n")],
        );
        git_init(new.path());
        let diff =
            FolderDiff::open(revision_and_folder(old.path(), new.path()), Layout::Auto).unwrap();
        let page = settled(&start(&diff));
        assert!(!page.contains("drafts/idea.md"), "{page}");
        assert!(page.contains("data-files=\"4\""), "{page}");
    }

    #[test]
    fn placeholders_first_then_one_card_per_changed_file() {
        let (old, new) = sample();
        let diff = FolderDiff::open(folders(old.path(), new.path()), Layout::Auto).unwrap();
        let first = diff.page();
        assert!(first.contains("data-files=\"4\""));
        assert_eq!(first.matches("data-pending").count(), 4);

        let page = settled(&start(&diff));
        assert_eq!(page.matches("<details class=\"birta-file\"").count(), 4);
        for status in ["added", "removed"] {
            let card = format!("data-status=\"{status}\" aria-label");
            assert_eq!(page.matches(&card).count(), 1, "{status}");
        }
        assert_eq!(
            page.matches("data-status=\"changed\" aria-label").count(),
            2
        );
        assert!(!page.contains("same.md"));
        assert!(page.contains("<span class=\"birta-files-count\">4 files changed</span>"));
        assert!(page.contains("<div class=\"birta-files-note\">1 unchanged</div>"));
        assert_eq!(page, diff.page());
    }

    #[test]
    fn a_second_identical_job_hits_the_cache() {
        let (old, new) = sample();
        let diff = FolderDiff::open(folders(old.path(), new.path()), Layout::Auto).unwrap();
        let pages = start(&diff);
        let page = settled(&pages);
        jobs_done(&diff, 1);
        let rendered = diffs(&diff);
        assert_eq!(rendered, 4);

        diff.request(Job::Rescan);
        diff.request(Job::Theme(None, SyntaxId::Classes));
        jobs_done(&diff, 2);
        assert_eq!(diffs(&diff), rendered);

        // Jobs run in order, so once this one has rendered, the two above rendered nothing
        let other = SyntaxId::Theme {
            theme: "dracula".into(),
            variant: Variant::Dark,
            syntax: "Dracula".into(),
        };
        diff.request(Job::Theme(None, other));
        let until = Instant::now() + Duration::from_secs(30);
        while diffs(&diff) < rendered * 2 {
            assert!(
                Instant::now() < until,
                "the new syntax id did not re-render"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        jobs_done(&diff, 3);
        assert_eq!(diffs(&diff), rendered * 2);
        // Class-mode cards render the same bytes under either id
        assert!(pages.try_recv().is_err());
        assert_eq!(diff.page(), page);
    }

    #[test]
    fn an_edit_re_renders_only_its_file() {
        let (old, new) = sample();
        let diff = FolderDiff::open(folders(old.path(), new.path()), Layout::Auto).unwrap();
        let pages = start(&diff);
        settled(&pages);
        jobs_done(&diff, 1);
        let rendered = diffs(&diff);

        fs::write(new.path().join("docs/a.md"), "one\nthree\nfour\n").unwrap();
        diff.request(Job::Rescan);
        jobs_done(&diff, 2);
        assert_eq!(diffs(&diff), rendered + 1);
        assert!(settled(&pages).contains("four"));
    }

    #[test]
    fn queued_rescans_coalesce() {
        let (old, new) = sample();
        let diff = FolderDiff::open(folders(old.path(), new.path()), Layout::Auto).unwrap();
        for _ in 0..10 {
            diff.request(Job::Rescan);
        }
        let pages = start(&diff);
        settled(&pages);
        jobs_done(&diff, 1);
        std::thread::sleep(Duration::from_millis(200));
        let jobs = diff.shared.jobs.load(AtomicOrdering::SeqCst);
        assert!((1..=2).contains(&jobs), "{jobs} jobs");
        assert_eq!(diffs(&diff), 4);
    }

    #[test]
    fn the_file_past_the_cap_gets_a_note() {
        let old = tempfile::tempdir().unwrap();
        let new = tempfile::tempdir().unwrap();
        for i in 0..=MAX_RENDERED {
            let name = format!("f{i:03}.md");
            fs::write(old.path().join(&name), format!("old {i}\n")).unwrap();
            fs::write(new.path().join(&name), format!("new {i}\n")).unwrap();
        }
        let diff = FolderDiff::open(folders(old.path(), new.path()), Layout::Auto).unwrap();
        let page = settled(&start(&diff));
        assert!(page.contains("201 files changed"));
        assert_eq!(page.matches(&note_max_files()).count(), 1);
        let last = page
            .find(&format!("id=\"diff-{}\"", anchor(&rel("f200.md"))))
            .unwrap();
        assert!(page[last..].contains(&note_max_files()));
        assert!(!page[..last].contains(&note_max_files()));
        // A capped card still shows its counts
        assert!(page[last..].contains("<span class=\"birta-add\">+1</span>"));
    }

    #[test]
    fn a_vanished_root_freezes_the_last_page() {
        let (old, new) = sample();
        let diff = FolderDiff::open(folders(old.path(), new.path()), Layout::Auto).unwrap();
        let pages = start(&diff);
        settled(&pages);
        let label = old
            .path()
            .canonicalize()
            .unwrap()
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();

        fs::remove_dir_all(old.path()).unwrap();
        diff.request(Job::Rescan);
        let page = pages.recv_timeout(Duration::from_secs(30)).unwrap();
        let banner = format!(
            "<div class=\"birta-files-banner\">{label} no longer exists; showing the last comparison.</div>"
        );
        assert!(page.contains(&banner));
        assert_eq!(page.matches("<details class=\"birta-file\"").count(), 4);
        assert!(!page.contains("data-pending"));
    }

    #[test]
    fn hostile_names_are_escaped() {
        let old = tempfile::tempdir().unwrap();
        let new = tempfile::tempdir().unwrap();
        tree(
            new.path(),
            &[
                ("<img src=x onerror=alert(1)>.md", b"x\n"),
                ("a & \"b\" c.md", b"y\n"),
            ],
        );
        let diff = FolderDiff::open(folders(old.path(), new.path()), Layout::Auto).unwrap();
        let page = settled(&start(&diff));
        assert!(!page.contains("<img"));
        assert!(!page.contains("\"b\""));
        for name in [
            "&lt;img src=x onerror=alert(1)&gt;.md",
            "a &amp; &quot;b&quot; c.md",
        ] {
            assert!(
                page.contains(&format!("title=\"{name}\">{name}</a>")),
                "list: {name}"
            );
            assert!(
                page.contains(&format!(
                    "<span class=\"birta-file-path\" title=\"{name}\">{name}</span>"
                )),
                "head: {name}"
            );
            assert!(
                page.contains(&format!("aria-label=\"{name}\"")),
                "aria: {name}"
            );
        }
    }

    #[test]
    fn anchors_hash_the_path() {
        assert_eq!(anchor(&rel("docs/a.md")), "3347e6dfa511b0ed");
        assert_ne!(anchor(&rel("a/b.md")), anchor(&rel("a-b.md")));
    }

    #[test]
    fn every_card_follows_the_layout_and_has_no_column_heads() {
        let (old, new) = sample();
        let diff = FolderDiff::open(folders(old.path(), new.path()), Layout::Split).unwrap();
        let page = settled(&start(&diff));
        assert_eq!(page.matches("class=\"birta-diff\"").count(), 4);
        assert_eq!(page.matches("data-layout=\"split\"").count(), 4);
        assert!(!page.contains("diff-head"));
    }

    #[test]
    fn limit_notes_name_their_limits() {
        assert_eq!(note_too_large(), "Diff not shown: larger than 256 KiB.");
        assert_eq!(
            note_max_files(),
            "Diff not rendered: the page shows at most 200 changed files. \
             Compare a subfolder to see it."
        );
        assert_eq!(
            note_max_bytes(),
            "Diff not rendered: the page shows at most 24 MiB of diffs. \
             Compare a subfolder to see it."
        );
    }

    #[test]
    fn skipped_sides_show_notes() {
        let old = tempfile::tempdir().unwrap();
        let new = tempfile::tempdir().unwrap();
        tree(
            old.path(),
            &[("bin.md", b"a\0b"), ("latin.md", b"a"), ("big.md", b"a")],
        );
        tree(new.path(), &[("bin.md", b"a\0c"), ("latin.md", b"caf\xe9")]);
        fs::write(new.path().join("big.md"), vec![b'a'; 300 * 1024]).unwrap();
        let diff = FolderDiff::open(folders(old.path(), new.path()), Layout::Auto).unwrap();
        let page = settled(&start(&diff));
        for note in [NOTE_BINARY, NOTE_NOT_UTF8, &note_too_large()] {
            assert!(page.contains(&note_html(note)), "{note}");
        }
        assert!(page.contains("<div class=\"birta-files-note\">3 skipped</div>"));
        assert!(page.contains("3 files changed"));
    }

    #[test]
    fn identical_folders_say_so() {
        let old = tempfile::tempdir().unwrap();
        let new = tempfile::tempdir().unwrap();
        tree(old.path(), &[("a.md", b"a"), ("x.txt", b"x")]);
        tree(new.path(), &[("a.md", b"a")]);
        let diff = FolderDiff::open(folders(old.path(), new.path()), Layout::Auto).unwrap();
        let page = diff.page();
        assert!(page.contains("data-files=\"0\""));
        let [old_label, new_label] = &diff.shared.labels;
        assert!(page.contains(&format!(
            "<div class=\"birta-diff-note\">No differences between {old_label} and {new_label}.</div>"
        )));
        assert!(!page.contains("birta-files-bar"));
    }

    #[test]
    fn one_change_is_singular_and_a_big_one_starts_closed() {
        let old = tempfile::tempdir().unwrap();
        let new = tempfile::tempdir().unwrap();
        tree(old.path(), &[("x.txt", b"x")]);
        let big: String = (0..=COLLAPSE_LINES).map(|i| format!("{i}\n")).collect();
        tree(new.path(), &[("big.md", big.as_bytes()), ("y.txt", b"y")]);
        let diff = FolderDiff::open(folders(old.path(), new.path()), Layout::Auto).unwrap();
        let page = settled(&start(&diff));
        assert!(page.contains("1 file changed"));
        assert!(page.contains("<div class=\"birta-files-note\">1 other file not compared</div>"));
        assert!(page.contains("data-status=\"added\" aria-label=\"big.md\">"));
    }

    #[test]
    fn labels_and_title_follow_the_folder_names() {
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        let (old, new) = (a.path().join("notes"), b.path().join("notes"));
        fs::create_dir_all(&old).unwrap();
        fs::create_dir_all(&new).unwrap();
        let diff = FolderDiff::open(folders(&old, &new), Layout::Auto).unwrap();
        assert_eq!(diff.title(), "notes");
        assert_eq!(diff.shared.labels, ["notes (old)", "notes (new)"]);

        let spec = DiffSpec {
            old: DiffInput::EmptyFolder,
            new: DiffInput::Folder {
                root: new.clone(),
                prune: None,
            },
            identical_note: None,
        };
        let diff = FolderDiff::open(spec, Layout::Auto).unwrap();
        assert_eq!(diff.title(), "/dev/null \u{2194} notes");
    }

    #[test]
    fn a_nested_root_is_noted() {
        let dir = tempfile::tempdir().unwrap();
        let (docs, inner) = (dir.path().join("docs"), dir.path().join("docs/old"));
        tree(&docs, &[("a.md", b"new"), ("old/a.md", b"old")]);
        let spec = DiffSpec {
            old: DiffInput::Folder {
                root: inner.clone(),
                prune: None,
            },
            new: DiffInput::Folder {
                root: docs.clone(),
                prune: Some(inner.clone()),
            },
            identical_note: None,
        };
        let diff = FolderDiff::open(spec, Layout::Auto).unwrap();
        let note = format!(
            "<div class=\"birta-files-banner\">{} is inside {} and was left out of it</div>",
            escape(&inner.display().to_string()),
            escape(&docs.display().to_string())
        );
        assert!(diff.page().contains(&note));
        assert!(diff.page().contains("data-files=\"1\""));
    }

    #[test]
    fn same_contents_compares_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (dir.path().join("a"), dir.path().join("b"));
        let mut bytes = vec![b'a'; 200 * 1024];
        fs::write(&a, &bytes).unwrap();
        fs::write(&b, &bytes).unwrap();
        assert!(same_contents(&a, &b));
        *bytes.last_mut().unwrap() = b'b';
        fs::write(&b, &bytes).unwrap();
        assert!(!same_contents(&a, &b));
        assert!(!same_contents(&a, &dir.path().join("none")));
    }

    fn rel(path: &str) -> RelPath {
        RelPath::new(Path::new(path))
    }

    /// The `data-rev` and the rest of the card for `path` on `page`.
    fn card<'a>(page: &'a str, path: &str) -> (&'a str, &'a str) {
        let start = page
            .find(&format!("id=\"diff-{}\"", anchor(&rel(path))))
            .unwrap();
        let card = &page[start..];
        let card = &card[..card.find("</details>").unwrap()];
        let rev = card.split("data-rev=\"").nth(1).unwrap();
        (&rev[..16], card)
    }

    #[test]
    fn a_capped_card_changes_rev_when_its_head_does() {
        let old = tempfile::tempdir().unwrap();
        let new = tempfile::tempdir().unwrap();
        for i in 0..=MAX_RENDERED + 1 {
            let name = format!("f{i:03}.md");
            fs::write(old.path().join(&name), format!("old {i}\n")).unwrap();
            fs::write(new.path().join(&name), format!("new {i}\n")).unwrap();
        }
        let diff = FolderDiff::open(folders(old.path(), new.path()), Layout::Auto).unwrap();
        let pages = start(&diff);
        let page = settled(&pages);
        let (before, head) = card(&page, "f201.md");
        assert!(head.contains(&note_max_files()));
        assert!(head.contains("+1</span>"));
        let before = before.to_string();

        fs::write(new.path().join("f201.md"), "a\nb\nc\nd\n").unwrap();
        diff.request(Job::Rescan);
        let page = settled(&pages);
        let (after, head) = card(&page, "f201.md");
        assert!(head.contains("+4</span>"));
        assert_ne!(after, before);
    }

    #[test]
    fn a_side_gone_after_the_scan_is_not_a_deletion() {
        let (old, new) = sample();
        let diff = FolderDiff::open(folders(old.path(), new.path()), Layout::Auto).unwrap();
        let pages = start(&diff);
        let page = settled(&pages);
        jobs_done(&diff, 1);
        let (_, before) = card(&page, "docs/b.md");
        assert!(before.contains("+2</span> <span class=\"birta-del\">-1</span>"));

        // A new syntax id re-renders every card without a scan to notice the removal
        fs::remove_file(old.path().join("docs/b.md")).unwrap();
        let other = SyntaxId::Theme {
            theme: "dracula".into(),
            variant: Variant::Dark,
            syntax: "Dracula".into(),
        };
        diff.request(Job::Theme(None, other.clone()));
        jobs_done(&diff, 2);
        let page = diff.page();
        let (_, after) = card(&page, "docs/b.md");
        assert!(after.contains("data-status=\"changed\""));
        assert!(after.contains("+2</span> <span class=\"birta-del\">-1</span>"));

        let item = Work {
            rel: rel("docs/b.md"),
            key: (None, None, other, Layout::Auto),
            status: Status::Changed,
            capped: false,
        };
        assert!(diff.shared.render_card(&item, None).is_none());
    }

    #[test]
    fn a_root_gone_mid_job_restores_the_other_files_count_too() {
        let (old, new) = sample();
        let diff = FolderDiff::open(folders(old.path(), new.path()), Layout::Auto).unwrap();
        let shown = diff.shared.lock().other_files;
        for name in ["a.txt", "b.txt", "c.txt"] {
            fs::write(new.path().join(name), "x").unwrap();
        }
        let done = diff.shared.refresh(true).unwrap();
        assert_eq!(diff.shared.lock().other_files, shown + 3);

        fs::remove_dir_all(old.path()).unwrap();
        assert!(
            diff.shared
                .undo_if_vanished(done.before, Vec::new(), &|_| {})
        );
        assert_eq!(diff.shared.lock().other_files, shown);
    }

    #[test]
    fn a_panicking_diff_becomes_a_note() {
        let old = tempfile::tempdir().unwrap();
        let new = tempfile::tempdir().unwrap();
        tree(new.path(), &[(PANIC_FILE, b"x\n"), ("fine.md", b"y\n")]);
        let diff = FolderDiff::open(folders(old.path(), new.path()), Layout::Auto).unwrap();
        let page = settled(&start(&diff));
        assert!(card(&page, PANIC_FILE).1.contains(&note_html(NOTE_FAILED)));
        assert!(card(&page, "fine.md").1.contains("class=\"birta-diff\""));
    }

    #[test]
    fn a_theme_job_after_the_root_returns_clears_the_banner() {
        let dir = tempfile::tempdir().unwrap();
        let (old, new, away) = (
            dir.path().join("old"),
            dir.path().join("new"),
            dir.path().join("away"),
        );
        tree(&old, &[("a.md", b"one\n")]);
        tree(&new, &[("a.md", b"two\n")]);
        let diff = FolderDiff::open(folders(&old, &new), Layout::Auto).unwrap();
        let pages = start(&diff);
        settled(&pages);

        fs::rename(&old, &away).unwrap();
        diff.request(Job::Rescan);
        let page = pages.recv_timeout(Duration::from_secs(30)).unwrap();
        assert!(page.contains("birta-files-banner"));

        fs::rename(&away, &old).unwrap();
        diff.request(Job::Theme(None, SyntaxId::Classes));
        let page = pages.recv_timeout(Duration::from_secs(30)).unwrap();
        assert!(!page.contains("birta-files-banner"));
        assert!(page.contains("data-files=\"1\""));
    }

    #[test]
    fn skipped_files_leave_cap_slots_to_rendered_ones() {
        let old = tempfile::tempdir().unwrap();
        let new = tempfile::tempdir().unwrap();
        for i in 0..3 {
            let name = format!("a{i}.md");
            fs::write(old.path().join(&name), b"a\0").unwrap();
            fs::write(new.path().join(&name), b"b\0").unwrap();
        }
        for i in 0..MAX_RENDERED {
            let name = format!("f{i:03}.md");
            fs::write(old.path().join(&name), format!("old {i}\n")).unwrap();
            fs::write(new.path().join(&name), format!("new {i}\n")).unwrap();
        }
        let diff = FolderDiff::open(folders(old.path(), new.path()), Layout::Auto).unwrap();
        let page = settled(&start(&diff));
        assert_eq!(page.matches(&note_html(NOTE_BINARY)).count(), 3);
        assert!(!page.contains(&note_max_files()));
        assert_eq!(page.matches("class=\"birta-diff\"").count(), MAX_RENDERED);
    }

    fn wait_until(what: &str, done: impl Fn() -> bool) {
        let until = Instant::now() + Duration::from_secs(30);
        while !done() {
            assert!(Instant::now() < until, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn a_walk_over_the_cap_freezes_until_a_change_inside_brings_it_under() {
        let old = tempfile::tempdir().unwrap();
        let new = tempfile::tempdir().unwrap();
        for root in [old.path(), new.path()] {
            fs::create_dir(root.join("a")).unwrap();
            for i in 0..MAX_FILES - 1 {
                fs::write(root.join(format!("a/f{i}.md")), "x\n").unwrap();
            }
        }
        let diff = FolderDiff::open(folders(old.path(), new.path()), Layout::Auto).unwrap();
        let _pages = start(&diff);
        jobs_done(&diff, 1);

        // The walk stops inside the new folder, which must still count as part of the baseline
        tree(new.path(), &[("b/one.md", b"1\n"), ("b/two.md", b"2\n")]);
        diff.request(Job::Rescan);
        wait_until("the banner", || diff.page().contains("birta-files-banner"));
        assert!(
            diff.page()
                .contains(&format!("more than {MAX_FILES} markdown files"))
        );

        // A change on the other side walks both, and the new side still fails
        let (scans, _, jobs) = diff.counts();
        tree(old.path(), &[("c.md", b"c\n")]);
        diff.request(Job::Rescan);
        wait_until("two walks", || {
            let (now_scans, _, now_jobs) = diff.counts();
            now_scans >= scans + 2 && now_jobs > jobs
        });
        let page = diff.page();
        assert!(page.contains("birta-files-banner"), "{page}");
        assert!(!page.contains("c.md"), "{page}");

        // Past the rechecks of stamps too new to trust, so only the deletion can unfreeze it
        std::thread::sleep(SETTLE + Duration::from_millis(500));
        assert!(diff.page().contains("birta-files-banner"));
        fs::remove_file(new.path().join("b/two.md")).unwrap();
        diff.request(Job::Rescan);
        wait_until("the banner to go", || {
            let page = diff.page();
            !page.contains("birta-files-banner") && !page.contains("data-pending")
        });
        let page = diff.page();
        assert!(page.contains("b/one.md") && page.contains("c.md"), "{page}");
    }

    #[test]
    fn a_folder_stamp_too_new_to_trust_settles_once() {
        let dir = tempfile::tempdir().unwrap();
        tree(dir.path(), &[("a.md", b"a\n")]);
        let walk = scan(dir.path(), None).unwrap();
        let at = walk
            .unsettled
            .expect("a folder changed just now is not trusted yet");
        assert!(!moved(&walk));

        std::thread::sleep(at.duration_since(SystemTime::now()).unwrap_or_default());
        assert!(moved(&walk));
        let again = scan(dir.path(), None).unwrap();
        assert_eq!(again.unsettled, None);
        assert!(!moved(&again));
    }
}
