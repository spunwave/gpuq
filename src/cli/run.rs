// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 spunwave

//! `gpuq run` and `gpuq hold`: keep a lease open for as long as the work lasts.
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::str::FromStr;
use std::time::{Duration, Instant};

use clap::Args;
use nix::sys::signal::{kill, Signal};
use nix::unistd::Pid;
use serde_json::{json, Value};
use tokio::process::Command;
use tokio::signal::unix::{signal, Signal as SigStream, SignalKind};

use super::client::{ClientError, Event, Grant, LeaseStream};
use super::{parse_vram, say, vram_mib_json, EX_UNAVAILABLE};

/// How often a lost lease connection is retried.
const READOPT_EVERY: Duration = Duration::from_secs(2);

#[derive(Args)]
pub struct RunArgs {
    /// Priority class from gpuq's config (`gpuq check-config` lists them). Default: batch.
    #[arg(long)]
    class: Option<String>,
    /// VRAM to reserve, e.g. 8G, 3000M or all. Default: the class's vram, else all.
    #[arg(long)]
    vram: Option<String>,
    /// Free text shown in `gpuq status` and the log (default: the command's basename).
    /// Drives no behaviour.
    #[arg(long, visible_alias = "label")]
    name: Option<String>,
    /// Signal the job when something more important needs the card.
    #[arg(long)]
    yieldable: bool,
    /// Signal sent on a yield request, e.g. SIGUSR1 or TERM. Default: gpuq's
    /// `[run] yield_signal`, else SIGUSR1.
    #[arg(long, value_name = "SIGNAL")]
    yield_signal: Option<String>,
    /// Card to run on: a name from `gpuq status`, a comma list such as gpu0,gpu1 for several
    /// cards at once, `all` for every card, or `any`. Default: any card with room.
    #[arg(long, value_name = "NAME|LIST|all|any")]
    card: Option<String>,
    /// Run on this many cards at once, any that have room. --vram applies to each card.
    #[arg(long, value_name = "N", conflicts_with = "card")]
    cards: Option<usize>,
    /// If gpuq is not running, run the command anyway.
    #[arg(long)]
    fallback: bool,
    /// The command, after `--`.
    #[arg(last = true)]
    cmd: Vec<String>,
}

#[derive(Args)]
pub struct HoldArgs {
    /// Priority class from gpuq's config (`gpuq check-config` lists them). Default: batch.
    #[arg(long)]
    class: Option<String>,
    /// VRAM to reserve, e.g. 8G, 3000M or all. Default: the class's vram, else all.
    #[arg(long)]
    vram: Option<String>,
    /// Who holds it: shown in `gpuq status`, and the name `gpuq release --owner` takes.
    /// Default: the command's basename, else "manual".
    #[arg(long, visible_aliases = ["label", "owner"])]
    name: Option<String>,
    /// Let gpuq hold the lease itself until `gpuq release --owner NAME`, and return at once
    /// (granted or queued). Asking again is harmless.
    #[arg(long, conflicts_with = "cmd")]
    until_release: bool,
    /// Card to hold: a name from `gpuq status`, a comma list, `all` or `any`. Default: any
    /// card with room.
    #[arg(long, value_name = "NAME|LIST|all|any")]
    card: Option<String>,
    /// Hold this many cards at once, any that have room.
    #[arg(long, value_name = "N", conflicts_with = "card")]
    cards: Option<usize>,
    /// Run this command and hold the lease exactly as long as it lives (watched by gpuq,
    /// so it ends with the process even if this `gpuq` is killed). The command starts at
    /// once, whether the lease is granted yet or not.
    #[arg(last = true)]
    cmd: Vec<String>,
}

/// SIGINT, SIGTERM and SIGHUP, which `run` forwards and `hold` treats as "release now".
struct Signals {
    int: SigStream,
    term: SigStream,
    hup: SigStream,
}

