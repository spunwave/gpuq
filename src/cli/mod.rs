// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 spunwave

//! The `gpuq` command line: the daemon, and clients that talk to its control API.
//!
//! ```text
//! gpuq setup [--system] [--dry-run] [--remove [--purge]]
//! gpuq daemon [-c config] [-v]
//! gpuq check-config [-c config] [--strict] [--watch]
//! gpuq status [--json]
//! gpuq top [-n SECS]
//! gpuq run [--class C] [--label TEXT] [--vram 8G|all] [--card NAME|LIST|all|any | --cards N] [--yieldable] [--fallback] [--name N] -- cmd ...
//! gpuq hold [--class C] [--label TEXT] [--vram all] [--card NAME|LIST|all|any | --cards N] [--name N]
//! gpuq desktop [status [--json] | release [--force] | restore [--hold SECS]]
//! ```
//!
//! Clients find the daemon through `GPUQ_API` (default `127.0.0.1:9390`) and exit with 69
//! when nothing answers there.

#[macro_use]
mod out;
mod bird;
mod client;
mod daemon;
mod desktop;
mod run;
mod setup;
mod status;
mod top;

use std::io::Write;
use std::path::PathBuf;
use std::process::ExitCode;

use clap::{CommandFactory, Parser, Subcommand};
use serde_json::json;

use crate::arbiter::Vram;

/// Exit code (EX_UNAVAILABLE) when gpuq is not running.
pub const EX_UNAVAILABLE: u8 = 69;

/// Where the control API is unless the config, `--api` or `GPUQ_API` says otherwise.
const DEFAULT_API: &str = "127.0.0.1:9390";

#[derive(Parser)]
#[command(
    name = "gpuq",
    version = env!("GPUQ_VERSION"),
    about = "GPU scheduler for Linux",
    long_about = "GPU scheduler for Linux. Programs request a GPU through gpuq, which grants it \
by priority class and available VRAM. To free a card, gpuq can signal running jobs, stop and \
start services, and unload models from LLM servers.",
    after_long_help = "Files:\n  \
/etc/gpuq/config.toml            system configuration\n  \
~/.config/gpuq/config.toml       user configuration, read when the system one is missing\n  \
~/.local/state/gpuq/api-token    API token the daemon generates when none is configured\n\n\
Environment:\n  \
GPUQ_API    address of the control API, used by the client commands\n  \
GPUQ_TOKEN  API token, before [api] token_file, [api] token and the state file\n  \
GPUQ_LOG    log filter for the daemon, e.g. debug or gpuq=trace (RUST_LOG also works)\n\n\
Jobs started by `gpuq run` get GPUQ_LEASE_ID, GPUQ_YIELD_FILE and GPUQ_CARD.\n\n\
Documentation: https://github.com/spunwave/gpuq"
)]
struct Cli {
    /// Address of the gpuq control API (default: $GPUQ_API, else 127.0.0.1:9390).
    #[arg(long, global = true, value_name = "HOST:PORT")]
    api: Option<String>,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Set gpuq up: write a config, start the service, check that you can run jobs. For you
    /// alone, or as root for every user of the machine. Safe to run again, also after an
    /// upgrade.
    Setup(setup::SetupArgs),
    /// Run the daemon.
    Daemon {
        /// Config file (default: search the usual places).
        #[arg(short, long)]
        config: Option<PathBuf>,
        /// Log at debug level (GPUQ_LOG overrides it).
        #[arg(short, long)]
        verbose: bool,
    },
    /// Load and validate the config, then exit.
    CheckConfig {
        /// Config file (default: search the usual places).
        #[arg(short, long)]
        config: Option<PathBuf>,
        /// Also fail when the VRAM probe does not work.
        #[arg(long)]
        strict: bool,
        /// Also list the running programs each [[watch]] rule matches now.
        #[arg(long)]
        watch: bool,
    },
    /// Show the arbiter state, leases and queue.
    Status {
        /// Print the state as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Run a command under a GPU lease.
    Run(run::RunArgs),
    /// Hold a lease until Ctrl-C.
    Hold(run::HoldArgs),
    /// End someone's lease (by lease id, or by name when only one lease has it), or drop a
    /// queued job by name. Its `gpuq run` asks the job to stop.
    ///
    /// When a running and a queued job have the same name, the running one ends and the queued
    /// one stays; --queued drops the queued one instead.
    Release {
        /// Lease id (from `gpuq status`) or name.
        #[arg(
            required_unless_present_any = ["owner", "queued"],
            conflicts_with_all = ["owner", "queued"]
        )]
        lease: Option<String>,
        /// Drop the queued job NAME. Never ends a running job, even one with the same name.
        #[arg(long, value_name = "NAME", conflicts_with = "owner")]
        queued: Option<String>,
        /// End whatever NAME holds (a `gpuq hold --owner NAME`, or the lease named NAME).
        /// Nothing held is not an error.
        #[arg(long, value_name = "NAME")]
        owner: Option<String>,
    },
    /// List the processes using VRAM on each card and the lease each belongs to, so GPU use
    /// without a lease shows up. Scans once, when asked.
    Procs {
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// Show the status live in the terminal, and end leases, hold the card, list processes
    /// or reload from there (press ? for the keys).
    Top {
        /// Seconds between refreshes.
        #[arg(short = 'n', long, default_value_t = 1.0, value_name = "SECS")]
        interval: f64,
    },
    /// Explain a lease or queued job: what it holds or waits for, and why.
    Why {
        /// Lease id, name or class.
        who: String,
    },
    /// Re-read the config and apply classes and scheduling settings without a restart
    /// (the same as SIGHUP). Says which changes need a restart.
    Reload,
    /// Show or change what gpuq does with the desktop ([desktop] in the config).
    Desktop {
        #[command(subcommand)]
        action: Option<desktop::Action>,
    },
    /// Print the processes that hold a card as JSON (run by the daemon through `elevate`).
    #[command(hide = true)]
    ScanDrm {
        #[arg(long, default_value = "/sys/bus/pci/devices")]
        sysfs: PathBuf,
        #[arg(long)]
        pci: String,
    },
}

