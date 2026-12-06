use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{Method, StatusCode, header};
use axum::response::Response;
use serde_json::{Value, json};
use tower::ServiceExt;

use crate::render::TEXT_LIMIT;
use crate::server::tests::{body_text, state_for};
use crate::server::{AppState, DiffSource};

const NOTE: &str = "# Notes\n\nThe quick brown fox.\n";
const HOST: &str = "127.0.0.1:4000";
const LOOPBACK: &str = "127.0.0.1:52000";

/// A served folder holding `notes.md`.
struct Fixture {
    _dir: tempfile::TempDir,
    base: PathBuf,
    state: Arc<AppState>,
}

impl Fixture {
    fn note(&self) -> PathBuf {
        self.base.join("notes.md")
    }

    fn on_disk(&self) -> Vec<u8> {
        std::fs::read(self.note()).unwrap()
    }
}

fn fixture(read_only: bool, remote_edits: bool) -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let base = root.join("served");
    std::fs::create_dir(&base).unwrap();
    let file = base.join("notes.md");
    std::fs::write(&file, NOTE).unwrap();
    let state = state_for(base.clone(), Some(file), read_only);
    let state = Arc::new(AppState {
        remote_edits,
        editor_vim: false,
        ..Arc::into_inner(state).unwrap()
    });
    Fixture {
        _dir: dir,
        base,
        state,
    }
}

fn rev(bytes: impl AsRef<[u8]>) -> String {
    crate::write::rev_of(bytes.as_ref())
}

fn save_of(text: &str, base_rev: &str) -> Value {
    json!({ "text": text, "base_rev": base_rev })
}

/// A request as the page on loopback sends it: same-origin, JSON, from a loopback peer.
fn request(method: Method, path: &str, body: Option<&Value>) -> axum::http::Request<Body> {
    let builder = axum::http::Request::builder()
        .method(method)
        .uri(format!("/api/source/{path}"))
        .header(header::HOST, HOST)
        .header(header::ORIGIN, format!("http://{HOST}"))
        .extension(ConnectInfo(LOOPBACK.parse::<SocketAddr>().unwrap()));
    match body {
        Some(body) => builder
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_string()))
            .unwrap(),
        None => builder.body(Body::empty()).unwrap(),
    }
}

fn get(path: &str) -> axum::http::Request<Body> {
    request(Method::GET, path, None)
}

fn put(path: &str, body: &Value) -> axum::http::Request<Body> {
    request(Method::PUT, path, Some(body))
}

/// The request with `name` set to `value`, or removed when `value` is empty.
fn with(
    mut request: axum::http::Request<Body>,
    name: &'static str,
    value: &str,
) -> axum::http::Request<Body> {
    if value.is_empty() {
        request.headers_mut().remove(name);
    } else {
        request.headers_mut().insert(name, value.parse().unwrap());
    }
    request
}

fn from_peer(mut request: axum::http::Request<Body>, peer: &str) -> axum::http::Request<Body> {
    request
        .extensions_mut()
        .insert(ConnectInfo(peer.parse::<SocketAddr>().unwrap()));
    request
}

async fn send(state: &Arc<AppState>, request: axum::http::Request<Body>) -> Response {
    crate::server::router(state.clone())
        .oneshot(request)
        .await
        .unwrap()
}

async fn json_of(response: Response) -> Value {
    serde_json::from_str(&body_text(response).await).unwrap()
}

/// Sends `request` and asserts its status and, when given, its refusal code.
async fn expect(
    state: &Arc<AppState>,
    request: axum::http::Request<Body>,
    status: StatusCode,
    code: Option<&str>,
) -> Value {
    let what = format!("{} {}", request.method(), request.uri());
    let response = send(state, request).await;
    assert_eq!(response.status(), status, "{what}");
    let text = body_text(response).await;
    let body = serde_json::from_str(&text).unwrap_or(Value::Null);
    if let Some(code) = code {
        assert_eq!(body["code"], code, "{what}: {text}");
    }
    body
}

