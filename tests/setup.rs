// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 spunwave

//! `gpuq setup` and `install.sh`, as a normal user in a temporary home. A fake `systemctl`
//! starts and stops a real daemon, and a fake `curl` serves a release made here, so nothing on
//! this machine changes. Skipped as root: that would set up the machine itself.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const GPUQ: &str = env!("CARGO_BIN_EXE_gpuq");

struct Home {
    dir: tempfile::TempDir,
    port: u16,
}

impl Drop for Home {
    fn drop(&mut self) {
        let _ = self
            .cmd("systemctl")
            .args(["--user", "stop", "gpuq.service"])
            .output();
    }
}

fn script(path: &Path, text: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

impl Home {
    /// None as root, or without the tools the scripts here use.
    fn new() -> Option<Home> {
        if nix::unistd::Uid::effective().is_root() {
            eprintln!("skipped: running as root");
            return None;
        }
        let dir = tempfile::tempdir().unwrap();
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let h = Home { dir, port };
        // Enough of `systemctl --user` for one unit. The system manager knows no gpuq.
        script(
            &h.path("fake/systemctl"),
            r#"#!/bin/sh
echo "$*" >> "$HOME/systemctl.log"
[ "$1" = --user ] || exit 4
shift
unit=$HOME/.config/systemd/user/gpuq.service
pid=$HOME/pid
running() { [ -e "$pid" ] && kill -0 "$(cat "$pid")" 2>/dev/null; }
start() {
    [ -e "$unit" ] || exit 5
    running && return
    $(sed -n 's/^ExecStart=//p' "$unit") > "$HOME/daemon.log" 2>&1 &
    echo $! > "$pid"
}
stop() {
    running || return 0
    kill "$(cat "$pid")"
    while running; do sleep 0.05; done
}
case $1 in
is-active) if running; then echo active; else echo inactive; fi ;;
is-enabled) if [ -e "$HOME/enabled" ]; then echo enabled; else echo disabled; fi ;;
cat) cat "$unit" ;;
enable) touch "$HOME/enabled"; start ;;
disable) rm -f "$HOME/enabled"; stop ;;
restart) stop; start ;;
stop) stop ;;
esac
"#,
        );
        script(
            &h.path("fake/loginctl"),
            "#!/bin/sh\necho \"$*\" >> \"$HOME/loginctl.log\"\n",
        );
        Some(h)
    }

    fn path(&self, p: &str) -> PathBuf {
        self.dir.path().join(p)
    }

    fn config(&self) -> PathBuf {
        self.path(".config/gpuq/config.toml")
    }

    /// A config that needs no GPU and no fixed port.
    fn write_config(&self) -> String {
        let text = format!(
            "[llm]\nbackend = \"none\"\n[api]\nport = {}\n[gpu]\nvendor = \"command\"\n\
             command = [\"echo\", \"100 24000\"]\n",
            self.port
        );
        fs::create_dir_all(self.config().parent().unwrap()).unwrap();
        fs::write(self.config(), &text).unwrap();
        text
    }

    fn cmd(&self, program: &str) -> Command {
        let mut path = self.path("fake").into_os_string();
        path.push(":");
        path.push(std::env::var_os("PATH").unwrap());
        let mut c = Command::new(program);
        c.env("PATH", path)
            .env("HOME", self.dir.path())
            .env("GPUQ_API", format!("127.0.0.1:{}", self.port))
            .env_remove("XDG_CONFIG_HOME")
            .env_remove("XDG_STATE_HOME")
            .env_remove("GPUQ_TOKEN");
        c
    }

    fn gpuq(&self, args: &[&str]) -> (bool, String) {
        text(self.cmd(GPUQ).args(args).output().unwrap())
    }

    /// `cat install.sh | sh -s -- ARGS`, with `curl` serving `release/`.
    fn install_sh(&self, args: &[&str]) -> Option<(bool, String)> {
        let sh = Path::new(env!("CARGO_MANIFEST_DIR")).join("install.sh");
        // Not in the crates.io package.
        let sh = fs::File::open(sh).ok()?;
        let out = self
            .cmd("sh")
            .args(["-s", "--"])
            .args(args)
            .stdin(sh)
            .output()
            .unwrap();
        Some(text(out))
    }

    /// A release of the binary under test, version 9.9.9.
    fn release(&self) {
        let arch = std::env::consts::ARCH;
        let name = format!("gpuq-9.9.9-{arch}-unknown-linux-musl");
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let sh = format!(
            "set -e; mkdir -p release/{name}; cd release; cp '{GPUQ}' {name}/gpuq; \
             cp -r '{0}/man' '{0}/completions' {name}/; tar -czf {name}.tar.gz {name}; \
             sha256sum {name}.tar.gz > SHA256SUMS",
            root.display()
        );
        let (ok, out) = text(
            self.cmd("sh")
                .current_dir(self.dir.path())
                .args(["-c", &sh])
                .output()
                .unwrap(),
        );
        assert!(ok, "{out}");
        script(
            &self.path("fake/curl"),
            r#"#!/bin/sh
out=
for a; do
    [ "$prev" = -o ] && out=$a
    prev=$a
done
case $prev in
*/releases/latest) printf 'https://github.com/spunwave/gpuq/releases/tag/v9.9.9' ;;
*/releases/download/v9.9.9/*) cp "$HOME/release/${prev##*/}" "$out" ;;
*) exit 22 ;;
esac
"#,
        );
    }
}

