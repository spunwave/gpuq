// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 spunwave

//! Control API over a real socket, in front of the arbiter and the in-memory fakes.
//! Ported from tests/test_api.py. Real time (sockets), with a short ping interval.

mod support_api;

use std::time::{Duration, Instant};

use serde_json::{json, Value};
use support_api::*;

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
async fn oversized_vram_request_is_rejected() {
    let api = api().await;
    let over = TOTAL_MIB - 256 + 1;
    let (status, body) = api
        .post_lease_raw(json!({"class": "batch", "vram_mib": over}))
        .await;
    assert_eq!(status, 400, "{body}");
    let err = body["error"].as_str().unwrap();
    assert!(
        err.contains("exceeds") && err.contains("usable") && err.contains("gpu0"),
        "{err}"
    );
    assert!(api.rig.status().await.queue.is_empty());
    let (status, body) = api
        .post(
            "/hold",
            json!({"class": "batch", "name": "huge", "vram_mib": over}),
        )
        .await;
    assert_eq!(status, 400, "{body}");
    assert!(
        body["error"].as_str().unwrap().contains("exceeds"),
        "{body}"
    );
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
async fn lease_readopts_after_connection_loss() {
    let api = api().await;
    let mut ev = api
        .lease_ok(json!({"class": "batch", "vram_mib": 1000, "name": "old"}))
        .await;
    let (id, token) = ev.granted_with_token().await;
    ev.close();
    assert!(status_within(&api.rig, PING * 3, |s| s.leases.is_empty()).await);
    // The id alone (it shows in /status) is not enough.
    let (status, v) = api
        .post_lease_raw(json!({"class": "batch", "vram_mib": 1000, "resume_id": id.as_str()}))
        .await;
    assert_eq!(status, 400, "{v}");
    assert_eq!(v["code"], "resume_unknown", "{v}");
    let (_, st) = api.get("/status").await;
    assert!(!st.contains(&token), "{st}");
    let mut again = api
        .lease_ok(json!({"class": "batch", "vram_mib": 1000, "name": "old",
                         "resume_id": id.as_str(), "resume_token": token.as_str()}))
        .await;
    assert_eq!(again.granted_with_token().await, (id.clone(), token));
    let st = api.rig.status().await;
    assert_eq!(st.leases.len(), 1);
    assert_eq!(st.leases[0].id, id);
    again.close();
    assert!(status_within(&api.rig, PING * 3, |s| s.leases.is_empty()).await);
}

#[tokio::test]
async fn arbitrary_or_duplicate_resume_id_is_refused() {
    let api = api().await;
    let (status, v) = api
        .post_lease_raw(json!({"class": "batch", "vram_mib": 1000, "resume_id": "L-old"}))
        .await;
    assert_eq!(status, 400, "{v}");
    assert!(v["error"].as_str().unwrap().contains("resume_id"), "{v}");
    assert_eq!(v["code"], "resume_unknown", "{v}");
    let mut ev = api
        .lease_ok(json!({"class": "batch", "vram_mib": 1000, "name": "active"}))
        .await;
    let (id, token) = ev.granted_with_token().await;
    let (status, v) = api
        .post_lease_raw(json!({"resume_id": id.as_str(), "resume_token": token.as_str()}))
        .await;
    assert_eq!(status, 409, "{v}");
    assert_eq!(v["code"], "lease_active", "{v}");
    assert!(
        v["error"].as_str().unwrap().contains("already active"),
        "{v}"
    );
    assert_eq!(api.rig.status().await.leases.len(), 1);
    ev.close();
}

#[tokio::test]
async fn resume_after_revocation_is_refused() {
    let api = api().await;
    let mut ev = api
        .lease_ok(json!({"class": "batch", "vram_mib": 1000, "name": "revoked"}))
        .await;
    let (id, token) = ev.granted_with_token().await;
    let (status, v) = api.post("/release", json!({"id": id.as_str()})).await;
    assert_eq!(status, 200, "{v}");
    ev.until("revoked").await;
    let (status, v) = api
        .post_lease_raw(json!({"resume_id": id.as_str(), "resume_token": token.as_str()}))
        .await;
    assert_eq!(status, 409, "{v}");
    assert_eq!(v["code"], "resume_revoked", "{v}");
    assert!(v["error"].as_str().unwrap().contains("revoked"), "{v}");
    assert!(api.rig.status().await.leases.is_empty());
}

#[tokio::test]
async fn resume_while_cards_busy_requeues_without_overlapping() {
    let api = api().await;
    let mut first = api
        .lease_ok(json!({"class": "batch", "vram_mib": 1000, "name": "job"}))
        .await;
    let (id, token) = first.granted_with_token().await;
    first.close();
    assert!(status_within(&api.rig, PING * 3, |s| s.leases.is_empty()).await);
    let mut busy = api
        .lease_ok(json!({"class": "batch", "vram": "all", "name": "busy"}))
        .await;
    busy.granted().await;
    let mut again = api
        .lease_ok(json!({"class": "batch", "vram_mib": 1000, "name": "job",
                         "resume_id": id.as_str(), "resume_token": token.as_str()}))
        .await;
    assert_eq!(again.event().await, "queued");
    assert!(
        status_within(&api.rig, PING * 3, |s| s.queue.len() == 1
            && s.leases.len() == 1)
        .await
    );
    assert_eq!(api.rig.status().await.leases[0].name, "busy");
    busy.close();
    let seen = again.until("granted").await;
    assert_eq!(seen.last().unwrap()["id"], id.as_str());
    let st = api.rig.status().await;
    assert_eq!(st.leases.len(), 1);
    assert_eq!(st.leases[0].id, id);
    again.close();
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
        .header("Authorization", format!("Bearer {TOKEN}"))
        .header("Content-Type", "application/json")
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
        .header("Authorization", format!("Bearer {TOKEN}"))
        .header("Content-Type", "application/json")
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
    let token = granted["resume_token"].as_str().unwrap().to_owned();
    ev.close();
    assert!(status_within(&api.rig, PING * 3, |s| s.leases.is_empty()).await);
    let mut again = api
        .lease_ok(json!({"vram_mib": 1000, "card": "gpu1",
                         "resume_id": id.as_str(), "resume_token": token.as_str()}))
        .await;
    assert_eq!(again.until("granted").await.pop().unwrap()["card"], "gpu1");
    again.close();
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

/// A running and a queued job of the same name, "train".
async fn namesakes(api: &TestApi) -> (Events, Events) {
    let mut running = api
        .lease_ok(json!({"class": "batch", "vram": "all", "name": "train"}))
        .await;
    running.until("granted").await;
    let mut queued = api
        .lease_ok(json!({"class": "batch", "vram": "all", "name": "train"}))
        .await;
    queued.until("queued").await;
    assert!(status_within(&api.rig, PING * 3, |s| s.queue.len() == 1).await);
    (running, queued)
}

#[tokio::test]
async fn release_queued_leaves_a_running_namesake_alone() {
    let api = api().await;
    let (_running, _queued) = namesakes(&api).await;
    let id = api.rig.status().await.leases[0].id.clone();
    let (status, body) = api.post("/release", json!({"queued": "train"})).await;
    assert_eq!(status, 200, "{body}");
    assert!(
        body["message"]
            .as_str()
            .unwrap()
            .contains("cancelled queued batch/train"),
        "{body}"
    );
    assert!(status_within(&api.rig, PING * 3, |s| s.queue.is_empty()).await);
    let st = api.rig.status().await;
    assert_eq!(st.leases.len(), 1);
    assert_eq!(st.leases[0].id, id);
    // With none queued it is an error, never the running lease.
    let (status, body) = api.post("/release", json!({"queued": "train"})).await;
    assert_eq!(status, 404, "{body}");
    let (status, body) = api.post("/release", json!({"queued": id.as_str()})).await;
    assert_eq!(status, 404, "{body}");
    for bad in [
        json!({"id": "train", "queued": true}),
        json!({"id": "train", "queued": "train"}),
        json!({"owner": "train", "queued": "train"}),
        json!({"queued": ""}),
    ] {
        let (status, body) = api.post("/release", bad.clone()).await;
        assert_eq!(status, 400, "{bad}: {body}");
    }
    assert_eq!(api.rig.status().await.leases.len(), 1);
}

#[tokio::test]
async fn release_by_name_still_ends_the_running_one_and_names_the_queued_one() {
    let api = api().await;
    let (mut running, mut queued) = namesakes(&api).await;
    let (status, body) = api.post("/release", json!({"id": "train"})).await;
    assert_eq!(status, 200, "{body}");
    let msg = body["message"].as_str().unwrap();
    assert!(msg.starts_with("released "), "{msg}");
    assert!(msg.contains("gpuq release --queued"), "{msg}");
    running.until("revoked").await;
    // The queued one gets the card.
    queued.until("granted").await;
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

#[tokio::test]
async fn mutating_routes_require_token() {
    let api = api().await;
    for path in [
        "/lease",
        "/release",
        "/hold",
        "/reload",
        "/desktop/release",
        "/desktop/restore",
    ] {
        let r = client()
            .post(api.url(path))
            .header("Content-Type", "application/json")
            .body(json!({"vram_mib": 1000, "name": "unauth"}).to_string())
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 401, "{path}");
        let v: Value = r.json().await.unwrap();
        assert!(
            v["error"].as_str().unwrap().contains("unauthorized"),
            "{path}: {v}"
        );
    }
    // A wrong token is rejected the same way.
    let r = client()
        .post(api.url("/lease"))
        .header("Authorization", "Bearer wrong-token")
        .header("Content-Type", "application/json")
        .body("{}")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 401);
    let st = api.rig.status().await;
    assert!(st.leases.is_empty() && st.queue.is_empty(), "{st:?}");
}

#[tokio::test]
async fn cross_origin_simple_post_is_rejected() {
    let api = api().await;
    // A malicious page sending a simple cross-origin POST with valid JSON: rejected by Origin.
    let r = client()
        .post(api.url("/lease"))
        .header("Authorization", format!("Bearer {TOKEN}"))
        .header("Content-Type", "application/json")
        .header("Origin", "http://evil.example")
        .body(json!({"vram_mib": 1000, "name": "evil"}).to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 403);
    let v: Value = r.json().await.unwrap();
    assert!(v["error"].as_str().unwrap().contains("cross-origin"), "{v}");
    // A browser simple POST (text/plain, no token) is rejected before the body is read.
    let r = client()
        .post(api.url("/release"))
        .header("Content-Type", "text/plain")
        .header("Origin", "http://evil.example")
        .body(r#"{"id":"anything"}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 403);
    // A null Origin and a rebinding Host/Origin are rejected too.
    for origin in ["null", "http://evil.example"] {
        let r = client()
            .post(api.url("/lease"))
            .header("Host", "evil.example")
            .header("Origin", origin)
            .header("Authorization", format!("Bearer {TOKEN}"))
            .header("Content-Type", "application/json")
            .body("{}")
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 403, "{origin}");
    }
    let st = api.rig.status().await;
    assert!(st.leases.is_empty() && st.queue.is_empty(), "{st:?}");
    // A same-origin request with a matching Origin is accepted.
    let r = client()
        .post(api.url("/lease"))
        .header("Authorization", format!("Bearer {TOKEN}"))
        .header("Content-Type", "application/json")
        .header("Origin", format!("http://{}", api.addr))
        .body(json!({"vram_mib": 1000, "name": "same-origin"}).to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    drop(r);
    assert!(status_within(&api.rig, PING * 3, |s| s.leases.is_empty()).await);
}

#[tokio::test]
async fn mutating_routes_require_json_content_type() {
    let api = api().await;
    for content_type in [
        None,
        Some("text/plain"),
        Some("application/x-www-form-urlencoded"),
    ] {
        let mut req = client()
            .post(api.url("/lease"))
            .header("Authorization", format!("Bearer {TOKEN}"));
        if let Some(ct) = content_type {
            req = req.header("Content-Type", ct);
        }
        let r = req
            .body(json!({"vram_mib": 1000}).to_string())
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 415, "{content_type:?}");
        let v: Value = r.json().await.unwrap();
        assert!(
            v["error"].as_str().unwrap().contains("Content-Type"),
            "{content_type:?}: {v}"
        );
    }
    assert!(api.rig.status().await.leases.is_empty());
    // JSON with a charset parameter is fine.
    let r = client()
        .post(api.url("/lease"))
        .header("Authorization", format!("Bearer {TOKEN}"))
        .header("Content-Type", "application/json; charset=utf-8")
        .body(json!({"vram_mib": 1000}).to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    drop(r);
}

#[tokio::test]
async fn client_with_token_flows_still_granted() {
    let api = api().await;
    let mut ev = api
        .lease_ok(json!({"vram_mib": 1000, "name": "with-token"}))
        .await;
    ev.granted().await;
    let (status, body) = api.post("/release", json!({"id": "with-token"})).await;
    assert_eq!(status, 200, "{body}");
    ev.until("revoked").await;
    assert!(status_within(&api.rig, PING * 3, |s| s.leases.is_empty()).await);
}

#[tokio::test]
async fn get_status_and_healthz_need_no_token() {
    let api = api().await;
    for path in ["/status", "/healthz"] {
        let r = client().get(api.url(path)).send().await.unwrap();
        assert_eq!(r.status(), 200, "{path}");
    }
}

/// GET `path` on `api` with `Host: host` and maybe a token; the status.
async fn get_as(api: &TestApi, path: &str, host: &str, token: Option<&str>) -> u16 {
    let mut req = client().get(api.url(path)).header("Host", host);
    if let Some(t) = token {
        req = req.header("Authorization", format!("Bearer {t}"));
    }
    req.send().await.unwrap().status().as_u16()
}

/// POST an empty release with `Host: host` and the right token; the status.
async fn release_as(api: &TestApi, host: &str) -> u16 {
    client()
        .post(api.url("/release"))
        .header("Host", host)
        .header("Authorization", format!("Bearer {TOKEN}"))
        .header("Content-Type", "application/json")
        .body(json!({"id": "nothing"}).to_string())
        .send()
        .await
        .unwrap()
        .status()
        .as_u16()
}

#[tokio::test]
async fn get_routes_check_the_host_header() {
    let api = api().await;
    let port = api.addr.port();
    for host in [
        format!("127.0.0.1:{port}"),
        format!("localhost:{port}"),
        format!("[::1]:{port}"),
    ] {
        assert_eq!(get_as(&api, "/status", &host, None).await, 200, "{host}");
    }
    // A page whose name was rebound to 127.0.0.1 still sends its own name.
    for path in ["/status", "/procs"] {
        assert_eq!(
            get_as(&api, path, "evil.example", None).await,
            403,
            "{path}"
        );
    }
    // Health checks stay open.
    assert_eq!(get_as(&api, "/healthz", "evil.example", None).await, 200);
}

#[tokio::test]
async fn ipv6_loopback_bind_accepts_loopback_names_only() {
    let api = TestApi::start_bound(PING, "::1").await;
    let port = api.addr.port();
    assert_eq!(
        get_as(&api, "/status", &format!("[::1]:{port}"), None).await,
        200
    );
    assert_eq!(
        get_as(&api, "/status", &format!("localhost:{port}"), None).await,
        200
    );
    assert_eq!(
        get_as(&api, "/status", &format!("[::2]:{port}"), None).await,
        403
    );
    assert_eq!(get_as(&api, "/status", "[::1", None).await, 403);
    assert_eq!(release_as(&api, &format!("[::1]:{port}")).await, 404);
}

#[tokio::test]
async fn wildcard_bind_needs_the_token_on_reads() {
    for bind in ["0.0.0.0", "::", "[::]"] {
        let api = TestApi::start_bound(PING, bind).await;
        // Any name reaches it, but only with the token, reads included.
        for path in ["/status", "/procs"] {
            assert_eq!(
                get_as(&api, path, "gpu-box.lan", None).await,
                401,
                "{bind} {path}"
            );
            assert_eq!(
                get_as(&api, path, "gpu-box.lan", Some("wrong")).await,
                401,
                "{bind} {path}"
            );
            assert_eq!(
                get_as(&api, path, "gpu-box.lan", Some(TOKEN)).await,
                200,
                "{bind} {path}"
            );
        }
        assert_eq!(get_as(&api, "/healthz", "gpu-box.lan", None).await, 200);
        assert_eq!(release_as(&api, "gpu-box.lan:9390").await, 404, "{bind}");
    }
}

#[tokio::test]
async fn specific_ip_bind_wants_that_ip_in_host() {
    let api = TestApi::start_bound(PING, "192.0.2.7").await;
    assert_eq!(
        get_as(&api, "/status", "192.0.2.7:9390", Some(TOKEN)).await,
        200
    );
    assert_eq!(get_as(&api, "/status", "192.0.2.7:9390", None).await, 401);
    assert_eq!(
        get_as(&api, "/status", "192.0.2.8:9390", Some(TOKEN)).await,
        403
    );
    assert_eq!(
        get_as(&api, "/status", "127.0.0.1:9390", Some(TOKEN)).await,
        403
    );
    assert_eq!(release_as(&api, "192.0.2.7").await, 404);
    assert_eq!(release_as(&api, "localhost").await, 403);
    let api = TestApi::start_bound(PING, "2001:db8::7").await;
    assert_eq!(
        get_as(&api, "/status", "[2001:db8:0::7]:9390", Some(TOKEN)).await,
        200
    );
    assert_eq!(
        get_as(&api, "/status", "[2001:db8::8]:9390", Some(TOKEN)).await,
        403
    );
}

#[tokio::test]
async fn duplicate_origin_host_or_authorization_headers_are_refused() {
    let api = api().await;
    let same = format!("http://{}", api.addr);
    let post = || {
        client()
            .post(api.url("/release"))
            .header("Content-Type", "application/json")
            .body(json!({"id": "nothing"}).to_string())
    };
    let r = post()
        .header("Authorization", format!("Bearer {TOKEN}"))
        .header("Origin", &same)
        .header("Origin", "http://evil.example")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 403);
    let r = post()
        .header("Authorization", format!("Bearer {TOKEN}"))
        .header("Origin", &same)
        .header("Origin", &same)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 403);
    let r = post()
        .header("Authorization", "Bearer wrong")
        .header("Authorization", format!("Bearer {TOKEN}"))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 401);
    // A token with the right prefix or in the wrong scheme is no token.
    for auth in [
        format!("Bearer {TOKEN}x"),
        format!("Bearer {}", &TOKEN[..TOKEN.len() - 1]),
        format!("Basic {TOKEN}"),
        TOKEN.to_owned(),
    ] {
        let r = post().header("Authorization", &auth).send().await.unwrap();
        assert_eq!(r.status(), 401, "{auth}");
    }
    // The right token in any case of the scheme name.
    let r = post()
        .header("Authorization", format!("bearer {TOKEN}"))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 404);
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
