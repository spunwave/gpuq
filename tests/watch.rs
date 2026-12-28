// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 spunwave

//! `[[watch]]`: matching on a fake `/proc`, and the holds that follow from it. No GPU, and no
//! process is started.
#![cfg(unix)]

mod common;

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::symlink;
use std::path::Path;
use std::time::Duration;

use common::*;
use gpuq::api::Holds;
use gpuq::arbiter::{ClassRules, Classes, Status, Vram};
use gpuq::config::{Config, Matcher, Watch, Watcher as Shared};
use gpuq::workload::watch::{matching, run, scan, Board, Setup, Source};
use tokio::sync::watch;
use tokio::time::sleep;

const ME: u32 = 1000;
const SCOPE: &str = "/user.slice/user-1000.slice/user@1000.service/app.slice/\
app-flatpak-org.example.Game-77.scope";

fn proc_entry(root: &Path, pid: u32, uid: u32, state: &str, exe: &str, cmd: &str, cgroup: &str) {
    let p = root.join(pid.to_string());
    fs::create_dir_all(&p).unwrap();
    fs::write(
        p.join("status"),
        format!("Name:\tx\nState:\t{state} (x)\nUid:\t{uid}\t{uid}\t{uid}\t{uid}\n"),
    )
    .unwrap();
    fs::write(p.join("cmdline"), cmd.replace(' ', "\0") + "\0").unwrap();
    fs::write(p.join("cgroup"), format!("0::{cgroup}\n")).unwrap();
    symlink(exe, p.join("exe")).unwrap();
}

fn game(root: &Path, pid: u32) {
    proc_entry(
        root,
        pid,
        ME,
        "S",
        "/app/bin/mygame",
        "/proc/self/exe --",
        SCOPE,
    );
}

fn end(root: &Path, pid: u32) {
    fs::remove_dir_all(root.join(pid.to_string())).unwrap();
}

fn rule() -> Watch {
    Watch {
        name: "mygame".into(),
        class: "game".into(),
        cgroup: vec!["app-flatpak-org.example.Game-*.scope".into()],
        release_after: ms(300),
        ..Watch::default()
    }
}

fn found(root: &Path, rule: Watch) -> Option<u32> {
    scan(root, ME, &[rule.matcher()]).unwrap()[0]
}

#[test]
fn every_list_given_must_match() {
    let d = tempfile::tempdir().unwrap();
    game(d.path(), 100);
    let with = |exe: &[&str], cmdline: &[&str]| Watch {
        exe: exe.iter().map(|s| (*s).to_owned()).collect(),
        cmdline: cmdline.iter().map(|s| (*s).to_owned()).collect(),
        ..rule()
    };
    assert_eq!(found(d.path(), rule()), Some(100));
    assert_eq!(found(d.path(), with(&["other", "mygame"], &[])), Some(100));
    assert_eq!(found(d.path(), with(&[], &["self/exe --"])), Some(100));
    assert_eq!(found(d.path(), with(&["sob"], &[])), None);
    assert_eq!(found(d.path(), with(&["mygame"], &["nowhere"])), None);
}

#[test]
fn other_users_and_zombies_do_not_count() {
    let d = tempfile::tempdir().unwrap();
    proc_entry(
        d.path(),
        100,
        ME + 1,
        "S",
        "/app/bin/mygame",
        "mygame",
        SCOPE,
    );
    proc_entry(d.path(), 101, ME, "Z", "/app/bin/mygame", "mygame", SCOPE);
    assert_eq!(found(d.path(), rule()), None);
    assert!(scan(&d.path().join("missing"), ME, &[rule().matcher()]).is_none());
}

