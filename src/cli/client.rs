// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 spunwave

//! Minimal HTTP/1 client for the control API: JSON GETs and POSTs, the NDJSON lease stream.
use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::header::{AUTHORIZATION, CONTENT_TYPE, HOST};
use hyper::{Request, StatusCode};
use hyper_util::rt::TokioIo;
use serde_json::Value;
use tokio::net::TcpStream;
use tokio::task::AbortHandle;

use crate::config::token;

#[derive(Debug)]
pub enum ClientError {
    /// Nothing is listening: gpuq is not running.
    Down(String),
    /// gpuq answered but said no.
    Refused(String),
    /// gpuq will never re-adopt this lease: its resume id is unknown, expired or revoked.
    ResumeGone(String),
    /// Anything else, e.g. the stream broke.
    Other(String),
}

impl std::fmt::Display for ClientError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ClientError::Down(m)
            | ClientError::Refused(m)
            | ClientError::ResumeGone(m)
            | ClientError::Other(m) => f.write_str(m),
        }
    }
}

/// What a `granted` event carries.
#[derive(Debug, PartialEq, Eq)]
pub struct Grant {
    pub id: String,
    /// The secret that re-adopts the lease with `resume_id`; None from a gpuq that predates it.
    pub resume_token: Option<String>,
    /// The yield signal gpuq is configured with (if it says).
    pub yield_signal: Option<String>,
    /// The card the lease is on (several joined with commas); None from a gpuq that predates
    /// cards.
    pub card: Option<String>,
    /// Every card of the lease; empty from a gpuq that predates multi-card leases.
    pub cards: Vec<String>,
    pub env: Vec<(String, String)>,
}

/// One line of the lease stream.
#[derive(Debug, PartialEq, Eq)]
pub enum Event {
    Queued,
    Ping,
    Granted(Grant),
    Yield,
    /// Someone else released the lease (`gpuq release`).
    Revoked,
    /// Refused after it was queued (a holder's `deny`, or VRAM no card can offer).
    Denied(String),
    Unknown,
}

struct Response {
    status: StatusCode,
    body: Incoming,
    driver: AbortHandle,
}

impl Drop for Response {
    fn drop(&mut self) {
        self.driver.abort();
    }
}

async fn send(addr: &str, req: Request<Full<Bytes>>) -> Result<Response, ClientError> {
    let stream = TcpStream::connect(addr)
        .await
        .map_err(|e| ClientError::Down(format!("{addr}: {e}")))?;
    let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .map_err(|e| ClientError::Other(e.to_string()))?;
    let driver = tokio::spawn(async move {
        let _ = conn.await;
    })
    .abort_handle();
    let resp = sender
        .send_request(req)
        .await
        .map_err(|e| ClientError::Other(e.to_string()));
    match resp {
        Ok(resp) => Ok(Response {
            status: resp.status(),
            body: resp.into_body(),
            driver,
        }),
        Err(e) => {
            driver.abort();
            Err(e)
        }
    }
}

async fn read_all(mut resp: Response) -> String {
    match (&mut resp.body).collect().await {
        Ok(c) => String::from_utf8_lossy(&c.to_bytes()).into_owned(),
        Err(_) => String::new(),
    }
}

/// The `error` field of a JSON error body, or the raw text.
fn error_text(status: StatusCode, body: &str) -> String {
    let msg = serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|v| v.get("error").and_then(Value::as_str).map(str::to_owned))
        .unwrap_or_else(|| body.trim().chars().take(200).collect());
    format!("gpuq refused the request ({status}): {msg}")
}

/// The API token to send, looked up like the daemon does (see [`crate::config::token`]),
/// with the config from the default locations.
fn token() -> token::Found {
    let cfg = crate::config::Config::load(None).ok();
    token::for_client(cfg.as_ref().map(|c| &c.api))
}

/// Add the token, if one is found; the lookup comes back for the 401 hint.
fn add_auth(
    mut req: Request<Full<Bytes>>,
) -> Result<(Request<Full<Bytes>>, token::Found), ClientError> {
    let found = token();
    if let Some((t, src)) = &found.token {
        let value = hyper::header::HeaderValue::from_str(&format!("Bearer {t}"))
            .map_err(|e| ClientError::Other(format!("bad API token from {src}: {e}")))?;
        req.headers_mut().insert(AUTHORIZATION, value);
    }
    Ok((req, found))
}

/// The refusal text, with where the token came from (or why there is none) on a 401.
fn refused(status: StatusCode, body: &str, found: &token::Found) -> String {
    let text = error_text(status, body);
    if status == StatusCode::UNAUTHORIZED {
        format!("{text} ({})", found.hint())
    } else {
        text
    }
}

pub async fn get_json(addr: &str, path: &str) -> Result<Value, ClientError> {
    let req = Request::get(path)
        .header(HOST, addr)
        .body(Full::new(Bytes::new()))
        .map_err(|e| ClientError::Other(e.to_string()))?;
    // Read-only routes need the token only when gpuq listens beyond loopback.
    let (req, found) = add_auth(req)?;
    let resp = send(addr, req).await?;
    let status = resp.status;
    let text = read_all(resp).await;
    if status != StatusCode::OK {
        return Err(ClientError::Refused(refused(status, &text, &found)));
    }
    serde_json::from_str(&text).map_err(|e| ClientError::Other(format!("bad reply: {e}")))
}

