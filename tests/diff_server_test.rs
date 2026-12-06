use std::path::{Path, PathBuf};
use std::time::Duration;

use futures_util::StreamExt;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::time::timeout;
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::Message;

fn options() -> birta::server::ServerOptions {
    let variant = || {
        Box::new(birta::theme::VariantData {
            css_vars: String::new(),
            syntax: None,
        })
    };
    birta::server::ServerOptions {
        port: 0,
        no_open: true,
        custom_css: None,
        font_css: None,
        theme: birta::theme::ResolvedTheme {
            name: "github".to_string(),
            variants: birta::theme::ThemeVariants::Both {
                light: variant(),
                dark: variant(),
            },
            active_variant: birta::theme::Variant::Dark,
        },
        enable_swap: false,
        enable_toggle: true,
        show_header: true,
        reading_mode: false,
        raw_mode: true,
        features: birta::render::Features::CLI,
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

async fn start_diff_server(old: &Path, new: &Path) -> u16 {
    let (old, new) = (old.to_path_buf(), new.to_path_buf());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let spec = birta::diff_input::DiffSpec {
            old: old.into(),
            new: new.into(),
            identical_note: None,
        };
        birta::server::start_diff(spec, birta_core::diff::Layout::Auto, listener, options())
            .await
            .unwrap();
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    port
}

async fn get(port: u16, path: &str) -> String {
    let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .unwrap();
    let request = format!("GET {path} HTTP/1.0\r\nHost: localhost\r\n\r\n");
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).await.unwrap();
    // A page carries its content as a JSON string; read it back as HTML
    response.replace("\\u003c", "<").replace("\\\"", "\"")
}

fn write_pair(dir: &Path, old: &str, new: &str) -> (PathBuf, PathBuf) {
    let (old_path, new_path) = (dir.join("old.md"), dir.join("new.md"));
    std::fs::write(&old_path, old).unwrap();
    std::fs::write(&new_path, new).unwrap();
    (old_path, new_path)
}

#[tokio::test]
async fn index_serves_the_diff_page() {
    let dir = tempfile::tempdir().unwrap();
    let (old, new) = write_pair(dir.path(), "# Title\n\nold line\n", "# Title\n\nnew line\n");
    let port = start_diff_server(&old, &new).await;

    let page = get(port, "/").await;
    assert!(page.starts_with("HTTP/1.0 200"), "{}", &page[..40]);
    assert!(page.contains("class=\"birta-diff\""));
    assert_eq!(page.matches("data-hunk=\"0\"").count(), 1);
    assert!(!page.contains("data-hunk=\"1\""));
    assert!(page.contains("<title>old.md \u{2194} new.md — birta</title>"));
    assert!(page.contains(".birta-diff"), "diff stylesheet is included");
    // --raw has nothing to show for a diff, so the page starts in preview
    assert!(page.contains("var INITIAL_VIEW = 'preview';"));
    assert!(page.contains("var DIFF_MODE = true;"));
}

#[tokio::test]
async fn dev_null_reads_as_an_empty_side() {
    let dir = tempfile::tempdir().unwrap();
    let new = dir.path().join("added.md");
    std::fs::write(&new, "# Added\n").unwrap();
    let port = start_diff_server(Path::new("/dev/null"), &new).await;

    let page = get(port, "/").await;
    assert!(page.contains("class=\"birta-diff\""));
    assert!(page.contains("Added"));
}

#[tokio::test]
async fn editing_a_side_pushes_a_fresh_diff() {
    let dir = tempfile::tempdir().unwrap();
    let (old, new) = write_pair(dir.path(), "# Title\n", "# Title\n\nfirst\n");
    let port = start_diff_server(&old, &new).await;

    let url = format!("ws://127.0.0.1:{port}/ws");
    let (mut ws, _) = connect_async(&url).await.expect("failed to connect");
    let _ = timeout(Duration::from_secs(5), ws.next())
        .await
        .expect("timed out on initial message");

    std::fs::write(&new, "# Title\n\nsecond edit\n").unwrap();

    let msg = timeout(Duration::from_secs(5), ws.next())
        .await
        .expect("timed out waiting for update")
        .expect("stream ended")
        .expect("ws error");
    let Message::Text(text) = msg else {
        panic!("expected text message, got {msg:?}");
    };
    let parsed: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(parsed["type"], "content");
    let html = parsed["html"].as_str().unwrap();
    assert!(
        html.contains("birta-diff") && html.contains("second"),
        "{html}"
    );

    // A reload gets the new diff too, not the one from startup
    assert!(get(port, "/").await.contains("second"));
}

#[tokio::test]
async fn a_revision_side_stays_fixed_while_the_file_reloads() {
    let dir = tempfile::tempdir().unwrap();
    let new = dir.path().join("notes.md");
    std::fs::write(&new, "# Title\n\nfirst\n").unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let spec = birta::diff_input::DiffSpec {
        old: birta::diff_input::DiffInput::Revision {
            label: "HEAD~1:notes.md".to_string(),
            text: "# Title\n\ncommitted\n".to_string(),
        },
        new: new.clone().into(),
        identical_note: None,
    };
    tokio::spawn(async move {
        birta::server::start_diff(spec, birta_core::diff::Layout::Auto, listener, options())
            .await
            .unwrap();
    });
    tokio::time::sleep(Duration::from_millis(100)).await;

    let page = get(port, "/").await;
    assert!(page.contains("HEAD~1:notes.md") && page.contains("committed"));

    let url = format!("ws://127.0.0.1:{port}/ws");
    let (mut ws, _) = connect_async(&url).await.expect("failed to connect");
    let _ = timeout(Duration::from_secs(5), ws.next()).await.unwrap();

    std::fs::write(&new, "# Title\n\nsecond\n").unwrap();
    let html = next_content(&mut ws).await;
    assert!(
        html.contains("committed") && html.contains("second"),
        "{html}"
    );
}

#[tokio::test]
async fn a_variant_switch_re_diffs_the_files() {
    use futures_util::SinkExt;

    let dir = tempfile::tempdir().unwrap();
    let (old, new) = write_pair(dir.path(), "# Title\n", "# Title\n\nadded\n");
    let port = start_diff_server(&old, &new).await;

    let url = format!("ws://127.0.0.1:{port}/ws");
    let (mut ws, _) = connect_async(&url).await.expect("failed to connect");
    let _ = timeout(Duration::from_secs(5), ws.next())
        .await
        .expect("timed out on initial message");

    let switch = r#"{"type":"variant_change","variant":"light"}"#;
    ws.send(Message::Text(switch.into())).await.unwrap();

    let msg = timeout(Duration::from_secs(5), ws.next())
        .await
        .expect("timed out waiting for theme update")
        .expect("stream ended")
        .expect("ws error");
    let Message::Text(text) = msg else {
        panic!("expected text message, got {msg:?}");
    };
    let parsed: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(parsed["type"], "theme_update");
    let html = parsed["html"].as_str().unwrap();
    assert!(
        html.contains("birta-diff") && html.contains("added"),
        "{html}"
    );
}

async fn next_content(
    ws: &mut (impl StreamExt<Item = Result<Message, impl std::fmt::Debug>> + Unpin),
) -> String {
    let msg = timeout(Duration::from_secs(5), ws.next())
        .await
        .expect("timed out waiting for update")
        .expect("stream ended")
        .expect("ws error");
    let Message::Text(text) = msg else {
        panic!("expected text message, got {msg:?}");
    };
    let parsed: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(parsed["type"], "content");
    parsed["html"].as_str().unwrap().to_string()
}

#[tokio::test]
async fn saves_by_rename_and_edits_to_old_are_picked_up() {
    let dir = tempfile::tempdir().unwrap();
    let (old, new) = write_pair(dir.path(), "# Title\n", "# Title\n\nfirst\n");
    let port = start_diff_server(&old, &new).await;

    let url = format!("ws://127.0.0.1:{port}/ws");
    let (mut ws, _) = connect_async(&url).await.expect("failed to connect");
    let _ = timeout(Duration::from_secs(5), ws.next()).await.unwrap();

    // Editors that save atomically write a temp file and rename it over the original
    let temp = dir.path().join(".new.md.swp");
    std::fs::write(&temp, "# Title\n\nrenamed in\n").unwrap();
    std::fs::rename(&temp, &new).unwrap();
    let html = next_content(&mut ws).await;
    assert!(html.contains("renamed in"), "{html}");

    std::fs::write(&old, "# Old title\n").unwrap();
    let html = next_content(&mut ws).await;
    assert!(html.contains("Old title"), "{html}");
}

#[tokio::test]
async fn diff_mode_serves_no_files() {
    let dir = tempfile::tempdir().unwrap();
    let (old, new) = write_pair(dir.path(), "a\n", "b\n");
    std::fs::write(dir.path().join("photo.png"), b"fake").unwrap();
    let port = start_diff_server(&old, &new).await;

    for path in ["/local/photo.png", "/view/old.md", "/render/old.md"] {
        let response = get(port, path).await;
        assert!(
            response.starts_with("HTTP/1.0 404"),
            "{path}: {}",
            &response[..20]
        );
    }
}

#[tokio::test]
async fn one_save_sends_one_diff() {
    let dir = tempfile::tempdir().unwrap();
    let (old, new) = write_pair(dir.path(), "# Title\n", "# Title\n\nfirst\n");
    let port = start_diff_server(&old, &new).await;

    let url = format!("ws://127.0.0.1:{port}/ws");
    let (mut ws, _) = connect_async(&url).await.expect("failed to connect");
    let _ = timeout(Duration::from_secs(5), ws.next()).await.unwrap();

    std::fs::read_to_string(&new).unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    let read_only = tokio::time::timeout_at(deadline, ws.next()).await;
    assert!(read_only.is_err(), "a read sent an update");

    std::fs::write(&new, "# Title\n\nsecond\n").unwrap();
    let mut count = 0;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while let Ok(Some(Ok(_))) = tokio::time::timeout_at(deadline, ws.next()).await {
        count += 1;
    }
    assert_eq!(count, 1, "{count} updates for one save");
}

async fn start_folder_diff_server(old: &Path, new: &Path) -> u16 {
    let spec =
        birta::diff_input::DiffSpec::from_args(&[old.to_path_buf(), new.to_path_buf()]).unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        birta::server::start_diff(spec, birta_core::diff::Layout::Auto, listener, options())
            .await
            .unwrap();
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    port
}

/// Writes `files` under `dir`, creating parent folders.
fn tree(dir: &Path, files: &[(&str, &str)]) {
    for (path, text) in files {
        let path = dir.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
}

/// Old and new folders with one added, one removed, two changed and one unchanged file.
fn folder_pair() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let (old, new) = (dir.path().join("old"), dir.path().join("new"));
    tree(
        &old,
        &[
            ("README.md", "# Readme\n\nold words\n"),
            ("docs/guide.md", "# Guide\n\nstep one\n"),
            ("docs/removed.md", "# Removed\n"),
            ("docs/same.md", "# Same\n"),
        ],
    );
    tree(
        &new,
        &[
            ("README.md", "# Readme\n\nnew words\n"),
            ("docs/guide.md", "# Guide\n\nstep two\n"),
            ("docs/added.md", "# Added\n"),
            ("docs/same.md", "# Same\n"),
        ],
    );
    (dir, old, new)
}

/// Polls `/` until the worker has rendered every card.
async fn rendered_page(port: u16) -> String {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let page = get(port, "/").await;
        if !page.contains("data-pending>") {
            return page;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "still pending: {page}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test]
async fn a_folder_diff_serves_one_card_per_changed_file() {
    let (_dir, old, new) = folder_pair();
    let port = start_folder_diff_server(&old, &new).await;

    let page = get(port, "/").await;
    assert!(page.starts_with("HTTP/1.0 200"), "{}", &page[..40]);
    assert!(page.contains("class=\"birta-files\" data-files=\"4\""));
    assert!(page.contains("var FOLDER_DIFF = true;"));
    assert!(page.contains("var DIFF_MODE = true;"));
    assert!(
        page.contains(".birta-files .birta-file-head {"),
        "folder stylesheet is included"
    );
    assert!(page.contains("<title>old \u{2194} new — birta</title>"));

    let page = rendered_page(port).await;
    assert_eq!(page.matches("<details class=\"birta-file\"").count(), 4);
    assert!(page.contains("class=\"birta-diff\""));
    assert!(!page.contains("same.md"), "an unchanged file gets no card");
}

#[tokio::test]
async fn a_file_diff_is_not_a_folder_page() {
    let dir = tempfile::tempdir().unwrap();
    let (old, new) = write_pair(dir.path(), "a\n", "b\n");
    let port = start_diff_server(&old, &new).await;

    let page = get(port, "/").await;
    assert!(page.contains("var FOLDER_DIFF = false;"));
    assert!(!page.contains(".birta-files .birta-file-head {"));
}

#[tokio::test]
async fn folder_mode_serves_no_files() {
    let (_dir, old, new) = folder_pair();
    std::fs::write(new.join("photo.png"), b"fake").unwrap();
    let port = start_folder_diff_server(&old, &new).await;

    for path in ["/local/photo.png", "/view/README.md", "/render/README.md"] {
        let response = get(port, path).await;
        assert!(
            response.starts_with("HTTP/1.0 404"),
            "{path}: {}",
            &response[..20]
        );
    }
}

#[tokio::test]
async fn a_github_variant_switch_in_a_folder_diff_re_renders_nothing() {
    use futures_util::SinkExt;

    let (_dir, old, new) = folder_pair();
    let port = start_folder_diff_server(&old, &new).await;
    rendered_page(port).await;

    let url = format!("ws://127.0.0.1:{port}/ws");
    let (mut ws, _) = connect_async(&url).await.expect("failed to connect");
    let greeting = next_content(&mut ws).await;
    assert!(!greeting.contains("data-pending"), "{greeting}");

    let switch = r#"{"type":"variant_change","variant":"light"}"#;
    ws.send(Message::Text(switch.into())).await.unwrap();

    let msg = timeout(Duration::from_secs(5), ws.next())
        .await
        .expect("timed out waiting for theme update")
        .expect("stream ended")
        .expect("ws error");
    let Message::Text(text) = msg else {
        panic!("expected text message, got {msg:?}");
    };
    let parsed: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(parsed["type"], "theme_update");
    assert_eq!(parsed["html"].as_str().unwrap(), greeting);

    let quiet = timeout(Duration::from_secs(1), ws.next()).await;
    assert!(quiet.is_err(), "a variant switch sent {quiet:?}");
}

#[tokio::test]
async fn hostile_file_names_are_escaped() {
    let (_dir, old, new) = folder_pair();
    tree(&new, &[("<img src=x onerror=alert(1)>.md", "# Hostile\n")]);
    let port = start_folder_diff_server(&old, &new).await;

    for page in [get(port, "/").await, rendered_page(port).await] {
        assert!(!page.contains("<img src=x"), "{page}");
        assert!(page.contains("&lt;img src=x onerror=alert(1)&gt;.md"));
    }
}

type Ws =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// Connects once every card has rendered; returns the socket and its greeting page.
async fn folder_ws(port: u16) -> (Ws, String) {
    rendered_page(port).await;
    let url = format!("ws://127.0.0.1:{port}/ws");
    let (mut ws, _) = connect_async(&url).await.expect("failed to connect");
    let greeting = next_content(&mut ws).await;
    // Let the watcher's wakes from the first render pass
    tokio::time::sleep(Duration::from_millis(500)).await;
    (ws, greeting)
}

/// Every `content` page that arrives within `window`.
async fn contents_within(ws: &mut Ws, window: Duration) -> Vec<String> {
    let deadline = tokio::time::Instant::now() + window;
    let mut pages = Vec::new();
    while let Ok(msg) = tokio::time::timeout_at(deadline, ws.next()).await {
        let msg = msg.expect("stream ended").expect("ws error");
        let Message::Text(text) = msg else {
            continue;
        };
        let parsed: serde_json::Value = serde_json::from_str(&text).unwrap();
        if parsed["type"] == "content" {
            pages.push(parsed["html"].as_str().unwrap().to_string());
        }
    }
    pages
}

/// The number in a page's "N files changed" summary, or 0 when it has none.
fn changed_count(page: &str) -> usize {
    let Some(end) = page
        .find(" files changed")
        .or_else(|| page.find(" file changed"))
    else {
        return 0;
    };
    let digits = page[..end]
        .bytes()
        .rev()
        .take_while(u8::is_ascii_digit)
        .count();
    page[end - digits..end].parse().unwrap_or(0)
}

/// Every `content` page up to and including the first that passes `done`.
async fn contents_until(ws: &mut Ws, done: impl Fn(&str) -> bool) -> Vec<String> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    let mut pages = Vec::new();
    loop {
        let msg = tokio::time::timeout_at(deadline, ws.next())
            .await
            .unwrap_or_else(|_| panic!("no finished page after {} pages", pages.len()))
            .expect("stream ended")
            .expect("ws error");
        let Message::Text(text) = msg else {
            continue;
        };
        let parsed: serde_json::Value = serde_json::from_str(&text).unwrap();
        if parsed["type"] == "content" {
            let page = parsed["html"].as_str().unwrap().to_string();
            let finished = done(&page);
            pages.push(page);
            if finished {
                return pages;
            }
        }
    }
}

/// Waits for a `content` page that passes `done`, which file events may take a while to bring.
async fn content_until(ws: &mut Ws, done: impl Fn(&str) -> bool) -> String {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let mut last = String::new();
    loop {
        let Ok(msg) = tokio::time::timeout_at(deadline, ws.next()).await else {
            panic!("no matching page arrived; the last one was: {last}");
        };
        let Message::Text(text) = msg.expect("stream ended").expect("ws error") else {
            continue;
        };
        let parsed: serde_json::Value = serde_json::from_str(&text).unwrap();
        if parsed["type"] != "content" {
            continue;
        }
        last = parsed["html"].as_str().unwrap().to_string();
        if done(&last) {
            return last;
        }
    }
}

/// Each card's path (its `aria-label`) with its status and `data-rev`.
fn cards(page: &str) -> std::collections::BTreeMap<String, (String, String)> {
    let attr = |card: &str, name: &str| {
        let start = card.find(&format!("{name}=\"")).unwrap() + name.len() + 2;
        card[start..start + card[start..].find('"').unwrap()].to_string()
    };
    page.split("<details class=\"birta-file\"")
        .skip(1)
        .map(|card| {
            let head = &card[..card.find('>').unwrap()];
            (
                attr(head, "aria-label"),
                (attr(head, "data-status"), attr(head, "data-rev")),
            )
        })
        .collect()
}

fn status_of(page: &str, path: &str) -> Option<String> {
    cards(page).remove(path).map(|(status, _)| status)
}

#[tokio::test]
async fn one_write_in_a_folder_sends_one_update_for_its_card() {
    let (_dir, old, new) = folder_pair();
    let port = start_folder_diff_server(&old, &new).await;
    let (mut ws, greeting) = folder_ws(port).await;

    std::fs::write(new.join("docs/guide.md"), "# Guide\n\nstep three\n").unwrap();
    let pages = contents_within(&mut ws, Duration::from_secs(3)).await;
    assert_eq!(pages.len(), 1, "{} updates for one write", pages.len());
    assert!(pages[0].contains("three"), "{}", pages[0]);

    let (before, after) = (cards(&greeting), cards(&pages[0]));
    assert_eq!(
        before.keys().collect::<Vec<_>>(),
        after.keys().collect::<Vec<_>>()
    );
    for (path, (_, rev)) in &before {
        let moved = after[path].1 != *rev;
        assert_eq!(moved, path == "docs/guide.md", "{path}");
    }
}

#[tokio::test]
async fn a_file_in_a_new_folder_gets_a_card() {
    let (_dir, old, new) = folder_pair();
    let port = start_folder_diff_server(&old, &new).await;
    let (mut ws, _) = folder_ws(port).await;

    std::fs::create_dir(new.join("sub")).unwrap();
    std::fs::write(new.join("sub/x.md"), "# Fresh\n").unwrap();
    let page = content_until(&mut ws, |page| {
        status_of(page, "sub/x.md").as_deref() == Some("added") && !page.contains("data-pending")
    })
    .await;
    assert!(page.contains("Fresh"), "{page}");
}

#[tokio::test]
async fn deleting_a_file_removes_or_drops_its_card() {
    let (_dir, old, new) = folder_pair();
    let port = start_folder_diff_server(&old, &new).await;
    let (mut ws, _) = folder_ws(port).await;

    // Still in old, so removed; added.md was only in new, so it has no card at all
    std::fs::remove_file(new.join("docs/guide.md")).unwrap();
    std::fs::remove_file(new.join("docs/added.md")).unwrap();
    content_until(&mut ws, |page| {
        status_of(page, "docs/guide.md").as_deref() == Some("removed")
            && status_of(page, "docs/added.md").is_none()
            && !page.contains("data-pending")
    })
    .await;
}

#[tokio::test]
async fn moving_a_folder_removes_and_adds_its_cards() {
    let (_dir, old, new) = folder_pair();
    let port = start_folder_diff_server(&old, &new).await;
    let (mut ws, _) = folder_ws(port).await;

    std::fs::rename(new.join("docs"), new.join("docs2")).unwrap();
    let page = content_until(&mut ws, |page| {
        status_of(page, "docs2/guide.md").is_some() && !page.contains("data-pending")
    })
    .await;
    let statuses: Vec<(String, String)> = cards(&page)
        .into_iter()
        .map(|(path, (status, _))| (path, status))
        .collect();
    let expected = [
        ("README.md", "changed"),
        ("docs/guide.md", "removed"),
        ("docs/removed.md", "removed"),
        ("docs/same.md", "removed"),
        ("docs2/added.md", "added"),
        ("docs2/guide.md", "added"),
        ("docs2/same.md", "added"),
    ]
    .map(|(path, status)| (path.to_string(), status.to_string()));
    assert_eq!(statuses, expected);
}

#[tokio::test]
async fn saves_that_replace_a_file_in_a_folder_are_picked_up() {
    let (_dir, old, new) = folder_pair();
    let port = start_folder_diff_server(&old, &new).await;
    let (mut ws, _) = folder_ws(port).await;
    let guide = new.join("docs/guide.md");

    // Editors that save atomically write a temp file and rename it over the original
    let temp = new.join("docs/.guide.md.tmp");
    std::fs::write(&temp, "# Guide\n\nrenamed in\n").unwrap();
    std::fs::rename(&temp, &guide).unwrap();
    content_until(&mut ws, |page| page.contains("renamed in")).await;

    std::fs::remove_file(&guide).unwrap();
    std::fs::write(&guide, "# Guide\n\nrecreated\n").unwrap();
    content_until(&mut ws, |page| {
        page.contains("recreated") && status_of(page, "docs/guide.md").as_deref() == Some("changed")
    })
    .await;

    // `mv` keeps the draft's old mtime; same length, so only ctime tells
    let draft = new.join("draft.txt");
    std::fs::write(&draft, "# Guide\n\nrecreatex\n").unwrap();
    let past = std::time::SystemTime::now() - Duration::from_secs(3600);
    std::fs::File::options()
        .write(true)
        .open(&draft)
        .unwrap()
        .set_modified(past)
        .unwrap();
    std::fs::rename(&draft, &guide).unwrap();
    content_until(&mut ws, |page| page.contains("recreatex")).await;
}

#[tokio::test]
async fn editor_swap_and_backup_files_send_nothing() {
    let (_dir, old, new) = folder_pair();
    let port = start_folder_diff_server(&old, &new).await;
    let (mut ws, _) = folder_ws(port).await;

    // A hidden swap file is never counted, however long it lives
    let swap = new.join("docs/.x.md.swp");
    std::fs::write(&swap, "swap").unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    std::fs::remove_file(&swap).unwrap();
    // A backup file is an "other file", so it shows in the count only if it outlives a wake
    let backup = new.join("docs/x.md~");
    std::fs::write(&backup, "# backup\n").unwrap();
    std::fs::remove_file(&backup).unwrap();
    let pages = contents_within(&mut ws, Duration::from_secs(3)).await;
    assert!(pages.is_empty(), "swap files sent {} updates", pages.len());
}

#[tokio::test]
async fn a_burst_of_writes_sends_few_updates() {
    let dir = tempfile::tempdir().unwrap();
    let (old, new) = (dir.path().join("old"), dir.path().join("new"));
    for i in 0..300 {
        let name = format!("note{i:03}.md");
        let text = format!("# Note {i}\n");
        tree(&old, &[(name.as_str(), text.as_str())]);
        tree(&new, &[(name.as_str(), text.as_str())]);
    }
    let port = start_folder_diff_server(&old, &new).await;
    let (mut ws, greeting) = folder_ws(port).await;
    assert!(greeting.contains("No differences"), "{greeting}");

    let started = std::time::Instant::now();
    // Off the runtime thread, which also runs the server and must keep draining pages
    let writes = tokio::task::spawn_blocking({
        let new = new.clone();
        move || {
            for i in 0..300 {
                std::fs::write(
                    new.join(format!("note{i:03}.md")),
                    format!("# Note {i}\n\nedited\n"),
                )
                .unwrap();
            }
        }
    });
    let pages = contents_until(&mut ws, |page| {
        page.contains("300 files changed") && !page.contains("data-pending")
    })
    .await;
    let took = started.elapsed();
    writes.await.unwrap();
    // Pages follow the debounce windows and render seconds a burst spans, never its files
    let allowed = took.as_millis() as usize / 50 + 5;
    assert!(
        pages.len() <= allowed,
        "{} updates in the {took:?} a burst took; at most {allowed} expected",
        pages.len()
    );
    let counts: Vec<usize> = pages.iter().map(|page| changed_count(page)).collect();
    assert!(
        counts.windows(2).all(|pair| pair[0] <= pair[1]),
        "an update went backwards: {counts:?}"
    );
    let finished: Vec<usize> = pages
        .iter()
        .zip(&counts)
        .filter(|(page, _)| !page.contains("data-pending"))
        .map(|(_, count)| *count)
        .collect();
    assert!(
        finished.windows(2).all(|pair| pair[0] < pair[1]),
        "a finished page was sent twice: {finished:?}"
    );
    let last = pages.last().unwrap();
    assert!(last.contains("300 files changed"), "{last}");
    assert!(!last.contains("data-pending"));

    // Still connected: a later edit still arrives
    std::fs::write(new.join("note000.md"), "# Note 0\n\nagain\n").unwrap();
    content_until(&mut ws, |page| page.contains("again")).await;
}

#[cfg(unix)]
#[tokio::test]
async fn editing_a_linked_file_outside_the_folder_sends_an_update() {
    // `git difftool -d` links the working-tree side's files back into the repository
    let dir = tempfile::tempdir().unwrap();
    let (old, new, repo) = (
        dir.path().join("left"),
        dir.path().join("right"),
        dir.path().join("repo"),
    );
    tree(&old, &[("notes.md", "# Notes\n\nold\n")]);
    tree(&repo, &[("notes.md", "# Notes\n\nworking\n")]);
    std::fs::create_dir(&new).unwrap();
    std::os::unix::fs::symlink(repo.join("notes.md"), new.join("notes.md")).unwrap();
    let port = start_folder_diff_server(&old, &new).await;
    let (mut ws, greeting) = folder_ws(port).await;
    assert!(greeting.contains("working"), "{greeting}");

    std::fs::write(repo.join("notes.md"), "# Notes\n\nedited in the repo\n").unwrap();
    let pages = contents_within(&mut ws, Duration::from_secs(3)).await;
    assert_eq!(pages.len(), 1, "{} updates for one write", pages.len());
    assert!(pages[0].contains("edited in the repo"), "{}", pages[0]);
}

#[tokio::test]
async fn removing_a_root_freezes_the_page_with_its_cards() {
    let (_dir, old, new) = folder_pair();
    let port = start_folder_diff_server(&old, &new).await;
    let (mut ws, greeting) = folder_ws(port).await;

    std::fs::remove_dir_all(&old).unwrap();
    let page = content_until(&mut ws, |page| page.contains("birta-files-banner")).await;
    assert!(
        page.contains("old no longer exists; showing the last comparison."),
        "{page}"
    );
    assert_eq!(cards(&page), cards(&greeting));
}

#[tokio::test]
async fn un_ignoring_a_folder_shows_its_files() {
    let (_dir, old, new) = folder_pair();
    let status = std::process::Command::new("git")
        .args(["init", "-q"])
        .current_dir(&new)
        .status()
        .unwrap();
    assert!(status.success());
    tree(
        &new,
        &[(".gitignore", "drafts/\n"), ("drafts/idea.md", "# Idea\n")],
    );
    let port = start_folder_diff_server(&old, &new).await;
    let (mut ws, greeting) = folder_ws(port).await;
    assert!(!greeting.contains("drafts/idea.md"), "{greeting}");

    std::fs::write(new.join(".gitignore"), "scratch/\n").unwrap();
    content_until(&mut ws, |page| {
        status_of(page, "drafts/idea.md").as_deref() == Some("added")
            && !page.contains("data-pending")
    })
    .await;
}

/// Runs git in `dir` with no user or system config.
fn git_in(dir: &Path, args: &[&str]) {
    let status = std::process::Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@t"])
        .args(["-c", "commit.gpgsign=false"])
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .status()
        .unwrap();
    assert!(status.success(), "git {args:?}");
}

/// A repo whose `docs/guide.md` changed in its last commit; `docs/same.md` did not.
fn docs_repo() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let docs = dir.path().join("docs");
    tree(
        &docs,
        &[
            ("guide.md", "# Guide\n\nstep one\n"),
            ("same.md", "# Same\n"),
            ("sub/deep.md", "# Deep\n"),
        ],
    );
    git_in(dir.path(), &["init", "-q"]);
    git_in(dir.path(), &["add", "."]);
    git_in(dir.path(), &["commit", "-qm", "one"]);
    std::fs::write(docs.join("guide.md"), "# Guide\n\nstep two\n").unwrap();
    git_in(dir.path(), &["commit", "-qam", "two"]);
    (dir, docs)
}

async fn start_spec_server(args: &[PathBuf]) -> u16 {
    let spec = birta::diff_input::DiffSpec::from_args(args).unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        birta::server::start_diff(spec, birta_core::diff::Layout::Auto, listener, options())
            .await
            .unwrap();
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    port
}

#[tokio::test]
async fn a_folder_at_a_revision_stays_fixed_while_the_folder_reloads() {
    let (_repo, docs) = docs_repo();
    let old = PathBuf::from(format!("HEAD~1:{}", docs.display()));
    let port = start_spec_server(&[old, docs.clone()]).await;

    let page = get(port, "/").await;
    assert!(page.contains("var FOLDER_DIFF = true;"));
    let label = format!("HEAD~1:{}", docs.display());
    assert!(page.contains(&format!("<title>{label} \u{2194} docs — birta</title>")));
    let (mut ws, greeting) = folder_ws(port).await;
    assert_eq!(cards(&greeting).len(), 1, "{greeting}");
    assert_eq!(status_of(&greeting, "guide.md").as_deref(), Some("changed"));
    assert!(
        greeting.contains("one") && greeting.contains("two"),
        "{greeting}"
    );

    std::fs::write(docs.join("sub/deep.md"), "# Deeper\n").unwrap();
    let page = content_until(&mut ws, |page| {
        status_of(page, "sub/deep.md").as_deref() == Some("changed")
            && !page.contains("data-pending")
    })
    .await;
    assert_eq!(cards(&page)["guide.md"], cards(&greeting)["guide.md"]);

    std::fs::write(docs.join("sub/deep.md"), "# Deep\n").unwrap();
    content_until(&mut ws, |page| status_of(page, "sub/deep.md").is_none()).await;
}

#[tokio::test]
async fn one_folder_against_head_shows_untracked_files_and_leaves_ignored_ones_out() {
    let (repo, docs) = docs_repo();
    git_in(repo.path(), &["reset", "-q", "--hard", "HEAD~1"]);
    tree(
        &docs,
        &[
            (".gitignore", "same.md\nscratch.md\n"),
            ("scratch.md", "# Scratch\n"),
            ("new.md", "# New\n"),
        ],
    );
    let port = start_spec_server(std::slice::from_ref(&docs)).await;

    let page = rendered_page(port).await;
    let cards = cards(&page);
    assert_eq!(
        cards.keys().map(String::as_str).collect::<Vec<_>>(),
        ["new.md"],
        "{page}"
    );
    assert_eq!(status_of(&page, "new.md").as_deref(), Some("added"));
    assert!(page.contains(&format!("HEAD:{}", docs.display())), "{page}");
}