#[test]
fn config_needs_an_exclusive_class_and_something_to_match() {
    let ok = "[class.game]\npriority = 0\nexclusive = true\n\
              [[watch]]\nname = \"g\"\nclass = \"game\"\nexe = [\"g\"]\n";
    let cfg = Config::from_toml_str(ok).unwrap();
    assert_eq!(cfg.watch[0].release_after, Duration::from_secs(5));
    assert!(Config::default().watch.is_empty());
    for bad in [
        ok.replace("exclusive = true", "exclusive = false"),
        ok.replace("exe = [\"g\"]", ""),
        ok.replace("exe = [\"g\"]", "cmdline = [\"\"]"),
        ok.replace("exe = [\"g\"]", "cgroup = [\"*\"]"),
        ok.replace("name = \"g\"", "name = \"a b\""),
    ] {
        assert!(Config::from_toml_str(&bad).is_err(), "{bad}");
    }
}

#[test]
fn the_example_is_valid() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/game-watch.toml");
    let cfg = Config::load(Some(&path)).unwrap();
    assert_eq!(cfg.watch.len(), 1);
}

// ------------------------------------------------------------------------------ with holds

async fn rig(preload: bool) -> Rig {
    rig_with(preload, Vec::new()).await
}

/// `on_hold` is the game class's.
async fn rig_with(preload: bool, on_hold: Vec<String>) -> Rig {
    let mut rules: BTreeMap<String, ClassRules> = [("llm", 1), ("batch", 4)]
        .into_iter()
        .map(|(k, prio)| {
            let r = ClassRules {
                prio,
                ..ClassRules::default()
            };
            (k.to_owned(), r)
        })
        .collect();
    let game = ClassRules {
        prio: 0,
        exclusive: true,
        unload_llm: true,
        on_hold,
        ..ClassRules::default()
    };
    rules.insert("game".into(), game);
    let server = ClassRules {
        prio: 9,
        exclusive: true,
        ..ClassRules::default()
    };
    rules.insert("llmserver".into(), server);
    let classes = Classes::with_rules(rules, BTreeMap::new()).unwrap();
    Rig::start_with(preload, None, move |s| s.classes = classes).await
}

struct Watcher {
    board: Board,
    setup: watch::Sender<Setup>,
    stop: watch::Sender<bool>,
    task: tokio::task::JoinHandle<()>,
}

fn watcher(rig: &Rig, root: &Path, holds: &Holds, rules: Vec<Watch>) -> Watcher {
    watcher_with(rig, root, holds, rules, Vec::new())
}

/// What a reload would send, with the timings of the tests.
fn setup(rules: Vec<Watch>, on_event: Vec<String>) -> Setup {
    let shared = Shared {
        poll: ms(20),
        stop_after: ms(100),
        stop_every: ms(100),
        on_event,
        ..Shared::default()
    };
    Setup {
        rules,
        shared,
        stamps: Vec::new(),
    }
}

fn watcher_with(
    rig: &Rig,
    root: &Path,
    holds: &Holds,
    rules: Vec<Watch>,
    on_event: Vec<String>,
) -> Watcher {
    let source = Source {
        proc_root: root.to_owned(),
        uid: ME,
        poll: ms(20),
        stop_after: ms(100),
        stop_every: ms(100),
        stop_tries: 3,
    };
    let (stop, rx) = watch::channel(false);
    let board = Board::new(&rules);
    let (setup_tx, setup_rx) = watch::channel(setup(rules, on_event));
    let task = tokio::spawn(run(
        setup_rx,
        source,
        rig.handle.clone(),
        holds.clone(),
        board.clone(),
        rx,
    ));
    Watcher {
        board,
        setup: setup_tx,
        stop,
        task,
    }
}

fn held(st: &Status) -> bool {
    st.leases.iter().any(|l| l.name == "watch:mygame")
}

