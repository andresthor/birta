//! Multi-file static export: crawl the relative `.md` link graph from an entry
//! file and write a self-contained bundle of `.html` pages (linked text files
//! as code pages) plus copied assets, mirroring the source directory tree.
//!
//! Path safety: every source path is validated with `canonicalize` +
//! `starts_with(base_dir)` (the same model as `server::resolve_safe_path`), so
//! links/assets that escape the tree via `..` or symlinks are rejected rather
//! than read or written outside the bundle. Output paths are derived from the
//! canonicalized source, so writes always stay inside `out_dir`.

use std::collections::{HashSet, VecDeque};
use std::path::{Path, PathBuf};

use anyhow::Context;

use crate::render;
use crate::render::Features;
use crate::template::{self, PageOptions};
use crate::theme::ResolvedTheme;

/// Page-rendering options for a static bundle, mirroring the relevant subset of
/// the server's per-page options.
pub struct BundleOptions<'a> {
    pub theme: &'a ResolvedTheme,
    pub custom_css: Option<&'a str>,
    pub font_css: Option<&'a str>,
    pub show_header: bool,
    pub reading_mode: bool,
    pub raw_mode: bool,
    pub features: Features,
    pub variant_explicit: bool,
    pub keybindings_json: &'a str,
    /// Follow and copy hidden paths below the base folder; secrets stay refused.
    pub allow_hidden: bool,
}

/// Result of a bundle export.
#[derive(Debug)]
pub struct BundleResult {
    /// Absolute path of the entry file's `.html` (to open in a browser).
    pub entry_html: PathBuf,
    /// Number of pages written.
    pub pages: usize,
    /// Number of assets copied.
    pub assets: usize,
}

/// Where a page lands in the bundle: `notes.md` as `notes.html`, a text file
/// such as `LICENSE` or `app.toml` as `LICENSE.html` or `app.toml.html`.
fn out_path(rel: &Path) -> PathBuf {
    if render::is_md_path(&rel.to_string_lossy()) {
        rel.with_extension("html")
    } else {
        let mut name = rel.as_os_str().to_owned();
        name.push(".html");
        PathBuf::from(name)
    }
}

/// `link`, relative to a page in `page_dir`, as a regular file inside the base
/// that birta serves: not hidden or secret unless allowed, and no symlink out.
fn resolve_in_tree(
    base_dir: &Path,
    page_dir: &Path,
    link: &str,
    allow_hidden: bool,
) -> Option<PathBuf> {
    if link.contains("://") || link.starts_with('/') {
        return None;
    }
    let canonical = std::fs::canonicalize(page_dir.join(link)).ok()?;
    let inside = canonical.strip_prefix(base_dir).ok()?;
    let refused = crate::safety::is_refused(inside, allow_hidden)
        || crate::safety::is_refused(Path::new(link), allow_hidden);
    let regular = std::fs::metadata(&canonical).is_ok_and(|meta| meta.is_file());
    (!refused && regular).then_some(canonical)
}

/// Whether `link`, relative to a page in `page_dir`, names a text file the
/// bundle exports as a page.
fn is_text_link(base_dir: &Path, page_dir: &Path, link: &str, allow_hidden: bool) -> bool {
    if render::is_md_path(link) {
        return false;
    }
    resolve_in_tree(base_dir, page_dir, link, allow_hidden).is_some_and(|canonical| {
        !is_image(&canonical) && render::is_showable(&canonical).unwrap_or(false)
    })
}

fn extension(path: &Path) -> String {
    path.extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default()
}

/// Raster images stay assets; an SVG is text, so a link to one shows its source.
fn is_image(path: &Path) -> bool {
    matches!(
        extension(path).as_str(),
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "avif" | "bmp" | "ico" | "tif" | "tiff"
    )
}

/// Types a browser never runs script in when the file is opened on its own:
/// the only ones the bundle copies raw, as no server sandboxes them there. A
/// browser may sniff anything else, extensionless files included, as HTML.
fn is_inert(path: &Path) -> bool {
    is_image(path) || INERT_EXTENSIONS.contains(&extension(path).as_str())
}

