//! Walking two folders for `--diff OLD NEW`, and classifying each file.

use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};

use anyhow::bail;

use crate::watcher::{Stamp, changed_at, stamp};

/// Markdown files per side above which a folder diff refuses to start.
#[allow(dead_code)]
pub(crate) const MAX_FILES: usize = 10_000;
/// Bytes per side of a file above which its diff is not shown.
#[allow(dead_code)]
pub(crate) const MAX_FILE_BYTES: u64 = 256 * 1024;
/// A NUL byte this early marks a file as binary, as git decides it.
#[allow(dead_code)]
pub(crate) const BINARY_WINDOW: usize = 8000;

/// A path relative to a folder root, joined with `/`.
///
/// Ordered by its bytes, which is git's path order (`a-b.md` < `a.md` < `a/b.md`),
/// not `Path`'s component order. Kept as bytes so non-UTF-8 names stay distinct.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
#[allow(dead_code)]
pub(crate) struct RelPath(OsString);

#[allow(dead_code)]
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
#[derive(Debug, Default)]
#[allow(dead_code)]
pub(crate) struct Scan {
    pub(crate) files: BTreeMap<RelPath, Stamp>,
    /// Every directory walked, plus every `.gitignore` that can affect the walk.
    pub(crate) dirs: BTreeMap<PathBuf, Stamp>,
    pub(crate) other_files: usize,
    /// Canonical targets of symlinked markdown files, which may lie outside the root.
    pub(crate) link_targets: Vec<PathBuf>,
}

/// Walks `root` for markdown files, leaving out `prune` (a nested other root).
///
/// Hidden entries below the root are skipped, `.gitignore` applies inside a git
/// repository, and directory symlinks are never followed.
#[allow(dead_code)]
pub(crate) fn scan(root: &Path, prune: Option<&Path>) -> anyhow::Result<Scan> {
    if !root.is_dir() {
        bail!("{} is not a folder", root.display());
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

    let mut scan = Scan::default();
    // The walker reports a symlinked root as a link, not a directory
    if let Some(stamp) = stamp(root) {
        scan.dirs.insert(root.to_path_buf(), stamp);
    }
    record_gitignore(&mut scan, root);
    // `parents(true)` reads `.gitignore` files above the root, up to the repository.
    let absolute = root.canonicalize()?;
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
        if !is_markdown(path) {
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
            return Err(too_many_files(root));
        }
        if file_type.is_symlink()
            && let Ok(target) = path.canonicalize()
        {
            scan.link_targets.push(target);
        }
        let rel = path.strip_prefix(root).unwrap_or(path);
        scan.files.insert(RelPath::new(rel), stamp);
    }
    Ok(scan)
}

fn too_many_files(root: &Path) -> anyhow::Error {
    anyhow::anyhow!(
        "{} has more than {MAX_FILES} markdown files; compare a subfolder",
        root.display()
    )
}

/// Adds to each scan the files listed only on the other side that exist on its own disk.
///
/// A file hidden or ignored on one side only would otherwise read as added or removed.
#[allow(dead_code)]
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
            return Err(too_many_files(root));
        }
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
#[derive(Debug, PartialEq, Eq)]
#[allow(dead_code)]
pub(crate) enum Side {
    Missing,
    Text(String),
    Binary,
    NotUtf8,
    TooLarge(u64),
    Unreadable(String),
}

/// Reads one side of a file, never more than [`MAX_FILE_BYTES`] plus one.
#[allow(dead_code)]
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
    read_open(path)
}

#[cfg(target_os = "linux")]
const O_NONBLOCK: i32 = 0o4000;
#[cfg(target_os = "macos")]
const O_NONBLOCK: i32 = 0x0004;

/// Opens and classifies a path that was a regular file when stat'ed.
fn read_open(path: &Path) -> Side {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    // The path may have become a FIFO since the stat; a blocking open would never return
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    std::os::unix::fs::OpenOptionsExt::custom_flags(&mut options, O_NONBLOCK);
    let file = match options.open(path) {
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
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return Side::TooLarge(len.max(bytes.len() as u64));
    }
    if bytes[..bytes.len().min(BINARY_WINDOW)].contains(&0) {
        return Side::Binary;
    }
    String::from_utf8(bytes).map_or(Side::NotUtf8, Side::Text)
}

fn is_markdown(path: &Path) -> bool {
    path.extension().is_some_and(|ext| {
        let ext = ext.as_encoded_bytes();
        ext.eq_ignore_ascii_case(b"md") || ext.eq_ignore_ascii_case(b"markdown")
    })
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

fn record_gitignore(scan: &mut Scan, dir: &Path) {
    let path = dir.join(".gitignore");
    if let Some(stamp) = stamp(&path) {
        scan.dirs.insert(path, stamp);
    }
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
}