#[tokio::test]
async fn holds_while_the_program_runs() {
    let d = tempfile::tempdir().unwrap();
    let rig = rig(true).await;
    let holds = Holds::new(None);
    let _w = watcher(&rig, d.path(), &holds, vec![rule()]);
    sleep(ms(100)).await;
    assert!(holds.list().is_empty());

    // A launcher, then the game it starts: the launcher leaving changes nothing.
    game(d.path(), 100);
    rig.wait_for(|st, card| held(st) && card.lock().loaded.is_empty())
        .await;
    game(d.path(), 101);
    end(d.path(), 100);
    sleep(ms(500)).await;
    assert!(held(&rig.status().await));

    // Gone for less than the grace, then back.
    end(d.path(), 101);
    sleep(ms(100)).await;
    game(d.path(), 102);
    sleep(ms(400)).await;
    assert!(held(&rig.status().await));

    end(d.path(), 102);
    rig.wait_for(|st, _| !held(st)).await;
}

#[tokio::test]
async fn a_hold_released_by_hand_stays_released_until_the_next_run() {
    let d = tempfile::tempdir().unwrap();
    let rig = rig(true).await;
    let holds = Holds::new(None);
    let _w = watcher(&rig, d.path(), &holds, vec![rule()]);
    game(d.path(), 100);
    rig.wait_for(|st, _| held(st)).await;
    assert!(holds.stop("watch:mygame").await);
    sleep(ms(200)).await;
    assert!(holds.list().is_empty());

    end(d.path(), 100);
    sleep(ms(500)).await;
    game(d.path(), 101);
    rig.wait_for(|st, _| held(st)).await;
}

#[tokio::test]
async fn a_restored_hold_is_adopted_or_released() {
    let d = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    let file = state.path().join("holds.json");
    let rig = rig(true).await;
    let before = Holds::new(Some(file.clone()));
    let w = watcher(&rig, d.path(), &before, vec![rule()]);
    game(d.path(), 100);
    rig.wait_for(|st, _| held(st)).await;
    w.stop.send_replace(true);
    w.task.await.unwrap();
    // Stopping the watcher leaves the hold for the next run.
    assert_eq!(before.list().len(), 1);

    // The program still runs: the hold stays.
    let w = watcher(&rig, d.path(), &before, vec![rule()]);
    sleep(ms(500)).await;
    assert!(held(&rig.status().await));
    w.stop.send_replace(true);
    w.task.await.unwrap();

    // It ended while nobody looked: released after the grace.
    end(d.path(), 100);
    let w = watcher(&rig, d.path(), &before, vec![rule()]);
    rig.wait_for(|st, _| !held(st)).await;
    w.stop.send_replace(true);
    w.task.await.unwrap();

    // The entry left the config: released at once.
    game(d.path(), 101);
    let w = watcher(&rig, d.path(), &before, vec![rule()]);
    rig.wait_for(|st, _| held(st)).await;
    w.stop.send_replace(true);
    w.task.await.unwrap();
    let _w = watcher(&rig, d.path(), &before, Vec::new());
    rig.wait_for(|st, _| !held(st)).await;
}

/// A model server run as a managed service: its placeholder lease is asked to yield although the desktop and the server fill the card far past the baseline.
#[tokio::test]
async fn a_yieldable_holder_is_asked_to_leave_a_full_card() {
    let d = tempfile::tempdir().unwrap();
    let rig = rig(false).await;
    // In use before the lease is taken, so that it is part of the baseline.
    rig.card.lock().extra = 15_000;
    let holds = Holds::new(None);
    let server = rig
        .handle
        .acquire(request("llmserver", Vram::WholeCard, true, "server"))
        .await
        .unwrap();
    let _w = watcher(&rig, d.path(), &holds, vec![rule()]);
    game(d.path(), 100);
    tokio::time::timeout(secs(5.0), server.yield_wanted())
        .await
        .expect("asked to yield");
    assert!(!held(&rig.status().await), "not before the server has left");
    drop(server);
    rig.wait_for(|st, _| held(st)).await;
}

// ------------------------------------------------------------------------------ stop_if

/// A stop command that only notes that it ran, and fails.
fn failing_stop(log: &Path) -> Vec<String> {
    let script = format!("echo \"$GPUQ_NAME\" >> {}; exit 1", log.display());
    vec!["/bin/sh".into(), "-c".into(), script]
}

