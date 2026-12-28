// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 spunwave

//! Control API: status, and leases bound to a streaming connection.
//!
//! * `GET /status`: arbiter status as JSON, plus whatever the [`StatusExtra`] adds.
//! * `GET /healthz`: `ok`.
//! * `POST /lease`: JSON request, NDJSON response. The lease lives exactly as long as the
//!   connection, so a crashed client can never leak the card. See `docs/lease-api.md`.
//! * `GET /desktop`, `POST /desktop/release`, `POST /desktop/restore`: the `[desktop]`
//!   feature, when it is on. See `docs/desktop.md`.
//!
//! Every route but `/healthz` rejects a `Host` that does not name the daemon. Mutating routes
//! require `Authorization: Bearer <token>` and `Content-Type: application/json`, and reject a
//! foreign `Origin`. Read-only GET routes need the token only on a non-loopback bind.
//!
//! Each lease stream is driven by one task that owns the pending acquire and then the
//! [`Lease`](crate::arbiter::Lease). The response body only holds the receiving end of a
//! channel plus a guard that aborts that task, so whenever hyper drops the body (client gone,
//! connection torn down) the waiter leaves the queue or the lease is released.
//!
//! Dead client detection: hyper reads the socket for EOF or a reset while a response is in
//! flight and drops the body at once, so a client that exits or crashes (the kernel closes
//! its socket) frees its lease within moments. As a backstop the keepalive ping is a write,
//! and the second write after the peer closed fails: worst case two ping intervals (30 s by
//! default). A peer that vanishes without closing (cable pulled, host frozen) is only
//! noticed when the kernel gives up on the TCP connection.

use std::convert::Infallible;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use http_body_util::combinators::BoxBody;
use http_body_util::{BodyExt, Full, Limited};
use hyper::body::{Body, Frame, Incoming, SizeHint};
use hyper::header::{AUTHORIZATION, CONTENT_TYPE, HOST, ORIGIN, WWW_AUTHENTICATE};
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use serde_json::{json, Value};
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio::task::{AbortHandle, JoinSet};
use tokio::time::{interval_at, Instant, MissedTickBehavior};

use crate::arbiter::{ArbiterError, CardSel, ClassVram, Classes, Handle, LeaseRequest, Vram};
use crate::text::one_line;
use crate::workload::watch::Board;

mod holds;
pub(crate) use holds::card_text;
pub use holds::{process_exit, HoldInfo, Holds};

/// Default gap between keepalive pings on a lease stream.
pub const PING_INTERVAL: Duration = Duration::from_secs(15);

/// Largest accepted lease request body.
const MAX_REQUEST: usize = 64 * 1024;

type RespBody = BoxBody<Bytes, Infallible>;

/// Extra fields merged into the `/status` object, e.g. the backend's running models.
#[async_trait]
pub trait StatusExtra: Send + Sync + 'static {
    /// A JSON object; anything else is ignored.
    async fn extra(&self) -> Value;
}

/// Adds nothing.
pub struct NoExtra;

#[async_trait]
impl StatusExtra for NoExtra {
    async fn extra(&self) -> Value {
        Value::Null
    }
}

#[derive(Clone)]
pub struct Api {
    arbiter: Handle,
    extra: Arc<dyn StatusExtra>,
    ping: Duration,
    yield_signal: Option<String>,
    desktop: Option<crate::desktop::Handle>,
    reload: Option<Reloader>,
    procs: Option<ProcScan>,
    holds: Holds,
    watch: Board,
    token: Option<String>,
    bind_host: String,
    /// `bind_host` is a loopback address: read-only routes need no token.
    loopback: bool,
}

/// On-demand scan of the processes that use each card: `{card: [holder, ...]}` with the
/// holders as `gpuq scan-drm` reports them.
pub type ProcScan = Arc<
    dyn Fn() -> std::pin::Pin<Box<dyn std::future::Future<Output = Value> + Send>> + Send + Sync,
>;

/// Re-reads the config and applies what can change without a restart; the message says
/// what was applied and what needs a restart.
pub type Reloader = Arc<dyn Fn() -> Result<String, String> + Send + Sync>;

/// Version of the `/status` JSON layout; bumped only when a field changes meaning or goes.
pub const STATUS_SCHEMA: u32 = 1;

impl Api {
    pub fn new(arbiter: Handle, extra_status: Arc<dyn StatusExtra>) -> Self {
        Api {
            arbiter,
            extra: extra_status,
            ping: PING_INTERVAL,
            yield_signal: None,
            desktop: None,
            reload: None,
            procs: None,
            watch: Board::default(),
            holds: Holds::default(),
            token: None,
            bind_host: "127.0.0.1".into(),
            loopback: true,
        }
    }

    /// Require `Authorization: Bearer <token>` on mutating routes. An empty token disables
    /// all mutations (the default until one is configured).
    pub fn with_token(mut self, token: impl Into<String>) -> Self {
        let token = token.into();
        self.token = (!token.is_empty()).then_some(token);
        self
    }