impl Signals {
    fn new() -> std::io::Result<Signals> {
        Ok(Signals {
            int: signal(SignalKind::interrupt())?,
            term: signal(SignalKind::terminate())?,
            hup: signal(SignalKind::hangup())?,
        })
    }

    async fn recv(&mut self) -> Signal {
        tokio::select! {
            _ = self.int.recv() => Signal::SIGINT,
            _ = self.term.recv() => Signal::SIGTERM,
            _ = self.hup.recv() => Signal::SIGHUP,
        }
    }
}

fn exit_for(sig: Signal) -> ExitCode {
    ExitCode::from(128u8.saturating_add(sig as i32 as u8))
}

/// Why no lease was obtained.
enum Fail {
    Down,
    Msg(String),
    /// Refused at once by a holder's `deny` (409).
    Denied(String),
    Signal(Signal),
}

impl Fail {
    fn exit(self, addr: &str) -> ExitCode {
        match self {
            Fail::Down => {
                say(&format!("gpuq is not running ({addr})"));
                ExitCode::from(EX_UNAVAILABLE)
            }
            Fail::Msg(m) => {
                say(&m);
                ExitCode::FAILURE
            }
            Fail::Denied(m) => {
                say(&m);
                ExitCode::from(EX_TEMPFAIL)
            }
            Fail::Signal(sig) => exit_for(sig),
        }
    }
}

/// A granted lease, held open as a stream and re-adopted if the connection drops.
struct Session {
    addr: String,
    body: Value,
    id: String,
    /// The secret that proves this lease is ours when re-adopting it.
    resume_token: Option<String>,
    /// The yield signal gpuq announced with the grant.
    yield_signal: Option<String>,
    /// The cards the lease is on, and the environment that points a program at them.
    card: Option<String>,
    cards: Vec<String>,
    env: Vec<(String, String)>,
    stream: Option<LeaseStream>,
    /// Released by someone else: no re-adopting.
    revoked: bool,
}

/// What gpuq asked of a held lease.
#[derive(PartialEq)]
enum Ask {
    Yield,
    Revoked,
}

impl Session {
    /// Open the stream and wait for the grant, telling the user if it takes a while.
    async fn acquire(addr: &str, body: Value, sigs: &mut Signals) -> Result<Session, Fail> {
        let mut stream = LeaseStream::open(addr, &body).await.map_err(|e| match e {
            ClientError::Down(_) => Fail::Down,
            ClientError::Refused(m) if m.contains("(409 ") => Fail::Denied(m),
            e => Fail::Msg(e.to_string()),
        })?;
        let t0 = Instant::now();
        let mut told = false;
        let notice = tokio::time::sleep(Duration::from_secs(1));
        tokio::pin!(notice);
        loop {
            tokio::select! {
                ev = stream.next() => match ev {
                    Ok(Some(Event::Granted(Grant { id, resume_token, yield_signal, card, cards, env }))) => {
                        if told {
                            say(&format!("granted {id} after {:.0}s", t0.elapsed().as_secs_f64()));
                        }
                        return Ok(Session {
                            addr: addr.to_owned(),
                            body,
                            id,
                            resume_token,
                            yield_signal,
                            card,
                            cards,
                            env,
                            stream: Some(stream),
                            revoked: false,
                        });
                    }
                    Ok(Some(Event::Denied(why))) => {
                        return Err(Fail::Msg(format!("gpuq refused the lease: {why}")))
                    }
                    Ok(Some(_)) => {}
                    Ok(None) => return Err(Fail::Msg(
                        "gpuq closed the connection before granting the lease".into())),
                    Err(e) => return Err(Fail::Msg(e.to_string())),
                },
                _ = &mut notice, if !told => {
                    say("queued for the GPU (see `gpuq status`)");
                    told = true;
                }
                sig = sigs.recv() => return Err(Fail::Signal(sig)),
            }
        }
    }

