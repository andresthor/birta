//! `birta --annotations [FILE] [--json] [--clear[=IDS]]`.

use std::io::Write;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, bail};
use serde::Serialize;

use super::{Anchor, Annotation, Approx, Kind, Note, Span, Status, Store, VERSION, reanchor};
use crate::render::TEXT_LIMIT;
use crate::write::rev_of;

/// What to clear: every annotation, or only these ids.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Clear {
    All,
    Ids(Vec<u64>),
}

impl Clear {
    /// Parses `--clear`'s value: none for all, else ids separated by commas (`3,4` or `#3,#4`).
    pub fn parse(value: Option<&str>) -> anyhow::Result<Self> {
        let Some(value) = value else {
            return Ok(Clear::All);
        };
        let ids = value
            .split(',')
            .map(|id| {
                let id = id.trim();
                id.trim_start_matches('#')
                    .parse::<u64>()
                    .with_context(|| format!("--clear: not an annotation id: {id:?}"))
            })
            .collect::<anyhow::Result<Vec<_>>>()?;
        Ok(Clear::Ids(ids))
    }
}

/// Runs the command against `store`, writing the listing to `out` and notes to `err`.
pub fn run(
    store: &Store,
    file: Option<&Path>,
    json: bool,
    clear: Option<Clear>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> anyhow::Result<()> {
    if let Err(e) = store.prune() {
        writeln!(err, "birta: pruning old annotation files: {e}")?;
    }
    let Some(file) = file else {
        if clear.is_some() {
            bail!("--clear needs a FILE: birta --annotations FILE --clear");
        }
        return list_all(store, json, out, err);
    };
    let path = target(file)?;
    if let Some(clear) = clear {
        let ids = match &clear {
            Clear::All => None,
            Clear::Ids(ids) => Some(ids.as_slice()),
        };
        let done = store.clear(&path, ids)?;
        if !done.cleared.is_empty() {
            writeln!(err, "birta: cleared {}", ids_list(&done.cleared))?;
        }
        if !done.missing.is_empty() {
            writeln!(
                err,
                "birta: no annotation {} on {}",
                ids_list(&done.missing),
                path.display()
            )?;
        }
    }
    list_one(store, &path, json, out, err)
}

/// The canonical path of `file`, or for a file that's gone, its absolute path with `.` and `..`
/// resolved, so annotations on a moved or deleted file can still be listed and cleared.
fn target(file: &Path) -> anyhow::Result<PathBuf> {
    if let Ok(path) = file.canonicalize() {
        return Ok(path);
    }
    let absolute = std::env::current_dir()?.join(file);
    let mut path = PathBuf::new();
    for part in absolute.components() {
        match part {
            Component::ParentDir => {
                path.pop();
            }
            Component::CurDir => {}
            other => path.push(other),
        }
    }
    // A folder that's still there resolves, so /tmp/x.md and /private/tmp/x.md agree
    if let (Some(parent), Some(name)) = (path.parent(), path.file_name())
        && let Ok(parent) = parent.canonicalize()
    {
        return Ok(parent.join(name));
    }
    Ok(path)
}

fn ids_list(ids: &[u64]) -> String {
    ids.iter()
        .map(|id| format!("#{id}"))
        .collect::<Vec<_>>()
        .join(", ")
}

#[derive(Serialize)]
struct AllJson {
    version: u32,
    files: Vec<FileSummaryJson>,
}

#[derive(Serialize)]
struct FileSummaryJson {
    path: PathBuf,
    count: usize,
    exists: bool,
}

fn list_all(
    store: &Store,
    json: bool,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> anyhow::Result<()> {
    let (notes, unreadable) = store.notes()?;
    for e in unreadable {
        writeln!(err, "birta: {e}")?;
    }
    if json {
        let files = notes
            .into_iter()
            .map(|n| FileSummaryJson {
                exists: n.path.exists(),
                path: n.path,
                count: n.count,
            })
            .collect();
        serde_json::to_writer_pretty(
            &mut *out,
            &AllJson {
                version: VERSION,
                files,
            },
        )?;
        writeln!(out)?;
        return Ok(());
    }
    if notes.is_empty() {
        writeln!(err, "birta: no annotated files")?;
    }
    for note in notes {
        let missing = if note.path.exists() {
            ""
        } else {
            "  (missing)"
        };
        writeln!(
            out,
            "{:>4}  {}{missing}",
            note.count,
            shown(&note.path.to_string_lossy(), usize::MAX)
        )?;
    }
    Ok(())
}

#[derive(Serialize)]
struct FileJson<'a> {
    version: u32,
    path: &'a Path,
    exists: bool,
    /// The file's revision now; `null` when it is gone or unreadable.
    rev: Option<&'a str>,
    annotations: Vec<AnnotationJson<'a>>,
}

#[derive(Serialize)]
struct AnnotationJson<'a> {
    id: u64,
    kind: Kind,
    comment: &'a str,
    status: Status,
    range: Option<Span>,
    lines: Option<Span>,
    quote: &'a str,
    prefix: &'a str,
    suffix: &'a str,
    rendered_quote: &'a str,
    approximate: Option<Approx>,
    annotated_rev: &'a str,
    created: u64,
}