/// Fonts, media, documents and archives: types browsers download or play.
const INERT_EXTENSIONS: &[&str] = &[
    "woff", "woff2", "ttf", "otf", "mp3", "ogg", "oga", "wav", "flac", "m4a", "aac", "opus", "mp4",
    "m4v", "webm", "mov", "ogv", "pdf", "docx", "xlsx", "pptx", "odt", "ods", "odp", "epub", "zip",
    "gz", "tgz", "tar", "7z", "xz", "bz2", "zst", "rar",
];

/// Whether a browser could sniff `path` as a page whatever its extension
/// says: its head reads as text, or starts with markup. Real images, fonts,
/// media and archives are binary from their first bytes.
fn could_be_sniffed_as_page(path: &Path) -> bool {
    use std::io::Read;

    let mut head = Vec::with_capacity(birta_core::text::SNIFF_LEN);
    let read = std::fs::File::open(path).and_then(|file| {
        file.take(birta_core::text::SNIFF_LEN as u64)
            .read_to_end(&mut head)
    });
    if read.is_err() {
        return true;
    }
    let body = head.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&head);
    let markup = body
        .iter()
        .find(|b| !b.is_ascii_whitespace())
        .is_some_and(|&b| b == b'<');
    markup || birta_core::text::looks_like_text(&head)
}

/// SVGs embedded in a page this large or smaller are inlined.
const INLINE_SVG_LIMIT: u64 = 1024 * 1024;

/// `canonical`, an SVG inside the base, as a `data:` URL, or `None` when it is
/// over [`INLINE_SVG_LIMIT`]. In an `<img>` an SVG's script never runs, and the
/// page CSP keeps a `data:` frame from loading, so the bundle needs no raw copy.
fn svg_data_url(canonical: &Path) -> Option<String> {
    if std::fs::metadata(canonical).ok()?.len() > INLINE_SVG_LIMIT {
        return None;
    }
    let svg = std::fs::read(canonical).ok()?;
    let mut url = String::with_capacity(svg.len() * 3 / 2 + 20);
    url.push_str("data:image/svg+xml,");
    for byte in svg {
        if byte.is_ascii_alphanumeric() || b"-._~=:/;,".contains(&byte) {
            url.push(byte as char);
        } else {
            url.push('%');
            url.push(char::from(b"0123456789ABCDEF"[usize::from(byte >> 4)]));
            url.push(char::from(b"0123456789ABCDEF"[usize::from(byte & 15)]));
        }
    }
    Some(url)
}