    /// Resolves when gpuq asks the lease to yield. Meanwhile it reads pings and, if the
    /// connection is lost, re-adopts the lease with `resume_id` every 2 s. Cancel safe.
    async fn wait_yield(&mut self) -> Ask {
        loop {
            if self.revoked {
                return std::future::pending().await;
            }
            if let Some(stream) = self.stream.as_mut() {
                match stream.next().await {
                    Ok(Some(Event::Yield)) => return Ask::Yield,
                    Ok(Some(Event::Revoked)) => {
                        self.stream = None;
                        self.revoked = true;
                        return Ask::Revoked;
                    }
                    Ok(Some(_)) => continue,
                    Ok(None) | Err(_) => {
                        self.stream = None;
                        say("lost gpuq; re-adopting the lease");
                    }
                }
            }
            match self.readopt().await {
                Readopt::Stream(stream) => self.stream = Some(stream),
                Readopt::Gone => {
                    self.revoked = true;
                    return Ask::Revoked;
                }
            }
        }
    }

    async fn readopt(&self) -> Readopt {
        let mut body = self.body.clone();
        body["resume_id"] = json!(self.id);
        if let Some(t) = &self.resume_token {
            body["resume_token"] = json!(t);
        }
        // Adopt on the cards that were granted, not on "any".
        if let Some(obj) = body.as_object_mut() {
            if self.cards.len() > 1 {
                obj.remove("card");
                obj.remove("card_count");
                obj.insert("cards".into(), json!(self.cards));
            } else if let Some(card) = &self.card {
                obj.remove("card_count");
                obj.insert("card".into(), json!(card));
            }
        }
        loop {
            match LeaseStream::open(&self.addr, &body).await {
                Ok(mut stream) => loop {
                    match stream.next().await {
                        Ok(Some(Event::Granted(..))) => {
                            say(&format!("re-adopted {}", self.id));
                            return Readopt::Stream(stream);
                        }
                        Ok(Some(_)) => {}
                        _ => break,
                    }
                },
                Err(ClientError::ResumeGone(m)) => {
                    say(&format!("lease can no longer be re-adopted: {m}"));
                    return Readopt::Gone;
                }
                Err(_) => {}
            }
            tokio::time::sleep(READOPT_EVERY).await;
        }
    }
}

/// Result of trying to re-adopt a lost lease.
enum Readopt {
    Stream(LeaseStream),
    /// The capability was revoked or expired; stop trying and tell the job.
    Gone,
}

/// `wait_yield` for a session that may not exist (fallback mode).
async fn yield_of(session: &mut Option<Session>) -> Ask {
    match session {
        Some(s) => s.wait_yield().await,
        None => std::future::pending().await,
    }
}

fn lease_body(
    class: Option<&str>,
    vram: Option<&str>,
    name: &str,
    yieldable: Option<bool>,
    card: Option<&str>,
    count: Option<usize>,
) -> Result<Value, String> {
    if let Some(card) = card {
        crate::arbiter::CardSel::parse(card).map_err(|e| format!("--card: {e}"))?;
    }
    let mut body = json!({
        "name": name,
        "pid": std::process::id(),
    });
    if let Some(v) = vram {
        body["vram_mib"] = json!(vram_mib_json(parse_vram(v)?));
    }
    if let Some(y) = yieldable {
        body["yieldable"] = json!(y);
    }
    if let Some(c) = class {
        body["class"] = json!(c);
    }
    if let Some(card) = card {
        body["card"] = json!(card);
    }
    match count {
        Some(0) => return Err("--cards needs at least 1".into()),
        Some(n) => body["card_count"] = json!(n),
        None => {}
    }
    Ok(body)
}

/// `SIGUSR1`, `USR1` and `usr1` all mean the same.
fn parse_signal(s: &str) -> Result<Signal, String> {
    let up = s.trim().to_ascii_uppercase();
    let name = if up.starts_with("SIG") {
        up
    } else {
        format!("SIG{up}")
    };
    Signal::from_str(&name).map_err(|_| format!("unknown signal '{s}'"))
}

