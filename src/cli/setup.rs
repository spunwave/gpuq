// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 spunwave

//! `gpuq setup`: what is left to do once the binary is there. It writes a config, installs the
//! systemd service, starts it and checks that this user may take a lease. As a normal user it
//! sets up a user service; as root one service for the whole machine. Running it again changes
//! only what is missing or out of date, and never a config that someone wrote.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::time::{Duration, Instant};

use nix::unistd::{Group, Uid, User};
use serde_json::{json, Value};

use super::client::{self, ClientError};
use super::daemon::{block_on_value, read_cards};
use super::{say, DEFAULT_API};
use crate::config::{token, Config};

const USER_UNIT: &str = include_str!("../../packaging/systemd/gpuq.user.service");
const SYSTEM_UNIT: &str = include_str!("../../packaging/systemd/gpuq.service");
const SYSUSERS: &str = include_str!("../../packaging/systemd/gpuq.sysusers");

/// First line of the units written here. A unit without it belongs to a package or a person.
const MARK: &str = "# Written by `gpuq setup`";
/// First words of `examples/gpuq.toml`, which some packages install as the system config.
const EXAMPLE_START: &str = "# gpuq configuration. Copy to ";

const SYSTEM_CONFIG: &str = "/etc/gpuq/config.toml";
const SYSTEM_STATE: &str = "/var/lib/gpuq";
const SYSTEM_BIN: &str = "/usr/local/bin/gpuq";
const GROUP: &str = "gpuq";
const DOCS: &str = "https://github.com/spunwave/gpuq/blob/main/docs";

/// How long the started daemon gets to answer.
const START_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(clap::Args)]
pub struct SetupArgs {
    /// Set gpuq up for every user of this machine (needs root, and is what root gets).
    #[arg(long)]
    system: bool,
    /// Say what would change, and change nothing.
    #[arg(long)]
    dry_run: bool,
    /// Stop the service and remove it. The config and the state stay.
    #[arg(long)]
    remove: bool,
    /// With --remove: delete the config and the state too.
    #[arg(long, requires = "remove")]
    purge: bool,
}

#[derive(Clone, Copy, PartialEq)]
enum Scope {
    User,
    System,
}

impl Scope {
    fn systemctl(self) -> &'static str {
        match self {
            Scope::User => "systemctl --user",
            Scope::System => "sudo systemctl",
        }
    }

    fn logs(self) -> &'static str {
        match self {
            Scope::User => "journalctl --user -u gpuq",
            Scope::System => "journalctl -u gpuq",
        }
    }
}

struct Step {
    text: String,
    run: Box<dyn FnOnce() -> Result<(), String>>,
}

fn step(text: impl Into<String>, run: impl FnOnce() -> Result<(), String> + 'static) -> Step {
    Step {
        text: text.into(),
        run: Box::new(run),
    }
}

pub fn setup(args: SetupArgs) -> ExitCode {
    let root = Uid::effective().is_root();
    let scope = if args.system || root {
        Scope::System
    } else {
        Scope::User
    };
    if scope == Scope::System && !root && !args.dry_run {
        say(&format!(
            "--system needs root: {} setup",
            sudo_self(&exe().unwrap_or_default())
        ));
        return ExitCode::FAILURE;
    }
    let done = if args.remove {
        remove(scope, args.purge, args.dry_run)
    } else {
        install(scope, args.dry_run)
    };
    match done {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            say(&e);
            ExitCode::FAILURE
        }
    }
}

// ---- install ----------------------------------------------------------------------------