/// The clap command, used to generate the man pages and shell completions.
pub fn command() -> clap::Command {
    Cli::command()
}

pub fn main() -> ExitCode {
    let cli = Cli::try_parse().unwrap_or_else(|e| {
        if e.kind() == clap::error::ErrorKind::DisplayVersion {
            if let Some(bird) = bird::greeting(e.to_string().trim_end()) {
                let _ = std::io::stdout().write_all(bird.as_bytes());
                std::process::exit(0);
            }
        }
        e.exit()
    });
    let api = cli
        .api
        .or_else(|| std::env::var("GPUQ_API").ok().filter(|v| !v.is_empty()))
        .unwrap_or_else(|| DEFAULT_API.to_owned());
    let code = match cli.cmd {
        Cmd::Setup(args) => setup::setup(args),
        Cmd::Daemon { config, verbose } => daemon::run_daemon(config, verbose),
        Cmd::CheckConfig {
            config,
            strict,
            watch,
        } => daemon::check_config(config, strict, watch),
        Cmd::Status { json } => block_on(status::status(&api, json)),
        Cmd::Run(args) => block_on(run::run(&api, args)),
        Cmd::Hold(args) => block_on(run::hold(&api, args)),
        Cmd::Release {
            lease,
            owner,
            queued,
        } => match (owner, queued) {
            (Some(o), _) => block_on(simple(&api, "/release", json!({ "owner": o }))),
            (_, Some(q)) => block_on(release_queued(&api, &q)),
            _ => block_on(simple(&api, "/release", json!({ "id": lease }))),
        },
        Cmd::Reload => block_on(simple(&api, "/reload", json!({}))),
        Cmd::Why { who } => block_on(status::why(&api, &who)),
        Cmd::Procs { json } => block_on(status::procs(&api, json)),
        Cmd::Top { interval } => top::top(&api, interval),
        Cmd::Desktop { action } => block_on(desktop::desktop(&api, action)),
        Cmd::ScanDrm { sysfs, pci } => desktop::scan_drm(&sysfs, &pci),
    };
    if out::failed() {
        return ExitCode::FAILURE;
    }
    code
}

