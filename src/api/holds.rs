// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 spunwave

//! Leases the daemon holds for an owner, with no client connection: `gpuq hold --until-release`
//! (until `gpuq release --owner`) and `gpuq hold -- CMD` (exactly as long as that process
//! lives, watched through a pidfd). They are written to a small state file and taken up again
//! after a gpuq restart. Nothing here times out.
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::watch;

use crate::arbiter::{CardSel, Handle, LeaseRequest, Vram};

/// One hold, as listed in `/status` and the state file.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct HoldInfo {
    pub owner: String,
    pub class: String,
    /// The process the hold lives with; None: until `gpuq release --owner`.
    pub pid: Option<u32>,
    /// The process's start time (/proc/PID/stat field 22), so a reused pid is not taken for it.
    #[serde(default)]
    pub pid_start: Option<u64>,
    /// The command line of `pid`, for `status`.
    #[serde(default)]
    pub cmd: Option<String>,
    /// Unix time the hold was asked for.
    pub since: u64,
    /// The lease once granted.
    pub lease: Option<String>,
    pub vram: String,
    #[serde(default)]
    pub card: Option<String>,
}

struct Entry {
    info: HoldInfo,
    stop: watch::Sender<bool>,
}

#[derive(Clone, Default)]
pub struct Holds {
    inner: Arc<Mutex<BTreeMap<String, Entry>>>,
    file: Option<Arc<PathBuf>>,
}

impl Holds {
    pub fn new(file: Option<PathBuf>) -> Self {
        Holds {
            inner: Arc::default(),
            file: file.map(Arc::new),
        }
    }

    pub fn list(&self) -> Vec<HoldInfo> {
        let map = self.inner.lock().expect("holds lock");
        map.values().map(|e| e.info.clone()).collect()
    }

    pub fn get(&self, owner: &str) -> Option<HoldInfo> {
        let map = self.inner.lock().expect("holds lock");
        map.get(owner).map(|e| e.info.clone())
    }

    /// Start a hold. An owner that already holds the same class gets its hold back (`Ok(false)`);
    /// another class under the same owner is an error.
    pub fn start(
        &self,
        arbiter: Handle,
        req: LeaseRequest,
        pid: Option<u32>,
    ) -> Result<bool, String> {
        let owner = req.name.clone();
        let (stop, stop_rx) = watch::channel(false);
        {
            let mut map = self.inner.lock().expect("holds lock");
            if let Some(e) = map.get(&owner) {
                if e.info.class == req.class && e.info.pid == pid {
                    return Ok(false);
                }
                return Err(format!(
                    "{owner} already holds a {} lease; `gpuq release --owner {owner}` first",
                    e.info.class
                ));
            }
            let info = HoldInfo {
                owner: owner.clone(),
                class: req.class.clone(),
                pid,
                pid_start: pid.and_then(proc_start),
                cmd: pid.and_then(proc_cmd),
                since: unix_now(),
                lease: req.resume_id.clone(),
                vram: match req.vram {
                    Vram::Mib(m) => format!("{m}M"),
                    Vram::WholeCard => "all".into(),
                },
                card: card_text(&req.card),
            };
            map.insert(owner.clone(), Entry { info, stop });
        }
        self.save();
        let holds = self.clone();
        tokio::spawn(async move { holds.run(arbiter, req, pid, stop_rx).await });
        Ok(true)
    }

    async fn run(
        self,
        arbiter: Handle,
        req: LeaseRequest,
        pid: Option<u32>,
        mut stop: watch::Receiver<bool>,
    ) {
        let owner = req.name.clone();
        let gone = async move {
            match pid {
                Some(p) => process_exit(p).await,
                None => std::future::pending().await,
            }
        };
        tokio::pin!(gone);
        let acquire = arbiter.acquire(req);
        let mut stop2 = stop.clone();
        let lease = tokio::select! {
            r = acquire => match r {
                Ok(lease) => Ok(lease),
                Err(e) => {
                    tracing::warn!("hold {owner}: {e}");
                    Err("refused")
                }
            },
            _ = stop.wait_for(|s| *s) => Err("released while queued"),
            _ = &mut gone => Err("its process ended while queued"),
        };
        let why = match lease {
            Ok(lease) => {
                self.set_lease(&owner, lease.id());
                tokio::select! {
                    _ = lease.revoked() => "released by `gpuq release`",
                    _ = stop2.wait_for(|s| *s) => "released",
                    _ = &mut gone => "its process ended",
                }
                // `lease` drops here: the card is given back.
            }
            Err(why) => why,
        };
        tracing::info!("hold {owner} ends: {why}");
        self.inner.lock().expect("holds lock").remove(&owner);
        self.save();
    }

    fn set_lease(&self, owner: &str, id: &str) {
        if let Some(e) = self.inner.lock().expect("holds lock").get_mut(owner) {
            e.info.lease = Some(id.to_owned());
        }
        self.save();
    }

