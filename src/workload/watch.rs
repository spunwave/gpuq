// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 spunwave

//! `[[watch]]`: notice a program (a game) by itself and hold its exclusive class for as long
//! as it runs, the same hold as `gpuq hold --until-release --owner watch:<name>`.
//!
//! `/proc` is read once a second; the GPU is never asked, and watched processes are only
//! looked at, never signalled: a `stop_if` program is stopped, if at all, by the class's
//! `on_hold` command. No pid is kept: each look asks whether anything matches, so
//! launchers that exit early, several processes and reused pids need no care of their own.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::Serialize;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio::time::{sleep, Instant};

use crate::api::{card_text, Holds};
use crate::arbiter::{CardSel, Handle, LeaseRequest, Vram};
use crate::config::{Matcher, Stamp, Watch, Watcher};

/// The owner prefix of the holds taken here.
pub const OWNER_PREFIX: &str = "watch:";

/// A stop command of our own that runs longer is killed.
const STOP_TIMEOUT: Duration = Duration::from_secs(120);
/// The same for `on_event`.
const EVENT_TIMEOUT: Duration = Duration::from_secs(10);

/// Where to look for processes, and whose.
#[derive(Clone, Debug)]
pub struct Source {
    pub proc_root: PathBuf,
    /// Only processes with this real uid count.
    pub uid: u32,
    pub poll: Duration,
    /// As in [`Watcher`].
    pub stop_after: Duration,
    pub stop_every: Duration,
    pub stop_tries: u32,
}

impl Source {
    /// This machine's `/proc` and the daemon's own user.
    #[cfg(unix)]
    pub fn system(cfg: &Watcher) -> Source {
        Source {
            proc_root: "/proc".into(),
            uid: nix::unistd::geteuid().as_raw(),
            poll: cfg.poll,
            stop_after: cfg.stop_after,
            stop_every: cfg.stop_every,
            stop_tries: cfg.stop_tries,
        }
    }

    fn apply(&mut self, cfg: &Watcher) {
        self.poll = cfg.poll;
        self.stop_after = cfg.stop_after;
        self.stop_every = cfg.stop_every;
        self.stop_tries = cfg.stop_tries;
    }
}

/// One rule's state, as `/status` shows it. No pattern, pid or command line: any local
/// process may read this.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Watched {
    pub name: String,
    pub class: String,
    /// The watched program was seen at the last look.
    pub running: bool,
    /// Its hold was ended while it ran; none is taken until it has exited.
    pub released: bool,
    /// The `stop_if` program, if seen: "running", or "not stopped" once given up on.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stop_if: Option<&'static str>,
}

/// What the watcher last saw, for `/status`.
#[derive(Clone, Default)]
pub struct Board(Arc<Mutex<Vec<Watched>>>);

impl Board {
    /// One idle entry per rule, shown until the first look.
    pub fn new(rules: &[Watch]) -> Board {
        let board = Board::default();
        board.keep(rules);
        board
    }

    /// Show `rules`: those that were there as they were, new ones idle.
    fn keep(&self, rules: &[Watch]) {
        let old = self.list();
        let entry = |r: &Watch| {
            let was = old.iter().find(|w| w.name == r.name && w.class == r.class);
            was.cloned().unwrap_or_else(|| Watched {
                name: r.name.clone(),
                class: r.class.clone(),
                running: false,
                released: false,
                stop_if: None,
            })
        };
        self.set(rules.iter().map(entry).collect());
    }

    pub fn list(&self) -> Vec<Watched> {
        self.0.lock().expect("watch board lock").clone()
    }

    fn set(&self, list: Vec<Watched>) {
        *self.0.lock().expect("watch board lock") = list;
    }
}

/// A process that a rule matches, for `check-config --watch`.
#[derive(Clone, Debug, PartialEq)]
pub struct Found {
    pub pid: u32,
    pub exe: String,
    pub cmdline: String,
    pub cgroup: String,
}

