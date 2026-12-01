//! The helpers every command prints with.
#![allow(dead_code, reason = "used by the commands that later changes write")]

use std::time::Duration;

use coreslot_core::spec::Untrusted;
use coreslot_core::wire::escape::escape_human;

/// A coarse duration: `12s`, `3m12s`, `1h02m03s`.
pub fn duration_text(d: Duration) -> String {
    let s = d.as_secs();
    match s {
        0..60 => format!("{s}s"),
        60..3600 => format!("{}m{:02}s", s / 60, s % 60),
        _ => format!("{}h{:02}m{:02}s", s / 3600, s % 3600 / 60, s % 60),
    }
}

/// A label for a person: escaped, or `(no label)` when it is empty.
pub fn label_text(l: &Untrusted) -> String {
    match l.as_bytes().is_empty() {
        true => "(no label)".to_owned(),
        false => escape_human(l),
    }
}

/// `one` when n is 1, else `many`.
pub fn plural(n: usize, one: &str, many: &str) -> String {
    match n {
        1 => one.to_owned(),
        _ => many.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations_labels_plurals() {
        let text = |s| duration_text(Duration::from_secs(s));
        let secs = [0, 12, 59, 60, 192, 3599, 3723, 90000].map(text).join(" ");
        assert_eq!(secs, "0s 12s 59s 1m00s 3m12s 59m59s 1h02m03s 25h00m00s");
        assert_eq!(duration_text(Duration::from_millis(1999)), "1s");
        let label = |b: &[u8]| label_text(&Untrusted::new(b.to_vec()));
        assert_eq!(
            (label(b""), label(b"a\x1b[31m\n")),
            ("(no label)".into(), "a\\x1b[31m\\n".into())
        );
        let words = [0, 1, 2].map(|n| plural(n, "entry", "entries"));
        assert_eq!(words, ["entries", "entry", "entries"]);
    }
}