    /// End the owner's hold; true if there was one. Returns once it is gone (at most ~2 s).
    pub async fn stop(&self, owner: &str) -> bool {
        let found = {
            let map = self.inner.lock().expect("holds lock");
            match map.get(owner) {
                Some(e) => {
                    e.stop.send_replace(true);
                    true
                }
                None => false,
            }
        };
        if found {
            for _ in 0..40 {
                if self.get(owner).is_none() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
        found
    }

    fn save(&self) {
        let Some(path) = &self.file else { return };
        let list = self.list();
        let write = || -> std::io::Result<()> {
            if let Some(dir) = path.parent() {
                std::fs::create_dir_all(dir)?;
            }
            let tmp = path.with_extension("tmp");
            std::fs::write(&tmp, serde_json::to_vec_pretty(&list).unwrap_or_default())?;
            std::fs::rename(&tmp, path.as_ref())
        };
        if let Err(e) = write() {
            tracing::warn!("holds: cannot write {}: {e}", path.display());
        }
    }

    /// Take up the holds of the previous run: a granted one is re-adopted, a hold whose
    /// process is gone (or whose pid now names another process) is dropped.
    pub fn restore(&self, arbiter: &Handle) {
        let Some(path) = &self.file else { return };
        let Ok(text) = std::fs::read(path.as_ref()) else {
            return;
        };
        let list: Vec<HoldInfo> = match serde_json::from_slice(&text) {
            Ok(l) => l,
            Err(e) => {
                tracing::warn!("holds: ignoring {}: {e}", path.display());
                return;
            }
        };
        for mut h in list {
            h.owner = crate::text::one_line(&h.owner);
            if let Some(pid) = h.pid {
                if proc_start(pid).is_none() || proc_start(pid) != h.pid_start {
                    tracing::info!("hold {} dropped: its process {pid} is gone", h.owner);
                    continue;
                }
            }
            let vram = crate::config::parse_vram(&h.vram).unwrap_or(Vram::WholeCard);
            let card = h
                .card
                .as_deref()
                .and_then(|c| CardSel::parse(c).ok())
                .unwrap_or_default();
            let req = LeaseRequest {
                class: h.class.clone(),
                vram,
                yieldable: false,
                name: h.owner.clone(),
                pid: h.pid,
                resume_id: h.lease.clone(),
                // A fresh secret for the lease the hold takes up again, registered just below:
                // the holds file shows in status, so it never holds one.
                resume_token: h
                    .lease
                    .as_ref()
                    .map(|_| uuid::Uuid::new_v4().simple().to_string()),
                card,
            };
            tracing::info!("hold {} ({}) taken up again", h.owner, h.class);
            let since = h.since;
            arbiter.seed_resume(&req);
            if self.start(arbiter.clone(), req, h.pid).is_ok() {
                if let Some(e) = self.inner.lock().expect("holds lock").get_mut(&h.owner) {
                    e.info.since = since;
                }
            }
        }
        self.save();
    }

    pub fn status_json(&self) -> Value {
        json!(self.list())
    }
}

pub(crate) fn card_text(c: &CardSel) -> Option<String> {
    match c {
        CardSel::Default => None,
        other => Some(other.to_string()),
    }
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Field 22 of /proc/PID/stat (start time in clock ticks), or None if there is no such process.
pub fn proc_start(pid: u32) -> Option<u64> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // pid (comm) state ppid ...: comm may hold spaces, so count after the last ')'.
    stat.rsplit_once(')')?
        .1
        .split_whitespace()
        .nth(19)?
        .parse()
        .ok()
}

fn proc_cmd(pid: u32) -> Option<String> {
    let raw = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    let s: Vec<String> = raw
        .split(|&b| b == 0)
        .filter(|a| !a.is_empty())
        .map(|a| String::from_utf8_lossy(a).into_owned())
        .collect();
    let s = s.join(" ");
    (!s.is_empty()).then(|| s.chars().take(120).collect())
}

/// Resolves when process `pid` exits (at once if there is none). Uses a pidfd, so the exit is
/// seen immediately and a reused pid is not mistaken for it; falls back to polling /proc.
pub async fn process_exit(pid: u32) {
    #[cfg(target_os = "linux")]
    {
        use nix::libc;
        use std::os::fd::{FromRawFd, OwnedFd};
        // SAFETY: pidfd_open takes a pid and flags and returns a new fd or -1.
        let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid as libc::pid_t, 0) };
        if fd < 0 {
            if std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
                return;
            }
        } else {
            // SAFETY: fd is a new descriptor we own.
            let owned = unsafe { OwnedFd::from_raw_fd(fd as i32) };
            // SAFETY: `owned` is an open pidfd that the AsyncFd owns until it is dropped.
            let afd = unsafe {
                tokio::io::unix::AsyncFd::register_with_interest(
                    owned,
                    tokio::io::Interest::READABLE,
                )
            };
            if let Ok(afd) = afd {
                let _ = afd.readable().await;
                return;
            }
        }
    }
    let start = proc_start(pid);
    while start.is_some() && proc_start(pid) == start {
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}
