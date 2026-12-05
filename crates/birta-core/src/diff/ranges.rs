//! The changed text ranges between two texts, word by word, in the texts' own byte offsets.

use std::ops::Range;
use std::time::{Duration, Instant};

use similar::{ChangeTag, TextDiff};

/// Words at least this long that changed only inside are narrowed to the changed characters.
const LONG_WORD: usize = 16;

/// One changed range: `old` in the old text was replaced by `new` in the new text. Either may be
/// empty, for a pure insertion or deletion; the empty one is where the other would go.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    pub old: Range<usize>,
    pub new: Range<usize>,
}

/// The ranges where `new` differs from `old`, in file order.
///
/// Words are compared, ignoring a byte order mark, and changes with only spaces between them
/// (no blank line) are one change. A paragraph that is mostly changed is one change. A long word
/// changed only inside, such as a URL, is narrowed to the characters that changed. Ranges never
/// start or end in white space, and changes to white space alone, line endings included, are
/// left out. When `deadline` passes, the rest is compared more coarsely, but still correctly.
/// How changes are grouped into ranges may change between minor versions.
///
/// ```
/// use birta_core::diff::changed_ranges;
///
/// let old = "The quick brown fox.\n";
/// let new = "The quick red fox.\n";
/// let changes = changed_ranges(old, new, None);
/// assert_eq!(changes.len(), 1);
/// assert_eq!(&new[changes[0].new.clone()], "red");
/// assert_eq!(&old[changes[0].old.clone()], "brown");
/// ```
pub fn changed_ranges(old: &str, new: &str, deadline: Option<Duration>) -> Vec<Change> {
    let bom = |text: &str| {
        if text.starts_with('\u{feff}') {
            '\u{feff}'.len_utf8()
        } else {
            0
        }
    };
    let (old_from, new_from) = (bom(old), bom(new));
    let (a, b) = (&old[old_from..], &new[new_from..]);
    let mut config = TextDiff::configure();
    if let Some(d) = deadline {
        config.deadline(Instant::now() + d);
    }
    let words = config.diff_unicode_words(a, b);

    let mut merged: Vec<Change> = Vec::new();
    let (mut old_at, mut new_at) = (0, 0);
    // Where the unchanged text since the last change starts in `b`
    let mut gap_from: Option<usize> = None;
    for change in words.iter_all_changes() {
        let len = change.value().len();
        let (old_start, new_start) = (old_at, new_at);
        match change.tag() {
            ChangeTag::Equal => {
                gap_from.get_or_insert(new_at);
                old_at += len;
                new_at += len;
                continue;
            }
            ChangeTag::Delete => old_at += len,
            ChangeTag::Insert => new_at += len,
        }
        let joins = gap_from.is_none_or(|from| {
            let gap = &b[from..new_start];
            gap.trim().is_empty() && gap.matches('\n').count() < 2
        });
        match merged.last_mut() {
            Some(last) if joins => {
                last.old.end = old_at;
                last.new.end = new_at;
            }
            _ => merged.push(Change {
                old: old_start..old_at,
                new: new_start..new_at,
            }),
        }
        gap_from = None;
    }

    let pieces = merged
        .into_iter()
        .flat_map(|change| split_paragraphs(b, change))
        .collect();
    whole_paragraphs(b, pieces)
        .into_iter()
        .filter_map(|change| {
            let change = narrow(a, b, change);
            let (old_range, new_range) = (trim(a, change.old), trim(b, change.new));
            (!old_range.is_empty() || !new_range.is_empty()).then(|| Change {
                old: old_from + old_range.start..old_from + old_range.end,
                new: new_from + new_range.start..new_from + new_range.end,
            })
        })
        .collect()
}

