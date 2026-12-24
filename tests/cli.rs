// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 spunwave

//! The `gpuq` command line, run as a real subprocess against an in-process API server.
//! Ported from tests/test_cli.py.

mod support_api;

use std::net::SocketAddr;
use std::process::Stdio;
use std::time::Duration;

use serde_json::Value;
use support_api::*;
use tokio::process::{Child, Command};
use tokio::time::timeout;

const PING: Duration = Duration::from_millis(200);

fn gpuq(addr: SocketAddr, args: &[&str]) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_gpuq"));
    cmd.args(args)
        .env("GPUQ_API", addr.to_string())
        .env("GPUQ_TOKEN", TOKEN)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    cmd
}

struct Done {
    rc: i32,
    out: String,
    err: String,
}

async fn finish(child: Child) -> Done {
    let o = timeout(Duration::from_secs(20), child.wait_with_output())
        .await
        .expect("gpuq did not finish in 20 s")
        .unwrap();
    Done {
        rc: o.status.code().unwrap_or(-1),
        out: String::from_utf8_lossy(&o.stdout).into_owned(),
        err: String::from_utf8_lossy(&o.stderr).into_owned(),
    }
}

async fn run(addr: SocketAddr, args: &[&str]) -> Done {
    finish(gpuq(addr, args).spawn().unwrap()).await
}

/// A port for a listener that is bound later. It is taken below the kernel's ephemeral range
/// (32768 and up), so an outgoing connection cannot grab it before the listener binds it.
/// The check binds without listening: a child forked by another test thread holds a copy of
/// the socket until it execs, and a copy that listened would accept the readiness probes
/// meant for the real listener.
fn free_port() -> u16 {
    use std::sync::atomic::{AtomicU16, Ordering};
    static NEXT: AtomicU16 = AtomicU16::new(0);
    let base = 20_000 + (std::process::id() % 12) as u16 * 1_000;
    loop {
        let port = base + NEXT.fetch_add(1, Ordering::Relaxed) % 1_000;
        let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
        let bound = tokio::net::TcpSocket::new_v4()
            .and_then(|s| s.set_reuseaddr(true).map(|()| s))
            .and_then(|s| s.bind(addr));
        if bound.is_ok() {
            return port;
        }
    }
}

async fn free_addr() -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], free_port()))
}

async fn api() -> TestApi {
    TestApi::start(PING).await
}

#[tokio::test]
async fn run_returns_the_exit_code_of_the_job() {
    let api = api().await;
    let d = run(
        api.addr,
        &["run", "--class", "batch", "--vram", "1G", "--", "true"],
    )
    .await;
    assert_eq!(d.rc, 0, "{}", d.err);
    let d = run(
        api.addr,
        &["run", "--vram", "1G", "--", "sh", "-c", "exit 7"],
    )
    .await;
    assert_eq!(d.rc, 7);
    assert!(status_within(&api.rig, Duration::from_secs(2), |s| s.leases.is_empty()).await);
}

#[tokio::test]
async fn job_killed_by_a_signal_gives_128_plus_it() {
    let api = api().await;
    let d = run(
        api.addr,
        &["run", "--vram", "1G", "--", "sh", "-c", "kill -TERM $$"],
    )
    .await;
    assert_eq!(d.rc, 128 + 15);
}

#[tokio::test]
async fn run_holds_the_lease_while_the_job_runs() {
    let api = api().await;
    let child = gpuq(
        api.addr,
        &[
            "run", "--vram", "1G", "--name", "napper", "--", "sleep", "1",
        ],
    )
    .spawn()
    .unwrap();
    assert!(
        status_within(&api.rig, Duration::from_secs(5), |s| s.leases.iter().any(
            |l| l.name == "napper" && l.pid.is_some() && l.vram.to_string() == "1024MiB"
        ))
        .await
    );
    assert_eq!(finish(child).await.rc, 0);
    assert!(status_within(&api.rig, Duration::from_secs(2), |s| s.leases.is_empty()).await);
}