    /// The host this API binds to: requests must name it in `Host` (any name for a wildcard
    /// bind), and a non-loopback one needs the token on read-only routes too.
    pub fn with_host(mut self, host: impl Into<String>) -> Self {
        self.bind_host = host.into();
        self.loopback = is_loopback_name(bind_name(&self.bind_host));
        self
    }

    /// Keep the holds of `gpuq hold --until-release` and `gpuq hold -- CMD` here (the default
    /// keeps them in memory only).
    pub fn with_holds(mut self, holds: Holds) -> Self {
        self.holds = holds;
        self
    }

    /// Show the `[[watch]]` rules in `/status`.
    pub fn with_watch(mut self, watch: Board) -> Self {
        self.watch = watch;
        self
    }

    /// Serve `GET /procs`.
    pub fn with_procs(mut self, scan: ProcScan) -> Self {
        self.procs = Some(scan);
        self
    }

    /// Serve `POST /reload`.
    pub fn with_reload(mut self, reload: Reloader) -> Self {
        self.reload = Some(reload);
        self
    }

    /// Serve the desktop routes.
    pub fn with_desktop(mut self, desktop: crate::desktop::Handle) -> Self {
        self.desktop = Some(desktop);
        self
    }

    /// Change the keepalive ping interval (tests use a short one).
    pub fn with_ping_interval(mut self, ping: Duration) -> Self {
        self.ping = ping;
        self
    }

    /// Signal name sent with every grant (`[run] yield_signal`), so `gpuq run` uses it
    /// unless told otherwise.
    pub fn with_yield_signal(mut self, signal: impl Into<String>) -> Self {
        self.yield_signal = Some(signal.into());
        self
    }

    /// Accept connections until `shutdown` resolves. Open connections are then dropped,
    /// which releases their leases.
    pub async fn serve(
        self,
        listener: TcpListener,
        shutdown: impl std::future::Future<Output = ()>,
    ) {
        tokio::pin!(shutdown);
        let mut conns = JoinSet::new();
        loop {
            tokio::select! {
                _ = &mut shutdown => break,
                accepted = listener.accept() => {
                    let (stream, peer) = match accepted {
                        Ok(a) => a,
                        Err(e) => {
                            tracing::warn!("api: accept failed: {e}");
                            tokio::time::sleep(Duration::from_millis(100)).await;
                            continue;
                        }
                    };
                    while conns.try_join_next().is_some() {}
                    let api = self.clone();
                    conns.spawn(async move { api.connection(stream, peer).await });
                }
            }
        }
    }

    async fn connection(self, stream: tokio::net::TcpStream, peer: SocketAddr) {
        let svc = service_fn(move |req| {
            let api = self.clone();
            async move { Ok::<_, Infallible>(api.route(req).await) }
        });
        let conn =
            hyper::server::conn::http1::Builder::new().serve_connection(TokioIo::new(stream), svc);
        if let Err(e) = conn.await {
            tracing::debug!("api: connection from {peer} ended: {e}");
        }
    }

    async fn route(&self, req: Request<Incoming>) -> Response<RespBody> {
        if let Some(resp) = self.check(&req) {
            return resp;
        }
        match (req.method(), req.uri().path()) {
            (&Method::GET, "/status") => self.status().await,
            (&Method::GET, "/healthz") => text(StatusCode::OK, "ok"),
            (&Method::POST, "/lease") => self.lease(req).await,
            (&Method::POST, "/release") => self.release(req).await,
            (&Method::POST, "/hold") => self.hold(req).await,
            (&Method::GET, "/procs") => self.procs().await,
            (&Method::POST, "/reload") => match &self.reload {
                Some(r) => match r() {
                    Ok(msg) => json_resp(StatusCode::OK, json!({"ok": true, "message": msg})),
                    Err(e) => json_resp(StatusCode::CONFLICT, json!({"ok": false, "error": e})),
                },
                None => json_resp(
                    StatusCode::NOT_FOUND,
                    json!({"error": "reload is not available"}),
                ),
            },
            (&Method::GET, "/desktop") => match &self.desktop {
                Some(d) => json_resp(
                    StatusCode::OK,
                    serde_json::to_value(d.status_with_holders().await).unwrap_or(Value::Null),
                ),
                None => no_desktop(),
            },
            (&Method::POST, "/desktop/release" | "/desktop/restore") => {
                self.desktop_change(req).await
            }
            (_, "/status" | "/healthz" | "/lease" | "/desktop" | "/release" | "/reload") => {
                json_resp(
                    StatusCode::METHOD_NOT_ALLOWED,
                    json!({"error": "method not allowed"}),
                )
            }
            _ => json_resp(StatusCode::NOT_FOUND, json!({"error": "not found"})),
        }
    }

