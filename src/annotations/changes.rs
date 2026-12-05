//! The changed text between what an agent read and the file now, as notes to add.

use std::ops::Range;
use std::time::Duration;

use birta_core::diff::changed_ranges;
use serde::Serialize;

use super::anchor::{line_starts, lines_of};
use super::{MAX_QUOTE, NewNote, Span, floor_boundary};

/// A change that got no note, and why.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Unplaced {
    /// 1-based lines of the old text for a deletion, of the file now otherwise.
    pub lines: Span,
    /// `deleted` (the file has no text left to mark) or `too_long` (a line over the note limit).
    pub why: &'static str,
}

/// One note per changed range of `new` against `old`, uncommented, in file order: see
/// [`changed_ranges`]. A deletion marks the next word, or the last one before it at the end of
/// the file, and keeps the deleted text. A range over [`MAX_QUOTE`] bytes is split at lines.
pub fn changed_notes(old: &str, new: &str) -> (Vec<NewNote>, Vec<Unplaced>) {
    let mut notes = Vec::new();
    let mut unplaced = Vec::new();
    for change in changed_ranges(old, new, Some(Duration::from_secs(5))) {
        if change.new.is_empty() {
            let removed = &old[change.old.clone()];
            let removed = &removed[..floor_boundary(removed, removed.len().min(MAX_QUOTE))];
            match word_near(new, change.new.start) {
                Some(range) => notes.push(NewNote {
                    range,
                    comment: String::new(),
                    exact: true,
                    removed: Some(removed.to_string()),
                }),
                None => unplaced.push(Unplaced {
                    lines: line_span(old, &change.old),
                    why: "deleted",
                }),
            }
            continue;
        }
        let mut start = change.new.start;
        while start < change.new.end {
            // Each piece starts at text, as a whole change does
            let rest = &new[start..change.new.end];
            start += rest.len() - rest.trim_start().len();
            if start >= change.new.end {
                break;
            }
            let end = piece_end(new, start, change.new.end);
            if end == start {
                let line_end = new[start..].find('\n').map_or(new.len(), |i| start + i);
                unplaced.push(Unplaced {
                    lines: line_span(new, &(start..line_end)),
                    why: "too_long",
                });
                start = line_end.min(change.new.end);
                continue;
            }
            let piece = new[start..end].trim_end();
            notes.push(NewNote {
                range: start..start + piece.len(),
                comment: String::new(),
                exact: true,
                removed: None,
            });
            start = end;
        }
    }
    (notes, unplaced)
}

/// Where a piece of `start..end` within [`MAX_QUOTE`] bytes ends: at `end`, else after the last
/// whole line that fits; `start` when not even its first line fits.
fn piece_end(text: &str, start: usize, end: usize) -> usize {
    if end - start <= MAX_QUOTE {
        return end;
    }
    let window = &text[start..floor_boundary(text, start + MAX_QUOTE)];
    window.rfind('\n').map_or(start, |i| start + i + 1)
}

/// The word at or after byte `at`, or the last one before it: a run of text without white space.
fn word_near(text: &str, at: usize) -> Option<Range<usize>> {
    let after = text[at..]
        .find(|c: char| !c.is_whitespace())
        .map(|i| at + i);
    let range = match after {
        Some(from) => {
            let end = text[from..]
                .find(char::is_whitespace)
                .map_or(text.len(), |i| from + i);
            from..end
        }
        None => {
            let end = text[..at].trim_end().len();
            let from = text[..end]
                .char_indices()
                .rev()
                .find(|(_, c)| c.is_whitespace())
                .map_or(0, |(i, c)| i + c.len_utf8());
            from..end
        }
    };
    Some(range).filter(|r| !r.is_empty() && r.len() <= MAX_QUOTE)
}

fn line_span(text: &str, range: &Range<usize>) -> Span {
    lines_of(
        &line_starts(text),
        Span {
            start: range.start,
            end: range.end,
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn quotes(old: &str, new: &str) -> Vec<String> {
        changed_notes(old, new)
            .0
            .into_iter()
            .map(|n| new[n.range].to_string())
            .collect()
    }

    #[test]
    fn one_note_per_changed_range() {
        let old = "# T\n\nThe quick brown fox.\n\nthree\n";
        let new = "# T\n\nThe quick red fox.\n\nthree\nfour\n";
        assert_eq!(quotes(old, new), ["red", "four"]);
    }

    #[test]
    fn a_deletion_marks_the_next_word_and_keeps_the_text() {
        let old = "The very quick fox.\n";
        let new = "The quick fox.\n";
        let (notes, unplaced) = changed_notes(old, new);
        assert!(unplaced.is_empty());
        assert_eq!(&new[notes[0].range.clone()], "quick");
        assert_eq!(notes[0].removed.as_deref(), Some("very"));
    }

    #[test]
    fn a_deletion_at_the_end_marks_the_word_before() {
        let (notes, _) = changed_notes("one two\nthree\n", "one two\n");
        assert_eq!(notes[0].range, 4..7);
        assert_eq!(notes[0].removed.as_deref(), Some("three"));
    }

    #[test]
    fn deleting_everything_is_unplaced() {
        let (notes, unplaced) = changed_notes("a\nb\n", "");
        assert!(notes.is_empty());
        assert_eq!(
            unplaced,
            [Unplaced {
                lines: Span { start: 1, end: 2 },
                why: "deleted"
            }]
        );
    }

    #[test]
    fn a_large_range_splits_at_lines() {
        let line = "x".repeat(1000);
        let new: String = (0..20).map(|_| format!("{line}\n")).collect();
        let (notes, unplaced) = changed_notes("", &new);
        assert!(unplaced.is_empty());
        assert!(notes.len() >= 3);
        assert!(notes.iter().all(|n| n.range.len() <= MAX_QUOTE));
        assert_eq!(notes.first().unwrap().range.start, 0);
        assert_eq!(notes.last().unwrap().range.end, new.len() - 1);
    }

    #[test]
    fn a_line_over_the_limit_is_unplaced() {
        let new = format!("ok\n{}\n", "x".repeat(MAX_QUOTE + 1));
        let (_, unplaced) = changed_notes("", &new);
        assert_eq!(quotes("", &new), ["ok"]);
        assert_eq!(unplaced[0].why, "too_long");
        assert_eq!(unplaced[0].lines, Span { start: 2, end: 2 });
    }
}