/// A path that does not exist yet, where programs can poll for a yield request.
/// Kill the job if `gpuq run` itself dies without cleaning up (kill -9, OOM killer): its lease
/// ends with our connection, so a job left running would use the card behind gpuq's back.
/// The runtime is single-threaded, so the thread that forks lives as long as the process.
#[cfg(target_os = "linux")]
fn die_with_parent(cmd: &mut Command) {
    let parent = nix::unistd::getpid();
    // SAFETY: the closure only makes async-signal-safe system calls.
    unsafe {
        cmd.pre_exec(move || {
            nix::sys::prctl::set_pdeathsig(Signal::SIGKILL)?;
            // We may have died between fork and prctl.
            if nix::unistd::getppid() != parent {
                return Err(std::io::Error::from_raw_os_error(nix::libc::ESRCH));
            }
            Ok(())
        });
    }
}

#[cfg(not(target_os = "linux"))]
fn die_with_parent(_cmd: &mut Command) {}

fn yield_file_path(lease_id: &str) -> PathBuf {
    let dir = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|d| d.is_dir())
        .unwrap_or_else(std::env::temp_dir);
    dir.join(format!("gpuq-yield-{}-{lease_id}", std::process::id()))
}

pub async fn run(addr: &str, a: RunArgs) -> ExitCode {
    let Some(program) = a.cmd.first() else {
        say("nothing to run (use: gpuq run [options] -- cmd ...)");
        return ExitCode::from(2);
    };
    // Check an explicit --yield-signal before queueing; the default comes with the grant.
    if let Some(Err(e)) = a.yield_signal.as_deref().map(parse_signal) {
        say(&e);
        return ExitCode::from(2);
    }
    let name = a.name.clone().unwrap_or_else(|| {
        Path::new(program)
            .file_name()
            .map_or_else(|| program.clone(), |n| n.to_string_lossy().into_owned())
    });
    let body = match lease_body(
        a.class.as_deref(),
        a.vram.as_deref(),
        &name,
        a.yieldable.then_some(true),
        a.card.as_deref(),
        a.cards,
    ) {
        Ok(b) => b,
        Err(e) => {
            say(&e);
            return ExitCode::from(2);
        }
    };
    let mut sigs = match Signals::new() {
        Ok(s) => s,
        Err(e) => {
            say(&format!("cannot install signal handlers: {e}"));
            return ExitCode::FAILURE;
        }
    };

    let mut session = match Session::acquire(addr, body, &mut sigs).await {
        Ok(s) => Some(s),
        Err(Fail::Down) if a.fallback => {
            say(&format!(
                "gpuq is not running ({addr}); running without a lease"
            ));
            None
        }
        Err(f) => return f.exit(addr),
    };
    let announced = session.as_ref().and_then(|s| s.yield_signal.clone());
    let yield_sig = a
        .yield_signal
        .clone()
        .or(announced)
        .map_or(Ok(Signal::SIGUSR1), |name| parse_signal(&name))
        .unwrap_or_else(|e| {
            say(&format!("{e}; using SIGUSR1"));
            Signal::SIGUSR1
        });

    let yield_file = session.as_ref().map(|s| yield_file_path(&s.id));
    let mut cmd = Command::new(program);
    cmd.args(&a.cmd[1..]);
    if let (Some(s), Some(f)) = (&session, &yield_file) {
        cmd.env("GPUQ_LEASE_ID", &s.id).env("GPUQ_YIELD_FILE", f);
        cmd.envs(s.env.iter().map(|(k, v)| (k, v)));
        if !s.cards.is_empty() {
            cmd.env("GPUQ_CARD", s.cards.join(","));
        } else if let Some(card) = &s.card {
            cmd.env("GPUQ_CARD", card);
        }
    }
    die_with_parent(&mut cmd);
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            say(&format!("cannot run '{program}': {e}"));
            return ExitCode::from(if e.kind() == std::io::ErrorKind::NotFound {
                127
            } else {
                126
            });
        }
    };
    let pid = child.id().map(|p| Pid::from_raw(p as i32));

    let status = loop {
        tokio::select! {
            st = child.wait() => break st,
            sig = sigs.recv() => {
                if let Some(pid) = pid {
                    let _ = kill(pid, sig);
                }
            }
            ask = yield_of(&mut session) => {
                if let Some(f) = &yield_file {
                    let _ = std::fs::write(f, b"");
                }
                if ask == Ask::Revoked {
                    // The card is no longer ours: ask the job to stop like a yield, or with
                    // SIGTERM when it cannot yield.
                    let sig = if a.yieldable { yield_sig } else { Signal::SIGTERM };
                    if let Some(pid) = pid {
                        let _ = kill(pid, sig);
                        say(&format!("lease released by `gpuq release`: sent {sig} to {pid}"));
                    }
                } else if a.yieldable {
                    if let Some(pid) = pid {
                        let _ = kill(pid, yield_sig);
                        say(&format!("asked to yield: sent {yield_sig} to {pid}"));
                    }
                }
            }
        }
    };
    drop(session);
    if let Some(f) = &yield_file {
        let _ = std::fs::remove_file(f);
    }
    match status {
        Ok(st) => match (
            st.code(),
            std::os::unix::process::ExitStatusExt::signal(&st),
        ) {
            (Some(c), _) => ExitCode::from(c as u8),
            (None, Some(sig)) => ExitCode::from(128u8.saturating_add(sig as u8)),
            _ => ExitCode::FAILURE,
        },
        Err(e) => {
            say(&format!("lost the job: {e}"));
            ExitCode::FAILURE
        }
    }
}

