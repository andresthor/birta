//! Integration tests for multi-file static bundle export.

use std::fs;
use std::path::Path;

use birta::render::Features;
use birta::static_export::{BundleOptions, export_bundle};
use birta::theme::{ResolvedTheme, ThemeVariants, Variant, VariantData};
use tempfile::tempdir;

fn test_theme() -> ResolvedTheme {
    ResolvedTheme {
        name: "github".to_string(),
        variants: ThemeVariants::Single(Box::new(VariantData {
            css_vars: String::new(),
            syntax: None,
        })),
        active_variant: Variant::Dark,
    }
}

fn opts<'a>(theme: &'a ResolvedTheme) -> BundleOptions<'a> {
    BundleOptions {
        theme,
        custom_css: None,
        font_css: None,
        show_header: true,
        reading_mode: false,
        raw_mode: false,
        features: Features::CLI,
        variant_explicit: false,
        keybindings_json: "{}",
        allow_hidden: false,
    }
}

/// The first bytes of a real PNG: the bundle copies only files that start binary.
const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR";

fn write(path: &Path, contents: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, contents).unwrap();
}

#[test]
fn bundle_nested_backlink_and_image() {
    // The high-value regression cluster: nested back-link + image, mirrored tree.
    let src = tempdir().unwrap();
    let base = src.path();
    write(&base.join("index.md"), "# Index\n\n[a](docs/a.md)\n");
    write(
        &base.join("docs/a.md"),
        "# A\n\n[back](../index.md)\n\n![pic](../img/x.png)\n",
    );
    fs::create_dir_all(base.join("img")).unwrap();
    fs::write(base.join("img/x.png"), PNG).unwrap();

    let out = tempdir().unwrap();
    let theme = test_theme();
    let result = export_bundle(&base.join("index.md"), base, out.path(), &opts(&theme)).unwrap();

    assert_eq!(result.pages, 2, "index + docs/a");
    assert_eq!(result.assets, 1, "img/x.png");

    // Files written at mirrored paths.
    assert!(out.path().join("index.html").is_file());
    assert!(out.path().join("docs/a.html").is_file());
    assert!(out.path().join("img/x.png").is_file());
    assert_eq!(
        fs::read(out.path().join("img/x.png")).unwrap(),
        PNG,
        "asset copied verbatim"
    );

    let index = fs::read_to_string(out.path().join("index.html")).unwrap();
    assert!(
        index.contains("href=\"docs/a.html\""),
        "index links to docs/a.html"
    );

    let a = fs::read_to_string(out.path().join("docs/a.html")).unwrap();
    assert!(
        a.contains("href=\"../index.html\""),
        "nested back-link resolves up a dir, got page: {a}"
    );
    assert!(
        a.contains("src=\"../img/x.png\""),
        "nested image resolves up a dir, got page: {a}"
    );

    // No server-mode routes leak into the static bundle.
    for page in [&index, &a] {
        assert!(!page.contains("/view/"), "no /view/ routes in bundle");
        assert!(!page.contains("/local/"), "no /local/ routes in bundle");
    }
}

#[test]
fn bundle_skips_broken_link() {
    let src = tempdir().unwrap();
    let base = src.path();
    write(&base.join("index.md"), "[gone](missing.md)\n");

    let out = tempdir().unwrap();
    let theme = test_theme();
    let result = export_bundle(&base.join("index.md"), base, out.path(), &opts(&theme)).unwrap();

    assert_eq!(result.pages, 1, "only the entry is written");
    assert!(out.path().join("index.html").is_file());
    assert!(
        !out.path().join("missing.html").exists(),
        "broken link target is not written"
    );
}

#[test]
fn bundle_rejects_escaping_link() {
    // A real file exists one level above base_dir; an escaping link must not
    // pull it into the bundle or write outside out_dir.
    let root = tempdir().unwrap();
    write(&root.path().join("outside.md"), "# Secret\n");
    let base = root.path().join("site");
    write(&base.join("index.md"), "[esc](../outside.md)\n");

    let out = tempdir().unwrap();
    let theme = test_theme();
    let result = export_bundle(&base.join("index.md"), &base, out.path(), &opts(&theme)).unwrap();

    assert_eq!(result.pages, 1, "escaping link is skipped");
    assert!(
        !out.path().join("outside.html").exists(),
        "escaping target not written inside bundle"
    );
    // Nothing was written next to out_dir either.
    assert!(!out.path().parent().unwrap().join("outside.html").exists());
}

