// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 spunwave

//! `gpuq --version`: one line for scripts, the bird beside it in a terminal that can show it.

mod support_pty;

use std::fs::File;
use std::io::Read;
use std::process::{Command, Stdio};

use support_pty::pty;

const TERMINAL: [(&str, &str); 3] = [
    ("TERM", "xterm-256color"),
    ("COLORTERM", "truecolor"),
    ("LANG", "C.UTF-8"),
];

fn gpuq(args: &[&str], env: &[(&str, &str)]) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_gpuq"));
    cmd.args(args)
        .env_clear()
        .envs(TERMINAL)
        .envs(env.iter().copied())
        .stdin(Stdio::null());
    cmd
}

/// The one line, as a pipe gets it.
fn line() -> String {
    let out = gpuq(&["--version"], &[]).output().unwrap();
    assert!(out.status.success());
    String::from_utf8(out.stdout).unwrap()
}

/// What gpuq writes to a terminal `cols` wide, with `env` on top of [`TERMINAL`].
fn in_terminal(args: &[&str], cols: u16, env: &[(&str, &str)]) -> String {
    let (mut ours, theirs) = pty(cols);
    let status = gpuq(args, env)
        .stdout(theirs.try_clone().unwrap())
        .stderr(Stdio::null())
        .status()
        .unwrap();
    assert!(status.success());
    drop(theirs);
    // Everything fits the buffer of the terminal. Reading past it fails: nobody has it open.
    let (mut seen, mut buf) = (Vec::new(), [0; 4096]);
    while let Ok(n @ 1..) = ours.read(&mut buf) {
        seen.extend_from_slice(&buf[..n]);
    }
    String::from_utf8(seen).unwrap().replace("\r\n", "\n")
}

#[test]
fn a_pipe_and_a_file_get_one_line() {
    let line = line();
    assert!(line.starts_with(concat!("gpuq ", env!("CARGO_PKG_VERSION"))));
    assert_eq!(line.lines().count(), 1);
    assert!(line.ends_with('\n') && line.is_ascii(), "{line:?}");
    let short = gpuq(&["-V"], &[]).output().unwrap();
    assert_eq!(short.stdout, line.as_bytes());

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("version");
    let file = File::create(&path).unwrap();
    assert!(gpuq(&["--version"], &[])
        .stdout(file)
        .status()
        .unwrap()
        .success());
    assert_eq!(std::fs::read_to_string(path).unwrap(), line);
}

#[test]
fn a_terminal_gets_the_bird() {
    let line = line();
    for args in [&["--version"][..], &["-V"], &["--api", "x:1", "-V"]] {
        let out = in_terminal(args, 80, &[]);
        assert!(out.contains(line.trim_end()), "{out}");
        assert!(out.contains("\x1b[0;38;2;229;83;75m"), "{out}");
        assert_eq!(out.lines().count(), 14, "{out}");
    }
}

#[test]
fn colors_only_where_the_terminal_wants_them() {
    let out = in_terminal(&["-V"], 80, &[("COLORTERM", "")]);
    assert!(out.contains("\x1b[0;38;5;167m"), "{out}");
    assert!(!out.contains("38;2;"), "{out}");
    let out = in_terminal(&["-V"], 80, &[("NO_COLOR", "1")]);
    assert!(out.contains('█') && !out.contains('\x1b'), "{out}");
}

#[test]
fn a_terminal_that_cannot_show_the_bird_gets_one_line() {
    let line = line();
    let wide = 20 + line.trim_end().len().max(32);
    let narrow = wide as u16 - 1;
    assert_eq!(in_terminal(&["-V"], narrow, &[]), line);
    assert_ne!(in_terminal(&["-V"], wide as u16, &[]), line);
    // 0: the terminal does not know its size.
    assert_eq!(in_terminal(&["-V"], 0, &[]), line);
    for env in [
        ("LC_ALL", "C"),
        ("LANG", ""),
        ("TERM", "dumb"),
        ("TERM", ""),
    ] {
        assert_eq!(in_terminal(&["-V"], 80, &[env]), line, "{env:?}");
    }
}
