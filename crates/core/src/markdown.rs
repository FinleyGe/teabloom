//! Pure domain helpers for Markdown-enabled `ColType::Text` columns.

/// Convert raw Markdown text into a clean single-line compact preview suitable for
/// fixed-height TreeGrid / Flat Grid cells.
///
/// - Strips code-block fences (` ``` ` / `~~~`) while keeping inner code lines readable.
/// - Strips ATX heading `#` prefixes, blockquote `>` prefixes, list/task-list markers,
///   inline formatting markers (`**`, `__`, `*`, `_`, `~~`), inline code backticks, and
///   keeps only `label` from `[label](url)` / `![alt](url)`.
/// - Collapses multi-line text and repeated whitespace into a single readable line.
/// - Truncates gracefully by Unicode scalar count (`chars()`) and appends `…` when
///   exceeding `max_chars` (UTF-8 safe for CJK and Emoji).
pub fn strip_markdown_preview(raw: &str, max_chars: usize) -> String {
    if max_chars == 0 || raw.is_empty() {
        return String::new();
    }

    let mut lines_out: Vec<String> = Vec::new();
    let mut active_fence: Option<(char, usize)> = None;

    for raw_line in raw.lines() {
        let trimmed = raw_line.trim();

        if let Some((fence_char, fence_len)) = active_fence {
            if is_closing_fence(trimmed, fence_char, fence_len) {
                active_fence = None;
                continue;
            }
            if !trimmed.is_empty() {
                lines_out.push(trimmed.to_string());
            }
            continue;
        }

        if let Some(fence) = parse_opening_fence(trimmed) {
            active_fence = Some(fence);
            continue;
        }

        if trimmed.is_empty() || is_horizontal_rule(trimmed) {
            continue;
        }

        let stripped_block = strip_block_prefixes(trimmed);
        if stripped_block.is_empty() {
            continue;
        }

        let stripped_inline = strip_inline_markdown(stripped_block);
        if !stripped_inline.trim().is_empty() {
            lines_out.push(stripped_inline);
        }
    }

    if lines_out.is_empty() {
        return String::new();
    }

    let collapsed = collapse_whitespace(&lines_out.join(" "));
    truncate_with_ellipsis(&collapsed, max_chars)
}

fn parse_opening_fence(trimmed: &str) -> Option<(char, usize)> {
    let first = trimmed.chars().next()?;
    if first != '`' && first != '~' {
        return None;
    }
    let count = trimmed.chars().take_while(|&c| c == first).count();
    if count < 3 {
        return None;
    }
    // CommonMark: backtick fence info string cannot contain backticks.
    if first == '`' && trimmed[count..].contains('`') {
        return None;
    }
    Some((first, count))
}

fn is_closing_fence(trimmed: &str, fence_char: char, min_len: usize) -> bool {
    let count = trimmed.chars().take_while(|&c| c == fence_char).count();
    count >= min_len && trimmed[count..].trim().is_empty()
}

fn is_horizontal_rule(trimmed: &str) -> bool {
    let mut marker: Option<char> = None;
    let mut count = 0usize;
    for ch in trimmed.chars() {
        if ch.is_whitespace() {
            continue;
        }
        if matches!(ch, '-' | '*' | '_') {
            if let Some(m) = marker {
                if m != ch {
                    return false;
                }
            } else {
                marker = Some(ch);
            }
            count += 1;
        } else {
            return false;
        }
    }
    count >= 3
}

fn strip_block_prefixes(mut s: &str) -> &str {
    // Strip one or more blockquote prefixes (`> ` / `>`).
    loop {
        let trimmed = s.trim_start();
        if let Some(rest) = trimmed.strip_prefix('>') {
            s = rest.trim_start();
        } else {
            s = trimmed;
            break;
        }
    }

    // Strip ATX heading prefix (`#`..=`######` followed by whitespace or end-of-line).
    let hash_count = s.bytes().take_while(|&b| b == b'#').count();
    if (1..=6).contains(&hash_count) {
        let rest = &s[hash_count..];
        if rest.is_empty() {
            return "";
        }
        if rest.starts_with(char::is_whitespace) {
            s = strip_closing_atx_hashes(rest.trim());
            return s;
        }
    }

    // Strip task-list / unordered-list markers.
    for prefix in [
        "- [ ] ", "- [x] ", "- [X] ", "* [ ] ", "* [x] ", "* [X] ", "+ [ ] ", "+ [x] ", "+ [X] ",
        "- ", "* ", "+ ",
    ] {
        if let Some(rest) = s.strip_prefix(prefix) {
            return rest.trim_start();
        }
    }

    s
}