/// Every process of `uid` that `what` matches, by pid. None when `proc_root` cannot be read.
pub fn matching(proc_root: &Path, uid: u32, what: &Matcher) -> Option<Vec<Found>> {
    let mut found = Vec::new();
    for (pid, mut p) in processes(proc_root)? {
        if p.matches(what) && p.runs_as(uid) {
            let dir = &p.dir;
            found.push(Found {
                pid,
                exe: p.exe.take().unwrap_or_else(|| exe_name(dir)),
                cmdline: p.cmdline.take().unwrap_or_else(|| cmdline_of(dir)),
                cgroup: p.cgroup.take().unwrap_or_else(|| cgroup_of(dir)),
            });
        }
    }
    found.sort_by_key(|f| f.pid);
    Some(found)
}

/// The processes under `proc_root`, without this one.
fn processes(proc_root: &Path) -> Option<impl Iterator<Item = (u32, Process)>> {
    let own = std::process::id();
    let entries = std::fs::read_dir(proc_root).ok()?.flatten();
    Some(entries.filter_map(move |e| {
        let pid = e.file_name().to_str()?.parse::<u32>().ok()?;
        (pid != own).then(|| (pid, Process::new(e.path())))
    }))
}

/// For every entry of `what`, the pid of one process that matches it, if any. None when
/// `proc_root` cannot be read, which says nothing about what runs.
pub fn scan(proc_root: &Path, uid: u32, what: &[Matcher]) -> Option<Vec<Option<u32>>> {
    let mut found = vec![None; what.len()];
    for (pid, mut p) in processes(proc_root)? {
        for (m, slot) in what.iter().zip(found.iter_mut()) {
            if slot.is_none() && p.matches(m) && p.runs_as(uid) {
                *slot = Some(pid);
            }
        }
        if found.iter().all(Option::is_some) {
            break;
        }
    }
    Some(found)
}

/// One `/proc/PID`, each file read at most once and only if a rule asks.
struct Process {
    dir: PathBuf,
    exe: Option<String>,
    cmdline: Option<String>,
    cgroup: Option<String>,
    paths: Option<[String; 2]>,
}

impl Process {
    fn new(dir: PathBuf) -> Self {
        Process {
            dir,
            exe: None,
            cmdline: None,
            cgroup: None,
            paths: None,
        }
    }

    fn matches(&mut self, rule: &Matcher) -> bool {
        // Cheapest first.
        if !rule.cgroup.is_empty() {
            let dir = &self.dir;
            let cgroup = self.cgroup.get_or_insert_with(|| cgroup_of(dir));
            let hit = cgroup
                .split('/')
                .any(|part| rule.cgroup.iter().any(|pat| glob(pat, part)));
            if !hit {
                return false;
            }
        }
        if !rule.exe.is_empty() {
            let dir = &self.dir;
            let exe = self.exe.get_or_insert_with(|| exe_name(dir));
            if !rule.exe.contains(exe) {
                return false;
            }
        }
        if !rule.cmdline.is_empty() {
            let dir = &self.dir;
            let cmdline = self.cmdline.get_or_insert_with(|| cmdline_of(dir));
            if !rule.cmdline.iter().any(|c| cmdline.contains(c.as_str())) {
                return false;
            }
        }
        if let Some(listed) = &rule.listed {
            let dir = &self.dir;
            let paths = self.paths.get_or_insert_with(|| program_paths(dir));
            if !paths.iter().any(|p| is_listed(listed, p)) {
                return false;
            }
        }
        true
    }

    /// Alive (not a zombie) with the real uid `uid`. Read from `status`, because the owner of
    /// the `/proc/PID` directory is root for processes that cannot be dumped.
    fn runs_as(&self, uid: u32) -> bool {
        let Ok(status) = std::fs::read(self.dir.join("status")) else {
            return false;
        };
        let status = String::from_utf8_lossy(&status);
        let field = |name: &str| {
            status
                .lines()
                .find_map(|l| l.strip_prefix(name))
                .and_then(|v| v.split_whitespace().next())
        };
        field("Uid:").and_then(|v| v.parse().ok()) == Some(uid) && field("State:") != Some("Z")
    }
}

