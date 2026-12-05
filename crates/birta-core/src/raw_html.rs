//! Raw HTML in a note, kept from acting beyond its place in the note.
//!
//! Two passes over each raw HTML node. The first works on tag names alone: GFM's disallowed
//! tags show as text and page-wide tags are dropped. The second reads the node as a browser
//! tokenizes it and rewrites attributes: it drops those that open the top layer or invoke other
//! elements, and gives every id, name and id reference the note carries [`ID_PREFIX`], so the
//! note names only its own elements.

use std::ops::Range;

/// The prefix of every id and name in a note, as on GitHub, so none matches the page's own.
pub(crate) const ID_PREFIX: &str = "user-content-";

/// `html`, a raw HTML node of a note, made safe to place in the page.
pub(crate) fn filter(html: &str) -> String {
    filtered_attributes(&filtered_tags(html))
}

/// GFM's disallowed raw HTML, shown as text as on GitHub, and `noscript`, whose content a
/// browser reads as text too: the attribute pass could not tell where it ends.
const FILTERED_TAGS: [&str; 10] = [
    "title",
    "textarea",
    "style",
    "xmp",
    "iframe",
    "noembed",
    "noframes",
    "script",
    "plaintext",
    "noscript",
];

/// Tags that act on the whole page wherever they sit (a refresh, a base URL, a stylesheet),
/// dropped as GitHub does.
const PAGE_TAGS: [&str; 3] = ["meta", "link", "base"];

/// Drop page tags and show filtered ones as text. comrak's tagfilter alone passes
/// `<style/x>`, which a browser reads as `<style>`.
fn filtered_tags(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let mut reader = Reader::new(html);
    let mut rest = html;
    while let Some(pos) = rest.find('<') {
        out.push_str(&rest[..pos]);
        rest = &rest[pos..];
        if tag_named(rest, &PAGE_TAGS).is_some() {
            // A tag with no end takes the rest of the node with it
            let at = html.len() - rest.len();
            rest = &rest[reader.tag(at).map_or(rest.len(), |tag| tag.len)..];
            // Keep what the tag split apart from closing up: `<sty<meta>le>` must not become `<style>`.
            // At the end of an inline node, what follows is the next node's text
            let joins = |c: Option<char>| c.is_some_and(|c| !c.is_ascii_whitespace());
            if joins(out.chars().next_back())
                && !rest.starts_with(|c: char| c.is_ascii_whitespace())
            {
                out.push(' ');
            }
        } else {
            out.push_str(if tag_named(rest, &FILTERED_TAGS).is_some() {
                "&lt;"
            } else {
                "<"
            });
            rest = &rest[1..];
        }
    }
    out.push_str(rest);
    out
}

