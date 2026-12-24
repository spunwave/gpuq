// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 spunwave

//! A pseudo-terminal to run gpuq in.

use std::fs::File;
use std::os::fd::FromRawFd;

use nix::libc;

/// The two ends of a new pseudo-terminal, `cols` wide and 30 high: ours and the program's.
pub fn pty(cols: u16) -> (File, File) {
    let (mut ours, mut theirs) = (0, 0);
    let size = libc::winsize {
        ws_row: 30,
        ws_col: cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: openpty fills in the two descriptors, which nothing else owns.
    unsafe {
        let ok = libc::openpty(
            &mut ours,
            &mut theirs,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &size as *const _ as *mut _,
        );
        assert_eq!(ok, 0, "{}", std::io::Error::last_os_error());
        for fd in [ours, theirs] {
            libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
        }
        (File::from_raw_fd(ours), File::from_raw_fd(theirs))
    }
}