/// POST a JSON body; the status and the JSON answer, whatever the status.
pub async fn post_json(
    addr: &str,
    path: &str,
    body: &Value,
) -> Result<(StatusCode, Value), ClientError> {
    let req = Request::post(path)
        .header(HOST, addr)
        .header(CONTENT_TYPE, "application/json")
        .body(Full::new(Bytes::from(body.to_string())))
        .map_err(|e| ClientError::Other(e.to_string()))?;
    let (req, found) = add_auth(req)?;
    let resp = send(addr, req).await?;
    let status = resp.status;
    let text = read_all(resp).await;
    match serde_json::from_str::<Value>(&text) {
        Ok(mut v) => {
            if status == StatusCode::UNAUTHORIZED {
                if let Some(e) = v.get("error").and_then(Value::as_str) {
                    v["error"] = Value::from(format!("{e} ({})", found.hint()));
                }
            }
            Ok((status, v))
        }
        Err(_) => Err(ClientError::Refused(refused(status, &text, &found))),
    }
}

/// `POST /release {"queued": NAME}`: drop the queued job of this name. A daemon from before
/// 0.6.1 refuses the request, so it cannot end a running job of the same name instead.
pub async fn drop_queued(addr: &str, name: &str) -> Result<(StatusCode, Value), ClientError> {
    let reply = post_json(addr, "/release", &serde_json::json!({ "queued": name })).await?;
    let old = reply.0 == StatusCode::BAD_REQUEST
        && reply.1["error"]
            .as_str()
            .is_some_and(|e| e.starts_with("body must be {\"id\""));
    if old {
        return Err(ClientError::Refused(
            "the running gpuq daemon is older than 0.6.1 and cannot drop only the queued job; \
             restart it with this version"
                .into(),
        ));
    }
    Ok(reply)
}

/// An open `POST /lease` response. Dropping it closes the connection and so the lease.
pub struct LeaseStream {
    resp: Response,
    buf: Vec<u8>,
}

impl LeaseStream {
    pub async fn open(addr: &str, body: &Value) -> Result<LeaseStream, ClientError> {
        let req = Request::post("/lease")
            .header(HOST, addr)
            .header(CONTENT_TYPE, "application/json")
            .body(Full::new(Bytes::from(body.to_string())))
            .map_err(|e| ClientError::Other(e.to_string()))?;
        let (req, found) = add_auth(req)?;
        let resp = send(addr, req).await?;
        if resp.status != StatusCode::OK {
            let status = resp.status;
            let text = read_all(resp).await;
            let code = serde_json::from_str::<Value>(&text)
                .ok()
                .and_then(|v| v.get("code").and_then(Value::as_str).map(str::to_owned));
            let msg = refused(status, &text, &found);
            return Err(match code.as_deref() {
                Some("resume_unknown" | "resume_revoked") => ClientError::ResumeGone(msg),
                _ => ClientError::Refused(msg),
            });
        }
        Ok(LeaseStream {
            resp,
            buf: Vec::new(),
        })
    }

    /// The next event, or None when gpuq closed the stream. Cancel safe.
    pub async fn next(&mut self) -> Result<Option<Event>, ClientError> {
        loop {
            if let Some(i) = self.buf.iter().position(|&b| b == b'\n') {
                let raw: Vec<u8> = self.buf.drain(..=i).collect();
                if raw.iter().all(u8::is_ascii_whitespace) {
                    continue;
                }
                return Ok(Some(parse_event(&raw)));
            }
            match self.resp.body.frame().await {
                None => return Ok(None),
                Some(Err(e)) => {
                    return Err(ClientError::Other(format!(
                        "lost the connection to gpuq: {e}"
                    )))
                }
                Some(Ok(frame)) => {
                    if let Some(data) = frame.data_ref() {
                        self.buf.extend_from_slice(data);
                    }
                }
            }
        }
    }
}

fn parse_event(raw: &[u8]) -> Event {
    let Ok(v) = serde_json::from_slice::<Value>(raw) else {
        return Event::Unknown;
    };
    match v.get("event").and_then(Value::as_str) {
        Some("queued") => Event::Queued,
        Some("ping") => Event::Ping,
        Some("yield") => Event::Yield,
        Some("revoked") => Event::Revoked,
        Some("denied") => Event::Denied(
            v.get("error")
                .and_then(Value::as_str)
                .unwrap_or("refused")
                .to_owned(),
        ),
        Some("granted") => match v.get("id").and_then(Value::as_str) {
            Some(id) => Event::Granted(Grant {
                id: id.to_owned(),
                resume_token: v
                    .get("resume_token")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                yield_signal: v
                    .get("yield_signal")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                card: v.get("card").and_then(Value::as_str).map(str::to_owned),
                cards: v
                    .get("cards")
                    .and_then(Value::as_array)
                    .map(|a| {
                        a.iter()
                            .filter_map(|n| n.as_str().map(str::to_owned))
                            .collect()
                    })
                    .unwrap_or_default(),
                env: v
                    .get("env")
                    .and_then(Value::as_object)
                    .map(|o| {
                        o.iter()
                            .filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_owned())))
                            .collect()
                    })
                    .unwrap_or_default(),
            }),
            None => Event::Unknown,
        },
        _ => Event::Unknown,
    }
}