fn install(scope: Scope, dry_run: bool) -> Result<(), String> {
    let exe = exe()?;
    if scope == Scope::User && service_is(Scope::System, "active") {
        let addr = api_addr(&Config::load(None).map_err(|e| e.to_string())?);
        println!("gpuq already runs on this machine as a system service: nothing to set up.");
        check_access(&addr)?;
        println!("{}", first_commands(&addr));
        return Ok(());
    }
    if scope == Scope::System && Path::new("/etc/NIXOS").exists() {
        return Err(format!(
            "on NixOS the system service belongs in configuration.nix: {DOCS}/install.md#nix"
        ));
    }

    let unit = unit_path(scope)?;
    let ours = std::fs::read_to_string(&unit).is_ok_and(|t| t.starts_with(MARK));
    // Someone else's unit: a package's system unit, or one already enabled or written by hand.
    let keep_unit = !ours
        && match scope {
            Scope::System => has_unit(scope),
            Scope::User => unit.exists() || service_is(scope, "enabled"),
        };
    let mut config = own_config(scope)?;
    if keep_unit {
        if let Some(p) = unit_config(scope) {
            config = p;
        }
    }
    let example = scope == Scope::System
        && !service_is(scope, "active")
        && !service_is(scope, "enabled")
        && is_untouched_example(&config);
    let fresh = !config.exists() || example;
    let cfg = if fresh {
        Config::from_toml_str(&config_text(scope))
    } else {
        Config::load(Some(&config))
    }
    .map_err(|e| e.to_string())?;
    let addr = api_addr(&cfg);

    // Look before changing anything: a daemon that cannot work is not worth installing.
    let running = daemon_version(&addr)?;
    if running.is_some() && !service_is(scope, "active") {
        return Err(another_daemon(scope, &addr));
    }
    if scope == Scope::User && running.is_none() {
        system_config_in_the_way()?;
    }
    let cards = usable_cards(&cfg)?;

    let systemd = systemd_works(scope);
    let mut steps: Vec<Step> = Vec::new();
    let mut unit_changed = false;
    let mut joined = None;
    if fresh {
        if example {
            let (from, to) = (config.clone(), config.with_file_name("config.example.toml"));
            steps.push(step(
                format!("move the example config to {}", to.display()),
                move || std::fs::rename(&from, &to).map_err(|e| e.to_string()),
            ));
        }
        let (path, text) = (config.clone(), config_text(scope));
        steps.push(step(format!("write {}", config.display()), move || {
            write_file(&path, text.as_bytes(), 0o644)
        }));
    }

    if systemd {
        let mut service_exe = exe.clone();
        // The gpuq user cannot run a binary in someone's home, and should not.
        let in_home = !["/usr", "/opt", "/nix"].iter().any(|d| exe.starts_with(d));
        if scope == Scope::System && !keep_unit && in_home {
            service_exe = PathBuf::from(SYSTEM_BIN);
            let bytes = std::fs::read(&exe).map_err(|e| format!("{}: {e}", exe.display()))?;
            if std::fs::read(&service_exe).ok().as_ref() != Some(&bytes) {
                steps.push(step(
                    format!("copy {} to {SYSTEM_BIN}", exe.display()),
                    move || write_file(Path::new(SYSTEM_BIN), &bytes, 0o755),
                ));
            }
        }
        if scope == Scope::System && User::from_name(GROUP).ok().flatten().is_none() {
            steps.push(step(
                "create the gpuq system user, in the video and render groups",
                || {
                    let mut args = vec!["--inline"];
                    args.extend(SYSUSERS.lines().filter(|l| !l.is_empty()));
                    run("systemd-sysusers", &args)
                },
            ));
        }
        if !keep_unit {
            let text = unit_text(scope, &service_exe, &config);
            if std::fs::read_to_string(&unit).ok().as_deref() != Some(&text) {
                unit_changed = true;
                let path = unit.clone();
                steps.push(step(format!("write {}", unit.display()), move || {
                    write_file(&path, text.as_bytes(), 0o644)?;
                    systemctl(scope, &["daemon-reload"])
                }));
            }
        }
        // After daemon-reload and before the start, so that a login is all that is left.
        if scope == Scope::System {
            if let Some(user) = invoking_user().filter(|u| !in_group(u)) {
                joined = Some(user.clone());
                steps.push(step(
                    format!("add {user} to the gpuq group, which may run jobs"),
                    move || run("usermod", &["-aG", GROUP, &user]),
                ));
            }
        }
        match &running {
            Some(v) if v != env!("GPUQ_VERSION") || unit_changed => steps.push(step(
                format!("restart the gpuq service (running: {v}; jobs keep their leases)"),
                move || systemctl(scope, &["restart", "gpuq.service"]),
            )),
            Some(_) if service_is(scope, "enabled") => {}
            _ => steps.push(step(
                "start the gpuq service, now and at every boot",
                move || systemctl(scope, &["enable", "--now", "gpuq.service"]),
            )),
        }
        if scope == Scope::User && !lingers() {
            steps.push(step(
                "keep it running while you are logged out (loginctl enable-linger)",
                || {
                    if let Err(e) = run("loginctl", &["enable-linger"]) {
                        say(&format!(
                            "warning: {e}; gpuq will stop when you log out, until you run: \
                             sudo loginctl enable-linger {}",
                            user_name()
                        ));
                    }
                    Ok(())
                },
            ));
        }
    }

    let label = if dry_run { "Would change" } else { "Changing" };
    if steps.is_empty() {
        println!("Nothing to change.");
    } else {
        println!("{label}:");
        for s in &steps {
            println!("  - {}", s.text);
        }
    }
    if dry_run {
        return Ok(());
    }
    for s in steps {
        (s.run)().map_err(|e| match e.contains("gpuq.service") {
            true => format!("could not {}: {e}{}", s.text, last_log_lines(scope)),
            false => format!("could not {}: {e}", s.text),
        })?;
    }
    if !systemd {
        println!(
            "\nThere is no systemd {}here, so start the daemon yourself and keep it running:\n  \
             {} daemon -c {}",
            if scope == Scope::User {
                "user session "
            } else {
                ""
            },
            exe.display(),
            config.display()
        );
        return Ok(());
    }

    let version = wait_for_daemon(&addr).ok_or_else(|| {
        format!(
            "the service started but does not answer{}",
            last_log_lines(scope)
        )
    })?;
    if version != env!("GPUQ_VERSION") {
        say(&format!(
            "warning: the service runs gpuq {version}, this is {}: its unit starts another \
             binary (see `{} cat gpuq`)",
            env!("GPUQ_VERSION"),
            scope.systemctl()
        ));
    }
    println!("\ngpuq {version} is running, with {}.", cards.join(", "));
    if scope == Scope::System {
        if cfg.api.token_file.is_none() && cfg.api.token.is_none() {
            println!(
                "\n{} was kept. Only root and the gpuq user can run jobs, until you add this to \
                 it and run `sudo systemctl restart gpuq`:\n  [api]\n  token_file = \
                 \"{SYSTEM_STATE}/api-token\"",
                config.display()
            );
        } else {
            if let Some(user) = joined {
                println!(
                    "{user}: log out and in again before `gpuq run` (or run `newgrp gpuq` in \
                     this shell)."
                );
            }
            println!("To let someone run jobs: sudo usermod -aG gpuq NAME, then a new login.");
        }
    } else {
        check_access(&addr)?;
    }
    println!("{}", first_commands(&addr));
    println!(
        "\nConfig: {}\nLogs:   {}\nOllama, ComfyUI and other servers: {DOCS}/integrations.md",
        config.display(),
        scope.logs()
    );
    Ok(())
}

