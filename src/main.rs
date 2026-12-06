use std::io::Read;
use std::path::PathBuf;

use clap::Parser;

#[derive(Parser)]
#[command(
    version,
    about = "Preview markdown files in the browser with GitHub-style rendering",
    max_term_width = 98,
    after_long_help = "\x1b[1;4mExamples:\x1b[0m
  birta README.md                        Preview with live reload
  birta --theme catppuccin README.md     Use a specific theme
  birta --light --no-header README.md    Light mode, no chrome
  birta --reading-mode README.md         Distraction-free reading
  birta --diff old.md new.md             Live diff of two files
  birta --diff old/ new/                 Compare two folders
  birta --diff notes.md                  Uncommitted changes, against HEAD
  birta --diff HEAD~1:notes.md notes.md  What the last commit changed
  birta --diff docs                      Uncommitted changes in a folder
  birta --diff HEAD~1:docs docs          What the last commit changed in a folder
  birta --list-themes                    Show available themes
  birta --annotations notes.md --json    Annotations left on notes.md, as JSON
  birta --annotations notes.md --clear=3 Remove annotation #3
  cat notes.md | birta -                 Preview from stdin

\x1b[1;4mConfig:\x1b[0m
  ~/.config/birta/config.toml            Persistent settings
  ~/.config/birta/themes/<name>.toml     Custom themes"
)]
#[command(group(
    clap::ArgGroup::new("annotation_action")
        .args(["clear", "snapshot", "note_changes", "note_comment", "note"])
        .multiple(false)
))]
#[command(group(clap::ArgGroup::new("note_target").args(["quote", "range", "lines"]).multiple(false)))]
struct Cli {
    /// Markdown file to preview, or "-" for stdin
    file: Option<PathBuf>,

