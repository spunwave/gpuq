// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 spunwave

//! What each process uses of a card, and what `/proc` says about whose it is.

use std::fs;
use std::path::Path;

use crate::Mib;

/// Set by `gpuq run` for its job, and inherited by everything the job starts.
const LEASE_ENV: &[u8] = b"GPUQ_LEASE_ID=";

/// One process with memory on a card.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProcUse {
    pub pid: u32,
    pub vram_mib: Mib,
    /// Its ancestors, nearest first, without init.
    pub parents: Vec<u32>,
    /// `GPUQ_LEASE_ID` in its environment.
    pub lease_id: Option<String>,
    /// Everything that could tie it to a lease was readable. False for a process of another
    /// user (without root), one that overwrote its environment, and one in a container, which
    /// is a child of the container runtime and not of the job that started it.
    pub traceable: bool,
}

/// Describe process `pid`, which uses `vram_mib`. None when it is gone.
pub fn describe(proc_root: &Path, pid: u32, vram_mib: Mib) -> Option<ProcUse> {
    let dir = proc_root.join(pid.to_string());
    let status = fs::read_to_string(dir.join("status")).ok()?;
    let mut traceable = !in_pid_namespace(&status);
    let mut parents = Vec::new();
    let mut next = parent(&status);
    loop {
        match next {
            Some(p) if p <= 1 => break,
            Some(p) if parents.len() < 64 => {
                parents.push(p);
                next = fs::read_to_string(proc_root.join(p.to_string()).join("status"))
                    .ok()
                    .and_then(|s| parent(&s));
            }
            _ => {
                traceable = false;
                break;
            }
        }
    }
    let env = fs::read(dir.join("environ")).unwrap_or_default();
    // A program that sets its title writes over its environment.
    traceable &= env
        .split(|b| *b == 0)
        .next()
        .is_some_and(|v| v.contains(&b'='));
    let lease_id = env
        .split(|b| *b == 0)
        .find_map(|v| v.strip_prefix(LEASE_ENV))
        .map(|v| String::from_utf8_lossy(v).into_owned());
    Some(ProcUse {
        pid,
        vram_mib,
        parents,
        lease_id,
        traceable,
    })
}

fn field<'a>(status: &'a str, name: &str) -> Option<&'a str> {
    status
        .lines()
        .find_map(|l| l.strip_prefix(name)?.strip_prefix(':'))
}

fn parent(status: &str) -> Option<u32> {
    field(status, "PPid")?.trim().parse().ok()
}

/// `NSpid` lists the pid in every nested pid namespace.
fn in_pid_namespace(status: &str) -> bool {
    field(status, "NSpid").is_some_and(|v| v.split_whitespace().count() > 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn proc_entry(root: &Path, pid: u32, ppid: u32, nspid: &str, env: Option<&[u8]>) {
        let d = root.join(pid.to_string());
        fs::create_dir_all(&d).unwrap();
        fs::write(
            d.join("status"),
            format!("Name:\tx\nPPid:\t{ppid}\nNSpid:\t{nspid}\n"),
        )
        .unwrap();
        if let Some(env) = env {
            fs::write(d.join("environ"), env).unwrap();
        }
    }

    #[test]
    fn finds_the_parents_and_the_lease_of_a_process() {
        let d = tempfile::tempdir().unwrap();
        let env: &[u8] = b"PATH=/bin\0GPUQ_LEASE_ID=L1-2\0";
        proc_entry(d.path(), 10, 1, "10", Some(b"A=1\0"));
        proc_entry(d.path(), 20, 10, "20", Some(env));
        proc_entry(d.path(), 30, 20, "30", Some(env));
        let p = describe(d.path(), 30, 700).unwrap();
        assert_eq!((p.pid, p.vram_mib), (30, 700));
        assert_eq!(p.parents, vec![20, 10]);
        assert_eq!(p.lease_id.as_deref(), Some("L1-2"));
        assert!(p.traceable);
        assert_eq!(describe(d.path(), 10, 1).unwrap().lease_id, None);
        assert_eq!(describe(d.path(), 99, 1), None);
    }

    #[test]
    fn a_process_that_cannot_be_tied_to_a_lease_is_not_traceable() {
        let d = tempfile::tempdir().unwrap();
        proc_entry(d.path(), 10, 1, "10", None); // another user's: no environment
        proc_entry(d.path(), 11, 1, "11", Some(b"ray::train\0\0\0")); // overwrote it
        proc_entry(d.path(), 12, 1, "12 7", Some(b"A=1\0")); // in a container
        proc_entry(d.path(), 13, 98, "13", Some(b"A=1\0")); // parent gone meanwhile
        proc_entry(d.path(), 14, 1, "14", Some(b"A=1\0"));
        let ok = |pid| describe(d.path(), pid, 1).unwrap().traceable;
        assert_eq!(
            [10, 11, 12, 13, 14].map(ok),
            [false, false, false, false, true]
        );
    }
}