/// The name in `tags` that `html` opens or closes, as a browser reads the tag name.
fn tag_named(html: &str, tags: &[&'static str]) -> Option<&'static str> {
    let bytes = html.as_bytes();
    let start = if bytes.get(1) == Some(&b'/') { 2 } else { 1 };
    tags.iter().copied().find(|tag| {
        let end = start + tag.len();
        bytes
            .get(start..end)
            .is_some_and(|b| b.eq_ignore_ascii_case(tag.as_bytes()))
            // `<linkage>` is another tag; text ending mid-tag takes its attributes from what follows,
            // and `<meta<link>` would become `<meta` once the inner tag is dropped
            && bytes
                .get(end)
                .is_none_or(|b| b.is_ascii_whitespace() || matches!(b, b'>' | b'/' | b'<'))
    })
}

/// Attributes that put an element in the top layer, above everything the page shows, or make
/// it act on another element. GitHub drops them too.
const DROPPED_ATTRIBUTES: [&str; 6] = [
    "popover",
    "popovertarget",
    "popovertargetaction",
    "command",
    "commandfor",
    "interestfor",
];

/// Attributes that make a note's element act as one of the page's: focus taken at load, which
/// the page's keys would then type into, and the line a task checkbox writes to.
const PAGE_ROLE_ATTRIBUTES: [&str; 2] = ["autofocus", "data-sourcepos"];

/// Attributes naming an element by its id, or by its name for `name`.
const ID_ATTRIBUTES: [&str; 5] = ["id", "name", "form", "list", "anchor"];

/// Attributes naming elements by a space-separated list of ids.
const ID_LIST_ATTRIBUTES: [&str; 11] = [
    "for",
    "aria-activedescendant",
    "aria-controls",
    "aria-describedby",
    "aria-details",
    "aria-errormessage",
    "aria-flowto",
    "aria-labelledby",
    "aria-owns",
    "headers",
    "itemref",
];

/// Rewrite the attributes of every start tag in `html`, read as a browser tokenizes it. A tag
/// or declaration still open at the end shows as text, and an open comment is closed: the
/// browser would finish either with whatever follows the node, which this pass never sees.
fn filtered_attributes(html: &str) -> String {
    let mut out = String::with_capacity(html.len() + 64);
    let mut reader = Reader::new(html);
    let mut at = 0;
    while let Some(pos) = html[at..].find('<') {
        out.push_str(&html[at..at + pos]);
        at += pos;
        match reader.markup(at) {
            Markup::Text => {
                out.push('<');
                at += 1;
            }
            Markup::Open => {
                out.push_str("&lt;");
                at += 1;
            }
            Markup::OpenComment => {
                out.push_str(&html[at..]);
                out.push_str("-->");
                at = html.len();
            }
            Markup::Verbatim(len) => {
                out.push_str(&html[at..at + len]);
                at += len;
            }
            Markup::StartTag(tag) => {
                write_tag(&mut out, &html[at..at + tag.len], &tag);
                at += tag.len;
            }
        }
    }
    out.push_str(&html[at..]);
    out
}

/// What a browser makes of a `<`.
enum Markup {
    /// A `<` that is only text.
    Text,
    /// Markup with no end in this node.
    Open,
    /// A comment with no end in this node.
    OpenComment,
    /// A comment, an end tag or another construct with no attributes to keep, of this length.
    Verbatim(usize),
    StartTag(Tag),
}

/// Reads markup in one node as a browser does, in time linear in the node however much of it
/// is left open: no stretch is read twice in the same state.
struct Reader<'a> {
    html: &'a str,
    /// Per byte, the tag states from which reading on found no end.
    dead: Vec<u8>,
    /// The last `>`, before which every bogus comment ends.
    last_gt: Option<usize>,
    /// Where the `--` of the last `-->` or `--!>` starts, before which every comment ends.
    last_comment_end: Option<usize>,
}

impl<'a> Reader<'a> {
    fn new(html: &'a str) -> Self {
        let bytes = html.as_bytes();
        let last_comment_end = html.rmatch_indices('>').find_map(|(k, _)| {
            if bytes[..k].ends_with(b"--") {
                Some(k - 2)
            } else if bytes[..k].ends_with(b"--!") {
                Some(k - 3)
            } else {
                None
            }
        });
        Reader {
            html,
            dead: vec![0; html.len()],
            last_gt: html.rfind('>'),
            last_comment_end,
        }
    }

    fn markup(&mut self, at: usize) -> Markup {
        let html = &self.html[at..];
        let bytes = html.as_bytes();
        match bytes.get(1) {
            Some(b) if b.is_ascii_alphabetic() => {
                self.tag(at).map_or(Markup::Open, Markup::StartTag)
            }
            // An end tag's attributes are ignored, but it still ends at a `>` outside quotes
            Some(b'/') => match bytes.get(2) {
                Some(b) if b.is_ascii_alphabetic() => self
                    .tag(at)
                    .map_or(Markup::Open, |tag| Markup::Verbatim(tag.len)),
                Some(b'>') => Markup::Verbatim(3),
                Some(_) => self.bogus_comment(at),
                None => Markup::Text,
            },
            Some(b'!') if html[2..].starts_with("--") => self.comment(at),
            // A CDATA section ends where it does only inside SVG or MathML, so it shows as text
            Some(b'!') if html[2..].starts_with("[CDATA[") => Markup::Open,
            Some(b'!' | b'?') => self.bogus_comment(at),
            _ => Markup::Text,
        }
    }

    /// `<!x`, `<?x` and `</` before anything but a letter end at the first `>`, quotes or not.
    fn bogus_comment(&self, at: usize) -> Markup {
        if self.last_gt.is_none_or(|gt| gt <= at) {
            return Markup::Open;
        }
        self.html[at + 1..]
            .find('>')
            .map_or(Markup::Open, |end| Markup::Verbatim(end + 2))
    }

    /// A comment ends at `-->` or `--!>`, or at once as `<!-->` or `<!--->`.
    fn comment(&self, at: usize) -> Markup {
        let body = &self.html.as_bytes()[at + 4..];
        if body.starts_with(b">") {
            return Markup::Verbatim(5);
        }
        if body.starts_with(b"->") {
            return Markup::Verbatim(6);
        }
        if self.last_comment_end.is_none_or(|end| end < at + 4) {
            return Markup::OpenComment;
        }
        let end = self.html[at + 4..].match_indices('>').find_map(|(k, _)| {
            (body[..k].ends_with(b"--") || body[..k].ends_with(b"--!")).then_some(k + 1)
        });
        end.map_or(Markup::OpenComment, |end| Markup::Verbatim(4 + end))
    }

    /// The tag at `at`, or `None` when it does not end in this node.
    fn tag(&mut self, at: usize) -> Option<Tag> {
        let html = &self.html[at..];
        let bytes = html.as_bytes();
        let name_start = if bytes[1] == b'/' { 2 } else { 1 };
        let mut i = name_start;
        let mut state = State::TagName;
        let mut name = String::new();
        let mut attributes = Vec::new();
        let (mut start, mut name_end, mut from) = (0, 0, 0);
        let mut seen = Vec::new();
        let attribute =
            |span: Range<usize>, name_end: usize, value: Option<Range<usize>>| Attribute {
                name: html[span.start..name_end].to_ascii_lowercase(),
                span,
                value,
            };
        let len = loop {
            let Some(&b) = bytes.get(i) else { break None };
            if self.dead[at + i] & state.bit() != 0 {
                break None;
            }
            seen.push((at + i, state.bit()));
            match state {
                State::TagName => {
                    if b == b'>' || b == b'/' || is_space(b) {
                        name = html[name_start..i].to_ascii_lowercase();
                        if b == b'>' {
                            break Some(i + 1);
                        }
                        state = State::BeforeName;
                    }
                }
                // A `/` between attributes is read as whitespace unless a `>` follows it
                State::BeforeName => match b {
                    b'>' => break Some(i + 1),
                    b'/' => {}
                    b if is_space(b) => {}
                    // The first character belongs to the name, even an `=`
                    _ => {
                        start = i;
                        state = State::Name;
                    }
                },
                State::Name => match b {
                    b'=' => {
                        name_end = i;
                        state = State::BeforeValue;
                    }
                    b'>' | b'/' => {
                        attributes.push(attribute(start..i, i, None));
                        state = State::BeforeName;
                        continue;
                    }
                    b if is_space(b) => {
                        name_end = i;
                        state = State::AfterName;
                    }
                    _ => {}
                },
                State::AfterName => match b {
                    b'=' => state = State::BeforeValue,
                    b if is_space(b) => {}
                    _ => {
                        attributes.push(attribute(start..name_end, name_end, None));
                        state = State::BeforeName;
                        continue;
                    }
                },
                State::BeforeValue => match b {
                    q @ (b'"' | b'\'') => {
                        from = i + 1;
                        state = State::Quoted(q);
                    }
                    // No value: the tag ends here
                    b'>' => {
                        attributes.push(attribute(start..i, name_end, None));
                        break Some(i + 1);
                    }
                    b if is_space(b) => {}
                    _ => {
                        from = i;
                        state = State::Unquoted;
                        continue;
                    }
                },
                State::Quoted(q) => {
                    if b == q {
                        attributes.push(attribute(start..i + 1, name_end, Some(from..i)));
                        state = State::BeforeName;
                    }
                }
                State::Unquoted => {
                    if b == b'>' || is_space(b) {
                        attributes.push(attribute(start..i, name_end, Some(from..i)));
                        if b == b'>' {
                            break Some(i + 1);
                        }
                        state = State::BeforeName;
                    }
                }
            }
            i += 1;
        };
        match len {
            Some(len) => Some(Tag {
                name,
                attributes,
                len,
            }),
            None => {
                // Reading on from any of these states finds no end either
                for (at, bit) in seen {
                    self.dead[at] |= bit;
                }
                None
            }
        }
    }
}

/// Where a browser is in a tag. Where it goes next depends only on this and the next byte.
#[derive(Clone, Copy)]
enum State {
    TagName,
    BeforeName,
    Name,
    AfterName,
    BeforeValue,
    Quoted(u8),
    Unquoted,
}

impl State {
    fn bit(self) -> u8 {
        match self {
            State::TagName => 1,
            State::BeforeName => 2,
            State::Name => 4,
            State::AfterName => 8,
            State::BeforeValue => 16,
            State::Quoted(b'"') => 32,
            State::Quoted(_) => 64,
            State::Unquoted => 128,
        }
    }
}

/// A start or end tag as a browser tokenizes it.
struct Tag {
    /// Lowercased, as a browser reads it.
    name: String,
    attributes: Vec<Attribute>,
    /// The tag's length, up to and including its `>`.
    len: usize,
}

struct Attribute {
    /// Lowercased, as a browser reads it.
    name: String,
    /// The whole attribute, from its name to the end of its value.
    span: Range<usize>,
    /// The value, inside its quotes if it has any.
    value: Option<Range<usize>>,
}

/// The whitespace that ends a tag name, attribute name or unquoted value. A carriage return is
/// a line feed by the time a browser tokenizes.
fn is_space(b: u8) -> bool {
    matches!(b, b'\t' | b'\n' | b'\x0C' | b'\r' | b' ')
}

/// Write `raw`, a start tag tokenized as `tag`, with its attributes rewritten.
fn write_tag(out: &mut String, raw: &str, tag: &Tag) {
    let mut at = 0;
    for attribute in &tag.attributes {
        let Some((range, replacement)) = rewrite(raw, &tag.name, attribute) else {
            continue;
        };
        out.push_str(&raw[at..range.start]);
        out.push_str(&replacement);
        at = range.end;
    }
    out.push_str(&raw[at..]);
}

/// The part of `raw` to replace for `attribute`, and what with, or `None` to keep it as it is.
fn rewrite(raw: &str, tag: &str, attribute: &Attribute) -> Option<(Range<usize>, String)> {
    let name = attribute.name.as_str();
    let dropped = Some((attribute.span.clone(), String::new()));
    if DROPPED_ATTRIBUTES.contains(&name) || PAGE_ROLE_ATTRIBUTES.contains(&name) {
        return dropped;
    }
    // The page enables and wires up every disabled checkbox as a task toggle
    if tag == "input" && name == "disabled" {
        return dropped;
    }
    // Only the page's own controls come before it in tab order
    if name == "tabindex" {
        let value = attribute.value.clone().map_or("", |v| &raw[v]);
        return value
            .trim()
            .parse::<i64>()
            .map_or(true, |n| n > 0)
            .then_some((attribute.span.clone(), String::new()));
    }
    let range = attribute.value.clone().filter(|v| !v.is_empty())?;
    let value = &raw[range.clone()];
    // A window the link opens must not be able to navigate this one: only `_blank` gets no
    // opener, so a named window goes
    if matches!(name, "target" | "formtarget") {
        let keyword = ["_blank", "_self", "_parent", "_top"]
            .iter()
            .any(|k| value.eq_ignore_ascii_case(k));
        return (!keyword).then_some((attribute.span.clone(), String::new()));
    }
    if name == "rel" {
        if value.contains('&') {
            return dropped;
        }
        let tokens: Vec<&str> = value
            .split(|c: char| c.is_ascii() && is_space(c as u8))
            .filter(|t| !t.is_empty())
            .collect();
        if !tokens.iter().any(|t| t.eq_ignore_ascii_case("opener")) {
            return None;
        }
        let kept: Vec<&str> = tokens
            .into_iter()
            .filter(|t| !t.eq_ignore_ascii_case("opener"))
            .collect();
        return Some((range, kept.join(" ")));
    }
    let prefixed_at = |at: usize| Some((range.start + at..range.start + at, ID_PREFIX.to_string()));
    if ID_ATTRIBUTES.contains(&name) {
        return prefixed_at(0);
    }
    if ID_LIST_ATTRIBUTES.contains(&name) {
        // A character reference could hide a space between ids, so such a list goes
        if value.contains('&') {
            return Some((attribute.span.clone(), String::new()));
        }
        let ids: Vec<String> = value
            .split(|c: char| c.is_ascii() && is_space(c as u8))
            .map(|id| {
                if id.is_empty() {
                    String::new()
                } else {
                    format!("{ID_PREFIX}{id}")
                }
            })
            .collect();
        return Some((range, ids.join(" ")));
    }
    // A fragment naming an element of the note: a map, or what SVG uses, links, clones or animates
    let fragment =
        name == "usemap" || (matches!(name, "href" | "xlink:href") && !matches!(tag, "a" | "area"));
    if fragment {
        // A URL's leading spaces and control characters don't count
        let lead = value.len() - value.trim_start_matches(|c: char| c <= ' ').len();
        if value[lead..].starts_with('#') {
            return prefixed_at(lead + 1);
        }
        // Anything else could still name the page's own element: a `&#35;`, or the page's URL
        if ANIMATIONS.contains(&tag) {
            return Some((attribute.span.clone(), String::new()));
        }
    }
    if value.to_ascii_lowercase().contains("url(") {
        return Some((range, prefixed_urls(value)));
    }
    None
}

/// SVG elements that change, or remove, the element their `href` names.
const ANIMATIONS: [&str; 6] = [
    "set",
    "animate",
    "animatemotion",
    "animatetransform",
    "animatecolor",
    "discard",
];

/// `value` with each `url(#id)` naming `#{ID_PREFIX}id`, in any case, quoted or not.
fn prefixed_urls(value: &str) -> String {
    let lower = value.to_ascii_lowercase();
    let mut out = String::with_capacity(value.len() + ID_PREFIX.len());
    let mut at = 0;
    for (pos, _) in lower.match_indices("url(") {
        let after = pos + "url(".len();
        let rest = &value[after..];
        let lead = rest.len()
            - rest
                .trim_start_matches(|c: char| c.is_ascii_whitespace() || c == '"' || c == '\'')
                .len();
        if rest[lead..].starts_with('#') {
            out.push_str(&value[at..after + lead + 1]);
            out.push_str(ID_PREFIX);
            at = after + lead + 1;
        }
    }
    out.push_str(&value[at..]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn attrs(html: &str) -> String {
        filtered_attributes(html)
    }

    #[test]
    fn top_layer_and_invoker_attributes_are_dropped() {
        assert_eq!(
            attrs(
                r#"<div popover id="p" style="inset:0">x</div><button popovertarget=p popovertargetaction="show">o</button>"#
            ),
            r#"<div  id="user-content-p" style="inset:0">x</div><button  >o</button>"#
        );
        assert_eq!(
            attrs(
                r#"<button commandfor="edit-dialog" command="show-modal" interestfor='x'>x</button>"#
            ),
            "<button   >x</button>"
        );
    }

    #[test]
    fn a_note_element_takes_no_role_of_the_pages() {
        assert_eq!(
            attrs(
                r#"<li data-sourcepos="4:1-4:20"><input type="checkbox" disabled autofocus></li>"#
            ),
            r#"<li ><input type="checkbox"  ></li>"#
        );
        // `disabled` stays where the page doesn't look for it
        assert_eq!(attrs("<button disabled>"), "<button disabled>");
        assert_eq!(
            attrs(
                r#"<a tabindex="1">a</a><a tabindex=" 0">b</a><a tabindex=-1>c</a><a tabindex=x>d</a>"#
            ),
            r#"<a >a</a><a tabindex=" 0">b</a><a tabindex=-1>c</a><a >d</a>"#
        );
        assert_eq!(
            attrs(
                r#"<a rel="noreferrer OPENER" target=_blank><a rel=opener><a rel="&#111;pener"><a rel=nofollow>"#
            ),
            r#"<a rel="noreferrer" target=_blank><a rel=><a ><a rel=nofollow>"#
        );
        assert_eq!(
            attrs(
                r#"<a target="_BLANK"><a target=w><form target="x"><button formtarget="_bl&#97;nk">"#
            ),
            r#"<a target="_BLANK"><a ><form ><button >"#
        );
    }

    #[test]
    fn names_are_read_as_a_browser_reads_them() {
        for html in [
            "<div POPOVER>",
            "<div/popover>",
            "<div\x0Cpopover>",
            "<div\rpopover>",
            "<div title=\"a\"popover>",
            "<div title=x popover = auto>",
            "<div popover/>",
            "<div a='>' popover>",
        ] {
            let out = attrs(html);
            assert!(
                !out.to_lowercase().contains("popover"),
                "{html:?} became {out:?}"
            );
        }
    }

    #[test]
    fn what_only_looks_like_an_attribute_is_kept() {
        for html in [
            "<div title=\"popover\">",
            "<div data-popover>",
            "<div =popover>",
            "<div\0popover>",
            "</div popover>",
            "<!-- <div popover> -->",
            "<p>popover</p>",
        ] {
            assert_eq!(attrs(html), html);
        }
    }

    #[test]
    fn ids_and_names_take_the_prefix() {
        assert_eq!(
            attrs(r#"<a name=top></a><h2 ID='edit-btn'>x</h2><input id="&#x65;dit-text">"#),
            r#"<a name=user-content-top></a><h2 ID='user-content-edit-btn'>x</h2><input id="user-content-&#x65;dit-text">"#
        );
        // An empty value names nothing
        assert_eq!(attrs(r#"<div id="" name>"#), r#"<div id="" name>"#);
    }

    #[test]
    fn id_references_name_the_notes_own_elements() {
        assert_eq!(
            attrs(r#"<label for="edit-btn">x</label><button form=f>x</button><output for="a b">"#),
            r#"<label for="user-content-edit-btn">x</label><button form=user-content-f>x</button><output for="user-content-a user-content-b">"#
        );
        assert_eq!(
            attrs("<div aria-labelledby=\" a\tb \" headers=c>"),
            "<div aria-labelledby=\" user-content-a user-content-b \" headers=user-content-c>"
        );
        assert_eq!(
            attrs(r#"<div aria-describedby="a&#32;status" class=x>"#),
            "<div  class=x>"
        );
    }

    #[test]
    fn fragments_inside_the_note_follow_its_ids() {
        assert_eq!(
            attrs(
                r##"<svg><use href="#i"/><use xlink:href='#i'/><rect fill="url(#g)" style="mask: url('#m')"/></svg>"##
            ),
            r##"<svg><use href="#user-content-i"/><use xlink:href='#user-content-i'/><rect fill="url(#user-content-g)" style="mask: url('#user-content-m')"/></svg>"##
        );
        assert_eq!(
            attrs(r##"<img usemap="#m"><a href="#heading">x</a>"##),
            r##"<img usemap="#user-content-m"><a href="#heading">x</a>"##
        );
    }

    #[test]
    fn markup_left_open_at_the_end_shows_as_text() {
        // The next node's quote or `>` would otherwise decide where these end
        for (html, expected) in [
            ("<div title='", "&lt;div title='"),
            ("<div\n", "&lt;div\n"),
            ("<!x", "&lt;!x"),
            ("<?x", "&lt;?x"),
            ("</div", "&lt;/div"),
        ] {
            assert_eq!(attrs(html), expected);
        }
    }

    #[test]
    fn a_comment_left_open_is_closed_and_hides_the_rest() {
        assert_eq!(attrs("a <!-- b <div popover>"), "a <!-- b <div popover>-->");
        assert_eq!(attrs("<!-- b --"), "<!-- b ---->");
    }

    #[test]
    fn animations_name_only_the_notes_own_elements() {
        assert_eq!(
            attrs(
                r##"<set href=" #icon-sun"/><animate xlink:href="&#35;icon-sun"/><set href="notes.md#icon-sun"/><discard href="about:blank#edit-btn"/>"##
            ),
            r##"<set href=" #user-content-icon-sun"/><animate /><set /><discard />"##
        );
        // Anything but an animation keeps a URL it can only show
        assert_eq!(
            attrs(r##"<use href="icons.svg#x"/><image href="&#35;x"/>"##),
            r##"<use href="icons.svg#x"/><image href="&#35;x"/>"##
        );
    }

    #[test]
    fn unclosed_markup_takes_linear_time() {
        for unit in ["<a ", "<!--", "<a title='", "<!x", "<a b=' <c>", "<!-- > "] {
            let html = unit.repeat(200_000);
            let started = std::time::Instant::now();
            let _ = filter(&html);
            assert!(
                started.elapsed() < std::time::Duration::from_secs(2),
                "{unit:?} took {:?}",
                started.elapsed()
            );
        }
    }

    #[test]
    fn comments_end_where_a_browser_ends_them() {
        assert_eq!(attrs("<!-- a --!><div popover>"), "<!-- a --!><div >");
        assert_eq!(attrs("<!--><div popover>"), "<!--><div >");
        assert_eq!(attrs("<!---><div popover>"), "<!---><div >");
        assert_eq!(
            attrs("<!-- a -- > <div popover> -->"),
            "<!-- a -- > <div popover> -->"
        );
        assert_eq!(attrs("<!x a=\"b><div popover>\">"), "<!x a=\"b><div >\">");
        assert_eq!(attrs("<? a=\"b><div popover>\">"), "<? a=\"b><div >\">");
        assert_eq!(attrs("</1 a=\"b><div popover>\">"), "</1 a=\"b><div >\">");
    }

    #[test]
    fn cdata_shows_as_text() {
        assert_eq!(
            attrs("<svg><![CDATA[ <x title=\"]]> <div popover>\"> ]]></svg>"),
            "<svg>&lt;![CDATA[ <x title=\"]]> <div popover>\"> ]]></svg>"
        );
    }

    #[test]
    fn noscript_shows_as_text() {
        // What ended the noscript is now inside a value
        assert_eq!(
            filter("<noscript><x title=\"</noscript><div popover>\"></noscript>"),
            "&lt;noscript><x title=\"&lt;/noscript><div popover>\">&lt;/noscript>"
        );
    }

    #[test]
    fn a_plain_less_than_sign_stays_text() {
        assert_eq!(attrs("a < b <3 <> </>"), "a < b <3 <> </>");
    }

    #[test]
    fn non_ascii_text_and_values_survive() {
        let html = "<p title=\"þú\" id=ö>Ég <b class=x>sé</b></p>";
        assert_eq!(
            attrs(html),
            "<p title=\"þú\" id=user-content-ö>Ég <b class=x>sé</b></p>"
        );
    }
}
