//! Mapping text selected in rendered HTML back to its markdown source.
//!
//! The page knows the `data-sourcepos` lines of the block a selection sits
//! in and the text it shows, which differs from the source: smart
//! punctuation, escapes, entities and markup are gone. [`locate`] walks the
//! block's text nodes with a map back to source bytes, finds the selected
//! text there, and returns the source range behind it.

use std::collections::HashMap;
use std::ops::{Range, RangeInclusive};

use comrak::nodes::{AstNode, NodeValue};
use comrak::{Arena, parse_document};

use crate::obsidian::{self, Lines};
use crate::render::{RenderOptions, comrak_options};

/// Text selected on a rendered page, as [`locate`] takes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Selection<'a> {
    /// 1-based source lines of the block the selection sits in, as the
    /// `data-sourcepos` attribute of its element gives them (`3:1-5:12` is
    /// `3..=5`). For a selection across blocks, the first block's start to the
    /// last block's end.
    pub lines: RangeInclusive<usize>,
    /// The selected text as the page shows it.
    pub quote: &'a str,
    /// Rendered text just before the selection, used to tell repeats of the
    /// quote apart; empty when unknown. Only its last [`CONTEXT`] characters
    /// count. Source text here (`**`, straight quotes) matches nothing, so a
    /// stored source anchor is re-found by searching the source, not here.
    pub prefix: &'a str,
    /// Rendered text just after the selection, as `prefix`; only its first
    /// [`CONTEXT`] characters count.
    pub suffix: &'a str,
}

/// Where a [`Selection`] sits in the source, from [`locate`].
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Located {
    /// Byte range in the source, always inside the selection's lines and on
    /// character boundaries. Covers the selected text and any markup between
    /// its first and last character. When the selection takes in all of an
    /// emphasis, link or code span, the range takes in its delimiters too.
    pub range: Range<usize>,
    /// Why the selection could not be mapped exactly, in which case `range`
    /// is all of the selection's lines, without the last line ending.
    pub approximate: Option<Approximate>,
}

/// Why [`locate`] fell back to a selection's whole lines.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Approximate {
    /// The quote is empty or only white space.
    Empty,
    /// The quote is not on the selection's lines.
    Missing,
    /// The quote is there more than once, and the context doesn't choose one.
    Ambiguous,
    /// The quote is there once, but its source range can't be told exactly:
    /// it crosses table cells, or text whose source the map lost.
    Unmapped,
}

/// How many characters of [`Selection::prefix`] and [`Selection::suffix`]
/// are compared, white space aside.
pub const CONTEXT: usize = 64;

/// Find the source behind text selected on a page that [`render`] built from
/// `markdown` with the same `opts`.
///
/// Returns `None` only when `selection.lines` names no line of `markdown`.
/// A quote that can't be pinned to one place in those lines (not there,
/// empty, repeated without context to choose, across table cells, or through
/// text the map can't follow) gives the lines' whole range, with the reason
/// in [`Located::approximate`]. A quote copied from the source itself, such as
/// one selected in the raw view, is found too.
///
/// [`render`]: crate::render::render
///
/// ```
/// use birta_core::locate::{Selection, locate};
/// use birta_core::render::RenderOptions;
///
/// let markdown = "# Notes\n\nIt's a **bold** \"claim\" -- or not.\n";
/// let selection = Selection {
///     lines: 3..=3,
///     quote: "bold “claim”",
///     prefix: "It’s a ",
///     suffix: " – or not.",
/// };
/// let found = locate(markdown, &RenderOptions::default(), &selection).unwrap();
///
/// assert_eq!(&markdown[found.range], "**bold** \"claim\"");
/// assert_eq!(found.approximate, None);
/// ```
pub fn locate(
    markdown: &str,
    opts: &RenderOptions<'_>,
    selection: &Selection<'_>,
) -> Option<Located> {
    let lines = Lines::new(markdown);
    let block = block_span(markdown, &lines.starts, &selection.lines)?;
    let approximate = |why| Located {
        range: block.clone(),
        approximate: Some(why),
    };

    let quote: Vec<char> = normalize(selection.quote.chars())
        .into_iter()
        .map(|(c, _)| c)
        .collect();
    let quote = trim(&quote);
    if quote.is_empty() {
        return Some(approximate(Approximate::Empty));
    }
    // Capped, as each occurrence of the quote is scored against them
    let mut prefix: Vec<char> = selection
        .prefix
        .chars()
        .rev()
        .filter(|c| !c.is_whitespace())
        .take(CONTEXT)
        .collect();
    prefix.reverse();
    let suffix: Vec<char> = selection
        .suffix
        .chars()
        .filter(|c| !c.is_whitespace())
        .take(CONTEXT)
        .collect();

    let options = comrak_options(opts);
    let arena = Arena::new();
    let root = parse_document(&arena, markdown, &options);
    let text = rendered_text(root, markdown, &lines, &selection.lines, &block);

    let norm = normalize(text.chars.iter().map(|c| c.c));
    let found = match pick(&norm, quote, &prefix, &suffix) {
        Pick::One(at) => text
            .source_range(markdown, &norm, at, quote.len())
            .ok_or(Approximate::Unmapped),
        Pick::Tie => Err(Approximate::Ambiguous),
        // Not in the rendered text: it may be the source itself (raw view, code)
        Pick::None => {
            let source: Vec<(usize, char)> = markdown[block.clone()]
                .char_indices()
                .map(|(i, c)| (block.start + i, c))
                .collect();
            let norm = normalize(source.iter().map(|&(_, c)| c));
            match pick(&norm, quote, &prefix, &suffix) {
                Pick::One(at) => {
                    let (first, _) = source[norm[at].1];
                    let (last, c) = source[norm[at + quote.len() - 1].1];
                    Ok(first..last + c.len_utf8())
                }
                Pick::Tie => Err(Approximate::Ambiguous),
                Pick::None => Err(Approximate::Missing),
            }
        }
    };
    Some(match found {
        // Rendered order can differ from source order (footnotes come last)
        Ok(range)
            if block.start <= range.start && range.start <= range.end && range.end <= block.end =>
        {
            Located {
                range,
                approximate: None,
            }
        }
        Ok(_) => approximate(Approximate::Unmapped),
        Err(why) => approximate(why),
    })
}