fn runs(log: &Path) -> usize {
    fs::read_to_string(log).unwrap_or_default().lines().count()
}

fn with_stop_if() -> Watch {
    Watch {
        stop_if: Some(Matcher {
            exe: vec!["model-server".into()],
            ..Matcher::default()
        }),
        ..rule()
    }
}

fn server(root: &Path, pid: u32) {
    let exe = "/usr/bin/model-server";
    proc_entry(root, pid, ME, "S", exe, "model-server", "/user.slice");
}

#[tokio::test]
async fn a_server_started_during_the_game_is_stopped_a_bounded_number_of_times() {
    let d = tempfile::tempdir().unwrap();
    let log = tempfile::tempdir().unwrap();
    let log = log.path().join("runs");
    let rig = rig_with(true, failing_stop(&log)).await;
    let holds = Holds::new(None);
    let w = watcher(&rig, d.path(), &holds, vec![with_stop_if()]);

    // Without the game nothing runs.
    server(d.path(), 200);
    sleep(ms(400)).await;
    assert_eq!(runs(&log), 0);
    end(d.path(), 200);

    game(d.path(), 100);
    rig.wait_for(|st, _| held(st)).await;
    // The grant's own on_hold.
    sleep(ms(300)).await;
    assert_eq!(runs(&log), 1);

    server(d.path(), 201);
    sleep(ms(1500)).await;
    assert_eq!(runs(&log), 1 + 3);
    assert_eq!(w.board.list()[0].stop_if, Some("not stopped"));
    assert!(fs::read_to_string(&log).unwrap().contains("watch:mygame"));

    // Gone and started again: tried again.
    end(d.path(), 201);
    sleep(ms(200)).await;
    assert_eq!(w.board.list()[0].stop_if, None);
    server(d.path(), 202);
    sleep(ms(1500)).await;
    assert_eq!(runs(&log), 1 + 2 * 3);
}

#[test]
fn stop_if_needs_something_to_match_and_an_on_hold() {
    let ok = "[class.game]\npriority = 0\nexclusive = true\non_hold = [\"true\"]\n\
              [[watch]]\nname = \"g\"\nclass = \"game\"\nexe = [\"g\"]\n\
              stop_if = { cmdline = [\"server\"] }\n";
    Config::from_toml_str(ok).unwrap();
    for bad in [
        ok.replace("on_hold = [\"true\"]\n", ""),
        ok.replace("cmdline = [\"server\"]", ""),
        ok.replace("cmdline = [\"server\"]", "cmdline = [\"\"]"),
        ok.replace("cmdline", "cmd"),
    ] {
        assert!(Config::from_toml_str(&bad).is_err(), "{bad}");
    }
}

// ------------------------------------------------------------------------------ rules

/// The commented-out rules of the example, against processes shaped like the ones they name.
#[test]
fn the_example_rules_for_other_games_match() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/game-watch.toml");
    let text = fs::read_to_string(path).unwrap();
    let (_, others) = text.split_once("# --- other games").unwrap();
    let toml: String = others
        .lines()
        .skip(1)
        .filter_map(|l| l.strip_prefix("#~ "))
        .map(|l| format!("{l}\n"))
        .collect();
    let toml = format!("[class.game]\npriority = 0\nexclusive = true\n{toml}");
    let rules = Config::from_toml_str(&toml).unwrap().watch;

    let d = tempfile::tempdir().unwrap();
    let steam = "/home/u/.local/share/Steam";
    let reaper = format!("{steam}/ubuntu12_32/reaper");
    let proc = |pid, exe: &str, cmd: &str| proc_entry(d.path(), pid, ME, "S", exe, cmd, "/a");
    // Steam itself and its helpers are not games.
    proc(10, &format!("{steam}/ubuntu12_32/steam"), "steam -silent");
    for rule in &rules {
        assert_eq!(found(d.path(), rule.clone()), None, "{}", rule.name);
    }
    let cmd = format!("{reaper} SteamLaunch AppId=570 -- proton waitforexitandrun dota2.exe");
    proc(11, &reaper, &cmd);
    proc(
        12,
        "/usr/lib/wine/wine64-preloader",
        "Z:/g/Cyberpunk2077.exe",
    );
    proc(13, "/opt/factorio/bin/x64/factorio", "factorio");
    let by_name: BTreeMap<&str, Option<u32>> = rules
        .iter()
        .map(|r| (r.name.as_str(), found(d.path(), r.clone())))
        .collect();
    assert_eq!(by_name["steam"], Some(11));
    assert_eq!(by_name["cyberpunk"], Some(12));
    assert_eq!(by_name["factorio"], Some(13));
    assert_eq!(by_name.len(), 3);
}