pub async fn hold(addr: &str, a: HoldArgs) -> ExitCode {
    if a.until_release || !a.cmd.is_empty() {
        return hold_daemon_side(addr, a).await;
    }
    let name = a.name.clone().unwrap_or_else(|| "manual".into());
    let body = match lease_body(
        a.class.as_deref(),
        a.vram.as_deref(),
        &name,
        Some(false), // a hold cannot stop at a safe point
        a.card.as_deref(),
        a.cards,
    ) {
        Ok(b) => b,
        Err(e) => {
            say(&e);
            return ExitCode::from(2);
        }
    };
    let mut sigs = match Signals::new() {
        Ok(s) => s,
        Err(e) => {
            say(&format!("cannot install signal handlers: {e}"));
            return ExitCode::FAILURE;
        }
    };
    let mut session = match Session::acquire(addr, body, &mut sigs).await {
        Ok(s) => s,
        Err(Fail::Signal(_)) => return ExitCode::SUCCESS,
        Err(f) => return f.exit(addr),
    };
    let on = match (a.card.is_some() || a.cards.is_some(), &session.card) {
        (true, Some(card)) => format!(" on {card}"),
        _ => String::new(),
    };
    say(&format!(
        "holding the GPU{on} as {}; Ctrl-C to release",
        session.id
    ));
    loop {
        tokio::select! {
            _ = sigs.recv() => return ExitCode::SUCCESS,
            ask = session.wait_yield() => {
                if ask == Ask::Revoked {
                    say("released by `gpuq release`");
                    return ExitCode::SUCCESS;
                }
            }
        }
    }
}