#[tokio::test]
async fn reads_the_text_and_saves_an_edit() {
    let f = fixture(false, false);
    let read = json_of(send(&f.state, get("notes.md")).await).await;
    assert_eq!(read["text"], NOTE);
    assert_eq!(read["rev"], rev(NOTE));

    let edited = "# Notes\n\nThe slow brown fox.\n";
    let saved = expect(
        &f.state,
        put("notes.md", &save_of(edited, &rev(NOTE))),
        StatusCode::OK,
        None,
    )
    .await;
    assert_eq!(saved["rev"], rev(edited));
    assert_eq!(saved["unchanged"], false);
    assert_eq!(f.on_disk(), edited.as_bytes());

    let again = expect(
        &f.state,
        put("notes.md", &save_of(edited, &rev(edited))),
        StatusCode::OK,
        None,
    )
    .await;
    assert_eq!(again["unchanged"], true);

    let read = json_of(send(&f.state, get("notes.md")).await).await;
    assert_eq!(read["rev"], rev(edited));
}

#[tokio::test]
async fn a_subfolder_note_is_editable() {
    let f = fixture(false, false);
    std::fs::create_dir(f.base.join("sub")).unwrap();
    std::fs::write(f.base.join("sub/deep.md"), NOTE).unwrap();
    let body = save_of("changed\n", &rev(NOTE));
    for path in ["sub/deep.md", "sub%2Fdeep.md"] {
        std::fs::write(f.base.join("sub/deep.md"), NOTE).unwrap();
        expect(&f.state, put(path, &body), StatusCode::OK, None).await;
        assert_eq!(
            std::fs::read_to_string(f.base.join("sub/deep.md")).unwrap(),
            "changed\n"
        );
    }
}

#[tokio::test]
async fn read_only_servers_refuse_edits() {
    let f = fixture(true, true);
    expect(
        &f.state,
        get("notes.md"),
        StatusCode::FORBIDDEN,
        Some("edits_off"),
    )
    .await;
    let body = save_of("gone\n", &rev(NOTE));
    expect(
        &f.state,
        put("notes.md", &body),
        StatusCode::FORBIDDEN,
        Some("edits_off"),
    )
    .await;
    assert_eq!(f.on_disk(), NOTE.as_bytes());
}

#[tokio::test]
async fn stdin_and_diff_servers_refuse_edits() {
    let f = fixture(false, true);
    let stdin = state_for(f.base.clone(), None, false);

    let old = f.base.join("old.md");
    std::fs::write(&old, "# Old\n").unwrap();
    let spec = crate::diff_input::DiffSpec::from_args(&[old, f.note()]).unwrap();
    let source = DiffSource::open(spec, birta_core::diff::Layout::Auto).unwrap();
    let diff = Arc::new(AppState {
        diff: Some(source),
        source_file: Some(f.note()),
        remote_edits: true,
        editor_vim: false,
        ..Arc::into_inner(state_for(f.base.clone(), None, false)).unwrap()
    });

    for state in [&stdin, &diff] {
        let body = save_of("gone\n", &rev(NOTE));
        expect(
            state,
            put("notes.md", &body),
            StatusCode::FORBIDDEN,
            Some("edits_off"),
        )
        .await;
        expect(
            state,
            get("notes.md"),
            StatusCode::FORBIDDEN,
            Some("edits_off"),
        )
        .await;
    }
    assert_eq!(f.on_disk(), NOTE.as_bytes());
}

#[tokio::test]
async fn pages_tell_whether_the_server_takes_edits() {
    let page = |state: Arc<AppState>, path: &'static str| async move {
        let request = axum::http::Request::builder()
            .uri(format!("/view/{path}"))
            .body(Body::empty())
            .unwrap();
        body_text(send(&state, request).await).await
    };
    let f = fixture(false, false);
    std::fs::write(f.base.join("plain.txt"), "text\n").unwrap();
    assert!(
        page(f.state.clone(), "notes.md")
            .await
            .contains("var EDIT = true;")
    );
    assert!(
        page(f.state.clone(), "plain.txt")
            .await
            .contains("var EDIT = false;")
    );
    let read_only = fixture(true, false);
    assert!(
        page(read_only.state.clone(), "notes.md")
            .await
            .contains("var EDIT = false;")
    );
}