fn first_commands(addr: &str) -> String {
    let export = if addr == DEFAULT_API {
        String::new()
    } else {
        format!("\n  export GPUQ_API={addr}")
    };
    format!("\nTry it:{export}\n  gpuq status\n  gpuq run --vram 8G -- your-command")
}

/// Take nothing, but go through the same token check as `gpuq run`.
fn check_access(addr: &str) -> Result<(), String> {
    let to = addr.to_owned();
    let reply = block_on_value(async move {
        client::post_json(&to, "/release", &json!({ "owner": "gpuq-setup-check" })).await
    })
    .map_err(|e| e.to_string())?;
    match reply {
        Ok((_, v)) if v.get("ok").and_then(Value::as_bool) == Some(true) => Ok(()),
        Ok((_, v)) => Err(format!(
            "gpuq runs, but you cannot run jobs yet: {}",
            v.get("error").and_then(Value::as_str).unwrap_or("refused")
        )),
        Err(e) => Err(format!("gpuq runs, but you cannot run jobs yet: {e}")),
    }
}

fn another_daemon(scope: Scope, addr: &str) -> String {
    let stop = match scope {
        Scope::User => "stop it (Ctrl-C where it runs)",
        Scope::System => {
            "stop it first (if it is a user's service, that user runs `gpuq setup --remove`)"
        }
    };
    format!(
        "a gpuq daemon already answers at {addr}, but not as the service this would set up; \
         {stop}, then run setup again"
    )
}

