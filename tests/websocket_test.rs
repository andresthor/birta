use std::io::Write;
use std::time::Duration;

use futures_util::StreamExt;
use tempfile::Builder as TempBuilder;
use tempfile::NamedTempFile;
use tokio::time::timeout;
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

async fn start_server(tmpfile: &NamedTempFile) -> u16 {
    let path = tmpfile.path().to_path_buf();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();

    tokio::spawn(async move {
        let theme = birta::theme::ResolvedTheme {
            name: "github".to_string(),
            variants: birta::theme::ThemeVariants::Both {
                light: Box::new(birta::theme::VariantData {
                    css_vars: String::new(),
                    syntax: None,
                }),
                dark: Box::new(birta::theme::VariantData {
                    css_vars: String::new(),
                    syntax: None,
                }),
            },
            active_variant: birta::theme::Variant::Dark,
        };
        let opts = birta::server::ServerOptions {
            port: 0,
            no_open: true,
            custom_css: None,
            font_css: None,
            theme,
            enable_swap: false,
            enable_toggle: true,
            show_header: true,
            reading_mode: false,
            raw_mode: false,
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
        };
        birta::server::start(path, listener, opts).await.unwrap();
    });

    // Wait for server to be ready
    tokio::time::sleep(Duration::from_millis(100)).await;
    port
}

#[tokio::test]
async fn ws_sends_initial_html_on_connect() {
    let mut tmpfile = TempBuilder::new().suffix(".md").tempfile().unwrap();
    write!(tmpfile, "# Initial").unwrap();
    tmpfile.flush().unwrap();

    let port = start_server(&tmpfile).await;

    let url = format!("ws://127.0.0.1:{port}/ws");
    let (mut ws, _) = connect_async(&url).await.expect("failed to connect");

    let msg = timeout(Duration::from_secs(5), ws.next())
        .await
        .expect("timed out")
        .expect("stream ended")
        .expect("ws error");

    if let Message::Text(text) = msg {
        // Messages are now JSON
        let parsed: serde_json::Value = serde_json::from_str(&text).expect("expected JSON");
        assert_eq!(parsed["type"], "content");
        assert!(
            parsed["html"].as_str().unwrap().contains("Initial"),
            "initial WS message should contain rendered content"
        );
    } else {
        panic!("expected text message, got {msg:?}");
    }
}

#[tokio::test]
async fn ws_sends_update_on_file_change() {
    let mut tmpfile = TempBuilder::new().suffix(".md").tempfile().unwrap();
    write!(tmpfile, "# Before").unwrap();
    tmpfile.flush().unwrap();

    let port = start_server(&tmpfile).await;

    let url = format!("ws://127.0.0.1:{port}/ws");
    let (mut ws, _) = connect_async(&url).await.expect("failed to connect");

    // Consume initial message
    let _ = timeout(Duration::from_secs(5), ws.next())
        .await
        .expect("timed out on initial message");

    // Modify the file
    std::fs::write(tmpfile.path(), "# After change").unwrap();

    // Wait for the update
    let msg = timeout(Duration::from_secs(5), ws.next())
        .await
        .expect("timed out waiting for update")
        .expect("stream ended")
        .expect("ws error");

    if let Message::Text(text) = msg {
        let parsed: serde_json::Value = serde_json::from_str(&text).expect("expected JSON");
        assert_eq!(parsed["type"], "content");
        assert!(
            parsed["html"].as_str().unwrap().contains("After change"),
            "update should contain new content"
        );
    } else {
        panic!("expected text message, got {msg:?}");
    }
}

/// Counts `content` messages until `quiet` passes.
async fn count_content(
    ws: &mut (impl StreamExt<Item = Result<Message, impl std::fmt::Debug>> + Unpin),
    quiet: Duration,
) -> usize {
    let deadline = tokio::time::Instant::now() + quiet;
    let mut count = 0;
    while let Ok(Some(Ok(Message::Text(text)))) = tokio::time::timeout_at(deadline, ws.next()).await
    {
        let parsed: serde_json::Value = serde_json::from_str(&text).unwrap();
        if parsed["type"] == "content" {
            count += 1;
        }
    }
    count
}