fn strip_closing_atx_hashes(s: &str) -> &str {
    let trimmed = s.trim_end();
    let without_hashes = trimmed.trim_end_matches('#');
    if without_hashes.len() < trimmed.len()
        && (without_hashes.is_empty() || without_hashes.ends_with(char::is_whitespace))
    {
        without_hashes.trim_end()
    } else {
        trimmed
    }
}

fn strip_inline_markdown(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;
    let bytes = input.as_bytes();

    while i < bytes.len() {
        let b = bytes[i];

        // Backslash escape for ASCII punctuation (e.g. `\*`, `\#`, `\[`).
        if b == b'\\' && i + 1 < bytes.len() && bytes[i + 1].is_ascii_punctuation() {
            out.push(bytes[i + 1] as char);
            i += 2;
            continue;
        }

        // Inline code span: `` `code` `` or ```` ``code`` ````.
        if b == b'`' {
            let tick_len = bytes[i..].iter().take_while(|&&c| c == b'`').count();
            let content_start = i + tick_len;
            if let Some(rel_end) = find_closing_backticks(&input[content_start..], tick_len) {
                let inner = &input[content_start..content_start + rel_end];
                out.push_str(inner.trim());
                i = content_start + rel_end + tick_len;
                continue;
            }
            // Unclosed backtick run: emit literally.
            out.push_str(&input[i..content_start]);
            i = content_start;
            continue;
        }

        // Image `![alt](url)` or link `[label](url)`.
        if b == b'!' && i + 1 < bytes.len() && bytes[i + 1] == b'[' {
            if let Some((label, next_i)) = parse_markdown_link(input, i + 1) {
                out.push_str(&strip_inline_markdown(label));
                i = next_i;
                continue;
            }
        } else if b == b'['
            && let Some((label, next_i)) = parse_markdown_link(input, i)
        {
            out.push_str(&strip_inline_markdown(label));
            i = next_i;
            continue;
        }

        // Paired inline emphasis / strikethrough delimiters: `***`, `___`, `**`, `__`, `~~`, `*`, `_`.
        if let Some((delim, is_underscore)) = match_inline_delimiter(input, i) {
            let dlen = delim.len();
            let prev_is_alnum = i > 0
                && input[..i]
                    .chars()
                    .next_back()
                    .is_some_and(char::is_alphanumeric);

            // Preserve intraword underscores like `foo_bar_baz`.
            if !(is_underscore && prev_is_alnum)
                && let Some(rel_end) = find_closing_delimiter(&input[i + dlen..], delim, is_underscore)
            {
                let inner = &input[i + dlen..i + dlen + rel_end];
                if !inner.is_empty() {
                    out.push_str(&strip_inline_markdown(inner));
                    i = i + dlen + rel_end + dlen;
                    continue;
                }
            }
        }

        // Copy next full UTF-8 char.
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }

    out
}

fn find_closing_backticks(rest: &str, tick_len: usize) -> Option<usize> {
    let bytes = rest.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'`' {
            let run = bytes[i..].iter().take_while(|&&c| c == b'`').count();
            if run == tick_len {
                return Some(i);
            }
            i += run;
        } else {
            i += 1;
        }
    }
    None
}

fn parse_markdown_link(input: &str, open_bracket: usize) -> Option<(&str, usize)> {
    let bytes = input.as_bytes();
    if bytes.get(open_bracket) != Some(&b'[') {
        return None;
    }

    // Find matching `]` allowing simple nested brackets.
    let mut depth = 0usize;
    let mut j = open_bracket;
    let mut close_bracket = None;
    while j < bytes.len() {
        match bytes[j] {
            b'\\' if j + 1 < bytes.len() => {
                if bytes[j + 1].is_ascii_punctuation() {
                    j += 2;
                } else {
                    j += 1;
                }
                continue;
            }
            b'[' => depth += 1,
            b']' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    close_bracket = Some(j);
                    break;
                }
            }
            _ => {}
        }
        j += 1;
    }
    let close_bracket = close_bracket?;

    if bytes.get(close_bracket + 1) != Some(&b'(') {
        return None;
    }

    // Find matching `)` allowing balanced parentheses inside URLs (e.g. Wikipedia links).
    let mut paren_depth = 0usize;
    let mut k = close_bracket + 1;
    let mut close_paren = None;
    while k < bytes.len() {
        match bytes[k] {
            b'\\' if k + 1 < bytes.len() => {
                if bytes[k + 1].is_ascii_punctuation() {
                    k += 2;
                } else {
                    k += 1;
                }
                continue;
            }
            b'(' => paren_depth += 1,
            b')' => {
                paren_depth = paren_depth.saturating_sub(1);
                if paren_depth == 0 {
                    close_paren = Some(k);
                    break;
                }
            }
            _ => {}
        }
        k += 1;
    }
    let close_paren = close_paren?;

    let label = &input[open_bracket + 1..close_bracket];
    Some((label, close_paren + 1))
}

