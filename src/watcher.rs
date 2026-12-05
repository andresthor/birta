use std::collections::{HashMap, HashSet};
use std::marker::PhantomData;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime};

use notify::{RecommendedWatcher, RecursiveMode};
use notify_debouncer_mini::{DebouncedEventKind, Debouncer, new_debouncer, new_debouncer_opt};
use tokio::sync::broadcast;

use crate::diff_tree::{Job, WatchPaths};
use crate::render;
use crate::server::{AppState, ContentUpdate, DiffSource};

/// A running file watcher; dropping it stops the watch.
pub(crate) type Watcher = Debouncer<RecommendedWatcher>;

/// When a file last changed, and its length.
///
/// notify reports birta's own reads as changes, so the watcher compares
/// stamps instead of contents: `stat` raises no event, a read does.
pub(crate) type Stamp = (SystemTime, u64);

pub(crate) fn stamp(path: &Path) -> Option<Stamp> {
    let meta = std::fs::metadata(path).ok()?;
    Some((changed_at(&meta)?, meta.len()))
}

/// The later of mtime and ctime: `mv`, `cp -p` and `rsync -t` can set mtime back, but not ctime.
#[cfg(unix)]
pub(crate) fn changed_at(meta: &std::fs::Metadata) -> Option<SystemTime> {
    use std::os::unix::fs::MetadataExt;
    let ctime = SystemTime::UNIX_EPOCH
        + Duration::new(u64::try_from(meta.ctime()).ok()?, meta.ctime_nsec() as u32);
    Some(meta.modified().ok()?.max(ctime))
}

#[cfg(not(unix))]
pub(crate) fn changed_at(meta: &std::fs::Metadata) -> Option<SystemTime> {
    meta.modified().ok()
}

/// Watch a directory recursively and broadcast rendered HTML for changed `.md` files.
pub(crate) fn watch_dir(
    base_dir: PathBuf,
    tx: broadcast::Sender<ContentUpdate>,
    state: Arc<AppState>,
) -> anyhow::Result<Watcher> {
    let canonical_base = base_dir.canonicalize()?;
    let rt = tokio::runtime::Handle::current();
    // File times come from a coarse clock, so err toward one extra render over a missed one
    let started = SystemTime::now() - Duration::from_secs(1);
    let mut seen: HashMap<PathBuf, Stamp> = HashMap::new();

    let mut debouncer = new_debouncer(
        Duration::from_millis(200),
        move |events: Result<Vec<notify_debouncer_mini::DebouncedEvent>, notify::Error>| {
            let events = match events {
                Ok(events) => events,
                Err(e) => {
                    eprintln!("birta: watcher error: {e}");
                    return;
                }
            };

            // Collect unique .md files that changed
            let mut changed: HashSet<PathBuf> = HashSet::new();
            for event in &events {
                if event.kind != DebouncedEventKind::Any {
                    continue;
                }
                let Ok(path) = event.path.canonicalize() else {
                    continue;
                };
                if !path.starts_with(&canonical_base) {
                    continue;
                }
                let inside = path.strip_prefix(&canonical_base).unwrap_or(&path);
                if crate::safety::is_refused(
                    inside,
                    state.allow_hidden || state.source_file.as_deref() == Some(path.as_path()),
                ) {
                    continue;
                }
                let markdown = render::is_md_path(&path.to_string_lossy());
                let watched = state.source_file.as_deref() == Some(path.as_path())
                    || crate::server::lock(&state.watched_text).contains_key(&path);
                if !markdown && !watched {
                    continue;
                }
                let Some(current) = stamp(&path) else {
                    continue;
                };
                match seen.insert(path.clone(), current) {
                    Some(prev) if prev == current => {}
                    // Unseen and unmodified since the watch began, so the page already shows it
                    None if current.0 <= started => {}
                    _ => {
                        changed.insert(path);
                    }
                }
            }

            if changed.is_empty() {
                return;
            }

            let syntax_theme = rt.block_on(async {
                let reg = state.registry.read().await;
                reg.active().active_data().syntax.clone()
            });

            for path in changed {
                let relpath = path
                    .strip_prefix(&canonical_base)
                    .unwrap_or(&path)
                    .to_string_lossy()
                    .into_owned();

                let style = render::Style::new(syntax_theme.as_ref(), state.features);
                let page =
                    match render::load(&path, Path::new(&relpath), style, render::Parts::Both) {
                        Ok(render::Loaded::Page(page)) => page,
                        // Grown past the size limit or turned binary: the page keeps its last version
                        Ok(render::Loaded::Download) => continue,
                        Err(e) => {
                            eprintln!("birta: could not read {relpath}: {e}");
                            continue;
                        }
                    };
                let _ = tx.send(ContentUpdate {
                    relpath,
                    rendered_html: page.html,
                    source_html: page.source,
                    file_stats: page.stats,
                    rev: page.rev,
                });
            }
        },
    )?;

    if let Err(e) = debouncer
        .watcher()
        .watch(&base_dir, notify::RecursiveMode::Recursive)
    {
        eprintln!("birta: warning: directory watch failed: {e}");
        eprintln!("birta: hint: on Linux, try increasing fs.inotify.max_user_watches");
    }

    Ok(debouncer)
}