#[tokio::test]
async fn only_pages_that_take_edits_name_the_editor_script() {
    let page = |state: Arc<AppState>, path: &'static str| async move {
        let request = axum::http::Request::builder()
            .uri(format!("/view/{path}"))
            .body(Body::empty())
            .unwrap();
        body_text(send(&state, request).await).await
    };
    let f = fixture(false, false);
    std::fs::write(f.base.join("plain.txt"), "text\n").unwrap();
    let editable = page(f.state.clone(), "notes.md").await;
    assert!(editable.contains(crate::edit::editor_path()));
    assert!(editable.contains("var EDITOR_VIM = false;"));
    assert!(
        !page(f.state.clone(), "plain.txt")
            .await
            .contains("/assets/editor-")
    );
    assert!(
        !page(fixture(true, false).state.clone(), "notes.md")
            .await
            .contains("/assets/editor-")
    );
    let vim = fixture(false, false);
    let vim = Arc::new(AppState {
        editor_vim: true,
        ..Arc::into_inner(vim.state).unwrap()
    });
    assert!(
        page(vim, "notes.md")
            .await
            .contains("var EDITOR_VIM = true;")
    );
}

#[tokio::test]
async fn static_pages_take_no_edits() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("notes.md");
    std::fs::write(&file, NOTE).unwrap();
    let out = dir.path().join("out");
    let theme = crate::server::tests::github_theme();
    crate::static_export::export_bundle(
        &file,
        dir.path(),
        &out,
        &crate::static_export::BundleOptions {
            theme: &theme,
            custom_css: None,
            font_css: None,
            show_header: true,
            reading_mode: false,
            raw_mode: false,
            features: crate::render::Features::CLI,
            variant_explicit: false,
            keybindings_json: "{}",
            allow_hidden: false,
        },
    )
    .unwrap();
    let page = std::fs::read_to_string(out.join("notes.html")).unwrap();
    assert!(page.contains("var EDIT = false;"));
}

#[tokio::test]
async fn edits_are_taken_only_from_loopback_by_default() {
    let f = fixture(false, false);
    let body = save_of("remote\n", &rev(NOTE));

    // A tailnet or LAN peer, as when birta is reached some other way than its own bind
    for peer in [
        "100.101.102.103:41000",
        "192.168.1.20:41000",
        "[fd7a:115c::1]:41000",
    ] {
        let host = match peer.parse::<SocketAddr>().unwrap() {
            SocketAddr::V4(_) => HOST.to_string(),
            SocketAddr::V6(_) => "[::1]:4000".to_string(),
        };
        let origin = format!("http://{host}");
        let req = with(
            with(put("notes.md", &body), "host", &host),
            "origin",
            &origin,
        );
        expect(
            &f.state,
            from_peer(req, peer),
            StatusCode::FORBIDDEN,
            Some("remote"),
        )
        .await;
        expect(
            &f.state,
            from_peer(get("notes.md"), peer),
            StatusCode::FORBIDDEN,
            Some("remote"),
        )
        .await;
    }

    // A server built without peer addresses can't tell, so it refuses
    let mut unknown = put("notes.md", &body);
    unknown.extensions_mut().remove::<ConnectInfo<SocketAddr>>();
    expect(&f.state, unknown, StatusCode::FORBIDDEN, Some("remote")).await;

    // Without a Host header the request can't be shown to be addressed to loopback
    let no_host = with(with(put("notes.md", &body), "host", ""), "origin", "");
    expect(&f.state, no_host, StatusCode::FORBIDDEN, Some("remote")).await;
    assert_eq!(f.on_disk(), NOTE.as_bytes());

    // Every loopback form passes
    for (peer, host) in [
        ("127.0.0.1:52000", "localhost:4000"),
        ("127.0.0.1:52000", "notes.localhost:4000"),
        ("127.0.0.1:52000", "127.0.0.1:4000"),
        ("[::1]:52000", "[::1]:4000"),
        ("[::ffff:127.0.0.1]:52000", "127.0.0.1:4000"),
    ] {
        let read = from_peer(with(get("notes.md"), "host", host), peer);
        let read = with(read, "origin", &format!("http://{host}"));
        expect(&f.state, read, StatusCode::OK, None).await;
    }
}