/// Lines `lines` of `source` without the last line's ending, and without a
/// leading BOM.
fn block_span(
    source: &str,
    line_starts: &[usize],
    lines: &RangeInclusive<usize>,
) -> Option<Range<usize>> {
    let (first, last) = (*lines.start(), *lines.end());
    if first == 0 || first > last || first > line_starts.len() {
        return None;
    }
    let mut start = line_starts[first - 1];
    if start == 0 && source.starts_with('\u{feff}') {
        start = '\u{feff}'.len_utf8();
    }
    let end = line_starts.get(last).map_or(source.len(), |next| next - 1);
    let end = if source[..end].ends_with('\r') {
        end - 1
    } else {
        end
    };
    Some(start..end.max(start))
}

/// One character of rendered text.
struct RenderedChar {
    c: char,
    /// The source bytes it came from, when known.
    source: Option<Range<usize>>,
    /// Which table cell it sits in, if any.
    cell: Option<usize>,
}

/// Inline markup around part of the rendered text, which a selection of all
/// of that part takes in.
struct Container {
    /// Indices into [`RenderedText::chars`].
    chars: Range<usize>,
    depth: usize,
    kind: Kind,
}

enum Kind {
    /// A run of one of these bytes on each side, at most `max` long.
    Delimiters {
        bytes: &'static [u8],
        max: usize,
    },
    Link,
    WikiLink,
    /// A code span, whose whole source range is known.
    Code(Range<usize>),
}

/// The rendered text of the blocks on a range of lines, as a selection on
/// the page reads it.
#[derive(Default)]
struct RenderedText {
    chars: Vec<RenderedChar>,
    containers: Vec<Container>,
}

/// Where a text or code node's characters came from in the source.
enum NodeSource {
    /// Each character's source range, `None` where the map is lost.
    Chars(Vec<Option<Range<usize>>>),
    /// A code span: its whole range, backticks included, and its characters.
    Code(Range<usize>, Vec<Option<Range<usize>>>),
}

fn rendered_text<'a>(
    root: &'a AstNode<'a>,
    source: &str,
    text_lines: &Lines<'_>,
    lines: &RangeInclusive<usize>,
    block: &Range<usize>,
) -> RenderedText {
    let mut walker = Walker {
        lines: lines.clone(),
        block: block.clone(),
        sources: node_sources(root, source, text_lines, lines),
        text: RenderedText::default(),
        cell: None,
        cells: 0,
    };
    for child in root.children() {
        walker.walk(child, 0);
    }
    walker.text
}

