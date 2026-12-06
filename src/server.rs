use std::net::SocketAddr;
use std::path::{Path as StdPath, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::Router;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, Request, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use tokio::net::TcpListener;
use tokio::sync::{Notify, RwLock, broadcast};

use birta_core::diff::{DiffOptions, Layout};
use birta_core::theme::SyntaxTheme;

use crate::diff_input::{DiffInput, DiffSpec, labels_and_title, mixed_kinds};
use crate::diff_tree::{FolderDiff, Job, SyntaxId};
use crate::render::{Features, Loaded, Style};
use crate::task::toggle_task;
use crate::theme::{ResolvedTheme, ThemeRegistry, Variant};
use crate::write::{WriteError, write_source};
use crate::{render, safety, template, watcher};

/// A content update broadcast from the watcher or theme change.
#[derive(Clone)]
pub(crate) struct ContentUpdate {
    pub(crate) relpath: String,
    pub(crate) rendered_html: String,
    pub(crate) source_html: String,
    pub(crate) file_stats: String,
    /// The revision rendered; empty for a diff.
    pub(crate) rev: String,
}

const REV_HEADER: &str = "x-birta-rev";
const SHUTDOWN_GRACE_PERIOD: Duration = Duration::from_secs(5);
const FAVICON: &[u8] = include_bytes!("../assets/favicon.png");

/// Options for starting the server.
pub struct ServerOptions {
    pub port: u16,
    pub no_open: bool,
    pub custom_css: Option<String>,
    pub font_css: Option<String>,
    pub theme: ResolvedTheme,
    pub enable_swap: bool,
    pub enable_toggle: bool,
    pub show_header: bool,
    pub reading_mode: bool,
    pub raw_mode: bool,
    pub features: Features,
    pub keybindings_json: String,
    /// Variant was explicitly chosen via `--light`/`--dark` or config.
    pub variant_explicit: bool,
    /// Keep serving after the last tab closes, until a signal stops the process.
    pub keep_alive: bool,
    /// Refuse every request that writes to a served file: checkbox toggles and edits.
    pub read_only: bool,
    /// Take edits from any client that passes the Host and Origin checks, not only from
    /// loopback without a proxy in between.
    pub remote_edits: bool,
    /// The editor takes vim keys on pages with a fine pointer.
    pub editor_vim: bool,
    /// Serve hidden paths below the served folder; secrets stay refused.
    pub allow_hidden: bool,
    /// Host names to answer to besides addresses, `localhost` and `*.ts.net`,
    /// each as [`parse_allowed_host`] returns it.
    pub allowed_hosts: Vec<String>,
    /// Where readers' annotations go, and from whom; `None` turns annotating off. Only a
    /// markdown file served from disk takes them: a diff or stdin ignores this.
    pub annotations: Option<Annotations>,
}

/// The annotation store a server serves, and who may use it.
pub struct Annotations {
    pub store: crate::annotations::Store,
    /// Take annotations from any client that passes the Host and Origin checks, not only
    /// from loopback without a proxy in between.
    pub remote: bool,
}

/// One side of a diff. Pipes and devices (`<(git show ...)`, `/dev/null`) are
/// read once, since reading them again yields nothing; revisions never change.
enum DiffSide {
    File(PathBuf),
    Fixed(String),
}

impl DiffSide {
    fn open(input: &DiffInput, other: &DiffInput) -> anyhow::Result<Self> {
        let path = match input {
            DiffInput::Path(path) => path,
            DiffInput::Revision { text, .. } => return Ok(DiffSide::Fixed(text.clone())),
            DiffInput::Folder { .. }
            | DiffInput::EmptyFolder
            | DiffInput::RevisionFolder { .. } => {
                anyhow::bail!("{}", mixed_kinds(&input.name(), &other.name()))
            }
        };
        let text = read_side(path)?;
        if path.metadata().is_ok_and(|m| m.is_file()) {
            Ok(DiffSide::File(path.canonicalize()?))
        } else {
            Ok(DiffSide::Fixed(text))
        }
    }

    fn text(&self) -> anyhow::Result<String> {
        match self {
            DiffSide::File(path) => read_side(path),
            DiffSide::Fixed(text) => Ok(text.clone()),
        }
    }
}

fn read_side(path: &StdPath) -> anyhow::Result<String> {
    use anyhow::Context;
    std::fs::read_to_string(path).with_context(|| format!("could not read {}", path.display()))
}

/// What `--diff` compares: two files (or revisions), or two folders.
pub(crate) enum DiffSource {
    Files(FileDiff),
    Folders(FolderDiff),
}

impl DiffSource {
    /// Open two folders as a folder diff, anything else as a file diff.
    pub(crate) fn open(spec: DiffSpec, layout: Layout) -> anyhow::Result<Self> {
        match (spec.old.is_folder(), spec.new.is_folder()) {
            (true, true) => Ok(DiffSource::Folders(FolderDiff::open(spec, layout)?)),
            (false, false) => Ok(DiffSource::Files(FileDiff::open(spec, layout)?)),
            (true, false) => anyhow::bail!("{}", mixed_kinds(&spec.old.name(), &spec.new.name())),
            (false, true) => anyhow::bail!("{}", mixed_kinds(&spec.new.name(), &spec.old.name())),
        }
    }

    pub(crate) fn title(&self) -> &str {
        match self {
            DiffSource::Files(diff) => &diff.title,
            DiffSource::Folders(folder) => folder.title(),
        }
    }

    /// The files a file diff watches; a folder diff has its own watcher.
    pub(crate) fn files(&self) -> Vec<PathBuf> {
        match self {
            DiffSource::Files(diff) => diff.files(),
            DiffSource::Folders(_) => Vec::new(),
        }
    }

    /// The page to serve before any update: a file diff renders now, a folder
    /// diff serves its placeholders until the worker publishes.
    fn initial_html(&self, syntax: Option<&SyntaxTheme>) -> anyhow::Result<String> {
        match self {
            DiffSource::Files(source) => {
                let diff = source.diff(syntax)?;
                if diff.identical
                    && let Some(note) = &source.identical_note
                {
                    eprintln!("birta: {note}");
                }
                Ok(diff.html)
            }
            DiffSource::Folders(folder) => Ok(folder.page()),
        }
    }

    /// Re-read a file diff; a folder diff's page only changes through its worker.
    pub(crate) fn render(&self, syntax: Option<&SyntaxTheme>) -> anyhow::Result<String> {
        match self {
            DiffSource::Files(diff) => diff.render(syntax),
            DiffSource::Folders(folder) => Ok(folder.page()),
        }
    }

    fn page_kind(&self) -> template::DiffPage {
        match self {
            DiffSource::Files(_) => template::DiffPage::File,
            DiffSource::Folders(_) => template::DiffPage::Folder,
        }
    }
}

/// The two sides compared by `--diff`, with their column labels.
pub(crate) struct FileDiff {
    old: DiffSide,
    new: DiffSide,
    labels: [String; 2],
    title: String,
    layout: Layout,
    identical_note: Option<String>,
}

impl FileDiff {
    /// Read both sides once, so an unreadable side fails before serving.
    pub(crate) fn open(spec: DiffSpec, layout: Layout) -> anyhow::Result<Self> {
        // Beside a revision label, a bare file name would hide which file it is
        let with_revision = [&spec.old, &spec.new]
            .iter()
            .any(|input| matches!(input, DiffInput::Revision { .. }));
        let label = |input: &DiffInput| match input {
            DiffInput::Path(path) if !with_revision => side_name(path),
            other => other.name(),
        };
        let (labels, title) = labels_and_title(label(&spec.old), label(&spec.new));
        Ok(FileDiff {
            old: DiffSide::open(&spec.old, &spec.new)?,
            new: DiffSide::open(&spec.new, &spec.old)?,
            labels,
            title,
            layout,
            identical_note: spec.identical_note,
        })
    }

    /// The files to watch; fixed sides never change.
    pub(crate) fn files(&self) -> Vec<PathBuf> {
        [&self.old, &self.new]
            .into_iter()
            .filter_map(|side| match side {
                DiffSide::File(path) => Some(path.clone()),
                DiffSide::Fixed(_) => None,
            })
            .collect()
    }

    /// Re-read both sides and diff them.
    pub(crate) fn render(&self, syntax: Option<&SyntaxTheme>) -> anyhow::Result<String> {
        Ok(self.diff(syntax)?.html)
    }

    fn diff(&self, syntax: Option<&SyntaxTheme>) -> anyhow::Result<birta_core::diff::Diff> {
        let (old, new) = (self.old.text()?, self.new.text()?);
        let mut opts = DiffOptions {
            syntax_theme: syntax,
            context: Some(3),
            layout: self.layout,
            labels: Some([&self.labels[0], &self.labels[1]]),
            ..Default::default()
        };
        if let Some(note) = &self.identical_note {
            opts.strings.identical = note;
        }
        Ok(birta_core::diff::diff(&old, &new, &opts))
    }
}

/// A file's name, or the whole path for a pipe or device, whose name says nothing.
fn side_name(path: &StdPath) -> String {
    match path.file_name() {
        Some(name) if path.is_file() => name.to_string_lossy().into_owned(),
        _ => path.display().to_string(),
    }
}

pub(crate) struct AppState {
    pub(crate) base_dir: PathBuf,
    pub(crate) source_file: Option<PathBuf>,
    pub(crate) filename: String,
    /// Relative path of the initial file from base_dir (e.g. "README.md").
    pub(crate) initial_relpath: Option<String>,
    /// Set when serving `--diff OLD NEW` instead of a markdown file.
    pub(crate) diff: Option<DiffSource>,
    pub(crate) custom_css: Option<String>,
    /// Raw rendered HTML (not JSON-wrapped).
    pub(crate) current_html: RwLock<String>,
    /// Syntax-highlighted source HTML for the code view.
    pub(crate) current_source_html: RwLock<String>,
    /// Formatted file stats string (e.g. "215 lines (154 loc) · 5.25 KB") for the raw-mode header.
    pub(crate) current_file_stats: RwLock<String>,
    /// The revision of the initial file as last rendered, for a new tab's greeting.
    pub(crate) current_rev: RwLock<String>,
    /// Sends content updates from the watcher.
    pub(crate) tx: broadcast::Sender<ContentUpdate>,
    /// Sends ready-to-send JSON strings (theme_update messages).
    pub(crate) theme_tx: broadcast::Sender<String>,
    pub(crate) scroll_tx: broadcast::Sender<u32>,
    pub(crate) connections: AtomicUsize,
    pub(crate) all_disconnected: Notify,
    pub(crate) registry: RwLock<ThemeRegistry>,
    pub(crate) enable_toggle: bool,
    pub(crate) font_css: Option<String>,
    pub(crate) show_header: bool,
    pub(crate) reading_mode: bool,
    pub(crate) raw_mode: bool,
    pub(crate) features: Features,
    pub(crate) keybindings_json: String,
    /// Variant was explicitly chosen via `--light`/`--dark` or config.
    pub(crate) variant_explicit: bool,
    /// Epoch seconds of the last HTTP request (prevents premature auto-shutdown).
    pub(crate) last_request: AtomicU64,
    pub(crate) keep_alive: bool,
    pub(crate) read_only: bool,
    /// Edits are taken from clients beyond loopback, as through a proxy.
    pub(crate) remote_edits: bool,
    /// The editor takes vim keys, where the page has a fine pointer.
    pub(crate) editor_vim: bool,
    /// Serve hidden paths below the served folder; secrets stay refused.
    pub(crate) allow_hidden: bool,
    /// Host names to answer to besides addresses, `localhost` and `*.ts.net`.
    pub(crate) allowed_hosts: Vec<String>,
    /// Text files a connected tab shows, with how many tabs show each. The
    /// watcher re-renders only these, not every text file under the folder.
    pub(crate) watched_text: std::sync::Mutex<std::collections::HashMap<PathBuf, usize>>,
    /// Where annotations go; `None` when annotating is off.
    pub(crate) annotations: Option<crate::annotations::Store>,
    /// Annotations are taken from clients beyond loopback, as through a proxy.
    pub(crate) remote_annotations: bool,
    /// Tells every tab that some file's annotations changed.
    pub(crate) annotations_tx: broadcast::Sender<()>,
}

pub(crate) fn lock<T>(mutex: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

pub async fn run(file: PathBuf, opts: ServerOptions) -> anyhow::Result<()> {
    let addr = SocketAddr::from(([127, 0, 0, 1], opts.port));
    let listener = TcpListener::bind(addr).await?;
    let actual_addr = listener.local_addr()?;

    let filename = file
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "untitled".to_string());

    eprintln!("birta: serving {filename} at http://{actual_addr}");

    if !opts.no_open {
        let url = format!("http://{actual_addr}");
        if let Err(e) = open::that(&url) {
            eprintln!("birta: could not open browser: {e}");
        }
    }

    start(file, listener, opts).await
}

/// Serve markdown read from stdin (no file watching).
pub async fn run_stdin(markdown: &str, opts: ServerOptions) -> anyhow::Result<()> {
    let addr = SocketAddr::from(([127, 0, 0, 1], opts.port));
    let listener = TcpListener::bind(addr).await?;
    let actual_addr = listener.local_addr()?;

    eprintln!("birta: serving stdin at http://{actual_addr}");

    if !opts.no_open {
        let url = format!("http://{actual_addr}");
        if let Err(e) = open::that(&url) {
            eprintln!("birta: could not open browser: {e}");
        }
    }

    let syntax = opts.theme.active_data().syntax.as_ref();
    let content_html = render::render(markdown, Style::new(syntax, opts.features));
    let source_html = render::render_source(markdown, syntax);
    let file_stats = render::format_file_stats(markdown);

    let mut registry = ThemeRegistry::new(opts.theme);
    if opts.enable_swap {
        registry.discover_all(&crate::theme::search());
    }
    let base_dir = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));

    let (tx, _rx) = broadcast::channel::<ContentUpdate>(16);
    let (theme_tx, _) = broadcast::channel::<String>(16);
    let (scroll_tx, _) = broadcast::channel::<u32>(16);

    let state = Arc::new(AppState {
        base_dir,
        source_file: None,
        filename: "stdin".to_string(),
        initial_relpath: None,
        diff: None,
        custom_css: opts.custom_css,
        current_html: RwLock::new(content_html),
        current_source_html: RwLock::new(source_html),
        current_file_stats: RwLock::new(file_stats),
        current_rev: RwLock::new(String::new()),
        tx,
        theme_tx,
        scroll_tx,
        connections: AtomicUsize::new(0),
        all_disconnected: Notify::new(),
        registry: RwLock::new(registry),
        enable_toggle: opts.enable_toggle,
        font_css: opts.font_css,
        show_header: opts.show_header,
        reading_mode: opts.reading_mode,
        raw_mode: opts.raw_mode,
        features: opts.features,
        variant_explicit: opts.variant_explicit,
        keybindings_json: opts.keybindings_json,
        keep_alive: opts.keep_alive,
        read_only: opts.read_only,
        allow_hidden: opts.allow_hidden,
        allowed_hosts: opts.allowed_hosts.clone(),
        watched_text: Default::default(),
        remote_edits: opts.remote_edits,
        editor_vim: opts.editor_vim,
        annotations: None,
        remote_annotations: false,
        annotations_tx: broadcast::channel(16).0,
        last_request: AtomicU64::new(now_secs()),
    });

    let app = router(state.clone());
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown_signal(state))
    .await?;

    Ok(())
}

