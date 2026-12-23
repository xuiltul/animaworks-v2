//! Language-aware prompt token estimation and truncation.
//! Ported from v1 `core/text/tokens.py`.

pub const CJK_TOKENS_PER_CHAR: f64 = 1.14;
pub const OTHER_TOKENS_PER_CHAR: f64 = 0.31;

pub const OMISSION_MARKER: &str = "...";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Keep {
    Head,
    Tail,
}

fn is_cjk(c: char) -> bool {
    matches!(
        c as u32,
        0x3000..=0x30ff
            | 0x3400..=0x4dbf
            | 0x4e00..=0x9fff
            | 0xac00..=0xd7af
            | 0xff00..=0xffef
    )
}

fn cjk_char_count(text: &str) -> usize {
    text.chars().filter(|&c| is_cjk(c)).count()
}

/// Estimate tokens using calibrated CJK and non-CJK character weights.
pub fn estimate_tokens(text: &str) -> usize {
    if text.is_empty() {
        return 0;
    }
    let cjk_chars = cjk_char_count(text);
    let other_chars = text.chars().count() - cjk_chars;
    (cjk_chars as f64 * CJK_TOKENS_PER_CHAR + other_chars as f64 * OTHER_TOKENS_PER_CHAR) as usize
}

/// Python `str.splitlines(keepends=True)` equivalent boundaries.
fn splitlines_keepends(text: &str) -> Vec<&str> {
    let mut lines = Vec::new();
    let mut start = 0usize;
    let mut chars = text.char_indices().peekable();
    while let Some((idx, c)) = chars.next() {
        let is_break = matches!(
            c,
            '\n' | '\r'
                | '\u{000b}'
                | '\u{000c}'
                | '\u{001c}'
                | '\u{001d}'
                | '\u{001e}'
                | '\u{0085}'
                | '\u{2028}'
                | '\u{2029}'
        );
        if is_break {
            let mut end = idx + c.len_utf8();
            if c == '\r'
                && let Some(&(next_idx, '\n')) = chars.peek()
            {
                chars.next();
                end = next_idx + 1;
            }
            lines.push(&text[start..end]);
            start = end;
        }
    }
    if start < text.len() {
        lines.push(&text[start..]);
    }
    lines
}

fn slice_chars(text: &str, start: usize, end: usize) -> String {
    text.chars()
        .skip(start)
        .take(end.saturating_sub(start))
        .collect()
}

fn truncate_chars(text: &str, max_tokens: usize, keep: Keep) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut low = 0usize;
    let mut high = chars.len();
    while low < high {
        let size = low + (high - low).div_ceil(2);
        let sliced: String = if keep == Keep::Head {
            chars[..size].iter().collect()
        } else {
            chars[chars.len() - size..].iter().collect()
        };
        let candidate = match keep {
            Keep::Head => format!("{sliced}{OMISSION_MARKER}"),
            Keep::Tail => format!("{OMISSION_MARKER}{sliced}"),
        };
        if estimate_tokens(&candidate) <= max_tokens {
            low = size;
        } else {
            high = size - 1;
        }
    }

    if low == 0 {
        return if estimate_tokens(OMISSION_MARKER) <= max_tokens {
            OMISSION_MARKER.to_string()
        } else {
            String::new()
        };
    }
    let sliced: String = if keep == Keep::Head {
        chars[..low].iter().collect()
    } else {
        chars[chars.len() - low..].iter().collect()
    };
    match keep {
        Keep::Head => format!("{sliced}{OMISSION_MARKER}"),
        Keep::Tail => format!("{OMISSION_MARKER}{sliced}"),
    }
}

