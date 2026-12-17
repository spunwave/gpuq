// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 spunwave

//! Control API over a real socket, in front of the arbiter and the in-memory fakes.
//! Ported from tests/test_api.py. Real time (sockets), with a short ping interval.

mod support_api;

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use gpuq::api::{Api, StatusExtra};
use gpuq::arbiter;
use gpuq::probe::{ProbeError, VramProbe, VramReading};
use serde_json::{json, Value};
use support_api::*;
use tokio::net::TcpListener;
use tokio::sync::oneshot;
use tokio::time::{sleep, timeout};

const PING: Duration = Duration::from_millis(150);

async fn api() -> TestApi {
    TestApi::start(PING).await
}

#[tokio::test]
async fn lease_released_when_connection_closes() {
    let api = api().await;
    let mut ev = api
        .lease_ok(json!({"class": "batch", "vram_mib": 1000, "name": "api"}))
        .await;
    let seen: Vec<_> = ev
        .until("granted")
        .await
        .iter()
        .map(|v| v["event"].as_str().unwrap().to_owned())
        .filter(|e| e != "ping")
        .collect();
    assert_eq!(seen, ["queued", "granted"]);
    assert_eq!(api.rig.status().await.leases.len(), 1);
    let t = Instant::now();
    ev.close();
    assert!(
        status_within(&api.rig, PING * 3, |s| s.leases.is_empty()).await,
        "lease still held {:?} after the client left",
        t.elapsed()
    );
}

#[tokio::test]
async fn yield_event_is_sent_to_a_yieldable_lease() {
    let api = api().await;
    let mut ev = api
        .lease_ok(json!({"class": "batch", "vram_mib": 1000, "yieldable": true, "name": "api"}))
        .await;
    ev.granted().await;
    let chat = api.rig.spawn_chat("big");
    ev.until("yield").await;
    ev.close();
    assert_eq!(done(chat).await, 200);
}

#[tokio::test]
async fn yield_is_sent_once() {
    let api = api().await;
    let mut ev = api
        .lease_ok(json!({"class": "batch", "vram_mib": 1000, "yieldable": true}))
        .await;
    ev.granted().await;
    let chat = api.rig.spawn_chat("big");
    ev.until("yield").await;
    // Several pings later there is still no second yield.
    for _ in 0..3 {
        assert_eq!(ev.event().await, "ping");
    }
    ev.close();
    assert_eq!(done(chat).await, 200);
}

#[tokio::test]
async fn lease_is_released_promptly_when_client_vanishes_after_a_yield() {
    let api = api().await;
    let mut ev = api
        .lease_ok(json!({"class": "batch", "vram_mib": 1000, "yieldable": true, "name": "api"}))
        .await;
    ev.granted().await;
    let chat = api.rig.spawn_chat("big");
    ev.until("yield").await;
    ev.close();
    assert!(status_within(&api.rig, PING * 3, |s| s.leases.is_empty()).await);
    assert_eq!(done(chat).await, 200);
}

