// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 spunwave

//! `[[watch]]`: programs that get an exclusive hold by themselves, see `workload::watch`.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde::Deserialize;
use toml::{Table, Value};

use super::{secs, Config};
use crate::arbiter::CardSel;

/// `[watcher]`: what all `[[watch]]` rules share.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Watcher {
    /// A folder of `*.toml` files with more `[[watch]]` tables, relative to the config file.
    pub rules_dir: Option<PathBuf>,
    /// How often `/proc` is read.
    #[serde(rename = "poll_s", deserialize_with = "secs::deserialize")]
    pub poll: Duration,
    /// How long a `stop_if` program must have run beside the hold before `on_hold` is run, so
    /// that the usual stop (a yield, `on_hold` at the grant) has had time to work.
    #[serde(rename = "stop_after_s", deserialize_with = "secs::deserialize")]
    pub stop_after: Duration,
    /// The shortest time between two such runs.
    #[serde(rename = "stop_every_s", deserialize_with = "secs::deserialize")]
    pub stop_every: Duration,
    /// Runs after which a program that is still there is left alone.
    pub stop_tries: u32,
    /// Reload the config by itself when it, a rule file or an `exe_list` changes.
    pub auto_reload: bool,
    /// A command started for each [`Event`](crate::workload::watch::Event), with a title and
    /// a text as two more arguments, as `notify-send` takes them. Not waited for.
    pub on_event: Vec<String>,
    /// Per class, what its rules use for the keys they do not set.
    pub defaults: BTreeMap<String, WatchDefaults>,
    /// The rule files that were read.
    #[serde(skip)]
    pub files: Vec<PathBuf>,
}

impl Default for Watcher {
    fn default() -> Self {
        Watcher {
            rules_dir: None,
            poll: Duration::from_secs(1),
            stop_after: Duration::from_secs(10),
            stop_every: Duration::from_secs(30),
            stop_tries: 3,
            auto_reload: false,
            on_event: Vec::new(),
            defaults: BTreeMap::new(),
            files: Vec::new(),
        }
    }
}

impl Watcher {
    pub fn problems(&self) -> Vec<String> {
        let mut p = Vec::new();
        if !(Duration::from_millis(100)..=Duration::from_secs(60)).contains(&self.poll) {
            p.push("watcher.poll_s must be between 0.1 and 60".to_owned());
        }
        if self.stop_every < Duration::from_secs(1) {
            p.push("watcher.stop_every_s must be at least 1".to_owned());
        }
        p
    }
}

/// `[watcher.defaults.<class>]`. Merged into the rules before they are parsed; this type
/// checks the keys and their values.
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct WatchDefaults {
    pub stop_if: Option<Matcher>,
    #[serde(rename = "release_after_s", deserialize_with = "secs::option")]
    pub release_after: Option<Duration>,
    pub card: Option<String>,
}

/// Before the config is parsed: add the rules of `watcher.rules_dir`, fill in the defaults of
/// their class, and replace a leading `~/`. `base` is the folder of the config file. Returns the
/// rule files.
pub(super) fn prepare(table: &mut Table, base: Option<&Path>) -> Result<Vec<PathBuf>, String> {
    let mut files = Vec::new();
    let mut rules = match table.remove("watch") {
        None => Vec::new(),
        Some(Value::Array(a)) => a,
        Some(_) => return Err("watch: write each rule as a [[watch]] table".into()),
    };
    for r in &mut rules {
        locate_list(r, base)?;
    }
    let watcher = table.get("watcher").and_then(Value::as_table);
    if let Some(dir) = watcher.and_then(|w| w.get("rules_dir")?.as_str()) {
        let (found, read) = read_rules(&resolve(dir, base)?)?;
        rules.extend(found);
        files = read;
    }
    if let Some(defaults) = watcher.and_then(|w| w.get("defaults")?.as_table()) {
        for r in rules.iter_mut().filter_map(Value::as_table_mut) {
            let class = r.get("class").and_then(Value::as_str);
            let Some(d) = class.and_then(|c| defaults.get(c)?.as_table()) else {
                continue;
            };
            for (k, v) in d {
                r.entry(k.clone()).or_insert_with(|| v.clone());
            }
        }
    }
    if !rules.is_empty() {
        table.insert("watch".into(), Value::Array(rules));
    }
    if let Some(w) = table.get_mut("watcher") {
        home_programs(w, &["on_event"]);
    }
    // The program of a class's or a service's commands.
    let classes = table.get_mut("class").and_then(Value::as_table_mut);
    for (_, class) in classes.into_iter().flat_map(|c| c.iter_mut()) {
        home_programs(class, &["on_hold", "on_release"]);
    }
    let services = table.get_mut("service").and_then(Value::as_array_mut);
    for control in services
        .into_iter()
        .flatten()
        .filter_map(|s| s.get_mut("control"))
    {
        home_programs(control, &["start", "stop", "status"]);
    }
    Ok(files)
}