/// `gpuq hold --until-release` and `gpuq hold -- CMD`: the daemon holds the lease (`POST /hold`).
async fn hold_daemon_side(addr: &str, a: HoldArgs) -> ExitCode {
    let owner = a.name.clone().unwrap_or_else(|| match a.cmd.first() {
        Some(c) => Path::new(c)
            .file_name()
            .map_or_else(|| c.clone(), |f| f.to_string_lossy().into_owned()),
        None => "manual".into(),
    });
    let mut body = match lease_body(
        a.class.as_deref(),
        a.vram.as_deref(),
        &owner,
        Some(false),
        a.card.as_deref(),
        a.cards,
    ) {
        Ok(b) => b,
        Err(e) => {
            say(&e);
            return ExitCode::from(2);
        }
    };
    if let Some(obj) = body.as_object_mut() {
        obj.remove("pid"); // this process is not what the hold lives with
    }
    if a.cmd.is_empty() {
        return match post_hold(addr, &body).await {
            Ok(text) => {
                println!("{text}; `gpuq release --owner {owner}` gives it back");
                ExitCode::SUCCESS
            }
            Err(code) => code,
        };
    }
    let mut child = match Command::new(&a.cmd[0]).args(&a.cmd[1..]).spawn() {
        Ok(c) => c,
        Err(e) => {
            say(&format!("cannot run {}: {e}", a.cmd[0]));
            return ExitCode::from(127);
        }
    };
    if let Some(pid) = child.id() {
        body["pid"] = json!(pid);
        match post_hold(addr, &body).await {
            Ok(text) => say(&format!(
                "{text}, for as long as {} (pid {pid}) runs",
                a.cmd[0]
            )),
            Err(_) => say("running the command without a GPU lease"),
        }
    }
    let mut sigs = Signals::new().ok();
    let status = loop {
        tokio::select! {
            st = child.wait() => break st,
            sig = async {
                match sigs.as_mut() {
                    Some(s) => s.recv().await,
                    None => std::future::pending().await,
                }
            } => {
                // Ctrl-C reaches the command from the terminal; pass on what was sent to us.
                if sig != Signal::SIGINT {
                    if let Some(pid) = child.id() {
                        let _ = kill(Pid::from_raw(pid as i32), sig);
                    }
                }
            }
        }
    };
    match status {
        Ok(st) => match (
            st.code(),
            std::os::unix::process::ExitStatusExt::signal(&st),
        ) {
            (Some(c), _) => ExitCode::from(c as u8),
            (None, Some(sig)) => ExitCode::from(128u8.saturating_add(sig as u8)),
            _ => ExitCode::FAILURE,
        },
        Err(e) => {
            say(&format!("lost the command: {e}"));
            ExitCode::FAILURE
        }
    }
}

/// `POST /hold`; the text says whether it is granted or queued, and why.
async fn post_hold(addr: &str, body: &Value) -> Result<String, ExitCode> {
    match super::client::post_json(addr, "/hold", body).await {
        Ok((_, v)) if v.get("ok").and_then(Value::as_bool) == Some(true) => {
            let h = &v["hold"];
            let what = format!(
                "{}/{}",
                h["class"].as_str().unwrap_or("?"),
                h["owner"].as_str().unwrap_or("?")
            );
            let again = if v["new"] == json!(false) {
                " (already held)"
            } else {
                ""
            };
            Ok(match v["state"].as_str() {
                Some("granted") => format!(
                    "{what} holds the GPU{again} (lease {})",
                    h["lease"].as_str().unwrap_or("?")
                ),
                _ => format!(
                    "{what} is queued{again}: {}",
                    v["why"]
                        .as_str()
                        .filter(|w| !w.is_empty())
                        .unwrap_or("waiting")
                ),
            })
        }
        Ok((_, v)) => {
            say(v.get("error").and_then(Value::as_str).unwrap_or("refused"));
            Err(if v["denied"] == json!(true) {
                ExitCode::from(EX_TEMPFAIL)
            } else {
                ExitCode::FAILURE
            })
        }
        Err(ClientError::Down(_)) => {
            say(&format!("gpuq is not running ({addr})"));
            Err(ExitCode::from(EX_UNAVAILABLE))
        }
        Err(e) => {
            say(&e.to_string());
            Err(ExitCode::FAILURE)
        }
    }
}

/// Exit code when a holder's `deny` refused the lease (sysexits EX_TEMPFAIL: try later).
pub const EX_TEMPFAIL: u8 = 75;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signal_names() {
        for s in ["SIGUSR1", "USR1", "usr1", "sigusr1"] {
            assert_eq!(parse_signal(s), Ok(Signal::SIGUSR1));
        }
        assert_eq!(parse_signal("TERM"), Ok(Signal::SIGTERM));
        assert!(parse_signal("bogus").is_err());
    }
}