/// Source maps for the text and code nodes in blocks on `lines`.
fn node_sources<'a>(
    root: &'a AstNode<'a>,
    source: &str,
    text_lines: &Lines<'_>,
    lines: &RangeInclusive<usize>,
) -> HashMap<usize, NodeSource> {
    let mut nodes: Vec<_> = root
        .descendants()
        .filter(|node| {
            matches!(
                node.data.borrow().value,
                NodeValue::Text(_) | NodeValue::Code(_)
            ) && node
                .ancestors()
                .find(|a| a.data.borrow().value.block())
                .is_some_and(|b| overlaps(b, lines))
        })
        .collect();
    // In source order, so an earlier identical text can't stand in for a later
    // node; footnote definitions come last in the tree
    nodes.sort_by_key(|node| {
        let pos = node.data.borrow().sourcepos.start;
        (pos.line, pos.column)
    });
    let blocks = obsidian::literal_blocks(root, source);
    let mut cursor = 0;
    let mut sources = HashMap::new();
    for node in nodes {
        let data = node.data.borrow();
        let earliest = obsidian::earliest_start(&text_lines.starts, data.sourcepos);
        let found = match &data.value {
            NodeValue::Text(literal) => {
                let found = obsidian::source_of(
                    text_lines,
                    node,
                    literal,
                    data.sourcepos,
                    cursor.max(earliest),
                )
                .or_else(|| {
                    obsidian::source_of(text_lines, node, literal, data.sourcepos, earliest)
                });
                let chars = match found {
                    Some((raw, Some(map))) => {
                        cursor = cursor.max(raw.offset + raw.text.len());
                        let at = |i: usize| map.get(i).map(|&m| raw.offset.wrapping_add(m));
                        literal
                            .char_indices()
                            .map(|(i, c)| Some(at(i)?..at(i + c.len_utf8())?))
                            .collect()
                    }
                    _ => vec![None; literal.chars().count()],
                };
                NodeSource::Chars(chars)
            }
            NodeValue::Code(code) => {
                let literal = &code.literal;
                let Some(span) =
                    obsidian::code_span_after(source, cursor.max(earliest), literal, &blocks)
                else {
                    sources.insert(
                        key(node),
                        NodeSource::Chars(vec![None; literal.chars().count()]),
                    );
                    continue;
                };
                cursor = span.end;
                let fence = source[span.clone()]
                    .bytes()
                    .take_while(|&b| b == b'`')
                    .count();
                let inner = span.start + fence..span.end - fence;
                // Padding is at most one space a side; anything else (line
                // breaks, `\|`) is beyond a byte-for-byte map
                let at = source[inner.clone()]
                    .find(literal.as_str())
                    .filter(|_| inner.len() - literal.len() <= 2)
                    .map(|i| inner.start + i);
                let chars = literal
                    .char_indices()
                    .map(|(i, c)| at.map(|at| at + i..at + i + c.len_utf8()))
                    .collect();
                NodeSource::Code(span, chars)
            }
            _ => continue,
        };
        sources.insert(key(node), found);
    }
    sources
}

fn key<'a>(node: &'a AstNode<'a>) -> usize {
    node as *const _ as usize
}

/// Whether a block node shares a line with `lines`.
fn overlaps<'a>(node: &'a AstNode<'a>, lines: &RangeInclusive<usize>) -> bool {
    let pos = node.data.borrow().sourcepos;
    pos.start.line <= *lines.end() && *lines.start() <= pos.end.line
}

struct Walker {
    lines: RangeInclusive<usize>,
    block: Range<usize>,
    sources: HashMap<usize, NodeSource>,
    text: RenderedText,
    cell: Option<usize>,
    cells: usize,
}