/// Start serving a markdown file on the given listener.
pub async fn start(
    file: PathBuf,
    listener: TcpListener,
    opts: ServerOptions,
) -> anyhow::Result<()> {
    let canonical_file = file.canonicalize()?;
    let base_dir = canonical_file
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
    let initial_relpath = canonical_file
        .strip_prefix(&base_dir)
        .ok()
        .map(|p| p.to_string_lossy().into_owned());

    let syntax = opts.theme.active_data().syntax.as_ref();
    let relpath = initial_relpath.as_deref().unwrap_or_default();
    let initial = match render::load(
        &canonical_file,
        StdPath::new(relpath),
        Style::new(syntax, opts.features),
        render::Parts::Both,
    )? {
        Loaded::Page(page) => page,
        Loaded::Download => anyhow::bail!(
            "{} is not a markdown or text file (binary, over {} MiB or over {} lines)",
            file.display(),
            render::TEXT_LIMIT / (1024 * 1024),
            render::LINE_LIMIT
        ),
    };
    let (content_html, source_html, file_stats, rev) =
        (initial.html, initial.source, initial.stats, initial.rev);

    let filename = file
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "untitled".to_string());

    let mut registry = ThemeRegistry::new(opts.theme);
    if opts.enable_swap {
        registry.discover_all(&crate::theme::search());
    }

    let (tx, _rx) = broadcast::channel::<ContentUpdate>(16);
    let (theme_tx, _) = broadcast::channel::<String>(16);
    let (scroll_tx, _) = broadcast::channel::<u32>(16);

    let now_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();

    let annotations_tx = broadcast::channel(16).0;
    let mut annotations = opts.annotations;
    let mut _annotation_watcher = None;
    if let Some(a) = &annotations {
        match watcher::watch_annotations(&a.store, annotations_tx.clone()) {
            Ok(watcher) => _annotation_watcher = Some(watcher),
            Err(e) if a.remote => return Err(e),
            // Only the default is on without being asked for, so only it gives way
            Err(e) => {
                eprintln!("birta: annotations are off: {e:#}");
                annotations = None;
            }
        }
    }

    let state = Arc::new(AppState {
        base_dir,
        source_file: Some(canonical_file),
        filename,
        initial_relpath,
        diff: None,
        custom_css: opts.custom_css,
        current_html: RwLock::new(content_html),
        current_source_html: RwLock::new(source_html),
        current_file_stats: RwLock::new(file_stats),
        current_rev: RwLock::new(rev),
        tx: tx.clone(),
        theme_tx,
        scroll_tx,
        connections: AtomicUsize::new(0),
        all_disconnected: Notify::new(),
        registry: RwLock::new(registry),
        enable_toggle: opts.enable_toggle,
        font_css: opts.font_css,
        show_header: opts.show_header,
        reading_mode: opts.reading_mode,
        raw_mode: opts.raw_mode,
        features: opts.features,
        variant_explicit: opts.variant_explicit,
        keybindings_json: opts.keybindings_json,
        keep_alive: opts.keep_alive,
        read_only: opts.read_only,
        allow_hidden: opts.allow_hidden,
        allowed_hosts: opts.allowed_hosts.clone(),
        watched_text: Default::default(),
        last_request: AtomicU64::new(now_secs),
        remote_edits: opts.remote_edits,
        editor_vim: opts.editor_vim,
        remote_annotations: annotations.as_ref().is_some_and(|a| a.remote),
        annotations: annotations.map(|a| a.store),
        annotations_tx,
    });

    let state_for_task = Arc::clone(&state);
    let mut rx = tx.subscribe();
    tokio::spawn(async move {
        while let Ok(update) = rx.recv().await {
            if state_for_task.initial_relpath.as_deref() == Some(&update.relpath) {
                // Held while the rest is written, so a greeting pairs a page with its own rev
                let mut html = state_for_task.current_html.write().await;
                *html = update.rendered_html;
                *state_for_task.current_source_html.write().await = update.source_html;
                *state_for_task.current_file_stats.write().await = update.file_stats;
                *state_for_task.current_rev.write().await = update.rev;
            }
        }
    });

    let state_for_watcher = Arc::clone(&state);
    let _debouncer = watcher::watch_dir(state.base_dir.clone(), tx, state_for_watcher)?;

    let app = router(state.clone());
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown_signal(state))
    .await?;

    Ok(())
}

/// Serve a live diff of two files or revisions.
pub async fn run_diff(spec: DiffSpec, layout: Layout, opts: ServerOptions) -> anyhow::Result<()> {
    let source = DiffSource::open(spec, layout)?;
    let addr = SocketAddr::from(([127, 0, 0, 1], opts.port));
    let listener = TcpListener::bind(addr).await?;
    let actual_addr = listener.local_addr()?;

    eprintln!("birta: serving {} at http://{actual_addr}", source.title());

    if !opts.no_open {
        let url = format!("http://{actual_addr}");
        if let Err(e) = open::that(&url) {
            eprintln!("birta: could not open browser: {e}");
        }
    }

    serve_diff(source, listener, opts).await
}

/// Start serving a diff on the given listener.
pub async fn start_diff(
    spec: DiffSpec,
    layout: Layout,
    listener: TcpListener,
    opts: ServerOptions,
) -> anyhow::Result<()> {
    serve_diff(DiffSource::open(spec, layout)?, listener, opts).await
}

async fn serve_diff(
    source: DiffSource,
    listener: TcpListener,
    opts: ServerOptions,
) -> anyhow::Result<()> {
    let (state, _debouncer) = diff_state(source, opts)?;
    let app = router(state.clone());
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown_signal(state))
    .await?;

    Ok(())
}

/// The state for serving `source`, with its render worker and file watcher running.
///
/// The watcher runs until the returned box is dropped.
fn diff_state(
    source: DiffSource,
    opts: ServerOptions,
) -> anyhow::Result<(Arc<AppState>, Box<dyn Send>)> {
    let syntax = opts.theme.active_data().syntax.clone();
    let syntax_id = SyntaxId::of(&opts.theme);
    let content_html = source.initial_html(syntax.as_ref())?;
    // Diff mode serves no files besides the page, so this is never read
    let base_dir = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));

    let mut registry = ThemeRegistry::new(opts.theme);
    if opts.enable_swap {
        registry.discover_all(&crate::theme::search());
    }

    let (tx, _rx) = broadcast::channel::<ContentUpdate>(16);
    let (theme_tx, _) = broadcast::channel::<String>(16);
    let (scroll_tx, _) = broadcast::channel::<u32>(16);

    let state = Arc::new(AppState {
        base_dir,
        source_file: None,
        filename: source.title().to_string(),
        initial_relpath: None,
        diff: Some(source),
        custom_css: opts.custom_css,
        current_html: RwLock::new(content_html),
        current_source_html: RwLock::new(String::new()),
        current_file_stats: RwLock::new(String::new()),
        current_rev: RwLock::new(String::new()),
        tx: tx.clone(),
        theme_tx,
        scroll_tx,
        connections: AtomicUsize::new(0),
        all_disconnected: Notify::new(),
        registry: RwLock::new(registry),
        enable_toggle: opts.enable_toggle,
        font_css: opts.font_css,
        show_header: opts.show_header,
        reading_mode: opts.reading_mode,
        raw_mode: false,
        features: opts.features,
        variant_explicit: opts.variant_explicit,
        keybindings_json: opts.keybindings_json,
        keep_alive: opts.keep_alive,
        read_only: opts.read_only,
        allow_hidden: opts.allow_hidden,
        allowed_hosts: opts.allowed_hosts.clone(),
        watched_text: Default::default(),
        remote_edits: opts.remote_edits,
        editor_vim: opts.editor_vim,
        annotations: None,
        remote_annotations: false,
        annotations_tx: broadcast::channel(16).0,
        last_request: AtomicU64::new(now_secs()),
    });

    let watcher: Box<dyn Send> = match &state.diff {
        Some(DiffSource::Folders(folder)) => {
            folder.start(syntax, syntax_id, publish_to(&state))?;
            let watcher = watcher::watch_folder_diff(Arc::clone(&state))?;
            // Edits made between the first scan and the watch would otherwise wait for the next one
            folder.request(Job::Rescan);
            Box::new(watcher)
        }
        _ => Box::new(watcher::watch_diff(tx, Arc::clone(&state))?),
    };

    Ok((state, watcher))
}

/// Publishes a folder diff's pages to every client. It runs on the render
/// worker's thread, outside the runtime, so it may wait for the lock.
fn publish_to(state: &Arc<AppState>) -> impl Fn(String) + Send + 'static {
    // Weak, as the state owns the worker's folder diff
    let state = Arc::downgrade(state);
    move |html: String| {
        let Some(state) = state.upgrade() else {
            return;
        };
        *state.current_html.blocking_write() = html.clone();
        let _ = state.tx.send(ContentUpdate {
            relpath: String::new(),
            rendered_html: html,
            source_html: String::new(),
            file_stats: String::new(),
            rev: String::new(),
        });
    }
}

async fn shutdown_signal(state: Arc<AppState>) {
    let auto_shutdown = async {
        if state.keep_alive {
            std::future::pending::<()>().await;
        }
        auto_shutdown_loop(state).await;
    };

    tokio::select! {
        () = stop_requested() => eprintln!("\nbirta: shutting down..."),
        () = auto_shutdown => {},
    }
}

/// Ctrl-C, or SIGTERM from a supervisor or wrapper script.
async fn stop_requested() {
    let ctrl_c = async {
        tokio::signal::ctrl_c()
            .await
            .expect("failed to listen for ctrl-c");
    };

    #[cfg(unix)]
    let terminate = async {
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("failed to listen for SIGTERM")
            .recv()
            .await;
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        () = ctrl_c => {},
        () = terminate => {},
    }
}

async fn auto_shutdown_loop(state: Arc<AppState>) {
    loop {
        state.all_disconnected.notified().await;

        if state.connections.load(Ordering::Relaxed) > 0 {
            continue;
        }

        tokio::time::sleep(SHUTDOWN_GRACE_PERIOD).await;

        if state.connections.load(Ordering::Relaxed) == 0
            && now_secs().saturating_sub(state.last_request.load(Ordering::Relaxed))
                >= SHUTDOWN_GRACE_PERIOD.as_secs()
        {
            eprintln!("birta: all tabs closed, shutting down...");
            return;
        }
    }
}

pub(crate) fn router(state: Arc<AppState>) -> Router {
    let mut router = Router::new()
        .route("/ws", get(ws_handler))
        .route("/scroll/{line}", post(scroll_handler))
        .route(
            "/api/annotations/{*path}",
            get(crate::annotate::list)
                .post(crate::annotate::add)
                .delete(crate::annotate::remove),
        )
        .route(
            "/api/source/{*path}",
            get(crate::edit::source).put(crate::edit::save),
        )
        // Guards only the routes above; add routes a foreign page could abuse there
        .route_layer(middleware::from_fn(reject_cross_origin))
        .route("/", get(index_handler))
        .route("/health", get(|| async { "ok" }))
        .route("/favicon.png", get(favicon_handler))
        .route("/favicon.ico", get(favicon_handler))
        .route(crate::edit::editor_path(), get(crate::edit::editor_script));
    // A diff page links to no files, and a /dev/null side must not expose /dev
    if state.diff.is_none() {
        router = router
            .route("/view/{*path}", get(view_handler))
            .route("/render/{*path}", get(render_handler))
            .route("/local/{*path}", get(local_file_handler));
    }
    router
        .layer(middleware::from_fn_with_state(
            state.clone(),
            reject_foreign_host,
        ))
        .layer(middleware::map_response(harden_response))
        .with_state(state)
}

/// Refuses requests addressed to a host name birta wasn't reached by. A page on
/// a name that resolves to 127.0.0.1 (DNS rebinding) is same-origin with that
/// name, so the Origin check can't catch it; its Host header still names it.
async fn reject_foreign_host(
    State(state): State<Arc<AppState>>,
    request: Request,
    next: Next,
) -> Response {
    // A Host header that can't be read is refused; only non-browser clients omit one
    let host = request
        .headers()
        .get(header::HOST)
        .map(|h| h.to_str().unwrap_or(""));
    if host.is_none_or(|host| host_allowed(host, &state.allowed_hosts)) {
        return next.run(request).await;
    }
    let host = host.unwrap_or_default();
    // Once only: a hostile page could otherwise flood the log
    static LOGGED: AtomicBool = AtomicBool::new(false);
    if !LOGGED.swap(true, Ordering::Relaxed) {
        eprintln!("birta: refused a request for Host {host:?}; allow it with --allow-host");
    }
    let hint = match host_name(host) {
        Some(name) => format!(
            "birta doesn't answer to the host name {name:?}. If you reached it through a proxy, start birta with --allow-host {name}\n"
        ),
        None => "birta doesn't answer to this Host header\n".to_string(),
    };
    (StatusCode::FORBIDDEN, hint).into_response()
}

/// The name in a Host header, lowercased and without port or trailing dot;
/// `None` when it isn't a well-formed host.
pub(crate) fn host_name(host: &str) -> Option<String> {
    let name = if let Some(rest) = host.strip_prefix('[') {
        let (ip, after) = rest.split_once(']')?;
        let port_ok = after.is_empty()
            || after
                .strip_prefix(':')
                .is_some_and(|port| !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()));
        if !port_ok || ip.parse::<std::net::Ipv6Addr>().is_err() {
            return None;
        }
        return Some(ip.to_ascii_lowercase());
    } else {
        match host.rsplit_once(':') {
            Some((name, port)) if !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) => {
                name
            }
            Some(_) => return None,
            None => host,
        }
    };
    let name = name.strip_suffix('.').unwrap_or(name).to_ascii_lowercase();
    let well_formed = !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-._".contains(&b));
    well_formed.then_some(name)
}

/// Whether `host` (a Host header, port included) is one birta answers to: an IP
/// address, `localhost`, a Tailscale name (`*.ts.net`), or one of `allowed`,
/// where an entry starting with `.` also allows every name below it.
///
/// Rebinding needs a name the attacker's DNS controls; an IP address isn't one,
/// browsers resolve `.localhost` to loopback themselves, and Tailscale alone
/// publishes `.ts.net` names, pointing them at its own addresses.
fn host_allowed(host: &str, allowed: &[String]) -> bool {
    let Some(name) = host_name(host) else {
        return false;
    };
    name.parse::<std::net::IpAddr>().is_ok()
        || name == "localhost"
        || name.ends_with(".localhost")
        || name.ends_with(".ts.net")
        || allowed.iter().any(|entry| match entry.strip_prefix('.') {
            Some(parent) => name == parent || name.ends_with(entry.as_str()),
            None => name == *entry,
        })
}