#[test]
fn matching_lists_every_process_of_this_user() {
    let d = tempfile::tempdir().unwrap();
    game(d.path(), 101);
    game(d.path(), 100);
    proc_entry(
        d.path(),
        102,
        ME + 1,
        "S",
        "/app/bin/mygame",
        "mygame",
        SCOPE,
    );
    let found = matching(d.path(), ME, &rule().matcher()).unwrap();
    let pids: Vec<u32> = found.iter().map(|f| f.pid).collect();
    assert_eq!(pids, [100, 101]);
    assert_eq!(found[0].exe, "mygame");
    assert_eq!(found[0].cmdline, "/proc/self/exe --");
    assert_eq!(found[0].cgroup, SCOPE);
}

// ------------------------------------------------------------------------------ exe_list

#[test]
fn a_list_of_programs_matches_names_and_ends_of_paths() {
    let d = tempfile::tempdir().unwrap();
    let list = tempfile::NamedTempFile::new().unwrap();
    let text = "# games\n\nMyGame.exe\nother game\\othergame.exe\nfactorio\n";
    fs::write(list.path(), text).unwrap();
    let rule = Watch {
        name: "games".into(),
        exe_list: Some(list.path().into()),
        ..Watch::default()
    };
    let wine = "/usr/bin/wine64-preloader";
    let hit = |exe: &str, arg0: &str| {
        let p = d.path().join("7");
        let _ = fs::remove_dir_all(&p);
        proc_entry(d.path(), 7, ME, "S", exe, "x", "/a");
        // The path of a Windows program may hold spaces.
        fs::write(p.join("cmdline"), format!("{arg0}\0-windowed\0")).unwrap();
        found(d.path(), rule.clone()).is_some()
    };
    assert!(hit(wine, "Z:\\Games\\My Game\\mygame.EXE"));
    assert!(hit(wine, "mygame.exe"));
    assert!(hit(wine, "S:\\common\\Other Game\\othergame.exe"));
    assert!(hit("/opt/factorio/bin/x64/factorio", "./start"));
    assert!(!hit(wine, "C:\\other\\othergame.exe"), "the folder counts");
    assert!(!hit(wine, "C:\\notmygame.exe"), "whole names only");
    // Named only as an argument, as in an editor.
    assert!(!hit("/usr/bin/vim", "vim mygame.exe.txt"));

    // A missing list matches nothing, and says so.
    assert_eq!(rule.list_problem(), None);
    let missing = Watch {
        exe_list: Some(d.path().join("none")),
        ..rule.clone()
    };
    assert!(missing.list_problem().unwrap().contains("matches nothing"));
    assert_eq!(found(d.path(), missing), None);
}

// ------------------------------------------------------------------- [watcher], rules_dir

const SHARED: &str = r#"
[class.game]
priority = 0
exclusive = true
on_hold = ["~/bin/stop", "~/as-written"]

[watcher]
rules_dir = "watch.d"
poll_s = 2
stop_tries = 5

[watcher.defaults.game]
release_after_s = 7
stop_if = { exe = ["server"] }

[[watch]]
name = "own"
class = "game"
exe = ["own"]
release_after_s = 1
"#;