/// Replace a leading `~/` in the program of these commands. Their arguments are passed on as
/// they are written.
fn home_programs(table: &mut Value, keys: &[&str]) {
    for key in keys {
        let argv = table.get_mut(*key).and_then(Value::as_array_mut);
        if let Some(Value::String(prog)) = argv.and_then(|a| a.first_mut()) {
            // Without HOME it stays as it is written, as before.
            *prog = home(prog).unwrap_or_else(|_| prog.clone());
        }
    }
}

/// A file and what tells whether it changed: None while it cannot be read.
pub type Stamp = (PathBuf, Option<(std::time::SystemTime, u64, u64)>);

/// The files `cfg`, loaded from `config`, was made of, and their present state.
pub fn stamps(config: &Path, cfg: &Config) -> Vec<Stamp> {
    let mut files = vec![config.to_owned()];
    let dir = cfg.watcher.rules_dir.as_deref().and_then(Path::to_str);
    if let Some(dir) = dir.and_then(|d| resolve(d, config.parent()).ok()) {
        files.extend(rule_files(&dir).unwrap_or_default());
        files.push(dir);
    }
    files.extend(cfg.watch.iter().filter_map(|w| w.exe_list.clone()));
    files.sort();
    files.dedup();
    let state = |p: &PathBuf| {
        let m = std::fs::metadata(p).ok()?;
        // A folder only stands for the names in it, which are listed.
        let size = if m.is_dir() { 0 } else { m.len() };
        let changed = if m.is_dir() {
            std::time::UNIX_EPOCH
        } else {
            m.modified().ok()?
        };
        Some((changed, size, inode(&m)))
    };
    files.into_iter().map(|p| (p.clone(), state(&p))).collect()
}

#[cfg(unix)]
fn inode(m: &std::fs::Metadata) -> u64 {
    std::os::unix::fs::MetadataExt::ino(m)
}

#[cfg(not(unix))]
fn inode(_: &std::fs::Metadata) -> u64 {
    0
}

/// The files of `new`, just loaded, as they were when it was read. `before` was taken before
/// that. A file that changed since then, or a rule file that was not read, shows as a difference
/// from the next [`stamps`].
pub fn loaded_stamps(config: &Path, before: &[Stamp], new: &Config) -> Vec<Stamp> {
    let mut now = stamps(config, new);
    let lists: Vec<&PathBuf> = new
        .watch
        .iter()
        .filter_map(|w| w.exe_list.as_ref())
        .collect();
    now.retain(|(p, _)| {
        !p.extension().is_some_and(|e| e == "toml")
            || p == config
            || new.watcher.files.contains(p)
            || lists.contains(&p)
    });
    for s in &mut now {
        if let Some(b) = before.iter().find(|b| b.0 == s.0) {
            *s = b.clone();
        }
    }
    now
}

/// The rule files in `dir`, in the order of their names.
fn rule_files(dir: &Path) -> std::io::Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let path = entry?.path();
        let hidden = path
            .file_name()
            .is_some_and(|n| n.to_string_lossy().starts_with('.'));
        if !hidden && path.extension().is_some_and(|e| e == "toml") {
            files.push(path);
        }
    }
    files.sort();
    Ok(files)
}