/// The cgroup v2 path.
fn cgroup_of(dir: &Path) -> String {
    let text = std::fs::read(dir.join("cgroup")).unwrap_or_default();
    String::from_utf8_lossy(&text)
        .lines()
        .find_map(|l| l.strip_prefix("0::").map(str::to_owned))
        .unwrap_or_default()
}

fn cmdline_of(dir: &Path) -> String {
    let raw = std::fs::read(dir.join("cmdline")).unwrap_or_default();
    raw.split(|&b| b == 0)
        .filter(|a| !a.is_empty())
        .map(String::from_utf8_lossy)
        .collect::<Vec<_>>()
        .join(" ")
}

/// What the program calls itself (its first argument: under Wine the Windows path, while the
/// executable is Wine's) and its executable, in the form `exe_list` entries have.
fn program_paths(dir: &Path) -> [String; 2] {
    let raw = std::fs::read(dir.join("cmdline")).unwrap_or_default();
    let arg0 = raw.split(|&b| b == 0).next().unwrap_or_default();
    let exe = std::fs::read_link(dir.join("exe")).unwrap_or_default();
    [String::from_utf8_lossy(arg0), exe.to_string_lossy()].map(|p| {
        let p = p.strip_suffix(" (deleted)").unwrap_or(&p);
        p.replace('\\', "/").to_lowercase()
    })
}

/// Whether `path`, or the end of it from any `/` on, is in `listed`.
fn is_listed(listed: &HashSet<String>, path: &str) -> bool {
    listed.contains(path)
        || path
            .match_indices('/')
            .any(|(i, _)| listed.contains(&path[i + 1..]))
}

/// The file name of the executable; empty when the link cannot be read.
fn exe_name(dir: &Path) -> String {
    let Ok(target) = std::fs::read_link(dir.join("exe")) else {
        return String::new();
    };
    let name = target
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    // The program was replaced on disk while it runs (an update).
    name.strip_suffix(" (deleted)")
        .map_or_else(|| name.clone(), str::to_owned)
}

/// Whether `text` matches `pattern`, where `*` stands for any text.
fn glob(pattern: &str, text: &str) -> bool {
    let mut parts = pattern.split('*');
    let first = parts.next().unwrap_or_default();
    let Some(mut rest) = text.strip_prefix(first) else {
        return false;
    };
    let mut last = None;
    for part in parts {
        if let Some(mid) = last.replace(part) {
            match rest.find(mid) {
                Some(i) => rest = &rest[i + mid.len()..],
                None => return false,
            }
        }
    }
    match last {
        Some(end) => rest.ends_with(end),
        None => rest.is_empty(),
    }
}

/// What is remembered about one rule between two looks.
#[derive(Default)]
struct Seen {
    /// The hold was there at the last look.
    held: bool,
    /// The hold went away while the program ran (`gpuq release`, or it was refused): it is
    /// not asked for again until the program has gone.
    dismissed: bool,
    /// When a match was last seen.
    last: Option<Instant>,
}

/// A `stop_if` program that runs beside the watched ones of a class. Kept per class and
/// program name, so that several rules, or several processes of it, count once.
struct Beside {
    class: String,
    name: String,
    stop: Stopping,
}

/// What has been done about a `stop_if` program since it was last seen to start.
#[derive(Default)]
struct Stopping {
    /// When to run `on_hold` next; None while nothing is to be stopped.
    due: Option<Instant>,
    tries: u32,
    command: Option<JoinHandle<()>>,
    gave_up: bool,
}

/// The part of the config the watcher works from. A new one is sent when it is reloaded.
#[derive(Clone, Debug, Default)]
pub struct Setup {
    pub rules: Vec<Watch>,
    pub shared: Watcher,
    /// The config's files as they were when it was read.
    pub stamps: Vec<Stamp>,
}

