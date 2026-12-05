//! Guarded writes to a served file: the only code in birta that replaces one.
//!
//! A write names the revision it was made against and is refused when the disk holds another,
//! so a stale page never edits a file it hasn't seen. The new bytes go to a temp file in the
//! same folder, are synced, take the old file's mode and replace it in one rename: a reader
//! sees the old file or the new one, never a part.

use std::ffi::{CStr, CString, OsStr};
use std::fmt;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path, PathBuf};
use std::sync::Mutex;

use crate::render::{LINE_LIMIT, TEXT_LIMIT};

const BOM: &str = "\u{feff}";

/// Serialises every write in the process, so two tabs editing from one revision can't both win.
static WRITE_LOCK: Mutex<()> = Mutex::new(());

/// The revision of a file's bytes: their blake3 hash in lower-case hex.
pub fn rev_of(bytes: &[u8]) -> String {
    blake3::hash(bytes).to_hex().to_string()
}

#[derive(Debug)]
pub enum WriteError {
    /// The disk no longer holds the base revision; this is what it holds.
    Changed {
        text: String,
        rev: String,
    },
    /// The file is missing.
    Gone,
    /// A symlink, a FIFO or anything else that is not a regular file, one over [`TEXT_LIMIT`],
    /// or a path outside the root.
    NotAFile,
    /// The file is read-only to birta, or its owner or group would change if it were replaced.
    NotWritable,
    NotUtf8,
    /// The edited file would be over [`TEXT_LIMIT`] or [`LINE_LIMIT`], so birta could no longer
    /// show or edit it.
    TooLarge,
    /// The edit refused the text, saying why.
    Refused(String),
    Io(io::Error),
}

impl fmt::Display for WriteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            WriteError::Changed { .. } => write!(f, "the file changed since the page showed it"),
            WriteError::Gone => write!(f, "the file is gone"),
            WriteError::NotAFile => {
                write!(
                    f,
                    "not a regular file inside the folder, within the size limit"
                )
            }
            WriteError::NotWritable => {
                write!(
                    f,
                    "the file is read-only, or owned by another user or group"
                )
            }
            WriteError::NotUtf8 => write!(f, "the file is not UTF-8"),
            WriteError::TooLarge => write!(f, "the file would be over birta's size or line limit"),
            WriteError::Refused(why) => write!(f, "{why}"),
            WriteError::Io(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for WriteError {}

impl From<io::Error> for WriteError {
    fn from(e: io::Error) -> Self {
        match e.kind() {
            io::ErrorKind::NotFound => WriteError::Gone,
            _ => WriteError::Io(e),
        }
    }
}

/// What a write left on disk.
#[derive(Debug, PartialEq, Eq)]
pub struct Written {
    pub rev: String,
    /// The edit changed nothing, so nothing was written.
    pub unchanged: bool,
}

/// Replaces the file at `path`, which lies inside the canonical folder `root`, with what `edit`
/// makes of its text, when the disk still holds `base_rev`.
///
/// Every folder from `/` down is opened without following a symlink, and every step after
/// works relative to the file's folder, so a folder swapped for a symlink never redirects the
/// write. The edited text keeps the file's CRLF line endings and leading BOM, whether or not
/// `edit` kept them. When the result equals the disk bytes nothing is written; when it is over
/// birta's size or line limit it is refused.
pub fn write_source(
    root: &Path,
    path: &Path,
    base_rev: &str,
    edit: impl FnOnce(&str) -> Result<String, String>,
) -> Result<Written, WriteError> {
    let _held = WRITE_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let (dir, leaf) = Dir::open_parent(root, path)?;
    let disk = dir.read(&leaf)?;
    let rev = rev_of(&disk);
    if rev != base_rev {
        return Err(changed(disk));
    }
    let text = std::str::from_utf8(&disk).map_err(|_| WriteError::NotUtf8)?;
    let bytes = shape_for_disk(&edit(text).map_err(WriteError::Refused)?, &disk);
    // After shaping, which may add a CR to every line and a BOM
    if bytes.len() as u64 > TEXT_LIMIT || bytes.iter().filter(|&&b| b == b'\n').count() > LINE_LIMIT
    {
        return Err(WriteError::TooLarge);
    }
    if bytes == disk {
        return Ok(Written {
            rev,
            unchanged: true,
        });
    }
    replace(&dir, &leaf, &bytes, base_rev)?;
    Ok(Written {
        rev: rev_of(&bytes),
        unchanged: false,
    })
}

fn changed(disk: Vec<u8>) -> WriteError {
    WriteError::Changed {
        rev: rev_of(&disk),
        text: String::from_utf8(disk)
            .unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned()),
    }
}

