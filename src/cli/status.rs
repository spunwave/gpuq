// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 spunwave

//! `gpuq status`.
use std::process::ExitCode;

use serde_json::Value;

use super::client::{self, ClientError};
use super::{not_running, say};
use crate::text;

pub async fn status(addr: &str, json: bool) -> ExitCode {
    let st = match client::get_json(addr, "/status").await {
        Ok(st) => st,
        Err(ClientError::Down(_)) => return not_running(addr),
        Err(e) => {
            say(&e.to_string());
            return ExitCode::FAILURE;
        }
    };
    if json {
        outln!("{}", text::json(&st));
    } else {
        out!("{}", render(&st));
    }
    ExitCode::SUCCESS
}

/// `gpuq why <lease id | name | class>`: what a lease or queued job is doing, from `/status`.
pub async fn why(addr: &str, who: &str) -> ExitCode {
    let st = match client::get_json(addr, "/status").await {
        Ok(st) => st,
        Err(ClientError::Down(_)) => return not_running(addr),
        Err(e) => {
            say(&e.to_string());
            return ExitCode::FAILURE;
        }
    };
    let text = explain(&st, who);
    if text.is_empty() {
        say(&format!(
            "no lease or queued job matches {who:?} (see `gpuq status`)"
        ));
        return ExitCode::FAILURE;
    }
    out!("{text}");
    ExitCode::SUCCESS
}

/// `gpuq procs`.
pub async fn procs(addr: &str, json: bool) -> ExitCode {
    let v = match client::get_json(addr, "/procs").await {
        Ok(v) => v,
        Err(ClientError::Down(_)) => return not_running(addr),
        Err(e) => {
            say(&e.to_string());
            return ExitCode::FAILURE;
        }
    };
    if json {
        outln!("{}", text::json(&v));
    } else {
        out!("{}", procs_text(&v));
    }
    ExitCode::SUCCESS
}

/// The text form of a `/procs` answer.
pub(super) fn procs_text(v: &Value) -> String {
    let v = &text::clean(v);
    let mut out = String::new();
    for (card, holders) in v.as_object().into_iter().flatten() {
        if let Some(e) = holders.get("error").and_then(Value::as_str) {
            out.push_str(&format!("{card}: cannot scan: {e}\n"));
            continue;
        }
        let (mut leased, mut other) = (0, 0);
        for h in arr_of(holders) {
            let mib = n(h, "vram_mib");
            let lease = h.get("lease").and_then(Value::as_str);
            match lease {
                Some(_) => leased += mib,
                None => other += mib,
            }
            out.push_str(&format!(
                "{card} {:>7} {:<16} {:>6} MiB  {}\n",
                n(h, "pid"),
                s(h, "comm"),
                mib,
                lease.unwrap_or("no lease")
            ));
        }
        out.push_str(&format!(
            "{card}: {leased} MiB under leases, {other} MiB without a lease\n"
        ));
    }
    out
}

fn arr_of(v: &Value) -> &[Value] {
    v.as_array().map_or(&[], Vec::as_slice)
}

/// `game/steam granted (L1-3), until `gpuq release --owner steam`, since 18:40 (2h05m)`.
pub(super) fn hold_text(h: &Value) -> String {
    let since = n(h, "since");
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let state = match h.get("lease").and_then(Value::as_str) {
        Some(l) => format!("granted ({l})"),
        None => "queued".into(),
    };
    let lives = match h.get("pid").and_then(Value::as_u64) {
        Some(pid) => format!(
            "while pid {pid} runs ({})",
            h.get("cmd").and_then(Value::as_str).unwrap_or("?")
        ),
        None => format!("until `gpuq release --owner {}`", s(h, "owner")),
    };
    format!(
        "{}/{} {state}, {lives}, since {} ({})",
        s(h, "class"),
        s(h, "owner"),
        &clock(since)[..5],
        age(now.saturating_sub(since))
    )
}