/// Truncate text to a token budget, preferring complete retained lines.
pub fn truncate_to_tokens(text: &str, max_tokens: usize, keep: Keep) -> String {
    if text.is_empty() || max_tokens == 0 {
        return String::new();
    }
    if estimate_tokens(text) <= max_tokens {
        return text.to_string();
    }

    let lines = splitlines_keepends(text);
    if lines.len() <= 1 {
        return truncate_chars(text, max_tokens, keep);
    }

    match keep {
        Keep::Head => {
            let mut retained = String::new();
            for line in &lines[..lines.len() - 1] {
                let candidate = format!("{retained}{line}{OMISSION_MARKER}");
                if estimate_tokens(&candidate) > max_tokens {
                    break;
                }
                retained.push_str(line);
            }
            if !retained.is_empty() {
                return format!("{retained}{OMISSION_MARKER}");
            }
            truncate_chars(lines[0], max_tokens, keep)
        }
        Keep::Tail => {
            let mut retained = String::new();
            for line in lines[1..].iter().rev() {
                let candidate = format!("{OMISSION_MARKER}{line}{retained}");
                if estimate_tokens(&candidate) > max_tokens {
                    break;
                }
                retained = format!("{line}{retained}");
            }
            if !retained.is_empty() {
                return format!("{OMISSION_MARKER}{retained}");
            }
            truncate_chars(lines[lines.len() - 1], max_tokens, keep)
        }
    }
}

/// Slice by character count (Python `text[:size]` / `text[-size:]`).
pub fn truncate_chars_slice(text: &str, keep: Keep, count: usize) -> String {
    let total = text.chars().count();
    match keep {
        Keep::Head => slice_chars(text, 0, count.min(total)),
        Keep::Tail => slice_chars(text, total.saturating_sub(count), total),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn estimate_tokens_calibrated_and_empty() {
        assert_eq!(estimate_tokens(""), 0);
        assert_eq!(estimate_tokens("abcd"), 1);
        assert_eq!(estimate_tokens("あいう"), 3);
    }

    #[test]
    fn truncate_short_text_unchanged() {
        assert_eq!(truncate_to_tokens("hello", 100, Keep::Head), "hello");
        assert_eq!(truncate_to_tokens("", 100, Keep::Head), "");
        assert_eq!(truncate_to_tokens("hello", 0, Keep::Head), "");
    }

    #[test]
    fn truncate_head_prefers_lines() {
        let text = "line1\nline2\nline3\n";
        let out = truncate_to_tokens(text, 3, Keep::Head);
        assert_eq!(out, "line1\n...");
    }

    #[test]
    fn truncate_tail_and_single_line() {
        let text = "line1\nline2\nline3\n";
        let out = truncate_to_tokens(text, 3, Keep::Tail);
        assert_eq!(out, "...line3\n");
        let out = truncate_to_tokens(&"x".repeat(100), 2, Keep::Head);
        assert!(out.ends_with("..."));
        assert!(estimate_tokens(&out) <= 2);
    }

    #[test]
    fn truncate_crlf_split() {
        assert_eq!(splitlines_keepends("a\r\nb\n"), vec!["a\r\n", "b\n"]);
    }
}

#[cfg(test)]
mod prompt_a_tests {
    use super::*;

    #[test]
    fn empty_is_zero() {
        assert_eq!(estimate_tokens(""), 0);
    }

    #[test]
    fn ascii_and_cjk_weights() {
        // 100 ASCII chars -> int(31.0) = 31
        assert_eq!(estimate_tokens(&"a".repeat(100)), 31);
        // 10 CJK chars -> int(11.4) = 11
        assert_eq!(estimate_tokens(&"あ".repeat(10)), 11);
        // mixed: 5 CJK (5.7) + 10 ASCII (3.1) = int(8.8) = 8
        assert_eq!(
            estimate_tokens(&format!("{}{}", "あ".repeat(5), "x".repeat(10))),
            8
        );
        // boundary codepoints from the CJK regex (ideographic space / fullwidth)
        assert_eq!(estimate_tokens("\u{3000}\u{ff01}\u{ac00}"), 3);
        assert_eq!(estimate_tokens("\u{4dbf}\u{4e00}\u{3400}\u{30ff}"), 4);
    }
}