/// A config folder with `config.toml` and these files in `watch.d`.
fn config_dir(config: &str, files: &[(&str, &str)]) -> tempfile::TempDir {
    let d = tempfile::tempdir().unwrap();
    fs::write(d.path().join("config.toml"), config).unwrap();
    fs::create_dir(d.path().join("watch.d")).unwrap();
    for (name, text) in files {
        fs::write(d.path().join("watch.d").join(name), text).unwrap();
    }
    d
}

fn load(d: &tempfile::TempDir) -> Result<Config, String> {
    Config::load(Some(&d.path().join("config.toml"))).map_err(|e| e.to_string())
}

#[test]
fn rules_come_from_a_folder_and_take_the_defaults_of_their_class() {
    let b = "[[watch]]\nname = \"b\"\nclass = \"game\"\nexe_list = \"list.txt\"\n";
    let a = "[[watch]]\nname = \"a\"\nclass = \"game\"\nexe = [\"a\"]\n";
    let d = config_dir(
        SHARED,
        &[
            ("20-b.toml", b),
            ("10-a.toml", a),
            ("off.toml.off", "junk"),
            (".x.toml", "junk"),
        ],
    );
    let cfg = load(&d).unwrap();
    let names: Vec<_> = cfg.watch.iter().map(|w| w.name.as_str()).collect();
    assert_eq!(names, ["own", "a", "b"]);
    assert_eq!(cfg.watch[0].release_after, Duration::from_secs(1));
    assert_eq!(cfg.watch[1].release_after, Duration::from_secs(7));
    for w in &cfg.watch {
        assert_eq!(w.stop_if.as_ref().unwrap().exe, ["server"]);
    }
    let list = d.path().join("watch.d/list.txt");
    assert_eq!(cfg.watch[2].exe_list.as_deref(), Some(list.as_path()));
    assert_eq!(
        (cfg.watcher.poll, cfg.watcher.stop_tries),
        (Duration::from_secs(2), 5)
    );
    let home = std::env::var("HOME").unwrap();
    let want = [format!("{home}/bin/stop"), "~/as-written".to_owned()];
    assert_eq!(cfg.class["game"].on_hold, want);
}

#[test]
fn a_rule_file_can_only_hold_rules_and_errors_name_it() {
    let good = "[[watch]]\nname = \"a\"\nclass = \"game\"\nexe = [\"a\"]\n";
    for (bad, why) in [
        (
            format!("{good}[class.game]\non_hold = [\"evil\"]\n"),
            "only [[watch]]",
        ),
        (format!("{good}on_hold = [\"evil\"]\n"), "on_hold"),
        ("oops".to_owned(), "expected"),
        (String::new(), "no [[watch]]"),
    ] {
        let err = load(&config_dir(SHARED, &[("bad.toml", &bad)])).unwrap_err();
        assert!(err.contains("bad.toml") && err.contains(why), "{err}");
    }
    let twice = config_dir(SHARED, &[("1.toml", good), ("2.toml", good)]);
    assert!(load(&twice).unwrap_err().contains("duplicate name"));
}

#[test]
fn watcher_settings_are_checked() {
    let d = |from: &str, to: &str| load(&config_dir(&SHARED.replace(from, to), &[]));
    assert!(d("", "").is_ok());
    assert!(d("poll_s = 2", "poll_s = 0")
        .unwrap_err()
        .contains("poll_s"));
    assert!(d("defaults.game", "defaults.nope")
        .unwrap_err()
        .contains("nope"));
    assert!(d("release_after_s = 7", "releas = 7").is_err());
    assert!(d("\"watch.d\"", "\"missing\"")
        .unwrap_err()
        .contains("missing"));
}