/// Clients read the system config first. One left by a system install, with a token this user
/// can read, would have them send that token to the user's own daemon.
fn system_config_in_the_way() -> Result<(), String> {
    let path = Path::new(SYSTEM_CONFIG);
    let Some(cfg) = path
        .exists()
        .then(|| Config::load(Some(path)).ok())
        .flatten()
    else {
        return Ok(());
    };
    match token::for_client(Some(&cfg.api)).token {
        Some((_, token::Source::File(_) | token::Source::Config)) => Err(format!(
            "{SYSTEM_CONFIG} is left from a system install and sets the API token, which comes \
             before yours. Start the system service again with `{0} setup`, or delete what is \
             left with `{0} setup --remove --purge`, then run setup again",
            sudo_self(&exe()?)
        )),
        _ => Ok(()),
    }
}

/// `gpu0 (24564 MiB)` for each card that can be read; an error when there is none.
fn usable_cards(cfg: &Config) -> Result<Vec<String>, String> {
    let mut good = Vec::new();
    let mut bad = Vec::new();
    for (name, reading) in read_cards(cfg.cards_with(&cfg.detect())) {
        match reading {
            Ok((_, r)) => good.push(format!("{name} ({} MiB)", r.total_mib)),
            Err(e) => bad.push(format!("{name}: {e}")),
        }
    }
    if good.is_empty() {
        return Err(format!(
            "no usable GPU, so nothing was changed. {}\ngpuq needs the amdgpu driver, or the \
             NVIDIA driver with nvidia-smi. `gpuq check-config` runs this check alone.",
            bad.join("; ")
        ));
    }
    for b in bad {
        say(&format!("warning: {b}"));
    }
    Ok(good)
}

// ---- remove -----------------------------------------------------------------------------

fn remove(scope: Scope, purge: bool, dry_run: bool) -> Result<(), String> {
    let mut steps: Vec<Step> = Vec::new();
    let unit = unit_path(scope)?;
    if service_is(scope, "active") || service_is(scope, "enabled") {
        steps.push(step("stop the gpuq service and disable it", move || {
            systemctl(scope, &["disable", "--now", "gpuq.service"])
        }));
    }
    if std::fs::read_to_string(&unit).is_ok_and(|t| t.starts_with(MARK)) {
        let path = unit.clone();
        steps.push(step(format!("delete {}", unit.display()), move || {
            std::fs::remove_file(&path).map_err(|e| e.to_string())?;
            // Without systemd there is nothing to reload.
            let _ = systemctl(scope, &["daemon-reload"]);
            Ok(())
        }));
    }
    let config = own_config(scope)?;
    let state = match scope {
        Scope::System => Some(PathBuf::from(SYSTEM_STATE)),
        Scope::User => token::state_path().and_then(|p| Some(p.parent()?.into())),
    };
    let left: Vec<PathBuf> = [Some(config), state]
        .into_iter()
        .flatten()
        .filter(|p| p.exists())
        .collect();
    if purge {
        for path in left.clone() {
            steps.push(step(format!("delete {}", path.display()), move || {
                delete(&path)
            }));
        }
        if scope == Scope::System && User::from_name(GROUP).ok().flatten().is_some() {
            steps.push(step("delete the gpuq system user and group", || {
                run("userdel", &[GROUP])?;
                // userdel keeps a group that has other members.
                match Group::from_name(GROUP) {
                    Ok(Some(_)) => run("groupdel", &[GROUP]),
                    _ => Ok(()),
                }
            }));
        }
    }
    if steps.is_empty() {
        println!("Nothing to remove.");
    } else {
        println!("{}:", if dry_run { "Would do" } else { "Removing" });
        for s in &steps {
            println!("  - {}", s.text);
        }
    }
    if dry_run {
        return Ok(());
    }
    for s in steps {
        (s.run)().map_err(|e| format!("could not {}: {e}", s.text))?;
    }
    if !purge && !left.is_empty() {
        let left: Vec<String> = left.iter().map(|p| p.display().to_string()).collect();
        println!("Kept (--purge deletes them): {}", left.join(", "));
    }
    Ok(())
}