pub(super) fn explain(st: &Value, who: &str) -> String {
    let (st, who) = (&text::clean(st), &*text::one_line(who));
    let hit = |v: &Value| s(v, "id") == who || s(v, "name") == who || s(v, "class") == who;
    let mut out = String::new();
    for h in arr(st, "holds")
        .iter()
        .filter(|h| s(h, "owner") == who || s(h, "class") == who)
    {
        out.push_str(&format!("hold {}\n", hold_text(h)));
    }
    for l in arr(st, "leases").iter().filter(|l| hit(l)) {
        let waiting: Vec<String> = arr(st, "queue")
            .iter()
            .map(|w| format!("{}/{}", s(w, "class"), s(w, "name")))
            .collect();
        out.push_str(&format!(
            "{} {}/{}: holds {} ({} declared) for {}{}{}\n",
            s(l, "id"),
            s(l, "class"),
            s(l, "name"),
            s(l, "card"),
            s(l, "vram"),
            age(n(l, "age_s")),
            if l.get("yield_requested").and_then(Value::as_bool) == Some(true) {
                ", asked to yield"
            } else if l.get("yieldable").and_then(Value::as_bool) == Some(true) {
                ", yieldable"
            } else {
                ", not yieldable"
            },
            if waiting.is_empty() {
                String::new()
            } else {
                format!("; waiting: {}", waiting.join(", "))
            }
        ));
    }
    for w in arr(st, "queue").iter().filter(|w| hit(w)) {
        let max = w
            .get("max_wait_s")
            .and_then(Value::as_u64)
            .map_or(String::new(), |m| {
                format!(
                    " (max_wait {m}s{})",
                    if w.get("overdue").and_then(Value::as_bool) == Some(true) {
                        ", passed"
                    } else {
                        ""
                    }
                )
            });
        out.push_str(&format!(
            "queued {} {}/{} for {}{max}: {}\n",
            s(w, "kind"),
            s(w, "class"),
            s(w, "name"),
            age(n(w, "wait_s")),
            s(w, "why")
        ));
    }
    out
}

pub(super) fn s<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or("?")
}

pub(super) fn n(v: &Value, key: &str) -> u64 {
    v.get(key).and_then(Value::as_u64).unwrap_or(0)
}