#[tokio::test]
async fn a_request_through_a_proxy_is_refused_by_default() {
    let f = fixture(false, false);
    let body = save_of("proxied\n", &rev(NOTE));

    // Tailscale Serve passes the public name through, and connects from loopback
    let ts = "birta.tail1234.ts.net";
    let tailnet = with(
        with(put("notes.md", &body), "host", ts),
        "origin",
        &format!("https://{ts}"),
    );
    expect(&f.state, tailnet, StatusCode::FORBIDDEN, Some("remote")).await;

    // A proxy that rewrites Host to loopback still says it forwarded the request
    for (name, value) in [
        ("x-forwarded-for", "100.101.102.103"),
        ("x-forwarded-host", "birta.example.org"),
        ("x-forwarded-proto", "https"),
        ("forwarded", "for=100.101.102.103"),
        ("x-real-ip", "100.101.102.103"),
        ("via", "1.1 caddy"),
        ("tailscale-user-login", "someone@example.org"),
    ] {
        let proxied = with(put("notes.md", &body), name, value);
        expect(&f.state, proxied, StatusCode::FORBIDDEN, Some("remote")).await;
    }
    assert_eq!(f.on_disk(), NOTE.as_bytes());
}

#[tokio::test]
async fn remote_edits_takes_edits_through_a_proxy() {
    let f = fixture(false, true);
    let ts = "birta.tail1234.ts.net";
    let body = save_of("from the phone\n", &rev(NOTE));
    let req = with(
        with(put("notes.md", &body), "host", ts),
        "origin",
        &format!("https://{ts}"),
    );
    let req = with(req, "x-forwarded-for", "100.101.102.103");
    expect(
        &f.state,
        from_peer(req, "100.101.102.103:41000"),
        StatusCode::OK,
        None,
    )
    .await;
    assert_eq!(f.on_disk(), b"from the phone\n");
}

#[tokio::test]
async fn a_foreign_host_or_origin_is_refused() {
    // remote_edits on, so only the Host and Origin checks stand in the way
    let f = fixture(false, true);
    let body = save_of("forged\n", &rev(NOTE));

    let rebound = with(
        with(put("notes.md", &body), "host", "evil.example:4000"),
        "origin",
        "http://evil.example:4000",
    );
    assert_eq!(
        send(&f.state, rebound).await.status(),
        StatusCode::FORBIDDEN
    );

    // A cross-site page, served content in its sandbox (Origin null), and a tailnet page
    // posting to loopback
    for origin in [
        "http://evil.example",
        "null",
        "https://birta.tail1234.ts.net",
    ] {
        for method in [Method::GET, Method::PUT] {
            let cross = with(
                request(method.clone(), "notes.md", Some(&body)),
                "origin",
                origin,
            );
            assert_eq!(
                send(&f.state, cross).await.status(),
                StatusCode::FORBIDDEN,
                "{method} from Origin {origin}"
            );
        }
    }
    assert_eq!(f.on_disk(), NOTE.as_bytes());
}

#[tokio::test]
async fn saves_must_be_json() {
    let f = fixture(false, false);
    let body = save_of("plain\n", &rev(NOTE)).to_string();
    for content_type in [
        None,
        Some("text/plain"),
        Some("application/x-www-form-urlencoded"),
        Some("multipart/form-data; boundary=x"),
    ] {
        let mut req = axum::http::Request::builder()
            .method(Method::PUT)
            .uri("/api/source/notes.md")
            .header(header::HOST, HOST)
            .header(header::ORIGIN, format!("http://{HOST}"))
            .extension(ConnectInfo(LOOPBACK.parse::<SocketAddr>().unwrap()));
        if let Some(content_type) = content_type {
            req = req.header(header::CONTENT_TYPE, content_type);
        }
        let req = req.body(Body::from(body.clone())).unwrap();
        expect(
            &f.state,
            req,
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            Some("not_json"),
        )
        .await;
    }
    let charset = with(
        put("notes.md", &save_of("plain\n", &rev(NOTE))),
        "content-type",
        "application/json; charset=utf-8",
    );
    expect(&f.state, charset, StatusCode::OK, None).await;
}

