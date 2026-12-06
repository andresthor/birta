//! Whether a request comes from birta's own machine, which edits and the default annotation
//! mode trust. birta binds to loopback, so a request a proxy relays from the tailnet arrives
//! from loopback too, and only its headers tell.

use std::net::{IpAddr, SocketAddr};

use axum::extract::{ConnectInfo, Request};
use axum::http::header;

use crate::server::host_name;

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

/// Whether the request came from loopback, addressed to a loopback name, without a proxy
/// saying it relayed it. A proxy on loopback that rewrites Host and adds none of
/// [`PROXY_HEADERS`] can't be told from a local client.
pub(crate) fn local_client(request: &Request) -> bool {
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

fn is_loopback(ip: IpAddr) -> bool {
    ip.to_canonical().is_loopback()
}

/// `name` is lower case, as the http crate keeps header names.
fn is_proxy_header(name: &str) -> bool {
    PROXY_HEADERS.contains(&name) || PROXY_HEADER_PREFIXES.iter().any(|p| name.starts_with(p))
}