fn c_name(name: &OsStr) -> io::Result<CString> {
    CString::new(name.as_bytes()).map_err(io::Error::other)
}

/// Answers the result of a libc call that returns -1 on failure.
fn check(ret: libc::c_int) -> io::Result<libc::c_int> {
    match ret {
        -1 => Err(io::Error::last_os_error()),
        ret => Ok(ret),
    }
}

/// Opens a folder only to look names up in it, which needs search permission alone.
#[cfg(target_os = "linux")]
const SEARCH: libc::c_int = libc::O_PATH | libc::O_DIRECTORY | libc::O_CLOEXEC;
#[cfg(target_os = "macos")]
const SEARCH: libc::c_int = libc::O_SEARCH | libc::O_CLOEXEC;
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
const SEARCH: libc::c_int = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC;

/// Opens the folder `name` in `at`; a kernel that refuses a search-only open gets a readable one.
fn open_dir(at: libc::c_int, name: &CStr, flags: libc::c_int) -> io::Result<libc::c_int> {
    // SAFETY: `at` is AT_FDCWD or an open folder fd, and `name` is NUL-terminated
    let open = |flags| check(unsafe { libc::openat(at, name.as_ptr(), flags) });
    match open(flags) {
        // A kernel that refuses the flag; older macOS ignores O_EXEC and opens readable anyway
        Err(e) if e.raw_os_error() == Some(libc::EINVAL) && flags & SEARCH == SEARCH => {
            open(flags & !SEARCH | libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC)
        }
        other => other,
    }
}

/// An open folder, and its path for messages only.
struct Dir {
    fd: OwnedFd,
    shown: PathBuf,
}

impl Dir {
    /// The folder holding `path`, which must lie inside the canonical `root`, reached from `/`
    /// one name at a time, refusing a symlink at each, and the file's name in it.
    fn open_parent(root: &Path, path: &Path) -> Result<(Dir, CString), WriteError> {
        if !root.is_absolute() || path.strip_prefix(root).is_err() {
            return Err(WriteError::NotAFile);
        }
        let mut parts = path.components();
        if parts.next() != Some(Component::RootDir) {
            return Err(WriteError::NotAFile);
        }
        let mut names = Vec::new();
        for part in parts {
            match part {
                Component::Normal(name) => names.push(name),
                _ => return Err(WriteError::NotAFile),
            }
        }
        let leaf = names.pop().ok_or(WriteError::NotAFile)?;
        // Only the file's own folder is read (to fsync it); those above need only search permission
        let read = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC;
        let flags_at = |depth: usize| if depth == names.len() { read } else { SEARCH };
        let fd = open_dir(libc::AT_FDCWD, c"/", flags_at(0))?;
        // From `/`, so a folder above the root swapped for a symlink is refused too
        let mut dir = Dir {
            // SAFETY: `fd` was just opened and nothing else owns it
            fd: unsafe { OwnedFd::from_raw_fd(fd) },
            shown: PathBuf::from("/"),
        };
        for (i, name) in names.iter().enumerate() {
            let c = c_name(name)?;
            let flags = flags_at(i + 1) | libc::O_NOFOLLOW;
            let fd =
                open_dir(dir.fd.as_raw_fd(), &c, flags).map_err(|e| match e.raw_os_error() {
                    Some(libc::ELOOP | libc::ENOTDIR) => WriteError::NotAFile,
                    _ => e.into(),
                })?;
            dir = Dir {
                // SAFETY: `fd` was just opened and nothing else owns it
                fd: unsafe { OwnedFd::from_raw_fd(fd) },
                shown: dir.shown.join(name),
            };
        }
        Ok((dir, c_name(leaf)?))
    }

