//! Task list items as comrak reads them, for toggling one from the page.

const BOM: &str = "\u{feff}";

/// Sets the task marker on 1-based `line` to `[x]` or `[ ]`, touching that one byte. Only
/// `[ ]`, `[x]` and `[X]` list items are tasks, as comrak reads them; an `X` stays when checked.
///
/// Lines end at `\n` or `\r\n`. A file with a lone `\r` is refused, as comrak counts it as a
/// line end in the body but not in front matter.
pub fn toggle_task(text: &str, line: usize, checked: bool) -> Result<String, String> {
    let not_a_task = || format!("line {line} is not a task");
    let index = line.checked_sub(1).ok_or_else(not_a_task)?;
    // comrak ends body lines at a lone \r but counts front matter by \n alone
    if has_lone_cr(text.as_bytes()) {
        return Err("a lone carriage return makes the file's line numbers ambiguous".into());
    }
    let (mut start, end) = line_span(text.as_bytes(), index).ok_or_else(not_a_task)?;
    if index == 0 && text[start..end].starts_with(BOM) {
        start += BOM.len();
    }
    let at = start + task_marker(&text.as_bytes()[start..end]).ok_or_else(not_a_task)?;
    let next = match (checked, text.as_bytes()[at]) {
        (true, b'X') => "X",
        (true, _) => "x",
        (false, _) => " ",
    };
    let mut out = text.to_string();
    out.replace_range(at..at + 1, next);
    Ok(out)
}

fn has_lone_cr(bytes: &[u8]) -> bool {
    bytes
        .iter()
        .enumerate()
        .any(|(i, &b)| b == b'\r' && bytes.get(i + 1) != Some(&b'\n'))
}

/// The byte range of the 0-based line `index`, without its line ending.
fn line_span(bytes: &[u8], index: usize) -> Option<(usize, usize)> {
    let mut start = 0;
    for _ in 0..index {
        let end = start
            + bytes[start..]
                .iter()
                .position(|&b| b == b'\n' || b == b'\r')?;
        start = match &bytes[end..] {
            [b'\r', b'\n', ..] => end + 2,
            _ => end + 1,
        };
    }
    let len = bytes[start..]
        .iter()
        .position(|&b| b == b'\n' || b == b'\r')
        .unwrap_or(bytes.len() - start);
    Some((start, start + len))
}

/// The offset of the marker inside `[ ]` on a task list item line, optionally in block quotes
/// and after the markers of the lists it opens on the same line.
fn task_marker(line: &[u8]) -> Option<usize> {
    let blank = |mut i: usize| {
        while matches!(line.get(i), Some(b' ' | b'\t')) {
            i += 1;
        }
        i
    };
    let mut i = blank(0);
    while line.get(i) == Some(&b'>') {
        i = blank(i + 1);
    }
    let after = loop {
        match line.get(i)? {
            b'-' | b'*' | b'+' => i += 1,
            b'0'..=b'9' => {
                let digits = line[i..].iter().take_while(|b| b.is_ascii_digit()).count();
                if digits > 9 || !matches!(line.get(i + digits), Some(b'.' | b')')) {
                    return None;
                }
                i += digits + 1;
            }
            _ => return None,
        }
        let after = blank(i);
        if after == i {
            return None;
        }
        if line.get(after) == Some(&b'[') {
            break after;
        }
        i = after;
        while line.get(i) == Some(&b'>') {
            i = blank(i + 1);
        }
    };
    let marker = after + 1;
    if !matches!(line.get(marker), Some(b' ' | b'x' | b'X')) || line.get(marker + 1) != Some(&b']')
    {
        return None;
    }
    match line.get(marker + 2) {
        None | Some(b' ' | b'\t' | 0x0B | 0x0C) => Some(marker),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn toggles_only_task_markers() {
        let text = "\u{feff}- [ ] a\n> 1. [X] b\n* [x]\n`[ ]` c\n- [ ]x d\n-[ ] e\n";
        assert_eq!(
            toggle_task(text, 1, true).unwrap(),
            "\u{feff}- [x] a\n> 1. [X] b\n* [x]\n`[ ]` c\n- [ ]x d\n-[ ] e\n"
        );
        assert_eq!(toggle_task(text, 2, true).unwrap(), text);
        assert!(toggle_task(text, 2, false).unwrap().contains("> 1. [ ] b"));
        assert!(toggle_task(text, 3, false).unwrap().contains("\n* [ ]\n"));
        for line in [0, 4, 5, 6, 7, 99] {
            assert!(toggle_task(text, line, true).is_err(), "{line}");
        }
    }

    #[test]
    fn refuses_a_file_with_a_lone_carriage_return() {
        assert_eq!(toggle_task("- [ ] a\r\n", 1, true).unwrap(), "- [x] a\r\n");
        for text in [
            "- [ ] a\r- [ ] b\n",
            "---\ntitle: a\rb: c\n---\n- [ ] one\n- [ ] two\n",
        ] {
            for line in 1..=6 {
                assert!(toggle_task(text, line, true).is_err(), "{text:?} {line}");
            }
        }
    }

    #[test]
    fn toggles_a_task_opened_with_its_lists() {
        assert_eq!(toggle_task("- - [ ] a\n", 1, true).unwrap(), "- - [x] a\n");
        assert_eq!(
            toggle_task("1. * [x] a\n", 1, false).unwrap(),
            "1. * [ ] a\n"
        );
        assert_eq!(
            toggle_task("- > - [ ] a\n", 1, true).unwrap(),
            "- > - [x] a\n"
        );
        assert!(toggle_task("- - x\n", 1, true).is_err());
    }
}
