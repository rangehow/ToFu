//! Text helpers for Turn projection, ported from `lib/turn_lifecycle.py`.

/// Python `str.splitlines` boundaries, including the Unicode separators.
fn is_line_boundary(c: char) -> bool {
    matches!(
        c,
        '\n' | '\r'
            | '\u{0b}'
            | '\u{0c}'
            | '\u{1c}'
            | '\u{1d}'
            | '\u{1e}'
            | '\u{85}'
            | '\u{2028}'
            | '\u{2029}'
    )
}

fn split_lines(value: &str) -> Vec<&str> {
    let mut lines = Vec::new();
    let mut start = 0;
    let mut chars = value.char_indices().peekable();
    while let Some((index, c)) = chars.next() {
        if !is_line_boundary(c) {
            continue;
        }
        lines.push(&value[start..index]);
        if c == '\r' && chars.peek().is_some_and(|(_, next)| *next == '\n') {
            chars.next();
            start = index + 2;
        } else {
            start = index + c.len_utf8();
        }
    }
    if start < value.len() {
        lines.push(&value[start..]);
    }
    lines
}

/// First non-empty stripped line of a Turn content, bounded to 160 characters.
pub fn later_turn_preview(content: &str) -> String {
    for line in split_lines(content) {
        let trimmed = line.trim();
        if !trimmed.is_empty() {
            return trimmed.chars().take(160).collect();
        }
    }
    String::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_skips_blank_lines_and_truncates() {
        assert_eq!(later_turn_preview("  \n  hello  \nworld"), "hello");
        assert_eq!(later_turn_preview("one\rtwo"), "one");
        assert_eq!(later_turn_preview("one\r\ntwo"), "one");
        assert_eq!(later_turn_preview("one\u{2028}two"), "one");
        assert_eq!(later_turn_preview(""), "");
        assert_eq!(
            later_turn_preview("x".repeat(200).as_str()).chars().count(),
            160
        );
    }
}
