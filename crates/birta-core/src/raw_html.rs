//! Raw HTML in a note, kept from acting beyond its place in the note.
//!
//! Two passes over each raw HTML node. The first works on tag names alone: GFM's disallowed
//! tags show as text and page-wide tags are dropped. The second reads the node as a browser
//! tokenizes it and rewrites attributes: it drops those that open the top layer or invoke other
//! elements, and gives every id, name and id reference the note carries [`ID_PREFIX`], so the
//! note names only its own elements.

use std::ops::Range;

/// The prefix of every id and name in a note, as on GitHub, so none matches the page's own.
pub const ID_PREFIX: &str = "user-content-";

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
    let mut rest = html;
    while let Some(pos) = rest.find('<') {
        out.push_str(&rest[..pos]);
        rest = &rest[pos..];
        if tag_named(rest, &PAGE_TAGS).is_some() {
            rest = &rest[tag_len(rest)..];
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

/// The length of the tag `html` starts with, up to the `>` a browser ends it at: the first one
/// outside a quoted attribute value. Only a quote after `=` opens a value.
fn tag_len(html: &str) -> usize {
    let bytes = html.as_bytes();
    let mut value_next = false;
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            q @ (b'"' | b'\'') if value_next => {
                match bytes[i + 1..].iter().position(|&b| b == q) {
                    Some(end) => i += end + 1,
                    None => return bytes.len(),
                }
                value_next = false;
            }
            b'>' => return i + 1,
            b'=' => value_next = true,
            b if b.is_ascii_whitespace() => {}
            _ => value_next = false,
        }
        i += 1;
    }
    bytes.len()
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

/// Attributes naming an element by its id, or by its name for `name`.
const ID_ATTRIBUTES: [&str; 6] = ["id", "name", "for", "form", "list", "anchor"];

/// Attributes naming elements by a space-separated list of ids.
const ID_LIST_ATTRIBUTES: [&str; 10] = [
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

/// Rewrite the attributes of every start tag in `html`, read as a browser tokenizes it. A tag,
/// comment or declaration still open at the end shows as text: the browser would finish it
/// with whatever follows the node, which this pass never sees.
fn filtered_attributes(html: &str) -> String {
    let mut out = String::with_capacity(html.len() + 64);
    let mut rest = html;
    while let Some(pos) = rest.find('<') {
        out.push_str(&rest[..pos]);
        rest = &rest[pos..];
        match markup(rest) {
            Markup::Text => {
                out.push('<');
                rest = &rest[1..];
            }
            Markup::Open => {
                out.push_str("&lt;");
                rest = &rest[1..];
            }
            Markup::Verbatim(len) => {
                out.push_str(&rest[..len]);
                rest = &rest[len..];
            }
            Markup::StartTag(tag) => {
                write_tag(&mut out, &rest[..tag.len], &tag);
                rest = &rest[tag.len..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// What a browser makes of the `<` that `html` starts with.
enum Markup {
    /// A `<` that is only text.
    Text,
    /// Markup with no end in this node.
    Open,
    /// A comment, an end tag or another construct with no attributes to keep, of this length.
    Verbatim(usize),
    StartTag(Tag),
}

fn markup(html: &str) -> Markup {
    let bytes = html.as_bytes();
    match bytes.get(1) {
        Some(b) if b.is_ascii_alphabetic() => {
            parse_tag(html).map_or(Markup::Open, Markup::StartTag)
        }
        // An end tag's attributes are ignored, but it still ends at a `>` outside quotes
        Some(b'/') => match bytes.get(2) {
            Some(b) if b.is_ascii_alphabetic() => {
                parse_tag(html).map_or(Markup::Open, |tag| Markup::Verbatim(tag.len))
            }
            Some(b'>') => Markup::Verbatim(3),
            Some(_) => bogus_comment(html),
            None => Markup::Text,
        },
        Some(b'!') if html[2..].starts_with("--") => comment(html),
        // A CDATA section ends where it does only inside SVG or MathML, so it shows as text
        Some(b'!') if html[2..].starts_with("[CDATA[") => Markup::Open,
        Some(b'!' | b'?') => bogus_comment(html),
        _ => Markup::Text,
    }
}

/// `<!x`, `<?x` and `</` before anything but a letter end at the first `>`, quotes or not.
fn bogus_comment(html: &str) -> Markup {
    html[1..]
        .find('>')
        .map_or(Markup::Open, |end| Markup::Verbatim(end + 2))
}

/// A comment ends at `-->` or `--!>`, or at once as `<!-->` or `<!--->`.
fn comment(html: &str) -> Markup {
    let body = &html[4..];
    if body.starts_with('>') {
        return Markup::Verbatim(5);
    }
    if body.starts_with("->") {
        return Markup::Verbatim(6);
    }
    let end = [
        body.find("-->").map(|at| at + 3),
        body.find("--!>").map(|at| at + 4),
    ];
    end.into_iter()
        .flatten()
        .min()
        .map_or(Markup::Open, |end| Markup::Verbatim(4 + end))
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

/// The tag `html` starts with, or `None` when it does not end in `html`.
fn parse_tag(html: &str) -> Option<Tag> {
    let bytes = html.as_bytes();
    let mut i = if bytes[1] == b'/' { 2 } else { 1 };
    let name_start = i;
    while i < bytes.len() && !is_space(bytes[i]) && !matches!(bytes[i], b'/' | b'>') {
        i += 1;
    }
    let name = html[name_start..i].to_ascii_lowercase();
    let mut attributes = Vec::new();
    loop {
        // A `/` between attributes is read as whitespace unless a `>` follows it
        while i < bytes.len() && (is_space(bytes[i]) || bytes[i] == b'/') {
            i += 1;
        }
        match bytes.get(i)? {
            b'>' => {
                return Some(Tag {
                    name,
                    attributes,
                    len: i + 1,
                });
            }
            _ => {
                let start = i;
                // The first character belongs to the name, even an `=`
                i += 1;
                while i < bytes.len()
                    && !is_space(bytes[i])
                    && !matches!(bytes[i], b'/' | b'>' | b'=')
                {
                    i += 1;
                }
                let name_end = i;
                while i < bytes.len() && is_space(bytes[i]) {
                    i += 1;
                }
                let mut end = name_end;
                let mut value = None;
                if *bytes.get(i)? == b'=' {
                    i += 1;
                    while i < bytes.len() && is_space(bytes[i]) {
                        i += 1;
                    }
                    match *bytes.get(i)? {
                        q @ (b'"' | b'\'') => {
                            let from = i + 1;
                            let len = bytes[from..].iter().position(|&b| b == q)?;
                            value = Some(from..from + len);
                            i = from + len + 1;
                        }
                        // No value: the tag ends here
                        b'>' => {}
                        _ => {
                            let from = i;
                            while i < bytes.len() && !is_space(bytes[i]) && bytes[i] != b'>' {
                                i += 1;
                            }
                            value = Some(from..i);
                        }
                    }
                    end = i;
                }
                attributes.push(Attribute {
                    name: html[start..name_end].to_ascii_lowercase(),
                    span: start..end,
                    value,
                });
            }
        }
    }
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
    if DROPPED_ATTRIBUTES.contains(&name) {
        return Some((attribute.span.clone(), String::new()));
    }
    let range = attribute.value.clone().filter(|v| !v.is_empty())?;
    let value = &raw[range.clone()];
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
    // A fragment naming an element of the note: a map, or what SVG uses, links or clones
    let fragment =
        name == "usemap" || (matches!(name, "href" | "xlink:href") && !matches!(tag, "a" | "area"));
    if fragment && value.starts_with('#') {
        return prefixed_at(1);
    }
    if value.contains("url(") {
        return Some((range, prefixed_urls(value)));
    }
    None
}

/// `value` with each `url(#id)` naming `#{ID_PREFIX}id`, quoted or not.
fn prefixed_urls(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + ID_PREFIX.len());
    let mut rest = value;
    while let Some(pos) = rest.find("url(") {
        let after = pos + "url(".len();
        out.push_str(&rest[..after]);
        rest = &rest[after..];
        let quote = rest.len() - rest.trim_start_matches(['"', '\'']).len();
        if rest[quote..].starts_with('#') {
            out.push_str(&rest[..=quote]);
            out.push_str(ID_PREFIX);
            rest = &rest[quote + 1..];
        }
    }
    out.push_str(rest);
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
            attrs(r#"<label for="edit-btn">x</label><button form=f>x</button>"#),
            r#"<label for="user-content-edit-btn">x</label><button form=user-content-f>x</button>"#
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
            ("a <!-- b", "a &lt;!-- b"),
            ("<!x", "&lt;!x"),
            ("<?x", "&lt;?x"),
            ("</div", "&lt;/div"),
        ] {
            assert_eq!(attrs(html), expected);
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