/// With nothing but the example config, `rules_dir` switched on.
#[test]
fn the_example_rule_files_load() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples");
    let text = fs::read_to_string(root.join("game-watch.toml")).unwrap();
    let on = text.replace("# rules_dir = \"watch.d\"", "rules_dir = \"watch.d\"");
    assert_ne!(on, text);
    let d = config_dir(&on, &[]);
    for f in fs::read_dir(root.join("watch.d")).unwrap() {
        let f = f.unwrap();
        fs::copy(f.path(), d.path().join("watch.d").join(f.file_name())).unwrap();
    }
    let n = load(&d).unwrap().watch.len();
    assert!(n > 7, "{n} rules");
}

// ------------------------------------------------------------------ reload and on_event

#[tokio::test]
async fn new_rules_apply_while_it_runs() {
    let d = tempfile::tempdir().unwrap();
    let rig = rig(true).await;
    let holds = Holds::new(None);
    // Without any rule at first.
    let w = watcher(&rig, d.path(), &holds, vec![]);
    game(d.path(), 100);
    sleep(ms(100)).await;
    assert!(holds.list().is_empty());

    w.setup.send_replace(setup(vec![rule()], vec![]));
    rig.wait_for(|st, _| held(st)).await;
    let lease = holds.get("watch:mygame").unwrap().lease;

    // Another rule beside it: the hold of this one is the same as before.
    let other = Watch {
        name: "other".into(),
        cgroup: vec!["nothing".into()],
        ..rule()
    };
    w.setup
        .send_replace(setup(vec![other.clone(), rule()], vec![]));
    sleep(ms(200)).await;
    assert_eq!(holds.get("watch:mygame").unwrap().lease, lease);
    let names: Vec<_> = w
        .board
        .list()
        .into_iter()
        .map(|b| (b.name, b.running))
        .collect();
    assert_eq!(
        names,
        [("other".to_owned(), false), ("mygame".to_owned(), true)]
    );

    // Its rule goes, and so does the hold.
    w.setup.send_replace(setup(vec![other], vec![]));
    rig.wait_for(|st, _| !held(st)).await;
}

#[tokio::test]
async fn events_are_told_once() {
    let d = tempfile::tempdir().unwrap();
    let log = tempfile::NamedTempFile::new().unwrap();
    let rig = rig(true).await;
    let holds = Holds::new(None);
    let script = format!("echo \"$GPUQ_EVENT|$1\" >> {}", log.path().display());
    let on_event = ["sh", "-c", &script, "sh"].map(str::to_owned).to_vec();
    let told = || fs::read_to_string(log.path()).unwrap();
    let server = Matcher {
        exe: vec!["server".into()],
        ..Matcher::default()
    };
    // Two rules for the same game.
    let rules = ["mygame", "same"].map(|n| Watch {
        name: n.into(),
        stop_if: Some(server.clone()),
        ..rule()
    });
    let _w = watcher_with(&rig, d.path(), &holds, rules.to_vec(), on_event);
    proc_entry(d.path(), 50, ME, "S", "/bin/server", "server", "/a");
    sleep(ms(200)).await;
    assert_eq!(told(), "", "no game, nothing to tell");
    game(d.path(), 100);
    sleep(ms(80)).await;
    end(d.path(), 50);
    sleep(ms(300)).await;
    assert_eq!(
        told(),
        "running|gpuq: mygame is running\nstopped|gpuq: server has stopped\n"
    );
    end(d.path(), 100);
    sleep(ms(800)).await;
    let all = told();
    assert_eq!(all.lines().count(), 3, "{all}");
    assert!(
        all.lines().last().unwrap().starts_with("closed|gpuq: "),
        "{all}"
    );
}

#[test]
fn a_list_must_be_a_plain_file() {
    let d = tempfile::tempdir().unwrap();
    let pipe = d.path().join("pipe");
    let made = std::process::Command::new("mkfifo").arg(&pipe).status();
    assert!(made.unwrap().success());
    for path in ["/dev/zero".into(), pipe, d.path().into()] {
        let rule = Watch {
            exe_list: Some(path),
            ..rule()
        };
        let why = rule.list_problem().unwrap();
        assert!(why.contains("not a regular file"), "{why}");
        assert!(rule.problems("x").is_empty(), "it does not stop the daemon");
    }
}