/// Watch the files of `state.diff` and broadcast a fresh diff when either changes.
///
/// Watches each file's parent directory, because editors that save by
/// renaming replace the file and a watch on the file itself would go stale.
pub(crate) fn watch_diff(
    tx: broadcast::Sender<ContentUpdate>,
    state: Arc<AppState>,
) -> anyhow::Result<Watcher> {
    let files: HashSet<PathBuf> = state
        .diff
        .as_ref()
        .map(|diff| diff.files().into_iter().collect())
        .unwrap_or_default();
    let stamps = |files: &HashSet<PathBuf>| files.iter().map(|f| stamp(f)).collect::<Vec<_>>();
    let mut last = stamps(&files);
    let dirs: HashSet<PathBuf> = files
        .iter()
        .filter_map(|f| f.parent().map(PathBuf::from))
        .collect();
    let rt = tokio::runtime::Handle::current();

    let mut debouncer = new_debouncer(
        Duration::from_millis(200),
        move |events: Result<Vec<notify_debouncer_mini::DebouncedEvent>, notify::Error>| {
            let events = match events {
                Ok(events) => events,
                Err(e) => {
                    eprintln!("birta: watcher error: {e}");
                    return;
                }
            };
            let touched = events.iter().any(|event| {
                event.kind == DebouncedEventKind::Any
                    && event
                        .path
                        .canonicalize()
                        .is_ok_and(|path| files.contains(&path))
            });
            if !touched {
                return;
            }
            let current = stamps(&files);
            if current == last {
                return;
            }
            last = current;
            let Some(diff) = state.diff.as_ref() else {
                return;
            };

            let html = rt.block_on(async {
                let reg = state.registry.read().await;
                diff.render(reg.active().active_data().syntax.as_ref())
            });
            let html = match html {
                Ok(html) => html,
                Err(e) => {
                    eprintln!("birta: {e:#}");
                    return;
                }
            };
            rt.block_on(async {
                *state.current_html.write().await = html.clone();
            });
            let _ = tx.send(ContentUpdate {
                relpath: String::new(),
                rendered_html: html,
                source_html: String::new(),
                file_stats: String::new(),
                rev: String::new(),
            });
        },
    )?;

    for dir in &dirs {
        if let Err(e) = debouncer
            .watcher()
            .watch(dir, notify::RecursiveMode::NonRecursive)
        {
            eprintln!("birta: warning: watching {} failed: {e}", dir.display());
        }
    }

    Ok(debouncer)
}