/// An `--allow-host` value as [`host_allowed`] compares it: lowercased, with
/// any scheme, port, path and trailing dot dropped, and `*.example.org` as
/// `.example.org`.
pub fn parse_allowed_host(value: &str) -> Result<String, String> {
    let value = value.trim();
    let value = value.split_once("://").map_or(value, |(_, rest)| rest);
    let value = value.split('/').next().unwrap_or_default();
    let (suffix, rest) = match value.strip_prefix("*.").or_else(|| value.strip_prefix('.')) {
        Some(rest) => (true, rest),
        None => (false, value),
    };
    let name = host_name(rest).ok_or_else(|| format!("not a host name: {value:?}"))?;
    // A suffix as short as `.com` would let a whole TLD rebind
    if suffix && !name.contains('.') {
        return Err(format!(
            "a suffix needs at least two labels, as .example.org: {value:?}"
        ));
    }
    Ok(if suffix { format!(".{name}") } else { name })
}

/// Refuses requests a browser sent from another site's page. Browsers always
/// send `Origin` on websocket upgrades and POSTs; other clients may omit it.
async fn reject_cross_origin(request: Request, next: Next) -> Response {
    if same_origin(request.headers()) {
        return next.run(request).await;
    }
    // Once only: a hostile page could otherwise flood the log
    static LOGGED: AtomicBool = AtomicBool::new(false);
    if !LOGGED.swap(true, Ordering::Relaxed) {
        let value = |name| request.headers().get(name).and_then(|v| v.to_str().ok());
        eprintln!(
            "birta: refused {} from Origin {:?} for Host {:?}; a proxy must pass Host through",
            request.uri().path(),
            value(header::ORIGIN),
            value(header::HOST),
        );
    }
    StatusCode::FORBIDDEN.into_response()
}

/// Whether `Origin`, when present, names the host the request was sent to.
/// Comparing with `Host` rather than a fixed list keeps proxies such as
/// Tailscale Serve working, as they pass the public host through.
fn same_origin(headers: &HeaderMap) -> bool {
    let Some(origin) = headers.get(header::ORIGIN) else {
        return true;
    };
    let origin_host = origin
        .to_str()
        .ok()
        .and_then(|o| o.split_once("://"))
        .map(|(_, authority)| authority);
    let host = headers.get(header::HOST).and_then(|h| h.to_str().ok());
    match (origin_host, host) {
        (Some(origin_host), Some(host)) => origin_host.eq_ignore_ascii_case(host),
        _ => false,
    }
}

async fn favicon_handler() -> Response {
    ([(header::CONTENT_TYPE, "image/png")], FAVICON).into_response()
}

async fn index_handler(State(state): State<Arc<AppState>>) -> Response {
    if let Some(relpath) = &state.initial_relpath {
        return Redirect::temporary(&format!("/view/{relpath}")).into_response();
    }

    // stdin mode — render inline
    let registry = state.registry.read().await;
    let theme = registry.active();
    let theme_names: Vec<&str> = registry.theme_names();
    let content_html = state.current_html.read().await;
    let source_html = state.current_source_html.read().await;
    let file_stats = state.current_file_stats.read().await;
    let nonce = safety::nonce();
    let page = template::render_page(&template::PageOptions {
        filename: &state.filename,
        file_stats: &file_stats,
        content_html: &content_html,
        source_html: Some(&source_html),
        custom_css: state.custom_css.as_deref(),
        font_css: state.font_css.as_deref(),
        show_header: state.show_header,
        reading_mode: state.reading_mode,
        raw_mode: state.raw_mode,
        theme,
        theme_names: &theme_names,
        variant_explicit: state.variant_explicit,
        static_mode: false,
        read_only: state.read_only,
        annotate: false,
        edit: false,
        editor_vim: false,
        keybindings_json: &state.keybindings_json,
        current_path: None,
        rev: "",
        diff: state.diff.as_ref().map(DiffSource::page_kind),
        text: false,
        raw_url: None,
        nonce: &nonce,
    });
    page_response(page, &nonce)
}

async fn scroll_handler(Path(line): Path<u32>, State(state): State<Arc<AppState>>) -> StatusCode {
    let _ = state.scroll_tx.send(line);
    StatusCode::NO_CONTENT
}

/// Canonicalize a relative path and verify it stays within `base_dir`.
pub(crate) async fn resolve_safe_path(
    state: &AppState,
    relative: &str,
) -> Result<PathBuf, StatusCode> {
    let base_dir = &state.base_dir;
    let joined = base_dir.join(relative);
    let canonical = tokio::fs::canonicalize(&joined)
        .await
        .map_err(|_| StatusCode::NOT_FOUND)?;
    // 404 rather than 403, so a refusal doesn't confirm the file exists
    if is_refused(state, relative, &canonical) {
        return Err(StatusCode::NOT_FOUND);
    }
    Ok(canonical)
}

/// Whether `canonical`, reached by asking for `relative`, lies outside the served
/// folder or is a path birta refuses there.
fn is_refused(state: &AppState, relative: &str, canonical: &StdPath) -> bool {
    let Ok(inside) = canonical.strip_prefix(&state.base_dir) else {
        return true;
    };
    // The file named on the command line was asked for, even when hidden
    let allow_hidden = state.allow_hidden || state.source_file.as_deref() == Some(canonical);
    // Above the served folder only secrets count: `.context/` may hold it, `.git/` may not
    safety::is_refused(canonical, true)
        || safety::is_refused(StdPath::new(relative), allow_hidden)
        || safety::is_refused(inside, allow_hidden)
        || in_annotation_store(state, canonical)
}

/// Whether `canonical` lies in an annotation store, which only the annotation routes may
/// read, with their own check of who asks. The default store counts in every mode, as an
/// earlier run may have filled it.
fn in_annotation_store(state: &AppState, canonical: &StdPath) -> bool {
    let default = crate::annotations::default_dir().ok();
    let ours = state
        .annotations
        .as_ref()
        .map(|store| store.dir().to_path_buf());
    [default, ours]
        .into_iter()
        .flatten()
        .filter_map(|dir| dir.canonicalize().ok())
        .any(|dir| canonical.starts_with(dir))
}

/// One of birta's own pages, whose scripts carry `nonce`.
fn page_response(page: String, nonce: &str) -> Response {
    let mut response = Html(page).into_response();
    // frame-ancestors only works as a header; it stops other sites framing a page to click its checkboxes
    let csp = format!("{}; frame-ancestors 'none'", safety::page_csp(nonce));
    if let Ok(csp) = header::HeaderValue::from_str(&csp) {
        response
            .headers_mut()
            .insert(header::CONTENT_SECURITY_POLICY, csp);
    }
    response
}

/// Every response is taken as the type it declares, and anything that is not
/// one of birta's pages is sandboxed, so no served file can run script.
async fn harden_response(mut response: Response) -> Response {
    let headers = response.headers_mut();
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        header::HeaderValue::from_static("nosniff"),
    );
    if !headers.contains_key(header::CONTENT_SECURITY_POLICY) {
        headers.insert(
            header::CONTENT_SECURITY_POLICY,
            header::HeaderValue::from_static(safety::SANDBOX_CSP),
        );
    }
    response
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// Read and render a served file off the async runtime, as highlighting a
/// large file takes a while.
async fn load_file(
    state: &AppState,
    canonical: PathBuf,
    relpath: &str,
    parts: render::Parts,
) -> Result<Loaded, StatusCode> {
    let syntax_theme = {
        let reg = state.registry.read().await;
        reg.active().active_data().syntax.clone()
    };
    let features = state.features;
    let relpath = PathBuf::from(relpath);
    tokio::task::spawn_blocking(move || {
        render::load(
            &canonical,
            &relpath,
            Style::new(syntax_theme.as_ref(), features),
            parts,
        )
    })
    .await
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
    .map_err(|_| StatusCode::NOT_FOUND)
}

/// Where a file that can't be shown as a page is fetched as it is.
fn download_url(relpath: &str) -> String {
    let mut url = String::from("/local/");
    for (i, segment) in relpath.split('/').enumerate() {
        if i > 0 {
            url.push('/');
        }
        for byte in segment.bytes() {
            if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) {
                url.push(byte as char);
            } else {
                url.push_str(&format!("%{byte:02X}"));
            }
        }
    }
    url
}

/// Serve a file from the served folder as a page: markdown rendered, other
/// text as code. Binary and oversized files redirect to their download.
async fn view_handler(
    Path(path): Path<String>,
    State(state): State<Arc<AppState>>,
    request: axum::extract::Request,
) -> Response {
    state.last_request.store(now_secs(), Ordering::Relaxed);
    // Asked as the annotation routes will ask, so a viewer they'd refuse gets no controls
    let annotate = crate::annotate::offered(&state, crate::loopback::local_client(&request));

    let canonical = match resolve_safe_path(&state, &path).await {
        Ok(p) => p,
        Err(status) => return status.into_response(),
    };
    let file = match load_file(&state, canonical.clone(), &path, render::Parts::Both).await {
        Ok(Loaded::Page(file)) => file,
        Ok(Loaded::Download) => return Redirect::temporary(&download_url(&path)).into_response(),
        Err(status) => return status.into_response(),
    };

    let filename = canonical
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "untitled".to_string());

    let registry = state.registry.read().await;
    let theme = registry.active();
    let theme_names: Vec<&str> = registry.theme_names();
    let nonce = safety::nonce();
    let page = template::render_page(&template::PageOptions {
        filename: &filename,
        file_stats: &file.stats,
        content_html: &file.html,
        source_html: Some(&file.source),
        custom_css: state.custom_css.as_deref(),
        font_css: state.font_css.as_deref(),
        show_header: state.show_header,
        reading_mode: state.reading_mode,
        raw_mode: state.raw_mode,
        theme,
        theme_names: &theme_names,
        variant_explicit: state.variant_explicit,
        static_mode: false,
        read_only: state.read_only,
        annotate: annotate && !file.text,
        edit: crate::edit::edits_on(&state) && !file.text,
        editor_vim: state.editor_vim,
        keybindings_json: &state.keybindings_json,
        current_path: Some(&path),
        rev: &file.rev,
        diff: None,
        text: file.text,
        raw_url: file.text.then(|| download_url(&path)).as_deref(),
        nonce: &nonce,
    });
    page_response(page, &nonce)
}

/// Return just the rendered HTML fragment for a file (no page chrome).
/// Used by the client to re-render content after theme changes.
/// Accepts `?mode=source` to return highlighted source instead of rendered
/// HTML; a text file has no rendered HTML, so its fragment is empty.
async fn render_handler(
    Path(path): Path<String>,
    axum::extract::Query(params): axum::extract::Query<std::collections::HashMap<String, String>>,
    State(state): State<Arc<AppState>>,
) -> Response {
    let canonical = match resolve_safe_path(&state, &path).await {
        Ok(p) => p,
        Err(status) => return status.into_response(),
    };
    let source = params.get("mode").map(|m| m.as_str()) == Some("source");
    let parts = if source {
        render::Parts::Source
    } else {
        render::Parts::Html
    };
    let file = match load_file(&state, canonical, &path, parts).await {
        Ok(Loaded::Page(file)) => file,
        Ok(Loaded::Download) => return StatusCode::NOT_FOUND.into_response(),
        Err(status) => return status.into_response(),
    };
    let mut response = Html(if source { file.source } else { file.html }).into_response();
    // The page names this revision when it toggles a checkbox in what it just fetched
    if let Ok(rev) = header::HeaderValue::from_str(&file.rev) {
        response.headers_mut().insert(REV_HEADER, rev);
    }
    response
}

/// Handle incoming WebSocket JSON messages from the browser, answering with
/// a message for that tab alone when there is one.
async fn handle_ws_message(text: &str, state: &AppState, toggles: &mut Toggles) -> Option<String> {
    let msg: serde_json::Value = match serde_json::from_str(text) {
        Ok(v) => v,
        Err(_) => return None,
    };

    match msg.get("type").and_then(|t| t.as_str()) {
        Some("checkbox") => {
            let line = msg.get("line").and_then(|l| l.as_u64()).unwrap_or(0) as usize;
            let checked = msg
                .get("checked")
                .and_then(|c| c.as_bool())
                .unwrap_or(false);
            let relpath = msg.get("path").and_then(|p| p.as_str()).unwrap_or("");
            let rev = msg.get("rev").and_then(|r| r.as_str()).unwrap_or("");
            return handle_checkbox(state, toggles, line, checked, relpath, rev).await;
        }
        Some("theme_change") => {
            if let Some(theme_name) = msg.get("theme").and_then(|t| t.as_str()) {
                handle_theme_change(state, theme_name).await;
            }
        }
        Some("variant_change") => {
            if let Some(variant_str) = msg.get("variant").and_then(|v| v.as_str())
                && let Some(variant) = Variant::parse(variant_str)
            {
                handle_variant_change(state, variant).await;
            }
        }
        _ => {}
    }
    None
}

/// The revisions one tab's own toggles moved a file through. A toggle changes
/// one byte and no line, so a page showing any of them still points at the
/// right lines, and a click sent before the last answer arrived can land.
#[derive(Default)]
pub(crate) struct Toggles {
    path: PathBuf,
    seen: std::collections::HashSet<String>,
    latest: String,
}

impl Toggles {
    /// Bounds the revisions kept for a tab that toggles for a long time.
    const LIMIT: usize = 256;

    /// The revision to write against for a page that showed `rev`.
    fn base(&self, path: &StdPath, rev: &str) -> String {
        if self.path == path && self.seen.contains(rev) {
            self.latest.clone()
        } else {
            rev.to_string()
        }
    }

    /// Records a write from `base`, which the page showed as `rev`, to `new`.
    fn wrote(&mut self, path: &StdPath, rev: &str, base: &str, new: String) {
        let chained = self.path == path && self.seen.contains(rev);
        if !chained || self.seen.len() >= Self::LIMIT {
            self.path = path.to_path_buf();
            self.seen.clear();
        }
        self.seen
            .extend([rev.to_string(), base.to_string(), new.clone()]);
        self.latest = new;
    }
}

/// Sets the task on `line` of `path` when the disk holds `base`, off the runtime.
async fn toggle_on_disk(
    state: &AppState,
    path: &StdPath,
    base: &str,
    line: usize,
    checked: bool,
) -> Result<crate::write::Written, WriteError> {
    let (root, path, base) = (state.base_dir.clone(), path.to_path_buf(), base.to_string());
    tokio::task::spawn_blocking(move || {
        write_source(&root, &path, &base, |text| toggle_task(text, line, checked))
    })
    .await
    .unwrap_or_else(|e| Err(WriteError::Io(std::io::Error::other(e))))
}