    /// Refuse a request before its body is read:
    ///
    /// * a `Host` that does not name this daemon (403): a web page that rebinds its own name
    ///   to 127.0.0.1 still sends that name;
    /// * on mutating routes, an `Origin` other than `http://<Host>` (403), a missing or wrong
    ///   token (401), a body that is not `application/json` (415, so no browser can send it
    ///   without a CORS preflight, which gpuq never answers);
    /// * on a non-loopback bind, every route but `/healthz` without the token (401).
    ///
    /// `/healthz` is always open, for health checks.
    fn check(&self, req: &Request<Incoming>) -> Option<Response<RespBody>> {
        let path = req.uri().path();
        if path == "/healthz" {
            return None;
        }
        let Some((host, authority)) = request_host(req) else {
            return Some(json_resp(
                StatusCode::FORBIDDEN,
                json!({"error": "forbidden: invalid Host header"}),
            ));
        };
        if !host_allowed(&self.bind_host, &host) {
            return Some(json_resp(
                StatusCode::FORBIDDEN,
                json!({"error": "forbidden: unexpected Host header"}),
            ));
        }
        let mutating = req.method() == Method::POST
            && matches!(
                path,
                "/lease"
                    | "/release"
                    | "/hold"
                    | "/reload"
                    | "/desktop/release"
                    | "/desktop/restore"
            );
        if !mutating {
            if !self.loopback && !self.authorized(req) {
                return Some(unauthorized());
            }
            return None;
        }
        if !origin_allowed(req, &authority) {
            return Some(json_resp(
                StatusCode::FORBIDDEN,
                json!({"error": "forbidden: cross-origin request"}),
            ));
        }
        if !self.authorized(req) {
            return Some(unauthorized());
        }
        if !json_content_type(req) {
            return Some(json_resp(
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                json!({"error": "Content-Type must be application/json"}),
            ));
        }
        None
    }

    fn authorized(&self, req: &Request<Incoming>) -> bool {
        let Some(want) = self.token.as_deref().filter(|t| !t.is_empty()) else {
            return false;
        };
        let mut values = req.headers().get_all(AUTHORIZATION).iter();
        let Some(value) = values.next() else {
            return false;
        };
        if values.next().is_some() {
            return false;
        }
        let Ok(text) = value.to_str() else {
            return false;
        };
        let Some((scheme, got)) = text.split_once(' ') else {
            return false;
        };
        scheme.eq_ignore_ascii_case("bearer") && constant_time_eq(got.as_bytes(), want.as_bytes())
    }

    async fn status(&self) -> Response<RespBody> {
        let st = match self.arbiter.status().await {
            Ok(st) => st,
            Err(e) => {
                return json_resp(
                    StatusCode::SERVICE_UNAVAILABLE,
                    json!({"error": e.to_string()}),
                )
            }
        };
        let mut v = match serde_json::to_value(&st) {
            Ok(v) => v,
            Err(e) => {
                return json_resp(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    json!({"error": e.to_string()}),
                )
            }
        };
        if let (Some(obj), Value::Object(extra)) = (v.as_object_mut(), self.extra.extra().await) {
            obj.extend(extra);
        }
        if let Some(obj) = v.as_object_mut() {
            obj.insert("schema".into(), json!(STATUS_SCHEMA));
            obj.insert("holds".into(), self.holds.status_json());
            let watched = self.watch.list();
            if !watched.is_empty() {
                obj.insert("watch".into(), json!(watched));
            }
            obj.insert("version".into(), json!(env!("GPUQ_VERSION")));
        }
        json_resp(StatusCode::OK, v)
    }

    /// `POST /desktop/release` (`{"force": true}` ignores sessions at the seat) and
    /// `POST /desktop/restore` (`{"hold_s": 600}` overrides `hold_s`). Answers when done.
    async fn desktop_change(&self, req: Request<Incoming>) -> Response<RespBody> {
        let Some(d) = self.desktop.clone() else {
            return no_desktop();
        };
        let release = req.uri().path() == "/desktop/release";
        let raw = match Limited::new(req.into_body(), MAX_REQUEST).collect().await {
            Ok(c) => c.to_bytes(),
            Err(e) => return json_resp(StatusCode::BAD_REQUEST, json!({"error": e.to_string()})),
        };
        let body: Value = if raw.iter().all(u8::is_ascii_whitespace) {
            json!({})
        } else {
            match serde_json::from_slice(&raw) {
                Ok(v) => v,
                Err(e) => {
                    return json_resp(StatusCode::BAD_REQUEST, json!({"error": e.to_string()}))
                }
            }
        };
        let result = if release {
            let force = body.get("force").and_then(Value::as_bool).unwrap_or(false);
            d.release(force).await
        } else {
            let hold = body
                .get("hold_s")
                .and_then(Value::as_f64)
                .and_then(|s| Duration::try_from_secs_f64(s).ok());
            d.restore(hold).await
        };
        let st = serde_json::to_value(d.status()).unwrap_or(Value::Null);
        match result {
            Ok(msg) => json_resp(
                StatusCode::OK,
                json!({"ok": true, "message": msg, "desktop": st}),
            ),
            Err(e) => json_resp(
                StatusCode::CONFLICT,
                json!({"ok": false, "error": e, "desktop": st}),
            ),
        }
    }

