// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 spunwave

//! What the commands print on stdout. `println!` panics when the output cannot be written, for
//! example in `gpuq setup | head -1`; here a reader that went away is no error, and the command
//! finishes what it does.
use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};

static FAILED: AtomicBool = AtomicBool::new(false);

macro_rules! outln {
    ($($arg:tt)*) => { $crate::cli::out::print(&format!("{}\n", format_args!($($arg)*))) };
}

macro_rules! out {
    ($($arg:tt)*) => { $crate::cli::out::print(&format!($($arg)*)) };
}

/// Write `text` to stdout, without anything a terminal acts on.
pub fn print(text: &str) {
    let mut stdout = std::io::stdout().lock();
    let done = stdout
        .write_all(crate::text::lines(text).as_bytes())
        .and_then(|()| stdout.flush());
    let Err(e) = done else { return };
    if e.kind() != std::io::ErrorKind::BrokenPipe && !FAILED.swap(true, Ordering::Relaxed) {
        super::say(&format!("cannot write the output: {e}"));
    }
}

/// Whether output was lost for another reason than a closed pipe, such as a full disk.
pub fn failed() -> bool {
    FAILED.load(Ordering::Relaxed)
}