/// A file, or gpuq's own state directory. The config's directory goes too once it is empty.
fn delete(path: &Path) -> Result<(), String> {
    if path.is_dir() {
        return std::fs::remove_dir_all(path).map_err(|e| e.to_string());
    }
    std::fs::remove_file(path).map_err(|e| e.to_string())?;
    if let Some(dir) = path.parent() {
        let _ = std::fs::remove_dir(dir);
    }
    Ok(())
}

// ---- files ------------------------------------------------------------------------------

fn config_text(scope: Scope) -> String {
    let api = match scope {
        Scope::User => String::new(),
        Scope::System => format!(
            "\n[api]\n# Members of the gpuq group can read this file, and so run jobs:\n\
             #   sudo usermod -aG gpuq NAME\ntoken_file = \"{SYSTEM_STATE}/api-token\"\n"
        ),
    };
    format!(
        "# gpuq configuration, written by `gpuq setup`. It finds the GPUs itself.\n\
         # Every key: {DOCS}/config.md\n\n\
         [llm]\n\
         # No LLM server behind gpuq yet. Ollama, llama-swap, vLLM and others:\n\
         #   {DOCS}/integrations.md\n\
         backend = \"none\"\n{api}"
    )
}

/// The packaged unit, starting `exe` with `config`.
fn unit_text(scope: Scope, exe: &Path, config: &Path) -> String {
    let (unit, edit) = match scope {
        Scope::User => (USER_UNIT, "systemctl --user edit gpuq"),
        Scope::System => (SYSTEM_UNIT, "systemctl edit gpuq"),
    };
    let mut out = format!("{MARK}, which replaces this file. Make changes with: {edit}\n");
    for line in unit.lines() {
        if line.starts_with("ExecStart=") {
            out.push_str(&format!(
                "ExecStart={} daemon -c {}",
                quote(exe),
                quote(config)
            ));
        } else {
            out.push_str(line);
        }
        out.push('\n');
    }
    out
}

/// One word of an ExecStart line.
fn quote(p: &Path) -> String {
    let s = p
        .display()
        .to_string()
        .replace('%', "%%")
        .replace('$', "$$");
    if s.contains([' ', '\t', '"', '\'', '\\', ';']) {
        format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
    } else {
        s
    }
}

/// The reference config as a package installed it, with no value changed.
fn is_untouched_example(path: &Path) -> bool {
    std::fs::read_to_string(path).is_ok_and(|t| {
        t.starts_with(EXAMPLE_START)
            && Config::from_toml_str(&t).is_ok_and(|c| c == Config::default())
    })
}

/// Written next to `path` and renamed, so a running binary can be replaced and nobody reads
/// half a file.
fn write_file(path: &Path, bytes: &[u8], mode: u32) -> Result<(), String> {
    let fail = |e: std::io::Error| format!("{}: {e}", path.display());
    let dir = path.parent().unwrap_or(Path::new("/"));
    if !dir.is_dir() {
        std::fs::create_dir_all(dir).map_err(fail)?;
        if dir.starts_with("/etc") {
            // Whatever the umask: the gpuq user and the clients read the config.
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o755)).map_err(fail)?;
        }
    }
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".new");
    let tmp = PathBuf::from(tmp);
    std::fs::write(&tmp, bytes)
        .and_then(|()| std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(mode)))
        .and_then(|()| std::fs::rename(&tmp, path))
        .map_err(|e| {
            let _ = std::fs::remove_file(&tmp);
            fail(e)
        })
}