    /// `GET /procs`: every process with VRAM on a card, and the lease it belongs to (the
    /// lease's `pid` or one of its descendants), or null. Runs only when asked.
    async fn procs(&self) -> Response<RespBody> {
        let Some(scan) = &self.procs else {
            return json_resp(StatusCode::NOT_FOUND, json!({"error": "no card to scan"}));
        };
        let leases: Vec<(u32, String)> = match self.arbiter.status().await {
            Ok(st) => st
                .leases
                .iter()
                .filter_map(|l| Some((l.pid?, format!("{} {}/{}", l.id, l.class, l.name))))
                .collect(),
            Err(e) => {
                return json_resp(
                    StatusCode::SERVICE_UNAVAILABLE,
                    json!({"error": e.to_string()}),
                )
            }
        };
        let mut found = scan().await;
        if let Some(cards) = found.as_object_mut() {
            for holders in cards.values_mut().filter_map(Value::as_array_mut) {
                for h in holders.iter_mut() {
                    let pid = h.get("pid").and_then(Value::as_u64).unwrap_or(0) as u32;
                    let lease = lease_of(pid, &leases);
                    h["lease"] = json!(lease);
                }
            }
        }
        json_resp(StatusCode::OK, found)
    }

    /// `POST /release` with `{"id": "<lease id or name>"}`, `{"owner": NAME}` or
    /// `{"queued": NAME}`.
    async fn release(&self, req: Request<Incoming>) -> Response<RespBody> {
        let raw = match Limited::new(req.into_body(), MAX_REQUEST).collect().await {
            Ok(c) => c.to_bytes(),
            Err(e) => return json_resp(StatusCode::BAD_REQUEST, json!({"error": e.to_string()})),
        };
        let body = serde_json::from_slice::<Value>(&raw).unwrap_or(Value::Null);
        // Names are kept as `one_line`, so what is asked for is compared as that too.
        let name = |key: &str| {
            body.get(key)
                .and_then(Value::as_str)
                .map(one_line)
                .filter(|n| !n.is_empty())
        };
        let given = |key: &str| body.get(key).is_some_and(|v| !v.is_null());
        let result = if given("queued") {
            // Anything unclear is refused: it must not end a running job instead.
            let alone = !given("id") && !given("owner");
            let Some(name) = name("queued").filter(|_| alone) else {
                return json_resp(
                    StatusCode::BAD_REQUEST,
                    json!({"error": "\"queued\" must be the name of a queued job, without \"id\" or \"owner\""}),
                );
            };
            self.arbiter.drop_queued(&name).await
        } else if let Some(owner) = name("owner") {
            return self.release_owner(&owner).await;
        } else if let Some(who) = name("id") {
            self.arbiter.release(&who).await
        } else {
            return json_resp(
                StatusCode::BAD_REQUEST,
                json!({"error": "body must be {\"id\": \"<lease id or name>\"}"}),
            );
        };
        match result {
            Ok(Ok(msg)) => json_resp(StatusCode::OK, json!({"ok": true, "message": msg})),
            Ok(Err(e)) => json_resp(StatusCode::NOT_FOUND, json!({"ok": false, "error": e})),
            Err(e) => json_resp(
                StatusCode::SERVICE_UNAVAILABLE,
                json!({"error": e.to_string()}),
            ),
        }
    }

    /// `POST /release {"owner": NAME}`: end NAME's hold, or its lease; nothing held is fine too.
    async fn release_owner(&self, owner: &str) -> Response<RespBody> {
        if let Some(h) = self.holds.get(owner) {
            self.holds.stop(owner).await;
            let msg = format!(
                "released {owner} ({} hold, asked for {}s ago)",
                h.class,
                unix_now().saturating_sub(h.since)
            );
            return json_resp(StatusCode::OK, json!({"ok": true, "message": msg}));
        }
        match self.arbiter.release(owner).await {
            Ok(Ok(msg)) => json_resp(StatusCode::OK, json!({"ok": true, "message": msg})),
            Ok(Err(_)) => json_resp(
                StatusCode::OK,
                json!({"ok": true, "message": format!("{owner} holds nothing")}),
            ),
            Err(e) => json_resp(
                StatusCode::SERVICE_UNAVAILABLE,
                json!({"error": e.to_string()}),
            ),
        }
    }

