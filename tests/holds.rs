// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 spunwave

//! Holds the daemon keeps for an owner (`gpuq hold --until-release`, `gpuq hold -- CMD`) and
//! the class fields an exclusive class uses: evict, unload_llm, deny, on_hold/on_release.
//! Real time and real processes (`sleep`), no GPU.

mod support_api;

use std::collections::BTreeMap;
use std::process::Command;
use std::time::Duration;

use gpuq::api::Holds;
use gpuq::arbiter::{ClassRules, Classes, Vram};
use serde_json::{json, Value};
use support_api::*;

const PING: Duration = Duration::from_millis(150);

/// The base classes plus voice (2, yieldable) and game (0, exclusive), with `tweak` on game.
fn classes(tweak: impl FnOnce(&mut ClassRules)) -> Classes {
    let mut p: BTreeMap<String, ClassRules> = [
        ("realtime", 0),
        ("llm", 1),
        ("interactive", 2),
        ("background", 3),
        ("batch", 4),
    ]
    .into_iter()
    .map(|(k, v)| {
        (
            k.to_owned(),
            ClassRules {
                prio: v,
                ..ClassRules::default()
            },
        )
    })
    .collect();
    p.insert(
        "voice".into(),
        ClassRules {
            prio: 2,
            yieldable: Some(true),
            ..ClassRules::default()
        },
    );
    let mut game = ClassRules {
        prio: 0,
        exclusive: true,
        ..ClassRules::default()
    };
    tweak(&mut game);
    p.insert("game".into(), game);
    Classes::with_rules(p, BTreeMap::new()).unwrap()
}

async fn api_with(tweak: impl FnOnce(&mut ClassRules)) -> TestApi {
    let c = classes(tweak);
    let rig = Rig::start(move |s| {
        s.classes = c;
        s.tuning.idle = Duration::from_secs(30);
    })
    .await;
    TestApi::start_on(rig, PING).await
}

fn held(st: &gpuq::arbiter::Status, name: &str) -> bool {
    st.leases.iter().any(|l| l.name == name)
}

#[tokio::test]
async fn a_hold_with_a_pid_ends_when_the_process_is_killed() {
    let api = api_with(|_| {}).await;
    let mut child = Command::new("sleep").arg("30").spawn().unwrap();
    let (status, v) = api
        .post(
            "/hold",
            json!({"class": "game", "name": "g", "pid": child.id()}),
        )
        .await;
    assert_eq!(status, 200, "{v}");
    assert_eq!(v["state"], "granted", "{v}");
    assert_eq!(v["hold"]["pid"], child.id());
    // The exclusive lease is the whole card, and nobody else's.
    let st = api.rig.status().await;
    assert!(held(&st, "g"));
    assert_eq!(st.leases[0].vram, Vram::WholeCard);
    child.kill().unwrap(); // SIGKILL: no clean-up of any kind
    child.wait().unwrap();
    assert!(
        status_within(&api.rig, Duration::from_secs(1), |s| s.leases.is_empty()).await,
        "lease outlived its process"
    );
    let (_, text) = api.get("/status").await;
    let v: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(v["holds"], json!([]));
}

#[tokio::test]
async fn a_hold_with_a_pid_ends_when_the_process_exits() {
    let api = api_with(|_| {}).await;
    let mut child = Command::new("sleep").arg("0.5").spawn().unwrap();
    let (status, v) = api
        .post(
            "/hold",
            json!({"class": "game", "name": "g", "pid": child.id()}),
        )
        .await;
    assert_eq!(status, 200, "{v}");
    assert!(held(&api.rig.status().await, "g"));
    child.wait().unwrap();
    assert!(status_within(&api.rig, Duration::from_secs(1), |s| s.leases.is_empty()).await);
    // A process that is already gone holds nothing.
    let (status, v) = api
        .post(
            "/hold",
            json!({"class": "game", "name": "g", "pid": child.id()}),
        )
        .await;
    assert_eq!(status, 409, "{v}");
}

#[tokio::test]
async fn until_release_and_release_by_owner_are_idempotent() {
    let api = api_with(|_| {}).await;
    let body = json!({"class": "game", "name": "steam"});
    let (status, v) = api.post("/hold", body.clone()).await;
    assert_eq!((status, v["new"].clone()), (200, json!(true)), "{v}");
    let (status, v) = api.post("/hold", body.clone()).await;
    assert_eq!((status, v["new"].clone()), (200, json!(false)), "{v}");
    assert_eq!(api.rig.status().await.leases.len(), 1);
    // Another class under the same owner is a mistake, not a second lease.
    let (status, _) = api
        .post("/hold", json!({"class": "batch", "name": "steam"}))
        .await;
    assert_eq!(status, 409);
    let (_, text) = api.get("/status").await;
    let st: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(st["holds"][0]["owner"], "steam");
    assert_eq!(st["holds"][0]["pid"], Value::Null);
    let t = std::time::Instant::now();
    let (status, v) = api.post("/release", json!({"owner": "steam"})).await;
    assert_eq!(status, 200, "{v}");
    assert!(t.elapsed() < Duration::from_secs(2));
    assert!(api.rig.status().await.leases.is_empty());
    let (status, v) = api.post("/release", json!({"owner": "steam"})).await;
    assert_eq!(status, 200, "{v}");
    assert!(
        v["message"].as_str().unwrap().contains("holds nothing"),
        "{v}"
    );
}