    // -- Diff -----------------------------------------------------------------
    /// Show a live diff of OLD against NEW, two files or two folders, instead of a
    /// preview. Either side may be REV:PATH, a file or folder at a git revision
    /// (HEAD~1:notes.md). With one FILE or folder, compares HEAD:FILE with FILE
    #[arg(
        long,
        num_args = 1..=2,
        action = clap::ArgAction::Set,
        value_names = ["OLD", "NEW"],
        conflicts_with_all = ["file", "static_mode"],
        help_heading = "Diff"
    )]
    diff: Option<Vec<PathBuf>>,

    /// Diff layout; auto is side by side when the window is wide enough [default: auto]
    #[arg(long, value_enum, help_heading = "Diff")]
    diff_layout: Option<DiffLayout>,

    // -- Annotations ----------------------------------------------------------
    /// List the annotations on FILE, or with no FILE every annotated file, and exit.
    /// Annotations are kept in birta's state directory, never beside the file
    #[arg(
        long,
        num_args = 0..=1,
        value_name = "FILE",
        conflicts_with_all = ["diff", "static_mode", "list_themes"],
        help_heading = "Annotations"
    )]
    annotations: Option<Option<PathBuf>>,

    /// Print --annotations as JSON (documented in docs/annotations.md)
    #[arg(long, requires = "annotations", help_heading = "Annotations")]
    json: bool,

    /// With --annotations FILE, remove all its annotations, or with =IDS only those
    /// (--clear=3,4)
    #[arg(
        long,
        num_args = 0..=1,
        require_equals = true,
        value_name = "IDS",
        requires = "annotations",
        help_heading = "Annotations"
    )]
    clear: Option<Option<String>>,

    /// With --annotations FILE, keep its text as it is now, for --note-changes to compare
    /// with. Run it before editing the file
    #[arg(long, requires = "annotations", help_heading = "Annotations")]
    snapshot: bool,

    /// With --annotations FILE, add a note on each text range changed since --snapshot, and
    /// print the new notes. A note marks a change for the reader to review
    #[arg(long, requires = "annotations", help_heading = "Annotations")]
    note_changes: bool,

    /// With --note-changes, compare with the file at this git revision instead
    #[arg(
        long,
        value_name = "REV",
        requires = "note_changes",
        help_heading = "Annotations"
    )]
    since: Option<String>,

    /// With --annotations FILE, set the comment of note ID ("" removes it); with -, read
    /// a JSON list from stdin: [{"id": 3, "comment": "why"}]
    #[arg(
        long,
        num_args = 1..=2,
        value_names = ["ID", "TEXT"],
        requires = "annotations",
        help_heading = "Annotations"
    )]
    note_comment: Option<Vec<String>>,

    /// With --annotations FILE, add one note on the text --quote, --range or --lines names
    #[arg(
        long,
        requires_all = ["annotations", "note_target"],
        help_heading = "Annotations"
    )]
    note: bool,

    /// With --note, the text to mark, as it is in the file
    #[arg(
        long,
        value_name = "TEXT",
        requires = "note",
        help_heading = "Annotations"
    )]
    quote: Option<String>,

    /// With --quote, which of its matches to mark, from 1, when there are several
    #[arg(
        long,
        value_name = "N",
        requires = "quote",
        help_heading = "Annotations"
    )]
    occurrence: Option<usize>,

    /// With --note, the byte offsets to mark: START-END, end exclusive
    #[arg(
        long,
        value_name = "START-END",
        requires = "note",
        help_heading = "Annotations"
    )]
    range: Option<String>,

    /// With --note, whole lines to mark: A-B or A, 1-based
    #[arg(
        long,
        value_name = "A-B",
        requires = "note",
        help_heading = "Annotations"
    )]
    lines: Option<String>,

    /// With --note, the note's comment
    #[arg(
        long,
        value_name = "TEXT",
        requires = "note",
        help_heading = "Annotations"
    )]
    comment: Option<String>,

    // -- Server ---------------------------------------------------------------
    /// Port to serve on [default: auto-assign]
    #[arg(short, long, help_heading = "Server")]
    port: Option<u16>,

    /// Don't open the browser automatically
    #[arg(long, help_heading = "Server")]
    no_open: bool,

    /// Never write to served files: checkboxes can't be toggled and edits are refused
    #[arg(long, help_heading = "Server")]
    read_only: bool,

    /// Take annotations from every client, as through a proxy or the tailnet. Without it,
    /// annotations are on for a browser on this machine only. They are kept in birta's state
    /// directory, never in the served files, so this works with --read-only too. Anyone who
    /// can reach the server can then read, add and remove them. Off for --diff, stdin and
    /// --static
    #[arg(long, overrides_with = "no_annotate", help_heading = "Server")]
    annotate: bool,

    /// Turn annotations off, for a browser on this machine too
    #[arg(long, overrides_with = "annotate", help_heading = "Server")]
    no_annotate: bool,

    /// Serve hidden files and folders (.github/, .context/) below the served
    /// folder. Secrets (.env*, .git, keys) are refused regardless
    #[arg(long, help_heading = "Server")]
    allow_hidden: bool,

    /// Also answer requests for this host name (repeatable), e.g. a proxy's
    /// name; .example.org allows every name below it. IP addresses, localhost
    /// and *.ts.net are always answered
    #[arg(
        long = "allow-host",
        value_name = "HOST",
        value_parser = birta::server::parse_allowed_host,
        help_heading = "Server"
    )]
    allow_hosts: Vec<String>,

    /// Keep serving after the last tab closes, until Ctrl-C or SIGTERM
    #[arg(long, conflicts_with = "static_mode", help_heading = "Server")]
    keep_alive: bool,

    /// Render a self-contained HTML bundle (crawls linked files), open it, and exit
    #[arg(long = "static", help_heading = "Server")]
    static_mode: bool,

    /// Output directory for --static [default: a temp birta-<name> folder]
    #[arg(long, value_name = "DIR", help_heading = "Server")]
    out: Option<PathBuf>,

    // -- Theme ----------------------------------------------------------------
    /// Theme name or path to .toml theme file
    #[arg(long, help_heading = "Theme")]
    theme: Option<String>,

    /// Path to a .tmTheme syntax highlighting file
    #[arg(long, help_heading = "Theme")]
    syntax_theme: Option<PathBuf>,

    /// Start in light mode
    #[arg(long, conflicts_with = "dark", help_heading = "Theme")]
    light: bool,

    /// Start in dark mode
    #[arg(long, conflicts_with = "light", help_heading = "Theme")]
    dark: bool,

    /// List installed themes and exit
    #[arg(long, help_heading = "Theme")]
    list_themes: bool,

    // -- Display --------------------------------------------------------------
    /// Custom CSS file to inject after default styles
    #[arg(long, help_heading = "Display")]
    css: Option<PathBuf>,

    /// Body font family (e.g. "Georgia, serif")
    #[arg(long, help_heading = "Display")]
    font_body: Option<String>,

    /// Monospace font family (e.g. "JetBrains Mono")
    #[arg(long, help_heading = "Display")]
    font_mono: Option<String>,

    /// Start in reading mode
    #[arg(long, help_heading = "Display")]
    reading_mode: bool,

    /// Start in raw mode (show source instead of rendered preview)
    #[arg(long, help_heading = "Display")]
    raw: bool,

    /// Show YAML front matter as markdown instead of a table
    #[arg(long, help_heading = "Display")]
    no_front_matter: bool,

    /// Leave Obsidian ![[image]] embeds as plain text
    #[arg(long, help_heading = "Display")]
    no_embeds: bool,

    /// Render Obsidian #tags as tags
    #[arg(long, help_heading = "Display")]
    tags: bool,

    /// Hide the header bar
    #[arg(long, help_heading = "Display")]
    no_header: bool,

    /// Disable the theme switching dropdown
    #[arg(long, help_heading = "Display")]
    no_theme_swap: bool,

    /// Disable the light/dark toggle
    #[arg(long, help_heading = "Display")]
    no_toggle: bool,

    /// Override a keybinding (e.g. toggle_reading=Alt+r)
    #[arg(long = "bind", value_name = "ACTION=KEY", help_heading = "Display")]
    bind: Vec<String>,
}