/// Toggles a checkbox, then answers the tab with the file as it now is: the
/// new revision after a write, or what changed under a stale page.
async fn handle_checkbox(
    state: &AppState,
    toggles: &mut Toggles,
    line: usize,
    checked: bool,
    relpath: &str,
    rev: &str,
) -> Option<String> {
    let path = match checkbox_target(state, relpath) {
        Ok(path) => path,
        Err(e) => {
            eprintln!("birta: checkbox toggle failed: {e}");
            return None;
        }
    };
    if rev.is_empty() {
        eprintln!("birta: checkbox not toggled: the page named no revision");
    } else {
        let mut base = toggles.base(&path, rev);
        let mut written = toggle_on_disk(state, &path, &base, line, checked).await;
        // The file came back to the very bytes the page shows, so the page's own revision holds
        if let Err(WriteError::Changed { rev: now, .. }) = &written
            && base != rev
            && now == rev
        {
            base = rev.to_string();
            written = toggle_on_disk(state, &path, &base, line, checked).await;
        }
        match written {
            Ok(written) if !written.unchanged => toggles.wrote(&path, rev, &base, written.rev),
            Ok(_) => {}
            Err(e) => {
                *toggles = Toggles::default();
                eprintln!("birta: checkbox not toggled: {e}");
            }
        }
    }
    let relpath = match relpath {
        "" => state.initial_relpath.clone().unwrap_or_default(),
        relpath => relpath.to_string(),
    };
    let Ok(Loaded::Page(page)) = load_file(state, path, &relpath, render::Parts::Both).await else {
        return None;
    };
    let msg = serde_json::json!({
        "type": "content",
        "html": page.html,
        "source": page.source,
        "file_stats": page.stats,
        "path": relpath,
        "rev": page.rev,
    });
    Some(msg.to_string())
}

/// Re-render and broadcast a theme update to all clients.
async fn broadcast_theme_update(state: &AppState) {
    let registry = state.registry.read().await;
    let theme = registry.active();
    let active = theme.active_data();

    // Re-render markdown with new syntax theme
    let folder = match &state.diff {
        Some(DiffSource::Folders(folder)) => Some(folder),
        _ => None,
    };
    let (html, source, rev) = if let Some(folder) = folder {
        // The worker re-renders off the runtime and publishes the result as content
        (folder.page(), String::new(), String::new())
    } else if let Some(diff) = &state.diff {
        match diff.render(active.syntax.as_ref()) {
            Ok(html) => (html, String::new(), String::new()),
            Err(e) => {
                eprintln!("birta: {e:#}");
                return;
            }
        }
    } else if let Some(source_file) = &state.source_file {
        let relpath = state.initial_relpath.clone().unwrap_or_default();
        let (source_file, syntax, features) =
            (source_file.clone(), active.syntax.clone(), state.features);
        let loaded = tokio::task::spawn_blocking(move || {
            let style = Style::new(syntax.as_ref(), features);
            render::load(
                &source_file,
                StdPath::new(&relpath),
                style,
                render::Parts::Both,
            )
        })
        .await
        .unwrap_or_else(|e| Err(std::io::Error::other(e)));
        match loaded {
            Ok(Loaded::Page(page)) => (page.html, page.source, page.rev),
            Ok(Loaded::Download) => {
                eprintln!("birta: the file can no longer be shown; keeping the last version");
                return;
            }
            Err(e) => {
                eprintln!("birta: failed to re-read file for theme change: {e}");
                return;
            }
        }
    } else {
        // stdin mode — use current HTML since we can't re-render
        let html = state.current_html.read().await.clone();
        let source = state.current_source_html.read().await.clone();
        (html, source, String::new())
    };

    let (css_vars, theme_attr) = if theme.is_github() {
        (String::new(), String::new())
    } else {
        (active.css_vars.clone(), theme.name.clone())
    };

    let has_toggle = theme.has_toggle() && state.enable_toggle;

    let msg = serde_json::json!({
        "type": "theme_update",
        "css_vars": css_vars,
        "html": html,
        "source": source,
        "path": state.initial_relpath.as_deref().unwrap_or(""),
        "rev": rev,
        "theme_name": theme.name,
        "theme_attr": theme_attr,
        "variants": theme.variant_names(),
        "active_variant": theme.active_variant.as_str(),
        "has_toggle": has_toggle,
    });

    // A folder diff's stored page is kept by its worker, which may already be newer
    if let Some(folder) = folder {
        let _ = state.theme_tx.send(msg.to_string());
        folder.request(Job::Theme(active.syntax.clone(), SyntaxId::of(theme)));
        return;
    }

    // Update stored content, holding the page while its revision is written
    let mut stored = state.current_html.write().await;
    *stored = html;
    *state.current_source_html.write().await = source;
    *state.current_rev.write().await = rev;
    drop(stored);

    let _ = state.theme_tx.send(msg.to_string());
}

async fn handle_theme_change(state: &AppState, theme_name: &str) {
    let mut registry = state.registry.write().await;
    if let Err(e) = registry.set_active(theme_name) {
        eprintln!("birta: theme change failed: {e}");
        return;
    }
    drop(registry);
    broadcast_theme_update(state).await;
}

async fn handle_variant_change(state: &AppState, variant: Variant) {
    let mut registry = state.registry.write().await;
    let changed = registry.active().active_variant != variant;
    registry.set_variant(variant);
    drop(registry);
    if changed {
        broadcast_theme_update(state).await;
    }
}

/// The served markdown file a checkbox toggle may write, under every rule
/// that keeps writes to the files birta serves.
fn checkbox_target(state: &AppState, relpath: &str) -> anyhow::Result<PathBuf> {
    if state.read_only {
        anyhow::bail!("serving read-only");
    }
    if state.diff.is_some() {
        anyhow::bail!("a diff has no checkboxes to toggle");
    }
    let path = if !relpath.is_empty() {
        let joined = state.base_dir.join(relpath);
        let canonical = joined
            .canonicalize()
            .map_err(|e| anyhow::anyhow!("invalid path: {e}"))?;
        let markdown = crate::render::is_md_path(relpath)
            && crate::render::is_md_path(&canonical.to_string_lossy());
        if !markdown || is_refused(state, relpath, &canonical) {
            anyhow::bail!("not a file birta serves: {relpath}");
        }
        canonical
    } else {
        let file = state
            .source_file
            .clone()
            .ok_or_else(|| anyhow::anyhow!("no source file (stdin mode)"))?;
        // Served as a page, a text file has no checkboxes to toggle
        if !crate::render::is_md_path(&file.to_string_lossy()) {
            anyhow::bail!("not a markdown file: {}", file.display());
        }
        file
    };
    Ok(path)
}

async fn local_file_handler(
    Path(path): Path<String>,
    State(state): State<Arc<AppState>>,
) -> Response {
    let file_path = match resolve_safe_path(&state, &path).await {
        Ok(p) => p,
        Err(status) => return status.into_response(),
    };

    let content = match tokio::fs::read(&file_path).await {
        Ok(bytes) => bytes,
        Err(_) => return StatusCode::NOT_FOUND.into_response(),
    };

    let extension = file_path
        .extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase());
    let content_type = match extension.as_deref() {
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("svg") => "image/svg+xml",
        Some("webp") => "image/webp",
        Some("ico") => "image/x-icon",
        _ => "application/octet-stream",
    };

    ([(header::CONTENT_TYPE, content_type)], content).into_response()
}

async fn ws_handler(ws: WebSocketUpgrade, State(state): State<Arc<AppState>>) -> impl IntoResponse {
    ws.on_upgrade(|socket| handle_ws(socket, state))
}