    fn open(&self, name: &CString, flags: libc::c_int, mode: libc::c_uint) -> io::Result<File> {
        let flags = flags | libc::O_NOFOLLOW | libc::O_CLOEXEC;
        // SAFETY: an open folder fd and a valid NUL-terminated name
        let fd = check(unsafe { libc::openat(self.fd.as_raw_fd(), name.as_ptr(), flags, mode) })?;
        // SAFETY: `fd` was just opened and nothing else owns it
        Ok(unsafe { File::from_raw_fd(fd) })
    }

    /// The bytes of the regular file `name` of at most [`TEXT_LIMIT`], never following a
    /// symlink and never blocking on a FIFO.
    fn read(&self, name: &CString) -> Result<Vec<u8>, WriteError> {
        let file = self
            .open(name, libc::O_RDONLY | libc::O_NONBLOCK, 0)
            .map_err(|e| match e.raw_os_error() {
                Some(libc::ELOOP) => WriteError::NotAFile,
                _ => e.into(),
            })?;
        let meta = file.metadata()?;
        if !meta.is_file() || meta.len() > TEXT_LIMIT {
            return Err(WriteError::NotAFile);
        }
        let mut bytes = Vec::with_capacity(meta.len() as usize);
        file.take(TEXT_LIMIT + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > TEXT_LIMIT {
            return Err(WriteError::NotAFile);
        }
        Ok(bytes)
    }

    /// The mode of the regular file `name`, not following a symlink, when birta's user owns it
    /// and may write it. A replace needs only the folder writable, so it checks the file itself.
    fn writable_mode(&self, name: &CString) -> Result<(u32, libc::gid_t), WriteError> {
        // SAFETY: an all-zero stat is a valid value for fstatat to fill
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: an open folder fd, a valid name and a stat to fill
        check(unsafe {
            libc::fstatat(
                self.fd.as_raw_fd(),
                name.as_ptr(),
                &mut st,
                libc::AT_SYMLINK_NOFOLLOW,
            )
        })?;
        if st.st_mode & libc::S_IFMT != libc::S_IFREG {
            return Err(WriteError::NotAFile);
        }
        // SAFETY: geteuid has no preconditions
        if st.st_uid != unsafe { libc::geteuid() } {
            return Err(WriteError::NotWritable);
        }
        // SAFETY: an open folder fd and a valid NUL-terminated name
        let access = unsafe {
            libc::faccessat(
                self.fd.as_raw_fd(),
                name.as_ptr(),
                libc::W_OK,
                libc::AT_EACCESS,
            )
        };
        // faccessat grants root everything, so the owner's write bit decides for it
        if access != 0 || st.st_mode & libc::S_IWUSR == 0 {
            return Err(WriteError::NotWritable);
        }
        // mode_t is u16 on macOS and u32 on Linux
        #[allow(clippy::useless_conversion)]
        let mode = u32::from(st.st_mode);
        Ok((mode & 0o7777, st.st_gid))
    }

    fn rename(&self, from: &CString, to: &CString) -> io::Result<()> {
        let fd = self.fd.as_raw_fd();
        // SAFETY: an open folder fd and valid NUL-terminated names
        check(unsafe { libc::renameat(fd, from.as_ptr(), fd, to.as_ptr()) }).map(drop)
    }

    /// Exchanges two names in one rename.
    #[cfg(target_os = "macos")]
    fn swap(&self, a: &CString, b: &CString) -> io::Result<()> {
        let fd = self.fd.as_raw_fd();
        // SAFETY: an open folder fd and valid NUL-terminated names
        check(unsafe { libc::renameatx_np(fd, a.as_ptr(), fd, b.as_ptr(), libc::RENAME_SWAP) })
            .map(drop)
    }

    /// Exchanges two names in one rename.
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    fn swap(&self, a: &CString, b: &CString) -> io::Result<()> {
        let fd = self.fd.as_raw_fd();
        // SAFETY: an open folder fd and valid NUL-terminated names
        check(unsafe {
            libc::renameat2(fd, a.as_ptr(), fd, b.as_ptr(), libc::RENAME_EXCHANGE as _)
        })
        .map(drop)
    }

    #[cfg(not(any(target_os = "macos", all(target_os = "linux", target_env = "gnu"))))]
    fn swap(&self, _: &CString, _: &CString) -> io::Result<()> {
        Err(io::Error::from_raw_os_error(libc::ENOSYS))
    }

    fn remove(&self, name: &CString) {
        // SAFETY: an open folder fd and a valid NUL-terminated name
        let _ = unsafe { libc::unlinkat(self.fd.as_raw_fd(), name.as_ptr(), 0) };
    }

    /// A plain fsync: std's sync_all is F_FULLFSYNC on macOS, which some filesystems refuse on a folder.
    fn sync(&self) -> Result<(), WriteError> {
        // SAFETY: the fd is open for the duration of the call
        check(unsafe { libc::fsync(self.fd.as_raw_fd()) })?;
        Ok(())
    }

    fn shown(&self, name: &CString) -> PathBuf {
        self.shown.join(OsStr::from_bytes(name.as_bytes()))
    }
}

/// Text shaped for writing over `disk`: in a CRLF file every `\n` not after a `\r` becomes
/// `\r\n`, and a leading BOM is kept. Nothing else changes.
fn shape_for_disk(text: &str, disk: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(text.len() + BOM.len());
    if disk.starts_with(BOM.as_bytes()) && !text.starts_with(BOM) {
        out.extend_from_slice(BOM.as_bytes());
    }
    if is_crlf(disk) {
        let mut after_cr = false;
        for &b in text.as_bytes() {
            if b == b'\n' && !after_cr {
                out.push(b'\r');
            }
            out.push(b);
            after_cr = b == b'\r';
        }
    } else {
        out.extend_from_slice(text.as_bytes());
    }
    out
}

/// Every line break is `\r\n`, and there is at least one. A file mixing them is left as it is.
fn is_crlf(bytes: &[u8]) -> bool {
    let mut crlf = false;
    for (i, &b) in bytes.iter().enumerate() {
        match b {
            b'\n' if i > 0 && bytes[i - 1] == b'\r' => crlf = true,
            b'\n' => return false,
            _ => {}
        }
    }
    crlf
}

/// Swaps `bytes` in for `leaf` and keeps the swap only when the file it displaced hashes to
/// `expect`; otherwise swaps back and answers `Changed`.
///
/// Where the filesystem has no swapping rename, the file is re-read just before a plain
/// rename, which leaves a short window in which another program's write is lost.
fn replace(dir: &Dir, leaf: &CString, bytes: &[u8], expect: &str) -> Result<(), WriteError> {
    let (mode, group) = dir.writable_mode(leaf)?;
    let tmp = Temp::create(dir, bytes, mode, group)?;
    match dir.swap(&tmp.name, leaf) {
        Ok(()) => settle_swap(tmp, leaf, bytes, expect)?,
        Err(e) if unsupported(&e) => {
            let now = dir.read(leaf)?;
            if rev_of(&now) != expect {
                return Err(changed(now));
            }
            dir.rename(&tmp.name, leaf)?;
            tmp.disarm();
        }
        Err(e) => return Err(e.into()),
    }
    // The file is replaced already; a folder that won't sync only makes it less durable
    if let Err(e) = dir.sync() {
        eprintln!("birta: cannot sync {}: {e}", dir.shown.display());
    }
    Ok(())
}

/// After a swap, the temp name holds the displaced file. Keeps the swap when that is the
/// expected revision, and dropping `tmp` then removes it; otherwise swaps back. A version that
/// can't be put back is kept under the temp name, never deleted.
fn settle_swap(tmp: Temp, leaf: &CString, bytes: &[u8], expect: &str) -> Result<(), WriteError> {
    let dir = tmp.dir;
    // Anything but the expected revision goes back, readable or not
    let refusal = match dir.read(&tmp.name) {
        Ok(old) if rev_of(&old) == expect => return Ok(()),
        Ok(old) => changed(old),
        Err(e) => e,
    };
    if let Err(e) = dir.swap(&tmp.name, leaf) {
        eprintln!(
            "birta: cannot put back a file that changed during a write; it is kept at {}",
            dir.shown(&tmp.name).display()
        );
        tmp.disarm();
        return Err(e.into());
    }
    if dir.read(&tmp.name).ok().as_deref() != Some(bytes) {
        eprintln!(
            "birta: the file changed twice during a write; a version is kept at {}",
            dir.shown(&tmp.name).display()
        );
        tmp.disarm();
    }
    Err(refusal)
}

/// A temp file beside the target, removed when dropped unless disarmed.
struct Temp<'a> {
    dir: &'a Dir,
    name: CString,
    armed: bool,
}