impl Walker {
    fn walk<'a>(&mut self, node: &'a AstNode<'a>, depth: usize) {
        let value = node.data.borrow().value.clone();
        if value.block() {
            if !overlaps(node, &self.lines) {
                return;
            }
            self.separate();
            let outer = self.cell;
            if matches!(value, NodeValue::TableCell) {
                self.cells += 1;
                self.cell = Some(self.cells);
            }
            for child in node.children() {
                self.walk(child, depth + 1);
            }
            self.cell = outer;
            self.separate();
            return;
        }
        let kind = match &value {
            NodeValue::Text(_) | NodeValue::Code(_) => {
                self.push_text(node);
                return;
            }
            NodeValue::SoftBreak | NodeValue::LineBreak => {
                self.separate();
                return;
            }
            // Alt text, raw HTML and math don't show as selectable text
            NodeValue::Image(_)
            | NodeValue::HtmlInline(_)
            | NodeValue::Math(_)
            | NodeValue::FootnoteReference(_)
            | NodeValue::FrontMatter(_) => {
                self.separate();
                return;
            }
            NodeValue::ShortCode(code) => {
                for c in code.emoji.chars() {
                    self.push(c, None);
                }
                return;
            }
            NodeValue::Emph => Some(Kind::Delimiters {
                bytes: b"*_",
                max: 1,
            }),
            NodeValue::Strong => Some(Kind::Delimiters {
                bytes: b"*_",
                max: 2,
            }),
            NodeValue::Strikethrough => Some(Kind::Delimiters {
                bytes: b"~",
                max: 2,
            }),
            NodeValue::Highlight => Some(Kind::Delimiters {
                bytes: b"=",
                max: 2,
            }),
            NodeValue::Link(_) => Some(Kind::Link),
            NodeValue::WikiLink(_) => Some(Kind::WikiLink),
            _ => None,
        };
        let start = self.text.chars.len();
        for child in node.children() {
            self.walk(child, depth + 1);
        }
        if let Some(kind) = kind {
            self.text.containers.push(Container {
                chars: start..self.text.chars.len(),
                depth,
                kind,
            });
        }
    }

    fn push_text<'a>(&mut self, node: &'a AstNode<'a>) {
        let literal = match &node.data.borrow().value {
            NodeValue::Text(text) => text.to_string(),
            NodeValue::Code(code) => code.literal.clone(),
            _ => return,
        };
        let (span, chars) = match self.sources.remove(&key(node)) {
            Some(NodeSource::Chars(chars)) => (None, chars),
            Some(NodeSource::Code(span, chars)) => (Some(span), chars),
            None => (None, Vec::new()),
        };
        let start = self.text.chars.len();
        for (i, c) in literal.chars().enumerate() {
            let source = chars.get(i).cloned().flatten();
            match source {
                // Text of a block that runs past the selected lines
                Some(ref range) if !self.inside(range) => self.separate(),
                _ => self.push(c, source),
            }
        }
        if let Some(span) = span.filter(|span| self.inside(span)) {
            self.text.containers.push(Container {
                chars: start..self.text.chars.len(),
                depth: usize::MAX,
                kind: Kind::Code(span),
            });
        }
    }

    fn inside(&self, range: &Range<usize>) -> bool {
        self.block.start <= range.start && range.end <= self.block.end
    }

    fn push(&mut self, c: char, source: Option<Range<usize>>) {
        self.text.chars.push(RenderedChar {
            c,
            source,
            cell: self.cell,
        });
    }

    /// A break between blocks or lines, which reads as white space.
    fn separate(&mut self) {
        if self
            .text
            .chars
            .last()
            .is_some_and(|c| c.c != ' ' || c.source.is_some())
        {
            self.push(' ', None);
        }
    }
}

impl RenderedText {
    /// The source range of `len` normalized chars from `at`, widened over the
    /// delimiters of markup the selection takes in whole.
    fn source_range(
        &self,
        source: &str,
        norm: &[(char, usize)],
        at: usize,
        len: usize,
    ) -> Option<Range<usize>> {
        let first = norm[at].1;
        let last = norm[at + len - 1].1;
        let chars = &self.chars[first..=last];
        // Across table cells the range would take in the rows between them
        let cell = chars[0].cell;
        if chars
            .iter()
            .any(|c| c.cell != cell && !(c.c == ' ' && c.source.is_none()))
        {
            return None;
        }
        let mut start = chars[0].source.as_ref()?.start;
        let mut end = chars[chars.len() - 1].source.as_ref()?.end;
        let selected = first..last + 1;

        let mut closing: Vec<_> = self
            .containers
            .iter()
            .filter(|c| c.chars.end == selected.end && c.chars.start >= selected.start)
            .collect();
        closing.sort_by_key(|c| std::cmp::Reverse(c.depth));
        for container in closing {
            end = close(source, end, &container.kind)?;
        }
        let mut opening: Vec<_> = self
            .containers
            .iter()
            .filter(|c| c.chars.start == selected.start && c.chars.end <= selected.end)
            .collect();
        opening.sort_by_key(|c| std::cmp::Reverse(c.depth));
        for container in opening {
            start = open(source, start, &container.kind)?;
        }
        Some(start..end)
    }
}

/// Where a container's opening markup starts, given where its text starts.
fn open(source: &str, start: usize, kind: &Kind) -> Option<usize> {
    let before = &source[..start];
    match kind {
        Kind::Delimiters { bytes, max } => {
            let b = *before.as_bytes().last()?;
            bytes.contains(&b).then_some(())?;
            let run = before.bytes().rev().take_while(|&x| x == b).count();
            Some(start - run.min(*max))
        }
        Kind::Link => match before.as_bytes().last() {
            Some(b'[' | b'<') => Some(start - 1),
            // A bare autolink has no markup
            _ => Some(start),
        },
        Kind::WikiLink => {
            if before.ends_with("[[") {
                return Some(start - 2);
            }
            // The text is the alias after the target's `|`
            let line = before.rfind('\n').map_or(0, |i| i + 1);
            (before.ends_with('|')).then_some(())?;
            before[line..].rfind("[[").map(|i| line + i)
        }
        Kind::Code(span) => (span.start <= start).then_some(span.start),
    }
}