#[tokio::test]
async fn a_resumed_lease_of_a_denied_class_is_refused_too() {
    let api = api_with(|g| g.deny = vec!["interactive".into()]).await;
    let mut ev = api
        .lease_ok(json!({"class": "interactive", "vram": "1G", "name": "chat"}))
        .await;
    let (id, token) = ev.granted_with_token().await;
    ev.close();
    assert!(status_within(&api.rig, PING * 3, |s| s.leases.is_empty()).await);
    let (status, v) = api
        .post("/hold", json!({"class": "game", "name": "steam"}))
        .await;
    assert_eq!(status, 200, "{v}");
    let (status, v) = api
        .post_lease_raw(json!({"class": "interactive", "vram": "1G", "name": "chat",
                               "resume_id": id, "resume_token": token}))
        .await;
    assert_eq!(status, 409, "{v}");
    assert_eq!(v["denied"], true, "{v}");
    assert!(!api
        .rig
        .status()
        .await
        .leases
        .iter()
        .any(|l| l.name == "chat"));
}

#[tokio::test]
async fn an_exclusive_hold_evicts_denies_and_makes_the_llm_wait() {
    let api = api_with(|g| {
        g.evict = vec!["voice".into()];
        g.unload_llm = true;
        g.deny = vec!["interactive".into()];
        g.deny_hint = Some("use the CPU".into());
    })
    .await;
    // The LLM is loaded and was used a moment ago; voice holds 7 GB next to it.
    assert_eq!(api.rig.chat("big").await, 200);
    let mut voice = api
        .lease_ok(json!({"class": "voice", "vram": "7G", "name": "tts"}))
        .await;
    voice.until("granted").await;
    let (status, v) = api
        .post("/hold", json!({"class": "game", "name": "steam"}))
        .await;
    assert_eq!(status, 200, "{v}");
    voice.until("revoked").await;
    // unload_llm: no waiting for the LLM to go idle (idle is 30 s here).
    assert!(
        status_within(&api.rig, Duration::from_secs(2), |s| held(s, "steam")).await,
        "{:?}",
        api.rig.status().await.queue
    );
    // A denied class is answered at once, with the hint.
    let (status, v) = api
        .post_lease_raw(json!({"class": "interactive", "vram": "1G"}))
        .await;
    assert_eq!(status, 409, "{v}");
    let err = v["error"].as_str().unwrap();
    assert!(
        err.contains("game/steam") && err.contains("use the CPU"),
        "{err}"
    );
    // Voice asks again: it waits, and says for whom.
    let (_, mut voice2) = api
        .lease(json!({"class": "voice", "vram": "7G", "name": "tts"}))
        .await;
    voice2.until("queued").await;
    // The LLM waits too, with a reason that names the holder.
    let chat = api.rig.spawn_chat("big");
    assert!(
        status_within(&api.rig, Duration::from_secs(2), |s| s
            .queue
            .iter()
            .any(|q| q.kind == gpuq::arbiter::WaiterKind::Llm
                && q.why.contains("game/steam holds the card exclusively")))
        .await,
        "{:?}",
        api.rig.status().await.queue
    );
    assert!(!chat.is_finished());
    let (status, _) = api.post("/release", json!({"owner": "steam"})).await;
    assert_eq!(status, 200);
    assert_eq!(chat.await.unwrap(), 200);
    voice2.until("granted").await;
}

#[tokio::test]
async fn hooks_run_on_hold_and_on_release() {
    let dir = std::env::temp_dir().join(format!("gpuq-hooks-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (on, off) = (dir.join("on"), dir.join("off"));
    let sh = |f: &std::path::Path| {
        vec![
            "sh".to_owned(),
            "-c".to_owned(),
            format!("echo \"$GPUQ_CLASS $GPUQ_NAME\" > {}", f.display()),
        ]
    };
    let (a, b) = (sh(&on), sh(&off));
    let api = api_with(move |g| {
        g.on_hold = a;
        g.on_release = b;
    })
    .await;
    api.post("/hold", json!({"class": "game", "name": "steam"}))
        .await;
    let read = |f: &std::path::Path| std::fs::read_to_string(f).unwrap_or_default();
    for _ in 0..50 {
        if !read(&on).is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(read(&on).trim(), "game steam");
    assert!(read(&off).is_empty());
    api.post("/release", json!({"owner": "steam"})).await;
    for _ in 0..50 {
        if !read(&off).is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(read(&off).trim(), "game steam");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn holds_are_taken_up_again_after_a_restart() {
    let file = std::env::temp_dir().join(format!("gpuq-holds-{}.json", std::process::id()));
    let _ = std::fs::remove_file(&file);
    let rig = Rig::start(|s| s.classes = classes(|_| {})).await;
    let req = request("game", Vram::WholeCard, false, "steam");
    let first = Holds::new(Some(file.clone()));
    first.start(rig.handle.clone(), req, None).unwrap();
    rig.wait_for(|s, _| held(s, "steam")).await;
    for _ in 0..50 {
        if first.get("steam").is_some_and(|h| h.lease.is_some()) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let id = first.get("steam").unwrap().lease.unwrap();
    let saved = std::fs::read_to_string(&file).unwrap();
    assert!(saved.contains(&id), "{saved}");
    // A dead process's hold is not taken up; the until-release one keeps its lease id.
    let dead = Command::new("true").spawn().unwrap().id();
    let mut list: Vec<Value> = serde_json::from_str(&saved).unwrap();
    list.push(json!({"owner": "gone", "class": "batch", "pid": dead, "pid_start": 1, "since": 1, "lease": null, "vram": "1M"}));
    std::fs::write(&file, serde_json::to_string(&list).unwrap()).unwrap();
    let rig2 = Rig::start(|s| s.classes = classes(|_| {})).await;
    let second = Holds::new(Some(file.clone()));
    second.restore(&rig2.handle);
    rig2.wait_for(|s, _| s.leases.iter().any(|l| l.name == "steam" && l.id == id))
        .await;
    assert!(second.get("gone").is_none());
    let _ = std::fs::remove_file(&file);
}