impl<'a> Temp<'a> {
    /// Hidden and not markdown, so neither the page list nor the watcher picks it up.
    fn create(
        dir: &'a Dir,
        bytes: &[u8],
        mode: u32,
        group: libc::gid_t,
    ) -> Result<Self, WriteError> {
        let mut tail = [0u8; 8];
        getrandom::fill(&mut tail).map_err(|e| io::Error::other(e.to_string()))?;
        let tail: String = tail.iter().map(|b| format!("{b:02x}")).collect();
        let name = CString::new(format!(".birta-{tail}.tmp")).map_err(io::Error::other)?;
        // O_EXCL: a name planted in the folder, symlink or not, is never opened
        let mut file = dir.open(&name, libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL, 0o600)?;
        let tmp = Temp {
            dir,
            name,
            armed: true,
        };
        file.write_all(bytes)?;
        // A new file takes its group from the folder or the process; keep the old one's
        // SAFETY: an open fd; uid_t::MAX (-1) leaves the owner as it is
        check(unsafe { libc::fchown(file.as_raw_fd(), libc::uid_t::MAX, group) }).map_err(|e| {
            // Not a member of the file's group: replacing it would change the group
            match e.raw_os_error() {
                Some(libc::EPERM) => WriteError::NotWritable,
                _ => e.into(),
            }
        })?;
        // fchmod, which the umask doesn't narrow as it does a mode given at creation
        file.set_permissions(fs::Permissions::from_mode(mode))?;
        // Before the rename, so a crash never leaves an empty file in the target's place
        file.sync_all()?;
        Ok(tmp)
    }

