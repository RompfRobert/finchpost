//! Makes text from mail and from servers safe to print: no control characters, which can drive
//! a terminal, and no bidirectional overrides, which can make text read other than it is.

/// For a field shown on one line: newlines and tabs go too.
pub fn line(text: &str) -> String {
    text.chars().filter(|c| safe(*c)).collect()
}

/// For a text of many lines.
pub fn body(text: &str) -> String {
    text.chars()
        .filter(|c| matches!(c, '\n' | '\t') || safe(*c))
        .collect()
}

/// `is_control` is C0, DEL and C1.
fn safe(c: char) -> bool {
    !c.is_control()
        && !matches!(c, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOSTILE: &str = "a\x00b\x1b[31mc\r\x07\x7f\u{85}\u{9b}d\u{61c}\u{200e}\u{200f}\
                           \u{202a}\u{202e}\u{2066}\u{2069}e\n\tf é";

    #[test]
    fn a_line_keeps_no_control_or_bidi_characters() {
        assert_eq!(line(HOSTILE), "ab[31mcdef é");
    }

    #[test]
    fn a_body_also_keeps_newline_and_tab() {
        assert_eq!(body(HOSTILE), "ab[31mcde\n\tf é");
        assert_eq!(body("one\r\ntwo"), "one\ntwo");
    }
}
