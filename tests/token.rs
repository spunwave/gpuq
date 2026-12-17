// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 spunwave

//! Where the daemon and its clients find the API token. One test: it changes the
//! environment of this process.

use std::path::Path;

use gpuq::config::token::{for_client, for_daemon, Source};
use gpuq::config::Api;

fn api(token: Option<&str>, file: Option<&Path>) -> Api {
    Api {
        token: token.map(str::to_owned),
        token_file: file.map(Path::to_path_buf),
        ..Api::default()
    }
}

#[test]
fn daemon_and_clients_look_in_the_same_order() {
    let dir = tempfile::tempdir().unwrap();
    std::env::set_var("XDG_STATE_HOME", dir.path());
    std::env::remove_var("GPUQ_TOKEN");
    let state = dir.path().join("gpuq/api-token");
    let shared = dir.path().join("shared/api-token");

    // Nothing configured: the daemon generates one in the state file, the client finds it.
    let (t, src) = for_daemon(&api(None, None)).unwrap();
    assert_eq!(src, Source::State(state.clone()));
    let found = for_client(Some(&api(None, None)));
    assert_eq!(found.token, Some((t.clone(), Source::State(state.clone()))));
    assert_eq!(
        for_daemon(&api(None, None)).unwrap().0,
        t,
        "kept across restarts"
    );

    // [api] token beats the state file, on both sides.
    let inline = api(Some("inline"), None);
    assert_eq!(
        for_daemon(&inline).unwrap(),
        ("inline".into(), Source::Config)
    );
    assert_eq!(
        for_client(Some(&inline)).token,
        Some(("inline".into(), Source::Config))
    );

    // [api] token_file: created by the daemon, read by the client.
    let file = api(None, Some(&shared));
    let (t, src) = for_daemon(&file).unwrap();
    assert_eq!(src, Source::File(shared.clone()));
    assert_eq!(
        for_client(Some(&file)).token,
        Some((t, Source::File(shared.clone())))
    );

    // A token file the client cannot read: it falls back, and says why in the 401 hint.
    let blocked = api(None, Some(dir.path()));
    let found = for_client(Some(&blocked));
    assert_eq!(
        found.token.as_ref().map(|t| &t.1),
        Some(&Source::State(state))
    );
    assert!(found.hint().contains("cannot read"), "{}", found.hint());

    // GPUQ_TOKEN beats everything.
    std::env::set_var("GPUQ_TOKEN", " from-env \n");
    assert_eq!(for_daemon(&file).unwrap(), ("from-env".into(), Source::Env));
    assert_eq!(
        for_client(Some(&file)).token,
        Some(("from-env".into(), Source::Env))
    );
    std::env::remove_var("GPUQ_TOKEN");

    // No token and nowhere to keep one: the daemon refuses, the client has nothing.
    std::env::remove_var("XDG_STATE_HOME");
    let home = std::env::var_os("HOME");
    std::env::remove_var("HOME");
    assert!(for_daemon(&api(None, None))
        .unwrap_err()
        .contains("token_file"));
    let found = for_client(None);
    assert!(found.token.is_none());
    assert!(found.hint().contains("GPUQ_TOKEN"), "{}", found.hint());
    if let Some(h) = home {
        std::env::set_var("HOME", h);
    }
}