#[derive(Clone, Copy, Default, clap::ValueEnum)]
enum DiffLayout {
    #[default]
    Auto,
    Unified,
    Split,
}

impl From<DiffLayout> for birta_core::diff::Layout {
    fn from(layout: DiffLayout) -> Self {
        match layout {
            DiffLayout::Auto => Self::Auto,
            DiffLayout::Unified => Self::Unified,
            DiffLayout::Split => Self::Split,
        }
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    let annotate = cli.annotate_flag();

    // Before anything else, so a listing writes nothing outside the state directory
    if let Some(annotated) = &cli.annotations {
        use birta::annotations::cli::{self as annotations, Action};
        let file = annotated.as_deref().or(cli.file.as_deref());
        let action = if let Some(ids) = &cli.clear {
            Action::Clear(annotations::Clear::parse(ids.as_deref())?)
        } else if cli.snapshot {
            Action::Snapshot
        } else if cli.note_changes {
            Action::NoteChanges {
                since: cli.since.clone(),
            }
        } else if let Some(values) = &cli.note_comment {
            Action::NoteComment(annotations::parse_comments(
                values,
                std::io::stdin().lock(),
            )?)
        } else if cli.note {
            let target = if let Some(text) = &cli.quote {
                annotations::Target::Quote {
                    text: text.clone(),
                    occurrence: cli.occurrence,
                }
            } else if let Some(range) = &cli.range {
                annotations::Target::Range(annotations::parse_range(range)?)
            } else if let Some(lines) = &cli.lines {
                annotations::Target::Lines(annotations::parse_lines(lines)?)
            } else {
                unreachable!("clap requires one of --quote, --range and --lines with --note")
            };
            Action::Note {
                target,
                comment: cli.comment.clone().unwrap_or_default(),
            }
        } else {
            Action::List
        };
        let store = birta::annotations::Store::open_default()?;
        return annotations::run(
            &store,
            file,
            cli.json,
            action,
            &mut std::io::stdout().lock(),
            &mut std::io::stderr().lock(),
        );
    }

    // Auto-install bundled themes to ~/.local/share/birta/themes/ on first run
    birta::theme::ensure_bundled_themes();

    if cli.list_themes {
        let entries = birta::theme::list_installed();
        if entries.is_empty() {
            eprintln!("no themes found");
        } else {
            let max_name = entries.iter().map(|e| e.name.len()).max().unwrap_or(0);
            for entry in &entries {
                let source = match entry.source {
                    birta::theme::ThemeSource::User => "user",
                    birta::theme::ThemeSource::Bundled => "bundled",
                };
                println!("  {:<width$}  ({source})", entry.name, width = max_name);
            }
        }
        return Ok(());
    }

    // Checked here: clap waives `requires` when the required arg conflicts with FILE
    if cli.diff_layout.is_some() && cli.diff.is_none() {
        anyhow::bail!("--diff-layout needs --diff <OLD> <NEW>");
    }
    let diff_spec = cli
        .diff
        .as_deref()
        .map(birta::diff_input::DiffSpec::from_args)
        .transpose()?;
    let file = match (&diff_spec, cli.file) {
        (Some(_), _) => None,
        (None, Some(file)) => Some(file),
        (None, None) => anyhow::bail!("missing required argument: FILE"),
    };

    let config = birta::config::load();

    let cli_opts = birta::options::CliOptions {
        port: cli.port,
        no_open: cli.no_open,
        css: cli.css,
        theme: cli.theme,
        syntax_theme: cli.syntax_theme,
        light: cli.light,
        dark: cli.dark,
        font_body: cli.font_body,
        font_mono: cli.font_mono,
        reading_mode: cli.reading_mode,
        raw_mode: cli.raw,
        read_only: cli.read_only,
        annotate,
        no_header: cli.no_header,
        no_theme_swap: cli.no_theme_swap,
        no_toggle: cli.no_toggle,
        no_front_matter: cli.no_front_matter,
        no_embeds: cli.no_embeds,
        tags: cli.tags,
    };
    let merged = birta::options::merge(cli_opts, &config);

    let custom_css = match &merged.css_path {
        Some(path) => {
            if !path.exists() {
                anyhow::bail!("CSS file not found: {}", path.display());
            }
            Some(std::fs::read_to_string(path)?)
        }
        None => None,
    };

    let mut theme = birta::theme::resolve(
        &config,
        merged.theme_name.as_deref(),
        merged.syntax_theme.as_deref(),
    )?;

    if merged.light {
        theme.active_variant = birta::theme::Variant::Light;
    } else if merged.dark {
        theme.active_variant = birta::theme::Variant::Dark;
    }

    // Whether the variant was explicitly requested (CLI flags or config
    // `theme.variant`). When set, the browser must not override it with the OS
    // `prefers-color-scheme` preference.
    let variant_explicit = merged.light || merged.dark;

    let font_config = birta::config::FontConfig {
        body: merged.font_body,
        mono: merged.font_mono,
    };
    let font_css = font_config.to_css();

    let mut keybindings = config.keybindings.clone();
    keybindings.apply_overrides(&cli.bind);
    let keybindings_json = keybindings.to_json();

    let Some(file) = file else {
        let opts = birta::server::ServerOptions {
            port: merged.port,
            no_open: merged.no_open,
            custom_css,
            font_css,
            theme,
            enable_swap: merged.enable_swap,
            enable_toggle: merged.enable_toggle,
            show_header: merged.show_header,
            reading_mode: merged.reading_mode,
            raw_mode: merged.raw_mode,
            features: merged.features,
            keybindings_json,
            variant_explicit,
            keep_alive: cli.keep_alive,
            read_only: merged.read_only,
            allow_hidden: cli.allow_hidden,
            allowed_hosts: cli.allow_hosts.clone(),
            remote_edits: merged.remote_edits,
            editor_vim: merged.editor_vim,
            annotations: None,
        };
        let Some(spec) = diff_spec else {
            anyhow::bail!("missing required argument: FILE");
        };
        return birta::server::run_diff(spec, cli.diff_layout.unwrap_or_default().into(), opts)
            .await;
    };

    if file.as_os_str() == "-" {
        let mut markdown = String::new();
        std::io::stdin().read_to_string(&mut markdown)?;
        let opts = birta::server::ServerOptions {
            port: merged.port,
            no_open: merged.no_open,
            custom_css,
            font_css,
            theme,
            enable_swap: merged.enable_swap,
            enable_toggle: merged.enable_toggle,
            show_header: merged.show_header,
            reading_mode: merged.reading_mode,
            raw_mode: merged.raw_mode,
            features: merged.features,
            keybindings_json,
            variant_explicit,
            keep_alive: cli.keep_alive,
            read_only: merged.read_only,
            allow_hidden: cli.allow_hidden,
            allowed_hosts: cli.allow_hosts.clone(),
            remote_edits: merged.remote_edits,
            editor_vim: merged.editor_vim,
            annotations: None,
        };
        return birta::server::run_stdin(&markdown, opts).await;
    }

    if !file.exists() {
        anyhow::bail!("file not found: {}", file.display());
    }
    // Named on the command line, so hidden is fine; a secret, or a file in a secret folder, never is
    if birta::safety::is_refused(&file.canonicalize()?, true) {
        anyhow::bail!("refusing to serve a secret-shaped path: {}", file.display());
    }
    if file.is_dir() {
        anyhow::bail!("{} is a folder; open a file inside it", file.display());
    }
    if !birta::render::is_showable(&file)? {
        anyhow::bail!(
            "{} is not a markdown or text file (binary, over {} MiB or over {} lines)",
            file.display(),
            birta::render::TEXT_LIMIT / (1024 * 1024),
            birta::render::LINE_LIMIT
        );
    }

    if cli.static_mode {
        return run_static(
            &file,
            StaticOptions {
                theme: &theme,
                custom_css: custom_css.as_deref(),
                font_css: font_css.as_deref(),
                show_header: merged.show_header,
                reading_mode: merged.reading_mode,
                raw_mode: merged.raw_mode,
                features: merged.features,
                no_open: merged.no_open,
                keybindings_json: &keybindings_json,
                variant_explicit,
                out: cli.out.as_deref(),
                allow_hidden: cli.allow_hidden,
            },
        );
    }

    let opts = birta::server::ServerOptions {
        port: merged.port,
        no_open: merged.no_open,
        custom_css,
        font_css,
        theme,
        enable_swap: merged.enable_swap,
        enable_toggle: merged.enable_toggle,
        show_header: merged.show_header,
        reading_mode: merged.reading_mode,
        raw_mode: merged.raw_mode,
        features: merged.features,
        keybindings_json,
        variant_explicit,
        keep_alive: cli.keep_alive,
        read_only: merged.read_only,
        allow_hidden: cli.allow_hidden,
        allowed_hosts: cli.allow_hosts.clone(),
        remote_edits: merged.remote_edits,
        editor_vim: merged.editor_vim,
        annotations: annotations(merged.annotate)?,
    };
    birta::server::run(file, opts).await
}

/// The annotation store `mode` serves, if any. Only an explicit `--annotate` fails without one.
fn annotations(
    mode: birta::options::Annotate,
) -> anyhow::Result<Option<birta::server::Annotations>> {
    use birta::options::Annotate;
    let remote = match mode {
        Annotate::Off => return Ok(None),
        Annotate::Local => false,
        Annotate::Everywhere => true,
    };
    match birta::annotations::Store::open_default() {
        Ok(store) => Ok(Some(birta::server::Annotations { store, remote })),
        Err(e) if remote => Err(e.into()),
        Err(e) => {
            eprintln!("birta: annotations are off: {e}");
            Ok(None)
        }
    }
}

impl Cli {
    /// `--annotate` or `--no-annotate`, whichever came last; clap keeps only that one set.
    fn annotate_flag(&self) -> Option<bool> {
        match (self.annotate, self.no_annotate) {
            (true, _) => Some(true),
            (_, true) => Some(false),
            _ => None,
        }
    }
}

struct StaticOptions<'a> {
    theme: &'a birta::theme::ResolvedTheme,
    custom_css: Option<&'a str>,
    font_css: Option<&'a str>,
    show_header: bool,
    reading_mode: bool,
    raw_mode: bool,
    features: birta::render::Features,
    no_open: bool,
    keybindings_json: &'a str,
    variant_explicit: bool,
    out: Option<&'a std::path::Path>,
    allow_hidden: bool,
}

