//! The editor's routes: `GET` and `PUT /api/source/{path}`, and the editor's script.
//!
//! They read and replace only markdown files birta serves from disk, through
//! [`write_source`], so a save made against a revision no longer on disk is refused with what
//! is there now. The router puts them behind the cross-origin and Host checks; a save must also
//! be `application/json`, which a cross-site form can't send and a cross-site script can't send
//! without a preflight birta never answers.
//!
//! Edits are off under `--read-only`, for diffs and for stdin. Unless the config sets
//! `remote_edits = true`, they are taken only from a client on loopback that addressed birta by
//! a loopback name, with no sign of a proxy in between: birta binds to loopback, so a request
//! a proxy relays from the tailnet arrives from loopback too, and only its headers tell.

use std::io::Read;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path as StdPath, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock};

use axum::body::{Body, Bytes};
use axum::extract::{ConnectInfo, Path, Request, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use serde_json::json;

use crate::render::{self, TEXT_LIMIT};
use crate::server::{AppState, host_name, resolve_safe_path};
use crate::write::{WriteError, rev_of, write_source};

/// Most bytes in a save's body: a note at [`TEXT_LIMIT`] with room to double in JSON escaping.
pub(crate) const BODY_LIMIT: usize = 2 * TEXT_LIMIT as usize + 64 * 1024;

/// The editor, built by `editor/build.mjs` from pinned CodeMirror packages.
const EDITOR_JS: &[u8] = include_bytes!("../assets/editor.js");

/// Where the editor's script is served; named by its hash, so a browser may keep it for good.
pub(crate) fn editor_path() -> &'static str {
    static PATH: LazyLock<String> = LazyLock::new(|| {
        let hash = blake3::hash(EDITOR_JS).to_hex();
        format!("/assets/editor-{}.js", &hash[..16])
    });
    &PATH
}

/// The editor's script; a page runs it only through a `<script>` carrying its nonce.
pub(crate) async fn editor_script() -> Response {
    (
        [
            (header::CONTENT_TYPE, "text/javascript; charset=utf-8"),
            (header::CACHE_CONTROL, "public, max-age=31536000, immutable"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        ],
        EDITOR_JS,
    )
        .into_response()
}

/// Headers a proxy adds to say where a request came from.
const PROXY_HEADERS: &[&str] = &[
    "forwarded",
    "via",
    "x-real-ip",
    "x-client-ip",
    "true-client-ip",
    "cf-connecting-ip",
];
const PROXY_HEADER_PREFIXES: &[&str] = &["x-forwarded-", "tailscale-"];

/// A save, as the page sends it.
#[derive(Deserialize)]
struct Save {
    text: String,
    /// The revision the text was edited from.
    base_rev: String,
    /// Saving an empty text over a non-empty file is meant.
    #[serde(default)]
    allow_empty: bool,
}

/// Whether this server takes edits at all, before asking who sends them.
pub(crate) fn edits_on(state: &AppState) -> bool {
    !state.read_only && state.diff.is_none() && state.source_file.is_some()
}

/// The text of a served markdown file and its revision.
pub(crate) async fn source(
    Path(path): Path<String>,
    State(state): State<Arc<AppState>>,
    request: Request,
) -> Response {
    let local = local_client(&request);
    let file = match target(&state, &path, local).await {
        Ok(file) => file,
        Err(refused) => return refused.into_response(),
    };
    let read = tokio::task::spawn_blocking(move || read_source(&file)).await;
    let bytes = match read {
        Ok(Ok(bytes)) => bytes,
        Ok(Err(refused)) => return refused.into_response(),
        Err(_) => return internal(),
    };
    let rev = rev_of(&bytes);
    let Ok(text) = String::from_utf8(bytes) else {
        return Refusal::NOT_UTF8.into_response();
    };
    if line_endings(text.as_bytes()) == Eol::Mixed {
        return Refusal::MIXED.into_response();
    }
    axum::Json(json!({ "text": text, "rev": rev })).into_response()
}

/// Replaces a served markdown file with the page's text, when the disk still holds the
/// revision the page edited.
pub(crate) async fn save(
    Path(path): Path<String>,
    State(state): State<Arc<AppState>>,
    request: Request,
) -> Response {
    let local = local_client(&request);
    let file = match target(&state, &path, local).await {
        Ok(file) => file,
        Err(refused) => return refused.into_response(),
    };
    let save: Save = match json_body(request).await {
        Ok(save) => save,
        Err(refused) => return refused.into_response(),
    };
    if save.text.len() as u64 > TEXT_LIMIT {
        return Refusal::TOO_LARGE.into_response();
    }
    if line_endings(save.text.as_bytes()) == Eol::Mixed {
        return Refusal::MIXED.into_response();
    }
    let root = state.base_dir.clone();
    let written = tokio::task::spawn_blocking(move || {
        // Checked against the disk text, which only the edit sees under the write lock
        let mut why = None;
        let result = write_source(&root, &file, &save.base_rev, |disk| {
            if line_endings(disk.as_bytes()) == Eol::Mixed {
                why = Some(Refusal::MIXED);
            } else if is_empty(&save.text) && !is_empty(disk) && !save.allow_empty {
                why = Some(Refusal::EMPTY);
            } else {
                return Ok(save.text);
            }
            Err(String::new())
        });
        (result, why)
    })
    .await;
    match written {
        Ok((Ok(written), _)) => {
            axum::Json(json!({ "rev": written.rev, "unchanged": written.unchanged }))
                .into_response()
        }
        Ok((Err(WriteError::Refused(_)), Some(why))) => why.into_response(),
        Ok((Err(e), _)) => write_error(e),
        Err(_) => internal(),
    }
}

/// The canonical markdown file `relpath` names, when a client `local` or not may edit it, or
/// the refusal.
async fn target(state: &AppState, relpath: &str, local: bool) -> Result<PathBuf, Refusal> {
    if !edits_on(state) {
        return Err(Refusal::OFF);
    }
    if !state.remote_edits && !local {
        // Once only: a client on the tailnet could otherwise flood the log
        static LOGGED: AtomicBool = AtomicBool::new(false);
        if !LOGGED.swap(true, Ordering::Relaxed) {
            eprintln!(
                "birta: refused an edit from beyond loopback; set remote_edits = true in the config to take them"
            );
        }
        return Err(Refusal::REMOTE);
    }
    let canonical = resolve_safe_path(state, relpath)
        .await
        .map_err(|_| Refusal::NOT_SERVED)?;
    let markdown = render::is_md_path(relpath) && render::is_md_path(&canonical.to_string_lossy());
    let is_file = tokio::fs::metadata(&canonical)
        .await
        .is_ok_and(|m| m.is_file());
    if !markdown || !is_file {
        return Err(Refusal::NOT_SERVED);
    }
    Ok(canonical)
}

/// Whether the request came from loopback, addressed to a loopback name, without a proxy
/// saying it relayed it. A proxy on loopback that rewrites Host and adds none of
/// [`PROXY_HEADERS`] can't be told from a local client.
fn local_client(request: &Request) -> bool {
    let peer = request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ConnectInfo(addr)| addr.ip());
    if !peer.is_some_and(is_loopback) {
        return false;
    }
    let headers = request.headers();
    let host = headers
        .get(header::HOST)
        .and_then(|h| h.to_str().ok())
        .and_then(host_name);
    let loopback_host = host.is_some_and(|name| {
        name == "localhost"
            || name.ends_with(".localhost")
            || name.parse::<IpAddr>().is_ok_and(is_loopback)
    });
    loopback_host && !headers.keys().any(|name| is_proxy_header(name.as_str()))
}