#[tokio::test]
async fn a_malformed_save_is_refused() {
    let f = fixture(false, false);
    for body in [
        json!({ "text": "x" }),
        json!({ "base_rev": rev(NOTE) }),
        json!([1]),
    ] {
        expect(
            &f.state,
            put("notes.md", &body),
            StatusCode::BAD_REQUEST,
            Some("bad_request"),
        )
        .await;
    }
    assert_eq!(f.on_disk(), NOTE.as_bytes());
}

#[tokio::test]
async fn an_oversized_body_or_text_is_refused() {
    let f = fixture(false, false);
    let body = save_of(&"x".repeat(super::BODY_LIMIT), &rev(NOTE));
    expect(
        &f.state,
        put("notes.md", &body),
        StatusCode::PAYLOAD_TOO_LARGE,
        Some("too_large"),
    )
    .await;

    // Within the body cap, but a file birta would then refuse to show or edit
    let body = save_of(&"x".repeat(TEXT_LIMIT as usize + 1), &rev(NOTE));
    expect(
        &f.state,
        put("notes.md", &body),
        StatusCode::PAYLOAD_TOO_LARGE,
        Some("too_large"),
    )
    .await;
    assert_eq!(f.on_disk(), NOTE.as_bytes());
}

#[tokio::test]
async fn a_large_note_round_trips() {
    let f = fixture(false, false);
    // Quotes double in JSON, so the body is near twice the text; under the line limit too
    let line = format!("a \"quoted\" line of a long note{}\n", "-".repeat(32));
    let text = line.repeat(4 * 1024 * 1024 / line.len());
    expect(
        &f.state,
        put("notes.md", &save_of(&text, &rev(NOTE))),
        StatusCode::OK,
        None,
    )
    .await;
    let read = json_of(send(&f.state, get("notes.md")).await).await;
    assert_eq!(read["text"].as_str().unwrap().len(), text.len());
    assert_eq!(read["rev"], rev(&text));
    let page = axum::http::Request::builder()
        .uri("/view/notes.md")
        .body(Body::empty())
        .unwrap();
    assert_eq!(send(&f.state, page).await.status(), StatusCode::OK);
}

#[tokio::test]
async fn a_save_birta_could_not_show_again_is_refused() {
    let f = fixture(false, false);
    // Under 5 MiB as sent, over it once every line takes a CR
    let crlf = "# Notes\r\n";
    std::fs::write(f.note(), crlf).unwrap();
    let line = format!("{}\n", "x".repeat(79));
    let text = line.repeat((TEXT_LIMIT as usize - 1024) / line.len());
    expect(
        &f.state,
        put("notes.md", &save_of(&text, &rev(crlf))),
        StatusCode::PAYLOAD_TOO_LARGE,
        Some("too_large"),
    )
    .await;
    assert_eq!(f.on_disk(), crlf.as_bytes());

    // Small, but more lines than the viewer renders
    let lines = "\n".repeat(crate::render::LINE_LIMIT + 1);
    std::fs::write(f.base.join("long.md"), &lines).unwrap();
    expect(
        &f.state,
        get("long.md"),
        StatusCode::PAYLOAD_TOO_LARGE,
        Some("too_large"),
    )
    .await;
    expect(
        &f.state,
        put("notes.md", &save_of(&lines, &rev(crlf))),
        StatusCode::PAYLOAD_TOO_LARGE,
        Some("too_large"),
    )
    .await;
    assert_eq!(f.on_disk(), crlf.as_bytes());
}