/// Watch both folders of a folder diff, and ask its worker to check them after each batch.
///
/// The worker decides from stamps what changed. notify reports birta's own reads,
/// so the callback reads nothing and every wake that finds no change costs only `stat`s.
/// The worker hands the watch paths back before each job and after each walk, so a
/// root that is deleted and recreated, or a link added later, is watched again.
pub(crate) fn watch_folder_diff(state: Arc<AppState>) -> anyhow::Result<FolderWatcher> {
    let Some(DiffSource::Folders(folder)) = &state.diff else {
        anyhow::bail!("not a folder diff");
    };
    let paths = folder.watch_paths();
    let roots = watch_roots(Arc::clone(&state))?;
    let marked = Arc::new(Mutex::new(HashSet::new()));
    let parents = watch_root_names(
        Arc::clone(&state),
        paths.0.iter().map(|(root, _)| root.clone()).collect(),
        Arc::clone(&marked),
    )?;
    let watches = Arc::new(Mutex::new(FolderWatches {
        state: Arc::clone(&state),
        roots,
        parents,
        tried: HashMap::new(),
        failed: HashSet::new(),
        marked,
        warned: HashSet::new(),
    }));
    lock(&watches).sync(&paths);
    // Weak, as the worker lives in `state` and the watcher's callback holds `state`
    let handle = Arc::downgrade(&watches);
    folder.watch_with(Box::new(move |paths| {
        handle
            .upgrade()
            .is_some_and(|watches| lock(&watches).sync(paths))
    }));
    Ok(FolderWatcher { _watches: watches })
}

/// A watcher, with nothing watched yet, that wakes the worker after each batch.
///
/// Its callback only sends a job, so dropping it under any lock is safe: neither the
/// debouncer nor notify joins its thread on drop.
fn watch_roots(state: Arc<AppState>) -> anyhow::Result<Debouncer<Lossless<AllEvents>>> {
    let roots = new_debouncer_opt(
        debouncer_config(),
        // An error, such as an inotify queue overflow, may hide a change, so it wakes the worker too
        move |_: Result<Vec<notify_debouncer_mini::DebouncedEvent>, notify::Error>| {
            if let Some(DiffSource::Folders(folder)) = &state.diff {
                folder.request(Job::Rescan);
            }
        },
    )?;
    Ok(roots)
}

fn debouncer_config() -> notify_debouncer_mini::Config {
    // The walk never follows a folder link, so a watch through one would only wake it for nothing
    notify_debouncer_mini::Config::default()
        .with_timeout(Duration::from_millis(200))
        .with_notify_config(notify::Config::default().with_follow_symlinks(false))
}

/// Watches the folders that hold the roots, and marks a root to be watched again when
/// its name is created, removed or renamed, then wakes the worker.
///
/// It has its own inotify instance: an instance that sees a name leave a watched folder
/// drops its watch on the folder under that name, which would end the root's watch.
fn watch_root_names(
    state: Arc<AppState>,
    roots: Vec<PathBuf>,
    marked: Arc<Mutex<HashSet<PathBuf>>>,
) -> anyhow::Result<Debouncer<Lossless<NameEvents>>> {
    let debouncer = new_debouncer_opt(
        debouncer_config(),
        move |events: Result<Vec<notify_debouncer_mini::DebouncedEvent>, notify::Error>| {
            let named: Vec<PathBuf> = match events {
                Ok(events) => roots
                    .iter()
                    .filter(|root| events.iter().any(|event| event.path == **root))
                    .cloned()
                    .collect(),
                Err(_) => roots.clone(),
            };
            if named.is_empty() {
                return;
            }
            lock(&marked).extend(named);
            if let Some(DiffSource::Folders(folder)) = &state.diff {
                folder.request(Job::Rescan);
            }
        },
    )?;
    Ok(debouncer)
}

/// Which events a [`Lossless`] watcher passes on.
trait EventFilter {
    fn keep(event: &notify::Event) -> bool;
}

/// Every event.
struct AllEvents;

impl EventFilter for AllEvents {
    fn keep(_: &notify::Event) -> bool {
        true
    }
}

/// Only the events that can change which folder a name names.
///
/// The parent of a root also reports opening the root, which every walk and every
/// recursive watch does; were that to re-watch the root, the two would wake each other.
struct NameEvents;

impl EventFilter for NameEvents {
    fn keep(event: &notify::Event) -> bool {
        use notify::EventKind;
        use notify::event::ModifyKind;
        matches!(
            event.kind,
            EventKind::Create(_) | EventKind::Remove(_) | EventKind::Modify(ModifyKind::Name(_))
        )
    }
}