#[tokio::test]
async fn the_job_sees_its_lease_id_and_a_fresh_yield_file() {
    let api = api().await;
    let script = r#"
        test -n "$GPUQ_LEASE_ID" || exit 11
        test -n "$GPUQ_YIELD_FILE" || exit 12
        test ! -e "$GPUQ_YIELD_FILE" || exit 13
        echo "$GPUQ_LEASE_ID" > "$OUT"
        echo "$GPUQ_YIELD_FILE" >> "$OUT"
    "#;
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("out");
    let mut cmd = gpuq(api.addr, &["run", "--vram", "1G", "--", "sh", "-c", script]);
    cmd.env("OUT", &out);
    let d = finish(cmd.spawn().unwrap()).await;
    assert_eq!(d.rc, 0, "{}", d.err);
    let text = std::fs::read_to_string(&out).unwrap();
    let yield_file = text.lines().nth(1).unwrap();
    assert!(
        !std::path::Path::new(yield_file).exists(),
        "yield file left behind"
    );
}

#[tokio::test]
async fn yieldable_job_gets_the_signal_and_the_file_when_the_llm_needs_the_card() {
    let api = api().await;
    let dir = tempfile::tempdir().unwrap();
    let ready = dir.path().join("ready");
    let script = r#"
        trap 'if [ -e "$GPUQ_YIELD_FILE" ]; then exit 0; else exit 3; fi' USR1
        echo up > "$READY"
        while :; do sleep 0.05; done
    "#;
    let mut cmd = gpuq(
        api.addr,
        &[
            "run",
            "--class",
            "background",
            "--vram",
            "6G",
            "--yieldable",
            "--",
            "sh",
            "-c",
            script,
        ],
    );
    cmd.env("READY", &ready);
    let child = cmd.spawn().unwrap();
    assert!(eventually_exists(&ready).await, "job never started");
    api.rig.card.set_job_vram(6000);
    let chat = api.rig.spawn_chat("big");
    let d = finish(child).await;
    assert_eq!(
        d.rc, 0,
        "job did not see the signal and the file: {}",
        d.err
    );
    assert!(
        d.err.contains("asked to yield: sent SIGUSR1 to"),
        "{}",
        d.err
    );
    api.rig.card.set_job_vram(0);
    assert_eq!(done(chat).await, 200);
}

#[tokio::test]
async fn the_yield_signal_is_configurable() {
    let api = api().await;
    let dir = tempfile::tempdir().unwrap();
    let ready = dir.path().join("ready");
    let script = r#"
        trap 'exit 5' TERM
        echo up > "$READY"
        while :; do sleep 0.05; done
    "#;
    let mut cmd = gpuq(
        api.addr,
        &[
            "run",
            "--class",
            "background",
            "--vram",
            "6G",
            "--yieldable",
            "--yield-signal",
            "term",
            "--",
            "sh",
            "-c",
            script,
        ],
    );
    cmd.env("READY", &ready);
    let child = cmd.spawn().unwrap();
    assert!(eventually_exists(&ready).await);
    api.rig.card.set_job_vram(6000);
    let chat = api.rig.spawn_chat("big");
    let d = finish(child).await;
    assert_eq!(d.rc, 5, "{}", d.err);
    assert!(d.err.contains("sent SIGTERM"), "{}", d.err);
    api.rig.card.set_job_vram(0);
    assert_eq!(done(chat).await, 200);
}

#[tokio::test]
async fn unknown_class_fails_cleanly() {
    let api = api().await;
    let d = run(api.addr, &["run", "--class", "nope", "--", "true"]).await;
    assert_eq!(d.rc, 1);
    assert!(d.err.contains("unknown class 'nope'"), "{}", d.err);
}

#[tokio::test]
async fn class_and_label_run_a_job() {
    let api = api().await;
    let d = run(
        api.addr,
        &[
            "run",
            "--class",
            "interactive",
            "--label",
            "bench x",
            "--vram",
            "1G",
            "--",
            "true",
        ],
    )
    .await;
    assert_eq!(d.rc, 0, "{}", d.err);
    let hist: Vec<String> = api
        .rig
        .status()
        .await
        .history
        .into_iter()
        .map(|h| h.msg)
        .collect();
    assert!(
        hist.iter().any(|m| m.contains("interactive/bench x")),
        "{hist:?}"
    );
}

#[tokio::test]
async fn run_without_a_command_is_a_usage_error() {
    let api = api().await;
    let d = run(api.addr, &["run", "--vram", "1G"]).await;
    assert_eq!(d.rc, 2);
    let d = run(api.addr, &["run", "--vram", "lots", "--", "true"]).await;
    assert_eq!(d.rc, 2);
    assert!(d.err.contains("lots"));
}