fn block_on(fut: impl std::future::Future<Output = ExitCode>) -> ExitCode {
    match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt.block_on(fut),
        Err(e) => {
            say(&format!("cannot start the runtime: {e}"));
            ExitCode::FAILURE
        }
    }
}

/// POST a small request and print its `message`, or its error.
async fn simple(addr: &str, path: &str, body: serde_json::Value) -> ExitCode {
    said(addr, client::post_json(addr, path, &body).await)
}

/// `gpuq release --queued NAME`.
async fn release_queued(addr: &str, name: &str) -> ExitCode {
    said(addr, client::drop_queued(addr, name).await)
}

fn said(
    addr: &str,
    reply: Result<(hyper::StatusCode, serde_json::Value), client::ClientError>,
) -> ExitCode {
    match reply {
        Ok((_, v)) if v.get("ok").and_then(serde_json::Value::as_bool) == Some(true) => {
            outln!(
                "{}",
                v.get("message").and_then(|m| m.as_str()).unwrap_or("ok")
            );
            ExitCode::SUCCESS
        }
        Ok((_, v)) => {
            say(v.get("error").and_then(|m| m.as_str()).unwrap_or("refused"));
            ExitCode::FAILURE
        }
        Err(client::ClientError::Down(_)) => not_running(addr),
        Err(e) => {
            say(&e.to_string());
            ExitCode::FAILURE
        }
    }
}

/// Report that nothing answers at `addr`, with the command to run next.
fn not_running(addr: &str) -> ExitCode {
    say(&format!("gpuq is not running ({addr})"));
    say(&setup::not_running_hint(addr));
    ExitCode::from(EX_UNAVAILABLE)
}

/// A line on stderr. Like [`out::print`], it goes on when nobody reads it: `gpuq run` must not
/// die, and take its job along, because the log it writes to is gone.
fn say(msg: &str) {
    let line = format!("gpuq: {}\n", crate::text::lines(msg));
    let _ = std::io::stderr().write_all(line.as_bytes());
}

/// `8G`, `3000M`, `512` (MiB) or `all`; see [`crate::config::parse_vram`].
pub fn parse_vram(s: &str) -> Result<Vram, String> {
    crate::config::parse_vram(s).map_err(|e| e.to_string())
}

/// The request value for `vram_mib`: -1 means the whole card.
fn vram_mib_json(v: Vram) -> i64 {
    match v {
        Vram::WholeCard => -1,
        Vram::Mib(m) => i64::try_from(m).unwrap_or(i64::MAX),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn units() {
        assert_eq!(parse_vram("8G"), Ok(Vram::Mib(8192)));
        assert_eq!(parse_vram("8GiB"), Ok(Vram::Mib(8192)));
        assert_eq!(parse_vram("8gb"), Ok(Vram::Mib(8192)));
        assert_eq!(parse_vram("1.5g"), Ok(Vram::Mib(1536)));
        assert_eq!(parse_vram("3000M"), Ok(Vram::Mib(3000)));
        assert_eq!(parse_vram("3000mib"), Ok(Vram::Mib(3000)));
        assert_eq!(parse_vram("512"), Ok(Vram::Mib(512)));
        assert_eq!(parse_vram(" 512 "), Ok(Vram::Mib(512)));
        assert_eq!(parse_vram("ALL"), Ok(Vram::WholeCard));
    }

    #[test]
    fn garbage() {
        for bad in ["lots", "", "g", "-1", "8x", "nan", "1.5.2g"] {
            assert!(parse_vram(bad).is_err(), "{bad:?} should not parse");
        }
    }
}