fn text(o: Output) -> (bool, String) {
    let mut t = String::from_utf8_lossy(&o.stdout).into_owned();
    t.push_str(&String::from_utf8_lossy(&o.stderr));
    (o.status.success(), t)
}

/// `gpuq setup | head -1`: it still does all of its work.
#[test]
fn finishes_when_nobody_reads_its_output() {
    let Some(h) = Home::new() else { return };
    h.write_config();
    for args in [&["setup"][..], &["setup", "--dry-run"], &["check-config"]] {
        let (reader, writer) = nix::unistd::pipe().unwrap();
        drop(reader);
        let errors = writer.try_clone().unwrap();
        let st = h
            .cmd(GPUQ)
            .args(args)
            .stdout(writer)
            .stderr(errors)
            .status();
        assert_eq!(st.unwrap().code(), Some(0), "{args:?}");
    }
    assert!(h.path("enabled").exists(), "service started");
}

#[test]
fn sets_up_twice_and_removes() {
    let Some(h) = Home::new() else { return };
    let config = h.write_config();
    let unit = h.path(".config/systemd/user/gpuq.service");

    let (ok, out) = h.gpuq(&["setup", "--dry-run"]);
    assert!(ok && out.contains("Would change"), "{out}");
    assert!(!unit.exists());

    let (ok, out) = h.gpuq(&["setup"]);
    assert!(ok, "{out}");
    assert!(out.contains("is running, with gpu0 (24000 MiB)"), "{out}");
    assert!(
        out.contains(&format!("export GPUQ_API=127.0.0.1:{}", h.port)),
        "{out}"
    );
    assert!(fs::read_to_string(&unit).unwrap().contains(GPUQ));
    assert_eq!(
        fs::read_to_string(h.config()).unwrap(),
        config,
        "config kept"
    );
    let (ok, out) = h.gpuq(&["run", "--vram", "1G", "--", "echo", "hi"]);
    assert!(ok && out.contains("hi"), "{out}");

    // Again: the same service, not a new one.
    let pid = fs::read_to_string(h.path("pid")).unwrap();
    let (ok, out) = h.gpuq(&["setup"]);
    assert!(ok, "{out}");
    assert_eq!(fs::read_to_string(h.path("pid")).unwrap(), pid, "{out}");

    let (ok, out) = h.gpuq(&["setup", "--remove"]);
    assert!(ok && out.contains("Kept"), "{out}");
    assert!(!unit.exists());
    assert!(h.config().exists());
    let (ok, out) = h.gpuq(&["status"]);
    // Which command comes next depends on the machine: this one may have a gpuq service.
    let next = out.contains("gpuq setup") || out.contains("restart gpuq");
    assert!(!ok && next, "{out}");

    let (ok, out) = h.gpuq(&["setup", "--remove", "--purge"]);
    assert!(ok, "{out}");
    assert!(!h.config().exists());
    assert!(!h.path(".local/state/gpuq").exists());
    let (ok, out) = h.gpuq(&["setup", "--remove"]);
    assert!(ok && out.contains("Nothing to remove"), "{out}");
}