    fn disarm(mut self) {
        self.armed = false;
    }
}

impl Drop for Temp<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.dir.remove(&self.name);
        }
    }
}

/// The errors a filesystem or kernel gives for a rename flag it doesn't support.
fn unsupported(e: &io::Error) -> bool {
    // A list, not a pattern: ENOTSUP and EOPNOTSUPP are one value on Linux, two on macOS
    let codes = [libc::EINVAL, libc::ENOSYS, libc::ENOTSUP, libc::EOPNOTSUPP];
    e.raw_os_error().is_some_and(|code| codes.contains(&code))
}

#[cfg(test)]
mod tests {
    use std::os::unix::ffi::OsStringExt;
    use std::os::unix::fs::MetadataExt;

    use super::*;

    fn root(path: &Path) -> &Path {
        path.parent().unwrap()
    }

    fn file_with(bytes: &[u8]) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().canonicalize().unwrap().join("todo.md");
        fs::write(&path, bytes).unwrap();
        (dir, path)
    }

    fn toggle(line: usize, checked: bool) -> impl FnOnce(&str) -> Result<String, String> {
        move |text| crate::task::toggle_task(text, line, checked)
    }

    fn entries(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn writes_the_edit_and_answers_the_new_rev() {
        let (_dir, path) = file_with(b"- [ ] one\n- [ ] two\n");
        let base = rev_of(&fs::read(&path).unwrap());
        let written = write_source(root(&path), &path, &base, toggle(2, true)).unwrap();
        let now = fs::read(&path).unwrap();
        assert_eq!(now, b"- [ ] one\n- [x] two\n");
        assert_eq!(
            written,
            Written {
                rev: rev_of(&now),
                unchanged: false
            }
        );
    }

    #[test]
    fn keeps_crlf_and_the_bom() {
        let (_dir, path) = file_with("\u{feff}- [ ] one\r\n- [ ] two\r\n".as_bytes());
        let base = rev_of(&fs::read(&path).unwrap());
        write_source(root(&path), &path, &base, toggle(1, true)).unwrap();
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "\u{feff}- [x] one\r\n- [ ] two\r\n"
        );
    }

    #[test]
    fn shapes_an_lf_edit_for_a_crlf_file_with_a_bom() {
        let (_dir, path) = file_with("\u{feff}a\r\nb\r\n".as_bytes());
        let base = rev_of(&fs::read(&path).unwrap());
        write_source(root(&path), &path, &base, |_| Ok("a\nc\n".into())).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "\u{feff}a\r\nc\r\n");
    }

    #[test]
    fn a_mixed_file_keeps_its_line_endings() {
        let (_dir, path) = file_with(b"- [ ] one\r\n- [ ] two\n");
        let base = rev_of(&fs::read(&path).unwrap());
        write_source(root(&path), &path, &base, toggle(2, true)).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"- [ ] one\r\n- [x] two\n");
    }

    #[test]
    fn a_stale_rev_is_refused_with_what_is_on_disk() {
        let (_dir, path) = file_with(b"- [ ] one\n");
        let stale = rev_of(b"- [ ] one\n");
        fs::write(&path, "- [ ] new\n- [ ] one\n").unwrap();
        match write_source(root(&path), &path, &stale, toggle(1, true)) {
            Err(WriteError::Changed { text, rev }) => {
                assert_eq!(text, "- [ ] new\n- [ ] one\n");
                assert_eq!(rev, rev_of(text.as_bytes()));
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(fs::read(&path).unwrap(), b"- [ ] new\n- [ ] one\n");
    }

    #[test]
    fn keeps_the_file_mode() {
        for mode in [0o600, 0o755, 0o640] {
            let (_dir, path) = file_with(b"- [ ] one\n");
            fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
            let base = rev_of(&fs::read(&path).unwrap());
            write_source(root(&path), &path, &base, toggle(1, true)).unwrap();
            assert_eq!(fs::metadata(&path).unwrap().mode() & 0o7777, mode);
        }
    }

    #[test]
    fn a_read_only_file_is_refused_and_left_alone() {
        let (dir, path) = file_with(b"- [ ] one\n");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o444)).unwrap();
        let base = rev_of(b"- [ ] one\n");
        assert!(matches!(
            write_source(root(&path), &path, &base, toggle(1, true)),
            Err(WriteError::NotWritable)
        ));
        assert_eq!(fs::read(&path).unwrap(), b"- [ ] one\n");
        assert_eq!(entries(dir.path()), ["todo.md"]);
    }

    #[test]
    fn keeps_the_file_group() {
        let (_dir, path) = file_with(b"- [ ] one\n");
        let folder_group = fs::metadata(root(&path)).unwrap().gid();
        let mut groups = [0 as libc::gid_t; 64];
        // SAFETY: the buffer holds as many groups as it says
        let n = unsafe { libc::getgroups(groups.len() as libc::c_int, groups.as_mut_ptr()) };
        let Some(&other) = groups[..n.max(0) as usize]
            .iter()
            .find(|&&g| g != folder_group)
        else {
            return;
        };
        let c = CString::new(path.clone().into_os_string().into_vec()).unwrap();
        // SAFETY: a valid NUL-terminated path; uid_t::MAX leaves the owner as it is
        assert_eq!(
            unsafe { libc::chown(c.as_ptr(), libc::uid_t::MAX, other) },
            0
        );
        let base = rev_of(b"- [ ] one\n");
        write_source(root(&path), &path, &base, toggle(1, true)).unwrap();
        assert_eq!(fs::metadata(&path).unwrap().gid(), other);
    }

    #[test]
    fn an_unchanged_edit_writes_nothing() {
        let (_dir, path) = file_with(b"- [x] one\n");
        let before = fs::metadata(&path).unwrap();
        let base = rev_of(&fs::read(&path).unwrap());
        let written = write_source(root(&path), &path, &base, toggle(1, true)).unwrap();
        assert!(written.unchanged);
        assert_eq!(written.rev, base);
        let after = fs::metadata(&path).unwrap();
        assert_eq!(before.ino(), after.ino());
        assert_eq!(before.modified().unwrap(), after.modified().unwrap());
    }

    #[test]
    fn a_reader_holding_the_old_file_sees_all_of_it() {
        let old = "- [ ] one\n".repeat(10_000);
        let (dir, path) = file_with(old.as_bytes());
        let mut held = File::open(&path).unwrap();
        let base = rev_of(old.as_bytes());
        write_source(root(&path), &path, &base, toggle(1, true)).unwrap();
        let mut seen = String::new();
        held.read_to_string(&mut seen).unwrap();
        assert_eq!(seen, old);
        assert!(
            fs::read_to_string(&path)
                .unwrap()
                .starts_with("- [x] one\n")
        );
        assert_eq!(entries(dir.path()), ["todo.md"]);
    }

    #[test]
    fn a_failed_write_leaves_the_file_and_no_temp() {
        let (dir, path) = file_with(b"- [ ] one\n");
        let base = rev_of(&fs::read(&path).unwrap());
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o500)).unwrap();
        let result = write_source(root(&path), &path, &base, toggle(1, true));
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        assert!(matches!(result, Err(WriteError::Io(_))), "{result:?}");
        assert_eq!(fs::read(&path).unwrap(), b"- [ ] one\n");
        assert_eq!(entries(dir.path()), ["todo.md"]);
    }

    #[test]
    fn concurrent_writes_from_one_rev_let_exactly_one_win() {
        let (_dir, path) = file_with(b"- [ ] one\n- [ ] two\n");
        let base = rev_of(&fs::read(&path).unwrap());
        let results: Vec<_> = std::thread::scope(|s| {
            let handles: Vec<_> = (1..=2)
                .map(|line| {
                    let (path, base) = (&path, &base);
                    s.spawn(move || write_source(root(path), path, base, toggle(line, true)))
                })
                .collect();
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });
        let won = results.iter().filter(|r| r.is_ok()).count();
        let refused = results
            .iter()
            .filter(|r| matches!(r, Err(WriteError::Changed { .. })))
            .count();
        assert_eq!((won, refused), (1, 1));
    }

    #[test]
    fn refuses_what_is_not_a_regular_file() {
        let (dir, path) = file_with(b"- [ ] one\n");
        let link = dir.path().join("link.md");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        let base = rev_of(&fs::read(&path).unwrap());
        assert!(matches!(
            write_source(
                root(&path),
                &root(&path).join("link.md"),
                &base,
                toggle(1, true)
            ),
            Err(WriteError::NotAFile)
        ));
        let fifo = CString::new(root(&path).join("pipe.md").into_os_string().into_vec()).unwrap();
        // SAFETY: a valid NUL-terminated path
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        assert!(matches!(
            write_source(
                root(&path),
                &root(&path).join("pipe.md"),
                &base,
                toggle(1, true)
            ),
            Err(WriteError::NotAFile)
        ));
        assert!(matches!(
            write_source(
                root(&path),
                &root(&path).join("missing.md"),
                &base,
                toggle(1, true)
            ),
            Err(WriteError::Gone)
        ));
        assert_eq!(fs::read(&path).unwrap(), b"- [ ] one\n");
    }

    #[test]
    fn a_folder_swapped_for_a_symlink_is_never_entered() {
        let served = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let root = served.path().canonicalize().unwrap();
        let elsewhere = outside.path().canonicalize().unwrap();
        fs::write(elsewhere.join("todo.md"), "- [ ] one\n").unwrap();
        std::os::unix::fs::symlink(&elsewhere, root.join("sub")).unwrap();
        let base = rev_of(b"- [ ] one\n");
        let target = root.join("sub/todo.md");
        assert!(matches!(
            write_source(&root, &target, &base, toggle(1, true)),
            Err(WriteError::NotAFile)
        ));
        assert_eq!(fs::read(elsewhere.join("todo.md")).unwrap(), b"- [ ] one\n");
        assert_eq!(entries(&elsewhere), ["todo.md"]);
    }

    #[test]
    fn a_folder_above_the_root_swapped_for_a_symlink_is_never_entered() {
        let top = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let top = top.path().canonicalize().unwrap();
        let elsewhere = outside.path().canonicalize().unwrap();
        fs::create_dir_all(elsewhere.join("served")).unwrap();
        fs::write(elsewhere.join("served/todo.md"), "- [ ] one\n").unwrap();
        std::os::unix::fs::symlink(&elsewhere, top.join("above")).unwrap();
        let root = top.join("above/served");
        let base = rev_of(b"- [ ] one\n");
        assert!(matches!(
            write_source(&root, &root.join("todo.md"), &base, toggle(1, true)),
            Err(WriteError::NotAFile)
        ));
        assert_eq!(
            fs::read(elsewhere.join("served/todo.md")).unwrap(),
            b"- [ ] one\n"
        );
    }

    #[test]
    fn a_folder_above_that_can_only_be_searched_still_lets_the_file_toggle() {
        let (dir, path) = file_with(b"- [ ] one\n");
        let sub = root(&path).join("served");
        fs::create_dir(&sub).unwrap();
        fs::write(sub.join("todo.md"), "- [ ] one\n").unwrap();
        fs::set_permissions(root(&path), fs::Permissions::from_mode(0o311)).unwrap();
        let base = rev_of(b"- [ ] one\n");
        let result = write_source(&sub, &sub.join("todo.md"), &base, toggle(1, true));
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        result.unwrap();
        assert_eq!(fs::read(sub.join("todo.md")).unwrap(), b"- [x] one\n");
    }

    #[test]
    fn refuses_a_path_outside_the_root() {
        let (_dir, path) = file_with(b"- [ ] one\n");
        let base = rev_of(b"- [ ] one\n");
        let inner = root(&path).join("inner");
        fs::create_dir(&inner).unwrap();
        for target in [path.clone(), inner.join("../todo.md")] {
            assert!(matches!(
                write_source(&inner, &target, &base, toggle(1, true)),
                Err(WriteError::NotAFile)
            ));
        }
        assert_eq!(fs::read(&path).unwrap(), b"- [ ] one\n");
    }

    #[test]
    fn writes_a_file_in_a_subfolder() {
        let (_dir, path) = file_with(b"");
        let sub = root(&path).join("a/b");
        fs::create_dir_all(&sub).unwrap();
        fs::write(sub.join("x.md"), "- [ ] one\n").unwrap();
        let base = rev_of(b"- [ ] one\n");
        write_source(root(&path), &sub.join("x.md"), &base, toggle(1, true)).unwrap();
        assert_eq!(fs::read(sub.join("x.md")).unwrap(), b"- [x] one\n");
    }
}