/// Something the user may want to know, for `[watcher] on_event`.
#[derive(Clone, Debug, PartialEq)]
pub enum Event {
    /// The first program of a class runs: these rules match.
    Running(String),
    /// The last one of its class has gone.
    Closed(String),
    /// A `stop_if` program (its name) that ran beside a watched one has gone.
    Stopped(String),
    /// It is left running.
    NotStopped(String),
    Reloaded(String),
    ReloadFailed(String),
}

impl Event {
    /// The event's name in `GPUQ_EVENT`, a title and a text.
    fn parts(&self) -> (&'static str, String, String) {
        let cut = |s: &str| {
            crate::text::one_line(s)
                .chars()
                .take(300)
                .collect::<String>()
        };
        // Titles start with a fixed word: a name must not be taken for an option.
        let (kind, title, text) = match self {
            Event::Running(n) => (
                "running",
                format!("{n} is running"),
                "Reserving the graphics card for it.".to_owned(),
            ),
            Event::Closed(n) => (
                "closed",
                format!("{n} has closed"),
                "Its reservation of the graphics card has ended.".to_owned(),
            ),
            Event::Stopped(n) => (
                "stopped",
                format!("{n} has stopped"),
                "It made room on the graphics card.".to_owned(),
            ),
            Event::NotStopped(n) => (
                "not-stopped",
                format!("{n} could not be stopped"),
                "It still uses the graphics card. Close it yourself.".to_owned(),
            ),
            Event::Reloaded(t) => ("reloaded", "settings updated".to_owned(), t.clone()),
            Event::ReloadFailed(t) => (
                "reload-failed",
                "settings not updated".to_owned(),
                format!("The old ones stay in use. {t}"),
            ),
        };
        (kind, format!("gpuq: {}", cut(&title)), cut(&text))
    }

    /// Start `argv` for this event; nothing if it is empty. Needs a tokio runtime.
    pub fn send(&self, argv: &[String]) {
        let Some((prog, args)) = argv.split_first() else {
            return;
        };
        let (kind, title, text) = self.parts();
        let mut cmd = tokio::process::Command::new(prog);
        cmd.args(args)
            .args([&title, &text])
            .env("GPUQ_EVENT", kind)
            .stdin(Stdio::null())
            .kill_on_drop(true);
        match cmd.spawn() {
            Ok(mut child) => {
                tokio::spawn(async move {
                    if tokio::time::timeout(EVENT_TIMEOUT, child.wait())
                        .await
                        .is_err()
                    {
                        tracing::warn!("on_event timed out, killed");
                    }
                });
            }
            Err(e) => tracing::warn!("cannot start on_event ({prog}): {e}"),
        }
    }
}

/// End the holds of rules that are no longer there: nobody else would ever do it.
async fn end_orphans(rules: &[Watch], holds: &Holds) {
    for h in holds.list() {
        if h.owner.starts_with(OWNER_PREFIX) && !rules.iter().any(|r| r.owner() == h.owner) {
            tracing::info!("{}: no such [[watch]] entry any more, releasing", h.owner);
            holds.stop(&h.owner).await;
        }
    }
}

/// What to look for: the rules' own programs, then the `stop_if` ones of those that have one.
/// Warns about rules that cannot work.
async fn matchers(rules: &[Watch], arbiter: &Handle) -> Arc<Vec<Matcher>> {
    for rule in rules {
        if let Err(e) = arbiter.check_card(&card_of(rule)) {
            tracing::warn!("{}: {e}; this rule holds nothing", rule.owner());
        }
    }
    let rules = rules.to_vec();
    // Off the runtime: a list can be on a slow disk.
    let read = tokio::task::spawn_blocking(move || {
        for why in rules.iter().filter_map(Watch::list_problem) {
            tracing::warn!("{why}");
        }
        let mut what: Vec<Matcher> = rules.iter().map(Watch::matcher).collect();
        what.extend(rules.iter().filter_map(|r| r.stop_if.clone()));
        what
    });
    Arc::new(read.await.unwrap_or_default())
}

