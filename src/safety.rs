//! What birta refuses to serve, and the headers that keep served files from running code.

use std::path::{Component, Path};

/// Folders and files that are never served, compared case-insensitively.
const SECRET_NAMES: &[&str] = &[
    ".git",
    ".ssh",
    ".gnupg",
    ".aws",
    ".docker",
    ".kube",
    ".netrc",
    ".npmrc",
    ".pypirc",
    ".htpasswd",
];

/// Name prefixes that are never served: `.env`, `.env.local`, `.envrc`, `id_rsa`, ...
const SECRET_PREFIXES: &[&str] = &[".env", "id_"];

/// Extensions of key and certificate files.
const SECRET_EXTENSIONS: &[&str] = &["pem", "key", "p12", "pfx"];

/// Whether one file or folder name is secret-shaped: `.env*`, `.git`, keys.
pub fn is_secret(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    SECRET_NAMES.contains(&name.as_str())
        || SECRET_PREFIXES.iter().any(|p| name.starts_with(p))
        || name
            .rsplit_once('.')
            .is_some_and(|(stem, ext)| !stem.is_empty() && SECRET_EXTENSIONS.contains(&ext))
}

/// Whether birta refuses to serve `relative`, a path inside the served folder.
///
/// Secret-shaped names are always refused. Any other hidden component is
/// refused unless `allow_hidden`. Only components below the served folder
/// count, so the folder itself may sit inside a hidden one.
pub fn is_refused(relative: &Path, allow_hidden: bool) -> bool {
    relative.components().any(|component| match component {
        Component::Normal(name) => {
            let name = name.to_string_lossy();
            is_secret(&name) || (!allow_hidden && name.starts_with('.'))
        }
        _ => false,
    })
}

/// A fresh nonce for one page's scripts.
pub fn nonce() -> String {
    let mut bytes = [0u8; 16];
    // Without OS randomness a guessable nonce would defeat the policy, so refuse to go on
    getrandom::fill(&mut bytes).expect("OS random number generator unavailable");
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// The policy for birta's own pages: only scripts carrying `nonce` run, so
/// script tags, event handlers and `javascript:` URLs in rendered files never do.
pub fn page_csp(nonce: &str) -> String {
    format!("script-src 'nonce-{nonce}'; object-src 'none'; base-uri 'none'; form-action 'none'")
}

/// The policy for everything that is not one of birta's pages: served files
/// and fragments run nothing, even when opened directly.
pub const SANDBOX_CSP: &str =
    "sandbox; default-src 'none'; img-src 'self' data:; style-src 'unsafe-inline'";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secrets_are_refused_even_with_hidden_paths_allowed() {
        for path in [
            ".env",
            ".ENV",
            ".env.local",
            ".envrc",
            "sub/.env.production",
            ".git/config",
            ".git",
            "deep/.git/HEAD",
            ".ssh/known_hosts",
            "id_ed25519",
            "keys/id_rsa.pub",
            "server.pem",
            "tls/server.KEY",
            "cert.p12",
            ".netrc",
            ".npmrc",
            ".aws/credentials",
        ] {
            assert!(
                is_refused(Path::new(path), true),
                "{path} should be refused"
            );
            assert!(
                is_refused(Path::new(path), false),
                "{path} should be refused"
            );
        }
    }

    #[test]
    fn hidden_paths_need_allow_hidden() {
        for path in [
            ".github/workflows/ci.yml",
            ".gitignore",
            "a/.cache/x.md",
            ".context/notes.md",
        ] {
            assert!(
                is_refused(Path::new(path), false),
                "{path} should be refused"
            );
            assert!(
                !is_refused(Path::new(path), true),
                "{path} should be served"
            );
        }
    }

    #[test]
    fn ordinary_paths_are_served() {
        for path in [
            "README.md",
            "LICENSE",
            "docs/env.md",
            "keyboard.md",
            "monkey.png",
            "key",
            "sub/../README.md",
        ] {
            assert!(
                !is_refused(Path::new(path), false),
                "{path} should be served"
            );
        }
    }

    #[test]
    fn nonces_are_long_and_distinct() {
        let (a, b) = (nonce(), nonce());
        assert_eq!(a.len(), 32);
        assert_ne!(a, b);
    }
}
