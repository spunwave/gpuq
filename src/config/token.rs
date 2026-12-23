// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 spunwave

//! The API token. The daemon and its clients look for it in the same order:
//!
//! 1. `GPUQ_TOKEN` in the environment;
//! 2. `[api] token_file`: a file holding the token, which the daemon creates (mode `0640`)
//!    when it is missing, so users in its group can read it;
//! 3. `[api] token` in the config;
//! 4. the state file `$XDG_STATE_HOME/gpuq/api-token` (else `~/.local/state/gpuq/api-token`),
//!    mode `0600`: the daemon generates a token there once and keeps it across restarts.
//!    Only clients of the same user can read it.

use std::fmt;
use std::io;
use std::path::{Path, PathBuf};

use super::Api;

/// The environment variable that overrides every other source.
pub const ENV: &str = "GPUQ_TOKEN";

/// Printable ASCII, no spaces: what fits in an `Authorization: Bearer` header.
pub fn valid(t: &str) -> bool {
    !t.is_empty() && t.bytes().all(|b| b.is_ascii_graphic())
}

/// `GPUQ_TOKEN`, when set to a usable value.
pub fn from_env() -> Option<String> {
    let t = std::env::var(ENV).ok()?;
    let t = t.trim();
    valid(t).then(|| t.to_owned())
}

/// The state file a daemon without a configured token keeps its generated token in.
pub fn state_path() -> Option<PathBuf> {
    Some(super::state_dir()?.join("gpuq/api-token"))
}

/// Where a token came from, for logs and error messages. Never holds the token itself.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Source {
    Env,
    /// `[api] token_file`.
    File(PathBuf),
    /// `[api] token`.
    Config,
    /// The per-user state file.
    State(PathBuf),
}

impl fmt::Display for Source {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Source::Env => write!(f, "{ENV}"),
            Source::File(p) => write!(f, "[api] token_file {}", p.display()),
            Source::Config => write!(f, "[api] token"),
            Source::State(p) => write!(f, "{}", p.display()),
        }
    }
}

/// A token file's content: `None` when the file is missing or holds no usable token.
pub fn read_file(path: &Path) -> io::Result<Option<String>> {
    match std::fs::read_to_string(path) {
        Ok(text) => {
            let t = text.trim();
            Ok(valid(t).then(|| t.to_owned()))
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// What a client found: the token to send, and the files it could not read (for the hint
/// when the daemon answers 401).
#[derive(Debug, Default)]
pub struct Found {
    pub token: Option<(String, Source)>,
    pub unreadable: Vec<(PathBuf, String)>,
}

impl Found {
    /// One line on where the token came from, or why there is none, for a 401.
    pub fn hint(&self) -> String {
        let unreadable: Vec<String> = self
            .unreadable
            .iter()
            .map(|(p, e)| format!("cannot read {}: {e}", p.display()))
            .collect();
        #[cfg(unix)]
        if let Some(next) = self.unreadable.iter().find_map(|(p, _)| group_hint(p)) {
            return format!("{}. {next}", unreadable.join("; "));
        }
        let mut text = match &self.token {
            Some((_, src)) => format!("the API token from {src} was refused"),
            None => format!(
                "no API token found; set {ENV}, or [api] token_file in the config to a file you \
                 can read"
            ),
        };
        for u in unreadable {
            text.push_str(&format!("; {u}"));
        }
        text
    }
}

/// How this user gets to read a token file that its group can read.
#[cfg(unix)]
fn group_hint(path: &Path) -> Option<String> {
    use nix::unistd::{Gid, Group, Uid, User};
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() || meta.mode() & 0o040 == 0 {
        return None;
    }
    let group = Group::from_gid(Gid::from_raw(meta.gid())).ok()??;
    let user = User::from_uid(Uid::effective()).ok()??.name;
    let name = &group.name;
    Some(if group.mem.contains(&user) {
        format!(
            "You are in the {name} group, but not yet in this session: log out and in again, \
             or run `newgrp {name}`"
        )
    } else {
        format!("Run `sudo usermod -aG {name} {user}`, then log out and in again")
    })
}

/// The token a client sends, from `api` (the config it found, if any) and the environment.
pub fn for_client(api: Option<&Api>) -> Found {
    let mut found = Found::default();
    if let Some(t) = from_env() {
        found.token = Some((t, Source::Env));
        return found;
    }
    if let Some(api) = api {
        if let Some(p) = &api.token_file {
            match read_file(p) {
                Ok(Some(t)) => {
                    found.token = Some((t, Source::File(p.clone())));
                    return found;
                }
                Ok(None) => {}
                Err(e) => found.unreadable.push((p.clone(), e.to_string())),
            }
        }
        if let Some(t) = api.token.as_deref().map(str::trim).filter(|t| valid(t)) {
            found.token = Some((t.to_owned(), Source::Config));
            return found;
        }
    }
    if let Some(p) = state_path() {
        if let Ok(Some(t)) = read_file(&p) {
            found.token = Some((t, Source::State(p)));
        }
    }
    found
}

/// The daemon's token, in the same order as [`for_client`]. When neither `GPUQ_TOKEN` nor
/// `[api] token` is set it reads the token file (`token_file`, else the state file), and
/// generates and writes one when that file is missing. Errors when there is nowhere to keep
/// a generated token: clients could never learn it.
pub fn for_daemon(api: &Api) -> Result<(String, Source), String> {
    if let Some(t) = from_env() {
        return Ok((t, Source::Env));
    }
    if let Some(p) = &api.token_file {
        let t = read_or_create(p, 0o640)
            .map_err(|e| format!("api: token_file {}: {e}", p.display()))?;
        warn_if_world_readable(p);
        return Ok((t, Source::File(p.clone())));
    }
    if let Some(t) = api.token.as_deref().map(str::trim).filter(|t| valid(t)) {
        return Ok((t.to_owned(), Source::Config));
    }
    let Some(p) = state_path() else {
        return Err(format!(
            "api: no API token configured and neither XDG_STATE_HOME nor HOME is set, so a \
             generated one could not be kept where clients find it; set [api] token_file or \
             [api] token, or {ENV}"
        ));
    };
    let t =
        read_or_create(&p, 0o600).map_err(|e| format!("api: token file {}: {e}", p.display()))?;
    Ok((t, Source::State(p)))
}

/// The token in `path`, or a new random one written there with `mode` when the file is
/// missing or empty.
fn read_or_create(path: &Path, mode: u32) -> io::Result<String> {
    if let Some(t) = read_file(path)? {
        return Ok(t);
    }
    let token = uuid::Uuid::new_v4().simple().to_string();
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    write_private(path, &token, mode)?;
    Ok(token)
}

#[cfg(unix)]
fn write_private(path: &Path, token: &str, mode: u32) -> io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(mode)
        .open(path)?;
    // The umask may have taken bits away (group read for token_file); set them exactly.
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))?;
    file.write_all(token.as_bytes())?;
    file.write_all(b"\n")
}

#[cfg(not(unix))]
fn write_private(path: &Path, token: &str, _mode: u32) -> io::Result<()> {
    std::fs::write(path, format!("{token}\n"))
}

#[cfg(unix)]
fn warn_if_world_readable(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    if let Ok(m) = std::fs::metadata(path) {
        if m.permissions().mode() & 0o004 != 0 {
            tracing::warn!(
                "api: token_file {} is readable by every user; anyone on this machine can \
                 take the card (chmod o-r)",
                path.display()
            );
        }
    }
}

#[cfg(not(unix))]
fn warn_if_world_readable(_: &Path) {}