/// The card a rule holds.
fn card_of(rule: &Watch) -> CardSel {
    let named = rule.card.as_deref().map(CardSel::parse);
    named.and_then(Result::ok).unwrap_or(CardSel::Primary)
}

/// Look every `source.poll` and keep the holds in step, until `shutdown` turns true. Holds
/// are left in place on shutdown, so that a restart takes them up again. A new `setup`
/// applies at once; rules that keep their name keep their hold.
pub async fn run(
    mut setup: watch::Receiver<Setup>,
    mut source: Source,
    arbiter: Handle,
    holds: Holds,
    board: Board,
    mut shutdown: watch::Receiver<bool>,
) {
    let Setup {
        mut rules, shared, ..
    } = setup.borrow_and_update().clone();
    let mut on_event = shared.on_event;
    let mut reloads = true;
    end_orphans(&rules, &holds).await;
    let mut what = matchers(&rules, &arbiter).await;
    let mut seen: Vec<Seen> = rules.iter().map(|_| Seen::default()).collect();
    let mut beside: Vec<Beside> = Vec::new();
    loop {
        let changed = tokio::select! {
            _ = shutdown.wait_for(|s| *s) => return,
            new = setup.changed(), if reloads => {
                reloads = new.is_ok();
                true
            }
            _ = sleep(source.poll), if !rules.is_empty() => false,
        };
        if changed {
            let new = setup.borrow_and_update().clone();
            let mut old: Vec<(Watch, Seen)> = rules.into_iter().zip(seen).collect();
            rules = new.rules;
            seen = rules
                .iter()
                .map(|r| {
                    let i = old.iter().position(|(o, _)| o.name == r.name);
                    i.map(|i| old.swap_remove(i).1).unwrap_or_default()
                })
                .collect();
            source.apply(&new.shared);
            on_event = new.shared.on_event;
            end_orphans(&rules, &holds).await;
            what = matchers(&rules, &arbiter).await;
            board.keep(&rules);
            continue;
        }
        // Off the runtime: reading the files of a hung process can block.
        let (what2, root, uid) = (what.clone(), source.proc_root.clone(), source.uid);
        let looked = tokio::task::spawn_blocking(move || scan(&root, uid, &what2)).await;
        let Ok(Some(found)) = looked else {
            continue;
        };
        let active = |seen: &[Seen], class: &str| {
            let mut all = rules.iter().zip(seen);
            all.any(|(r, s)| s.held && r.class == class)
        };
        let before: Vec<bool> = rules.iter().map(|r| active(&seen, &r.class)).collect();
        let (found, mut others) = found.split_at(rules.len());
        let mut list = Vec::with_capacity(rules.len());
        // Class, name and pid of the `stop_if` programs seen, and the rule that saw them.
        let mut others_now: Vec<(usize, String, u32)> = Vec::new();
        let (mut opened, mut closed): (Vec<usize>, Vec<usize>) = Default::default();
        for (i, ((rule, seen), &pid)) in rules.iter().zip(&mut seen).zip(found).enumerate() {
            let had = seen.held;
            // While another program of the class runs, on the same card, the hold stays: its
            // end would run `on_release` between two holds.
            let same = |r: &Watch| r.class == rule.class && r.card == rule.card;
            let shared = rules.iter().zip(found).any(|(r, p)| p.is_some() && same(r));
            let taken = step(rule, seen, pid, shared, &arbiter, &holds).await;
            if taken {
                opened.push(i);
            } else if had && !seen.held && pid.is_none() {
                closed.push(i);
            }
            let other = match (&rule.stop_if, others.split_first()) {
                (Some(_), Some((first, rest))) => {
                    others = rest;
                    *first
                }
                _ => None,
            };
            if let (Some(_), Some(other)) = (pid, other) {
                let name = exe_name(&source.proc_root.join(other.to_string()));
                others_now.push((i, name, other));
            }
            list.push(Watched {
                name: rule.name.clone(),
                class: rule.class.clone(),
                running: pid.is_some(),
                released: seen.dismissed,
                stop_if: other.map(|_| "running"),
            });
        }

        for (i, name, pid) in &others_now {
            let rule = &rules[*i];
            let is = |b: &Beside| b.class == rule.class && b.name == *name;
            if holds.get(&rule.owner()).is_none() {
                continue;
            }
            let at = beside.iter().position(is).unwrap_or_else(|| {
                beside.push(Beside {
                    class: rule.class.clone(),
                    name: name.clone(),
                    stop: Stopping::default(),
                });
                beside.len() - 1
            });
            let stop = &mut beside[at].stop;
            if stop_other(rule, stop, *pid, &source, &arbiter, &holds) {
                Event::NotStopped(name.clone()).send(&on_event);
            }
            if stop.gave_up {
                list[*i].stop_if = Some("not stopped");
            }
        }
        beside.retain(|b| {
            let of = |i: usize| rules[i].class == b.class;
            let there = others_now.iter().any(|(i, n, _)| of(*i) && *n == b.name);
            // Only told while it made room for something.
            let runs = (0..rules.len()).any(|i| of(i) && found[i].is_some());
            if !there && runs {
                Event::Stopped(b.name.clone()).send(&on_event);
            }
            there
        });
        board.set(list);

        // Several rules can match one program; that is told once.
        let mut told = Vec::new();
        for (list, after) in [(opened, true), (closed, false)] {
            for i in list {
                let class = &rules[i].class;
                if before[i] != after && active(&seen, class) == after && !told.contains(&class) {
                    told.push(class);
                    let name = rules[i].name.clone();
                    let event = if after {
                        Event::Running(name)
                    } else {
                        Event::Closed(name)
                    };
                    event.send(&on_event);
                }
            }
        }
    }
}