/// The text form of a status object.
fn render(st: &Value) -> String {
    let st = &text::clean(st);
    let mut out = String::new();
    let cards = arr(st, "cards");
    let many = cards.len() > 1;
    let mut put = |label: &str, text: String| {
        out.push_str(&format!("{label:<10} {text}\n"));
    };
    put(
        "state",
        format!(
            "{}   in-flight LLM {}   LLM idle {}s",
            s(st, "state"),
            n(st, "inflight_llm"),
            n(st, "llm_idle_s")
        ),
    );
    for c in cards.iter().filter(|_| many) {
        put("card", card_line(c));
    }
    if let (false, Some(dev)) = (many, st.get("device").and_then(Value::as_str)) {
        put("device", dev.to_owned());
    }
    if let (false, Some(v)) = (many, st.get("vram").filter(|v| v.is_object())) {
        let gtt = match v.get("gtt_mib").and_then(Value::as_u64) {
            Some(g) if g > 0 => format!("   gtt {g} MiB"),
            _ => String::new(),
        };
        put(
            "vram",
            format!("{}/{} MiB{gtt}", n(v, "used_mib"), n(v, "total_mib")),
        );
    }
    if let (false, Some(e)) = (many, st.get("vram_error").and_then(Value::as_str)) {
        put("vram", format!("unreadable: {e}"));
    }
    match st.get("backend") {
        Some(Value::String(e)) => put("backend", e.clone()),
        Some(b) => {
            if let Some(models) = b.get("models").and_then(Value::as_array) {
                let list: Vec<String> = models.iter().map(model_line).collect();
                let text = if list.is_empty() {
                    "empty".to_owned()
                } else {
                    list.join(", ")
                };
                put("backend", text);
            }
            if let Some(e) = b.get("error").and_then(Value::as_str) {
                put("backend", e.to_owned());
            }
        }
        None => {}
    }
    if let Some(im) = st.get("immich").filter(|v| v.is_object()) {
        put("immich", immich_line(im));
    }
    if let Some(d) = st.get("desktop").filter(|v| v.is_object()) {
        put("desktop", desktop_line(d));
        if let Some(c) = d.get("last_check").filter(|c| c.is_object()) {
            put("", format!("journal {}", check_line(c)));
        }
    }
    if let Some(h) = st.get("model_hold").filter(|v| v.is_object()) {
        put("holding", hold_line(h));
    }
    for l in arr(st, "leases") {
        let y = if l.get("yield_requested").and_then(Value::as_bool) == Some(true) {
            " YIELD REQUESTED"
        } else {
            ""
        };
        let pid = l
            .get("pid")
            .and_then(Value::as_u64)
            .map_or("-".to_owned(), |p| p.to_string());
        let on = if many {
            format!(" on {}", s(l, "card"))
        } else {
            String::new()
        };
        let each = if arr(l, "cards").len() > 1 {
            " each"
        } else {
            ""
        };
        put(
            "lease",
            format!(
                "{} {}/{}{on} vram={}{each} {}s pid={pid}{y}",
                s(l, "id"),
                s(l, "class"),
                s(l, "name"),
                s(l, "vram"),
                n(l, "age_s")
            ),
        );
    }
    for h in arr(st, "holds") {
        put("hold", hold_text(h));
    }
    if let Some(line) = watch_line(st) {
        put("watch", line);
    }
    for w in arr(st, "queue") {
        let vram = w
            .get("vram")
            .and_then(Value::as_str)
            .map_or(String::new(), |v| format!("vram={v} "));
        let on = if many {
            format!(" on {}", s(w, "card"))
        } else {
            String::new()
        };
        put(
            "queued",
            format!(
                "{} {}/{}{on} {vram}{}s{}  {}",
                s(w, "kind"),
                s(w, "class"),
                s(w, "name"),
                n(w, "wait_s"),
                if w.get("overdue").and_then(Value::as_bool) == Some(true) {
                    " (past max_wait)"
                } else {
                    ""
                },
                s(w, "why")
            ),
        );
    }
    if let Some(ws) = st.get("wait_stats").and_then(Value::as_object) {
        for (class, v) in ws {
            let count = n(v, "count").max(1) as f64;
            let f = |k: &str| v.get(k).and_then(Value::as_f64).unwrap_or(0.0);
            put(
                "waits",
                format!(
                    "{class}: {} served, mean {:.0}s, max {:.0}s, last {:.0}s, {} past max_wait",
                    n(v, "count"),
                    f("total_s") / count,
                    f("max_s"),
                    f("last_s"),
                    n(v, "over_max_wait")
                ),
            );
        }
    }
    let history = arr(st, "history");
    if !history.is_empty() {
        out.push_str("recent\n");
        for h in &history[history.len().saturating_sub(8)..] {
            let t = h
                .get("t")
                .and_then(Value::as_u64)
                .map_or_else(String::new, clock);
            out.push_str(&format!("  {t} {}\n", s(h, "msg")));
        }
    }
    out
}

/// Local wall-clock time of a Unix timestamp, as HH:MM:SS.
pub(super) fn clock(t: u64) -> String {
    #[cfg(unix)]
    {
        use nix::libc;
        let secs = t as libc::time_t;
        // SAFETY: localtime_r only writes into the struct we pass.
        let mut tm: libc::tm = unsafe { std::mem::zeroed() };
        if !unsafe { libc::localtime_r(&secs, &mut tm) }.is_null() {
            return format!("{:02}:{:02}:{:02}", tm.tm_hour, tm.tm_min, tm.tm_sec);
        }
    }
    let d = t % 86_400;
    format!("{:02}:{:02}:{:02}", d / 3600, d / 60 % 60, d % 60)
}

