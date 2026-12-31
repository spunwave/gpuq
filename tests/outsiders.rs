// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 spunwave

//! Programs without a lease that start while a job holds one: their memory is not hidden
//! behind what the job declared and does not use yet, and a job's own memory is never counted
//! twice. The card has 24560 MiB, 50 of them always in use, and a margin of 256.

mod common;

use common::*;
use gpuq::arbiter::{ArbiterError, CardSel, Lease, Vram};
use gpuq::probe::procs::ProcUse;
use tokio::task::JoinHandle;
use tokio::time::{sleep, timeout};

/// In use before any lease.
const DESKTOP: u32 = 900;
/// `gpuq run` of the first and of the second job; the jobs are their children.
const RUN_A: u32 = 1000;
const RUN_B: u32 = 2000;

fn proc(pid: u32, parents: &[u32], vram_mib: u64) -> ProcUse {
    ProcUse {
        pid,
        vram_mib,
        parents: parents.to_vec(),
        lease_id: None,
        traceable: true,
    }
}

fn desktop() -> ProcUse {
    proc(DESKTOP, &[], 500)
}

fn ask(rig: &Rig, mib: u64, pid: Option<u32>) -> JoinHandle<Result<Lease, ArbiterError>> {
    let mut req = request("batch", Vram::Mib(mib), false, "job");
    req.pid = pid;
    let handle = rig.handle.clone();
    tokio::spawn(async move { handle.acquire(req).await })
}

async fn granted(job: JoinHandle<Result<Lease, ArbiterError>>) -> Lease {
    let lease = timeout(secs(20.0), job).await.expect("not granted");
    lease.unwrap().unwrap()
}

/// Whether a job of `mib` is granted now; it does not stay.
async fn fits(rig: &Rig, mib: u64) -> bool {
    let job = ask(rig, mib, Some(3000));
    sleep(secs(1.0)).await;
    let fits = job.is_finished();
    job.abort();
    let _ = job.await;
    sleep(secs(0.2)).await;
    fits
}

/// The largest job that fits is exactly `free`.
async fn assert_free(rig: &Rig, free: u64) {
    assert!(fits(rig, free).await, "{free} MiB should fit");
    assert!(!fits(rig, free + 1).await, "{} MiB should not", free + 1);
}

/// The desktop is up and job A holds 15000 MiB, with nothing of it in use.
async fn rig_with_a() -> (Rig, Lease) {
    let card = FakeCard::default();
    card.set_procs(&[desktop()]);
    let rig = Rig::start_on(card, false, None, |_| {}).await;
    let a = granted(ask(&rig, 15_000, Some(RUN_A))).await;
    (rig, a)
}

/// 24560 - 550 - 15000 - 256
const FREE: u64 = 8754;

#[tokio::test(start_paused = true)]
async fn a_program_that_starts_during_a_lease_is_counted() {
    let (rig, _a) = rig_with_a().await;
    let job = proc(1001, &[RUN_A], 500);
    rig.card.set_procs(&[desktop(), job.clone()]);
    assert_free(&rig, FREE).await;
    rig.card
        .set_procs(&[desktop(), job.clone(), proc(5000, &[], 1500)]);
    assert_free(&rig, FREE - 1500).await;
    // A waiting job gets its turn when the program ends.
    let waits = ask(&rig, FREE, Some(3000));
    sleep(secs(1.0)).await;
    assert!(!waits.is_finished());
    rig.card.set_procs(&[desktop(), job]);
    drop(granted(waits).await);
}

#[tokio::test(start_paused = true)]
async fn a_job_that_grows_to_what_it_declared_changes_nothing() {
    let (rig, _a) = rig_with_a().await;
    for used in [1, 500, 7000, 15_000] {
        rig.card.set_procs(&[desktop(), proc(1001, &[RUN_A], used)]);
        assert_free(&rig, FREE).await;
    }
}

#[tokio::test(start_paused = true)]
async fn a_job_over_what_it_declared_counts_for_what_it_uses() {
    let (rig, _a) = rig_with_a().await;
    let _b = granted(ask(&rig, 4000, Some(RUN_B))).await;
    // A is 2000 over; B still has 3500 to take.
    rig.card.set_procs(&[
        desktop(),
        proc(1001, &[RUN_A], 17_000),
        proc(2001, &[RUN_B], 500),
    ]);
    assert_free(&rig, FREE - 4000 - 2000).await;
}

#[tokio::test(start_paused = true)]
async fn child_processes_belong_to_their_job() {
    let (rig, a) = rig_with_a().await;
    // Below the job, and detached from it with only the lease id left to tell.
    let mut detached = proc(1003, &[], 3000);
    detached.lease_id = Some(a.id().to_owned());
    rig.card.set_procs(&[
        desktop(),
        proc(1001, &[RUN_A], 500),
        proc(1002, &[1001, RUN_A], 4000),
        detached,
    ]);
    assert_free(&rig, FREE).await;
}