/// notify sends an inotify queue overflow as an event with no path, which the debouncer
/// drops, so it becomes an error, which the debouncer passes on.
fn lost_as_error(event: notify::Result<notify::Event>) -> notify::Result<notify::Event> {
    match event {
        Ok(event) if event.need_rescan() => Err(notify::Error::generic("events were lost")),
        event => event,
    }
}

/// A watcher that reports lost events as an error, and passes on only the events `K` keeps.
struct Lossless<K>(RecommendedWatcher, PhantomData<fn() -> K>);

impl<K: EventFilter> notify::Watcher for Lossless<K> {
    fn new<F: notify::EventHandler>(
        mut handler: F,
        config: notify::Config,
    ) -> notify::Result<Self> {
        let filter = move |event| match lost_as_error(event) {
            Ok(event) if !K::keep(&event) => {}
            event => handler.handle_event(event),
        };
        RecommendedWatcher::new(filter, config).map(|watcher| Self(watcher, PhantomData))
    }

    fn watch(&mut self, path: &Path, recursive_mode: RecursiveMode) -> notify::Result<()> {
        self.0.watch(path, recursive_mode)
    }

    fn unwatch(&mut self, path: &Path) -> notify::Result<()> {
        self.0.unwatch(path)
    }

    fn configure(&mut self, option: notify::Config) -> notify::Result<bool> {
        self.0.configure(option)
    }

    fn kind() -> notify::WatcherKind {
        RecommendedWatcher::kind()
    }
}

/// A folder diff's running watcher; dropping it stops the watch.
pub(crate) struct FolderWatcher {
    _watches: Arc<Mutex<FolderWatches>>,
}

/// Why a path is watched, which decides by which watcher and how.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Role {
    Root,
    /// The folder that holds a root, so its name coming back is seen.
    Parent,
    /// The folder of a linked file outside both roots.
    Link,
}