/// The `stop_if` program `pid` runs beside the hold of `rule`: run the class's `on_hold`, at most
/// `source.stop_tries` times. True when that was in vain and it is given up on now.
fn stop_other(
    rule: &Watch,
    stop: &mut Stopping,
    pid: u32,
    source: &Source,
    arbiter: &Handle,
    holds: &Holds,
) -> bool {
    let owner = rule.owner();
    let Some(hold) = holds.get(&owner) else {
        return false;
    };
    let now = Instant::now();
    let due = *stop.due.get_or_insert(now + source.stop_after);
    if now < due || stop.command.as_ref().is_some_and(|c| !c.is_finished()) {
        return false;
    }
    if stop.tries >= source.stop_tries {
        let told = std::mem::replace(&mut stop.gave_up, true);
        if !told {
            tracing::warn!(
                "{owner}: the stop_if program (pid {pid}) still runs after {} runs of \
                 on_hold; giving up until it or the hold has gone",
                stop.tries
            );
        }
        return !told;
    }
    // Read each time: a reload can change it.
    let argv = arbiter
        .classes()
        .rules(&rule.class)
        .map(|c| c.on_hold.clone())
        .unwrap_or_default();
    let Some((prog, args)) = argv.split_first() else {
        return false;
    };
    stop.tries += 1;
    stop.due = Some(now + source.stop_every);
    tracing::info!("{owner}: the stop_if program (pid {pid}) runs, running on_hold");
    let mut cmd = tokio::process::Command::new(prog);
    cmd.args(args)
        .env("GPUQ_LEASE", hold.lease.unwrap_or_default())
        .env("GPUQ_CLASS", &rule.class)
        .env("GPUQ_NAME", &owner)
        .stdin(Stdio::null())
        .kill_on_drop(true);
    match cmd.spawn() {
        Ok(mut child) => {
            stop.command = Some(tokio::spawn(async move {
                match tokio::time::timeout(STOP_TIMEOUT, child.wait()).await {
                    Ok(Ok(s)) if s.success() => {}
                    Ok(Ok(s)) => tracing::warn!("{owner}: on_hold exited with {s}"),
                    Ok(Err(e)) => tracing::warn!("{owner}: on_hold: {e}"),
                    Err(_) => tracing::warn!("{owner}: on_hold timed out, killed"),
                }
            }));
        }
        Err(e) => tracing::warn!("{owner}: cannot start on_hold ({prog}): {e}"),
    }
    false
}