/// `changes` in `b`, with those in a paragraph that is mostly changed made one change over the
/// whole paragraph: a rewrite reads better as one range than as the words it happens to share.
fn whole_paragraphs(b: &str, changes: Vec<Change>) -> Vec<Change> {
    let solid = |text: &str| text.chars().filter(|c| !c.is_whitespace()).count();
    let mut out: Vec<Change> = Vec::new();
    let mut rest = changes.into_iter().peekable();
    for para in paragraphs(b) {
        let mut inside: Vec<Change> = Vec::new();
        while let Some(c) = rest.next_if(|c| c.new.start <= para.end) {
            if c.new.start < para.start && c.new.end <= para.start {
                out.push(c);
            } else {
                inside.push(c);
            }
        }
        let changed: usize = inside.iter().map(|c| solid(&b[c.new.clone()])).sum();
        if inside.is_empty() || changed * 2 < solid(&b[para.clone()]) {
            out.extend(inside);
            continue;
        }
        let old_start = inside.iter().map(|c| c.old.start).min().unwrap_or(0);
        let old_end = inside.iter().map(|c| c.old.end).max().unwrap_or(0);
        out.push(Change {
            old: old_start..old_end,
            new: para,
        });
    }
    out.extend(rest);
    out
}

/// The paragraphs of `text`: runs of lines with text, between blank lines.
fn paragraphs(text: &str) -> Vec<Range<usize>> {
    let mut out = Vec::new();
    let (mut start, mut at) = (None, 0);
    for line in text.split_inclusive('\n') {
        match (line.trim().is_empty(), start) {
            (true, Some(from)) => {
                out.push(from..at);
                start = None;
            }
            (false, None) => start = Some(at),
            _ => {}
        }
        at += line.len();
    }
    if let Some(from) = start {
        out.push(from..text.len());
    }
    out
}

/// A change as one change per paragraph of its new text, without the blank lines around them.
/// The old text stays with the first piece.
fn split_paragraphs(b: &str, change: Change) -> Vec<Change> {
    let pieces = paragraphs(&b[change.new.clone()]);
    if pieces.is_empty() {
        return vec![change];
    }
    pieces
        .into_iter()
        .enumerate()
        .map(|(i, piece)| Change {
            old: if i == 0 {
                change.old.clone()
            } else {
                change.old.end..change.old.end
            },
            new: change.new.start + piece.start..change.new.start + piece.end,
        })
        .collect()
}

/// A single long word replaced by another that shares its start and end, narrowed to what
/// differs, when that still leaves new text to show.
fn narrow(a: &str, b: &str, change: Change) -> Change {
    let (old, new) = (&a[change.old.clone()], &b[change.new.clone()]);
    let one_word = |w: &str| !w.is_empty() && !w.contains(char::is_whitespace);
    if !one_word(old) || !one_word(new) || old.len().min(new.len()) < LONG_WORD {
        return change;
    }
    let prefix: usize = old
        .chars()
        .zip(new.chars())
        .take_while(|(x, y)| x == y)
        .map(|(c, _)| c.len_utf8())
        .sum();
    let suffix: usize = old[prefix..]
        .chars()
        .rev()
        .zip(new[prefix..].chars().rev())
        .take_while(|(x, y)| x == y)
        .map(|(c, _)| c.len_utf8())
        .sum();
    let new_mid = prefix..new.len() - suffix;
    if new_mid.is_empty() || prefix + suffix < old.len().min(new.len()) / 2 {
        return change;
    }
    Change {
        old: change.old.start + prefix..change.old.end - suffix,
        new: change.new.start + new_mid.start..change.new.start + new_mid.end,
    }
}