#[cfg(unix)]
#[test]
fn bundle_rejects_symlink_escape() {
    use std::os::unix::fs::symlink;

    let root = tempdir().unwrap();
    write(&root.path().join("secret.png"), "TOPSECRET");
    let base = root.path().join("site");
    fs::create_dir_all(&base).unwrap();
    // Symlink inside the tree pointing outside it.
    symlink(root.path().join("secret.png"), base.join("link.png")).unwrap();
    write(&base.join("index.md"), "![x](link.png)\n");

    let out = tempdir().unwrap();
    let theme = test_theme();
    let result = export_bundle(&base.join("index.md"), &base, out.path(), &opts(&theme)).unwrap();

    assert_eq!(result.assets, 0, "symlinked-out asset must not be copied");
    assert!(!out.path().join("link.png").exists());
    // The escaped secret never lands in the bundle under any name.
    assert!(!out.path().join("secret.png").exists());
}

#[test]
fn bundle_errors_on_output_collision() {
    // a.md and a.markdown both map to a.html.
    let src = tempdir().unwrap();
    let base = src.path();
    write(&base.join("index.md"), "[x](a.md)\n[y](a.markdown)\n");
    write(&base.join("a.md"), "# md\n");
    write(&base.join("a.markdown"), "# markdown\n");

    let out = tempdir().unwrap();
    let theme = test_theme();
    let err = export_bundle(&base.join("index.md"), base, out.path(), &opts(&theme))
        .expect_err("colliding output paths must error");
    let msg = err.to_string();
    assert!(
        msg.contains("a.md") && msg.contains("a.markdown"),
        "error should name both colliding sources, got: {msg}"
    );
}

#[test]
fn bundle_skips_directory_valued_asset() {
    // Regression: a link/image pointing at an in-tree directory must warn+skip,
    // not abort the whole export when fs::copy fails on the directory.
    let src = tempdir().unwrap();
    let base = src.path();
    fs::create_dir_all(base.join("docs")).unwrap();
    write(&base.join("index.md"), "[d](docs/)\n\n![x](docs)\n");

    let out = tempdir().unwrap();
    let theme = test_theme();
    let result = export_bundle(&base.join("index.md"), base, out.path(), &opts(&theme)).unwrap();

    assert_eq!(result.pages, 1);
    assert_eq!(
        result.assets, 0,
        "a directory target is not a copyable asset"
    );
    assert!(out.path().join("index.html").is_file());
}

#[test]
fn bundle_dedupes_shared_asset() {
    // One image referenced from two pages is copied exactly once.
    let src = tempdir().unwrap();
    let base = src.path();
    write(&base.join("index.md"), "[p](page.md)\n\n![l](logo.png)\n");
    write(&base.join("page.md"), "![l](logo.png)\n");
    fs::write(base.join("logo.png"), PNG).unwrap();

    let out = tempdir().unwrap();
    let theme = test_theme();
    let result = export_bundle(&base.join("index.md"), base, out.path(), &opts(&theme)).unwrap();

    assert_eq!(result.pages, 2);
    assert_eq!(result.assets, 1, "shared asset copied once");
    assert!(out.path().join("logo.png").is_file());
}

#[test]
fn bundle_resolves_downward_and_nested_raw_html_image() {
    // index -> docs/a.md (down a dir), and docs/a.md references a raw-HTML image
    // in a sibling subdir; it must resolve relative to docs/ and be copied.
    let src = tempdir().unwrap();
    let base = src.path();
    write(&base.join("index.md"), "[a](docs/a.md)\n");
    write(
        &base.join("docs/a.md"),
        "# A\n\n<img src=\"img/pic.png\">\n",
    );
    fs::create_dir_all(base.join("docs/img")).unwrap();
    fs::write(base.join("docs/img/pic.png"), PNG).unwrap();

    let out = tempdir().unwrap();
    let theme = test_theme();
    let result = export_bundle(&base.join("index.md"), base, out.path(), &opts(&theme)).unwrap();

    assert_eq!(result.assets, 1, "nested raw-html image copied");
    assert!(out.path().join("docs/img/pic.png").is_file());
    let a = fs::read_to_string(out.path().join("docs/a.html")).unwrap();
    assert!(
        a.contains("src=\"img/pic.png\""),
        "raw-html image src stays relative to its page, got: {a}"
    );
}

#[test]
fn bundle_markdown_entry_extension() {
    // A `.markdown` entry file produces `<stem>.html` and entry_html points to it.
    let src = tempdir().unwrap();
    let base = src.path();
    write(&base.join("README.markdown"), "# Readme\n");

    let out = tempdir().unwrap();
    let theme = test_theme();
    let result = export_bundle(
        &base.join("README.markdown"),
        base,
        out.path(),
        &opts(&theme),
    )
    .unwrap();

    assert_eq!(
        result.entry_html,
        out.path().canonicalize().unwrap().join("README.html")
    );
    assert!(result.entry_html.is_file());
}

