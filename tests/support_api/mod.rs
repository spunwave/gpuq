// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 spunwave

//! Helpers for the API and CLI tests: the shared rig behind a real listener on 127.0.0.1:0,
//! and a small NDJSON client for the lease stream.
#![allow(dead_code)]

#[path = "../common/mod.rs"]
pub mod common;

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use gpuq::api::{Api, StatusExtra};
use gpuq::arbiter::{self, Card};
use serde_json::{json, Value};
use tokio::net::TcpListener;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio::time::{sleep, timeout};

pub use common::*;

/// The bearer token `TestApi` configures and its helpers send.
pub const TOKEN: &str = "test-api-token";

/// What the daemon would report from the backend.
pub struct StubExtra;

#[async_trait]
impl StatusExtra for StubExtra {
    async fn extra(&self) -> Value {
        json!({"backend": {"kind": "stub", "models": [{"model": "big", "state": "ready"}]}})
    }
}

/// The API in front of a rig, served on a real socket.
pub struct TestApi {
    pub rig: Rig,
    pub addr: SocketAddr,
    pub ping: Duration,
    /// Announced with every grant, like the daemon's `[run] yield_signal`.
    pub yield_signal: Option<String>,
    /// The `[api] host` the API believes it is bound to (it always listens on 127.0.0.1).
    pub bind_host: Option<String>,
    stop: Option<oneshot::Sender<()>>,
    task: Option<JoinHandle<()>>,
}

impl TestApi {
    pub async fn start(ping: Duration) -> TestApi {
        Self::start_on(Rig::start(|_| {}).await, ping).await
    }

    pub async fn start_with_yield_signal(ping: Duration, signal: &str) -> TestApi {
        let rig = Rig::start(|_| {}).await;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mut t = TestApi {
            rig,
            addr,
            ping,
            yield_signal: Some(signal.to_owned()),
            bind_host: None,
            stop: None,
            task: None,
        };
        t.serve(listener);
        t
    }

    /// A rig with two cards, "gpu0" and "gpu1", each with its own fake card state. `env0` and
    /// `env1` are the environment each card hands to lease holders. `rig.card` is gpu0's.
    pub async fn start_two_cards(
        env0: &[(&str, &str)],
        env1: &[(&str, &str)],
        ping: Duration,
    ) -> (TestApi, FakeCard) {
        let (card0, card1) = (FakeCard::default(), FakeCard::default());
        card0.preload("big");
        let backend = Arc::new(FakeBackend::new(card0.clone()));
        let env = |e: &[(&str, &str)]| {
            e.iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect::<Vec<_>>()
        };
        let mk = |name: &str, card: &FakeCard, e: Vec<(String, String)>| Card {
            name: name.into(),
            probe: Arc::new(FakeProbe::new(card.clone())),
            margin_mib: 256,
            whole_card_baseline_mib: 512,
            env: e,
            vendor: "nvidia".into(),
            pin_env: Vec::new(),
        };
        let cards = vec![mk("gpu0", &card0, env(env0)), mk("gpu1", &card1, env(env1))];
        let handle = arbiter::spawn_cards(base_settings(), cards, 0, backend.clone(), None);
        let rig = Rig {
            handle,
            card: card0,
            backend,
        };
        (Self::start_on(rig, ping).await, card1)
    }

    pub async fn start_on(rig: Rig, ping: Duration) -> TestApi {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mut t = TestApi {
            rig,
            addr,
            ping,
            yield_signal: None,
            bind_host: None,
            stop: None,
            task: None,
        };
        t.serve(listener);
        t
    }

    /// An API configured as bound to `host` (`[api] host`), still listening on 127.0.0.1.
    pub async fn start_bound(ping: Duration, host: &str) -> TestApi {
        let rig = Rig::start(|_| {}).await;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mut t = TestApi {
            rig,
            addr,
            ping,
            yield_signal: None,
            bind_host: Some(host.to_owned()),
            stop: None,
            task: None,
        };
        t.serve(listener);
        t
    }

    fn serve(&mut self, listener: TcpListener) {
        let me = std::process::id();
        let mut api = Api::new(self.rig.handle.clone(), Arc::new(StubExtra))
            .with_token(TOKEN)
            .with_ping_interval(self.ping)
            // A fake scan: this test process holds 1500 MiB on gpu0.
            .with_procs(Arc::new(move || {
                Box::pin(async move {
                    serde_json::json!({"gpu0": [{"pid": me, "comm": "test", "vram_mib": 1500}]})
                })
            }));
        if let Some(sig) = &self.yield_signal {
            api = api.with_yield_signal(sig.clone());
        }
        if let Some(host) = &self.bind_host {
            api = api.with_host(host.clone());
        }
        let (stop, rx) = oneshot::channel();
        self.stop = Some(stop);
        self.task = Some(tokio::spawn(async move {
            api.serve(listener, async {
                let _ = rx.await;
            })
            .await
        }));
    }