fn run_static(file: &std::path::Path, opts: StaticOptions<'_>) -> anyhow::Result<()> {
    let base_dir = file
        .parent()
        .map(|p| {
            if p.as_os_str().is_empty() {
                std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
            } else {
                std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf())
            }
        })
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));

    let stem = file
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "untitled".to_string());
    let out_dir = opts
        .out
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::temp_dir().join(format!("birta-{stem}")));

    let result = birta::static_export::export_bundle(
        file,
        &base_dir,
        &out_dir,
        &birta::static_export::BundleOptions {
            theme: opts.theme,
            custom_css: opts.custom_css,
            font_css: opts.font_css,
            show_header: opts.show_header,
            reading_mode: opts.reading_mode,
            raw_mode: opts.raw_mode,
            features: opts.features,
            variant_explicit: opts.variant_explicit,
            keybindings_json: opts.keybindings_json,
            allow_hidden: opts.allow_hidden,
        },
    )?;

    eprintln!(
        "birta: wrote bundle to {} ({} page(s), {} asset(s))",
        out_dir.display(),
        result.pages,
        result.assets
    );

    if !opts.no_open
        && let Err(e) = open::that(&result.entry_html)
    {
        eprintln!("birta: failed to open browser: {e}");
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn annotate_flag(args: &[&str]) -> Option<bool> {
        Cli::parse_from(["birta"].iter().chain(args).chain(&["notes.md"])).annotate_flag()
    }

    #[test]
    fn the_last_annotate_flag_wins() {
        assert_eq!(annotate_flag(&[]), None);
        assert_eq!(annotate_flag(&["--annotate"]), Some(true));
        assert_eq!(annotate_flag(&["--no-annotate"]), Some(false));
        assert_eq!(annotate_flag(&["--annotate", "--no-annotate"]), Some(false));
        assert_eq!(annotate_flag(&["--no-annotate", "--annotate"]), Some(true));
    }
}