/// The `[[watch]]` tables of every `*.toml` file in `dir`, in the order of the file names.
/// Nothing else may be in them, so a file from someone else cannot bring a command along.
fn read_rules(dir: &Path) -> Result<(Vec<Value>, Vec<PathBuf>), String> {
    let at = |p: &Path, e: &dyn std::fmt::Display| format!("{}: {e}", p.display());
    let mut rules = Vec::new();
    let files = rule_files(dir).map_err(|e| at(dir, &e))?;
    for path in &files {
        let text = std::fs::read_to_string(path).map_err(|e| at(path, &e))?;
        let mut file: Table = text.parse().map_err(|e| at(path, &e))?;
        let found = file.remove("watch");
        if let Some(key) = file.keys().next() {
            let why = format!("only [[watch]] tables may be here, found {key:?}");
            return Err(at(path, &why));
        }
        let Some(Value::Array(found)) = found else {
            return Err(at(path, &"no [[watch]] table"));
        };
        for mut rule in found {
            locate_list(&mut rule, path.parent()).map_err(|e| at(path, &e))?;
            // Checked here too, to name the file.
            Watch::deserialize(rule.clone()).map_err(|e| at(path, &e))?;
            rules.push(rule);
        }
    }
    Ok((rules, files))
}

/// Make a rule's `exe_list` a full path.
fn locate_list(rule: &mut Value, base: Option<&Path>) -> Result<(), String> {
    if let Some(Value::String(list)) = rule.get_mut("exe_list") {
        *list = resolve(list, base)?.to_string_lossy().into_owned();
    }
    Ok(())
}

fn resolve(path: &str, base: Option<&Path>) -> Result<PathBuf, String> {
    let path = PathBuf::from(home(path)?);
    Ok(base.map_or(path.clone(), |b| b.join(&path)))
}

/// `path` with a leading `~/` replaced by the home folder.
fn home(path: &str) -> Result<String, String> {
    let Some(rest) = path.strip_prefix("~/") else {
        return Ok(path.to_owned());
    };
    match std::env::var("HOME") {
        Ok(h) if !h.is_empty() => Ok(format!("{}/{rest}", h.trim_end_matches('/'))),
        _ => Err(format!("{path}: HOME is not set, write the full path")),
    }
}

/// One `[[watch]]` table. The lists that are given must all match (and at least one must be
/// given); within a list any entry will do.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Watch {
    /// The hold's owner is `watch:<name>`.
    pub name: String,
    /// The class to hold; must be `exclusive`.
    pub class: String,
    /// File names of the executable (`/proc/PID/exe`), compared exactly.
    pub exe: Vec<String>,
    /// Pieces of the command line (arguments joined by spaces).
    pub cmdline: Vec<String>,
    /// Names of one level of the cgroup path, such as a systemd scope; `*` stands for any text.
    pub cgroup: Vec<String>,
    /// A file that lists programs, such as a downloaded list of games: see [`load_list`].
    pub exe_list: Option<PathBuf>,
    /// A program that should not run beside the watched one, such as a model server started
    /// by hand. While it runs and the hold is there or queued, the class's `on_hold` is run.
    pub stop_if: Option<Matcher>,
    /// How long nothing must have matched before the hold is released.
    #[serde(rename = "release_after_s", deserialize_with = "secs::deserialize")]
    pub release_after: Duration,
    /// The card to hold, as in `gpuq hold --card`; default the primary card.
    pub card: Option<String>,
}

impl Default for Watch {
    fn default() -> Self {
        Watch {
            name: String::new(),
            class: String::new(),
            exe: Vec::new(),
            cmdline: Vec::new(),
            cgroup: Vec::new(),
            exe_list: None,
            stop_if: None,
            release_after: Duration::from_secs(5),
            card: None,
        }
    }
}

/// What a process is recognised by, with the same meaning as the keys of [`Watch`].
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Matcher {
    pub exe: Vec<String>,
    pub cmdline: Vec<String>,
    pub cgroup: Vec<String>,
    /// The entries of `exe_list`, read when the matcher is made.
    #[serde(skip)]
    pub listed: Option<Arc<HashSet<String>>>,
}

/// The largest `exe_list` that is read.
const MAX_LIST: u64 = 16 << 20;

/// Read a list of programs: one a line, a file name (`mygame.exe`) or the end of a path
/// (`other game/othergame.exe`), in any case. Empty lines and lines that start with `#` are skipped.
pub fn load_list(path: &Path) -> std::io::Result<HashSet<String>> {
    use std::io::{Error, Read};
    // A pipe or a device could block or never end.
    if !std::fs::metadata(path)?.is_file() {
        return Err(Error::other("not a regular file"));
    }
    let mut text = Vec::new();
    let file = std::fs::File::open(path)?;
    file.take(MAX_LIST + 1).read_to_end(&mut text)?;
    if text.len() as u64 > MAX_LIST {
        return Err(Error::other("larger than 16 MiB"));
    }
    Ok(String::from_utf8_lossy(&text)
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .map(|l| l.replace('\\', "/").to_lowercase())
        .collect())
}