#[tokio::test]
async fn status_text_and_json() {
    let api = api().await;
    let d = run(api.addr, &["status"]).await;
    assert_eq!(d.rc, 0, "{}", d.err);
    assert!(d.out.contains("state"), "{}", d.out);
    assert!(d.out.contains("big (ready)"), "{}", d.out);
    assert!(d.out.contains("fake:0"), "{}", d.out);
    assert!(d.out.contains("MiB"), "{}", d.out);
    let d = run(api.addr, &["status", "--json"]).await;
    let st: Value = serde_json::from_str(&d.out).unwrap();
    assert_eq!(st["state"], "llm");
}

#[tokio::test]
async fn status_shows_a_lease() {
    let api = api().await;
    let _lease = api.rig.lease("batch", 2000, true, "shown").await;
    let d = run(api.addr, &["status"]).await;
    assert!(d.out.contains("batch/shown vram=2000MiB"), "{}", d.out);
}

#[tokio::test]
async fn client_reads_token_from_client_file() {
    let api = api().await;
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("gpuq")).unwrap();
    std::fs::write(dir.path().join("gpuq/api-token"), format!("{TOKEN}\n")).unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_gpuq"));
    cmd.args(["run", "--vram", "1G", "--", "true"])
        .env("GPUQ_API", api.addr.to_string())
        .env_remove("GPUQ_TOKEN")
        .env("XDG_STATE_HOME", dir.path())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let d = finish(cmd.spawn().unwrap()).await;
    assert_eq!(d.rc, 0, "{}", d.err);
}

#[tokio::test]
async fn exit_code_69_when_gpuq_is_down() {
    let addr = free_addr().await;
    let d = run(addr, &["status"]).await;
    assert_eq!(d.rc, 69);
    assert!(d.err.contains("not running"), "{}", d.err);
    let d = run(addr, &["run", "--", "true"]).await;
    assert_eq!(d.rc, 69);
    let d = run(addr, &["hold"]).await;
    assert_eq!(d.rc, 69);
}

#[tokio::test]
async fn fallback_runs_the_job_without_gpuq() {
    let addr = free_addr().await;
    let d = run(addr, &["run", "--fallback", "--", "true"]).await;
    assert_eq!(d.rc, 0, "{}", d.err);
    assert!(d.err.contains("without a lease"), "{}", d.err);
    let d = run(addr, &["run", "--fallback", "--", "sh", "-c", "exit 4"]).await;
    assert_eq!(d.rc, 4);
}

#[tokio::test]
async fn hold_keeps_the_card_until_interrupted() {
    let api = api().await;
    let child = gpuq(api.addr, &["hold", "--vram", "1G"]).spawn().unwrap();
    let pid = child.id().unwrap() as i32;
    assert!(
        status_within(&api.rig, Duration::from_secs(5), |s| s
            .leases
            .iter()
            .any(|l| l.name == "manual"))
        .await
    );
    // The lease is granted before the message is printed; give the print a moment.
    tokio::time::sleep(Duration::from_millis(100)).await;
    nix::sys::signal::kill(
        nix::unistd::Pid::from_raw(pid),
        nix::sys::signal::Signal::SIGINT,
    )
    .unwrap();
    let d = finish(child).await;
    assert_eq!(d.rc, 0, "{}", d.err);
    assert!(d.err.contains("holding the GPU as"), "{}", d.err);
    assert!(status_within(&api.rig, Duration::from_secs(2), |s| s.leases.is_empty()).await);
}

#[tokio::test]
async fn run_re_adopts_its_lease_after_gpuq_restarts() {
    let mut api = api().await;
    let dir = tempfile::tempdir().unwrap();
    let ready = dir.path().join("ready");
    let stop = dir.path().join("stop");
    let script = r#"
        echo up > "$READY"
        while [ ! -e "$STOP" ]; do sleep 0.05; done
    "#;
    let mut cmd = gpuq(
        api.addr,
        &[
            "run", "--vram", "1G", "--name", "survivor", "--", "sh", "-c", script,
        ],
    );
    cmd.env("READY", &ready).env("STOP", &stop);
    let child = cmd.spawn().unwrap();
    assert!(eventually_exists(&ready).await);
    let id = api.rig.status().await.leases[0].id.clone();
    api.restart().await;
    assert!(
        status_within(&api.rig, Duration::from_secs(5), |s| s
            .leases
            .iter()
            .any(|l| l.id == id && l.name == "survivor"))
        .await,
        "lease {id} was not re-adopted"
    );
    std::fs::write(&stop, "").unwrap();
    let d = finish(child).await;
    assert_eq!(d.rc, 0, "{}", d.err);
    assert!(d.err.contains("re-adopting"), "{}", d.err);
}