fn list_one(
    store: &Store,
    path: &Path,
    json: bool,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> anyhow::Result<()> {
    let note = store.note(path)?;
    let source = read_source(path);
    let rev = source.as_deref().map(|s| rev_of(s.as_bytes()));
    let annotations: &[Annotation] = note.as_ref().map_or(&[], |n: &Note| &n.annotations);
    let anchored: Vec<(&Annotation, Anchor)> = annotations
        .iter()
        .map(|a| (a, reanchor(a, source.as_deref(), rev.as_deref())))
        .collect();

    if json {
        let file = FileJson {
            version: VERSION,
            path,
            exists: path.exists(),
            rev: rev.as_deref(),
            annotations: anchored
                .iter()
                .map(|(a, at)| AnnotationJson {
                    id: a.id,
                    kind: a.kind,
                    comment: &a.comment,
                    status: at.status,
                    range: at.range,
                    lines: at.lines,
                    quote: &a.quote,
                    prefix: &a.prefix,
                    suffix: &a.suffix,
                    rendered_quote: &a.rendered_quote,
                    approximate: a.approximate,
                    annotated_rev: &a.rev,
                    created: a.created,
                })
                .collect(),
        };
        serde_json::to_writer_pretty(&mut *out, &file)?;
        writeln!(out)?;
        return Ok(());
    }

    if anchored.is_empty() {
        writeln!(err, "birta: no annotations on {}", path.display())?;
    } else if source.is_none() {
        writeln!(
            err,
            "birta: {} is missing or unreadable; every annotation is orphaned",
            path.display()
        )?;
    }
    for (a, at) in anchored {
        let kind = match a.kind {
            Kind::Comment => "comment",
            Kind::Delete => "delete",
        };
        let place = match (at.status, at.lines) {
            (Status::Orphaned, _) | (_, None) => "orphaned".to_string(),
            (_, Some(Span { start, end })) if start == end => format!("L{start}"),
            (_, Some(Span { start, end })) => format!("L{start}-{end}"),
        };
        let quote = if a.quote.is_empty() {
            &a.rendered_quote
        } else {
            &a.quote
        };
        write!(out, "#{} [{kind}] {place} \"{}\"", a.id, shown(quote, 60))?;
        if !a.comment.is_empty() {
            write!(out, " → \"{}\"", shown(&a.comment, 80))?;
        }
        if a.approximate.is_some() && at.status != Status::Orphaned {
            write!(out, " (whole lines)")?;
        }
        writeln!(out)?;
    }
    Ok(())
}

/// The file's text, when it is a UTF-8 file within birta's size limit.
fn read_source(path: &Path) -> Option<String> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > TEXT_LIMIT {
        return None;
    }
    String::from_utf8(std::fs::read(path).ok()?).ok()
}

/// `text` safe for a terminal, cut to `max` characters: annotation text is untrusted, so
/// control characters (escape sequences, new lines) are shown escaped.
fn shown(text: &str, max: usize) -> String {
    let mut shown = String::new();
    for (i, c) in text.chars().enumerate() {
        if i == max {
            shown.push('…');
            break;
        }
        if c.is_control() || is_bidi_control(c) {
            shown.extend(c.escape_default());
        } else {
            shown.push(c);
        }
    }
    shown
}

/// Characters that reorder the text around them in a terminal.
fn is_bidi_control(c: char) -> bool {
    matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{200e}' | '\u{200f}')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shown_escapes_terminal_controls() {
        assert_eq!(shown("a\x1b[31mb\nc", 80), "a\\u{1b}[31mb\\nc");
        assert_eq!(shown("x\u{202e}y", 80), "x\\u{202e}y");
        assert_eq!(shown("abcdef", 3), "abc…");
    }

    #[test]
    fn clear_parses_ids() {
        assert_eq!(Clear::parse(None).unwrap(), Clear::All);
        assert_eq!(Clear::parse(Some("3, #4")).unwrap(), Clear::Ids(vec![3, 4]));
        assert!(Clear::parse(Some("")).is_err());
        assert!(Clear::parse(Some("3,x")).is_err());
    }

    #[test]
    fn target_resolves_a_missing_file_lexically() {
        let cwd = std::env::current_dir().unwrap().canonicalize().unwrap();
        assert_eq!(
            target(Path::new("gone/../gone-too/./x.md")).unwrap(),
            cwd.join("gone-too/x.md")
        );
        assert_eq!(
            target(Path::new("gone/../not-there.md")).unwrap(),
            cwd.join("not-there.md")
        );
    }
}