/// A file last changed before the server started, as in normal use.
///
/// Its own directory keeps other tests' writes out of the watch. The pause
/// clears the watcher's one-second slack, since ctime can't be set back.
async fn settled_file(content: &str) -> (tempfile::TempDir, NamedTempFile) {
    let dir = tempfile::tempdir().unwrap();
    let mut tmpfile = TempBuilder::new().suffix(".md").tempfile_in(&dir).unwrap();
    write!(tmpfile, "{content}").unwrap();
    tmpfile.flush().unwrap();
    tokio::time::sleep(Duration::from_millis(1500)).await;
    (dir, tmpfile)
}

#[tokio::test]
async fn one_write_sends_one_update() {
    let (_dir, tmpfile) = settled_file("# Before").await;
    let port = start_server(&tmpfile).await;
    let url = format!("ws://127.0.0.1:{port}/ws");
    let (mut ws, _) = connect_async(&url).await.expect("failed to connect");
    let _ = timeout(Duration::from_secs(5), ws.next()).await.unwrap();

    std::fs::write(tmpfile.path(), "# After").unwrap();

    let count = count_content(&mut ws, Duration::from_secs(3)).await;
    assert_eq!(count, 1, "{count} updates for one write");
}

#[tokio::test]
async fn reading_the_file_sends_no_update() {
    let (_dir, tmpfile) = settled_file("# Untouched").await;
    let port = start_server(&tmpfile).await;
    let url = format!("ws://127.0.0.1:{port}/ws");
    let (mut ws, _) = connect_async(&url).await.expect("failed to connect");
    let _ = timeout(Duration::from_secs(5), ws.next()).await.unwrap();

    std::fs::read_to_string(tmpfile.path()).unwrap();

    let count = count_content(&mut ws, Duration::from_secs(3)).await;
    assert_eq!(count, 0, "a read sent {count} updates");
}

#[tokio::test]
async fn replacing_with_an_older_file_sends_an_update() {
    let (dir, tmpfile) = settled_file("# Current").await;
    let port = start_server(&tmpfile).await;
    let url = format!("ws://127.0.0.1:{port}/ws");
    let (mut ws, _) = connect_async(&url).await.expect("failed to connect");
    let _ = timeout(Duration::from_secs(5), ws.next()).await.unwrap();

    // `mv` keeps the draft's old mtime
    let draft = dir.path().join("draft.txt");
    std::fs::write(&draft, "# Draft").unwrap();
    let past = std::time::SystemTime::now() - Duration::from_secs(3600);
    std::fs::File::options()
        .write(true)
        .open(&draft)
        .unwrap()
        .set_modified(past)
        .unwrap();
    std::fs::rename(&draft, tmpfile.path()).unwrap();

    let count = count_content(&mut ws, Duration::from_secs(3)).await;
    assert_eq!(count, 1, "{count} updates for one replace");
}

async fn connect_with(port: u16, origin: Option<&str>, host: Option<&str>) -> Result<(), String> {
    let mut request = format!("ws://127.0.0.1:{port}/ws")
        .into_client_request()
        .unwrap();
    if let Some(origin) = origin {
        request
            .headers_mut()
            .insert("origin", origin.parse().unwrap());
    }
    if let Some(host) = host {
        request.headers_mut().insert("host", host.parse().unwrap());
    }
    match connect_async(request).await {
        Ok(_) => Ok(()),
        Err(tokio_tungstenite::tungstenite::Error::Http(response)) => {
            Err(format!("HTTP {}", response.status().as_u16()))
        }
        Err(other) => Err(other.to_string()),
    }
}

#[tokio::test]
async fn ws_accepts_same_origin_and_originless_upgrades() {
    let tmpfile = TempBuilder::new().suffix(".md").tempfile().unwrap();
    let port = start_server(&tmpfile).await;
    let local = format!("127.0.0.1:{port}");
    let tailnet = "urdur.narwhal-halfbeak.ts.net:8445";

    connect_with(port, None, None).await.expect("no Origin");
    connect_with(port, Some(&format!("http://{local}")), None)
        .await
        .expect("localhost origin");
    // Tailscale Serve forwards the public Host with the page's Origin
    connect_with(port, Some(&format!("https://{tailnet}")), Some(tailnet))
        .await
        .expect("tailnet origin");
}

#[tokio::test]
async fn ws_rejects_cross_origin_upgrades() {
    let tmpfile = TempBuilder::new().suffix(".md").tempfile().unwrap();
    let port = start_server(&tmpfile).await;

    let err = connect_with(port, Some("https://evil.example"), None)
        .await
        .expect_err("foreign origin must be refused");
    assert_eq!(err, "HTTP 403");
}

