//! What birta refuses to serve, and the headers that keep served files from running code.

use std::path::{Component, Path};

/// Folders and files that are never served, compared case-insensitively.
const SECRET_NAMES: &[&str] = &[
    ".git",
    ".git-credentials",
    ".ssh",
    ".gnupg",
    ".aws",
    ".docker",
    ".kube",
    ".netrc",
    ".npmrc",
    ".pypirc",
    ".pgpass",
    ".vault-token",
    ".htpasswd",
];

/// File names that hold tokens: cargo's and other tools' `credentials` files.
const SECRET_FILE_NAMES: &[&str] = &["credentials", "credentials.json", "credentials.toml"];

/// Extensions of key, certificate and password-store files.
const SECRET_EXTENSIONS: &[&str] = &[
    "pem", "key", "p12", "pfx", "p8", "ppk", "jks", "keystore", "kdbx",
];

/// Folder pairs that hold tokens: `.config/gh/hosts.yml`.
const SECRET_FOLDERS: &[(&str, &str)] = &[(".config", "gh")];

/// Whether a file or folder name is secret-shaped: `.env*`, `.git`, keys.
fn is_secret(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    let extension = name.rsplit_once('.').filter(|(stem, _)| !stem.is_empty());
    SECRET_NAMES.contains(&name.as_str())
        || name.starts_with(".env")
        || extension.is_some_and(|(_, ext)| SECRET_EXTENSIONS.contains(&ext))
}

/// Whether a file name is secret-shaped, ssh keys included.
pub fn is_secret_file(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    // ssh keys have no extension, or `.pub`; `id_mapping.md` is not one
    let ssh_key = lower
        .strip_prefix("id_")
        .is_some_and(|rest| !rest.contains('.') || rest.ends_with(".pub"));
    ssh_key || SECRET_FILE_NAMES.contains(&lower.as_str()) || is_secret(name)
}

/// Whether birta refuses to serve `relative`, a path inside the served folder.
///
/// Secret-shaped names are always refused. Any other hidden component is
/// refused unless `allow_hidden`. Only components below the served folder
/// count, so the folder itself may sit inside a hidden one.
pub fn is_refused(relative: &Path, allow_hidden: bool) -> bool {
    let names: Vec<String> = relative
        .components()
        .filter_map(|component| match component {
            Component::Normal(name) => Some(name.to_string_lossy().to_ascii_lowercase()),
            _ => None,
        })
        .collect();
    let secret_folder = names
        .windows(2)
        .any(|pair| SECRET_FOLDERS.contains(&(pair[0].as_str(), pair[1].as_str())));
    let secret_file = names.last().is_some_and(|name| is_secret_file(name));
    secret_folder
        || secret_file
        || names
            .iter()
            .any(|name| is_secret(name) || (!allow_hidden && name.starts_with('.')))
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
    // Frames only from https: a local or data: frame could show a served file as a page
    format!(
        "script-src 'nonce-{nonce}'; object-src 'none'; base-uri 'none'; form-action 'none'; frame-src https:"
    )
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
            "id_mapping.md",
            "id_badge.png",
            "id_cards/list.md",
            "docs/gh/notes.md",
            "docs/credentials/rotation.md",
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
