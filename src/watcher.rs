use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::RecvTimeoutError;
use std::time::{Duration, Instant};

use notify::event::{AccessKind, AccessMode};
use notify::{EventKind, RecommendedWatcher, Watcher};
use tokio::sync::broadcast;

use crate::render;
use crate::server::{AppState, ContentUpdate};

/// Watch a directory recursively and broadcast rendered HTML for changed `.md` files.
pub(crate) fn watch_dir(
    base_dir: PathBuf,
    tx: broadcast::Sender<ContentUpdate>,
    state: Arc<AppState>,
) -> anyhow::Result<RecommendedWatcher> {
    let canonical_base = base_dir.canonicalize()?;
    let rt = tokio::runtime::Handle::current();

    let mut watcher = watch_changes(is_markdown, move |paths: HashSet<PathBuf>| {
        // Collect unique .md files that changed
        let mut changed: HashSet<PathBuf> = HashSet::new();
        for path in &paths {
            let Ok(path) = path.canonicalize() else {
                continue;
            };
            if !path.starts_with(&canonical_base) {
                continue;
            }
            match path.extension().and_then(|e| e.to_str()) {
                Some("md" | "markdown") => {
                    changed.insert(path);
                }
                _ => continue,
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
    })?;

    if let Err(e) = watcher.watch(&base_dir, notify::RecursiveMode::Recursive) {
        eprintln!("birta: warning: directory watch failed: {e}");
        eprintln!("birta: hint: on Linux, try increasing fs.inotify.max_user_watches");
    }

    Ok(watcher)
}

/// Watch the files of `state.diff` and broadcast a fresh diff when either changes.
///
/// Watches each file's parent directory, because editors that save by
/// renaming replace the file and a watch on the file itself would go stale.
pub(crate) fn watch_diff(
    tx: broadcast::Sender<ContentUpdate>,
    state: Arc<AppState>,
) -> anyhow::Result<RecommendedWatcher> {
    let files: HashSet<PathBuf> = state
        .diff
        .as_ref()
        .map(|diff| diff.files().into_iter().collect())
        .unwrap_or_default();
    let dirs: HashSet<PathBuf> = files
        .iter()
        .filter_map(|f| f.parent().map(PathBuf::from))
        .collect();
    let rt = tokio::runtime::Handle::current();

    let names: HashSet<std::ffi::OsString> = files
        .iter()
        .filter_map(|f| f.file_name().map(Into::into))
        .collect();
    let relevant = move |path: &Path| path.file_name().is_some_and(|n| names.contains(n));

    let mut watcher = watch_changes(relevant, move |paths: HashSet<PathBuf>| {
        let touched = paths
            .iter()
            .any(|path| path.canonicalize().is_ok_and(|path| files.contains(&path)));
        let Some(diff) = state.diff.as_ref().filter(|_| touched) else {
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
    })?;

    for dir in &dirs {
        if let Err(e) = watcher.watch(dir, notify::RecursiveMode::NonRecursive) {
            eprintln!("birta: warning: watching {} failed: {e}", dir.display());
        }
    }

    Ok(watcher)
}

const DEBOUNCE: Duration = Duration::from_millis(200);
/// Longest a change waits while edits keep landing, so a busy file still shows up.
const MAX_WAIT: Duration = Duration::from_secs(1);

/// Call `on_change` with the relevant paths that changed, once they have been quiet
/// for [`DEBOUNCE`] or waited [`MAX_WAIT`]. Reads are ignored: inotify reports opens,
/// so birta reading a changed file would otherwise count as another change, forever.
fn watch_changes(
    relevant: impl Fn(&Path) -> bool + Send + 'static,
    mut on_change: impl FnMut(HashSet<PathBuf>) + Send + 'static,
) -> notify::Result<RecommendedWatcher> {
    let (tx, rx) = std::sync::mpsc::channel::<notify::Result<notify::Event>>();
    let watcher = notify::recommended_watcher(tx)?;

    // Ends when the watcher is dropped, which closes the channel
    std::thread::spawn(move || {
        let mut pending: HashSet<PathBuf> = HashSet::new();
        let mut first_at = Instant::now();
        loop {
            let next = if pending.is_empty() {
                rx.recv().map_err(|_| RecvTimeoutError::Disconnected)
            } else {
                let left = MAX_WAIT.saturating_sub(first_at.elapsed());
                rx.recv_timeout(DEBOUNCE.min(left))
            };
            match next {
                Ok(Ok(event)) if is_write(&event.kind) => {
                    if pending.is_empty() {
                        first_at = Instant::now();
                    }
                    pending.extend(event.paths.into_iter().filter(|p| relevant(p)));
                }
                Ok(Ok(_)) => {}
                Ok(Err(e)) => eprintln!("birta: watcher error: {e}"),
                Err(RecvTimeoutError::Timeout) => on_change(std::mem::take(&mut pending)),
                Err(RecvTimeoutError::Disconnected) => return,
            }
            if !pending.is_empty() && first_at.elapsed() >= MAX_WAIT {
                on_change(std::mem::take(&mut pending));
            }
        }
    });

    Ok(watcher)
}

fn is_markdown(path: &Path) -> bool {
    matches!(
        path.extension().and_then(|e| e.to_str()),
        Some("md" | "markdown")
    )
}

fn is_write(kind: &EventKind) -> bool {
    match kind {
        EventKind::Access(access) => *access == AccessKind::Close(AccessMode::Write),
        _ => true,
    }
}