async fn eventually_exists(path: &std::path::Path) -> bool {
    for _ in 0..250 {
        if path.exists() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    false
}

#[tokio::test]
async fn the_daemon_announces_its_yield_signal() {
    // No --yield-signal: the job gets what gpuq announced with the grant.
    let api = TestApi::start_with_yield_signal(PING, "SIGUSR2").await;
    let dir = tempfile::tempdir().unwrap();
    let ready = dir.path().join("ready");
    let script = r#"
        trap 'exit 6' USR2
        echo up > "$READY"
        while :; do sleep 0.05; done
    "#;
    let mut cmd = gpuq(
        api.addr,
        &[
            "run",
            "--class",
            "background",
            "--vram",
            "6G",
            "--yieldable",
            "--",
            "sh",
            "-c",
            script,
        ],
    );
    cmd.env("READY", &ready);
    let child = cmd.spawn().unwrap();
    assert!(eventually_exists(&ready).await);
    api.rig.card.set_job_vram(6000);
    let chat = api.rig.spawn_chat("big");
    let d = finish(child).await;
    assert_eq!(d.rc, 6, "{}", d.err);
    assert!(d.err.contains("sent SIGUSR2"), "{}", d.err);
    api.rig.card.set_job_vram(0);
    assert_eq!(done(chat).await, 200);
}

// ---------------------------------------------------------------------- cards

#[tokio::test]
async fn card_flag_names_the_card_and_the_job_sees_it() {
    let api = api().await;
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("out");
    let mut cmd = gpuq(
        api.addr,
        &[
            "run",
            "--card",
            "gpu0",
            "--vram",
            "1G",
            "--",
            "sh",
            "-c",
            r#"echo "$GPUQ_CARD" > "$OUT""#,
        ],
    );
    cmd.env("OUT", &out);
    let d = finish(cmd.spawn().unwrap()).await;
    assert_eq!(d.rc, 0, "{}", d.err);
    assert_eq!(std::fs::read_to_string(&out).unwrap().trim(), "gpu0");
}

#[tokio::test]
async fn the_card_is_exported_without_the_flag_too() {
    let api = api().await;
    let script = r#"test "$GPUQ_CARD" = gpu0 || exit 9"#;
    let d = run(api.addr, &["run", "--vram", "1G", "--", "sh", "-c", script]).await;
    assert_eq!(d.rc, 0, "{}", d.err);
}

#[tokio::test]
async fn an_unknown_card_exits_1() {
    let api = api().await;
    let d = run(
        api.addr,
        &["run", "--card", "nope", "--vram", "1G", "--", "true"],
    )
    .await;
    assert_eq!(d.rc, 1);
    assert!(d.err.contains("unknown card"), "{}", d.err);
    assert!(d.err.contains("known: gpu0"), "{}", d.err);
    let d = run(api.addr, &["hold", "--card", "nope"]).await;
    assert_eq!(d.rc, 1);
    assert!(d.err.contains("unknown card"), "{}", d.err);
}

#[tokio::test]
async fn an_oversized_vram_request_is_reported() {
    let api = api().await;
    let d = run(api.addr, &["run", "--vram", "25G", "--", "true"]).await;
    assert_eq!(d.rc, 1, "{}", d.err);
    assert!(
        d.err.contains("exceeds") && d.err.contains("usable"),
        "{}",
        d.err
    );
}

#[tokio::test]
async fn status_with_one_card_has_no_card_lines() {
    let api = api().await;
    let d = run(api.addr, &["status"]).await;
    assert_eq!(d.rc, 0, "{}", d.err);
    assert!(!d.out.contains("card "), "{}", d.out);
    assert!(d.out.contains("device"), "{}", d.out);
}

#[tokio::test]
async fn status_with_two_cards_has_a_line_each() {
    let (api, _gpu1) = TestApi::start_two_cards(&[], &[], PING).await;
    let d = run(api.addr, &["status"]).await;
    assert_eq!(d.rc, 0, "{}", d.err);
    let cards: Vec<&str> = d.out.lines().filter(|l| l.starts_with("card ")).collect();
    assert_eq!(cards.len(), 2, "{}", d.out);
    assert!(
        cards[0].contains("gpu0") && cards[0].contains("llm"),
        "{}",
        d.out
    );
    assert!(cards[1].contains("gpu1"), "{}", d.out);
}

#[tokio::test]
async fn a_job_on_gpu1_gets_that_cards_env() {
    let (api, _gpu1) = TestApi::start_two_cards(
        &[("CUDA_VISIBLE_DEVICES", "0")],
        &[("CUDA_VISIBLE_DEVICES", "1")],
        PING,
    )
    .await;
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("out");
    let mut cmd = gpuq(
        api.addr,
        &[
            "run",
            "--card",
            "gpu1",
            "--vram",
            "1G",
            "--",
            "sh",
            "-c",
            r#"echo "$GPUQ_CARD $CUDA_VISIBLE_DEVICES" > "$OUT""#,
        ],
    );
    cmd.env("OUT", &out);
    let d = finish(cmd.spawn().unwrap()).await;
    assert_eq!(d.rc, 0, "{}", d.err);
    assert_eq!(std::fs::read_to_string(&out).unwrap().trim(), "gpu1 1");
}

#[tokio::test]
async fn a_job_on_two_cards_sees_both() {
    let (api, _gpu1) = TestApi::start_two_cards(
        &[("CUDA_VISIBLE_DEVICES", "0")],
        &[("CUDA_VISIBLE_DEVICES", "1")],
        PING,
    )
    .await;
    let dir = tempfile::tempdir().unwrap();
    for flags in [
        &["--card", "gpu0,gpu1"][..],
        &["--cards", "2"],
        &["--card", "all"],
    ] {
        let out = dir.path().join("out");
        let mut args = vec!["run"];
        args.extend_from_slice(flags);
        args.extend_from_slice(&[
            "--vram",
            "1G",
            "--",
            "sh",
            "-c",
            r#"echo "$GPUQ_CARD $CUDA_VISIBLE_DEVICES" > "$OUT""#,
        ]);
        let mut cmd = gpuq(api.addr, &args);
        cmd.env("OUT", &out);
        let d = finish(cmd.spawn().unwrap()).await;
        assert_eq!(d.rc, 0, "{flags:?}: {}", d.err);
        assert_eq!(
            std::fs::read_to_string(&out).unwrap().trim(),
            "gpu0,gpu1 0,1",
            "{flags:?}"
        );
    }
}

#[tokio::test]
async fn card_and_cards_cannot_be_combined() {
    let api = api().await;
    let d = run(
        api.addr,
        &["run", "--card", "gpu0", "--cards", "2", "--", "true"],
    )
    .await;
    assert_eq!(d.rc, 2, "{}", d.err);
    let d = run(api.addr, &["run", "--cards", "0", "--", "true"]).await;
    assert_eq!(d.rc, 2, "{}", d.err);
    let d = run(api.addr, &["run", "--card", "gpu0,", "--", "true"]).await;
    assert_eq!(d.rc, 2, "{}", d.err);
    assert!(d.err.contains("--card"), "{}", d.err);
}

#[tokio::test]
async fn release_ends_a_hold_and_stops_a_run() {
    let api = api().await;
    let hold = gpuq(api.addr, &["hold", "--vram", "1G", "--label", "forgotten"])
        .spawn()
        .unwrap();
    assert!(
        status_within(&api.rig, Duration::from_secs(5), |s| s
            .leases
            .iter()
            .any(|l| l.name == "forgotten"))
        .await
    );
    let d = run(api.addr, &["release", "forgotten"]).await;
    assert_eq!(d.rc, 0, "{}", d.err);
    let d = finish(hold).await;
    assert_eq!(d.rc, 0, "{}", d.err);
    assert!(d.err.contains("released by `gpuq release`"), "{}", d.err);
    // A non-yieldable run gets SIGTERM and does not re-adopt.
    let job = gpuq(
        api.addr,
        &["run", "--vram", "1G", "--name", "job", "--", "sleep", "30"],
    )
    .spawn()
    .unwrap();
    assert!(
        status_within(&api.rig, Duration::from_secs(5), |s| s
            .leases
            .iter()
            .any(|l| l.name == "job"))
        .await
    );
    assert_eq!(run(api.addr, &["release", "job"]).await.rc, 0);
    let d = finish(job).await;
    assert_eq!(d.rc, 128 + 15, "{}", d.err);
    assert!(status_within(&api.rig, Duration::from_secs(2), |s| s.leases.is_empty()).await);
    let d = run(api.addr, &["release", "nobody"]).await;
    assert_eq!(d.rc, 1, "{}", d.err);
}

#[tokio::test]
async fn hold_with_a_command_lasts_as_long_as_the_command() {
    let api = api().await;
    let child = gpuq(
        api.addr,
        &["hold", "--class", "realtime", "--", "sleep", "1"],
    )
    .spawn()
    .unwrap();
    assert!(
        status_within(&api.rig, Duration::from_secs(3), |s| s
            .leases
            .iter()
            .any(|l| l.name == "sleep" && l.class == "realtime"))
        .await
    );
    let d = finish(child).await;
    assert_eq!(d.rc, 0, "{}", d.err);
    assert!(d.err.contains("for as long as sleep"), "{}", d.err);
    assert!(status_within(&api.rig, Duration::from_secs(1), |s| s.leases.is_empty()).await);
}

#[tokio::test]
async fn hold_until_release_returns_at_once_and_release_owner_ends_it() {
    let api = api().await;
    let args = [
        "hold",
        "--class",
        "realtime",
        "--vram",
        "1G",
        "--until-release",
        "--owner",
        "toggle",
    ];
    let d = run(api.addr, &args).await;
    assert_eq!(d.rc, 0, "{}", d.err);
    assert!(d.out.contains("realtime/toggle holds the GPU"), "{}", d.out);
    let d = run(api.addr, &args).await;
    assert_eq!(d.rc, 0, "{}", d.err);
    assert!(d.out.contains("already held"), "{}", d.out);
    assert_eq!(api.rig.status().await.leases.len(), 1);
    let d = run(api.addr, &["status"]).await;
    assert!(
        d.out.contains("until `gpuq release --owner toggle`"),
        "{}",
        d.out
    );
    for _ in 0..2 {
        let d = run(api.addr, &["release", "--owner", "toggle"]).await;
        assert_eq!(d.rc, 0, "{}", d.err);
    }
    assert!(api.rig.status().await.leases.is_empty());
}

/// A pipe nobody reads any more: every write to it fails.
fn closed_pipe() -> Stdio {
    let (reader, writer) = nix::unistd::pipe().unwrap();
    drop(reader);
    Stdio::from(writer)
}

/// The exit code of a command whose output and errors go to a closed pipe.
async fn unread(addr: SocketAddr, args: &[&str]) -> i32 {
    let mut cmd = gpuq(addr, args);
    cmd.stdout(closed_pipe()).stderr(closed_pipe());
    let mut child = cmd.spawn().unwrap();
    timeout(Duration::from_secs(20), child.wait())
        .await
        .expect("gpuq did not finish in 20 s")
        .unwrap()
        .code()
        .unwrap_or(-1)
}

#[tokio::test]
async fn a_closed_pipe_does_not_stop_a_command() {
    let api = api().await;
    for args in [
        &["status"][..],
        &["status", "--json"],
        &["hold", "--vram", "1G", "--until-release", "--owner", "me"],
        &["why", "me"],
        &["release", "--owner", "me"],
    ] {
        assert_eq!(unread(api.addr, args).await, 0, "{args:?}");
    }
    assert!(api.rig.status().await.leases.is_empty());
    assert_eq!(unread(api.addr, &["release", "nobody"]).await, 1);
    let nothing = free_addr().await;
    assert_eq!(unread(nothing, &["status"]).await, 69);
}

#[tokio::test]
async fn a_job_outlives_the_log_gpuq_run_writes_to() {
    let api = api().await;
    let script = r#"trap 'exit 5' USR1; while :; do sleep 0.05; done"#;
    let args = [
        "run",
        "--yieldable",
        "--vram",
        "1G",
        "--name",
        "job",
        "--",
        "sh",
        "-c",
        script,
    ];
    let mut cmd = gpuq(api.addr, &args);
    cmd.stdout(closed_pipe()).stderr(closed_pipe());
    let mut job = cmd.spawn().unwrap();
    assert!(
        status_within(&api.rig, Duration::from_secs(5), |s| !s.leases.is_empty()).await,
        "no lease"
    );
    // gpuq run sends the signal, then says so.
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(run(api.addr, &["release", "job"]).await.rc, 0);
    let st = timeout(Duration::from_secs(10), job.wait()).await.unwrap();
    assert_eq!(st.unwrap().code(), Some(5), "the job stops by itself");
}

#[tokio::test]
async fn release_queued_drops_the_queued_namesake() {
    let api = api().await;
    let job = |script: &str| {
        let args = ["run", "--name", "train", "--", "sh", "-c", script];
        gpuq(api.addr, &args).spawn().unwrap()
    };
    let mut running = job("sleep 30");
    assert!(status_within(&api.rig, Duration::from_secs(5), |s| s.leases.len() == 1).await);
    let queued = job("exit 0");
    assert!(status_within(&api.rig, Duration::from_secs(5), |s| s.queue.len() == 1).await);
    let d = run(api.addr, &["release", "--queued", "train"]).await;
    assert_eq!(d.rc, 0, "{}", d.err);
    assert!(d.out.contains("cancelled queued"), "{}", d.out);
    assert_ne!(finish(queued).await.rc, 0);
    assert_eq!(api.rig.status().await.leases.len(), 1);
    assert!(running.try_wait().unwrap().is_none(), "still running");
    let d = run(api.addr, &["release", "--queued", "train"]).await;
    assert_eq!(d.rc, 1, "{}", d.out);
    assert!(d.err.contains("no queued job"), "{}", d.err);
    for args in [
        &["release", "train", "--queued", "train"][..],
        &["release", "--owner", "train", "--queued", "train"],
        &["release"],
    ] {
        assert_eq!(run(api.addr, args).await.rc, 2, "{args:?}");
    }
}

/// What gpuq 0.6.0 answers to a body without `id` and `owner`.
#[tokio::test]
async fn release_queued_says_that_the_daemon_is_too_old() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let old = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = old.local_addr().unwrap();
    tokio::spawn(async move {
        let (mut c, _) = old.accept().await.unwrap();
        let _ = c.read(&mut [0; 4096]).await;
        let body = r#"{"error":"body must be {\"id\": \"<lease id or name>\"}"}"#;
        let len = body.len();
        let reply = format!("HTTP/1.1 400 Bad Request\r\nContent-Length: {len}\r\n\r\n{body}");
        c.write_all(reply.as_bytes()).await.unwrap();
    });
    let d = run(addr, &["release", "--queued", "train"]).await;
    assert_eq!(d.rc, 1, "{}", d.out);
    assert!(d.err.contains("older than 0.6.1"), "{}", d.err);
}