#[tokio::test]
async fn another_card_is_held_after_a_reload() {
    let d = tempfile::tempdir().unwrap();
    let rig = rig(true).await;
    let holds = Holds::new(None);
    let w = watcher(&rig, d.path(), &holds, vec![rule()]);
    game(d.path(), 100);
    rig.wait_for(|st, _| held(st)).await;
    let first = holds.get("watch:mygame").unwrap();
    let name = rig.status().await.leases[0].card.clone();
    let named = Watch {
        card: Some(name.to_string()),
        ..rule()
    };
    w.setup.send_replace(setup(vec![named.clone()], vec![]));
    sleep(ms(300)).await;
    let second = holds.get("watch:mygame").unwrap();
    assert_eq!(second.card, named.card);
    assert_ne!(first.lease, second.lease);
    // Taken once, not at every look.
    sleep(ms(200)).await;
    assert_eq!(holds.get("watch:mygame").unwrap().lease, second.lease);
}

/// Two rules see the same server, and two programs of the class overlap.
#[tokio::test]
async fn rules_of_one_class_act_as_one() {
    let d = tempfile::tempdir().unwrap();
    let log = tempfile::tempdir().unwrap();
    let log = log.path().join("runs");
    let rig = rig_with(true, failing_stop(&log)).await;
    let holds = Holds::new(None);
    let tool = Watch {
        name: "tool".into(),
        exe: vec!["tool".into()],
        cgroup: vec![],
        ..with_stop_if()
    };
    let w = watcher(&rig, d.path(), &holds, vec![with_stop_if(), tool]);
    game(d.path(), 100);
    rig.wait_for(|st, _| held(st)).await;
    proc_entry(d.path(), 101, ME, "S", "/usr/bin/tool", "tool", "/a");
    sleep(ms(300)).await;
    assert_eq!(runs(&log), 1, "the grant's own");
    server(d.path(), 200);
    sleep(ms(1500)).await;
    assert_eq!(runs(&log), 1 + 3, "three tries in all, not for each rule");
    let shown: Vec<_> = w.board.list().iter().map(|b| b.stop_if).collect();
    assert_eq!(shown, [Some("not stopped"); 2]);

    // The first program goes: its hold stays for the second.
    let lease = holds.get("watch:mygame").unwrap().lease;
    end(d.path(), 100);
    sleep(ms(800)).await;
    assert_eq!(holds.get("watch:mygame").unwrap().lease, lease);
    assert_eq!(runs(&log), 1 + 3);
    end(d.path(), 101);
    sleep(ms(1000)).await;
    assert!(holds.list().is_empty());
}

#[tokio::test]
async fn a_server_that_ends_after_the_game_is_not_told() {
    let d = tempfile::tempdir().unwrap();
    let log = tempfile::NamedTempFile::new().unwrap();
    let rig = rig(true).await;
    let holds = Holds::new(None);
    let script = format!("echo \"$GPUQ_EVENT\" >> {}", log.path().display());
    let on_event = ["sh", "-c", &script].map(str::to_owned).to_vec();
    let _w = watcher_with(&rig, d.path(), &holds, vec![with_stop_if()], on_event);
    let told = || fs::read_to_string(log.path()).unwrap();
    server(d.path(), 200);
    server(d.path(), 201);
    game(d.path(), 100);
    sleep(ms(200)).await;
    // One of two processes of the server is not the server.
    end(d.path(), 200);
    sleep(ms(80)).await;
    assert!(!told().lines().any(|l| l == "stopped"), "{}", told());
    end(d.path(), 100);
    sleep(ms(800)).await;
    end(d.path(), 201);
    sleep(ms(200)).await;
    let all = told();
    assert!(!all.lines().any(|l| l == "stopped"), "{all}");
    assert_eq!(all.lines().last(), Some("closed"), "{all}");
}
