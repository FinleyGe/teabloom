//! Extend Selection, IntelliJ-style: each press grows the selection to the
//! next enclosing unit — word, the inside then the whole of a bracket / quote
//! / Markdown pair, the line's text, the paragraph (or a code fence's body,
//! then the fence), the document.

use std::ops::Range;

use unicode_segmentation::UnicodeSegmentation;

use crate::markdown_syntax;

/// The next larger unit around `sel` in `text`, or None at the whole text.
pub(crate) fn expand(text: &str, sel: Range<usize>) -> Option<Range<usize>> {
    candidates(text, &sel)
        .into_iter()
        .filter(|c| c.start <= sel.start && sel.end <= c.end && *c != sel)
        .min_by_key(|c| c.len())
}

fn candidates(text: &str, sel: &Range<usize>) -> Vec<Range<usize>> {
    let mut out = Vec::new();
    for (i, w) in text.unicode_word_indices() {
        if i <= sel.start && sel.end <= i + w.len() {
            out.push(i..i + w.len());
        }
    }
    let line_start = text[..sel.start].rfind('\n').map_or(0, |i| i + 1);
    let line_end = text[sel.end..]
        .find('\n')
        .map_or(text.len(), |i| sel.end + i);
    let line = &text[line_start..line_end];
    // Pairs only within one line.
    if !text[sel.clone()].contains('\n') {
        let (before, after) = (&text[line_start..sel.start], &text[sel.end..line_end]);
        for (open, close) in [('(', ')'), ('[', ']'), ('{', '}')] {
            if let (Some(o), Some(c)) = (
                unmatched_open(before, open, close),
                unmatched_close(after, open, close),
            ) {
                let (o, c) = (line_start + o, sel.end + c);
                out.push(o + 1..c);
                out.push(o..c + 1);
            }
        }
        for m in ["**", "~~", "==", "`", "*", "_", "\""] {
            if let (Some(o), Some(c)) = (marker_before(before, m), marker_after(after, m)) {
                let (o, c) = (line_start + o, sel.end + c);
                out.push(o + m.len()..c);
                out.push(o..c + m.len());
            }
        }
    }
    // The line's text (past indent / list marker / task box). Not the whole
    // line after it: the marker is hidden in WYSIWYG, so that step looked
    // like a press that did nothing.
    let body = markdown_syntax::task_prefix(line)
        .map(|(l, ..)| l)
        .or_else(|| markdown_syntax::list_prefix(line).map(|(l, ..)| l))
        .unwrap_or_else(|| line.len() - line.trim_start().len());
    out.push(line_start + body..line_start + line.trim_end().len());
    // The paragraph, or a code fence's body then the whole fence.
    let starts: Vec<usize> = std::iter::once(0)
        .chain(text.match_indices('\n').map(|(i, _)| i + 1))
        .collect();
    let line_of = |off: usize| starts.partition_point(|&s| s <= off) - 1;
    let line_range = |l: usize| starts[l]..starts.get(l + 1).map_or(text.len(), |&s| s - 1);
    let (first, last) = (line_of(sel.start), line_of(sel.end));
    let mut fence = None;
    for l in 0..starts.len() {
        let t = text[line_range(l)].trim_start();
        if t.starts_with("```") || t.starts_with("~~~") {
            match fence {
                None => fence = Some(l),
                Some(open) => {
                    if open < first && last < l {
                        out.push(starts[open + 1]..line_range(l - 1).end);
                        out.push(starts[open]..line_range(l).end);
                    }
                    fence = None;
                }
            }
        }
    }
    let blank = |l: usize| text[line_range(l)].trim().is_empty();
    let (mut top, mut bottom) = (first, last);
    while top > 0 && !blank(top - 1) {
        top -= 1;
    }
    while bottom + 1 < starts.len() && !blank(bottom + 1) {
        bottom += 1;
    }
    out.push(starts[top]..line_range(bottom).end);
    out.push(0..text.len());
    out
}

/// Byte index in `s` of the last `open` not closed before the end.
fn unmatched_open(s: &str, open: char, close: char) -> Option<usize> {
    let mut depth = 0;
    for (i, ch) in s.char_indices().rev() {
        if ch == close {
            depth += 1;
        } else if ch == open {
            if depth == 0 {
                return Some(i);
            }
            depth -= 1;
        }
    }
    None
}

/// Byte index in `s` of the first `close` not opened after the start.
fn unmatched_close(s: &str, open: char, close: char) -> Option<usize> {
    let mut depth = 0;
    for (i, ch) in s.char_indices() {
        if ch == open {
            depth += 1;
        } else if ch == close {
            if depth == 0 {
                return Some(i);
            }
            depth -= 1;
        }
    }
    None
}

/// The nearest `m` at the end side of `s` — a lone one for one-char markers,
/// so `*` doesn't match half of `**`.
fn marker_before(s: &str, m: &str) -> Option<usize> {
    s.rmatch_indices(m).map(|(i, _)| i).find(|&i| lone(s, i, m))
}

fn marker_after(s: &str, m: &str) -> Option<usize> {
    s.match_indices(m).map(|(i, _)| i).find(|&i| lone(s, i, m))
}

fn lone(s: &str, i: usize, m: &str) -> bool {
    m.len() > 1 || !(s[..i].ends_with(m) || s[i + m.len()..].starts_with(m))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Press Extend repeatedly from a caret, collecting each selection.
    fn steps(text: &str, caret: usize) -> Vec<&str> {
        let mut sel = caret..caret;
        let mut out = Vec::new();
        while let Some(next) = expand(text, sel.clone()) {
            out.push(&text[next.clone()]);
            sel = next;
        }
        out
    }

    #[test]
    fn grows_through_pairs_line_paragraph_document() {
        let text = "Intro\n\n- see (the **big** idea) now\n  more\n\nEnd";
        let caret = text.find("big").unwrap() + 1;
        assert_eq!(
            steps(text, caret),
            [
                "big",
                "**big**",
                "the **big** idea",
                "(the **big** idea)",
                "see (the **big** idea) now",
                "- see (the **big** idea) now\n  more",
                text,
            ]
        );
    }

    #[test]
    fn code_fence_body_then_fence() {
        let text = "x\n```\nlet a = 1;\nlet b = 2;\n```\ny";
        let caret = text.find("b =").unwrap();
        let s = steps(text, caret);
        assert!(s.contains(&"let a = 1;\nlet b = 2;"), "{s:?}");
        assert!(s.contains(&"```\nlet a = 1;\nlet b = 2;\n```"), "{s:?}");
    }

    #[test]
    fn single_star_is_not_half_of_a_double() {
        let text = "a **bold** b";
        let caret = text.find("old").unwrap();
        assert_eq!(steps(text, caret)[1], "**bold**");
    }
}