#[test]
fn changes_nothing_when_it_cannot_work() {
    let Some(h) = Home::new() else { return };
    let unit = h.path(".config/systemd/user/gpuq.service");

    // No GPU that can be read.
    let config = h.write_config();
    fs::write(h.config(), config.replace("echo", "false")).unwrap();
    let (ok, out) = h.gpuq(&["setup"]);
    assert!(!ok && out.contains("no usable GPU"), "{out}");
    assert!(!unit.exists());

    // Something else on the port.
    fs::write(h.config(), &config).unwrap();
    let other = std::net::TcpListener::bind(("127.0.0.1", h.port)).unwrap();
    let t = std::thread::spawn(move || drop(other.accept()));
    let (ok, out) = h.gpuq(&["setup"]);
    assert!(!ok && out.contains("another program listens"), "{out}");
    t.join().unwrap();

    // A daemon someone started by hand.
    let mut daemon = h
        .cmd(GPUQ)
        .args(["daemon", "-c"])
        .arg(h.config())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    for _ in 0..100 {
        if h.gpuq(&["status"]).0 {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let (ok, out) = h.gpuq(&["setup"]);
    assert!(!ok && out.contains("already answers"), "{out}");
    assert!(!unit.exists());
    daemon.kill().unwrap();
    daemon.wait().unwrap();
}

#[test]
fn keeps_a_unit_written_by_hand() {
    let Some(h) = Home::new() else { return };
    h.write_config();
    let unit = h.path(".config/systemd/user/gpuq.service");
    let mine = format!(
        "[Service]\nExecStart={GPUQ} daemon -c {}\n",
        h.config().display()
    );
    fs::create_dir_all(unit.parent().unwrap()).unwrap();
    fs::write(&unit, &mine).unwrap();
    let (ok, out) = h.gpuq(&["setup"]);
    assert!(ok, "{out}");
    let (ok, out) = h.gpuq(&["setup", "--remove"]);
    assert!(ok, "{out}");
    assert_eq!(fs::read_to_string(&unit).unwrap(), mine);
}

#[test]
fn install_script_installs_upgrades_and_uninstalls() {
    let Some(h) = Home::new() else { return };
    h.write_config();
    h.release();
    let Some((ok, out)) = h.install_sh(&[]) else {
        return;
    };
    assert!(ok, "{out}");
    assert!(
        out.contains("Checksum OK") && out.contains("is running"),
        "{out}"
    );
    assert!(out.contains("is not on your PATH"), "{out}");
    let bin = h.path(".local/bin/gpuq");
    let man = h.path(".local/share/man/man1/gpuq-run.1");
    let bash = h.path(".local/share/bash-completion/completions/gpuq");
    assert!(bin.exists() && man.exists() && bash.exists());

    let (ok, out) = h.install_sh(&[]).unwrap();
    assert!(ok, "a second run: {out}");

    let (ok, out) = h.install_sh(&["--uninstall"]).unwrap();
    assert!(ok, "{out}");
    assert!(!bin.exists() && !man.exists() && !bash.exists());
    assert!(h.config().exists());
    let (ok, out) = h.install_sh(&["--uninstall"]).unwrap();
    assert!(!ok && out.contains("there is no"), "{out}");
}

#[test]
fn install_script_copies_only_the_binary_and_refuses_sudo_and_a_bad_checksum() {
    let Some(h) = Home::new() else { return };
    h.release();
    let Some((ok, out)) = h.install_sh(&["--bindir", h.path("only").to_str().unwrap()]) else {
        return;
    };
    assert!(ok, "{out}");
    assert!(h.path("only/gpuq").exists());
    assert!(!h.path(".local").exists() && !h.path("systemctl.log").exists());

    // An install for one user never turns to sudo.
    script(
        &h.path("fake/sudo"),
        "#!/bin/sh\ntouch \"$HOME/sudo-was-called\"\nexit 1\n",
    );
    let bin = h.path(".local/bin");
    fs::create_dir_all(&bin).unwrap();
    fs::set_permissions(&bin, fs::Permissions::from_mode(0o555)).unwrap();
    let (ok, out) = h.install_sh(&[]).unwrap();
    assert!(!ok && out.contains("you cannot write to"), "{out}");
    assert!(!h.path("sudo-was-called").exists(), "{out}");
    fs::remove_dir_all(h.path(".local")).unwrap();

    let sums = h.path("release/SHA256SUMS");
    let text = fs::read_to_string(&sums).unwrap();
    fs::write(&sums, format!("{}{}", "0".repeat(64), &text[64..])).unwrap();
    let (ok, out) = h.install_sh(&[]).unwrap();
    assert!(!ok && out.contains("checksum mismatch"), "{out}");
    assert!(!h.path(".local").exists());
}