/// Bring the hold of `rule` in step with whether its program (`pid`) runs; true if a hold
/// was started. `shared`: another program needs the hold, or one like it, too.
async fn step(
    rule: &Watch,
    seen: &mut Seen,
    pid: Option<u32>,
    shared: bool,
    arbiter: &Handle,
    holds: &Holds,
) -> bool {
    let owner = rule.owner();
    let held = holds.get(&owner);
    let now = Instant::now();
    let Some(pid) = pid else {
        if held.is_none() && !seen.held && !seen.dismissed {
            return false;
        }
        // A restored hold has never been seen: its grace starts now.
        if now.duration_since(*seen.last.get_or_insert(now)) < rule.release_after
            || (shared && held.is_some())
        {
            return false;
        }
        if held.is_some() {
            tracing::info!("{owner}: the program is gone, releasing");
            holds.stop(&owner).await;
        }
        *seen = Seen::default();
        return false;
    };
    seen.last = Some(now);
    if seen.dismissed {
        return false;
    }
    match held {
        Some(h) if h.class == rule.class && h.card == card_text(&card_of(rule)) => {
            seen.held = true;
        }
        // The class or card of the entry changed: ask again at the next look.
        Some(_) => {
            holds.stop(&owner).await;
            seen.held = false;
        }
        None if seen.held => {
            tracing::warn!(
                "{owner}: its hold ended while the program (pid {pid}) still runs; not \
                 holding again until it has exited"
            );
            seen.dismissed = true;
            seen.held = false;
        }
        None => {
            seen.held = take(rule, pid, arbiter, holds);
            return seen.held;
        }
    }
    false
}

/// Start the hold of `rule`; true if it is there now.
fn take(rule: &Watch, pid: u32, arbiter: &Handle, holds: &Holds) -> bool {
    let owner = rule.owner();
    // A reload can take `exclusive` away; a shared whole-card hold would wait for the VRAM
    // the program itself is using.
    if !arbiter
        .classes()
        .rules(&rule.class)
        .is_some_and(|c| c.exclusive)
    {
        tracing::debug!(
            "{owner}: class {} is not exclusive, not holding",
            rule.class
        );
        return false;
    }
    // Pinned, not "any card": for a job pinned to a card the arbiter asks its yieldable
    // holders to leave whatever else uses VRAM there, while for an "any" job it first wants
    // the idle baseline below `whole_card_baseline_mib`, which a desktop is rarely under.
    let card = card_of(rule);
    if let Err(e) = arbiter.check_card(&card) {
        tracing::debug!("{owner}: {e}");
        return false;
    }
    tracing::info!("{owner}: pid {pid} matches, holding {}", rule.class);
    let req = LeaseRequest {
        class: rule.class.clone(),
        vram: Vram::WholeCard,
        yieldable: false,
        name: owner.clone(),
        pid: None,
        resume_id: None,
        resume_token: None,
        card,
    };
    holds
        .start(arbiter.clone(), req, None)
        .map_err(|e| tracing::warn!("{owner}: {e}"))
        .is_ok()
}

#[cfg(test)]
mod tests {
    use super::glob;

    #[test]
    fn stars_stand_for_any_text() {
        let scope = "app-flatpak-org.example.Game-*.scope";
        assert!(glob(scope, "app-flatpak-org.example.Game-2501.scope"));
        assert!(!glob(scope, "app-flatpak-org.example.Other-2501.scope"));
        assert!(!glob(scope, "app-flatpak-org.example.Game-2501.service"));
        assert!(glob("a*b*c", "a-b-b-c"));
        assert!(!glob("a*b*c", "a-c"));
        assert!(!glob("ab*b", "ab"));
        assert!(glob("plain", "plain"));
        assert!(!glob("plain", "plainer"));
    }
}