#[tokio::test(start_paused = true)]
async fn two_leases_and_a_program_without_one() {
    let (rig, _a) = rig_with_a().await;
    let _b = granted(ask(&rig, 4000, Some(RUN_B))).await;
    let jobs = [
        desktop(),
        proc(1001, &[RUN_A], 9000),
        proc(2001, &[RUN_B], 500),
    ];
    rig.card.set_procs(&jobs);
    assert_free(&rig, FREE - 4000).await;
    let mut all = jobs.to_vec();
    all.push(proc(5000, &[], 1500));
    rig.card.set_procs(&all);
    assert_free(&rig, FREE - 4000 - 1500).await;
}

#[tokio::test(start_paused = true)]
async fn a_lease_that_shows_no_process_is_counted_as_before() {
    let (rig, _a) = rig_with_a().await;
    // The job runs in a service or a container: its memory looks like that of a stranger.
    rig.card.set_procs(&[desktop(), proc(5000, &[], 9000)]);
    assert_free(&rig, FREE).await;
    // Also when another lease does show its process.
    let _b = granted(ask(&rig, 4000, Some(RUN_B))).await;
    rig.card
        .set_procs(&[desktop(), proc(5000, &[], 9000), proc(2001, &[RUN_B], 500)]);
    assert_free(&rig, FREE - 4000).await;
}

#[tokio::test(start_paused = true)]
async fn a_process_that_cannot_be_traced_is_not_counted() {
    let (rig, _a) = rig_with_a().await;
    let mut container = proc(5000, &[], 6000);
    container.traceable = false;
    rig.card
        .set_procs(&[desktop(), proc(1001, &[RUN_A], 500), container]);
    assert_free(&rig, FREE).await;
}

#[tokio::test(start_paused = true)]
async fn without_the_use_of_each_process_nothing_changes() {
    let (rig, _a) = rig_with_a().await;
    rig.card
        .set_procs(&[desktop(), proc(1001, &[RUN_A], 500), proc(5000, &[], 1500)]);
    rig.card.lock().procs = None;
    assert_free(&rig, FREE).await;
    // What the card itself says still counts.
    rig.card.set_job_vram(20_000);
    assert_free(&rig, 24_560 - 20_050 - 256).await;
}

#[tokio::test(start_paused = true)]
async fn a_program_from_before_the_lease_is_counted_once() {
    let (rig, _a) = rig_with_a().await;
    let job = proc(1001, &[RUN_A], 500);
    // The desktop came back under another pid: still in the baseline.
    rig.card.set_procs(&[proc(901, &[], 500), job.clone()]);
    assert_free(&rig, FREE).await;
    // It grew by 700.
    rig.card.set_procs(&[proc(901, &[], 1200), job]);
    assert_free(&rig, FREE - 700).await;
}

#[tokio::test(start_paused = true)]
async fn memory_two_processes_share_is_counted_once() {
    let (rig, _a) = rig_with_a().await;
    // The desktop shows a 2000 MiB buffer of the job as its own too.
    rig.card
        .set_procs(&[proc(DESKTOP, &[], 2500), proc(1001, &[RUN_A], 15_000)]);
    rig.card.set_job_vram(15_500);
    assert_free(&rig, FREE).await;
}

#[tokio::test(start_paused = true)]
async fn memory_of_the_asking_program_is_not_counted_against_it() {
    let (rig, _a) = rig_with_a().await;
    // A server that already uses 1000 MiB asks for a lease that covers them.
    rig.card
        .set_procs(&[desktop(), proc(1001, &[RUN_A], 500), proc(3000, &[], 1000)]);
    assert_free(&rig, FREE).await;
}

#[tokio::test(start_paused = true)]
async fn a_yield_makes_no_room_for_what_a_program_without_a_lease_took() {
    let (rig, _a) = rig_with_a().await;
    let req = {
        let mut r = request("batch", Vram::Mib(4000), true, "low");
        r.pid = Some(RUN_B);
        r
    };
    let low = rig.handle.acquire(req).await.unwrap();
    rig.card.set_procs(&[
        desktop(),
        proc(1001, &[RUN_A], 500),
        proc(2001, &[RUN_B], 500),
        proc(5000, &[], 1500),
    ]);
    // A job for any card only asks for a yield that makes enough room.
    let ask_any = |mib| {
        let mut r = request("interactive", Vram::Mib(mib), false, "big");
        r.card = CardSel::Any;
        let handle = rig.handle.clone();
        tokio::spawn(async move { handle.acquire(r).await })
    };
    // Without `low` 7254 MiB would be free: no use in stopping it for more.
    let big = ask_any(7255);
    sleep(secs(1.0)).await;
    assert!(!big.is_finished());
    assert!(!low.yield_requested());
    big.abort();
    let fits = ask_any(7254);
    rig.wait_for(|_, _| low.yield_requested()).await;
    fits.abort();
}