#[test]
fn bundle_single_file_no_links() {
    // Backward-compat shape: a link-less file yields a one-page bundle folder.
    let src = tempdir().unwrap();
    let base = src.path();
    write(&base.join("solo.md"), "# Solo\n\njust text\n");

    let out = tempdir().unwrap();
    let theme = test_theme();
    let result = export_bundle(&base.join("solo.md"), base, out.path(), &opts(&theme)).unwrap();

    assert_eq!(result.pages, 1);
    assert_eq!(result.assets, 0);
    assert_eq!(
        result.entry_html,
        out.path().canonicalize().unwrap().join("solo.html")
    );
}

#[test]
fn bundle_handles_cyclic_links() {
    let src = tempdir().unwrap();
    let base = src.path();
    write(&base.join("index.md"), "[p](page.md)\n");
    write(&base.join("page.md"), "[home](index.md)\n");

    let out = tempdir().unwrap();
    let theme = test_theme();
    let result = export_bundle(&base.join("index.md"), base, out.path(), &opts(&theme)).unwrap();

    assert_eq!(result.pages, 2, "cycle must terminate with each page once");
    assert!(out.path().join("index.html").is_file());
    assert!(out.path().join("page.html").is_file());
}

fn hidden_tree() -> tempfile::TempDir {
    let src = tempdir().unwrap();
    let base = src.path();
    write(
        &base.join("index.md"),
        "[guide](.github/guide.md) [env](.env) [key](server.pem) [ci](.github/ci.yml)\n",
    );
    write(
        &base.join(".github/guide.md"),
        "# Guide\n\n[git](../.git/config)\n",
    );
    write(&base.join(".github/ci.yml"), "on: push\n");
    write(&base.join(".env"), "SECRET=1\n");
    write(&base.join("server.pem"), "-----BEGIN-----\n");
    write(&base.join(".git/config"), "[core]\n");
    src
}

#[test]
fn bundle_skips_hidden_and_secret_paths() {
    let src = hidden_tree();
    let base = src.path();
    let out = tempdir().unwrap();
    let theme = test_theme();
    let result = export_bundle(&base.join("index.md"), base, out.path(), &opts(&theme)).unwrap();

    assert_eq!((result.pages, result.assets), (1, 0));
    for skipped in [".github", ".env", "server.pem", ".git"] {
        assert!(!out.path().join(skipped).exists(), "{skipped} was exported");
    }
}

#[test]
fn bundle_with_allow_hidden_still_skips_secrets() {
    let src = hidden_tree();
    let base = src.path();
    let out = tempdir().unwrap();
    let theme = test_theme();
    let opts = BundleOptions {
        allow_hidden: true,
        ..opts(&theme)
    };
    let result = export_bundle(&base.join("index.md"), base, out.path(), &opts).unwrap();

    assert_eq!((result.pages, result.assets), (3, 0));
    assert!(out.path().join(".github/guide.html").is_file());
    assert!(out.path().join(".github/ci.yml.html").is_file());
    for skipped in [".env", "server.pem", ".git"] {
        assert!(!out.path().join(skipped).exists(), "{skipped} was exported");
    }
}

#[test]
fn bundle_exports_a_hidden_entry() {
    let src = tempdir().unwrap();
    let base = src.path();
    write(&base.join(".notes.md"), "# Notes\n\n[other](.other.md)\n");
    write(&base.join(".other.md"), "# Other\n");
    let out = tempdir().unwrap();
    let theme = test_theme();
    let result = export_bundle(&base.join(".notes.md"), base, out.path(), &opts(&theme)).unwrap();

    assert_eq!(result.pages, 1, "only the named entry is exempt");
    assert!(out.path().join(".notes.html").is_file());
}

const HOSTILE: &str = "</code></pre><script>alert(1)</script>\n<img src=x onerror=alert(2)>\n";

/// Every script on a page is birta's own, tagged with the page's nonce.
fn only_birta_scripts(page: &str) -> bool {
    let nonce = page
        .split("<script nonce=\"")
        .nth(1)
        .and_then(|rest| rest.split('"').next())
        .unwrap_or("none");
    page.matches("<script").count() == page.matches(&format!("<script nonce=\"{nonce}\"")).count()
}