/// `range` without white space at its ends; empty at its start when all white space.
fn trim(text: &str, range: Range<usize>) -> Range<usize> {
    let slice = &text[range.clone()];
    let start = range.start + (slice.len() - slice.trim_start().len());
    let end = range.end - (slice.len() - slice.trim_end().len());
    if start >= end {
        range.start..range.start
    } else {
        start..end
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn new_quotes(old: &str, new: &str) -> Vec<String> {
        changed_ranges(old, new, None)
            .into_iter()
            .map(|c| new[c.new].to_string())
            .collect()
    }

    #[test]
    fn one_changed_word_is_one_range() {
        let old = "# T\n\nThe quick brown fox jumps.\n";
        let new = "# T\n\nThe quick red fox jumps.\n";
        assert_eq!(new_quotes(old, new), ["red"]);
    }

    #[test]
    fn words_with_only_spaces_between_merge() {
        let old = "The quick brown fox jumps over the dog.\n";
        let new = "The slow red fox jumps over the cat.\n";
        assert_eq!(new_quotes(old, new), ["slow red", "cat"]);
    }

    #[test]
    fn identical_and_line_endings_only_give_nothing() {
        assert!(changed_ranges("a b\nc\n", "a b\nc\n", None).is_empty());
        assert!(changed_ranges("a b\nc\n", "a b\r\nc\r\n", None).is_empty());
        assert!(changed_ranges("a\nb", "a\nb\n", None).is_empty());
        assert!(changed_ranges("a\n", "\u{feff}a\n", None).is_empty());
        assert!(changed_ranges("a b\n", "a  b\n", None).is_empty());
    }

    #[test]
    fn offsets_are_in_the_raw_text() {
        let new = "\u{feff}one\r\ntwo three five\r\n";
        let changes = changed_ranges("one\ntwo four five\n", new, None);
        assert_eq!(changes.len(), 1);
        assert_eq!(&new[changes[0].new.clone()], "three");
    }

    #[test]
    fn an_added_paragraph_is_one_range_per_paragraph() {
        let old = "# T\n\nend\n";
        let new = "# T\n\nFirst new.\nStill first.\n\nSecond new.\n\nend\n";
        assert_eq!(
            new_quotes(old, new),
            ["First new.\nStill first.", "Second new."]
        );
    }

    #[test]
    fn a_deletion_is_an_empty_new_range_with_the_old_text() {
        let old = "The very quick fox.\n";
        let new = "The quick fox.\n";
        let changes = changed_ranges(old, new, None);
        assert_eq!(changes.len(), 1);
        assert!(changes[0].new.is_empty());
        assert_eq!(&old[changes[0].old.clone()], "very");
    }

    #[test]
    fn a_deleted_line_is_one_deletion() {
        let old = "a\n\nGone line.\n\nb\n";
        let new = "a\n\nb\n";
        let changes = changed_ranges(old, new, None);
        assert_eq!(changes.len(), 1);
        assert_eq!(&old[changes[0].old.clone()], "Gone line.");
    }

    #[test]
    fn paragraphs_the_line_diff_runs_together_still_get_words() {
        let old = "# Plan\n\nWe ship on Friday with the old parser.\n\nRisks are low.\n";
        let new = "# Plan\n\nWe ship on Monday with the new parser.\n\nRisks are low, see [notes](x.md).\n\nA new section.\n";
        let quotes = new_quotes(old, new);
        assert_eq!(&quotes[..2], ["Monday", "new"]);
        assert_eq!(quotes.last().unwrap(), "A new section.");
    }

    #[test]
    fn a_deleted_word_inside_a_paragraph_stays_a_deletion() {
        let old = "# P\n\nA.\n\nThe very risky part.\n\nLow.\n";
        let new = "# P\n\nB.\n\nThe risky part.\n\nLow, see x.\n\nNew.\n";
        let changes = changed_ranges(old, new, None);
        let deleted: Vec<_> = changes.iter().filter(|c| c.new.is_empty()).collect();
        assert_eq!(deleted.len(), 1);
        assert_eq!(&old[deleted[0].old.clone()], "very");
        // A short paragraph that is mostly new is one range
        assert_eq!(new_quotes(old, new), ["B.", "", "Low, see x.", "New."]);
    }

    #[test]
    fn a_rewritten_block_is_one_range() {
        let old = "Alpha beta gamma delta.\n";
        let new = "Something else entirely here.\n";
        assert_eq!(new_quotes(old, new), ["Something else entirely here."]);
    }

    #[test]
    fn a_long_word_changed_inside_is_narrowed() {
        let old = "See https://example.com/api/v1/users for it.\n";
        let new = "See https://example.com/api/v2/users for it.\n";
        let quotes = new_quotes(old, new);
        assert_eq!(quotes.len(), 1);
        assert!(
            quotes[0].contains('2') && quotes[0].len() < 10,
            "{quotes:?}"
        );
    }
}
