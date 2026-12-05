//! Telling text files from binary ones, by their first bytes.

/// How many leading bytes [`looks_like_text`] needs to judge a file.
pub const SNIFF_LEN: usize = 8 * 1024;

/// Whether `head`, the first [`SNIFF_LEN`] bytes of a file (or all of a
/// shorter one), looks like UTF-8 text: no NUL byte, and valid UTF-8 apart
/// from a character cut off at the end of the window.
pub fn looks_like_text(head: &[u8]) -> bool {
    if head.contains(&0) {
        return false;
    }
    match std::str::from_utf8(head) {
        Ok(_) => true,
        Err(e) => e.error_len().is_none(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utf8_text_is_text() {
        assert!(looks_like_text(b"MIT License\n\nCopyright"));
        assert!(looks_like_text("þú ✓ 🎉".as_bytes()));
        assert!(looks_like_text(b""));
    }

    #[test]
    fn a_character_cut_at_the_window_edge_is_still_text() {
        let bytes = "ab✓".as_bytes();
        assert!(looks_like_text(&bytes[..bytes.len() - 1]));
    }

    #[test]
    fn nul_bytes_and_invalid_utf8_are_binary() {
        assert!(!looks_like_text(b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR"));
        assert!(!looks_like_text(b"abc\0def"));
        assert!(!looks_like_text(b"abc\xffdef"));
        // UTF-16 text carries NULs
        assert!(!looks_like_text(b"\xff\xfeh\0i\0"));
    }
}