async fn handle_ws(mut socket: WebSocket, state: Arc<AppState>) {
    state.connections.fetch_add(1, Ordering::Relaxed);

    // Subscribed before the snapshot is read, so a publish in between is not lost
    let mut rx = state.tx.subscribe();
    let mut theme_rx = state.theme_tx.subscribe();
    let mut scroll_rx = state.scroll_tx.subscribe();
    let mut annotations_rx = state.annotations_tx.subscribe();
    // The text file this tab shows, kept live while the tab is connected
    let mut watching: Option<PathBuf> = None;
    let mut toggles = Toggles::default();

    // Send initial content as JSON
    // Held while the rest is read, so the page and its revision come from one version
    let html = state.current_html.read().await;
    let current = html.clone();
    let current_source = state.current_source_html.read().await.clone();
    let current_file_stats = state.current_file_stats.read().await.clone();
    let current_rev = state.current_rev.read().await.clone();
    drop(html);
    let init_msg = serde_json::json!({
        "type": "content",
        "html": current,
        "source": current_source,
        "file_stats": current_file_stats,
        "path": state.initial_relpath.as_deref().unwrap_or(""),
        "rev": current_rev,
    });
    if socket
        .send(Message::Text(init_msg.to_string().into()))
        .await
        .is_err()
    {
        state.connections.fetch_sub(1, Ordering::Relaxed);
        state.all_disconnected.notify_one();
        return;
    }

    loop {
        tokio::select! {
            // A stale theme page must not land after newer content
            biased;
            result = theme_rx.recv() => {
                match result {
                    Ok(json_str) => {
                        // theme_tx carries ready-to-send JSON (theme_update messages)
                        if socket.send(Message::Text(json_str.into())).await.is_err() {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
            result = rx.recv() => {
                match result {
                    Ok(update) => {
                        let msg = serde_json::json!({
                            "type": "content",
                            "html": update.rendered_html,
                            "source": update.source_html,
                            "file_stats": update.file_stats,
                            "path": update.relpath,
                            "rev": update.rev,
                        });
                        if socket.send(Message::Text(msg.to_string().into())).await.is_err() {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
            result = annotations_rx.recv() => {
                // A lagged receiver still has news: the tab refetches either way
                if !matches!(result, Err(broadcast::error::RecvError::Closed)) {
                    let msg = r#"{"type":"annotations"}"#;
                    if socket.send(Message::Text(msg.into())).await.is_err() {
                        break;
                    }
                }
            }
            result = scroll_rx.recv() => {
                if let Ok(line) = result {
                    let msg = serde_json::json!({"type": "scroll", "line": line});
                    if socket.send(Message::Text(msg.to_string().into())).await.is_err() {
                        break;
                    }
                }
            }
            msg = socket.recv() => {
                match msg {
                    Some(Ok(Message::Text(text))) => {
                        if let Some(path) = watch_request(&text) {
                            let next = text_to_watch(&state, &path).await;
                            unwatch(&state, watching.take());
                            if let Some(path) = &next {
                                *lock(&state.watched_text).entry(path.clone()).or_default() += 1;
                            }
                            watching = next;
                        } else {
                            if let Some(reply) = handle_ws_message(&text, &state, &mut toggles).await
                                && socket.send(Message::Text(reply.into())).await.is_err()
                            {
                                break;
                            }
                        }
                    }
                    Some(Ok(_)) => {}
                    _ => break,
                }
            }
        }
    }

    unwatch(&state, watching);
    state.connections.fetch_sub(1, Ordering::Relaxed);
    state.all_disconnected.notify_one();
}

/// The path in a `{"type":"watch","path":…}` message, sent by a tab showing a text file.
fn watch_request(text: &str) -> Option<String> {
    let msg: serde_json::Value = serde_json::from_str(text).ok()?;
    (msg.get("type")?.as_str()? == "watch").then_some(())?;
    Some(msg.get("path")?.as_str()?.to_string())
}

/// The file behind a watch request, if birta serves it and it isn't markdown,
/// which the watcher follows anyway.
async fn text_to_watch(state: &AppState, relpath: &str) -> Option<PathBuf> {
    let canonical = resolve_safe_path(state, relpath).await.ok()?;
    (!render::is_md_path(&canonical.to_string_lossy())).then_some(canonical)
}

/// Drops one tab's interest in a text file, forgetting the file with its last tab.
fn unwatch(state: &AppState, path: Option<PathBuf>) {
    let Some(path) = path else { return };
    let mut watched = lock(&state.watched_text);
    if let Some(count) = watched.get_mut(&path) {
        *count -= 1;
        if *count == 0 {
            watched.remove(&path);
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use axum::body::Body;
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    use super::*;
    use crate::theme::{self, ThemeVariants, VariantData};

    pub(crate) fn github_theme() -> theme::ResolvedTheme {
        theme::ResolvedTheme {
            name: "github".to_string(),
            variants: ThemeVariants::Both {
                light: Box::new(VariantData {
                    css_vars: String::new(),
                    syntax: None,
                }),
                dark: Box::new(VariantData {
                    css_vars: String::new(),
                    syntax: None,
                }),
            },
            active_variant: Variant::Dark,
        }
    }

    fn test_state() -> Arc<AppState> {
        state_for(PathBuf::from("."), None, false)
    }

    pub(crate) fn state_for(
        base_dir: PathBuf,
        source_file: Option<PathBuf>,
        read_only: bool,
    ) -> Arc<AppState> {
        let theme = github_theme();
        let registry = ThemeRegistry::new(theme);
        let (tx, _rx) = broadcast::channel::<ContentUpdate>(16);
        let (theme_tx, _) = broadcast::channel(16);
        let (scroll_tx, _) = broadcast::channel(16);
        Arc::new(AppState {
            base_dir,
            source_file,
            filename: "test.md".to_string(),
            initial_relpath: None,
            diff: None,
            custom_css: None,
            current_html: RwLock::new("<p>hello</p>".to_string()),
            current_source_html: RwLock::new(String::new()),
            current_file_stats: RwLock::new(String::new()),
            current_rev: RwLock::new(String::new()),
            tx,
            theme_tx,
            scroll_tx,
            connections: AtomicUsize::new(0),
            all_disconnected: Notify::new(),
            registry: RwLock::new(registry),
            enable_toggle: true,
            font_css: None,
            show_header: true,
            reading_mode: false,
            raw_mode: false,
            features: Features::CLI,
            variant_explicit: false,
            keybindings_json: "{}".to_string(),
            last_request: AtomicU64::new(0),
            keep_alive: false,
            read_only,
            allow_hidden: false,
            allowed_hosts: Vec::new(),
            watched_text: Default::default(),
            remote_edits: false,
            editor_vim: false,
            annotations: None,
            remote_annotations: false,
            annotations_tx: broadcast::channel(16).0,
        })
    }

    fn test_router() -> Router {
        let state = test_state();
        router(state)
    }

    #[tokio::test]
    async fn index_returns_200_with_markdown_body() {
        let app = test_router();

        let response = app
            .oneshot(
                axum::http::Request::builder()
                    .uri("/")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), 200);

        let body = response.into_body().collect().await.unwrap().to_bytes();
        let html = crate::template::unscript(std::str::from_utf8(&body).unwrap());
        assert!(
            html.contains("markdown-body"),
            "response should contain markdown-body class"
        );
        assert!(
            html.contains("<p>hello</p>"),
            "response should contain rendered content"
        );
    }

    fn origin_headers(origin: Option<&str>, host: Option<&str>) -> HeaderMap {
        let mut headers = HeaderMap::new();
        if let Some(origin) = origin {
            headers.insert(header::ORIGIN, origin.parse().unwrap());
        }
        if let Some(host) = host {
            headers.insert(header::HOST, host.parse().unwrap());
        }
        headers
    }

    #[test]
    fn same_origin_accepts_matching_hosts() {
        let cases = [
            ("http://127.0.0.1:4200", "127.0.0.1:4200"),
            ("http://localhost:4200", "localhost:4200"),
            (
                "https://urdur.narwhal-halfbeak.ts.net:8445",
                "urdur.narwhal-halfbeak.ts.net:8445",
            ),
            ("https://Host.Example", "host.example"),
        ];
        for (origin, host) in cases {
            assert!(
                same_origin(&origin_headers(Some(origin), Some(host))),
                "{origin} should match {host}"
            );
        }
    }

    #[test]
    fn same_origin_accepts_requests_without_origin() {
        assert!(same_origin(&origin_headers(None, Some("127.0.0.1:4200"))));
        assert!(same_origin(&origin_headers(None, None)));
    }

    #[test]
    fn same_origin_rejects_other_hosts() {
        let cases = [
            ("https://evil.example", Some("127.0.0.1:4200")),
            ("http://127.0.0.1:4201", Some("127.0.0.1:4200")),
            ("http://localhost:4200", Some("127.0.0.1:4200")),
            (
                "https://urdur.narwhal-halfbeak.ts.net",
                Some("urdur.narwhal-halfbeak.ts.net:8445"),
            ),
            ("null", Some("127.0.0.1:4200")),
            ("http://127.0.0.1:4200", None),
        ];
        for (origin, host) in cases {
            assert!(
                !same_origin(&origin_headers(Some(origin), host)),
                "{origin} should not match {host:?}"
            );
        }
    }

    async fn post_scroll(origin: Option<&str>, host: &str) -> StatusCode {
        let mut request = axum::http::Request::builder()
            .method("POST")
            .uri("/scroll/12")
            .header(header::HOST, host);
        if let Some(origin) = origin {
            request = request.header(header::ORIGIN, origin);
        }
        test_router()
            .oneshot(request.body(Body::empty()).unwrap())
            .await
            .unwrap()
            .status()
    }

    #[tokio::test]
    async fn scroll_rejects_cross_origin_post() {
        let status = post_scroll(Some("https://evil.example"), "127.0.0.1:4200").await;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn scroll_accepts_same_origin_and_originless_posts() {
        let ts = "urdur.narwhal-halfbeak.ts.net:8445";
        let cases = [
            (Some("http://localhost:4200"), "localhost:4200"),
            (Some("https://urdur.narwhal-halfbeak.ts.net:8445"), ts),
            (None, "127.0.0.1:4200"),
        ];
        for (origin, host) in cases {
            assert_eq!(post_scroll(origin, host).await, StatusCode::NO_CONTENT);
        }
    }

    fn checklist(read_only: bool) -> (tempfile::TempDir, PathBuf, Arc<AppState>) {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let file = base.join("todo.md");
        std::fs::write(&file, "- [ ] one\n- [ ] two\n").unwrap();
        let state = state_for(base, Some(file.clone()), read_only);
        (dir, file, state)
    }

    /// What a page showing revision `rev` sends to check the box on `line`, and the reply.
    async fn check(
        state: &Arc<AppState>,
        line: usize,
        relpath: &str,
        rev: &str,
    ) -> Option<serde_json::Value> {
        check_in(&mut Toggles::default(), state, line, relpath, rev).await
    }

    /// As [`check`], from a tab that has toggled before.
    async fn check_in(
        tab: &mut Toggles,
        state: &Arc<AppState>,
        line: usize,
        relpath: &str,
        rev: &str,
    ) -> Option<serde_json::Value> {
        let msg = serde_json::json!({
            "type": "checkbox", "line": line, "checked": true, "path": relpath, "rev": rev,
        });
        let reply = handle_ws_message(&msg.to_string(), state, tab).await?;
        Some(serde_json::from_str(&reply).unwrap())
    }

    fn disk_rev(path: &StdPath) -> String {
        crate::write::rev_of(&std::fs::read(path).unwrap())
    }

    #[tokio::test]
    async fn a_toggle_writes_the_line_and_answers_the_new_revision() {
        let (_dir, file, state) = checklist(false);
        let reply = check(&state, 2, "todo.md", &disk_rev(&file)).await.unwrap();
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "- [ ] one\n- [x] two\n"
        );
        assert_eq!(reply["type"], "content");
        assert_eq!(reply["path"], "todo.md");
        assert_eq!(reply["rev"], disk_rev(&file));
    }

    #[tokio::test]
    async fn rapid_toggles_each_land_on_the_revision_the_last_one_answered() {
        let (_dir, file, state) = checklist(false);
        let first = check(&state, 1, "todo.md", &disk_rev(&file)).await.unwrap();
        let rev = first["rev"].as_str().unwrap();
        check(&state, 2, "todo.md", rev).await.unwrap();
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "- [x] one\n- [x] two\n"
        );
    }

    #[tokio::test]
    async fn clicks_sent_before_the_answer_arrives_all_land() {
        let (_dir, file, state) = checklist(false);
        std::fs::write(&file, "- [ ] one\n- [ ] two\n- [ ] three\n").unwrap();
        let shown = disk_rev(&file);
        let mut tab = Toggles::default();
        for line in 1..=3 {
            check_in(&mut tab, &state, line, "todo.md", &shown)
                .await
                .unwrap();
        }
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "- [x] one\n- [x] two\n- [x] three\n"
        );
    }

    #[tokio::test]
    async fn another_tab_and_another_program_still_count_as_stale() {
        let (_dir, file, state) = checklist(false);
        let shown = disk_rev(&file);
        let mut tab = Toggles::default();
        check_in(&mut tab, &state, 1, "todo.md", &shown)
            .await
            .unwrap();
        // Another tab showing the same version never saw this tab's write
        check(&state, 2, "todo.md", &shown).await.unwrap();
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "- [x] one\n- [ ] two\n"
        );
        let now = "- [ ] added\n- [x] one\n- [ ] two\n";
        std::fs::write(&file, now).unwrap();
        check_in(&mut tab, &state, 2, "todo.md", &shown)
            .await
            .unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), now);
    }

    #[tokio::test]
    async fn a_file_back_on_a_revision_the_tab_saw_still_toggles() {
        let (_dir, file, state) = checklist(false);
        let original = std::fs::read_to_string(&file).unwrap();
        let shown = disk_rev(&file);
        let mut tab = Toggles::default();
        check_in(&mut tab, &state, 1, "todo.md", &shown)
            .await
            .unwrap();
        // Another tab or an editor's undo puts the very same bytes back
        std::fs::write(&file, &original).unwrap();
        check_in(&mut tab, &state, 2, "todo.md", &shown)
            .await
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "- [ ] one\n- [x] two\n"
        );
        check_in(&mut tab, &state, 1, "todo.md", &shown)
            .await
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "- [x] one\n- [x] two\n"
        );
    }

    #[tokio::test]
    async fn the_named_file_toggles_only_when_markdown() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let file = base.join("config.yaml");
        std::fs::write(&file, "- [ ] one\n").unwrap();
        let state = state_for(base, Some(file.clone()), false);
        assert!(check(&state, 1, "", &disk_rev(&file)).await.is_none());
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "- [ ] one\n");
    }

    #[tokio::test]
    async fn a_stale_page_is_refused_and_sent_the_file_as_it_is() {
        let (_dir, file, state) = checklist(false);
        let stale = disk_rev(&file);
        let now = "- [ ] added\n- [ ] one\n- [ ] two\n";
        std::fs::write(&file, now).unwrap();
        let reply = check(&state, 2, "todo.md", &stale).await.unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), now);
        assert_eq!(reply["type"], "content");
        assert_eq!(reply["rev"], disk_rev(&file));
        assert!(reply["html"].as_str().unwrap().contains("added"));
    }

    #[tokio::test]
    async fn a_toggle_naming_no_revision_writes_nothing() {
        let (_dir, file, state) = checklist(false);
        let msg = r#"{"type":"checkbox","line":1,"checked":true,"path":"todo.md"}"#;
        let reply = handle_ws_message(msg, &state, &mut Toggles::default()).await;
        assert!(reply.is_some());
        assert_eq!(
            std::fs::read_to_string(file).unwrap(),
            "- [ ] one\n- [ ] two\n"
        );
    }

    #[tokio::test]
    async fn a_toggle_keeps_crlf_line_endings() {
        let (_dir, file, state) = checklist(false);
        std::fs::write(&file, "- [ ] one\r\n- [ ] two\r\n").unwrap();
        check(&state, 2, "todo.md", &disk_rev(&file)).await.unwrap();
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "- [ ] one\r\n- [x] two\r\n"
        );
    }

    #[tokio::test]
    async fn checkboxes_only_toggle_in_files_birta_serves() {
        let (_dir, _file, state) = checklist(false);
        let base = state.base_dir.clone();
        let list = "- [ ] one\n";
        std::fs::create_dir_all(base.join(".hidden")).unwrap();
        std::fs::create_dir_all(base.join(".git")).unwrap();
        for name in [
            ".hidden/x.md",
            ".git/x.md",
            ".env.md",
            "notes.txt",
            "LICENSE",
        ] {
            std::fs::write(base.join(name), list).unwrap();
        }
        // A markdown name that resolves to a file that is not markdown
        std::os::unix::fs::symlink(base.join("notes.txt"), base.join("alias.md")).unwrap();
        for name in [
            ".hidden/x.md",
            ".git/x.md",
            ".env.md",
            "notes.txt",
            "LICENSE",
            "alias.md",
            "../todo.md",
        ] {
            assert!(checkbox_target(&state, name).is_err(), "{name}");
            let rev = crate::write::rev_of(list.as_bytes());
            assert!(check(&state, 1, name, &rev).await.is_none(), "{name}");
        }
        for name in [
            ".hidden/x.md",
            ".git/x.md",
            ".env.md",
            "notes.txt",
            "LICENSE",
        ] {
            assert_eq!(
                std::fs::read_to_string(base.join(name)).unwrap(),
                list,
                "{name}"
            );
        }
    }

    #[tokio::test]
    async fn a_served_folder_inside_a_secret_one_serves_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap().join(".git");
        std::fs::create_dir_all(&base).unwrap();
        std::fs::write(base.join("notes.md"), "# x\n").unwrap();
        std::fs::write(base.join("config"), "[core]\n").unwrap();
        for uri in ["/local/config", "/view/notes.md", "/render/notes.md"] {
            let response = get(test_router_with(base.clone(), true), uri).await;
            assert_eq!(response.status(), StatusCode::NOT_FOUND, "{uri}");
        }
    }

    #[tokio::test]
    async fn a_secret_folder_pair_above_the_served_folder_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap().join(".config");
        std::fs::create_dir_all(base.join("gh")).unwrap();
        std::fs::write(base.join("gh/hosts.yml"), "token: x\n").unwrap();
        let response = get(test_router_with(base, true), "/local/gh/hosts.yml").await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn pages_cannot_be_framed_by_other_sites() {
        let (_dir, base) = served_dir();
        let response = get(test_router_with_base_dir(base), "/view/README.md").await;
        let csp = response.headers()["content-security-policy"]
            .to_str()
            .unwrap();
        assert!(csp.ends_with("; frame-ancestors 'none'"), "{csp}");
    }

    #[tokio::test]
    async fn a_path_outside_the_folder_is_not_found_like_any_refusal() {
        let dir = tempfile::tempdir().unwrap();
        let outer = dir.path().canonicalize().unwrap();
        std::fs::create_dir_all(outer.join("served")).unwrap();
        std::fs::write(outer.join("beside.md"), "# Beside\n").unwrap();
        for uri in ["/local/..%2Fbeside.md", "/view/..%2Fbeside.md"] {
            let response = get(test_router_with_base_dir(outer.join("served")), uri).await;
            assert_eq!(response.status(), StatusCode::NOT_FOUND, "{uri}");
        }
    }

    #[tokio::test]
    async fn read_only_refuses_checkbox_messages() {
        let (_dir, file, state) = checklist(true);
        assert!(
            check(&state, 1, "todo.md", &disk_rev(&file))
                .await
                .is_none()
        );
        assert!(checkbox_target(&state, "").is_err());
        assert_eq!(
            std::fs::read_to_string(file).unwrap(),
            "- [ ] one\n- [ ] two\n"
        );
    }

    #[tokio::test]
    async fn page_sets_read_only_flag() {
        for (read_only, expected) in [
            (true, "var READ_ONLY = true;"),
            (false, "var READ_ONLY = false;"),
        ] {
            let state = state_for(PathBuf::from("."), None, read_only);
            let response = router(state)
                .oneshot(
                    axum::http::Request::builder()
                        .uri("/")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            let body = response.into_body().collect().await.unwrap().to_bytes();
            assert!(String::from_utf8(body.to_vec()).unwrap().contains(expected));
        }
    }

    #[tokio::test]
    async fn health_returns_200() {
        let app = test_router();

        let response = app
            .oneshot(
                axum::http::Request::builder()
                    .uri("/health")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), 200);
    }

    fn test_router_with_base_dir(base_dir: PathBuf) -> Router {
        test_router_with(base_dir, false)
    }

    fn test_router_with(base_dir: PathBuf, allow_hidden: bool) -> Router {
        let theme = github_theme();
        let registry = ThemeRegistry::new(theme);
        let (tx, _rx) = broadcast::channel::<ContentUpdate>(16);
        let (theme_tx, _) = broadcast::channel(16);
        let (scroll_tx, _) = broadcast::channel(16);
        let state = Arc::new(AppState {
            base_dir,
            source_file: None,
            filename: "test.md".to_string(),
            initial_relpath: None,
            diff: None,
            custom_css: None,
            current_html: RwLock::new("<p>hello</p>".to_string()),
            current_source_html: RwLock::new(String::new()),
            current_file_stats: RwLock::new(String::new()),
            current_rev: RwLock::new(String::new()),
            tx,
            theme_tx,
            scroll_tx,
            connections: AtomicUsize::new(0),
            all_disconnected: Notify::new(),
            registry: RwLock::new(registry),
            enable_toggle: true,
            font_css: None,
            show_header: true,
            reading_mode: false,
            raw_mode: false,
            features: Features::CLI,
            variant_explicit: false,
            keybindings_json: "{}".to_string(),
            last_request: AtomicU64::new(0),
            keep_alive: false,
            read_only: false,
            allow_hidden,
            allowed_hosts: Vec::new(),
            watched_text: Default::default(),
            remote_edits: false,
            editor_vim: false,
            annotations: None,
            remote_annotations: false,
            annotations_tx: broadcast::channel(16).0,
        });
        router(state)
    }

    #[tokio::test]
    async fn local_file_serves_image() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("photo.png"), b"\x89PNG\r\n\x1a\nfake").unwrap();

        let app = test_router_with_base_dir(dir.path().canonicalize().unwrap());

        let response = app
            .oneshot(
                axum::http::Request::builder()
                    .uri("/local/photo.png")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), 200);
        assert_eq!(response.headers()["content-type"], "image/png");
    }

    #[tokio::test]
    async fn local_file_rejects_path_traversal() {
        let dir = tempfile::tempdir().unwrap();
        let app = test_router_with_base_dir(dir.path().canonicalize().unwrap());

        let response = app
            .oneshot(
                axum::http::Request::builder()
                    .uri("/local/../../../etc/passwd")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        // canonicalize fails for nonexistent traversal paths → 404
        let status = response.status().as_u16();
        assert!(
            status == 403 || status == 404,
            "path traversal should be blocked, got {status}"
        );
    }

    #[tokio::test]
    async fn local_file_returns_404_for_missing() {
        let dir = tempfile::tempdir().unwrap();
        let app = test_router_with_base_dir(dir.path().canonicalize().unwrap());

        let response = app
            .oneshot(
                axum::http::Request::builder()
                    .uri("/local/nonexistent.png")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), 404);
    }

    #[tokio::test]
    async fn view_handler_renders_md() {
        let dir = tempfile::tempdir().unwrap();
        let dir_path = dir.path().canonicalize().unwrap();
        std::fs::write(dir_path.join("test.md"), "# Hello").unwrap();

        let app = test_router_with_base_dir(dir_path);

        let response = app
            .oneshot(
                axum::http::Request::builder()
                    .uri("/view/test.md")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), 200);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let html = String::from_utf8(body.to_vec()).unwrap();
        assert!(html.contains("Hello"), "should contain rendered content");
    }

    #[tokio::test]
    async fn binary_files_redirect_to_their_download() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        std::fs::write(base.join("photo.png"), b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR").unwrap();
        std::fs::write(base.join("a b+ü.zip"), b"PK\x03\x04\0\0").unwrap();
        for (uri, location) in [
            ("/view/photo.png", "/local/photo.png"),
            ("/view/a%20b+%C3%BC.zip", "/local/a%20b%2B%C3%BC.zip"),
        ] {
            let response = get(test_router_with_base_dir(base.clone()), uri).await;
            assert_eq!(response.status(), StatusCode::TEMPORARY_REDIRECT, "{uri}");
            assert_eq!(response.headers()["location"], location);
        }
    }

    #[tokio::test]
    async fn view_handler_returns_404_for_missing() {
        let dir = tempfile::tempdir().unwrap();
        let dir_path = dir.path().canonicalize().unwrap();
        let app = test_router_with_base_dir(dir_path);

        let response = app
            .oneshot(
                axum::http::Request::builder()
                    .uri("/view/nonexistent.md")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), 404);
    }

    #[tokio::test]
    async fn index_redirects_when_initial_relpath_set() {
        let theme = github_theme();
        let registry = ThemeRegistry::new(theme);
        let (tx, _rx) = broadcast::channel::<ContentUpdate>(16);
        let (theme_tx, _) = broadcast::channel(16);
        let (scroll_tx, _) = broadcast::channel(16);
        let state = Arc::new(AppState {
            base_dir: PathBuf::from("."),
            source_file: None,
            filename: "test.md".to_string(),
            initial_relpath: Some("test.md".to_string()),
            diff: None,
            custom_css: None,
            current_html: RwLock::new("<p>hello</p>".to_string()),
            current_source_html: RwLock::new(String::new()),
            current_file_stats: RwLock::new(String::new()),
            current_rev: RwLock::new(String::new()),
            tx,
            theme_tx,
            scroll_tx,
            connections: AtomicUsize::new(0),
            all_disconnected: Notify::new(),
            registry: RwLock::new(registry),
            enable_toggle: true,
            font_css: None,
            show_header: true,
            reading_mode: false,
            raw_mode: false,
            features: Features::CLI,
            variant_explicit: false,
            keybindings_json: "{}".to_string(),
            last_request: AtomicU64::new(0),
            keep_alive: false,
            read_only: false,
            allow_hidden: false,
            allowed_hosts: Vec::new(),
            watched_text: Default::default(),
            remote_edits: false,
            editor_vim: false,
            annotations: None,
            remote_annotations: false,
            annotations_tx: broadcast::channel(16).0,
        });
        let app = router(state);

        let response = app
            .oneshot(
                axum::http::Request::builder()
                    .uri("/")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), 307);
        assert_eq!(response.headers()["location"], "/view/test.md");
    }

    #[test]
    fn diff_labels_mark_matching_names() {
        let dir = tempfile::tempdir().unwrap();
        let blob = dir.path().join("blob");
        std::fs::create_dir(&blob).unwrap();
        let (old, new) = (blob.join("notes.md"), dir.path().join("notes.md"));
        std::fs::write(&old, "a\n").unwrap();
        std::fs::write(&new, "b\n").unwrap();
        let spec = |old: &StdPath, new: &StdPath| DiffSpec {
            old: DiffInput::Path(old.to_path_buf()),
            new: DiffInput::Path(new.to_path_buf()),
            identical_note: None,
        };
        let source = FileDiff::open(spec(&old, &new), Layout::Auto).unwrap();
        assert_eq!(source.labels, ["notes.md (old)", "notes.md (new)"]);
        assert_eq!(source.title, "notes.md");

        let null = StdPath::new("/dev/null");
        let source = FileDiff::open(spec(null, &new), Layout::Auto).unwrap();
        assert_eq!(source.labels, ["/dev/null", "notes.md"]);
        assert_eq!(source.title, "/dev/null \u{2194} notes.md");
        assert_eq!(source.files(), [new.canonicalize().unwrap()]);
    }

    #[test]
    fn a_folder_opposite_a_file_is_refused_either_way() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("notes.md");
        std::fs::write(&file, "a\n").unwrap();
        let folder = || DiffInput::Folder {
            root: dir.path().to_path_buf(),
            prune: None,
        };
        let file_input = || DiffInput::Path(file.clone());
        let expected = crate::diff_input::mixed_kinds(
            &dir.path().display().to_string(),
            &file.display().to_string(),
        );
        for (old, new) in [(folder(), file_input()), (file_input(), folder())] {
            let spec = DiffSpec {
                old,
                new,
                identical_note: None,
            };
            let error = DiffSource::open(spec, Layout::Auto).err().unwrap();
            assert_eq!(error.to_string(), expected);
        }
    }

    #[tokio::test]
    async fn an_update_published_before_the_greeting_is_not_lost() {
        use futures_util::StreamExt;
        use tokio_tungstenite::tungstenite::Message as WsMessage;

        let state = test_state();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let app = router(state.clone());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        // Holding the lock parks handle_ws just before it reads the greeting
        let snapshot = state.current_html.write().await;
        let url = format!("ws://127.0.0.1:{port}/ws");
        let client = tokio::spawn(tokio_tungstenite::connect_async(url));
        let subscribed = async {
            while state.tx.receiver_count() == 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        let _ = tokio::time::timeout(Duration::from_secs(2), subscribed).await;
        let _ = state.tx.send(ContentUpdate {
            relpath: String::new(),
            rendered_html: "<p>published</p>".to_string(),
            source_html: String::new(),
            file_stats: String::new(),
            rev: String::new(),
        });
        drop(snapshot);

        let (mut ws, _) = client.await.unwrap().unwrap();
        let mut htmls = Vec::new();
        while htmls.len() < 2 {
            let next = tokio::time::timeout(Duration::from_secs(2), ws.next()).await;
            let Ok(Some(Ok(WsMessage::Text(text)))) = next else {
                break;
            };
            let msg: serde_json::Value = serde_json::from_str(&text).unwrap();
            htmls.push(msg["html"].as_str().unwrap_or_default().to_string());
        }
        assert_eq!(htmls, ["<p>hello</p>", "<p>published</p>"]);
    }

    fn server_options() -> ServerOptions {
        ServerOptions {
            port: 0,
            no_open: true,
            custom_css: None,
            font_css: None,
            theme: github_theme(),
            enable_swap: false,
            enable_toggle: true,
            show_header: true,
            reading_mode: false,
            raw_mode: false,
            features: Features::CLI,
            keybindings_json: "{}".to_string(),
            variant_explicit: false,
            keep_alive: false,
            read_only: false,
            allow_hidden: false,
            allowed_hosts: Vec::new(),
            remote_edits: false,
            editor_vim: false,
            annotations: None,
        }
    }

    /// Fifty markdown files in five nested folders, each one different on the two sides.
    fn nested_tree(root: &std::path::Path, version: &str) {
        let mut dir = root.to_path_buf();
        for depth in 0..5 {
            dir.push(format!("level{depth}"));
            std::fs::create_dir_all(&dir).unwrap();
            for i in 0..10 {
                let text = format!("# Note {depth}.{i}\n\n{version} text\n");
                std::fs::write(dir.join(format!("note{i}.md")), text).unwrap();
            }
        }
    }

    fn read_everything(dir: &std::path::Path) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                read_everything(&path);
            } else {
                std::fs::read(&path).unwrap();
            }
        }
    }

    /// Serves a folder diff of `old` and `new`, with its watcher running, once every card has
    /// rendered and the wakes from that work have run their jobs.
    async fn settled_folder_diff(
        old: &std::path::Path,
        new: &std::path::Path,
    ) -> (Arc<AppState>, Box<dyn Send>, (usize, usize, usize)) {
        let spec = DiffSpec::from_args(&[old.to_path_buf(), new.to_path_buf()]).unwrap();
        let source = DiffSource::open(spec, Layout::Auto).unwrap();
        let (state, watcher) = diff_state(source, server_options()).unwrap();
        let counts = settle(&state).await;
        (state, watcher, counts)
    }

    fn folder(state: &AppState) -> &crate::diff_tree::FolderDiff {
        let Some(DiffSource::Folders(folder)) = &state.diff else {
            panic!("not a folder diff");
        };
        folder
    }

    /// Waits until walks, diffs and jobs stop moving, and returns them.
    async fn settle(state: &AppState) -> (usize, usize, usize) {
        let folder = folder(state);
        let until = std::time::Instant::now() + Duration::from_secs(30);
        let mut last = folder.counts();
        loop {
            tokio::time::sleep(Duration::from_millis(1000)).await;
            let now = folder.counts();
            if now == last && !folder.page().contains("data-pending") {
                return last;
            }
            assert!(
                std::time::Instant::now() < until,
                "never settled: walks, diffs and jobs still at {now:?}"
            );
            last = now;
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn reading_a_folder_diff_walks_and_diffs_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let (old, new) = (dir.path().join("old"), dir.path().join("new"));
        nested_tree(&old, "old");
        nested_tree(&new, "new");
        let (state, _watcher, last) = settled_folder_diff(&old, &new).await;
        assert_eq!(last.1, 50, "one diff per file");

        let mut updates = state.tx.subscribe();
        read_everything(&old);
        read_everything(&new);
        tokio::time::sleep(Duration::from_secs(3)).await;

        let (scans, diffs, _jobs) = folder(&state).counts();
        // inotify reports reads and listings, so the reads above did wake the worker
        #[cfg(target_os = "linux")]
        assert!(_jobs > last.2, "the reads woke nothing");
        assert!(scans - last.0 <= 2, "{} walks", scans - last.0);
        assert_eq!(diffs, last.1, "a read re-rendered a card");
        assert!(updates.try_recv().is_err(), "a read sent an update");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_folder_at_a_revision_is_not_watched_and_reads_wake_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let docs = dir.path().join("docs");
        nested_tree(&docs, "old");
        let git = |args: &[&str]| {
            let status = std::process::Command::new("git")
                .args(["-c", "user.name=t", "-c", "user.email=t@t"])
                .args(["-c", "commit.gpgsign=false"])
                .args(args)
                .current_dir(dir.path())
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?}");
        };
        git(&["init", "-q"]);
        git(&["add", "."]);
        git(&["commit", "-qm", "one"]);
        nested_tree(&docs, "new");
        let old = std::path::PathBuf::from(format!("HEAD:{}", docs.display()));
        let (state, _watcher, last) = settled_folder_diff(&old, &docs).await;
        assert_eq!(last.1, 50, "one diff per file");
        let (roots, links) = folder(&state).watch_paths();
        let roots: Vec<_> = roots.into_iter().map(|(root, _)| root).collect();
        assert_eq!(roots, [docs.canonicalize().unwrap()]);
        assert!(links.is_empty());

        let mut updates = state.tx.subscribe();
        read_everything(&docs);
        tokio::time::sleep(Duration::from_secs(3)).await;
        let (scans, diffs, _) = folder(&state).counts();
        assert!(scans - last.0 <= 2, "{} walks", scans - last.0);
        assert_eq!(diffs, last.1, "a read re-rendered a card");
        assert!(updates.try_recv().is_err(), "a read sent an update");

        std::fs::write(docs.join("level0/note0.md"), "# Edited\n").unwrap();
        let until = std::time::Instant::now() + Duration::from_secs(10);
        while folder(&state).counts().1 == diffs {
            assert!(std::time::Instant::now() < until, "an edit was not seen");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(folder(&state).counts().1, diffs + 1, "one edit, one diff");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_folder_changed_just_before_the_walk_is_walked_again_once() {
        let dir = tempfile::tempdir().unwrap();
        let (old, new) = (dir.path().join("old"), dir.path().join("new"));
        nested_tree(&old, "old");
        nested_tree(&new, "new");
        // Every folder's stamp is too new to trust, so each side gets one more walk once it settles
        std::fs::write(new.join("level0/late.md"), "# Late\n").unwrap();
        let (state, _watcher, (scans, _, _)) = settled_folder_diff(&old, &new).await;
        // Two at open, two for the first job, and at most two once the stamps settle
        assert!(scans <= 6, "{scans} walks");
        assert!(folder(&state).page().contains("level0/late.md"));

        tokio::time::sleep(Duration::from_secs(3)).await;
        assert_eq!(folder(&state).counts().0, scans, "walks went on while idle");
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn a_linked_folder_inside_a_root_is_not_watched() {
        let dir = tempfile::tempdir().unwrap();
        let (old, new, big) = (
            dir.path().join("old"),
            dir.path().join("new"),
            dir.path().join("big"),
        );
        nested_tree(&old, "old");
        nested_tree(&new, "new");
        nested_tree(&big, "big");
        std::os::unix::fs::symlink(&big, new.join("linked")).unwrap();
        let (state, _watcher, last) = settled_folder_diff(&old, &new).await;
        assert!(!folder(&state).page().contains("linked/"));

        std::fs::write(big.join("level0/note0.md"), "# Edited behind the link\n").unwrap();
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert_eq!(
            folder(&state).counts().2,
            last.2,
            "an edit behind the link woke the worker"
        );
    }

    type Ws = tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >;

    /// Serves `state` and connects to its socket, past the greeting.
    async fn connect(state: &Arc<AppState>) -> Ws {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let app = router(Arc::clone(state));
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let url = format!("ws://127.0.0.1:{port}/ws");
        let (mut ws, _) = tokio_tungstenite::connect_async(url).await.unwrap();
        next_page(&mut ws, |_| true).await;
        ws
    }

    /// Waits for a page that passes `done`.
    async fn next_page(ws: &mut Ws, done: impl Fn(&str) -> bool) -> String {
        use futures_util::StreamExt;
        use tokio_tungstenite::tungstenite::Message as WsMessage;

        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        let mut last = String::new();
        loop {
            let Ok(msg) = tokio::time::timeout_at(deadline, ws.next()).await else {
                panic!("no matching page arrived; the last one was: {last}");
            };
            let Some(Ok(WsMessage::Text(text))) = msg else {
                continue;
            };
            let msg: serde_json::Value = serde_json::from_str(&text).unwrap();
            if msg["type"] != "content" {
                continue;
            }
            last = msg["html"].as_str().unwrap_or_default().to_string();
            if done(&last) {
                return last;
            }
        }
    }

    /// Once the jobs settle, so no recheck of a fresh folder stamp is left to walk, edits
    /// `path` in place, which moves no folder stamp: only a watch on its folder sees it.
    async fn edit_reaches_the_page(state: &Arc<AppState>, ws: &mut Ws, path: &std::path::Path) {
        let (scans, ..) = settle(state).await;
        std::fs::write(path, "# Edited\n\nseen by a watch\n").unwrap();
        next_page(ws, |page| page.contains("seen by a watch")).await;
        assert_eq!(folder(state).counts().0, scans, "the edit came with a walk");
    }

    fn two_trees() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let (old, new) = (dir.path().join("old"), dir.path().join("new"));
        nested_tree(&old, "old");
        nested_tree(&new, "new");
        (dir, old, new)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_root_deleted_and_recreated_is_watched_again() {
        let (_dir, old, new) = two_trees();
        let (state, _watcher, _) = settled_folder_diff(&old, &new).await;
        let mut ws = connect(&state).await;

        std::fs::remove_dir_all(&old).unwrap();
        next_page(&mut ws, |page| page.contains("birta-files-banner")).await;
        nested_tree(&old, "back");
        std::fs::write(old.join("returned.md"), "# Returned\n").unwrap();
        next_page(&mut ws, |page| {
            page.contains("returned.md") && !page.contains("birta-files-banner")
        })
        .await;
        edit_reaches_the_page(&state, &mut ws, &old.join("level0/note0.md")).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_root_replaced_in_one_go_is_watched_again() {
        let (_dir, old, new) = two_trees();
        let (state, _watcher, _) = settled_folder_diff(&old, &new).await;
        let mut ws = connect(&state).await;

        // As `rm -rf out && regenerate out`: no job sees the root gone, and ext4 often hands
        // the new folder the old inode
        std::fs::remove_dir_all(&old).unwrap();
        nested_tree(&old, "back");
        std::fs::write(old.join("returned.md"), "# Returned\n").unwrap();
        next_page(&mut ws, |page| page.contains("returned.md")).await;
        edit_reaches_the_page(&state, &mut ws, &old.join("level0/note0.md")).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_root_renamed_away_and_back_is_still_watched() {
        let (dir, old, new) = two_trees();
        let (state, _watcher, _) = settled_folder_diff(&old, &new).await;
        let mut ws = connect(&state).await;

        let aside = dir.path().join("aside");
        std::fs::rename(&old, &aside).unwrap();
        std::fs::rename(&aside, &old).unwrap();
        edit_reaches_the_page(&state, &mut ws, &old.join("level0/note0.md")).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn files_beside_the_roots_wake_nothing() {
        let (dir, old, new) = two_trees();
        let (state, _watcher, last) = settled_folder_diff(&old, &new).await;
        let mut updates = state.tx.subscribe();

        for i in 0..20 {
            let sibling = dir.path().join(format!("sibling{i}.txt"));
            std::fs::write(&sibling, "x").unwrap();
            std::fs::read(&sibling).unwrap();
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(folder(&state).counts(), last, "a sibling woke the worker");
        assert!(updates.try_recv().is_err(), "a sibling sent an update");
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn a_link_added_later_to_a_file_outside_is_watched() {
        let (dir, old, new) = two_trees();
        let outside = dir.path().join("elsewhere");
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(outside.join("late.md"), "# Late\n\nfirst\n").unwrap();
        let (state, _watcher, _) = settled_folder_diff(&old, &new).await;
        let mut ws = connect(&state).await;

        std::os::unix::fs::symlink(outside.join("late.md"), new.join("late.md")).unwrap();
        next_page(&mut ws, |page| {
            page.contains("late.md") && !page.contains("data-pending")
        })
        .await;
        edit_reaches_the_page(&state, &mut ws, &outside.join("late.md")).await;
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn a_link_folder_that_could_not_be_watched_is_tried_again_at_the_next_wake() {
        use std::os::unix::fs::PermissionsExt;

        let (dir, old, new) = two_trees();
        let outside = dir.path().join("elsewhere");
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(outside.join("linked.md"), "# Linked\n\nfirst\n").unwrap();
        std::os::unix::fs::symlink(outside.join("linked.md"), new.join("linked.md")).unwrap();
        // inotify needs read access to a folder; its files stay reachable without it
        let mode = |bits| std::fs::Permissions::from_mode(bits);
        std::fs::set_permissions(&outside, mode(0o300)).unwrap();
        if std::fs::read_dir(&outside).is_ok() {
            // Root ignores permissions, so the watch cannot fail
            std::fs::set_permissions(&outside, mode(0o755)).unwrap();
            return;
        }
        let (state, _watcher, last) = settled_folder_diff(&old, &new).await;
        let mut ws = connect(&state).await;
        // A watch that keeps failing is retried at each job, and must not make one
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert_eq!(
            folder(&state).counts(),
            last,
            "a failing watch woke the worker"
        );
        std::fs::set_permissions(&outside, mode(0o755)).unwrap();

        std::fs::write(new.join("wake.md"), "# Wake\n").unwrap();
        next_page(&mut ws, |page| page.contains("wake.md")).await;
        edit_reaches_the_page(&state, &mut ws, &outside.join("linked.md")).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_root_moved_aside_then_deleted_is_still_watched() {
        let (dir, old, new) = two_trees();
        let (state, _watcher, _) = settled_folder_diff(&old, &new).await;
        let mut ws = connect(&state).await;

        // As `mv out out.bak && regenerate out && rm -rf out.bak`
        let aside = dir.path().join("old.bak");
        std::fs::rename(&old, &aside).unwrap();
        nested_tree(&old, "back");
        std::fs::write(old.join("returned.md"), "# Returned\n").unwrap();
        next_page(&mut ws, |page| page.contains("returned.md")).await;
        settle(&state).await;
        std::fs::remove_dir_all(&aside).unwrap();
        settle(&state).await;
        edit_reaches_the_page(&state, &mut ws, &old.join("level0/note0.md")).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_root_regenerated_then_moved_aside_and_deleted_is_still_watched() {
        let (dir, old, new) = two_trees();
        let (state, _watcher, _) = settled_folder_diff(&old, &new).await;
        let mut ws = connect(&state).await;

        // Deleting a tree leaves notify stale watches under the root's name
        std::fs::remove_dir_all(&old).unwrap();
        next_page(&mut ws, |page| page.contains("birta-files-banner")).await;
        nested_tree(&old, "back");
        std::fs::write(old.join("returned.md"), "# Returned\n").unwrap();
        next_page(&mut ws, |page| {
            page.contains("returned.md") && !page.contains("birta-files-banner")
        })
        .await;
        settle(&state).await;

        let aside = dir.path().join("old.bak");
        std::fs::rename(&old, &aside).unwrap();
        nested_tree(&old, "again");
        std::fs::write(old.join("again.md"), "# Again\n").unwrap();
        next_page(&mut ws, |page| page.contains("again.md")).await;
        settle(&state).await;
        std::fs::remove_dir_all(&aside).unwrap();
        settle(&state).await;
        let mut level = old.clone();
        for depth in 0..5 {
            level.push(format!("level{depth}"));
            edit_reaches_the_page(&state, &mut ws, &level.join(format!("note{depth}.md"))).await;
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_root_renamed_away_and_back_again_and_again_settles() {
        let (dir, old, new) = two_trees();
        let (state, _watcher, _) = settled_folder_diff(&old, &new).await;
        let mut ws = connect(&state).await;

        let aside = dir.path().join("aside");
        for _ in 0..3 {
            std::fs::rename(&old, &aside).unwrap();
            std::fs::rename(&aside, &old).unwrap();
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        // Were re-watching a root to mark it again, the worker would never go idle
        let settled = settle(&state).await;
        tokio::time::sleep(Duration::from_secs(3)).await;
        assert_eq!(folder(&state).counts(), settled, "the worker kept waking");
        edit_reaches_the_page(&state, &mut ws, &old.join("level0/note0.md")).await;
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn a_root_renamed_back_beside_a_linked_file_is_watched_again() {
        let (dir, old, new) = two_trees();
        // The link's folder is the roots' parent, so the root watcher sees the root's name go
        std::fs::write(dir.path().join("shared.md"), "# Shared\n\nfirst\n").unwrap();
        std::os::unix::fs::symlink(dir.path().join("shared.md"), new.join("shared.md")).unwrap();
        let (state, _watcher, _) = settled_folder_diff(&old, &new).await;
        let mut ws = connect(&state).await;

        let aside = dir.path().join("aside");
        std::fs::rename(&old, &aside).unwrap();
        std::fs::rename(&aside, &old).unwrap();
        edit_reaches_the_page(&state, &mut ws, &old.join("level0/note0.md")).await;
    }

    async fn get(app: Router, uri: &str) -> Response {
        app.oneshot(
            axum::http::Request::builder()
                .uri(uri)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap()
    }

    pub(crate) async fn body_text(response: Response) -> String {
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        String::from_utf8_lossy(&bytes).into_owned()
    }

    fn served_dir() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        std::fs::write(base.join("README.md"), "# Hi\n").unwrap();
        std::fs::write(base.join(".env"), "SECRET=1\n").unwrap();
        std::fs::write(base.join("server.pem"), "-----BEGIN-----\n").unwrap();
        std::fs::create_dir_all(base.join(".git")).unwrap();
        std::fs::write(base.join(".git/config"), "[core]\n").unwrap();
        std::fs::write(base.join(".git/notes.md"), "# private\n").unwrap();
        (dir, base)
    }

    #[tokio::test]
    async fn secret_shaped_files_are_not_found_on_every_route() {
        let (_dir, base) = served_dir();
        for uri in [
            "/local/.env",
            "/local/server.pem",
            "/local/.git/config",
            "/local/.GIT/config",
            "/view/.git/notes.md",
            "/render/.git/notes.md",
            "/local/sub/../.env",
        ] {
            let response = get(test_router_with_base_dir(base.clone()), uri).await;
            assert_eq!(response.status(), StatusCode::NOT_FOUND, "{uri}");
        }
    }

    #[tokio::test]
    async fn secrets_stay_refused_with_hidden_paths_allowed() {
        let (_dir, base) = served_dir();
        std::fs::write(base.join(".envrc"), "export X=1\n").unwrap();
        for uri in [
            "/local/.env",
            "/local/.envrc",
            "/local/server.pem",
            "/local/.git/config",
            "/view/.git/notes.md",
        ] {
            let response = get(test_router_with(base.clone(), true), uri).await;
            assert_eq!(response.status(), StatusCode::NOT_FOUND, "{uri}");
        }
    }

    #[tokio::test]
    async fn hidden_paths_are_refused_unless_allowed() {
        let (_dir, base) = served_dir();
        std::fs::create_dir_all(base.join(".github/workflows")).unwrap();
        std::fs::write(base.join(".github/workflows/ci.yml"), "on: push\n").unwrap();
        std::fs::write(base.join(".github/guide.md"), "# Guide\n").unwrap();
        std::fs::write(base.join(".gitignore"), "target\n").unwrap();
        // A visible name that resolves into a hidden folder is judged by its target
        std::os::unix::fs::symlink(base.join(".github/guide.md"), base.join("guide.md")).unwrap();
        for uri in [
            "/local/.github/workflows/ci.yml",
            "/view/.github/guide.md",
            "/render/.github/guide.md",
            "/local/.gitignore",
            "/view/guide.md",
        ] {
            let hidden = get(test_router_with(base.clone(), false), uri).await;
            assert_eq!(hidden.status(), StatusCode::NOT_FOUND, "{uri}");
            let allowed = get(test_router_with(base.clone(), true), uri).await;
            assert_eq!(
                allowed.status(),
                StatusCode::OK,
                "{uri} with --allow-hidden"
            );
        }
    }

    #[tokio::test]
    async fn a_served_folder_inside_a_hidden_one_still_works() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap().join(".context/projects");
        std::fs::create_dir_all(base.join("img")).unwrap();
        std::fs::write(base.join("x.md"), "# Plan\n").unwrap();
        std::fs::write(base.join("img/a.png"), b"\x89PNG").unwrap();
        std::fs::write(base.join(".env"), "SECRET=1\n").unwrap();
        for uri in ["/view/x.md", "/render/x.md", "/local/img/a.png"] {
            let response = get(test_router_with(base.clone(), false), uri).await;
            assert_eq!(response.status(), StatusCode::OK, "{uri}");
        }
        let response = get(test_router_with(base, false), "/local/.env").await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn the_file_named_on_the_command_line_is_served_even_when_hidden() {
        let (_dir, base) = served_dir();
        std::fs::write(base.join(".draft.md"), "# Draft\n").unwrap();
        std::fs::write(base.join(".other.md"), "# Other\n").unwrap();
        std::fs::write(base.join(".env.md"), "# Env\n").unwrap();
        for (file, uri, status) in [
            (".draft.md", "/view/.draft.md", StatusCode::OK),
            (".draft.md", "/view/.other.md", StatusCode::NOT_FOUND),
            (".env.md", "/view/.env.md", StatusCode::NOT_FOUND),
        ] {
            let state = state_for(base.clone(), Some(base.join(file)), false);
            let response = get(router(state), uri).await;
            assert_eq!(response.status(), status, "{file} {uri}");
        }
    }

    #[tokio::test]
    async fn a_link_to_a_secret_is_refused_by_its_target() {
        let (_dir, base) = served_dir();
        std::os::unix::fs::symlink(base.join(".env"), base.join("settings.txt")).unwrap();
        let response = get(test_router_with_base_dir(base), "/local/settings.txt").await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn every_response_is_nosniff() {
        let (_dir, base) = served_dir();
        for uri in [
            "/view/README.md",
            "/render/README.md",
            "/local/README.md",
            "/health",
            "/local/nope",
        ] {
            let response = get(test_router_with_base_dir(base.clone()), uri).await;
            assert_eq!(
                response.headers()["x-content-type-options"],
                "nosniff",
                "{uri}"
            );
        }
    }

    #[tokio::test]
    async fn served_files_and_fragments_are_sandboxed() {
        let (_dir, base) = served_dir();
        std::fs::write(base.join("x.svg"), "<svg><script>alert(1)</script></svg>").unwrap();
        for uri in ["/local/x.svg", "/render/README.md"] {
            let response = get(test_router_with_base_dir(base.clone()), uri).await;
            let csp = response.headers()["content-security-policy"]
                .to_str()
                .unwrap();
            assert!(csp.starts_with("sandbox;"), "{uri}: {csp}");
            assert!(csp.contains("default-src 'none'"), "{uri}: {csp}");
        }
    }

    #[tokio::test]
    async fn pages_only_run_scripts_with_their_nonce() {
        let (_dir, base) = served_dir();
        std::fs::write(
            base.join("evil.md"),
            "<script>alert(1)</script>\n\n<img src=x onerror=alert(1)>\n\n[x](javascript:alert(1))\n",
        )
        .unwrap();
        let response = get(test_router_with_base_dir(base), "/view/evil.md").await;
        let csp = response.headers()["content-security-policy"]
            .to_str()
            .unwrap()
            .to_string();
        let nonce = csp
            .split("'nonce-")
            .nth(1)
            .and_then(|rest| rest.split('\'').next())
            .unwrap()
            .to_string();
        assert!(
            !csp.contains("unsafe-inline")
                && csp
                    .split(';')
                    .next()
                    .is_some_and(|script| !script.contains("https:"))
                && csp.contains("frame-src https:"),
            "{csp}"
        );
        let page = body_text(response).await;
        let meta = csp.trim_end_matches("; frame-ancestors 'none'");
        assert!(
            page.contains(&format!("content=\"{meta}\"")),
            "meta must match the header"
        );
        // Every script birta wrote carries the nonce; the file's own does not
        let page = crate::template::unscript(&page);
        let tagged = page.matches(&format!("<script nonce=\"{nonce}\"")).count();
        assert_eq!(page.matches("<script").count(), tagged);
        assert!(page.contains("&lt;script>alert(1)&lt;/script>"));
    }

    #[tokio::test]
    async fn the_editor_script_is_served_for_good() {
        let path = crate::edit::editor_path();
        let response = get(test_router(), path).await;
        assert_eq!(response.status(), StatusCode::OK);
        let headers = response.headers();
        assert_eq!(headers["content-type"], "text/javascript; charset=utf-8");
        assert_eq!(headers["x-content-type-options"], "nosniff");
        assert!(
            headers["cache-control"]
                .to_str()
                .unwrap()
                .contains("immutable")
        );
        assert!(body_text(response).await.contains("birtaEditor"));

        let page = body_text(get(test_router(), "/").await).await;
        assert!(!page.contains("/assets/editor-"), "stdin takes no edits");
    }

    #[tokio::test]
    async fn each_page_gets_a_fresh_nonce() {
        let (_dir, base) = served_dir();
        let csp = |r: Response| {
            r.headers()["content-security-policy"]
                .to_str()
                .unwrap()
                .to_string()
        };
        let a = csp(get(test_router_with_base_dir(base.clone()), "/view/README.md").await);
        let b = csp(get(test_router_with_base_dir(base), "/view/README.md").await);
        assert_ne!(a, b);
    }

    #[tokio::test]
    async fn a_hostile_path_cannot_leave_its_script_string() {
        let (_dir, base) = served_dir();
        let dir = base.join("a';alert(1);'<").join("script><script>alert(2)<");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("x.md"), "# x\n").unwrap();
        let uri = "/view/a%27%3Balert(1)%3B%27%3C/script%3E%3Cscript%3Ealert(2)%3C/x.md";
        let response = get(test_router_with_base_dir(base), uri).await;
        assert_eq!(response.status(), StatusCode::OK);
        let page = body_text(response).await;
        assert!(
            page.contains(
                &r#"var CURRENT_PATH = "a';alert(1);'LT/script>LTscript>alert(2)LT/x.md";"#
                    .replace("LT", "\\u003c")
            ),
            "{}",
            page.lines()
                .find(|l| l.contains("CURRENT_PATH ="))
                .unwrap_or("")
        );
        assert!(!page.contains("</script><script>alert(2)"));
    }

    /// Every script on a page is birta's own, tagged with the page's nonce.
    fn only_birta_scripts(page: &str) -> bool {
        let nonce = page
            .split("<script nonce=\"")
            .nth(1)
            .and_then(|rest| rest.split('"').next())
            .unwrap_or("none");
        page.matches("<script").count()
            == page.matches(&format!("<script nonce=\"{nonce}\"")).count()
    }

    const HOSTILE: &str = "</code></pre></div><script>alert(1)</script>\n<img src=x onerror=alert(2)>\n<svg onload=alert(3)><script>alert(4)</script></svg>\n<iframe srcdoc=\"<script>alert(5)</script>\"></iframe>\n";

    #[tokio::test]
    async fn hostile_text_files_come_out_escaped() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        for name in [
            "page.html",
            "logo.svg",
            "app.js",
            "notes.txt",
            "LICENSE",
            "data.json",
        ] {
            std::fs::write(base.join(name), HOSTILE).unwrap();
            let response = get(
                test_router_with_base_dir(base.clone()),
                &format!("/view/{name}"),
            )
            .await;
            assert_eq!(response.status(), StatusCode::OK, "{name}");
            let page = body_text(response).await;
            assert!(page.contains("var TEXT_MODE = true;"), "{name}");
            assert!(
                only_birta_scripts(&page),
                "{name}: a script from the file reached the page"
            );
            for raw in [
                "<img src=x",
                "<svg onload",
                "<iframe",
                "</code></pre></div><script>",
            ] {
                assert!(!page.contains(raw), "{name}: {raw} came through unescaped");
            }
            let text: String = page
                .split('<')
                .map(|part| part.split_once('>').map_or(part, |(_, after)| after))
                .collect();
            assert!(
                text.contains("&lt;script&gt;alert(1)"),
                "{name}: the source should still be shown"
            );
            // The fragment the viewer fetches is escaped the same way
            let source = body_text(
                get(
                    test_router_with_base_dir(base.clone()),
                    &format!("/render/{name}?mode=source"),
                )
                .await,
            )
            .await;
            assert!(
                !source.contains("<script") && !source.contains("<img"),
                "{name}: {source}"
            );
        }
    }

    #[tokio::test]
    async fn served_html_and_svg_stay_inert_when_opened_raw() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        for name in ["page.html", "logo.svg"] {
            std::fs::write(base.join(name), HOSTILE).unwrap();
            let response = get(
                test_router_with_base_dir(base.clone()),
                &format!("/local/{name}"),
            )
            .await;
            let csp = response.headers()["content-security-policy"]
                .to_str()
                .unwrap();
            assert!(csp.starts_with("sandbox;"), "{name}: {csp}");
            assert_ne!(response.headers()["content-type"], "text/html", "{name}");
        }
    }

    #[tokio::test]
    async fn nul_bytes_and_bad_utf8_download_instead() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        std::fs::write(base.join("nul.txt"), b"text\0more").unwrap();
        std::fs::write(base.join("latin1.txt"), b"caf\xe9 au lait").unwrap();
        for name in ["nul.txt", "latin1.txt"] {
            let response = get(
                test_router_with_base_dir(base.clone()),
                &format!("/view/{name}"),
            )
            .await;
            assert_eq!(response.status(), StatusCode::TEMPORARY_REDIRECT, "{name}");
        }
        // Bad bytes past the sniffed head show as replacement characters
        let mut late = "ok\n".repeat(4000).into_bytes();
        late.extend_from_slice(b"\xff\xfe<script>alert(1)</script>\n");
        std::fs::write(base.join("late.txt"), &late).unwrap();
        let response = get(test_router_with_base_dir(base), "/view/late.txt").await;
        assert_eq!(response.status(), StatusCode::OK);
        let page = body_text(response).await;
        assert!(page.contains('\u{FFFD}') && only_birta_scripts(&page));
    }

    #[tokio::test]
    async fn a_huge_line_shows_plain_and_an_oversize_file_downloads() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let line = format!("{}<script>alert(1)</script>\n", "x".repeat(100_000));
        std::fs::write(base.join("one-line.js"), &line).unwrap();
        let response = get(test_router_with_base_dir(base.clone()), "/view/one-line.js").await;
        assert_eq!(response.status(), StatusCode::OK);
        let page = body_text(response).await;
        assert!(only_birta_scripts(&page) && page.contains("&lt;script&gt;alert(1)"));

        let big = vec![b'a'; render::TEXT_LIMIT as usize + 1];
        std::fs::write(base.join("big.log"), &big).unwrap();
        let response = get(test_router_with_base_dir(base), "/view/big.log").await;
        assert_eq!(response.status(), StatusCode::TEMPORARY_REDIRECT);
    }

    #[tokio::test]
    async fn too_many_lines_download_and_large_markdown_shows_plain() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        std::fs::write(base.join("lines.txt"), "\n".repeat(render::LINE_LIMIT + 1)).unwrap();
        let response = get(test_router_with_base_dir(base.clone()), "/view/lines.txt").await;
        assert_eq!(response.status(), StatusCode::TEMPORARY_REDIRECT);

        let big =
            "# Big\n\n".to_string() + &"word ".repeat(render::HIGHLIGHT_LIMIT as usize / 5 + 1);
        std::fs::write(base.join("big.md"), big).unwrap();
        let fragment = |base: PathBuf| async move {
            body_text(
                get(
                    test_router_with_base_dir(base),
                    "/render/big.md?mode=source",
                )
                .await,
            )
            .await
        };
        let source = fragment(base).await;
        assert!(
            source.contains("# Big") && !source.contains("<span class"),
            "large markdown should show plain"
        );
    }

    #[tokio::test]
    async fn text_views_stay_inside_the_served_folder() {
        let dir = tempfile::tempdir().unwrap();
        let outer = dir.path().canonicalize().unwrap();
        let base = outer.join("served");
        std::fs::create_dir_all(&base).unwrap();
        std::fs::write(outer.join("outside.txt"), "outside\n").unwrap();
        std::os::unix::fs::symlink(outer.join("outside.txt"), base.join("link.txt")).unwrap();
        for uri in [
            "/view/..%2Foutside.txt",
            "/view/link.txt",
            "/render/link.txt?mode=source",
            "/view/%2Fetc%2Fhosts",
        ] {
            let response = get(test_router_with_base_dir(base.clone()), uri).await;
            assert_eq!(response.status(), StatusCode::NOT_FOUND, "{uri}");
        }
    }

    #[tokio::test]
    async fn a_text_page_has_a_raw_link_and_line_anchors() {
        let (_dir, base) = served_dir();
        std::fs::write(base.join("Cargo.toml"), "[package]\nname = \"x\"\n").unwrap();
        let page = body_text(get(test_router_with_base_dir(base), "/view/Cargo.toml").await).await;
        assert!(page.contains(r#"href="/local/Cargo.toml""#));
        assert!(page.contains(r#"id="L2" data-line="2""#));
        assert!(page.contains("2 lines (2 loc)"));
    }

    #[tokio::test]
    async fn raw_html_in_a_note_cannot_leave_the_article() {
        let (_dir, base) = served_dir();
        std::fs::write(
            base.join("escape.md"),
            "# Escape\n\n</article></main><b>p</b><div style=\"display:none\">\n",
        )
        .unwrap();
        let page = body_text(get(test_router_with_base_dir(base), "/view/escape.md").await).await;
        // Only the template's own end tags reach the parser; the note's arrive as a string
        assert_eq!(page.matches("</article>").count(), 1);
        assert_eq!(page.matches("</main>").count(), 1);
        assert!(!page.contains("<b>p</b>"));
        assert!(crate::template::unscript(&page).contains("</article></main><b>p</b>"));
    }

    #[tokio::test]
    async fn markdown_extensions_match_in_any_case() {
        let (_dir, base) = served_dir();
        std::fs::write(base.join("NOTES.MD"), "# Loud\n").unwrap();
        let page = body_text(get(test_router_with_base_dir(base), "/view/NOTES.MD").await).await;
        let page = crate::template::unscript(&page);
        assert!(page.contains("var TEXT_MODE = false;") && page.contains("<h1"));
    }

    #[test]
    fn hosts_birta_answers_to() {
        let allowed = vec!["notes.example.org".to_string()];
        for host in [
            "127.0.0.1:4200",
            "127.0.0.1",
            "[::1]:4200",
            "localhost:3000",
            "LOCALHOST",
            "birta.localhost:8080",
            "urdur.narwhal-halfbeak.ts.net:8445",
            "urdur.narwhal-halfbeak.ts.net.",
            "100.101.102.103:80",
            "notes.example.org:443",
        ] {
            assert!(host_allowed(host, &allowed), "{host} should be allowed");
        }
        for host in [
            "evil.example.com",
            "evil.example.com:4200",
            "127.0.0.1.nip.io",
            "localhost.evil.com",
            "ts.net.evil.com",
            "evilts.net",
            "[not-an-ip]:80",
            "",
        ] {
            assert!(!host_allowed(host, &allowed), "{host} should be refused");
        }
    }

    #[tokio::test]
    async fn a_rebound_host_is_refused_on_every_route() {
        let (_dir, base) = served_dir();
        for uri in ["/", "/health", "/view/README.md", "/local/README.md", "/ws"] {
            let response = test_router_with_base_dir(base.clone())
                .oneshot(
                    axum::http::Request::builder()
                        .uri(uri)
                        .header(header::HOST, "attacker.example:4200")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::FORBIDDEN, "{uri}");
            assert_eq!(response.headers()["x-content-type-options"], "nosniff");
        }
        let response = test_router_with_base_dir(base)
            .oneshot(
                axum::http::Request::builder()
                    .uri("/view/README.md")
                    .header(header::HOST, "127.0.0.1:4200")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[test]
    fn malformed_hosts_are_refused_and_suffixes_allow_names_below() {
        let allowed = vec![".tail1234.ts.net".to_string(), "box_1".to_string()];
        for host in [
            "[::1]junk",
            "[::1]:",
            "a b",
            "a:b",
            "host:80:80",
            "\u{fffd}",
        ] {
            assert!(!host_allowed(host, &[]), "{host} should be refused");
        }
        let suffix = vec![".example.org".to_string()];
        assert!(host_allowed("notes.example.org:443", &suffix));
        assert!(host_allowed("example.org", &suffix));
        assert!(!host_allowed("badexample.org", &suffix));
        assert!(host_allowed("box_1:8080", &allowed));
    }

    #[test]
    fn allow_host_values_are_normalised() {
        for (value, parsed) in [
            ("Notes.Example.org", "notes.example.org"),
            ("notes.example.org:8443", "notes.example.org"),
            ("https://notes.example.org/", "notes.example.org"),
            ("notes.example.org.", "notes.example.org"),
            ("*.tail1234.ts.net", ".tail1234.ts.net"),
            (".example.org", ".example.org"),
        ] {
            assert_eq!(parse_allowed_host(value).as_deref(), Ok(parsed), "{value}");
        }
        assert!(parse_allowed_host("not a host").is_err());
        assert!(parse_allowed_host(".com").is_err() && parse_allowed_host("*.org").is_err());
    }

    #[tokio::test]
    async fn an_allowed_proxy_name_is_answered_and_others_get_a_hint() {
        let (_dir, base) = served_dir();
        let state = state_for(base, None, false);
        let state = Arc::new(AppState {
            allowed_hosts: vec!["notes.example.org".to_string()],
            ..Arc::into_inner(state).unwrap()
        });
        let request = |host: &'static str| {
            axum::http::Request::builder()
                .uri("/health")
                .header(header::HOST, host)
                .body(Body::empty())
                .unwrap()
        };
        let ok = router(state.clone())
            .oneshot(request("notes.example.org:443"))
            .await
            .unwrap();
        assert_eq!(ok.status(), StatusCode::OK);
        let refused = router(state)
            .oneshot(request("other.example.org"))
            .await
            .unwrap();
        assert_eq!(refused.status(), StatusCode::FORBIDDEN);
        assert!(
            body_text(refused)
                .await
                .contains("--allow-host other.example.org")
        );
    }
}