#[tokio::test]
async fn control_characters_in_names_do_not_reach_the_terminal() {
    let api = api().await;
    let evil = "a\x1b]0;owned\x07\u{9b}31m\u{202e}b\nlease x";
    let bad = |c: char| c != '\n' && (c.is_control() || c == '\u{202e}');
    let mut job = gpuq(api.addr, &["run", "--name", evil, "--", "sleep", "30"])
        .spawn()
        .unwrap();
    assert!(status_within(&api.rig, Duration::from_secs(5), |s| s.leases.len() == 1).await);
    let hold = ["hold", "--until-release", "--owner", evil];
    let d = run(api.addr, &hold).await;
    assert_eq!(d.rc, 0, "{}", d.err);
    assert!(!d.out.chars().any(bad), "{:?}", d.out);
    // The name is asked for as it was given, and found.
    for args in [
        &["status"][..],
        &["status", "--json"],
        &["why", evil],
        &["release", "--owner", evil],
        &["release", evil],
        &["release", evil],
        &["status"],
    ] {
        let d = run(api.addr, args).await;
        let all = d.out + &d.err;
        assert!(!all.chars().any(bad), "{args:?}: {all:?}");
        assert!(all.contains("owned"), "{args:?}: {all:?}");
        assert!(!all.contains("\nlease x"), "{args:?}: {all:?}");
    }
    let _ = timeout(Duration::from_secs(5), job.wait()).await.unwrap();
}
