// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 spunwave

//! `gpuq top` on a real pseudo-terminal: it ends when told to or when the terminal is gone.

mod support_pty;

use std::fs::File;
use std::io::Read;
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, ExitStatus};
use std::time::{Duration, Instant};

use nix::libc;
use nix::sys::signal::{kill, Signal};
use nix::unistd::Pid;
use support_pty::pty;

/// `gpuq top` with `tty` as its terminal, in a session of its own when `session`. No gpuq
/// listens on the address.
fn top(tty: &File, session: bool) -> Child {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_gpuq"));
    cmd.args(["--api", "127.0.0.1:1", "top"])
        .stdin(tty.try_clone().unwrap())
        .stdout(tty.try_clone().unwrap())
        .stderr(tty.try_clone().unwrap());
    // SAFETY: only async-signal-safe calls between fork and exec.
    unsafe {
        cmd.pre_exec(move || {
            libc::setsid();
            if session {
                libc::ioctl(0, libc::TIOCSCTTY as _, 0);
            }
            Ok(())
        });
    }
    cmd.spawn().unwrap()
}

fn read_until(ours: &mut File, what: &str) {
    let (mut seen, mut buf) = (Vec::new(), [0; 4096]);
    let start = Instant::now();
    while !String::from_utf8_lossy(&seen).contains(what) {
        let mut ready = libc::pollfd {
            fd: ours.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one valid pollfd, on a descriptor we own.
        let n = unsafe { libc::poll(&mut ready, 1, 10_000) };
        let late = start.elapsed() > Duration::from_secs(10);
        assert!(
            n == 1 && !late,
            "no {what:?} in {:?}",
            String::from_utf8_lossy(&seen)
        );
        let n = ours.read(&mut buf).unwrap();
        seen.extend_from_slice(&buf[..n]);
    }
}

fn ended(child: &mut Child) -> ExitStatus {
    let start = Instant::now();
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return status;
        }
        if start.elapsed() > Duration::from_secs(10) {
            child.kill().unwrap();
            child.wait().unwrap();
            panic!("gpuq top is still running");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn modes(tty: &File) -> libc::tcflag_t {
    // SAFETY: tcgetattr only writes into the struct we pass.
    unsafe {
        let mut t: libc::termios = std::mem::zeroed();
        assert_eq!(libc::tcgetattr(tty.as_raw_fd(), &mut t), 0);
        t.c_lflag & (libc::ICANON | libc::ECHO | libc::ISIG)
    }
}

#[test]
fn signals_end_it_and_give_the_terminal_back() {
    for sig in [
        Signal::SIGINT,
        Signal::SIGTERM,
        Signal::SIGHUP,
        Signal::SIGQUIT,
    ] {
        let (mut ours, theirs) = pty(100);
        let before = modes(&theirs);
        let mut child = top(&theirs, true);
        read_until(&mut ours, "Retrying");
        assert_ne!(modes(&theirs), before, "raw mode is on");
        kill(Pid::from_raw(child.id() as i32), sig).unwrap();
        read_until(&mut ours, "\x1b[?1049l");
        assert!(ended(&mut child).success(), "{sig}");
        assert_eq!(modes(&theirs), before, "{sig}");
    }
}

/// Closing the terminal ends it, with the SIGHUP that brings and without one.
#[test]
fn a_closed_terminal_ends_it() {
    for session in [true, false] {
        let (mut ours, theirs) = pty(100);
        let mut child = top(&theirs, session);
        read_until(&mut ours, "Retrying");
        drop((ours, theirs));
        ended(&mut child);
    }
}