/// `gpu0  nvidia:0  jobs  1024/8192 MiB  llm` for one entry of `cards`.
fn card_line(c: &Value) -> String {
    let vram = match c.get("vram").filter(|v| v.is_object()) {
        Some(v) => format!("{}/{} MiB", n(v, "used_mib"), n(v, "total_mib")),
        None => match c.get("vram_error").and_then(Value::as_str) {
            Some(e) => format!("unreadable: {e}"),
            None => "?".to_owned(),
        },
    };
    let llm = if c.get("llm").and_then(Value::as_bool) == Some(true) {
        "  llm"
    } else {
        ""
    };
    format!(
        "{}  {}  {}  {vram}{llm}",
        s(c, "name"),
        s(c, "device"),
        s(c, "state")
    )
}

pub(super) fn arr<'a>(v: &'a Value, key: &str) -> &'a [Value] {
    v.get(key)
        .and_then(Value::as_array)
        .map_or(&[], Vec::as_slice)
}

/// `state   backlog N   queues paused by gpuq   error` for the `immich` object.
pub(super) fn immich_line(im: &Value) -> String {
    let mut line = s(im, "state").to_owned();
    if let Some(b) = im.get("backlog").and_then(Value::as_u64) {
        line.push_str(&format!("   backlog {b}"));
    }
    if im.get("paused_by_gpuq").and_then(Value::as_bool) == Some(true) {
        line.push_str("   queues paused by gpuq");
    }
    if let Some(e) = im.get("error").and_then(Value::as_str) {
        line.push_str(&format!("   error: {e}"));
    }
    line
}

/// `2 llm requests for strata-iq3s behind recorder (qwen3.8-27b-rec) for 1m5s`.
pub(super) fn hold_line(h: &Value) -> String {
    let models: Vec<&str> = arr(h, "models").iter().filter_map(Value::as_str).collect();
    let held = n(h, "held");
    format!(
        "{held} LLM request{} for {} behind {} ({}) for {}",
        if held == 1 { "" } else { "s" },
        models.join(", "),
        s(h, "behind_class"),
        s(h, "behind_model"),
        age(n(h, "since_s"))
    )
}

/// `mygame running (game) · factorio idle` for the `watch` list, if there is one.
pub(super) fn watch_line(st: &Value) -> Option<String> {
    let yes = |w: &Value, key: &str| w.get(key).and_then(Value::as_bool) == Some(true);
    let one = |w: &Value| {
        let mut text = if yes(w, "released") {
            format!("{} running, not held", s(w, "name"))
        } else if yes(w, "running") {
            format!("{} running ({})", s(w, "name"), s(w, "class"))
        } else {
            format!("{} idle", s(w, "name"))
        };
        match w.get("stop_if").and_then(Value::as_str) {
            Some("not stopped") => text.push_str(", stop_if program could NOT be stopped"),
            Some(_) => text.push_str(", stop_if program running"),
            None => {}
        }
        text
    };
    let all = arr(st, "watch");
    let runs = |w: &&Value| yes(w, "running");
    // With many rules, those with nothing to say are only counted.
    let few = all.len() <= 3;
    let mut rules: Vec<String> = all.iter().filter(|w| few || runs(w)).map(one).collect();
    let idle = all.len() - rules.len();
    if idle > 0 {
        rules.push(format!("{idle} idle"));
    }
    (!rules.is_empty()).then(|| rules.join(" · "))
}

/// `released (stopped) 2m5s: why` for the `desktop` object.
pub(super) fn desktop_line(d: &Value) -> String {
    let how = d
        .get("how")
        .and_then(|h| {
            h.as_str()
                .map(str::to_owned)
                .or_else(|| h.as_object()?.keys().next().cloned())
        })
        .map_or(String::new(), |h| format!(" ({h})"));
    let mut line = format!(
        "{}{how} {}: {}",
        s(d, "state"),
        age(n(d, "since_s")),
        s(d, "why")
    );
    if let Some(h) = d.get("hold_s").and_then(Value::as_u64) {
        line.push_str(&format!("   hold {}", age(h)));
    }
    line
}