    /// `POST /hold`: a lease request (`class`, `name` = the owner, `vram`, `card`) that the
    /// daemon holds itself: until `POST /release {"owner"}`, or with `pid`, exactly as long
    /// as that process lives. Answers within about 2 s, granted or still queued.
    async fn hold(&self, req: Request<Incoming>) -> Response<RespBody> {
        let raw = match Limited::new(req.into_body(), MAX_REQUEST).collect().await {
            Ok(c) => c.to_bytes(),
            Err(e) => return json_resp(StatusCode::BAD_REQUEST, json!({"error": e.to_string()})),
        };
        let pid = serde_json::from_slice::<Value>(&raw)
            .ok()
            .and_then(|v| v.get("pid").and_then(Value::as_u64))
            .map(|p| p as u32);
        let mut raw_req = match parse_lease_request(&raw) {
            Ok(r) => r,
            Err(e) => {
                return json_resp(
                    StatusCode::BAD_REQUEST,
                    json!({"error": format!("bad hold request: {e}")}),
                )
            }
        };
        raw_req.yieldable = Some(false);
        let mut lease_req = match resolve_class(&self.arbiter.classes(), raw_req) {
            Ok(r) => r,
            Err(e) => return json_resp(StatusCode::BAD_REQUEST, json!({ "error": e })),
        };
        lease_req.pid = pid;
        lease_req.resume_id = None;
        if let Err(e) = self.arbiter.check_card(&lease_req.card) {
            return json_resp(StatusCode::BAD_REQUEST, json!({"error": e.to_string()}));
        }
        if let Err(e) = self
            .arbiter
            .check_vram(&lease_req.card, lease_req.vram)
            .await
        {
            return json_resp(StatusCode::BAD_REQUEST, json!({"error": e.to_string()}));
        }
        let owner = lease_req.name.clone();
        let fresh = match self.holds.get(&owner) {
            Some(h) if h.class == lease_req.class && h.pid == pid => false,
            _ => {
                if let Err(e) = self.arbiter.check_denied(&lease_req.class).await {
                    return json_resp(
                        StatusCode::CONFLICT,
                        json!({"error": e.to_string(), "denied": true}),
                    );
                }
                match self.holds.start(self.arbiter.clone(), lease_req, pid) {
                    Ok(f) => f,
                    Err(e) => return json_resp(StatusCode::CONFLICT, json!({ "error": e })),
                }
            }
        };
        // Give the grant a moment, so the answer usually says "granted".
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            match self.holds.get(&owner) {
                Some(h) if h.lease.is_some() => {
                    return json_resp(
                        StatusCode::OK,
                        json!({"ok": true, "state": "granted", "new": fresh, "hold": h}),
                    )
                }
                None => {
                    return json_resp(
                        StatusCode::CONFLICT,
                        json!({"error": format!("hold {owner} ended at once (refused, or its process is gone)")}),
                    )
                }
                Some(_) if Instant::now() >= deadline => break,
                Some(_) => tokio::time::sleep(Duration::from_millis(50)).await,
            }
        }
        let why = self
            .arbiter
            .status()
            .await
            .ok()
            .and_then(|st| {
                st.queue
                    .into_iter()
                    .find(|q| q.name == owner)
                    .map(|q| q.why)
            })
            .unwrap_or_default();
        json_resp(
            StatusCode::OK,
            json!({"ok": true, "state": "queued", "why": why, "new": fresh, "hold": self.holds.get(&owner)}),
        )
    }

    async fn lease(&self, req: Request<Incoming>) -> Response<RespBody> {
        let bad = |msg: String| {
            json_resp(
                StatusCode::BAD_REQUEST,
                json!({"error": format!("bad lease request: {msg}")}),
            )
        };
        let raw = match Limited::new(req.into_body(), MAX_REQUEST).collect().await {
            Ok(c) => c.to_bytes(),
            Err(e) => return bad(e.to_string()),
        };
        let raw_req = match parse_lease_request(&raw) {
            Ok(r) => r,
            Err(e) => return bad(e),
        };
        let lease_req = match resolve_class(&self.arbiter.classes(), raw_req) {
            Ok(r) => r,
            Err(e) => return json_resp(StatusCode::BAD_REQUEST, json!({ "error": e })),
        };
        if let Err(e) = self.arbiter.check_card(&lease_req.card) {
            return json_resp(StatusCode::BAD_REQUEST, json!({"error": e.to_string()}));
        }
        if let Err(e) = self
            .arbiter
            .check_vram(&lease_req.card, lease_req.vram)
            .await
        {
            return json_resp(StatusCode::BAD_REQUEST, json!({"error": e.to_string()}));
        }
        if lease_req.resume_id.is_some() {
            if let Err(e) = self.arbiter.check_resume(&lease_req).await {
                // `code` lets clients tell "never again" from "not now" without parsing text.
                let (status, code) = match e {
                    ArbiterError::LeaseAlreadyActive(_) => (StatusCode::CONFLICT, "lease_active"),
                    ArbiterError::ResumeRevoked(_) => (StatusCode::CONFLICT, "resume_revoked"),
                    ArbiterError::ResumeUnknown => (StatusCode::BAD_REQUEST, "resume_unknown"),
                    _ => (StatusCode::SERVICE_UNAVAILABLE, "unavailable"),
                };
                return json_resp(status, json!({"error": e.to_string(), "code": code}));
            }
        }
        // A resumed lease queues again like any other, so its class's `deny` applies too.
        match self.arbiter.check_denied(&lease_req.class).await {
            Err(e @ ArbiterError::Denied(_)) => {
                return json_resp(
                    StatusCode::CONFLICT,
                    json!({"error": e.to_string(), "denied": true}),
                )
            }
            Err(e) => {
                return json_resp(
                    StatusCode::SERVICE_UNAVAILABLE,
                    json!({"error": e.to_string()}),
                )
            }
            Ok(()) => {}
        }
        let (tx, rx) = mpsc::channel(8);
        let task = tokio::spawn(lease_stream(
            self.arbiter.clone(),
            lease_req,
            tx,
            self.ping,
            self.yield_signal.clone(),
        ));
        let body = LeaseBody {
            rx,
            task: task.abort_handle(),
        };
        let mut resp = Response::new(body.boxed());
        resp.headers_mut().insert(
            CONTENT_TYPE,
            "application/x-ndjson".parse().expect("static header"),
        );
        resp
    }
}

