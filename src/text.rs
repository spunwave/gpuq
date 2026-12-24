// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 spunwave

//! Text that others chose (job names, process names, errors), made safe for a terminal or a log.
use serde_json::Value;

/// Control characters, and the marks that reorder text (a name could pose as another).
pub fn unsafe_char(c: char) -> bool {
    c.is_control()
        || matches!(c, '\u{61c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

fn cleaned(s: &str, keep_lines: bool) -> String {
    s.chars()
        .filter_map(|c| match c {
            '\n' if keep_lines => Some(c),
            '\n' | '\r' | '\t' => Some(' '),
            c if c.is_control() => Some('\u{fffd}'),
            c if unsafe_char(c) => None,
            c => Some(c),
        })
        .collect()
}

/// `s` on one line, with nothing in it that a terminal acts on.
pub fn one_line(s: &str) -> String {
    cleaned(s, false)
}

/// The same for text whose line breaks are ours.
pub fn lines(s: &str) -> String {
    cleaned(s, true)
}

/// Every string in `v` as [`one_line`].
pub fn clean(v: &Value) -> Value {
    match v {
        Value::String(s) => Value::String(one_line(s)),
        Value::Array(a) => a.iter().map(clean).collect(),
        Value::Object(o) => o.iter().map(|(k, v)| (one_line(k), clean(v))).collect(),
        v => v.clone(),
    }
}

/// `v` as JSON in which every unsafe character is a `\u` escape: the same data, safe to look at.
pub fn json(v: &Value) -> String {
    let text = serde_json::to_string_pretty(v).unwrap_or_default();
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if c != '\n' && unsafe_char(c) {
            out.push_str(&format!("\\u{:04x}", c as u32));
        } else {
            out.push(c);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const NASTY: &str = "a\x1b]0;owned\x07\u{9b}31m\u{202e}b\r\nlease  L1\tz";

    #[test]
    fn nothing_a_terminal_acts_on_is_left() {
        let one = one_line(NASTY);
        assert!(!one.chars().any(unsafe_char), "{one:?}");
        assert!(one.contains("b  lease  L1 z"), "{one:?}");
        assert_eq!(lines("a\nb\x1b[2J"), "a\nb\u{fffd}[2J");
        assert_eq!(
            one_line("génération №1 日本語 🎬"),
            "génération №1 日本語 🎬"
        );
        let v = clean(&json!({"n": [NASTY, 3], "k\x1b": null}));
        assert_eq!(v, json!({"n": [one, 3], "k\u{fffd}": null}));
    }

    #[test]
    fn json_keeps_the_data() {
        let v = json!({"name": NASTY, "ok": "é"});
        let text = super::json(&v);
        assert!(!text.chars().any(|c| c != '\n' && unsafe_char(c)), "{text}");
        assert_eq!(serde_json::from_str::<Value>(&text).unwrap(), v);
    }
}
