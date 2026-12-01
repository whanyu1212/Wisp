//! Terminal-independent control and bidirectional character sanitization.

use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

/// Returns whether `character` is a Unicode bidirectional formatting control.
pub(crate) fn is_bidi_control(character: char) -> bool {
    matches!(
        character,
        '\u{061c}'
            | '\u{200e}'
            | '\u{200f}'
            | '\u{202a}'
            | '\u{202b}'
            | '\u{202c}'
            | '\u{202d}'
            | '\u{202e}'
            | '\u{2066}'
            | '\u{2067}'
            | '\u{2068}'
            | '\u{2069}'
    )
}

/// Returns whether `character` is an ASCII/Unicode control or bidi formatting control.
pub(crate) fn is_terminal_control(character: char) -> bool {
    character.is_control() || is_bidi_control(character)
}

/// Normalizes newlines, expands tabs to 4-column stops, and replaces control/bidi
/// characters with U+FFFD so untrusted strings render safely.
pub(crate) fn sanitize_control_text(content: &str) -> String {
    let normalized = content.replace("\r\n", "\n").replace('\r', "\n");
    let mut safe = String::with_capacity(normalized.len());
    let mut column = 0_usize;
    for grapheme in normalized.graphemes(true) {
        match grapheme {
            "\n" => {
                safe.push('\n');
                column = 0;
            }
            "\t" => {
                let spaces = 4 - (column % 4);
                safe.extend(std::iter::repeat_n(' ', spaces));
                column += spaces;
            }
            _ => {
                if grapheme.chars().any(is_terminal_control) {
                    let mut safe_grapheme = String::with_capacity(grapheme.len());
                    for character in grapheme.chars() {
                        if is_terminal_control(character) {
                            safe_grapheme.push('\u{FFFD}');
                        } else {
                            safe_grapheme.push(character);
                        }
                    }
                    column += safe_grapheme.as_str().width();
                    safe.push_str(&safe_grapheme);
                } else {
                    safe.push_str(grapheme);
                    column += grapheme.width();
                }
            }
        }
    }
    safe
}

/// Sanitizes `content`, flattens newlines into spaces, and truncates by display width
/// with a trailing `'…'`.
pub(crate) fn single_line_truncated(content: &str, width: usize) -> String {
    let content = sanitize_control_text(content).replace('\n', " ");
    if content.width() <= width {
        return content;
    }
    if width <= 1 {
        return "…".chars().take(width).collect();
    }
    let mut row = String::new();
    let mut columns = 0;
    for grapheme in content.graphemes(true) {
        let next = columns + grapheme.width();
        if next > width - 1 {
            break;
        }
        row.push_str(grapheme);
        columns = next;
    }
    row.push('…');
    row
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bidi_controls_are_detected() {
        for ch in ['\u{061c}', '\u{200e}', '\u{202e}', '\u{2066}', '\u{2069}'] {
            assert!(is_bidi_control(ch));
            assert!(is_terminal_control(ch));
        }
        assert!(!is_bidi_control('a'));
        assert!(!is_terminal_control(' '));
        assert!(is_terminal_control('\x1b'));
    }

    #[test]
    fn sanitize_control_text_normalizes_whitespace_and_replaces_controls() {
        assert_eq!(sanitize_control_text("a\r\nb\rc"), "a\nb\nc");
        assert_eq!(sanitize_control_text("a\tb"), "a   b");
        assert_eq!(
            sanitize_control_text("\x1b]0;title\x07ok"),
            "\u{FFFD}]0;title\u{FFFD}ok"
        );
        assert_eq!(sanitize_control_text("hi\u{202e}there"), "hi\u{FFFD}there");
    }

    #[test]
    fn single_line_truncated_flattens_and_respects_display_width() {
        assert_eq!(single_line_truncated("one\ntwo", 10), "one two");
        assert_eq!(single_line_truncated("hello", 0), "");
        assert_eq!(single_line_truncated("hello", 1), "…");
        assert_eq!(single_line_truncated("hello", 5), "hello");
        assert_eq!(single_line_truncated("hello world", 6), "hello…");
        assert_eq!(single_line_truncated("你好世界", 5), "你好…");
    }
}