/// A lease request as sent, before its class is resolved.
struct RawLease {
    req: LeaseRequest,
    /// Not given: the class's default applies.
    yieldable: Option<bool>,
    vram: Option<Vram>,
}

/// `class` (default batch), `label` (or `name`), `vram`/`vram_mib`,
/// `yieldable`, `pid`, `resume_id`/`resume_token` and the card fields.
fn parse_lease_request(raw: &[u8]) -> Result<RawLease, String> {
    let v: Value = serde_json::from_slice(raw).map_err(|e| e.to_string())?;
    let obj = v.as_object().ok_or("body must be a JSON object")?;
    let text = |k: &str| -> Result<Option<String>, String> {
        match obj.get(k) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(s)) => Ok(Some(s.clone())),
            Some(_) => Err(format!("{k} must be a string")),
        }
    };
    let class = text("class")?.unwrap_or_else(|| "batch".to_owned());
    let vram = match (obj.get("vram"), obj.get("vram_mib")) {
        (Some(Value::String(s)), _) => Some(crate::cli::parse_vram(s)?),
        (Some(v), _) if !v.is_null() => return Err(format!("bad vram {v}")),
        (_, None | Some(Value::Null)) => None,
        (_, Some(Value::Number(n))) => match n.as_i64() {
            Some(-1) => Some(Vram::WholeCard),
            Some(m) if m >= 0 => Some(Vram::Mib(m as u64)),
            _ => return Err(format!("bad vram_mib {n}")),
        },
        (_, Some(v)) => return Err(format!("bad vram_mib {v}")),
    };
    let pid = match obj.get("pid") {
        None | Some(Value::Null) => None,
        Some(v) => Some(
            v.as_u64()
                .and_then(|p| u32::try_from(p).ok())
                .ok_or_else(|| format!("bad pid {v}"))?,
        ),
    };
    let resume_id = match obj.get("resume_id") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if !s.is_empty() => Some(s.clone()),
        Some(Value::String(_)) => None,
        Some(v) => return Err(format!("bad resume_id {v}")),
    };
    let resume_token = text("resume_token")?.filter(|t| !t.is_empty());
    let card = parse_cards(obj)?;
    let name = match text("label")? {
        Some(l) => l,
        None => text("name")?.unwrap_or_default(),
    };
    // It is shown in terminals and logs, and handed to hooks.
    let name = one_line(&name);
    let yieldable = match obj.get("yieldable") {
        None | Some(Value::Null) => None,
        Some(Value::Bool(b)) => Some(*b),
        Some(v) => return Err(format!("bad yieldable {v}")),
    };
    Ok(RawLease {
        req: LeaseRequest {
            class,
            vram: vram.unwrap_or(Vram::WholeCard),
            yieldable: yieldable.unwrap_or(false),
            name,
            pid,
            card,
            resume_id,
            resume_token,
        },
        yieldable,
        vram,
    })
}

/// Resolve the requested class (a configured alias logs a deprecation line) and fill in
/// the class's defaults. Unknown names are an error.
fn resolve_class(classes: &Classes, raw: RawLease) -> Result<LeaseRequest, String> {
    let RawLease {
        mut req,
        yieldable,
        vram,
    } = raw;
    let asked = req.class.clone();
    let Some((class, alias)) = classes.resolve(&asked) else {
        return Err(format!(
            "unknown class '{asked}'; known: {}",
            classes.known_list()
        ));
    };
    let class = class.to_owned();
    let label = if req.name.is_empty() { "-" } else { &req.name };
    if alias {
        tracing::warn!(
            "deprecated: class '{asked}' is an alias of '{class}' (lease {label}); use --class {class}"
        );
    }
    let p = classes.rules(&class).cloned().unwrap_or_default();
    if yieldable.is_none() {
        req.yieldable = p.yieldable.unwrap_or(false);
    }
    if vram.is_none() {
        req.vram = match p.vram {
            Some(ClassVram::Declared(v)) => v,
            _ => Vram::WholeCard,
        };
    }
    if p.exclusive {
        req.yieldable = false;
        req.vram = Vram::WholeCard;
    }
    req.class = class;
    Ok(req)
}