struct FolderWatches {
    /// For building a fresh root watcher; the state reaches these watches only by a Weak.
    state: Arc<AppState>,
    /// Each root, recursively, and each link folder.
    roots: Debouncer<Lossless<AllEvents>>,
    /// The folders that hold the roots.
    parents: Debouncer<Lossless<NameEvents>>,
    /// Each path tried, with its identity then; it is tried again once that changes.
    tried: HashMap<(PathBuf, Role), Option<Identity>>,
    /// Paths whose watch failed other than on the watch limit. A link or parent is retried at
    /// each sync; a root, whose watch lists folders, only once a root is marked.
    failed: HashSet<(PathBuf, Role)>,
    /// Roots whose name changed in their parent. Any mark rebuilds the root watcher, even if the
    /// root looks the same, as it may have dropped its watch, or kept a moved tree's under that name.
    marked: Arc<Mutex<HashSet<PathBuf>>>,
    warned: HashSet<PathBuf>,
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl FolderWatches {
    /// Watches each root recursively, its parent and each link folder not, and says whether
    /// it added a watch. A root is retried only once it is replaced or a root is marked, since
    /// adding a recursive watch lists folders, and that wakes the worker again.
    fn sync(&mut self, (roots, link_dirs): &WatchPaths) -> bool {
        let any_marked = !std::mem::take(&mut *lock(&self.marked)).is_empty();
        // notify files stale and moved-away watches under a root's names, and its unwatch stops
        // at the first stale one, so only a fresh inotify instance forgets them all
        if any_marked {
            match watch_roots(Arc::clone(&self.state)) {
                Ok(fresh) => {
                    self.roots = fresh;
                    self.tried.retain(|(_, role), _| *role == Role::Parent);
                }
                Err(e) => eprintln!("birta: warning: restarting the folder watcher failed: {e}"),
            }
        }
        // A single watch opens nothing, so a failed one can be retried without waking anything
        for key in &self.failed {
            if any_marked || key.1 != Role::Root {
                self.tried.remove(key);
            }
        }
        let mut wanted: Vec<(PathBuf, String, Role)> = roots
            .iter()
            .map(|(root, label)| (root.clone(), label.clone(), Role::Root))
            .collect();
        for (root, label) in roots {
            match root.parent() {
                Some(parent) => wanted.push((
                    parent.to_path_buf(),
                    format!("the folder above {label}"),
                    Role::Parent,
                )),
                None => {
                    self.warn(root, &format!("{label} has no parent folder to watch"));
                }
            }
        }
        for dir in link_dirs {
            wanted.push((dir.clone(), dir.display().to_string(), Role::Link));
        }

        let mut added = false;
        for (path, label, role) in wanted {
            let id = identity(&path);
            let key = (path, role);
            if self.tried.get(&key) == Some(&id) {
                continue;
            }
            self.tried.insert(key.clone(), id);
            // A path that is gone gets its watch when it comes back
            if id.is_none() {
                continue;
            }
            let (path, _) = &key;
            let result = match role {
                Role::Root => self.roots.watcher().watch(path, RecursiveMode::Recursive),
                Role::Link => self
                    .roots
                    .watcher()
                    .watch(path, RecursiveMode::NonRecursive),
                Role::Parent => self
                    .parents
                    .watcher()
                    .watch(path, RecursiveMode::NonRecursive),
            };
            match result {
                Ok(()) => {
                    self.failed.remove(&key);
                    added = true;
                }
                Err(e) => {
                    let limit = matches!(e.kind, notify::ErrorKind::MaxFilesWatch);
                    if self.warn(path, &format!("watching {label} failed: {e}")) && limit {
                        eprintln!(
                            "birta: hint: on Linux, try increasing fs.inotify.max_user_watches"
                        );
                    }
                    if !limit {
                        self.failed.insert(key);
                    }
                }
            }
        }
        added
    }

    /// Prints a warning once per path; whether it printed.
    fn warn(&mut self, path: &Path, message: &str) -> bool {
        let first = self.warned.insert(path.to_path_buf());
        if first {
            eprintln!("birta: warning: {message}");
        }
        first
    }
}

/// Which file a path names; a folder deleted and recreated gets a new one.
/// The birth time is part of it, as a folder recreated at once often gets its old inode.
type Identity = (u64, u64, Option<SystemTime>);

#[cfg(unix)]
fn identity(path: &Path) -> Option<Identity> {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::metadata(path).ok()?;
    Some((meta.dev(), meta.ino(), meta.created().ok()))
}

#[cfg(not(unix))]
fn identity(path: &Path) -> Option<Identity> {
    let meta = std::fs::metadata(path).ok().filter(|meta| meta.is_dir())?;
    Some((0, 0, meta.created().ok()))
}

/// Watches the annotation store's folder, so tabs hear of changes made by `birta --annotations
/// --clear` or another birta. The folder is created first, as a watch needs it to exist.
pub(crate) fn watch_annotations(
    store: &crate::annotations::Store,
    tx: broadcast::Sender<()>,
) -> anyhow::Result<Watcher> {
    use crate::annotations::Store;
    store.ensure_dir()?;
    let mut debouncer = new_debouncer(
        Duration::from_millis(200),
        move |events: Result<Vec<notify_debouncer_mini::DebouncedEvent>, notify::Error>| {
            let Ok(events) = events else { return };
            let state_file = |path: &Path| path.file_name().is_some_and(Store::is_state_file);
            if events.iter().any(|event| state_file(&event.path)) {
                let _ = tx.send(());
            }
        },
    )?;
    debouncer
        .watcher()
        .watch(store.dir(), RecursiveMode::NonRecursive)?;
    Ok(debouncer)
}

#[cfg(test)]
mod tests {
    use super::*;
    use notify::event::{CreateKind, Flag};
    use notify::{Event, EventKind};

    #[test]
    fn an_overflow_becomes_an_error_and_other_events_pass() {
        let overflow = Event::new(EventKind::Other).set_flag(Flag::Rescan);
        assert!(lost_as_error(Ok(overflow)).is_err());

        let created = Event::new(EventKind::Create(CreateKind::Folder)).add_path("/a".into());
        assert_eq!(lost_as_error(Ok(created.clone())).unwrap(), created);
    }
}
