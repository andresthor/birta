use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use notify_debouncer_mini::{DebouncedEventKind, new_debouncer};
use tokio::sync::broadcast;

use crate::diff_tree::Job;
use crate::render;
use crate::server::{AppState, ContentUpdate, DiffSource};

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
) -> anyhow::Result<notify_debouncer_mini::Debouncer<notify::RecommendedWatcher>> {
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
) -> anyhow::Result<notify_debouncer_mini::Debouncer<notify::RecommendedWatcher>> {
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
pub(crate) fn watch_folder_diff(
    state: Arc<AppState>,
) -> anyhow::Result<notify_debouncer_mini::Debouncer<notify::RecommendedWatcher>> {
    let Some(DiffSource::Folders(folder)) = &state.diff else {
        anyhow::bail!("not a folder diff");
    };
    let (roots, link_dirs) = folder.watch_paths();
    let wake = Arc::clone(&state);

    let mut debouncer = new_debouncer(
        Duration::from_millis(200),
        // An error such as an inotify queue overflow may hide a change, so it wakes the worker too
        move |_: Result<Vec<notify_debouncer_mini::DebouncedEvent>, notify::Error>| {
            if let Some(DiffSource::Folders(folder)) = &wake.diff {
                folder.request(Job::Rescan);
            }
        },
    )?;

    let watches = roots
        .into_iter()
        .map(|(root, label)| (root, label, notify::RecursiveMode::Recursive))
        .chain(link_dirs.into_iter().map(|dir| {
            let label = dir.display().to_string();
            (dir, label, notify::RecursiveMode::NonRecursive)
        }));
    for (path, label, mode) in watches {
        if let Err(e) = debouncer.watcher().watch(&path, mode) {
            eprintln!("birta: warning: watching {label} failed: {e}");
            eprintln!("birta: hint: on Linux, try increasing fs.inotify.max_user_watches");
        }
    }

    Ok(debouncer)
}