/// Where a container's closing markup ends, given where its text ends.
fn close(source: &str, end: usize, kind: &Kind) -> Option<usize> {
    let after = &source[end..];
    match kind {
        Kind::Delimiters { bytes, max } => {
            let b = *after.as_bytes().first()?;
            bytes.contains(&b).then_some(())?;
            let run = after.bytes().take_while(|&x| x == b).count();
            Some(end + run.min(*max))
        }
        Kind::Link => {
            if after.starts_with('>') {
                return Some(end + 1);
            }
            let Some(rest) = after.strip_prefix(']') else {
                return Some(end);
            };
            let tail = match rest.as_bytes().first() {
                Some(b'(') => destination(rest)?,
                Some(b'[') => rest.find(']')? + 1,
                _ => 0,
            };
            Some(end + 1 + tail)
        }
        Kind::WikiLink => after.starts_with("]]").then_some(end + 2),
        Kind::Code(span) => (end <= span.end).then_some(span.end),
    }
}

/// The length of the `(destination "title")` opening `text`, as CommonMark
/// reads it: a `<…>` or paren-balanced destination, then an optional title
/// in `"…"`, `'…'` or `(…)`.
fn destination(text: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    let skip_space = |mut at: usize| {
        while bytes.get(at).is_some_and(|b| b.is_ascii_whitespace()) {
            at += 1;
        }
        at
    };
    // The index of the first unescaped byte in `stops` from `at`
    let until = |mut at: usize, stops: &[u8]| {
        while let Some(&b) = bytes.get(at) {
            if b == b'\\' {
                at += 2;
            } else if stops.contains(&b) {
                return Some(at);
            } else {
                at += 1;
            }
        }
        None
    };
    let mut at = skip_space(1);
    if bytes.get(at) == Some(&b'<') {
        at = until(at + 1, b"<>\n")?;
        (bytes[at] == b'>').then_some(())?;
        at += 1;
    } else {
        let mut depth = 0usize;
        while let Some(&b) = bytes.get(at) {
            match b {
                b'\\' => at += 1,
                b'(' => depth += 1,
                b')' if depth == 0 => break,
                b')' => depth -= 1,
                _ if b.is_ascii_whitespace() || b.is_ascii_control() => break,
                _ => {}
            }
            at += 1;
        }
    }
    at = skip_space(at);
    let close = match bytes.get(at) {
        Some(b'"') => Some(b'"'),
        Some(b'\'') => Some(b'\''),
        Some(b'(') => Some(b')'),
        _ => None,
    };
    if let Some(close) = close {
        at = until(at + 1, &[close])? + 1;
        at = skip_space(at);
    }
    (bytes.get(at) == Some(&b')')).then_some(at + 1)
}

/// `chars` with each run of white space as one space, paired with the index
/// of the run's first char.
fn normalize(chars: impl Iterator<Item = char>) -> Vec<(char, usize)> {
    let mut norm: Vec<(char, usize)> = Vec::new();
    for (i, c) in chars.enumerate() {
        if c.is_whitespace() {
            if norm.last().is_none_or(|&(last, _)| last != ' ') {
                norm.push((' ', i));
            }
        } else {
            norm.push((c, i));
        }
    }
    norm
}

enum Pick {
    None,
    One(usize),
    Tie,
}

/// The occurrence of `quote` in `text` whose surroundings best match
/// `prefix` and `suffix`.
fn pick(text: &[(char, usize)], quote: &[char], prefix: &[char], suffix: &[char]) -> Pick {
    // Trimmed, so a match starts and ends on a char that is not white space
    let quote = trim(quote);
    if quote.is_empty() || quote.len() > text.len() {
        return Pick::None;
    }
    let mut best: Option<(usize, usize)> = None;
    let mut tied = false;
    for at in occurrences(text, quote) {
        let before = text[..at]
            .iter()
            .rev()
            .map(|&(c, _)| c)
            .filter(|c| *c != ' ');
        let after = text[at + quote.len()..]
            .iter()
            .map(|&(c, _)| c)
            .filter(|c| *c != ' ');
        let score =
            common(before, prefix.iter().rev().copied()) + common(after, suffix.iter().copied());
        match best {
            Some((_, top)) if score < top => {}
            Some((_, top)) if score == top => tied = true,
            _ => {
                best = Some((at, score));
                tied = false;
            }
        }
    }
    match best {
        None => Pick::None,
        Some(_) if tied => Pick::Tie,
        Some((at, _)) => Pick::One(at),
    }
}

/// Where `quote` starts in `text`, overlaps included, in linear time (KMP),
/// as both come from the page and may be long.
fn occurrences(text: &[(char, usize)], quote: &[char]) -> Vec<usize> {
    let mut fail = vec![0; quote.len()];
    let mut k = 0;
    for i in 1..quote.len() {
        while k > 0 && quote[i] != quote[k] {
            k = fail[k - 1];
        }
        if quote[i] == quote[k] {
            k += 1;
        }
        fail[i] = k;
    }
    let mut found = Vec::new();
    k = 0;
    for (i, &(c, _)) in text.iter().enumerate() {
        while k > 0 && c != quote[k] {
            k = fail[k - 1];
        }
        if c == quote[k] {
            k += 1;
        }
        if k == quote.len() {
            found.push(i + 1 - k);
            k = fail[k - 1];
        }
    }
    found
}

