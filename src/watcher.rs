use std::collections::{HashMap, HashSet};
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
                if !matches!(
                    path.extension().and_then(|e| e.to_str()),
                    Some("md" | "markdown")
                ) {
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

                let markdown = match std::fs::read_to_string(&path) {
                    Ok(s) => s,
                    Err(e) => {
                        eprintln!("birta: could not read {relpath}: {e}");
                        continue;
                    }
                };

                let html = render::render_dir(
                    &markdown,
                    render::Style::new(syntax_theme.as_ref(), state.features),
                    std::path::Path::new(&relpath),
                );
                let source = render::render_source(&markdown, syntax_theme.as_ref());
                let file_stats = render::format_file_stats(&markdown);
                let _ = tx.send(ContentUpdate {
                    relpath,
                    rendered_html: html,
                    source_html: source,
                    file_stats,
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
    let wake = Arc::clone(&state);
    // The walk never follows a folder link, so a watch through one would only wake it for nothing
    let config = notify_debouncer_mini::Config::default()
        .with_timeout(Duration::from_millis(200))
        .with_notify_config(notify::Config::default().with_follow_symlinks(false));
    let debouncer = new_debouncer_opt(
        config,
        // An error such as an inotify queue overflow may hide a change, so it wakes the worker too
        move |_: Result<Vec<notify_debouncer_mini::DebouncedEvent>, notify::Error>| {
            if let Some(DiffSource::Folders(folder)) = &wake.diff {
                folder.request(Job::Rescan);
            }
        },
    )?;
    let watches = Arc::new(Mutex::new(FolderWatches {
        debouncer,
        tried: HashMap::new(),
        warned: HashSet::new(),
    }));
    lock(&watches).sync(&folder.watch_paths());
    // Weak, as the worker lives in `state` and the watcher's callback holds `state`
    let handle = Arc::downgrade(&watches);
    folder.watch_with(Box::new(move |paths| {
        handle
            .upgrade()
            .is_some_and(|watches| lock(&watches).sync(paths))
    }));
    Ok(FolderWatcher { _watches: watches })
}

/// A folder diff's running watcher; dropping it stops the watch.
pub(crate) struct FolderWatcher {
    _watches: Arc<Mutex<FolderWatches>>,
}

struct FolderWatches {
    debouncer: Watcher,
    /// Each path tried, with its identity then; it is tried again only once that changes.
    tried: HashMap<PathBuf, Option<Identity>>,
    warned: HashSet<PathBuf>,
}

fn lock(watches: &Mutex<FolderWatches>) -> std::sync::MutexGuard<'_, FolderWatches> {
    watches.lock().unwrap_or_else(PoisonError::into_inner)
}

impl FolderWatches {
    /// Watches each root recursively, its parent and each link folder not, and says whether
    /// it added a watch. A path is retried only once it is replaced, since adding a recursive
    /// watch lists folders, and that wakes the worker again.
    fn sync(&mut self, (roots, link_dirs): &WatchPaths) -> bool {
        let inside_root = |path: &Path| roots.iter().any(|(root, _)| path.starts_with(root));
        let mut wanted: Vec<(PathBuf, String, RecursiveMode)> = roots
            .iter()
            .map(|(root, label)| (root.clone(), label.clone(), RecursiveMode::Recursive))
            .collect();
        // Seeing the root's own name come and go is the only way to notice it return
        for (root, label) in roots {
            match root.parent() {
                // A non-recursive watch would replace the recursive one notify keeps for the root
                Some(parent) if inside_root(parent) => {}
                Some(parent) => wanted.push((
                    parent.to_path_buf(),
                    format!("the folder above {label}"),
                    RecursiveMode::NonRecursive,
                )),
                None => {
                    self.warn(root, &format!("{label} has no parent folder to watch"));
                }
            }
        }
        for dir in link_dirs {
            wanted.push((
                dir.clone(),
                dir.display().to_string(),
                RecursiveMode::NonRecursive,
            ));
        }

        let mut added = false;
        for (path, label, mode) in wanted {
            let id = identity(&path);
            if self.tried.get(&path) == Some(&id) {
                continue;
            }
            self.tried.insert(path.clone(), id);
            // A path that is gone gets its watch when it comes back
            if id.is_none() {
                continue;
            }
            match self.debouncer.watcher().watch(&path, mode) {
                Ok(()) => added = true,
                Err(e) => {
                    if self.warn(&path, &format!("watching {label} failed: {e}"))
                        && matches!(e.kind, notify::ErrorKind::MaxFilesWatch)
                    {
                        eprintln!(
                            "birta: hint: on Linux, try increasing fs.inotify.max_user_watches"
                        );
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
type Identity = (u64, u64);

#[cfg(unix)]
fn identity(path: &Path) -> Option<Identity> {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::metadata(path).ok()?;
    Some((meta.dev(), meta.ino()))
}

#[cfg(not(unix))]
fn identity(path: &Path) -> Option<Identity> {
    path.is_dir().then_some((0, 0))
}
