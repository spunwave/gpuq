// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 spunwave

//! The gpuq flamingo beside the version, and its coral. Scripts read `gpuq --version`, so the
//! bird only shows in a terminal that can draw it.
use std::io::IsTerminal;
use std::os::fd::AsRawFd;

use nix::libc;
use ratatui::style::Color;

/// Two pixels per cell, drawn with half blocks: C coral, B beak, W eye, `.` nothing.
const BIRD: [&str; 24] = [
    "..CCCC.........",
    ".CCCCCC........",
    "CCWCCCCC.......",
    "CCCC.CCC.......",
    "CCC...CC.......",
    "BBB...CC.......",
    "BBB...CC.......",
    ".BB..CCCCCCCCCC",
    "..B.CCCCCCCCCCC",
    "...CCCCCCCCCCC.",
    "..CCCC..CCCCCC.",
    "..CCC....CCCC..",
    "..CC......CC...",
    "..CC......CC...",
    "..CCC....CCC...",
    "...CCC..CCCC...",
    "....CCCCCCCC...",
    ".....CCCC.CC...",
    "..........CC...",
    "..........CC...",
    "..........CC...",
    "..........CC...",
    "..........CC...",
    "........CCCC...",
];
/// Row 4 of the map without colors: a gap sets the beak off.
const GAP: &str = "......CC.......";
const WIDTH: usize = BIRD[0].len();
/// The line of the screen, counted from the head, the text beside the bird starts on.
const TEXT_ROW: usize = 4;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Colors {
    True,
    Indexed,
    None,
}

/// An environment variable that is set and not empty.
fn var(name: &str) -> Option<String> {
    let v = std::env::var_os(name)?.to_string_lossy().into_owned();
    Some(v).filter(|v| !v.is_empty())
}

fn dumb(var: impl Fn(&str) -> Option<String>) -> bool {
    var("TERM").map_or(true, |t| t == "dumb")
}

fn colors(var: impl Fn(&str) -> Option<String>) -> Colors {
    if var("NO_COLOR").is_some() || dumb(&var) {
        Colors::None
    } else if var("COLORTERM").is_some_and(|v| v == "truecolor" || v == "24bit") {
        Colors::True
    } else {
        Colors::Indexed
    }
}

fn utf8(var: impl Fn(&str) -> Option<String>) -> bool {
    ["LC_ALL", "LC_CTYPE", "LANG"]
        .into_iter()
        .find_map(var)
        .is_some_and(|v| {
            let v = v.to_ascii_lowercase();
            v.contains("utf-8") || v.contains("utf8")
        })
}

/// The color of the q in `gpuq top`; the terminal's own without colors.
pub fn coral() -> Color {
    match colors(var) {
        Colors::True => Color::Rgb(0xE5, 0x53, 0x4B),
        Colors::Indexed => Color::Indexed(167),
        Colors::None => Color::Reset,
    }
}

/// The color of a pixel as SGR parameters after 38 or 48; None where nothing is drawn. Without
/// colors the eye is a hole.
fn pixel(p: u8, colors: Colors) -> Option<&'static str> {
    Some(match (p, colors) {
        (b'.', _) | (b'W', Colors::None) => return None,
        (_, Colors::None) => "",
        (b'C', Colors::True) => "2;229;83;75",
        (b'C', _) => "5;167",
        (b'B', Colors::True) => "2;255;180;168",
        (b'B', _) => "5;217",
        (_, Colors::True) => "2;255;255;255",
        _ => "5;231",
    })
}

fn row(top: &str, bottom: &str, colors: Colors) -> String {
    let mut out = String::new();
    let mut last = String::new();
    for (t, b) in top.bytes().zip(bottom.bytes()) {
        let (glyph, sgr) = match (pixel(t, colors), pixel(b, colors)) {
            (None, None) => (' ', String::new()),
            (Some(t), None) => ('▀', format!(";38;{t}")),
            (None, Some(b)) => ('▄', format!(";38;{b}")),
            (Some(t), Some(b)) if t == b => ('█', format!(";38;{t}")),
            (Some(t), Some(b)) => ('▀', format!(";38;{t};48;{b}")),
        };
        if colors != Colors::None && sgr != last {
            out.push_str(&format!("\x1b[0{sgr}m"));
            last = sgr;
        }
        out.push(glyph);
    }
    if !last.is_empty() {
        out.push_str("\x1b[0m");
    }
    out
}