#[tokio::test]
async fn only_markdown_birta_serves_can_be_edited() {
    let f = fixture(false, false);
    let root = f.base.parent().unwrap();
    std::fs::write(root.join("outside.md"), NOTE).unwrap();
    std::fs::write(f.base.join("plain.txt"), NOTE).unwrap();
    std::fs::write(f.base.join(".hidden.md"), NOTE).unwrap();
    std::fs::create_dir(f.base.join(".git")).unwrap();
    std::fs::write(f.base.join(".git/notes.md"), NOTE).unwrap();
    std::fs::write(f.base.join(".env.md"), NOTE).unwrap();
    std::os::unix::fs::symlink(root.join("outside.md"), f.base.join("link.md")).unwrap();
    std::os::unix::fs::symlink(f.base.join("plain.txt"), f.base.join("text-link.md")).unwrap();
    std::fs::create_dir(f.base.join("folder.md")).unwrap();

    let absolute = root.join("outside.md");
    let absolute = absolute.to_str().unwrap().trim_start_matches('/');
    let paths = [
        "../outside.md".to_string(),
        "sub/../../outside.md".to_string(),
        format!("/{absolute}"),
        "plain.txt".to_string(),
        ".hidden.md".to_string(),
        ".git/notes.md".to_string(),
        ".env.md".to_string(),
        "link.md".to_string(),
        "text-link.md".to_string(),
        "missing.md".to_string(),
        "folder.md".to_string(),
    ];
    let body = save_of("overwritten\n", &rev(NOTE));
    for path in &paths {
        for path in [path.clone(), path.replace('/', "%2F")] {
            let what = format!("PUT {path}");
            let response = send(&f.state, put(&path, &body)).await;
            assert_eq!(response.status(), StatusCode::NOT_FOUND, "{what}");
            let response = send(&f.state, get(&path)).await;
            assert_eq!(response.status(), StatusCode::NOT_FOUND, "GET {path}");
        }
    }
    for file in [
        root.join("outside.md"),
        f.base.join("plain.txt"),
        f.base.join(".hidden.md"),
        f.base.join(".git/notes.md"),
        f.base.join(".env.md"),
    ] {
        assert_eq!(std::fs::read(&file).unwrap(), NOTE.as_bytes(), "{file:?}");
    }
}

#[tokio::test]
async fn a_file_that_is_not_utf8_is_refused() {
    let f = fixture(false, false);
    let latin1 = b"# Caf\xe9\n".to_vec();
    std::fs::write(f.note(), &latin1).unwrap();
    expect(
        &f.state,
        get("notes.md"),
        StatusCode::UNPROCESSABLE_ENTITY,
        Some("not_utf8"),
    )
    .await;
    let body = save_of("# Café\n", &rev(&latin1));
    expect(
        &f.state,
        put("notes.md", &body),
        StatusCode::UNPROCESSABLE_ENTITY,
        Some("not_utf8"),
    )
    .await;
    assert_eq!(f.on_disk(), latin1);
}

#[tokio::test]
async fn mixed_line_endings_are_refused() {
    let f = fixture(false, false);
    for mixed in ["a\r\nb\nc\n", "a\rb\n"] {
        std::fs::write(f.note(), mixed).unwrap();
        expect(
            &f.state,
            get("notes.md"),
            StatusCode::UNPROCESSABLE_ENTITY,
            Some("mixed_line_endings"),
        )
        .await;
        let body = save_of("a\nb\n", &rev(mixed));
        expect(
            &f.state,
            put("notes.md", &body),
            StatusCode::UNPROCESSABLE_ENTITY,
            Some("mixed_line_endings"),
        )
        .await;
        assert_eq!(f.on_disk(), mixed.as_bytes());
    }

    // A text that mixes them is refused too, whatever the file holds
    std::fs::write(f.note(), NOTE).unwrap();
    for mixed in ["a\r\nb\n", "a\rb\n"] {
        expect(
            &f.state,
            put("notes.md", &save_of(mixed, &rev(NOTE))),
            StatusCode::UNPROCESSABLE_ENTITY,
            Some("mixed_line_endings"),
        )
        .await;
    }
    assert_eq!(f.on_disk(), NOTE.as_bytes());
}