#[test]
fn bundle_exports_linked_text_files_as_code_pages() {
    let src = tempdir().unwrap();
    let base = src.path();
    write(
        &base.join("index.md"),
        "[license](LICENSE) [cfg](conf/app.toml#L2) [page](site/page.html) [zip](a.zip) ![logo](logo.png)\n",
    );
    write(&base.join("LICENSE"), "MIT License\n");
    write(&base.join("conf/app.toml"), "[server]\nport = 8080\n");
    write(&base.join("site/page.html"), HOSTILE);
    fs::write(base.join("a.zip"), b"PK\x03\x04\0\0").unwrap();
    fs::write(base.join("logo.png"), b"\x89PNG\r\n\x1a\n\0").unwrap();

    let out = tempdir().unwrap();
    let theme = test_theme();
    let result = export_bundle(&base.join("index.md"), base, out.path(), &opts(&theme)).unwrap();
    assert_eq!((result.pages, result.assets), (4, 2));

    let index = fs::read_to_string(out.path().join("index.html")).unwrap();
    for href in [
        "LICENSE.html",
        "conf/app.toml.html#L2",
        "site/page.html.html",
        "a.zip",
    ] {
        assert!(index.contains(&format!("href=\"{href}\"")), "{href}");
    }
    let toml = fs::read_to_string(out.path().join("conf/app.toml.html")).unwrap();
    assert!(toml.contains("var TEXT_MODE = true;") && toml.contains(r#"id="L2""#));
    // HTML is exported as escaped source, never as a page of its own
    let page = fs::read_to_string(out.path().join("site/page.html.html")).unwrap();
    assert!(only_birta_scripts(&page) && !page.contains("<img src=x"));
    assert!(!out.path().join("site/page.html").exists());
    assert!(out.path().join("a.zip").is_file() && out.path().join("logo.png").is_file());
}

#[test]
fn bundle_exports_a_text_entry() {
    let src = tempdir().unwrap();
    let base = src.path();
    write(&base.join("notes.txt"), "plain notes\n[not](a-link.md)\n");
    let out = tempdir().unwrap();
    let theme = test_theme();
    let result = export_bundle(&base.join("notes.txt"), base, out.path(), &opts(&theme)).unwrap();
    assert_eq!(result.pages, 1, "links inside a text file are not followed");
    assert_eq!(
        result.entry_html,
        out.path().canonicalize().unwrap().join("notes.txt.html")
    );
}

#[test]
fn bundle_does_not_export_text_outside_the_tree() {
    let outer = tempdir().unwrap();
    let base = outer.path().join("docs");
    write(
        &base.join("index.md"),
        "[secret](../outside.txt) [link](inside.txt)\n",
    );
    write(&outer.path().join("outside.txt"), "outside\n");
    std::os::unix::fs::symlink(outer.path().join("outside.txt"), base.join("inside.txt")).unwrap();
    let out = tempdir().unwrap();
    let theme = test_theme();
    let result = export_bundle(&base.join("index.md"), &base, out.path(), &opts(&theme)).unwrap();
    assert_eq!((result.pages, result.assets), (1, 0));
    assert!(!out.path().join("inside.txt.html").exists());
}

#[test]
fn bundle_stops_when_a_text_page_and_a_markdown_page_collide() {
    let src = tempdir().unwrap();
    let base = src.path();
    write(&base.join("index.md"), "[a](LICENSE) [b](LICENSE.md)\n");
    write(&base.join("LICENSE"), "MIT\n");
    write(&base.join("LICENSE.md"), "# MIT\n");
    let out = tempdir().unwrap();
    let theme = test_theme();
    let err = export_bundle(&base.join("index.md"), base, out.path(), &opts(&theme)).unwrap_err();
    assert!(err.to_string().contains("output path collision"), "{err}");
}

#[test]
fn bundle_never_holds_a_raw_file_that_could_run_script() {
    let src = tempdir().unwrap();
    let base = src.path();
    let svg = "<svg xmlns=\"http://www.w3.org/2000/svg\"><script>alert(1)</script><rect width=\"1\" height=\"1\"/></svg>";
    write(
        &base.join("index.md"),
        "![logo](img/logo.svg)\n\n<img src=\"img/raw.svg\">\n\n[source](img/logo.svg)\n\n![page](page.html) ![feed](feed.xml) ![big](big.svg)\n",
    );
    write(&base.join("img/logo.svg"), svg);
    write(&base.join("img/raw.svg"), svg);
    write(&base.join("page.html"), "<script>alert(1)</script>");
    write(&base.join("feed.xml"), "<?xml version=\"1.0\"?><feed/>");
    write(
        &base.join("big.svg"),
        &format!("<svg>{}</svg>", " ".repeat(1024 * 1024)),
    );

    let out = tempdir().unwrap();
    let theme = test_theme();
    export_bundle(&base.join("index.md"), base, out.path(), &opts(&theme)).unwrap();

    let index = fs::read_to_string(out.path().join("index.html")).unwrap();
    // Embedded SVGs are inlined, where an <img> never runs their script
    assert_eq!(
        index.matches("src=\"data:image/svg+xml,").count(),
        2,
        "{index}"
    );
    assert!(only_birta_scripts(&index));
    // A link to an SVG shows its source
    assert!(index.contains("href=\"img/logo.svg.html\""));
    let source = fs::read_to_string(out.path().join("img/logo.svg.html")).unwrap();
    let text: String = source
        .split('<')
        .map(|part| part.split_once('>').map_or(part, |(_, after)| after))
        .collect();
    assert!(only_birta_scripts(&source) && text.contains("&lt;script&gt;alert(1)"));
    for raw in [
        "img/logo.svg",
        "img/raw.svg",
        "page.html",
        "feed.xml",
        "big.svg",
    ] {
        assert!(!out.path().join(raw).exists(), "{raw} was copied raw");
    }
}

#[test]
fn bundle_copies_only_inert_assets() {
    let src = tempdir().unwrap();
    let base = src.path();
    write(
        &base.join("index.md"),
        "![a](payload) ![b](feed.rss) ![c](page.foo) ![d](doc.pdf) ![e](font.woff2) ![f](clip.mp4)\n\n<iframe src=\"logo.svg\"></iframe>\n\n![g](logo.svg?v=2) ![h](.hidden/x.svg)\n",
    );
    for name in ["payload", "feed.rss", "page.foo"] {
        write(&base.join(name), "<html><script>alert(1)</script></html>");
    }
    for name in ["doc.pdf", "font.woff2", "clip.mp4"] {
        fs::write(base.join(name), b"\0\x01binary").unwrap();
    }
    write(
        &base.join("logo.svg"),
        "<svg xmlns=\"http://www.w3.org/2000/svg\"/>",
    );
    write(
        &base.join(".hidden/x.svg"),
        "<svg xmlns=\"http://www.w3.org/2000/svg\"/>",
    );

    let out = tempdir().unwrap();
    let theme = test_theme();
    let result = export_bundle(&base.join("index.md"), base, out.path(), &opts(&theme)).unwrap();
    assert_eq!(result.assets, 3);
    for copied in ["doc.pdf", "font.woff2", "clip.mp4"] {
        assert!(out.path().join(copied).is_file(), "{copied}");
    }
    for skipped in ["payload", "feed.rss", "page.foo", "logo.svg", ".hidden"] {
        assert!(!out.path().join(skipped).exists(), "{skipped} was copied");
    }
    let index = fs::read_to_string(out.path().join("index.html")).unwrap();
    // The query is dropped and the SVG inlined; the hidden one is neither inlined nor copied
    assert_eq!(index.matches("src=\"data:image/svg+xml,").count(), 2);
    assert!(index.contains("frame-src https:"));
}

#[cfg(unix)]
#[test]
fn bundle_does_not_hang_on_a_fifo_named_like_an_svg() {
    let src = tempdir().unwrap();
    let base = src.path();
    write(&base.join("index.md"), "![x](x.svg)\n");
    let fifo = base.join("x.svg");
    let status = std::process::Command::new("mkfifo")
        .arg(&fifo)
        .status()
        .unwrap();
    assert!(status.success());
    let out = tempdir().unwrap();
    let theme = test_theme();
    let result = export_bundle(&base.join("index.md"), base, out.path(), &opts(&theme)).unwrap();
    assert_eq!((result.pages, result.assets), (1, 0));
}

#[test]
fn bundle_does_not_copy_text_behind_an_inert_extension() {
    let src = tempdir().unwrap();
    let base = src.path();
    write(
        &base.join("index.md"),
        "![a](font.woff2) ![b](clip.mov) ![c](bom.png) ![d](real.png)\n",
    );
    write(
        &base.join("font.woff2"),
        "<html><script>alert(1)</script></html>",
    );
    write(&base.join("clip.mov"), "  \n<svg onload=alert(1)>");
    write(&base.join("bom.png"), "\u{feff}<script>alert(1)</script>");
    fs::write(base.join("real.png"), PNG).unwrap();
    let out = tempdir().unwrap();
    let theme = test_theme();
    let result = export_bundle(&base.join("index.md"), base, out.path(), &opts(&theme)).unwrap();
    assert_eq!(result.assets, 1);
    assert!(out.path().join("real.png").is_file());
}