fn trim(chars: &[char]) -> &[char] {
    let start = chars.iter().position(|&c| c != ' ').unwrap_or(chars.len());
    let end = chars
        .iter()
        .rposition(|&c| c != ' ')
        .map_or(start, |i| i + 1);
    &chars[start..end]
}

/// How many leading items two sequences share.
fn common(a: impl Iterator<Item = char>, b: impl Iterator<Item = char>) -> usize {
    a.zip(b).take_while(|(x, y)| x == y).count()
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn with(
        opts: &RenderOptions<'_>,
        markdown: &str,
        lines: RangeInclusive<usize>,
        quote: &str,
        prefix: &str,
        suffix: &str,
    ) -> (String, bool) {
        let selection = Selection {
            lines,
            quote,
            prefix,
            suffix,
        };
        let found = locate(markdown, opts, &selection).expect("lines are in the document");
        (
            markdown[found.range].to_string(),
            found.approximate.is_some(),
        )
    }

    fn found(markdown: &str, lines: RangeInclusive<usize>, quote: &str) -> (String, bool) {
        with(&RenderOptions::default(), markdown, lines, quote, "", "")
    }

    fn exact(text: &str) -> (String, bool) {
        (text.to_string(), false)
    }

    fn approximate(text: &str) -> (String, bool) {
        (text.to_string(), true)
    }

    #[test]
    fn smart_punctuation_maps_back_to_ascii() {
        let md = "She said \"hi\" -- then left... it's done --- or not.\n";
        assert_eq!(
            found(md, 1..=1, "“hi” – then left…"),
            exact("\"hi\" -- then left...")
        );
        assert_eq!(
            found(md, 1..=1, "it’s done — or"),
            exact("it's done --- or")
        );
    }

    #[test]
    fn escapes_and_entities_map_back() {
        let md = "a \\*star\\* &amp; &copy; b\n";
        assert_eq!(
            found(md, 1..=1, "*star* & © b"),
            exact("\\*star\\* &amp; &copy; b")
        );
    }

    #[test]
    fn emphasis_selected_whole_takes_its_delimiters() {
        let md = "a *word* and __bold__ and ***both*** and ~~gone~~ end\n";
        assert_eq!(found(md, 1..=1, "word"), exact("*word*"));
        assert_eq!(found(md, 1..=1, "bold"), exact("__bold__"));
        assert_eq!(found(md, 1..=1, "both"), exact("***both***"));
        assert_eq!(found(md, 1..=1, "gone"), exact("~~gone~~"));
        assert_eq!(found(md, 1..=1, "a word"), exact("a *word*"));
        assert_eq!(
            found(md, 1..=1, "word and bold"),
            exact("*word* and __bold__")
        );
    }

    #[test]
    fn part_of_emphasis_stays_inside_it() {
        let md = "a *word* b\n";
        assert_eq!(found(md, 1..=1, "or"), exact("or"));
        assert_eq!(found(md, 1..=1, "ord b"), exact("ord* b"));
    }

    #[test]
    fn links_selected_whole_take_their_destination() {
        let md = "see [the docs](http://x.com/a_(b) \"T\") now, [ref][r], <https://y.com> and www.z.com.\n\n[r]: http://r.com\n";
        assert_eq!(
            found(md, 1..=1, "the docs"),
            exact("[the docs](http://x.com/a_(b) \"T\")")
        );
        assert_eq!(found(md, 1..=1, "docs"), exact("docs"));
        assert_eq!(found(md, 1..=1, "ref"), exact("[ref][r]"));
        assert_eq!(found(md, 1..=1, "https://y.com"), exact("<https://y.com>"));
        assert_eq!(found(md, 1..=1, "www.z.com"), exact("www.z.com"));
        assert_eq!(
            found(md, 1..=1, "see the docs now"),
            exact("see [the docs](http://x.com/a_(b) \"T\") now")
        );
    }

    #[test]
    fn emphasis_around_a_link_widens_twice() {
        let md = "x **[bold link](u)** y\n";
        assert_eq!(found(md, 1..=1, "bold link"), exact("**[bold link](u)**"));
    }

    #[test]
    fn wikilink_alias_takes_the_whole_link() {
        let opts = RenderOptions {
            wikilinks: true,
            ..Default::default()
        };
        let md = "see [[target|the alias]] and [[plain]] here\n";
        assert_eq!(
            with(&opts, md, 1..=1, "the alias", "", ""),
            exact("[[target|the alias]]")
        );
        assert_eq!(with(&opts, md, 1..=1, "plain", "", ""), exact("[[plain]]"));
    }

    #[test]
    fn code_spans() {
        let md = "run `cargo test` now, or `` a`b `` there\n";
        assert_eq!(found(md, 1..=1, "cargo test"), exact("`cargo test`"));
        assert_eq!(found(md, 1..=1, "cargo"), exact("cargo"));
        assert_eq!(found(md, 1..=1, "a`b"), exact("`` a`b ``"));
        assert_eq!(
            found(md, 1..=1, "run cargo test now"),
            exact("run `cargo test` now")
        );
    }

    #[test]
    fn table_cells() {
        let md = "| a | b |\n|---|---|\n| one | two \\| *three* |\n";
        assert_eq!(found(md, 3..=3, "two | three"), exact("two \\| *three*"));
        assert_eq!(found(md, 3..=3, "one"), exact("one"));
        // A range from one cell to the next would take the `|` along
        assert_eq!(
            found(md, 1..=3, "b one"),
            approximate("| a | b |\n|---|---|\n| one | two \\| *three* |")
        );
        assert_eq!(
            found(md, 3..=3, "one\ttwo"),
            approximate("| one | two \\| *three* |")
        );
    }

    #[test]
    fn front_matter_lines_count_from_the_top() {
        let opts = RenderOptions {
            front_matter: true,
            ..Default::default()
        };
        let md = "---\ntitle: \"world\"\n---\n\nHello \"world\"\n";
        let selection = Selection {
            lines: 5..=5,
            quote: "“world”",
            prefix: "",
            suffix: "",
        };
        let at = locate(md, &opts, &selection).unwrap();
        assert_eq!(&md[at.range], "\"world\"");
        assert_eq!(at.approximate, None);
        // Without the option the block is a heading, still found by its lines
        assert_eq!(found(md, 5..=5, "“world”"), exact("\"world\""));
    }

    #[test]
    fn crlf_line_endings() {
        let md = "line one\r\nsecond *line*\r\n\r\nnext\r\n";
        assert_eq!(
            found(md, 1..=2, "one\nsecond line"),
            exact("one\r\nsecond *line*")
        );
        assert_eq!(
            found(md, 1..=2, "missing"),
            approximate("line one\r\nsecond *line*")
        );
    }

    #[test]
    fn multibyte_text() {
        let md = "Þú sérð 🎉 \"þetta\" -- ✓ 🎉\n";
        assert_eq!(
            found(md, 1..=1, "🎉 “þetta” – ✓"),
            exact("🎉 \"þetta\" -- ✓")
        );
        assert_eq!(found(md, 1..=1, "érð"), exact("érð"));
    }

    #[test]
    fn context_chooses_between_repeats() {
        let md = "the cat and the cat sat\n";
        let opts = RenderOptions::default();
        let second = Selection {
            lines: 1..=1,
            quote: "cat",
            prefix: "and the ",
            suffix: " sat",
        };
        assert_eq!(locate(md, &opts, &second).unwrap().range, 16..19);
        let first = Selection {
            suffix: " and",
            prefix: "the ",
            ..second
        };
        assert_eq!(locate(md, &opts, &first).unwrap().range, 4..7);
        assert_eq!(
            found(md, 1..=1, "cat"),
            approximate("the cat and the cat sat")
        );
    }

    #[test]
    fn missing_or_empty_quotes_give_the_block() {
        let md = "# Title\n\nsome text\n";
        assert_eq!(found(md, 3..=3, "other"), approximate("some text"));
        assert_eq!(found(md, 3..=3, ""), approximate("some text"));
        assert_eq!(found(md, 3..=3, " \n\t"), approximate("some text"));
    }

    #[test]
    fn lines_outside_the_document_give_none() {
        let md = "one\ntwo";
        let opts = RenderOptions::default();
        for lines in [0..=1, RangeInclusive::new(2, 1), 3..=3] {
            let selection = Selection {
                lines,
                quote: "one",
                prefix: "",
                suffix: "",
            };
            assert_eq!(locate(md, &opts, &selection), None);
        }
        assert_eq!(found(md, 2..=9, "two"), exact("two"));
    }

    #[test]
    fn the_range_stays_on_the_selected_lines() {
        let md = "alpha beta\ngamma delta\n";
        assert_eq!(found(md, 2..=2, "alpha"), approximate("gamma delta"));
        assert_eq!(found(md, 2..=2, "delta"), exact("delta"));
        // The repeat on another line doesn't make it ambiguous
        let md = "word one\nword two\n";
        assert_eq!(found(md, 2..=2, "word"), exact("word"));
    }

    #[test]
    fn source_quotes_from_the_raw_view_and_code_blocks() {
        let md = "a **bold** b\n\n```rust\nlet x = \"1\";\n```\n";
        assert_eq!(found(md, 1..=1, "**bold** b"), exact("**bold** b"));
        assert_eq!(found(md, 3..=5, "let x = \"1\";"), exact("let x = \"1\";"));
    }

    #[test]
    fn a_bom_is_never_part_of_the_range() {
        let md = "\u{feff}| a | b |\n|---|---|\n| c | d |\n";
        assert_eq!(found(md, 1..=1, "nothing"), approximate("| a | b |"));
        assert_eq!(found(md, 1..=1, "b"), exact("b"));
    }

    #[test]
    fn lists_quotes_and_headings() {
        let md = "## A *heading*\n\n> - quoted \"item\"\n> - next\n";
        assert_eq!(found(md, 1..=1, "A heading"), exact("A *heading*"));
        assert_eq!(found(md, 3..=4, "“item” next"), exact("\"item\"\n> - next"));
    }

    fn why(markdown: &str, lines: RangeInclusive<usize>, quote: &str) -> Option<Approximate> {
        let selection = Selection {
            lines,
            quote,
            prefix: "",
            suffix: "",
        };
        locate(markdown, &RenderOptions::default(), &selection)
            .unwrap()
            .approximate
    }

    #[test]
    fn the_reason_for_an_approximate_range() {
        let md = "the cat and the cat\n\n| a | b |\n|---|---|\n";
        assert_eq!(why(md, 1..=1, "cat and"), None);
        assert_eq!(why(md, 1..=1, " "), Some(Approximate::Empty));
        assert_eq!(why(md, 1..=1, "dog"), Some(Approximate::Missing));
        assert_eq!(why(md, 1..=1, "cat"), Some(Approximate::Ambiguous));
        assert_eq!(why(md, 3..=3, "a b"), Some(Approximate::Unmapped));
    }

    #[test]
    fn footnote_definitions_render_last_but_never_invert_the_range() {
        let md = "Para one[^1].\n\n[^1]: Note body.\n\nPara two.\n";
        assert_eq!(found(md, 3..=3, "Note body."), exact("Note body."));
        assert_eq!(why(md, 1..=5, "two. Note"), Some(Approximate::Unmapped));
    }

    #[test]
    fn link_titles_and_angle_destinations_may_hold_parens() {
        let md = "see [a](u \"t)\") [b](<x y)>) [c](u 'q)') [k](u (p)) [m](f(g)h) end\n";
        assert_eq!(found(md, 1..=1, "a"), exact("[a](u \"t)\")"));
        assert_eq!(found(md, 1..=1, "b"), exact("[b](<x y)>)"));
        assert_eq!(found(md, 1..=1, "c"), exact("[c](u 'q)')"));
        assert_eq!(found(md, 1..=1, "k"), exact("[k](u (p))"));
        assert_eq!(found(md, 1..=1, "m"), exact("[m](f(g)h)"));
    }

    #[test]
    fn long_inputs_on_repetitive_text_stay_fast() {
        let md = "a".repeat(100_000);
        let quote = format!("{}b", "a".repeat(50_000));
        let context = "a".repeat(100_000);
        let started = std::time::Instant::now();
        assert_eq!(why(&md, 1..=1, &quote), Some(Approximate::Missing));
        let selection = Selection {
            lines: 1..=usize::MAX,
            quote: "a",
            prefix: &context,
            suffix: &context,
        };
        let at = locate(&md, &RenderOptions::default(), &selection).unwrap();
        assert_eq!(at.approximate, Some(Approximate::Ambiguous));
        // Quadratic matching takes tens of seconds here
        assert!(started.elapsed().as_secs() < 5, "{:?}", started.elapsed());
    }

    proptest! {
        #[test]
        fn never_panics_and_stays_in_the_block(
            md in "[a-c \\n\\r*_`|\\[\\]()<>~=\\-\"'\\\\!#þ🎉&;]{0,80}",
            first in 0usize..8,
            count in 0usize..4,
            quote in "[a-c *þ\"“”–]{0,6}",
            prefix in "[a-c ]{0,4}",
        ) {
            let lines = first..=first + count;
            let selection = Selection { lines: lines.clone(), quote: &quote, prefix: &prefix, suffix: "" };
            let opts = RenderOptions { wikilinks: true, front_matter: true, highlight: true, ..Default::default() };
            let starts: Vec<usize> = std::iter::once(0).chain(md.match_indices('\n').map(|(i, _)| i + 1)).collect();
            let block = block_span(&md, &starts, &lines);
            match locate(&md, &opts, &selection) {
                None => prop_assert!(block.is_none()),
                Some(at) => {
                    let block = block.unwrap();
                    prop_assert!(block.start <= at.range.start && at.range.start <= at.range.end && at.range.end <= block.end, "{at:?} outside {block:?}");
                    prop_assert!(md.is_char_boundary(at.range.start) && md.is_char_boundary(at.range.end));
                }
            }
        }
    }
}
