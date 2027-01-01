//! Makes text from mail and from servers safe to print: no control characters, which can drive
//! a terminal, no bidirectional overrides, which can make text read other than it is, and no
//! separators or invisible characters. The joiners U+200C and U+200D stay: emoji and several
//! scripts need them.

use std::fmt::Write;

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

/// For serialised compact JSON: escapes what [`line`] drops and serde_json leaves as it is. Such
/// characters are only found inside strings, all below U+10000, and read back the same.
pub fn json(json: &str) -> String {
    let mut out = String::with_capacity(json.len());
    for c in json.chars() {
        if safe(c) {
            out.push(c);
        } else {
            // Writing to a `String` cannot fail.
            let _ = write!(out, "\\u{:04x}", u32::from(c));
        }
    }
    out
}

/// `is_control` is C0, DEL and C1.
fn safe(c: char) -> bool {
    !c.is_control()
        && !matches!(c, '\u{061c}' | '\u{200b}' | '\u{200e}' | '\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2060}' | '\u{2066}'..='\u{2069}' | '\u{feff}')
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOSTILE: &str = "a\x00b\x1b[31mc\r\x07\x7f\u{85}\u{9b}d\u{61c}\u{200e}\u{200f}\
                           \u{202a}\u{202e}\u{2066}\u{2069}\
                           \u{2028}\u{2029}\u{200b}\u{2060}\u{feff}e\n\tf é";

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