/// Empty but for a byte order mark, which a save over a file with one puts back anyway.
fn is_empty(text: &str) -> bool {
    text.strip_prefix('\u{feff}').unwrap_or(text).is_empty()
}

fn is_loopback(ip: IpAddr) -> bool {
    ip.to_canonical().is_loopback()
}

/// `name` is lower case, as the http crate keeps header names.
fn is_proxy_header(name: &str) -> bool {
    PROXY_HEADERS.contains(&name) || PROXY_HEADER_PREFIXES.iter().any(|p| name.starts_with(p))
}

/// The bytes of the regular file at `path`, within the limits birta shows a file under.
fn read_source(path: &StdPath) -> Result<Vec<u8>, Refusal> {
    // Never blocks on a FIFO swapped in since the path was checked
    let (file, len) = render::open_regular(path).map_err(|_| Refusal::NOT_SERVED)?;
    let mut bytes = Vec::with_capacity(len.min(TEXT_LIMIT) as usize);
    // Bounded, as the file may have grown since its size was read
    file.take(TEXT_LIMIT + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| Refusal::NOT_SERVED)?;
    // The viewer's limits, which a save is held to as well
    let lines = bytes.iter().filter(|&&b| b == b'\n').count();
    if bytes.len() as u64 > TEXT_LIMIT || lines > render::LINE_LIMIT {
        return Err(Refusal::TOO_LARGE);
    }
    Ok(bytes)
}

/// The body as `T`, once it is checked to be JSON within [`BODY_LIMIT`].
async fn json_body<T: serde::de::DeserializeOwned>(request: Request) -> Result<T, Refusal> {
    if !is_json(request.headers()) {
        return Err(Refusal::NOT_JSON);
    }
    let body: Body = request.into_body();
    let bytes: Bytes = axum::body::to_bytes(body, BODY_LIMIT)
        .await
        .map_err(|_| Refusal::BODY_TOO_LARGE)?;
    serde_json::from_slice(&bytes).map_err(|_| Refusal::BAD_REQUEST)
}

