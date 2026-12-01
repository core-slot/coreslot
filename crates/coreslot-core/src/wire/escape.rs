//! The escaping of text chosen outside coreslot, for a terminal and for a JSON line.

use crate::spec::Untrusted;

/// Text chosen outside coreslot reaches a terminal only through this function. It stops a
/// repository-chosen name (a label, a container name, an image) from acting on the terminal that
/// shows it; its anchor is this escaper, which the name cannot move because the type that carries
/// such text has no other way to be printed.
///
/// A backslash becomes `\\`; newline, carriage return and tab `\n`, `\r`, `\t`; other ASCII
/// controls and bytes that are not UTF-8 `\xNN`; C1 controls, line and paragraph separators and
/// the marks that reorder text `\uNNNN`. Everything else is kept, and distinct texts have distinct
/// escapes.
pub fn escape_human(text: &Untrusted) -> String {
    let mut out = String::new();
    for chunk in text.as_bytes().utf8_chunks() {
        for c in chunk.valid().chars() {
            match c {
                '\\' => out.push_str("\\\\"),
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                '\t' => out.push_str("\\t"),
                c if c.is_ascii_control() => out.push_str(&format!("\\x{:02x}", u32::from(c))),
                c if c.is_control() || line_or_bidi(c) => {
                    out.push_str(&format!("\\u{:04x}", u32::from(c)));
                }
                c => out.push(c),
            }
        }
        for b in chunk.invalid() {
            out.push_str(&format!("\\x{b:02x}"));
        }
    }
    out
}

/// Rewrites, in an encoded JSON line, every character a JSON encoder leaves raw that acts on a
/// terminal or on the line it sits in (DEL, the C1 controls, the line and paragraph separators and
/// the marks that reorder text) as a `\uNNNN` escape. Such a character can only sit inside a JSON
/// string, where the escape stands for the same character, so the line decodes to the same values.
/// A line with nothing to rewrite is left as it is.
pub fn escape_json_line(line: &mut Vec<u8>) {
    let active = |c: char| c == '\u{7f}' || (!c.is_ascii() && (c.is_control() || line_or_bidi(c)));
    let mut out = Vec::with_capacity(line.len());
    for chunk in line.utf8_chunks() {
        for c in chunk.valid().chars() {
            match active(c) {
                true => out.extend_from_slice(format!("\\u{:04x}", u32::from(c)).as_bytes()),
                false => out.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes()),
            }
        }
        out.extend_from_slice(chunk.invalid());
    }
    if out != *line {
        *line = out;
    }
}

/// The line and paragraph separators, and the marks, embeddings, overrides and isolates that
/// reorder text.
fn line_or_bidi(c: char) -> bool {
    let marks = ['\u{2028}', '\u{2029}', '\u{61c}', '\u{200e}', '\u{200f}'];
    marks.contains(&c) || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn human(b: &[u8]) -> String {
        escape_human(&Untrusted::new(b.to_vec()))
    }

    fn terminal_active(c: char) -> bool {
        c.is_control() || line_or_bidi(c)
    }

    #[test]
    fn escape_human_table() {
        let rows: &[(&[u8], &str)] = &[
            (b"", ""),
            (b"plain: ok", "plain: ok"),
            ("caf\u{e9} \u{1f600}".as_bytes(), "caf\u{e9} \u{1f600}"),
            ("zwj \u{200d} kept".as_bytes(), "zwj \u{200d} kept"),
            (b"line1\nline2", r"line1\nline2"),
            (b"a\rb\tc", r"a\rb\tc"),
            (b"back\\slash \\n", r"back\\slash \\n"),
            (b"\x1b[31mred\x1b[0m", r"\x1b[31mred\x1b[0m"),
            (b"\x00\x01\x7f", r"\x00\x01\x7f"),
            ("c1\u{85}\u{9b}".as_bytes(), r"c1\u0085\u009b"),
            ("sep\u{2028}\u{2029}".as_bytes(), r"sep\u2028\u2029"),
            (
                "\u{202e}\u{2066}\u{61c}\u{200f}".as_bytes(),
                r"\u202e\u2066\u061c\u200f",
            ),
            (b"bad\xffbyte\xc3", r"bad\xffbyte\xc3"),
            (b"\xe2\x82 \xed\xa0\x80", r"\xe2\x82 \xed\xa0\x80"),
        ];
        for (input, want) in rows {
            let got = human(input);
            assert_eq!(got, *want, "{input:?}");
            assert!(!got.chars().any(terminal_active), "{got:?}");
        }
        assert_ne!(human(b"a\nb"), human(br"a\nb"));
    }

    #[test]
    fn escape_json_line_table() {
        let mut line = serde_json::to_vec("x\x1b]0;pwn\x07\u{9b}2J\u{202e}y").unwrap();
        escape_json_line(&mut line);
        assert_eq!(line, br#""x\u001b]0;pwn\u0007\u009b2J\u202ey""#);
        let rows = [
            "",
            "plain label: ok",
            "caf\u{e9} \u{65e5}\u{672c} \u{1f600} zwj \u{200d} kept",
            "c1 \u{80}\u{85}\u{9b}\u{9f}",
            "marks \u{61c}\u{200e}\u{200f}",
            "embeddings \u{202a}\u{202b}\u{202c}\u{202d}\u{202e}",
            "isolates \u{2066}\u{2067}\u{2068}\u{2069}",
            "separators \u{2028}\u{2029}",
            "ascii \x00\x07\x1b\x7f \\ \" <tag> &",
        ];
        for s in rows {
            let mut line = serde_json::to_vec(s).unwrap();
            escape_json_line(&mut line);
            let text = String::from_utf8(line.clone()).unwrap();
            assert!(!text.chars().any(terminal_active), "{text:?}");
            assert_eq!(serde_json::from_slice::<String>(&line).unwrap(), s);
        }
        // Bytes that are not UTF-8 are kept; a line with nothing to rewrite is not copied.
        let mut odd = b"{\"a\":\"\xff\x7f\"}".to_vec();
        escape_json_line(&mut odd);
        assert_eq!(odd, b"{\"a\":\"\xff\\u007f\"}");
        let mut plain = "\"caf\u{e9}\"".as_bytes().to_vec();
        let at = plain.as_ptr();
        escape_json_line(&mut plain);
        assert!(plain.as_ptr() == at && plain == "\"caf\u{e9}\"".as_bytes());
    }
}
