use std::io::Write;
use std::time::Duration;

use futures_util::StreamExt;
use tempfile::Builder as TempBuilder;
use tempfile::NamedTempFile;
use tokio::time::timeout;
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::Message;

async fn start_server(tmpfile: &NamedTempFile) -> u16 {
    start_server_at(tmpfile.path().to_path_buf()).await
}

async fn start_server_at(path: std::path::PathBuf) -> u16 {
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

/// Content messages for `relpath` that arrive within `window`.
async fn count_updates<S>(ws: &mut S, relpath: &str, window: Duration) -> usize
where
    S: StreamExt<Item = Result<Message, tokio_tungstenite::tungstenite::Error>> + Unpin,
{
    let deadline = tokio::time::Instant::now() + window;
    let mut count = 0;
    while let Ok(Some(Ok(Message::Text(text)))) = tokio::time::timeout_at(deadline, ws.next()).await
    {
        let parsed: serde_json::Value = serde_json::from_str(&text).unwrap();
        if parsed["path"] == relpath {
            count += 1;
        }
    }
    count
}

#[tokio::test]
async fn ws_reading_a_changed_file_does_not_retrigger_it() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("start.md"), "# Start").unwrap();
    std::fs::write(dir.path().join("other.md"), "# Other").unwrap();
    let port = start_server_at(dir.path().join("start.md")).await;
    let (mut ws, _) = connect_async(format!("ws://127.0.0.1:{port}/ws"))
        .await
        .unwrap();
    let _ = timeout(Duration::from_secs(5), ws.next()).await;

    std::fs::write(dir.path().join("other.md"), "# Other, edited").unwrap();

    // A read loop rebroadcasts every few hundred ms; one write is one update, two at most
    let updates = count_updates(&mut ws, "other.md", Duration::from_secs(3)).await;
    assert!((1..=2).contains(&updates), "got {updates} updates");
}

#[tokio::test]
async fn ws_update_arrives_while_other_files_keep_changing() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("start.md"), "# Start").unwrap();
    let port = start_server_at(dir.path().join("start.md")).await;
    let (mut ws, _) = connect_async(format!("ws://127.0.0.1:{port}/ws"))
        .await
        .unwrap();
    let _ = timeout(Duration::from_secs(5), ws.next()).await;

    let log = dir.path().join("build.log");
    let noise = std::thread::spawn(move || {
        for i in 0..80 {
            std::fs::write(&log, i.to_string()).unwrap();
            std::thread::sleep(Duration::from_millis(50));
        }
    });

    tokio::time::sleep(Duration::from_millis(300)).await;
    std::fs::write(dir.path().join("start.md"), "# Start, edited").unwrap();

    let updates = count_updates(&mut ws, "start.md", Duration::from_secs(2)).await;
    assert!(updates >= 1, "edit was held back by unrelated writes");
    noise.join().unwrap();
}