impl Matcher {
    fn is_empty(&self) -> bool {
        self.exe.is_empty() && self.cmdline.is_empty() && self.cgroup.is_empty()
    }

    fn problems(&self, at: &str) -> Vec<String> {
        let mut p = Vec::new();
        let lists = [&self.exe, &self.cmdline, &self.cgroup];
        if lists.iter().all(|l| l.is_empty()) && self.listed.is_none() {
            p.push(format!(
                "{at}: needs exe, cmdline, cgroup or exe_list to match on"
            ));
        }
        // An empty piece would match every process, and so would a cgroup pattern of stars.
        if self.exe.iter().chain(&self.cmdline).any(String::is_empty)
            || self.cgroup.iter().any(|g| g.chars().all(|c| c == '*'))
        {
            p.push(format!("{at}: empty or match-all entry"));
        }
        p
    }

    fn summary(&self) -> String {
        let mut on = Vec::new();
        for (what, list) in [
            ("exe", &self.exe),
            ("cmdline", &self.cmdline),
            ("cgroup", &self.cgroup),
        ] {
            if !list.is_empty() {
                on.push(format!("{what} {}", list.join(" or ")));
            }
        }
        if let Some(l) = &self.listed {
            on.push(format!("one of {} listed programs", l.len()));
        }
        on.join(" and ")
    }
}

impl Watch {
    /// What the watched program is recognised by, without `exe_list`.
    fn given(&self) -> Matcher {
        Matcher {
            exe: self.exe.clone(),
            cmdline: self.cmdline.clone(),
            cgroup: self.cgroup.clone(),
            listed: None,
        }
    }

    /// What the watched program is recognised by. Reads `exe_list`.
    pub fn matcher(&self) -> Matcher {
        Matcher {
            // A list that cannot be read matches nothing; `list_problem` says so.
            listed: self
                .exe_list
                .as_ref()
                .map(|p| Arc::new(load_list(p).unwrap_or_default())),
            ..self.given()
        }
    }

    /// Why `exe_list` finds nothing, if so. Not a config error: a missing list must not keep
    /// the daemon, and its other rules, from starting.
    pub fn list_problem(&self) -> Option<String> {
        let path = self.exe_list.as_ref()?;
        let why = match load_list(path) {
            Ok(l) if l.is_empty() => "it is empty".to_owned(),
            Ok(_) => return None,
            Err(e) => e.to_string(),
        };
        Some(format!(
            "watch {}: exe_list {} matches nothing: {why}",
            self.name,
            path.display()
        ))
    }

    /// The owner name of the hold this entry takes.
    pub fn owner(&self) -> String {
        format!("watch:{}", self.name)
    }

    /// Problems of this entry on its own, each prefixed with `at`.
    pub fn problems(&self, at: &str) -> Vec<String> {
        let mut p = Vec::new();
        let plain = |c: char| c.is_ascii_alphanumeric() || "-_.".contains(c);
        if self.name.is_empty() || !self.name.chars().all(plain) {
            p.push(format!(
                "{at}: name is required (letters, digits, '-', '_', '.')"
            ));
        }
        // The list itself is not read here: see `list_problem`.
        if self.exe_list.is_none() || !self.given().is_empty() {
            p.extend(self.given().problems(at));
        }
        if let Some(stop_if) = &self.stop_if {
            p.extend(stop_if.problems(&format!("{at}: stop_if")));
        }
        if let Some(Err(e)) = self.card.as_deref().map(CardSel::parse) {
            p.push(format!("{at}: card: {e}"));
        }
        p
    }

    pub fn summary(&self) -> String {
        let mut text = format!(
            "{}: holds {} while {} runs",
            self.name,
            self.class,
            self.matcher().summary()
        );
        if let Some(stop_if) = &self.stop_if {
            text.push_str(&format!("; runs on_hold if {} runs too", stop_if.summary()));
        }
        text
    }
}