/// `card` (a name, "any", "all", "primary" or a comma list), `cards` (a list of names) or
/// `card_count` (a number of cards). At most one of them; none means the default placement.
fn parse_cards(obj: &serde_json::Map<String, Value>) -> Result<CardSel, String> {
    let given = |k: &str| obj.get(k).is_some_and(|v| !v.is_null());
    if [given("card"), given("cards"), given("card_count")]
        .iter()
        .filter(|g| **g)
        .count()
        > 1
    {
        return Err("use only one of card, cards and card_count".into());
    }
    if let Some(v) = obj.get("cards").filter(|v| !v.is_null()) {
        let names: Option<Vec<String>> = v
            .as_array()
            .map(|a| a.iter().map(|n| n.as_str().map(str::to_owned)).collect())
            .unwrap_or(None);
        return match names {
            Some(names) if names.len() == 1 => CardSel::parse(&names[0]),
            Some(names) if !names.is_empty() => CardSel::parse(&names.join(",")),
            _ => Err(format!(
                "cards must be a non-empty list of card names, not {v}"
            )),
        };
    }
    if let Some(v) = obj.get("card_count").filter(|v| !v.is_null()) {
        return match v.as_u64() {
            Some(n) if n >= 1 => Ok(CardSel::Count(usize::try_from(n).unwrap_or(usize::MAX))),
            _ => Err(format!(
                "card_count must be a number of cards (1 or more), not {v}"
            )),
        };
    }
    match obj.get("card") {
        None | Some(Value::Null) => Ok(CardSel::Default),
        Some(Value::String(s)) if !s.is_empty() => CardSel::parse(s),
        Some(v) => Err(format!(
            "card must be a card name, \"any\", \"all\" or a comma list, not {v}"
        )),
    }
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// The lease whose pid is `pid` or one of its ancestors (read from /proc).
fn lease_of(pid: u32, leases: &[(u32, String)]) -> Option<String> {
    let mut p = pid;
    for _ in 0..64 {
        if p <= 1 {
            return None;
        }
        if let Some((_, l)) = leases.iter().find(|(lp, _)| *lp == p) {
            return Some(l.clone());
        }
        let stat = std::fs::read_to_string(format!("/proc/{p}/stat")).ok()?;
        // pid (comm) state ppid ...: comm may hold spaces, so split after the last ')'.
        p = stat
            .rsplit_once(')')?
            .1
            .split_whitespace()
            .nth(1)?
            .parse()
            .ok()?;
    }
    None
}

fn no_desktop() -> Response<RespBody> {
    json_resp(
        StatusCode::NOT_FOUND,
        json!({"error": "the desktop feature is off ([desktop] policy = \"off\")"}),
    )
}

fn unauthorized() -> Response<RespBody> {
    let mut resp = json_resp(
        StatusCode::UNAUTHORIZED,
        json!({"error": "unauthorized: send Authorization: Bearer <api token>"}),
    );
    resp.headers_mut()
        .insert(WWW_AUTHENTICATE, "Bearer".parse().expect("static header"));
    resp
}

/// The request's `Host` header: its normalized host name/IP and lowercased authority.
fn request_host(req: &Request<Incoming>) -> Option<(String, String)> {
    let mut values = req.headers().get_all(HOST).iter();
    let raw = values.next()?.to_str().ok()?;
    if values.next().is_some() {
        return None;
    }
    let (host, _) = parse_authority(raw)?;
    Some((host, raw.to_ascii_lowercase()))
}

/// Split `host[:port]` or `[ipv6][:port]`, rejecting anything that is not an authority.
fn parse_authority(raw: &str) -> Option<(String, Option<u16>)> {
    if raw.is_empty()
        || raw
            .bytes()
            .any(|b| b <= b' ' || b == 0x7f || matches!(b, b'/' | b'\\' | b'@' | b'?' | b'#'))
    {
        return None;
    }
    let port = |p: &str| -> Option<u16> {
        if p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        p.parse::<u16>().ok()
    };
    if let Some(rest) = raw.strip_prefix('[') {
        let (inside, after) = rest.split_once(']')?;
        let ip = inside.parse::<std::net::Ipv6Addr>().ok()?;
        let port = match after {
            "" => None,
            s => Some(port(s.strip_prefix(':')?)?),
        };
        return Some((ip.to_string(), port));
    }
    let (host, port) = match raw.split_once(':') {
        Some((h, p)) => (h, Some(port(p)?)),
        None => (raw, None),
    };
    if host.is_empty()
        || host.contains(':')
        || !host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
    {
        return None;
    }
    Some((host.to_ascii_lowercase(), port))
}

fn is_loopback_name(host: &str) -> bool {
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::IpAddr>()
            .map(|ip| ip.is_loopback())
            .unwrap_or(false)
}

/// A bind address without the brackets of `[::1]`.
fn bind_name(bind_host: &str) -> &str {
    bind_host
        .trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
}

fn host_allowed(bind_host: &str, host: &str) -> bool {
    let bind = bind_name(bind_host);
    if matches!(bind, "" | "*" | "0.0.0.0" | "::") {
        return true;
    }
    if is_loopback_name(bind) {
        return is_loopback_name(host);
    }
    match (
        bind.parse::<std::net::IpAddr>(),
        host.parse::<std::net::IpAddr>(),
    ) {
        (Ok(b), Ok(h)) => b == h,
        _ => host.eq_ignore_ascii_case(bind),
    }
}

fn origin_allowed(req: &Request<Incoming>, authority: &str) -> bool {
    let mut values = req.headers().get_all(ORIGIN).iter();
    let Some(value) = values.next() else {
        return true;
    };
    if values.next().is_some() {
        return false;
    }
    let Ok(origin) = value.to_str() else {
        return false;
    };
    let Some((scheme, origin_authority)) = origin.split_once("://") else {
        return false;
    };
    scheme.eq_ignore_ascii_case("http")
        && parse_authority(origin_authority).is_some()
        && origin_authority.eq_ignore_ascii_case(authority)
}

fn json_content_type(req: &Request<Incoming>) -> bool {
    let mut values = req.headers().get_all(CONTENT_TYPE).iter();
    let Some(value) = values.next() else {
        return false;
    };
    if values.next().is_some() {
        return false;
    }
    let Ok(text) = value.to_str() else {
        return false;
    };
    text.split(';')
        .next()
        .map(str::trim)
        .is_some_and(|media| media.eq_ignore_ascii_case("application/json"))
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |diff, (x, y)| diff | (x ^ y)) == 0
}