    /// Stop serving and drop every open connection.
    pub async fn stop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(task) = self.task.take() {
            let _ = task.await;
        }
    }

    /// Serve again on the same port, like a gpuq restart.
    pub async fn restart(&mut self) {
        self.stop().await;
        // A child another test just forked holds a copy of the old socket until it execs.
        let mut tries = 0;
        let listener = loop {
            match TcpListener::bind(self.addr).await {
                Ok(l) => break l,
                Err(e) if tries == 100 => panic!("cannot bind {} again: {e}", self.addr),
                Err(_) => tries += 1,
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        self.serve(listener);
    }

    pub fn url(&self, path: &str) -> String {
        format!("http://{}{path}", self.addr)
    }

    pub async fn get(&self, path: &str) -> (u16, String) {
        let r = client().get(self.url(path)).send().await.unwrap();
        (r.status().as_u16(), r.text().await.unwrap())
    }

    /// POST /lease; returns the status and, on 200, the open event stream.
    pub async fn lease(&self, body: Value) -> (u16, Events) {
        let resp = client()
            .post(self.url("/lease"))
            .header("Authorization", format!("Bearer {TOKEN}"))
            .header("Content-Type", "application/json")
            .body(body.to_string())
            .send()
            .await
            .unwrap();
        (
            resp.status().as_u16(),
            Events {
                resp,
                buf: String::new(),
            },
        )
    }

    pub async fn lease_ok(&self, body: Value) -> Events {
        let (status, ev) = self.lease(body).await;
        assert_eq!(status, 200);
        ev
    }

    /// POST a JSON body to `path`.
    pub async fn post(&self, path: &str, body: Value) -> (u16, Value) {
        let r = client()
            .post(self.url(path))
            .header("Authorization", format!("Bearer {TOKEN}"))
            .json(&body)
            .send()
            .await
            .unwrap();
        let status = r.status().as_u16();
        (status, r.json().await.unwrap_or(Value::Null))
    }

    /// POST /lease and read the JSON answer of a refusal (or the first event).
    pub async fn post_lease_raw(&self, body: Value) -> (u16, Value) {
        let r = client()
            .post(self.url("/lease"))
            .header("Authorization", format!("Bearer {TOKEN}"))
            .json(&body)
            .send()
            .await
            .unwrap();
        let status = r.status().as_u16();
        if status == 200 {
            return (status, Value::Null);
        }
        (status, r.json().await.unwrap_or(Value::Null))
    }

    pub async fn post_raw(&self, body: &'static str) -> (u16, Value) {
        let r = client()
            .post(self.url("/lease"))
            .header("Authorization", format!("Bearer {TOKEN}"))
            .header("Content-Type", "application/json")
            .body(body)
            .send()
            .await
            .unwrap();
        let status = r.status().as_u16();
        (status, r.json().await.unwrap_or(Value::Null))
    }
}

impl Drop for TestApi {
    fn drop(&mut self) {
        if let Some(task) = &self.task {
            task.abort();
        }
    }
}

pub fn client() -> reqwest::Client {
    reqwest::Client::builder().no_proxy().build().unwrap()
}

/// An open lease stream.
pub struct Events {
    resp: reqwest::Response,
    buf: String,
}

impl Events {
    /// The next event, or None at end of stream. Panics after 5 s of silence.
    pub async fn next(&mut self) -> Option<Value> {
        loop {
            if let Some(i) = self.buf.find('\n') {
                let line: String = self.buf.drain(..=i).collect();
                return Some(serde_json::from_str(line.trim()).unwrap());
            }
            let chunk = timeout(Duration::from_secs(5), self.resp.chunk())
                .await
                .expect("no event for 5 s")
                .ok()??;
            self.buf.push_str(std::str::from_utf8(&chunk).unwrap());
        }
    }

    pub async fn event(&mut self) -> String {
        let v = self.next().await.expect("stream ended");
        v["event"].as_str().unwrap().to_owned()
    }

    /// Read events until `name` arrives; returns everything read, `name` last.
    pub async fn until(&mut self, name: &str) -> Vec<Value> {
        let mut seen = Vec::new();
        loop {
            let v = self
                .next()
                .await
                .unwrap_or_else(|| panic!("stream ended before {name}: {seen:?}"));
            let done = v["event"] == name;
            seen.push(v);
            if done {
                return seen;
            }
        }
    }

    /// Read to the grant and return the lease id.
    pub async fn granted(&mut self) -> String {
        let seen = self.until("granted").await;
        seen.last().unwrap()["id"].as_str().unwrap().to_owned()
    }

    /// The lease id and its resume secret, once granted.
    pub async fn granted_with_token(&mut self) -> (String, String) {
        let seen = self.until("granted").await;
        let g = seen.last().unwrap();
        (
            g["id"].as_str().unwrap().to_owned(),
            g["resume_token"].as_str().unwrap().to_owned(),
        )
    }

    /// Close the connection.
    pub fn close(self) {}
}

/// Poll the arbiter status every 20 ms until `pred` holds; false if `within` runs out.
pub async fn status_within(
    rig: &Rig,
    within: Duration,
    pred: impl Fn(&gpuq::arbiter::Status) -> bool,
) -> bool {
    let end = tokio::time::Instant::now() + within;
    loop {
        if pred(&rig.status().await) {
            return true;
        }
        if tokio::time::Instant::now() >= end {
            return false;
        }
        sleep(Duration::from_millis(20)).await;
    }
}