/// `clean after the release` or `2 errors, 1 core dump after the release`.
pub(super) fn check_line(c: &Value) -> String {
    let after = c.get("after").and_then(Value::as_str).unwrap_or("change");
    if c.get("clean").and_then(Value::as_bool) == Some(true) {
        return format!("clean after the {after}");
    }
    let count = |k: &str| c.get(k).and_then(Value::as_array).map_or(0, Vec::len);
    let plural =
        |n: usize, one: &str, many: &str| format!("{n} {}", if n == 1 { one } else { many });
    let mut parts = Vec::new();
    for (k, one, many) in [
        ("errors", "error", "errors"),
        ("coredumps", "core dump", "core dumps"),
        ("new_failed_units", "failed unit", "failed units"),
    ] {
        let k_n = count(k);
        if k_n > 0 {
            parts.push(plural(k_n, one, many));
        }
    }
    format!("{} after the {after}", parts.join(", "))
}

/// `45s`, `2m5s`, `3h4m`.
pub(super) fn age(s: u64) -> String {
    match s {
        0..=59 => format!("{s}s"),
        60..=3599 => format!("{}m{}s", s / 60, s % 60),
        _ => format!("{}h{}m", s / 3600, s / 60 % 60),
    }
}

/// `model (state)` for one entry of the backend's model list.
pub(super) fn model_line(m: &Value) -> String {
    match m {
        Value::String(name) => name.clone(),
        _ => {
            let name = ["model", "name", "id"]
                .iter()
                .find_map(|k| m.get(*k).and_then(Value::as_str))
                .unwrap_or("?");
            match m.get("state").and_then(Value::as_str) {
                Some(state) => format!("{name} ({state})"),
                None => name.to_owned(),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn renders_models_and_vram() {
        let st = json!({
            "state": "llm", "inflight_llm": 1, "llm_idle_s": 3, "device": "fake:0",
            "vram": {"used_mib": 100, "total_mib": 200, "gtt_mib": 0},
            "backend": {"models": [{"model": "big", "state": "ready"}]},
            "leases": [], "queue": [], "history": []
        });
        let t = render(&st);
        assert!(t.contains("big (ready)"), "{t}");
        assert!(t.contains("100/200 MiB\n"), "{t}");
        assert!(t.contains("device     fake:0"), "{t}");
    }

    #[test]
    fn history_shows_clock_times() {
        let st = json!({"state": "llm", "history": [{"t": 1_792_177_510u64, "msg": "grant x"}]});
        let t = render(&st);
        let line = t.lines().find(|l| l.contains("grant x")).unwrap();
        let clock = line.split_whitespace().next().unwrap();
        assert!(!t.contains("1792177510"), "{t}");
        assert_eq!(clock.len(), 8, "{line}");
        assert_eq!(clock.matches(':').count(), 2, "{line}");
    }

    #[test]
    fn renders_one_line_per_card() {
        let st = json!({
            "state": "llm", "device": "nvidia:0", "inflight_llm": 0, "llm_idle_s": 0,
            "vram": {"used_mib": 1, "total_mib": 2},
            "cards": [
                {"name": "gpu0", "device": "nvidia:0", "state": "llm", "llm": true,
                 "vram": {"used_mib": 100, "total_mib": 200}},
                {"name": "gpu1", "device": "nvidia:1", "state": "jobs", "llm": false,
                 "vram": null, "vram_error": "gone"}
            ],
            "leases": [{"id": "a1", "card": "gpu1", "class": "batch", "name": "job",
                        "vram": "all", "age_s": 3, "pid": 7}],
            "queue": [{"kind": "job", "card": "any", "class": "batch", "name": "w",
                       "vram": "512MiB", "wait_s": 2, "why": "busy"}],
            "history": []
        });
        let t = render(&st);
        assert!(
            t.contains("card       gpu0  nvidia:0  llm  100/200 MiB  llm\n"),
            "{t}"
        );
        assert!(
            t.contains("gpu1  nvidia:1  jobs  unreadable: gone\n"),
            "{t}"
        );
        assert!(t.contains("job on gpu1 vram=all"), "{t}");
        assert!(t.contains("w on any vram=512MiB"), "{t}");
        assert!(!t.contains("device "), "{t}");
    }

    #[test]
    fn renders_a_lease_on_two_cards() {
        let st = json!({
            "state": "jobs",
            "cards": [
                {"name": "gpu0", "device": "amd:0000:03:00.0", "state": "jobs", "llm": true,
                 "vram": {"used_mib": 9000, "total_mib": 24560}},
                {"name": "gpu1", "device": "amd:0000:04:00.0", "state": "jobs", "llm": false,
                 "vram": {"used_mib": 9000, "total_mib": 16368}}
            ],
            "leases": [{"id": "L1-1", "card": "gpu0,gpu1", "cards": ["gpu0", "gpu1"],
                        "class": "batch", "name": "train", "vram": "8192MiB", "age_s": 5,
                        "pid": 9}],
            "queue": [{"kind": "job", "card": "any 2", "class": "batch", "name": "next",
                       "vram": "all", "wait_s": 1, "why": "0 of 2 cards ready"}],
            "history": []
        });
        let t = render(&st);
        assert!(
            t.contains("L1-1 batch/train on gpu0,gpu1 vram=8192MiB each 5s pid=9"),
            "{t}"
        );
        assert!(t.contains("next on any 2 vram=all"), "{t}");
    }

    #[test]
    fn renders_one_immich_line() {
        let st = json!({"state": "llm", "immich": {"state": "serving", "backlog": 120,
            "paused_by_gpuq": false, "error": null}});
        assert!(render(&st).contains("immich     serving   backlog 120\n"));
        let st = json!({"state": "llm", "immich": {"state": "idle", "backlog": null,
            "paused_by_gpuq": true, "error": "no usable API key"}});
        let t = render(&st);
        assert!(
            t.contains("idle   queues paused by gpuq   error: no usable API key"),
            "{t}"
        );
        assert!(!render(&json!({"state": "llm"})).contains("immich"));
    }

    #[test]
    fn renders_a_model_hold() {
        let st = json!({"state": "llm", "model_hold": {"behind_class": "recorder",
            "behind_model": "qwen3.8-27b-rec", "held": 2, "models": ["strata-iq3s"],
            "since_s": 65}});
        assert!(render(&st).contains(
            "holding    2 LLM requests for strata-iq3s behind recorder (qwen3.8-27b-rec) for 1m5s\n"
        ));
    }

    #[test]
    fn renders_the_desktop() {
        let st = json!({"state": "llm", "desktop": {"state": "released", "how": "stopped",
            "since_s": 3700, "why": "kept released: model big loaded",
            "last_check": {"after": "release", "clean": true}}});
        let t = render(&st);
        assert!(
            t.contains("desktop    released (stopped) 1h1m: kept released: model big loaded\n"),
            "{t}"
        );
        assert!(t.contains("journal clean after the release"), "{t}");
        let st = json!({"state": "llm", "desktop": {"state": "released",
            "how": {"moved": {"auto_restore": false}}, "since_s": 5, "why": "moved"}});
        assert!(render(&st).contains("released (moved) 5s: moved"));
        assert!(!render(&json!({"state": "llm"})).contains("desktop"));
    }

    #[test]
    fn renders_the_watch_rules_on_one_line() {
        let st = json!({"state": "jobs", "watch": [
            {"name": "mygame", "class": "game", "running": true, "released": false,
             "stop_if": "not stopped"},
            {"name": "steam", "class": "game", "running": false, "released": false},
            {"name": "other", "class": "game", "running": true, "released": true}]});
        let t = render(&st);
        assert!(
            t.contains(
                "watch      mygame running (game), stop_if program could NOT be stopped · \
                 steam idle · other running, not held\n"
            ),
            "{t}"
        );
        assert!(!render(&json!({"state": "llm"})).contains("watch"));
        let rule = |name: &str, running: bool| json!({"name": name, "class": "game", "running": running, "released": false});
        let many = ["a", "b", "c", "d", "e"].map(|n| rule(n, n == "c"));
        let out = render(&json!({"state": "jobs", "watch": many}));
        assert!(
            out.contains("watch      c running (game) · 4 idle"),
            "{out}"
        );
    }

    #[test]
    fn renders_vram_error() {
        let st = json!({"state": "llm", "vram": null, "vram_error": "no card"});
        assert!(render(&st).contains("unreadable: no card"));
    }
}