fn match_inline_delimiter(input: &str, idx: usize) -> Option<(&'static str, bool)> {
    let rest = &input[idx..];
    for &(delim, is_underscore) in &[
        ("***", false),
        ("___", true),
        ("**", false),
        ("__", true),
        ("~~", false),
        ("*", false),
        ("_", true),
    ] {
        if rest.starts_with(delim) {
            return Some((delim, is_underscore));
        }
    }
    None
}

fn find_closing_delimiter(rest: &str, delim: &str, is_underscore: bool) -> Option<usize> {
    let bytes = rest.as_bytes();
    let dlen = delim.len();
    // Opening delimiter shouldn't be immediately followed by whitespace for single `*`/`_`.
    if dlen == 1 && rest.starts_with(char::is_whitespace) {
        return None;
    }

    let mut i = 0usize;
    while i + dlen <= bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            if bytes[i + 1].is_ascii_punctuation() {
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }
        if bytes[i] == b'`' {
            let tick_len = bytes[i..].iter().take_while(|&&c| c == b'`').count();
            if let Some(rel) = find_closing_backticks(&rest[i + tick_len..], tick_len) {
                i = i + tick_len + rel + tick_len;
                continue;
            }
        }
        if rest[i..].starts_with(delim) {
            if dlen == 1 && i > 0 && rest[..i].ends_with(char::is_whitespace) {
                i += 1;
                continue;
            }
            if is_underscore
                && let Some(next_ch) = rest[i + dlen..].chars().next()
                && next_ch.is_alphanumeric()
            {
                i += 1;
                continue;
            }
            return Some(i);
        }
        let ch = rest[i..].chars().next().unwrap();
        i += ch.len_utf8();
    }
    None
}

fn collapse_whitespace(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut prev_space = true; // trims leading whitespace automatically
    for ch in s.chars() {
        if ch.is_whitespace() {
            if !prev_space {
                out.push(' ');
                prev_space = true;
            }
        } else {
            out.push(ch);
            prev_space = false;
        }
    }
    if out.ends_with(' ') {
        out.pop();
    }
    out
}

fn truncate_with_ellipsis(s: &str, max_chars: usize) -> String {
    let char_count = s.chars().count();
    if char_count <= max_chars {
        return s.to_string();
    }
    if max_chars == 1 {
        return "…".to_string();
    }
    let mut out: String = s.chars().take(max_chars - 1).collect();
    while out.ends_with(' ') {
        out.pop();
    }
    out.push('…');
    out
}

/// Inline Markdown span used by the in-app Changelog viewer and lightweight rich text renderers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MarkdownInline {
    Text(String),
    Bold(String),
    Italic(String),
    Code(String),
}

/// Parse inline Markdown spans: `` `code` ``, `**bold**`, `*italic*`.
/// Unclosed delimiters degrade safely to plain text.
pub fn parse_markdown_inlines(input: &str) -> Vec<MarkdownInline> {
    let mut out = Vec::new();
    let mut buf = String::new();
    let bytes = input.as_bytes();
    let mut i = 0usize;

    let flush_buf = |buf: &mut String, out: &mut Vec<MarkdownInline>| {
        if !buf.is_empty() {
            out.push(MarkdownInline::Text(std::mem::take(buf)));
        }
    };

    while i < bytes.len() {
        // Inline code: `...`
        if bytes[i] == b'`'
            && let Some(rel_end) = input[i + 1..].find('`')
        {
            let code = &input[i + 1..i + 1 + rel_end];
            if !code.is_empty() {
                flush_buf(&mut buf, &mut out);
                out.push(MarkdownInline::Code(code.to_string()));
                i += rel_end + 2;
                continue;
            }
        }
        // Bold: **...**
        if bytes[i] == b'*'
            && i + 1 < bytes.len()
            && bytes[i + 1] == b'*'
            && let Some(rel_end) = input[i + 2..].find("**")
        {
            let bold = &input[i + 2..i + 2 + rel_end];
            if !bold.is_empty() {
                flush_buf(&mut buf, &mut out);
                out.push(MarkdownInline::Bold(bold.to_string()));
                i += rel_end + 4;
                continue;
            }
        }
        // Italic: *...*
        if bytes[i] == b'*'
            && let Some(rel_end) = input[i + 1..].find('*')
        {
            let italic = &input[i + 1..i + 1 + rel_end];
            if !italic.is_empty() && !italic.starts_with(' ') && !italic.ends_with(' ') {
                flush_buf(&mut buf, &mut out);
                out.push(MarkdownInline::Italic(italic.to_string()));
                i += rel_end + 2;
                continue;
            }
        }

        let ch = input[i..].chars().next().unwrap();
        buf.push(ch);
        i += ch.len_utf8();
    }

    flush_buf(&mut buf, &mut out);
    out
}