async fn next_content(
    ws: &mut (impl StreamExt<Item = Result<Message, impl std::fmt::Debug>> + Unpin),
) -> serde_json::Value {
    let msg = timeout(Duration::from_secs(5), ws.next())
        .await
        .expect("timed out")
        .expect("stream ended")
        .expect("ws error");
    let Message::Text(text) = msg else {
        panic!("expected text message, got {msg:?}");
    };
    serde_json::from_str(&text).expect("expected JSON")
}

#[tokio::test]
async fn a_text_file_opens_as_code_and_reloads_live() {
    let mut tmpfile = TempBuilder::new()
        .prefix("conf")
        .suffix(".toml")
        .tempfile()
        .unwrap();
    writeln!(tmpfile, "name = \"before\"").unwrap();
    tmpfile.flush().unwrap();

    let port = start_server(&tmpfile).await;
    let (mut ws, _) = connect_async(format!("ws://127.0.0.1:{port}/ws"))
        .await
        .expect("failed to connect");

    let initial = next_content(&mut ws).await;
    assert_eq!(initial["html"], "", "a text file has no rendered view");
    assert!(initial["source"].as_str().unwrap().contains("before"));

    std::fs::write(tmpfile.path(), "name = \"<script>after</script>\"\n").unwrap();
    let update = next_content(&mut ws).await;
    let source = update["source"].as_str().unwrap();
    assert!(
        source.contains("after") && !source.contains("<script"),
        "{source}"
    );
}

/// Content messages for `path` until `quiet` passes.
async fn updates_for(
    ws: &mut (impl StreamExt<Item = Result<Message, impl std::fmt::Debug>> + Unpin),
    path: &str,
    quiet: Duration,
) -> Vec<serde_json::Value> {
    let deadline = tokio::time::Instant::now() + quiet;
    let mut found = Vec::new();
    while let Ok(Some(Ok(Message::Text(text)))) = tokio::time::timeout_at(deadline, ws.next()).await
    {
        let parsed: serde_json::Value = serde_json::from_str(&text).unwrap();
        if parsed["type"] == "content" && parsed["path"] == path {
            found.push(parsed);
        }
    }
    found
}

#[tokio::test]
async fn a_text_file_reloads_only_while_a_tab_watches_it() {
    use futures_util::SinkExt;

    let dir = tempfile::tempdir().unwrap();
    let mut entry = TempBuilder::new()
        .prefix("entry")
        .suffix(".md")
        .tempfile_in(dir.path())
        .unwrap();
    write!(entry, "# Entry").unwrap();
    entry.flush().unwrap();
    let text = dir.path().join("notes.txt");
    std::fs::write(&text, "one\n").unwrap();

    let port = start_server(&entry).await;
    let url = format!("ws://127.0.0.1:{port}/ws");

    // Nobody shows notes.txt yet, so its edits wake nothing
    let (mut idle, _) = connect_async(&url).await.unwrap();
    let _ = next_content(&mut idle).await;
    std::fs::write(&text, "two\n").unwrap();
    assert!(
        updates_for(&mut idle, "notes.txt", Duration::from_millis(1500))
            .await
            .is_empty()
    );

    let (mut tab, _) = connect_async(&url).await.unwrap();
    let _ = next_content(&mut tab).await;
    tab.send(Message::Text(
        r#"{"type":"watch","path":"notes.txt"}"#.into(),
    ))
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    std::fs::write(&text, "three\n").unwrap();
    let seen = updates_for(&mut tab, "notes.txt", Duration::from_secs(3)).await;
    assert!(
        seen.iter()
            .any(|u| u["source"].as_str().unwrap().contains("three")),
        "{seen:?}"
    );

    // Once the tab is gone, edits wake nothing again
    tab.close(None).await.unwrap();
    drop(tab);
    tokio::time::sleep(Duration::from_millis(300)).await;
    let _ = updates_for(&mut idle, "notes.txt", Duration::from_millis(300)).await;
    std::fs::write(&text, "four\n").unwrap();
    assert!(
        updates_for(&mut idle, "notes.txt", Duration::from_millis(1500))
            .await
            .is_empty()
    );
}