/// The bird with `text` beside it.
fn draw(text: &[&str], colors: Colors) -> String {
    let mut map = BIRD;
    if colors == Colors::None {
        map[4] = GAP;
    }
    let mut out = String::from("\n");
    for (i, r) in map.chunks(2).enumerate() {
        let beside = i.checked_sub(TEXT_ROW).and_then(|i| text.get(i));
        let line = format!("  {}   {}", row(r[0], r[1], colors), beside.unwrap_or(&""));
        out.push_str(line.trim_end());
        out.push('\n');
    }
    out.push('\n');
    out
}

/// The columns of the terminal on stdout; None when it is none, or does not say.
fn columns() -> Option<usize> {
    let stdout = std::io::stdout();
    if !stdout.is_terminal() {
        return None;
    }
    // SAFETY: winsize is plain numbers, and TIOCGWINSZ only writes into it.
    let mut size: libc::winsize = unsafe { std::mem::zeroed() };
    let ok = unsafe { libc::ioctl(stdout.as_raw_fd(), libc::TIOCGWINSZ, &mut size) } == 0;
    (ok && size.ws_col > 0).then_some(size.ws_col.into())
}

/// The bird with `version` beside it, when stdout is a terminal that can show it.
pub fn greeting(version: &str) -> Option<String> {
    let text = [
        version,
        "GPU scheduler for Linux",
        env!("CARGO_PKG_REPOSITORY"),
    ];
    let wide = 2 + WIDTH + 3 + text.iter().map(|t| t.chars().count()).max().unwrap_or(0);
    let fits = columns()? >= wide && utf8(var) && !dumb(var);
    fits.then(|| draw(&text, colors(var)))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An environment with only `vars`.
    fn env<'a>(vars: &'a [(&str, &str)]) -> impl Fn(&str) -> Option<String> + 'a {
        |name| {
            let (_, v) = vars.iter().find(|(n, v)| *n == name && !v.is_empty())?;
            Some((*v).to_owned())
        }
    }

    #[test]
    fn colors_follow_the_environment() {
        let xterm = ("TERM", "xterm-256color");
        let truecolor = ("COLORTERM", "truecolor");
        assert_eq!(colors(env(&[xterm, truecolor])), Colors::True);
        assert_eq!(colors(env(&[xterm])), Colors::Indexed);
        assert_eq!(colors(env(&[xterm, ("NO_COLOR", "")])), Colors::Indexed);
        assert_eq!(
            colors(env(&[xterm, truecolor, ("NO_COLOR", "1")])),
            Colors::None
        );
        assert_eq!(colors(env(&[("TERM", "dumb"), truecolor])), Colors::None);
        assert_eq!(colors(env(&[truecolor])), Colors::None);
    }

    #[test]
    fn the_first_locale_variable_that_is_set_counts() {
        assert!(utf8(env(&[("LANG", "en_US.UTF-8")])));
        assert!(utf8(env(&[("LANG", "C"), ("LC_CTYPE", "C.utf8")])));
        assert!(utf8(env(&[("LANG", "C.UTF-8"), ("LC_ALL", "")])));
        assert!(!utf8(env(&[("LANG", "C.UTF-8"), ("LC_ALL", "C")])));
        assert!(!utf8(env(&[("LANG", "de_DE.ISO-8859-1")])));
        assert!(!utf8(env(&[])));
    }

    #[test]
    fn the_bird_has_the_same_shape_in_every_color() {
        assert!(BIRD.iter().all(|r| r.len() == WIDTH));
        let shape = |s: String| -> String {
            let mut parts = s.split('\x1b');
            let first = parts.next().unwrap().to_owned();
            parts.fold(first, |s, p| s + p.split_once('m').unwrap().1)
        };
        let color = draw(&["gpuq 1"], Colors::True);
        assert!(color.contains("\x1b[0;38;2;229;83;75m"), "{color}");
        let indexed = draw(&["gpuq 1"], Colors::Indexed);
        assert!(indexed.contains("\x1b[0;38;5;167m"), "{indexed}");
        assert!(!indexed.contains("8;2;"), "{indexed}");
        assert_eq!(shape(color), shape(indexed));
        assert!(!draw(&["gpuq 1"], Colors::None).contains('\x1b'));
    }
}