fn json_resp(status: StatusCode, v: Value) -> Response<RespBody> {
    let mut resp = Response::new(Full::new(Bytes::from(v.to_string())).boxed());
    *resp.status_mut() = status;
    resp.headers_mut().insert(
        CONTENT_TYPE,
        "application/json".parse().expect("static header"),
    );
    resp
}

fn text(status: StatusCode, s: &'static str) -> Response<RespBody> {
    let mut resp = Response::new(Full::new(Bytes::from_static(s.as_bytes())).boxed());
    *resp.status_mut() = status;
    resp
}

fn line(v: Value) -> Bytes {
    let mut s = v.to_string();
    s.push('\n');
    Bytes::from(s)
}

/// Send one event; false when the client side is gone.
async fn emit(tx: &mpsc::Sender<Bytes>, v: Value) -> bool {
    tokio::select! {
        r = tx.send(line(v)) => r.is_ok(),
        _ = tx.closed() => false,
    }
}

/// Everything that happens on one lease connection. Returning drops the waiter or the lease.
async fn lease_stream(
    arbiter: Handle,
    req: LeaseRequest,
    tx: mpsc::Sender<Bytes>,
    ping: Duration,
    yield_signal: Option<String>,
) {
    if !emit(&tx, json!({"event": "queued"})).await {
        return;
    }
    let mut tick = interval_at(Instant::now() + ping, ping);
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let acquire = arbiter.acquire(req);
    tokio::pin!(acquire);
    let lease = loop {
        tokio::select! {
            r = &mut acquire => match r {
                Ok(lease) => break lease,
                Err(e) => {
                    let _ = emit(&tx, json!({"event": "denied", "error": e.to_string()})).await;
                    return;
                }
            },
            _ = tick.tick() => {
                if !emit(&tx, json!({"event": "ping"})).await {
                    return;
                }
            }
            _ = tx.closed() => return,
        }
    };
    let env: serde_json::Map<String, Value> = lease
        .env()
        .iter()
        .map(|(k, v)| (k.clone(), json!(v)))
        .collect();
    let mut granted = json!({
        "event": "granted",
        "id": lease.id(),
        "resume_token": lease.resume_token(),
        "card": lease.card(),
        "cards": lease.cards(),
        "env": env,
    });
    if let Some(sig) = &yield_signal {
        granted["yield_signal"] = json!(sig);
    }
    if !emit(&tx, granted).await {
        return;
    }
    let mut yielded = false;
    loop {
        tokio::select! {
            biased;
            _ = lease.revoked() => {
                let _ = emit(&tx, json!({"event": "revoked"})).await;
                return;
            }
            _ = lease.yield_wanted(), if !yielded => {
                yielded = true;
                if !emit(&tx, json!({"event": "yield"})).await {
                    return;
                }
            }
            _ = tick.tick() => {
                if !emit(&tx, json!({"event": "ping"})).await {
                    return;
                }
            }
            _ = tx.closed() => return,
        }
    }
}

/// Response body of a lease stream. Dropping it aborts the driving task.
struct LeaseBody {
    rx: mpsc::Receiver<Bytes>,
    task: AbortHandle,
}

impl Body for LeaseBody {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Infallible>>> {
        self.rx.poll_recv(cx).map(|o| o.map(|b| Ok(Frame::data(b))))
    }

    fn size_hint(&self) -> SizeHint {
        SizeHint::default()
    }
}

impl Drop for LeaseBody {
    fn drop(&mut self) {
        self.task.abort();
    }
}