#[cfg(test)]
mod tests {
    use super::{MarkdownInline, parse_markdown_inlines, strip_markdown_preview};

    #[test]
    fn strips_headings_inline_formatting_and_links() {
        let raw = "# 发布说明\n\n支持 **实时渲染**、__双下划线__、*斜体*、~~删除线~~ 与 `inline_code`。\n详见 [Teabloom 文档](https://teabloom.dev/docs)。";
        assert_eq!(
            strip_markdown_preview(raw, 200),
            "发布说明 支持 实时渲染、双下划线、斜体、删除线 与 inline_code。 详见 Teabloom 文档。"
        );
    }

    #[test]
    fn strips_code_fences_and_folds_multiline() {
        let raw = "```rust\nlet total = a * b;\nprintln!(\"ok\");\n```\n\n> 引用段落\n- [ ] 待办项\n- [x] 已完成";
        assert_eq!(
            strip_markdown_preview(raw, 200),
            "let total = a * b; println!(\"ok\"); 引用段落 待办项 已完成"
        );
    }

    #[test]
    fn preserves_snake_case_and_math_stars() {
        let raw = "字段 `col_name` 与 foo_bar_baz 以及 2 * 3 = 6";
        assert_eq!(
            strip_markdown_preview(raw, 200),
            "字段 col_name 与 foo_bar_baz 以及 2 * 3 = 6"
        );
    }

    #[test]
    fn truncates_safely_on_cjk_and_emoji_boundaries() {
        let raw = "## 🚀 茶花发布计划：支持中文、Emoji 🎉✨ 与长文本截断";
        let preview = strip_markdown_preview(raw, 12);
        assert_eq!(preview, "🚀 茶花发布计划：支持…");
        assert!(preview.chars().count() <= 12);

        // Extreme small budgets must never panic.
        assert_eq!(strip_markdown_preview(raw, 0), "");
        assert_eq!(strip_markdown_preview(raw, 1), "…");
        assert_eq!(strip_markdown_preview("😀😁😂", 2), "😀…");
        assert_eq!(strip_markdown_preview("😀😁😂", 3), "😀😁😂");
    }

    #[test]
    fn handles_nested_formatting_in_links_and_images_and_hr() {
        let raw = "---\n![架构图](https://example.com/arch.png) 与 [**API 参考**](https://example.com/api_(v2))\n***";
        assert_eq!(
            strip_markdown_preview(raw, 200),
            "架构图 与 API 参考"
        );
    }

    #[test]
    fn handles_empty_and_whitespace_only_inputs() {
        assert_eq!(strip_markdown_preview("", 50), "");
        assert_eq!(strip_markdown_preview("   \n\t\n  ", 50), "");
        assert_eq!(strip_markdown_preview("```\n```", 50), "");
    }

    #[test]
    fn handles_backslash_before_multibyte_cjk_and_emoji_without_panic() {
        assert_eq!(strip_markdown_preview("*foo\\中文*", 50), "foo\\中文");
        assert_eq!(strip_markdown_preview("**hello\\😀**", 50), "hello\\😀");
        assert_eq!(strip_markdown_preview("_a\\中_", 50), "a\\中");
        assert_eq!(strip_markdown_preview("~~测\\试~~", 50), "测\\试");
        assert_eq!(strip_markdown_preview("__粗\\体__", 50), "粗\\体");
        assert_eq!(strip_markdown_preview("***三\\星🎉***", 50), "三\\星🎉");
        assert_eq!(strip_markdown_preview("___下\\划🚀___", 50), "下\\划🚀");
        assert_eq!(
            strip_markdown_preview("*\\*转义星号\\中文*", 50),
            "*转义星号\\中文"
        );
        assert_eq!(
            strip_markdown_preview("[链接\\中文](https://example.com/路径\\😀)", 50),
            "链接\\中文"
        );
        // Unclosed delimiters ending with backslash or backslash + multibyte char must not panic.
        assert_eq!(strip_markdown_preview("*foo\\中文", 50), "*foo\\中文");
        assert_eq!(strip_markdown_preview("**hello\\😀", 50), "**hello\\😀");
        assert_eq!(strip_markdown_preview("*末尾\\", 50), "*末尾\\");
    }

    #[test]
    fn parse_markdown_inlines_parses_bold_italic_code_and_degrades_unclosed() {
        let inlines =
            parse_markdown_inlines("Hello **bold**, *italic*, `code`, and unclosed **raw");
        assert!(inlines.contains(&MarkdownInline::Bold("bold".to_string())));
        assert!(inlines.contains(&MarkdownInline::Italic("italic".to_string())));
        assert!(inlines.contains(&MarkdownInline::Code("code".to_string())));
        assert!(inlines
            .iter()
            .any(|s| matches!(s, MarkdownInline::Text(t) if t.contains("**raw"))));
    }
}