fn config_home() -> Result<PathBuf, String> {
    let var = |k: &str| {
        std::env::var_os(k)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    };
    var("XDG_CONFIG_HOME")
        .or_else(|| var("HOME").map(|h| h.join(".config")))
        .ok_or_else(|| "neither XDG_CONFIG_HOME nor HOME is set".to_owned())
}

fn own_config(scope: Scope) -> Result<PathBuf, String> {
    Ok(match scope {
        Scope::User => config_home()?.join("gpuq/config.toml"),
        Scope::System => PathBuf::from(SYSTEM_CONFIG),
    })
}

fn unit_path(scope: Scope) -> Result<PathBuf, String> {
    Ok(match scope {
        Scope::User => config_home()?.join("systemd/user/gpuq.service"),
        Scope::System => PathBuf::from("/etc/systemd/system/gpuq.service"),
    })
}

/// This program, by a path that survives an upgrade: a profile link rather than /nix/store.
fn exe() -> Result<PathBuf, String> {
    let real = std::env::current_exe().map_err(|e| format!("cannot tell where gpuq is: {e}"))?;
    if real.starts_with("/nix/store") {
        let path = std::env::var_os("PATH").unwrap_or_default();
        let link = std::env::split_paths(&path)
            .map(|d| d.join("gpuq"))
            .find(|p| p.canonicalize().is_ok_and(|c| c == real));
        return Ok(link.unwrap_or(real));
    }
    Ok(real)
}

/// `sudo gpuq`, or with the whole path where sudo would not find it.
fn sudo_self(exe: &Path) -> String {
    if exe.starts_with("/usr/bin") {
        "sudo gpuq".to_owned()
    } else {
        format!("sudo {}", exe.display())
    }
}

// ---- the system -------------------------------------------------------------------------

fn command(program: &str, args: &[&str]) -> Command {
    let mut cmd = Command::new(program);
    cmd.args(args).stdin(Stdio::null());
    // Missing after `su`, although the user manager runs.
    if std::env::var_os("XDG_RUNTIME_DIR").is_none() {
        let dir = format!("/run/user/{}", Uid::effective());
        if Path::new(&dir).is_dir() {
            cmd.env("XDG_RUNTIME_DIR", dir);
        }
    }
    cmd
}

fn run(program: &str, args: &[&str]) -> Result<(), String> {
    let out = command(program, args)
        .output()
        .map_err(|e| format!("{program}: {e}"))?;
    if out.status.success() {
        return Ok(());
    }
    let err = String::from_utf8_lossy(&out.stderr).trim().to_owned();
    Err(format!("`{program} {}` failed: {err}", args.join(" ")))
}

fn systemctl_args<'a>(scope: Scope, args: &[&'a str]) -> Vec<&'a str> {
    let mut all = match scope {
        Scope::User => vec!["--user"],
        Scope::System => vec![],
    };
    all.extend(args);
    all
}

fn systemctl(scope: Scope, args: &[&str]) -> Result<(), String> {
    run("systemctl", &systemctl_args(scope, args))
}