#[tokio::test]
async fn an_empty_save_over_a_note_needs_allow_empty() {
    let f = fixture(false, false);
    expect(
        &f.state,
        put("notes.md", &save_of("", &rev(NOTE))),
        StatusCode::UNPROCESSABLE_ENTITY,
        Some("empty"),
    )
    .await;
    assert_eq!(f.on_disk(), NOTE.as_bytes());

    // A byte order mark alone is empty too
    let bom = save_of("\u{feff}", &rev(NOTE));
    expect(
        &f.state,
        put("notes.md", &bom),
        StatusCode::UNPROCESSABLE_ENTITY,
        Some("empty"),
    )
    .await;

    let meant = json!({ "text": "", "base_rev": rev(NOTE), "allow_empty": true });
    let saved = expect(&f.state, put("notes.md", &meant), StatusCode::OK, None).await;
    assert_eq!(saved["rev"], rev(""));
    assert_eq!(f.on_disk(), b"");

    // An empty file takes an empty save without asking
    expect(
        &f.state,
        put("notes.md", &save_of("", &rev(""))),
        StatusCode::OK,
        None,
    )
    .await;
}

#[tokio::test]
async fn a_stale_save_gets_the_text_on_disk() {
    let f = fixture(false, false);
    let theirs = "# Notes\n\nEdited in nvim.\n";
    std::fs::write(f.note(), theirs).unwrap();
    let conflict = expect(
        &f.state,
        put("notes.md", &save_of("mine\n", &rev(NOTE))),
        StatusCode::CONFLICT,
        Some("changed"),
    )
    .await;
    assert_eq!(conflict["text"], theirs);
    assert_eq!(conflict["rev"], rev(theirs));
    assert_eq!(f.on_disk(), theirs.as_bytes());
}

#[tokio::test]
async fn a_save_keeps_crlf_and_the_bom() {
    let f = fixture(false, false);
    let disk = "\u{feff}# Notes\r\n\r\nThe quick brown fox.\r\n";
    std::fs::write(f.note(), disk).unwrap();
    let read = json_of(send(&f.state, get("notes.md")).await).await;
    assert_eq!(read["text"], disk);
    assert_eq!(read["rev"], rev(disk));

    // As a textarea sends it: LF, and no BOM
    let saved = expect(
        &f.state,
        put(
            "notes.md",
            &save_of("# Notes\n\nThe slow fox.\n", &rev(disk)),
        ),
        StatusCode::OK,
        None,
    )
    .await;
    let expected = "\u{feff}# Notes\r\n\r\nThe slow fox.\r\n";
    assert_eq!(f.on_disk(), expected.as_bytes());
    assert_eq!(saved["rev"], rev(expected));
}

#[tokio::test]
async fn a_file_birta_may_not_write_is_refused() {
    use std::os::unix::fs::PermissionsExt;

    let f = fixture(false, false);
    std::fs::set_permissions(f.note(), std::fs::Permissions::from_mode(0o444)).unwrap();
    expect(
        &f.state,
        put("notes.md", &save_of("changed\n", &rev(NOTE))),
        StatusCode::FORBIDDEN,
        Some("not_writable"),
    )
    .await;
    assert_eq!(f.on_disk(), NOTE.as_bytes());
}

#[test]
fn line_endings_follow_glosur() {
    use super::{Eol, line_endings};
    assert_eq!(line_endings(b""), Eol::Lf);
    assert_eq!(line_endings(b"a\nb\n"), Eol::Lf);
    assert_eq!(line_endings(b"a\r\nb\r\n"), Eol::Crlf);
    assert_eq!(line_endings(b"a\r\nb\n"), Eol::Mixed);
    assert_eq!(line_endings(b"a\rb"), Eol::Mixed);
    assert_eq!(line_endings(b"a\r"), Eol::Mixed);
}