/// Export `entry` and every reachable relative `.md` or text-file link into `out_dir`.
///
/// `base_dir` bounds the crawl; nothing outside it is read or written.
pub fn export_bundle(
    entry: &Path,
    base_dir: &Path,
    out_dir: &Path,
    opts: &BundleOptions<'_>,
) -> anyhow::Result<BundleResult> {
    let base_dir = std::fs::canonicalize(base_dir)
        .with_context(|| format!("base directory not found: {}", base_dir.display()))?;

    std::fs::create_dir_all(out_dir)
        .with_context(|| format!("could not create output directory: {}", out_dir.display()))?;
    let out_dir = std::fs::canonicalize(out_dir)
        .with_context(|| format!("could not resolve output directory: {}", out_dir.display()))?;

    if dir_is_non_empty(&out_dir) {
        eprintln!(
            "birta: warning: output directory {} is not empty; existing files are overwritten, not removed",
            out_dir.display()
        );
    }

    let syntax = opts.theme.active_data().syntax.as_ref();

    // Resolve the entry relative to base_dir (using on-disk casing) so the
    // returned `.html` path matches what is actually written.
    let entry_canonical = std::fs::canonicalize(entry)
        .with_context(|| format!("entry file not found: {}", entry.display()))?;
    let entry_rel = entry_canonical
        .strip_prefix(&base_dir)
        .map_err(|_| anyhow::anyhow!("entry is not inside its base directory"))?
        .to_path_buf();
    let entry_out_rel = out_path(&entry_rel);

    // BFS over base-relative page paths (may contain `..`; resolved on dequeue).
    let mut queue: VecDeque<PathBuf> = VecDeque::new();
    let mut enqueued: HashSet<PathBuf> = HashSet::new();
    let mut visited: HashSet<PathBuf> = HashSet::new();
    // Output relpath (case-folded) -> source relpath, for collision detection.
    let mut out_paths: std::collections::HashMap<String, PathBuf> =
        std::collections::HashMap::new();
    let mut asset_candidates: Vec<PathBuf> = Vec::new();
    let text_links: std::cell::RefCell<std::collections::HashMap<PathBuf, bool>> =
        Default::default();
    let svg_urls: std::cell::RefCell<std::collections::HashMap<PathBuf, Option<String>>> =
        Default::default();
    let mut pages = 0usize;

    queue.push_back(entry_rel.clone());
    enqueued.insert(entry_rel);

    while let Some(rel) = queue.pop_front() {
        // Resolve + validate against base_dir.
        let canonical = match std::fs::canonicalize(base_dir.join(&rel)) {
            Ok(c) => c,
            Err(_) => {
                eprintln!(
                    "birta: warning: skipping missing link target: {}",
                    rel.display()
                );
                continue;
            }
        };
        let Ok(safe_rel) = canonical.strip_prefix(&base_dir) else {
            eprintln!(
                "birta: warning: skipping link outside source tree: {}",
                rel.display()
            );
            continue;
        };
        // The entry was named on the command line, even when hidden
        let allow_hidden = opts.allow_hidden || canonical == entry_canonical;
        if crate::safety::is_refused(&rel, allow_hidden)
            || crate::safety::is_refused(safe_rel, allow_hidden)
        {
            eprintln!(
                "birta: warning: skipping hidden or secret path: {}",
                rel.display()
            );
            continue;
        }
        let safe_rel = safe_rel.to_path_buf();
        if !visited.insert(safe_rel.clone()) {
            continue;
        }

        // Output path + collision check.
        let out_rel = out_path(&safe_rel);
        let key = out_rel.to_string_lossy().to_ascii_lowercase();
        if let Some(prev) = out_paths.get(&key) {
            if prev != &safe_rel {
                anyhow::bail!(
                    "output path collision: '{}' and '{}' both map to '{}'",
                    prev.display(),
                    safe_rel.display(),
                    out_rel.display()
                );
            }
        } else {
            out_paths.insert(key, safe_rel.clone());
        }

        // Render: markdown by name, anything else as a code page.
        let style = render::Style::new(syntax, opts.features);
        let text = !render::is_md_path(&safe_rel.to_string_lossy());
        let (content_html, source_html, file_stats, references) = if text {
            match render::load(&canonical, &safe_rel, style, render::Parts::Source)
                .with_context(|| format!("could not read {}", canonical.display()))?
            {
                render::Loaded::Page(page) => (
                    page.html,
                    page.source,
                    page.stats,
                    render::References::default(),
                ),
                render::Loaded::Download => {
                    eprintln!(
                        "birta: warning: skipping a file that is not text: {}",
                        rel.display()
                    );
                    continue;
                }
            }
        } else {
            let markdown = std::fs::read_to_string(&canonical)
                .with_context(|| format!("could not read {}", canonical.display()))?;
            // Links resolve against the page's place in the tree, as the crawler follows them
            let page_dir = base_dir.join(safe_rel.parent().unwrap_or(Path::new("")));
            // A file linked from many pages is sniffed once
            let is_text = |link: &str| {
                let target = page_dir.join(link);
                *text_links
                    .borrow_mut()
                    .entry(target)
                    .or_insert_with(|| is_text_link(&base_dir, &page_dir, link, opts.allow_hidden))
            };
            // An SVG embedded on many pages is read and encoded once
            let inline_image = |src: &str| {
                if extension(Path::new(src)) != "svg" {
                    return None;
                }
                let canonical = resolve_in_tree(&base_dir, &page_dir, src, opts.allow_hidden)?;
                svg_urls
                    .borrow_mut()
                    .entry(canonical.clone())
                    .or_insert_with(|| svg_data_url(&canonical))
                    .clone()
            };
            let links = render::BundleLinks {
                is_text: &is_text,
                inline_image: &inline_image,
            };
            let (html, references) = render::render_bundle_with(&markdown, style, links);
            let source = render::render_source(&markdown, syntax);
            (
                html,
                source,
                render::format_file_stats(&markdown),
                references,
            )
        };
        let filename = safe_rel
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "untitled".to_string());

        let nonce = crate::safety::nonce();
        let page = template::render_page(&PageOptions {
            filename: &filename,
            file_stats: &file_stats,
            content_html: &content_html,
            source_html: Some(&source_html),
            custom_css: opts.custom_css,
            font_css: opts.font_css,
            show_header: opts.show_header,
            reading_mode: opts.reading_mode,
            raw_mode: opts.raw_mode,
            theme: opts.theme,
            theme_names: &[],
            variant_explicit: opts.variant_explicit,
            static_mode: true,
            read_only: false,
            annotate: false,
            edit: false,
            editor_vim: false,
            keybindings_json: opts.keybindings_json,
            current_path: None,
            rev: "",
            diff: None,
            text,
            raw_url: None,
            nonce: &nonce,
        });

        // Write (output stays inside out_dir since safe_rel is `..`-free).
        let out_file = out_dir.join(&out_rel);
        if let Some(parent) = out_file.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("could not create {}", parent.display()))?;
        }
        std::fs::write(&out_file, &page)
            .with_context(|| format!("could not write {}", out_file.display()))?;
        pages += 1;

        // Enqueue linked pages and gather assets, resolved relative to this file's dir.
        let cur_dir = safe_rel.parent().unwrap_or(Path::new(""));
        for link in references.md_links.into_iter().chain(references.text_links) {
            let target = cur_dir.join(&link);
            if enqueued.insert(target.clone()) {
                queue.push_back(target);
            }
        }
        for asset in references.assets {
            asset_candidates.push(cur_dir.join(&asset));
        }
    }

    // Copy assets (deduped by canonical path, validated against base_dir).
    let mut copied: HashSet<PathBuf> = HashSet::new();
    let mut assets = 0usize;
    for rel in asset_candidates {
        let canonical = match std::fs::canonicalize(base_dir.join(&rel)) {
            Ok(c) => c,
            Err(_) => {
                eprintln!("birta: warning: skipping missing asset: {}", rel.display());
                continue;
            }
        };
        let Ok(safe_rel) = canonical.strip_prefix(&base_dir) else {
            eprintln!(
                "birta: warning: skipping asset outside source tree: {}",
                rel.display()
            );
            continue;
        };
        if crate::safety::is_refused(&rel, opts.allow_hidden)
            || crate::safety::is_refused(safe_rel, opts.allow_hidden)
        {
            eprintln!(
                "birta: warning: skipping hidden or secret asset: {}",
                rel.display()
            );
            continue;
        }
        // Only copy regular files — a link/image pointing at a directory (e.g.
        // `[x](docs/)`) is not a copyable asset and must not abort the export.
        if !canonical.is_file() {
            eprintln!("birta: warning: skipping non-file asset: {}", rel.display());
            continue;
        }
        if extension(&canonical) == "svg" {
            eprintln!(
                "birta: warning: not copying {}: SVGs are inlined up to {} KiB, so this image won't show",
                rel.display(),
                INLINE_SVG_LIMIT / 1024
            );
            continue;
        }
        if !is_inert(&canonical) || !is_inert(&rel) || could_be_sniffed_as_page(&canonical) {
            eprintln!(
                "birta: warning: not copying {}: only images, fonts, media, documents and archives are copied, as a browser could run script in anything else",
                rel.display()
            );
            continue;
        }
        let safe_rel = safe_rel.to_path_buf();
        if !copied.insert(safe_rel.clone()) {
            continue;
        }
        let dst = out_dir.join(&safe_rel);
        if let Some(parent) = dst.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("could not create {}", parent.display()))?;
        }
        // Asset copy is best-effort: a single unreadable asset warns rather than
        // aborting the whole bundle.
        if let Err(e) = std::fs::copy(&canonical, &dst) {
            eprintln!(
                "birta: warning: could not copy asset {}: {e}",
                rel.display()
            );
            continue;
        }
        assets += 1;
    }

    Ok(BundleResult {
        entry_html: out_dir.join(entry_out_rel),
        pages,
        assets,
    })
}

fn dir_is_non_empty(dir: &Path) -> bool {
    std::fs::read_dir(dir)
        .map(|mut entries| entries.next().is_some())
        .unwrap_or(false)
}