fn quietly(scope: Scope, args: &[&str]) -> Option<String> {
    let out = command("systemctl", &systemctl_args(scope, args))
        .stderr(Stdio::null())
        .output()
        .ok()?;
    Some(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

/// `what` is `active` or `enabled`.
fn service_is(scope: Scope, what: &str) -> bool {
    let verb = format!("is-{what}");
    quietly(scope, &[&verb, "gpuq.service"]).as_deref() == Some(what)
}

fn has_unit(scope: Scope) -> bool {
    quietly(scope, &["cat", "gpuq.service"]).is_some_and(|t| !t.is_empty())
}

/// The config that the installed unit gives the daemon, or that the daemon then finds.
fn unit_config(scope: Scope) -> Option<PathBuf> {
    let text = quietly(scope, &["cat", "gpuq.service"])?;
    let start = text.lines().rev().find(|l| {
        l.strip_prefix("ExecStart=")
            .is_some_and(|v| !v.trim().is_empty())
    })?;
    let mut words = start.split_whitespace();
    if words.any(|w| w == "-c" || w == "--config") {
        let home = std::env::var("HOME").unwrap_or_default();
        return Some(words.next()?.replace("%h", &home).into());
    }
    Config::resolve_path(None).ok().flatten()
}

fn systemd_works(scope: Scope) -> bool {
    match scope {
        Scope::System => Path::new("/run/systemd/system").is_dir(),
        Scope::User => systemctl(scope, &["show-environment"]).is_ok(),
    }
}

fn last_log_lines(scope: Scope) -> String {
    let mut args = vec!["-u", "gpuq", "-n", "8", "-o", "cat", "--no-pager"];
    if scope == Scope::User {
        args.insert(0, "--user");
    }
    let log = command("journalctl", &args)
        .stderr(Stdio::null())
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
        .unwrap_or_default();
    format!("\n{log}\nMore: {}", scope.logs())
}

fn user_name() -> String {
    User::from_uid(Uid::effective())
        .ok()
        .flatten()
        .map_or_else(|| "$USER".to_owned(), |u| u.name)
}

fn lingers() -> bool {
    Path::new("/var/lib/systemd/linger")
        .join(user_name())
        .exists()
}

/// Who ran `sudo gpuq setup`.
fn invoking_user() -> Option<String> {
    ["SUDO_USER", "DOAS_USER"]
        .iter()
        .find_map(|k| std::env::var(k).ok())
        .filter(|u| u != "root" && User::from_name(u).ok().flatten().is_some())
}

fn in_group(user: &str) -> bool {
    Group::from_name(GROUP)
        .ok()
        .flatten()
        .is_some_and(|g| g.mem.iter().any(|m| m == user))
}

// ---- the daemon -------------------------------------------------------------------------

/// Where clients on this machine reach a daemon with this config.
fn api_addr(cfg: &Config) -> String {
    let host = match cfg.api.host.trim_matches(['[', ']']) {
        "*" | "0.0.0.0" | "::" => "127.0.0.1".to_owned(),
        h if h.contains(':') => format!("[{h}]"),
        h => h.to_owned(),
    };
    format!("{host}:{}", cfg.api.port)
}

fn status(addr: &str) -> Result<Value, ClientError> {
    let addr = addr.to_owned();
    block_on_value(async move { client::get_json(&addr, "/status").await })
        .map_err(|e| ClientError::Other(e.to_string()))?
}

/// The version of the daemon at `addr`; None when nothing listens there.
fn daemon_version(addr: &str) -> Result<Option<String>, String> {
    match status(addr) {
        Ok(v) if v.get("leases").is_some() => Ok(Some(
            v.get("version")
                .and_then(Value::as_str)
                .unwrap_or("before 0.5")
                .to_owned(),
        )),
        Err(ClientError::Down(_)) => Ok(None),
        // Only gpuq asks for its token.
        Err(ClientError::Refused(m)) if m.contains("api token") => Ok(Some("unknown".into())),
        _ => Err(format!(
            "another program listens on {addr}; stop it, or give gpuq another port with [api] \
             port in its config"
        )),
    }
}

fn wait_for_daemon(addr: &str) -> Option<String> {
    let t0 = Instant::now();
    while t0.elapsed() < START_TIMEOUT {
        if let Ok(Some(v)) = daemon_version(addr) {
            return Some(v);
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    None
}

// ---- hints for the other commands -------------------------------------------------------

/// The command to run next when no daemon answers at `addr`.
pub fn not_running_hint(addr: &str) -> String {
    let user = config_home().ok().map(|d| d.join("systemd/user"));
    hint(
        addr,
        Path::new("/etc/systemd/system"),
        user.as_deref(),
        &exe().unwrap_or_else(|_| "gpuq".into()),
    )
}

fn hint(addr: &str, system: &Path, user: Option<&Path>, exe: &Path) -> String {
    let local = ["127.", "localhost:", "[::1]:"]
        .iter()
        .any(|p| addr.starts_with(p));
    if !local {
        return "check that address (--api or GPUQ_API), and gpuq on that machine".to_owned();
    }
    let enabled = |dir: &Path, target: &str| {
        dir.join(target)
            .join("gpuq.service")
            .symlink_metadata()
            .is_ok()
    };
    let scope = if enabled(system, "multi-user.target.wants") {
        Scope::System
    } else if user.is_some_and(|d| enabled(d, "default.target.wants")) {
        Scope::User
    } else {
        return format!(
            "set it up with `gpuq setup` (just for you) or `{} setup` (for every user of this \
             machine)",
            sudo_self(exe)
        );
    };
    format!(
        "start it with `{} restart gpuq`; `{} -n 20` says why it stopped",
        scope.systemctl(),
        scope.logs()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn written_configs_are_valid_and_have_no_llm_server() {
        for scope in [Scope::User, Scope::System] {
            let cfg = Config::from_toml_str(&config_text(scope)).unwrap();
            assert_eq!(cfg.llm.backend.as_str(), "none");
            assert_eq!(api_addr(&cfg), DEFAULT_API);
            assert_eq!(cfg.api.token_file.is_some(), scope == Scope::System);
        }
    }

    #[test]
    fn units_start_this_binary_with_this_config() {
        let exe = Path::new("/home/a b/50%/gpuq");
        let text = unit_text(Scope::User, exe, Path::new("/home/x/config.toml"));
        assert!(text.starts_with(MARK));
        assert!(
            text.contains("\nExecStart=\"/home/a b/50%%/gpuq\" daemon -c /home/x/config.toml\n"),
            "{text}"
        );
        let text = unit_text(
            Scope::System,
            Path::new(SYSTEM_BIN),
            Path::new(SYSTEM_CONFIG),
        );
        assert!(text.contains("\nExecStart=/usr/local/bin/gpuq daemon -c /etc/gpuq/config.toml\n"));
        assert!(text.contains("\nUser=gpuq\n"));
        assert_eq!(text.matches("ExecStart=").count(), 1);
    }

    #[test]
    fn only_an_unchanged_example_counts_as_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let example = include_str!("../../examples/gpuq.toml");
        std::fs::write(&path, example).unwrap();
        assert!(is_untouched_example(&path));
        std::fs::write(&path, example.replace("port = 8080", "port = 8090")).unwrap();
        assert!(!is_untouched_example(&path));
        // Someone's own file, even with nothing but defaults in it.
        std::fs::write(&path, "[llm]\nbackend = \"llama-swap\"\n").unwrap();
        assert!(!is_untouched_example(&path));
    }

    #[test]
    fn the_hint_names_the_next_command() {
        let dir = tempfile::tempdir().unwrap();
        let (system, user) = (dir.path().join("system"), dir.path().join("user"));
        let exe = Path::new("/home/a/.local/bin/gpuq");
        let say = |addr| hint(addr, &system, Some(&user), exe);
        assert!(say(DEFAULT_API).contains("`gpuq setup`"));
        assert!(say(DEFAULT_API).contains("sudo /home/a/.local/bin/gpuq setup"));
        assert!(say("10.0.0.2:9390").contains("GPUQ_API"));

        std::fs::create_dir_all(user.join("default.target.wants")).unwrap();
        std::fs::write(user.join("default.target.wants/gpuq.service"), "").unwrap();
        assert!(say(DEFAULT_API).contains("`systemctl --user restart gpuq`"));

        std::fs::create_dir_all(system.join("multi-user.target.wants")).unwrap();
        std::fs::write(system.join("multi-user.target.wants/gpuq.service"), "").unwrap();
        assert!(say(DEFAULT_API).contains("`sudo systemctl restart gpuq`"));
    }
}
