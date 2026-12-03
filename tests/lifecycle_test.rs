//! Process lifecycle: when birta exits on its own and when it waits for a signal.

use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use tempfile::TempDir;
use tokio_tungstenite::connect_async;

/// Longer than the server's shutdown grace period, so an exit would have happened.
const PAST_GRACE: Duration = Duration::from_secs(8);

struct Server {
    child: Child,
    port: u16,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn spawn(home: &Path, args: &[&str]) -> Server {
    let mut child = Command::new(env!("CARGO_BIN_EXE_birta"))
        .args(["--no-open"])
        .args(args)
        .current_dir(home)
        // Keep the user's config and themes out of the test
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("XDG_DATA_HOME", home.join(".local/share"))
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn birta");

    let mut stderr = BufReader::new(child.stderr.take().unwrap());
    let mut line = String::new();
    let port = loop {
        line.clear();
        if stderr.read_line(&mut line).unwrap() == 0 {
            panic!("birta exited before serving");
        }
        if let Some(addr) = line.trim().rsplit("http://127.0.0.1:").next()
            && line.contains("serving")
        {
            break addr.parse().expect("port in serving line");
        }
    };
    // Drain the rest so birta never blocks on a full pipe
    std::thread::spawn(move || std::io::copy(&mut stderr, &mut std::io::sink()));

    Server { child, port }
}

async fn open_and_close_tab(port: u16) {
    let (mut ws, _) = connect_async(format!("ws://127.0.0.1:{port}/ws"))
        .await
        .expect("connect ws");
    ws.close(None).await.unwrap();
}

fn exited_within(server: &mut Server, limit: Duration) -> bool {
    let start = Instant::now();
    while start.elapsed() < limit {
        if server.child.try_wait().unwrap().is_some() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    false
}

fn fixture() -> TempDir {
    let dir = TempDir::new().unwrap();
    std::fs::write(dir.path().join("a.md"), "# A\n").unwrap();
    std::fs::write(dir.path().join("b.md"), "# B\n").unwrap();
    dir
}

#[tokio::test(flavor = "multi_thread")]
async fn exits_after_last_tab_closes() {
    let dir = fixture();
    let mut server = spawn(dir.path(), &["a.md"]);
    open_and_close_tab(server.port).await;
    assert!(exited_within(&mut server, PAST_GRACE));
}

#[tokio::test(flavor = "multi_thread")]
async fn keep_alive_survives_last_tab_closing() {
    let dir = fixture();
    let mut server = spawn(dir.path(), &["--keep-alive", "a.md"]);
    open_and_close_tab(server.port).await;
    assert!(!exited_within(&mut server, PAST_GRACE));

    // A returning tab still gets served
    assert_eq!(get_health(server.port).await, "ok");
}

#[tokio::test(flavor = "multi_thread")]
async fn keep_alive_survives_in_diff_mode() {
    let dir = fixture();
    let mut server = spawn(dir.path(), &["--keep-alive", "--diff", "a.md", "b.md"]);
    open_and_close_tab(server.port).await;
    assert!(!exited_within(&mut server, PAST_GRACE));
}

#[tokio::test(flavor = "multi_thread")]
async fn keep_alive_survives_in_folder_diff_mode() {
    let dir = fixture();
    for (side, text) in [("old", "# A\n"), ("new", "# A, edited\n")] {
        std::fs::create_dir(dir.path().join(side)).unwrap();
        std::fs::write(dir.path().join(side).join("a.md"), text).unwrap();
    }
    let mut server = spawn(dir.path(), &["--keep-alive", "--diff", "old", "new"]);
    open_and_close_tab(server.port).await;
    assert!(!exited_within(&mut server, PAST_GRACE));
    assert_eq!(get_health(server.port).await, "ok");
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn sigterm_stops_cleanly() {
    let dir = fixture();
    let mut server = spawn(dir.path(), &["--keep-alive", "a.md"]);
    // The handler is installed once serving starts, a moment after the startup line
    assert_eq!(get_health(server.port).await, "ok");
    let status = Command::new("kill")
        .args(["-TERM", &server.child.id().to_string()])
        .status()
        .unwrap();
    assert!(status.success());
    assert!(exited_within(&mut server, Duration::from_secs(5)));
    assert!(server.child.wait().unwrap().success());
}

async fn get_health(port: u16) -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .unwrap();
    stream
        .write_all(b"GET /health HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .await
        .unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).await.unwrap();
    response.rsplit("\r\n\r\n").next().unwrap_or("").to_string()
}