fn is_json(headers: &HeaderMap) -> bool {
    headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(';').next())
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("application/json"))
}

fn write_error(e: WriteError) -> Response {
    let refusal = match e {
        WriteError::Changed { text, rev } => {
            let body = json!({
                "error": "the file changed since the page read it",
                "code": "changed",
                "text": text,
                "rev": rev,
            });
            return (StatusCode::CONFLICT, axum::Json(body)).into_response();
        }
        WriteError::Gone => Refusal::GONE,
        WriteError::NotAFile => Refusal::NOT_A_FILE,
        WriteError::NotWritable => Refusal::NOT_WRITABLE,
        WriteError::NotUtf8 => Refusal::NOT_UTF8,
        WriteError::TooLarge => Refusal::TOO_LARGE,
        WriteError::Refused(_) | WriteError::Io(_) => {
            // The details name paths in the user's home, so they go to the log, not the page
            eprintln!("birta: an edit failed: {e}");
            return internal();
        }
    };
    refusal.into_response()
}

fn internal() -> Response {
    Refusal(
        StatusCode::INTERNAL_SERVER_ERROR,
        "io",
        "the file could not be read or written; see birta's log",
    )
    .into_response()
}

/// A refused request: its status, a `code` the page can act on, and the reason it shows.
#[derive(Clone, Copy, Debug)]
struct Refusal(StatusCode, &'static str, &'static str);

impl Refusal {
    const OFF: Self = Self(
        StatusCode::FORBIDDEN,
        "edits_off",
        "edits are off: birta is read-only, or shows a diff or stdin",
    );
    const REMOTE: Self = Self(
        StatusCode::FORBIDDEN,
        "remote",
        "edits are taken only on loopback; set remote_edits = true in the config to take them from here",
    );
    const NOT_WRITABLE: Self = Self(
        StatusCode::FORBIDDEN,
        "not_writable",
        "the file is read-only, or owned by another user or group",
    );
    const NOT_SERVED: Self = Self(
        StatusCode::NOT_FOUND,
        "not_served",
        "not a markdown file birta serves",
    );
    const GONE: Self = Self(StatusCode::GONE, "gone", "the file is gone");
    const NOT_JSON: Self = Self(
        StatusCode::UNSUPPORTED_MEDIA_TYPE,
        "not_json",
        "send application/json",
    );
    const BODY_TOO_LARGE: Self = Self(
        StatusCode::PAYLOAD_TOO_LARGE,
        "too_large",
        "the request is too large",
    );
    const TOO_LARGE: Self = Self(
        StatusCode::PAYLOAD_TOO_LARGE,
        "too_large",
        "over birta's limit of 5 MiB or 100,000 lines",
    );
    const BAD_REQUEST: Self = Self(
        StatusCode::BAD_REQUEST,
        "bad_request",
        "not a valid save: send text and base_rev",
    );
    const NOT_UTF8: Self = Self(
        StatusCode::UNPROCESSABLE_ENTITY,
        "not_utf8",
        "the file is not UTF-8; edit it in an editor that keeps its encoding",
    );
    const MIXED: Self = Self(
        StatusCode::UNPROCESSABLE_ENTITY,
        "mixed_line_endings",
        "the file or the text mixes line endings; edit it in an editor that keeps them",
    );
    const NOT_A_FILE: Self = Self(
        StatusCode::UNPROCESSABLE_ENTITY,
        "not_a_file",
        "not a regular file inside the folder, within the size limit",
    );
    const EMPTY: Self = Self(
        StatusCode::UNPROCESSABLE_ENTITY,
        "empty",
        "saving an empty text over the file needs allow_empty",
    );
}

impl IntoResponse for Refusal {
    fn into_response(self) -> Response {
        let body = json!({ "error": self.2, "code": self.1 });
        (self.0, axum::Json(body)).into_response()
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Eol {
    Lf,
    Crlf,
    /// Both `\r\n` and a lone `\n`, or any lone `\r`.
    Mixed,
}

fn line_endings(bytes: &[u8]) -> Eol {
    let (mut crlf, mut lf) = (false, false);
    for (i, &b) in bytes.iter().enumerate() {
        match b {
            b'\n' if i > 0 && bytes[i - 1] == b'\r' => crlf = true,
            b'\n' => lf = true,
            b'\r' if bytes.get(i + 1) != Some(&b'\n') => return Eol::Mixed,
            _ => {}
        }
    }
    match (crlf, lf) {
        (true, true) => Eol::Mixed,
        (true, false) => Eol::Crlf,
        (false, _) => Eol::Lf,
    }
}

#[cfg(test)]
mod tests;
