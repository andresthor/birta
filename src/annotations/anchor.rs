//! Finding a stored annotation again in a file that may have changed since.

use serde::Serialize;

use super::{Annotation, Span};

/// Where an annotation sits in the file as it is now.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    /// At the range it was made on.
    Anchored,
    /// Found again at another range after the file changed.
    Moved,
    /// Not found: listed, but not tied to any text.
    Orphaned,
}

/// An annotation's place in the current source.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Anchor {
    pub status: Status,
    /// Source byte range now.
    pub range: Option<Span>,
    /// 1-based inclusive source lines of `range`.
    pub lines: Option<Span>,
}

impl Anchor {
    const ORPHANED: Anchor = Anchor {
        status: Status::Orphaned,
        range: None,
        lines: None,
    };
}

/// Re-anchors `annotation` in `source` (whose rev is `rev`), or orphans it when `source` is
/// `None` (the file is gone or unreadable).
///
/// In order: the stored range when the rev is unchanged; the one exact match of prefix, quote
/// and suffix, or the one nearest the line hint; the quote alone, likewise; else orphaned. A
/// tie for nearest is no match.
pub fn reanchor(annotation: &Annotation, source: Option<&str>, rev: Option<&str>) -> Anchor {
    let starts = source.map(line_starts).unwrap_or_default();
    reanchor_in(annotation, source.map(|s| (s, starts.as_slice())), rev)
}

/// [`reanchor`] for every annotation on one file, reading the source's lines once.
pub fn reanchor_all(
    annotations: &[Annotation],
    source: Option<&str>,
    rev: Option<&str>,
) -> Vec<Anchor> {
    let starts = source.map(line_starts).unwrap_or_default();
    annotations
        .iter()
        .map(|a| reanchor_in(a, source.map(|s| (s, starts.as_slice())), rev))
        .collect()
}

fn reanchor_in(
    annotation: &Annotation,
    source: Option<(&str, &[usize])>,
    rev: Option<&str>,
) -> Anchor {
    let (Some((source, starts)), Some(stored)) = (source, annotation.range) else {
        return Anchor::ORPHANED;
    };
    let at = |range: Span, status| Anchor {
        status,
        range: Some(range),
        lines: Some(lines_of(starts, range)),
    };
    if rev == Some(annotation.rev.as_str())
        && source.get(stored.start..stored.end) == Some(annotation.quote.as_str())
    {
        return at(stored, Status::Anchored);
    }
    let quote = annotation.quote.as_str();
    if quote.is_empty() {
        return Anchor::ORPHANED;
    }
    let hint = annotation.lines.map_or(1, |l| l.start);
    let with_context = format!("{}{quote}{}", annotation.prefix, annotation.suffix);
    let skip = annotation.prefix.len();
    let found = nearest(source, starts, &with_context, skip, hint)
        .map(|start| start + skip)
        .or_else(|| nearest(source, starts, quote, 0, hint));
    match found {
        Some(start) => {
            let range = Span {
                start,
                end: start + quote.len(),
            };
            let status = if range == stored {
                Status::Anchored
            } else {
                Status::Moved
            };
            at(range, status)
        }
        None => Anchor::ORPHANED,
    }
}

/// The start of the match of `needle` whose line `skip` bytes in is nearest `hint`, unless two
/// are equally near.
fn nearest(
    source: &str,
    starts: &[usize],
    needle: &str,
    skip: usize,
    hint: usize,
) -> Option<usize> {
    let mut best: Option<(usize, usize)> = None;
    let mut tied = false;
    for start in find_all(source, needle) {
        let distance = line_of(starts, start + skip).abs_diff(hint);
        match best {
            Some((d, _)) if distance > d => {}
            Some((d, _)) if distance == d => tied = true,
            _ => {
                best = Some((distance, start));
                tied = false;
            }
        }
    }
    best.filter(|_| !tied).map(|(_, start)| start)
}

/// Byte offsets of the matches of `needle` in `source`, in linear time; overlapping repeats
/// count once.
pub(super) fn find_all<'a>(source: &'a str, needle: &'a str) -> impl Iterator<Item = usize> + 'a {
    (!needle.is_empty())
        .then(|| source.match_indices(needle).map(|(at, _)| at))
        .into_iter()
        .flatten()
}

/// Byte offset of the start of each line.
pub(super) fn line_starts(source: &str) -> Vec<usize> {
    std::iter::once(0)
        .chain(source.match_indices('\n').map(|(i, _)| i + 1))
        .collect()
}

/// The 1-based line holding byte `at`.
fn line_of(starts: &[usize], at: usize) -> usize {
    starts.partition_point(|&s| s <= at)
}

/// The 1-based inclusive lines a byte range covers.
pub(super) fn lines_of(starts: &[usize], range: Span) -> Span {
    let start = line_of(starts, range.start);
    let last = if range.end > range.start {
        range.end - 1
    } else {
        range.start
    };
    Span {
        start,
        end: line_of(starts, last).max(start),
    }
}