#[tokio::test]
async fn unknown_class_is_rejected() {
    let api = api().await;
    let (status, body) = api.post_raw(r#"{"class": "nope", "vram_mib": 100}"#).await;
    assert_eq!(status, 400);
    assert_eq!(
        body["error"],
        "unknown class 'nope'; known: realtime, llm, interactive, background, batch"
    );
    assert!(api.rig.status().await.leases.is_empty());
}

#[tokio::test]
async fn label_is_accepted_as_the_lease_name() {
    let api = api().await;
    let ev = api
        .lease_ok(json!({"class": "interactive", "vram_mib": 1000, "label": "face-find bench"}))
        .await;
    api.rig.wait_for(|st, _| st.leases.len() == 1).await;
    let st = api.rig.status().await;
    assert_eq!(st.leases[0].class, "interactive");
    assert_eq!(st.leases[0].name, "face-find bench");
    drop(ev);
    api.rig.wait_for(|st, _| st.leases.is_empty()).await;
}

#[tokio::test]
async fn malformed_request_is_rejected() {
    let api = api().await;
    for raw in [
        "not json",
        r#"{"vram_mib": "lots"}"#,
        r#"{"vram_mib": -5}"#,
        r#"{"vram": "lots"}"#,
        r#"{"vram": true}"#,
        r#"{"class": 3}"#,
        r#"{"yieldable": "yes"}"#,
        r#"{"pid": "x"}"#,
        "[1, 2]",
        "",
    ] {
        let (status, body) = api.post_raw(raw).await;
        assert_eq!(status, 400, "{raw:?}");
        assert!(
            body["error"]
                .as_str()
                .unwrap()
                .starts_with("bad lease request: "),
            "{raw:?}: {body}"
        );
    }
}

#[tokio::test]
async fn status_endpoint() {
    let api = api().await;
    let (code, text) = api.get("/status").await;
    assert_eq!(code, 200);
    let st: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(st["state"], "llm");
    assert_eq!(st["device"], "fake:0");
    assert_eq!(st["backend"]["models"][0]["model"], "big");
    assert!(st["vram"]["total_mib"].as_u64().unwrap() > 0);
    assert!(st["leases"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn healthz_and_unknown_routes() {
    let api = api().await;
    assert_eq!(api.get("/healthz").await, (200, "ok".to_owned()));
    assert_eq!(api.get("/nope").await.0, 404);
    assert_eq!(api.get("/lease").await.0, 405);
}

#[tokio::test]
async fn vram_strings_and_whole_card() {
    let api = api().await;
    let mut ev = api
        .lease_ok(json!({"class": "batch", "vram": "6G", "name": "str"}))
        .await;
    ev.granted().await;
    let st = api.rig.status().await;
    assert_eq!(st.leases[0].vram.to_string(), "6144MiB");
    assert_eq!(st.leases[0].name, "str");
    ev.close();
    assert!(status_within(&api.rig, PING * 3, |s| s.leases.is_empty()).await);

    let mut ev = api
        .lease_ok(json!({"class": "batch", "vram": "all", "pid": 4242}))
        .await;
    ev.granted().await;
    let st = api.rig.status().await;
    assert_eq!(st.leases[0].vram.to_string(), "all");
    assert_eq!(st.leases[0].pid, Some(4242));
    ev.close();

    let mut ev = api.lease_ok(json!({"vram_mib": -1})).await;
    ev.granted().await;
    assert_eq!(api.rig.status().await.leases[0].class, "batch");
}

#[tokio::test]
async fn pings_arrive_while_queued_and_while_holding() {
    let api = api().await;
    let mut first = api
        .lease_ok(json!({"vram_mib": 1000, "name": "first"}))
        .await;
    first.granted().await;
    // The whole card cannot be granted next to the first lease, so this one waits.
    let mut second = api.lease_ok(json!({"vram": "all", "name": "second"})).await;
    assert_eq!(second.event().await, "queued");
    let t = Instant::now();
    assert_eq!(second.event().await, "ping");
    assert_eq!(second.event().await, "ping");
    assert!(
        t.elapsed() >= PING,
        "pings came too fast: {:?}",
        t.elapsed()
    );
    assert!(t.elapsed() < PING * 6);
    first.close();
    let seen = second.until("granted").await;
    assert_eq!(seen.last().unwrap()["event"], "granted");
    // And pings keep coming while holding.
    assert_eq!(second.event().await, "ping");
    assert_eq!(second.event().await, "ping");
}

#[tokio::test]
async fn client_leaving_while_queued_leaves_the_queue() {
    let api = api().await;
    let mut first = api
        .lease_ok(json!({"vram_mib": 1000, "name": "first"}))
        .await;
    first.granted().await;
    let mut second = api.lease_ok(json!({"vram": "all", "name": "second"})).await;
    assert_eq!(second.event().await, "queued");
    assert!(status_within(&api.rig, Duration::from_secs(2), |s| s.queue.len() == 1).await);
    second.close();
    assert!(
        status_within(&api.rig, PING * 3, |s| s.queue.is_empty()).await,
        "waiter still queued after the client left"
    );
    assert_eq!(api.rig.status().await.leases.len(), 1);
}

#[tokio::test]
async fn resumed_lease_keeps_its_id() {
    let api = api().await;
    let mut ev = api
        .lease_ok(json!({"class": "batch", "vram_mib": 1000, "name": "old", "resume_id": "abc123"}))
        .await;
    assert_eq!(ev.granted().await, "abc123");
    let st = api.rig.status().await;
    assert_eq!(st.leases.len(), 1);
    assert_eq!(st.leases[0].id, "abc123");
    ev.close();
    assert!(status_within(&api.rig, PING * 3, |s| s.leases.is_empty()).await);
}

#[tokio::test]
async fn open_leases_are_released_when_the_server_stops() {
    let mut api = api().await;
    let mut ev = api.lease_ok(json!({"vram_mib": 1000})).await;
    ev.granted().await;
    api.stop().await;
    assert!(status_within(&api.rig, Duration::from_secs(1), |s| s.leases.is_empty()).await);
    assert!(ev.next().await.is_none() || ev.next().await.is_none());
}

/// With a ping a minute away, the disconnect must still be noticed through the socket itself.
#[tokio::test]
async fn disconnect_is_noticed_between_pings() {
    let api = TestApi::start(Duration::from_secs(60)).await;
    let mut held = api.lease_ok(json!({"vram_mib": 1000})).await;
    held.granted().await;
    let mut queued = api.lease_ok(json!({"vram": "all"})).await;
    assert_eq!(queued.event().await, "queued");
    assert!(status_within(&api.rig, Duration::from_secs(2), |s| s.queue.len() == 1).await);
    queued.close();
    assert!(status_within(&api.rig, Duration::from_secs(1), |s| s.queue.is_empty()).await);
    held.close();
    assert!(status_within(&api.rig, Duration::from_secs(1), |s| s.leases.is_empty()).await);
}

// ---------------------------------------------------------------------- cards

#[tokio::test]
async fn a_single_card_grant_names_the_card_and_has_an_empty_env() {
    let api = api().await;
    let mut ev = api.lease_ok(json!({"vram_mib": 1000})).await;
    let granted = ev.until("granted").await.pop().unwrap();
    assert_eq!(granted["card"], "gpu0", "{granted}");
    assert_eq!(granted["env"], json!({}), "{granted}");
    ev.close();
    let mut ev = api
        .lease_ok(json!({"vram_mib": 1000, "card": "gpu0"}))
        .await;
    assert_eq!(ev.until("granted").await.pop().unwrap()["card"], "gpu0");
    ev.close();
    let mut ev = api.lease_ok(json!({"vram_mib": 1000, "card": null})).await;
    assert_eq!(ev.until("granted").await.pop().unwrap()["card"], "gpu0");
}

#[tokio::test]
async fn unknown_card_is_a_400_listing_the_known_ones() {
    let (api, _) = TestApi::start_two_cards(&[], &[], PING).await;
    let r = client()
        .post(api.url("/lease"))
        .body(json!({"card": "x"}).to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 400);
    let v: Value = r.json().await.unwrap();
    assert_eq!(v["error"], "unknown card 'x'; known: gpu0, gpu1");
    assert!(api.rig.status().await.queue.is_empty());
}

#[tokio::test]
async fn any_without_a_steerable_card_is_a_400() {
    let (two, _) = TestApi::start_two_cards(&[], &[], PING).await;
    let r = client()
        .post(two.url("/lease"))
        .body(json!({"card": "any"}).to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 400);
    let v: Value = r.json().await.unwrap();
    assert!(
        v["error"].as_str().unwrap().contains("visible_devices"),
        "{v}"
    );
    // With one card there is nothing to steer, so "any" is fine.
    let single = api().await;
    let mut ev = single.lease_ok(json!({"card": "any"})).await;
    assert_eq!(ev.until("granted").await.pop().unwrap()["card"], "gpu0");
}

#[tokio::test]
async fn card_must_be_a_name() {
    let api = api().await;
    let (status, v) = api.post_raw(r#"{"card": 3}"#).await;
    assert_eq!(status, 400);
    assert!(v["error"].as_str().unwrap().contains("card"), "{v}");
    let (status, _) = api.post_raw(r#"{"card": ""}"#).await;
    assert_eq!(status, 400);
}

#[tokio::test]
async fn a_lease_pinned_to_gpu1_is_granted_there_with_its_env() {
    let (api, _gpu1) = TestApi::start_two_cards(
        &[("CUDA_VISIBLE_DEVICES", "0")],
        &[("CUDA_VISIBLE_DEVICES", "1")],
        PING,
    )
    .await;
    let mut ev = api
        .lease_ok(json!({"vram_mib": 1000, "card": "gpu1"}))
        .await;
    let granted = ev.until("granted").await.pop().unwrap();
    assert_eq!(granted["card"], "gpu1", "{granted}");
    assert_eq!(
        granted["env"],
        json!({"CUDA_VISIBLE_DEVICES": "1"}),
        "{granted}"
    );
    let st = api.rig.status().await;
    assert_eq!(st.leases[0].card, "gpu1");
    // Re-adopting with the same card keeps it there.
    let id = granted["id"].as_str().unwrap().to_owned();
    ev.close();
    let mut again = api
        .lease_ok(json!({"vram_mib": 1000, "card": "gpu1", "resume_id": id}))
        .await;
    assert_eq!(again.until("granted").await.pop().unwrap()["card"], "gpu1");
}

// ---------------------------------------------------------------------- several cards

async fn two_steerable() -> TestApi {
    TestApi::start_two_cards(
        &[("CUDA_VISIBLE_DEVICES", "0")],
        &[("CUDA_VISIBLE_DEVICES", "1")],
        PING,
    )
    .await
    .0
}

#[tokio::test]
async fn a_lease_on_two_cards_names_both_and_merges_their_env() {
    let api = two_steerable().await;
    for body in [
        json!({"vram": "1G", "cards": ["gpu0", "gpu1"]}),
        json!({"vram": "1G", "card": "gpu0,gpu1"}),
        json!({"vram": "1G", "card": "all"}),
        json!({"vram": "1G", "card_count": 2}),
    ] {
        let mut ev = api.lease_ok(body.clone()).await;
        let g = ev.until("granted").await.pop().unwrap();
        assert_eq!(g["card"], "gpu0,gpu1", "{body}: {g}");
        assert_eq!(g["cards"], json!(["gpu0", "gpu1"]), "{body}: {g}");
        assert_eq!(
            g["env"],
            json!({"CUDA_VISIBLE_DEVICES": "0,1"}),
            "{body}: {g}"
        );
        let st = api.rig.status().await;
        assert_eq!(st.leases[0].cards, ["gpu0", "gpu1"]);
        ev.close();
        assert!(
            status_within(&api.rig, Duration::from_secs(5), |st| st.leases.is_empty()).await,
            "{body}: lease not released"
        );
    }
}

#[tokio::test]
async fn old_style_bodies_keep_working() {
    let api = two_steerable().await;
    // A single name: exactly that card, `cards` has just it.
    let mut ev = api
        .lease_ok(json!({"vram_mib": 1000, "card": "gpu1"}))
        .await;
    let g = ev.until("granted").await.pop().unwrap();
    assert_eq!(g["card"], "gpu1");
    assert_eq!(g["cards"], json!(["gpu1"]));
    ev.close();
    // No card at all: any card with room, here gpu1 (gpu0 holds the LLM).
    let mut ev = api.lease_ok(json!({"vram_mib": 1000})).await;
    let g = ev.until("granted").await.pop().unwrap();
    assert_eq!(g["card"], "gpu1", "{g}");
    ev.close();
    // "primary" still means the first card.
    let mut ev = api
        .lease_ok(json!({"vram_mib": 1000, "card": "primary"}))
        .await;
    assert_eq!(ev.until("granted").await.pop().unwrap()["card"], "gpu0");
}

#[tokio::test]
async fn bad_multi_card_bodies_are_400() {
    let api = two_steerable().await;
    for (body, needle) in [
        (r#"{"card": "gpu0", "cards": ["gpu1"]}"#, "only one of"),
        (r#"{"cards": []}"#, "non-empty list"),
        (r#"{"cards": "gpu0"}"#, "list"),
        (r#"{"cards": ["gpu0", 1]}"#, "list"),
        (r#"{"card_count": 0}"#, "card_count"),
        (r#"{"card_count": "two"}"#, "card_count"),
        (r#"{"card_count": 3}"#, "only 2 can be picked"),
        (r#"{"cards": ["gpu0", "gpu0"]}"#, "listed twice"),
        (r#"{"cards": ["gpu0", "nope"]}"#, "unknown card 'nope'"),
        (r#"{"card": "gpu0,,gpu1"}"#, "card list"),
    ] {
        let (status, v) = api.post_raw(body).await;
        assert_eq!(status, 400, "{body}: {v}");
        let e = v["error"].as_str().unwrap();
        assert!(e.contains(needle), "{body}: {e}");
    }
    assert!(api.rig.status().await.queue.is_empty());
}

#[tokio::test]
async fn a_set_needs_env_on_every_card() {
    let (api, _) = TestApi::start_two_cards(&[("CUDA_VISIBLE_DEVICES", "0")], &[], PING).await;
    let (status, v) = api.post_raw(r#"{"card": "all"}"#).await;
    assert_eq!(status, 400, "{v}");
    assert!(
        v["error"].as_str().unwrap().contains("no visible_devices"),
        "{v}"
    );
}

#[tokio::test]
async fn release_revokes_a_lease_and_tells_its_client() {
    let api = api().await;
    let mut ev = api
        .lease_ok(json!({"class": "batch", "vram_mib": 1000, "name": "stuck", "pid": 1}))
        .await;
    ev.until("granted").await;
    let (status, body) = api.post("/release", json!({"id": "stuck"})).await;
    assert_eq!(status, 200, "{body}");
    assert!(
        body["message"].as_str().unwrap().contains("released"),
        "{body}"
    );
    ev.until("revoked").await;
    assert!(api.rig.status().await.leases.is_empty());
    let (status, body) = api.post("/release", json!({"id": "stuck"})).await;
    assert_eq!(status, 404, "{body}");
    let (status, _) = api.post("/release", json!({})).await;
    assert_eq!(status, 400);
}

#[tokio::test]
async fn release_drops_a_queued_job() {
    let api = api().await;
    let mut holder = api
        .lease_ok(json!({"class": "batch", "vram": "all", "name": "holder"}))
        .await;
    holder.until("granted").await;
    let (_, mut queued) = api
        .lease(json!({"class": "batch", "vram": "all", "name": "waiting"}))
        .await;
    queued.until("queued").await;
    assert!(status_within(&api.rig, PING * 3, |s| s.queue.len() == 1).await);
    let (status, body) = api.post("/release", json!({"id": "waiting"})).await;
    assert_eq!(status, 200, "{body}");
    assert!(status_within(&api.rig, PING * 3, |s| s.queue.is_empty()).await);
}

#[tokio::test]
async fn status_json_has_schema_and_version() {
    let api = api().await;
    let (status, text) = api.get("/status").await;
    assert_eq!(status, 200);
    let v: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(v["schema"], 1);
    assert!(v["version"]
        .as_str()
        .unwrap()
        .starts_with(env!("CARGO_PKG_VERSION")));
    assert!(v.get("wait_stats").is_none(), "wait stats are opt-in");
}

/// A probe that can be switched to a slow failure, to model a hung nvidia-smi/custom probe.
struct SlowProbe {
    inner: FakeProbe,
    delay_ms: Arc<AtomicU64>,
    fail: Arc<AtomicBool>,
}

#[async_trait]
impl VramProbe for SlowProbe {
    fn device(&self) -> String {
        self.inner.device()
    }

    async fn read(&self) -> Result<VramReading, ProbeError> {
        let delay = self.delay_ms.load(Ordering::SeqCst);
        if delay > 0 {
            sleep(Duration::from_millis(delay)).await;
        }
        if self.fail.load(Ordering::SeqCst) {
            return Err(ProbeError::NotFound("slow probe failed".into()));
        }
        self.inner.read().await
    }
}

#[tokio::test]
async fn slow_probe_keeps_grants_and_status_answering_from_cache() {
    let card = FakeCard::default();
    let backend = Arc::new(FakeBackend::new(card.clone()));
    let delay_ms = Arc::new(AtomicU64::new(0));
    let fail = Arc::new(AtomicBool::new(false));
    let probe = Arc::new(SlowProbe {
        inner: FakeProbe::new(card.clone()),
        delay_ms: delay_ms.clone(),
        fail: fail.clone(),
    });
    let mut settings = base_settings();
    settings.tuning.resume_grace = Duration::from_secs(60);
    settings.tuning.driver_settle = Duration::from_millis(20);
    let handle = arbiter::spawn(settings, backend.clone(), probe, None);
    let rig = Rig {
        handle,
        card: card.clone(),
        backend,
    };
    let api = TestApi::start_on(rig, PING).await;

    // Let the fast initial probe populate the cache, then make the next probe sleep past
    // the settle window and fail.
    let end = Instant::now() + Duration::from_secs(2);
    let mut st = Value::Null;
    while st["vram"].is_null() {
        let (code, text) = api.get("/status").await;
        assert_eq!(code, 200);
        st = serde_json::from_str(&text).unwrap();
        assert!(Instant::now() < end, "no cached VRAM reading: {st}");
        sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(st["state"], "jobs", "{st}");
    assert_eq!(st["vram_stale"], false, "{st}");

    // 600 ms is far past driver_settle; a scheduling pass or /status must not wait for it.
    fail.store(true, Ordering::SeqCst);
    delay_ms.store(600, Ordering::SeqCst);
    api.rig.handle.wake();

    let t = Instant::now();
    let mut ev = timeout(
        Duration::from_millis(400),
        api.lease_ok(json!({"class": "batch", "vram_mib": 1000, "name": "cached"})),
    )
    .await
    .expect("lease request blocked on the probe");
    timeout(Duration::from_millis(400), ev.until("granted"))
        .await
        .expect("grant blocked on the probe");
    assert!(
        t.elapsed() < Duration::from_millis(300),
        "grant waited for the probe: {:?}",
        t.elapsed()
    );

    let t = Instant::now();
    let (code, text) = timeout(Duration::from_millis(400), api.get("/status"))
        .await
        .expect("/status blocked on the probe");
    assert_eq!(code, 200);
    assert!(
        t.elapsed() < Duration::from_millis(300),
        "/status waited for the probe: {:?}",
        t.elapsed()
    );
    let st: Value = serde_json::from_str(&text).unwrap();
    assert!(st["vram"].is_object(), "cached reading kept: {st}");
    assert_eq!(st["schema"], 1);
    assert!(st["version"].is_string());

    // Once the slow probe fails, the cache is still served and marked stale.
    sleep(Duration::from_millis(650)).await;
    let (code, text) = timeout(Duration::from_millis(400), api.get("/status"))
        .await
        .expect("/status blocked after probe failure");
    assert_eq!(code, 200);
    let st: Value = serde_json::from_str(&text).unwrap();
    assert!(st["vram"].is_object(), "cached reading kept: {st}");
    assert!(st["vram_error"].is_string(), "probe error recorded: {st}");
    assert_eq!(st["vram_stale"], true, "stale reading not marked: {st}");
    assert_eq!(st["cards"][0]["vram_stale"], true, "{st}");

    let t = Instant::now();
    let mut ev2 = timeout(
        Duration::from_millis(400),
        api.lease_ok(json!({"class": "batch", "vram_mib": 1000, "name": "cached2"})),
    )
    .await
    .expect("second lease blocked on the probe");
    timeout(Duration::from_millis(400), ev2.until("granted"))
        .await
        .expect("second grant blocked on the probe");
    assert!(
        t.elapsed() < Duration::from_millis(300),
        "second grant waited for the probe: {:?}",
        t.elapsed()
    );
    ev.close();
    ev2.close();
}

/// An extra whose backend answer never arrives.
struct HangingExtra;

#[async_trait]
impl StatusExtra for HangingExtra {
    async fn extra(&self) -> Value {
        sleep(Duration::from_secs(60)).await;
        json!({"backend": {"kind": "never"}})
    }
}

#[tokio::test]
async fn status_answers_partial_with_error_when_extra_hangs() {
    let rig = Rig::start(|_| {}).await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let api = Api::new(rig.handle.clone(), Arc::new(HangingExtra));
    let (stop_tx, stop_rx) = oneshot::channel();
    let task = tokio::spawn(async move {
        api.serve(listener, async {
            let _ = stop_rx.await;
        })
        .await
    });

    let t = Instant::now();
    let text = timeout(
        Duration::from_millis(2500),
        reqwest::get(format!("http://{addr}/status")),
    )
    .await
    .expect("status did not honor its deadline")
    .unwrap()
    .text()
    .await
    .unwrap();
    assert!(
        t.elapsed() < Duration::from_secs(2) + Duration::from_millis(400),
        "status took {:?}",
        t.elapsed()
    );
    let v: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(v["schema"], 1);
    assert!(v["version"].is_string());
    assert!(v["leases"].is_array(), "{v}");
    assert!(
        v["error"]
            .as_str()
            .is_some_and(|e| e.contains("status extras")),
        "partial status error missing: {v}"
    );
    let _ = stop_tx.send(());
    let _ = task.await;
}

#[tokio::test]
async fn procs_attributes_processes_to_leases() {
    let api = api().await;
    let (_, text) = api.get("/procs").await;
    let v: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(v["gpu0"][0]["lease"], Value::Null, "{v}");
    // A lease whose pid is this process's parent: this process is under that lease.
    let parent = std::os::unix::process::parent_id();
    let mut ev = api
        .lease_ok(json!({"class": "batch", "vram_mib": 100, "name": "owner", "pid": parent}))
        .await;
    ev.until("granted").await;
    let (_, text) = api.get("/procs").await;
    let v: Value = serde_json::from_str(&text).unwrap();
    assert!(
        v["gpu0"][0]["lease"]
            .as_str()
            .unwrap()
            .contains("batch/owner"),
        "{v}"
    );
}
