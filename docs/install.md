# Installing gpuq

gpuq needs Linux on x86_64 or aarch64, and a working AMD (`amdgpu`) or NVIDIA (`nvidia-smi`)
driver.

## Which one is mine?

| You are | Do this | Root | After it |
| --- | --- | --- | --- |
| the only user of the machine | [the install script](#for-you) | no | run jobs |
| sharing the machine | [the script with `--system`](#for-every-user-of-the-machine) | yes | log in again, run jobs |
| someone who wants a package | [deb or rpm](#packages), then `gpuq setup` | yes | as above |
| on Arch, Nix, or building from source | [the recipes](#arch-linux), then `gpuq setup` | depends | as above |

Every way ends with `gpuq setup`, and the script runs it for you. It writes a config if there
is none, starts the systemd service, and checks that you can run a job. `gpuq setup --dry-run`
says what it would change. Running it again is safe: it keeps your config and changes only
what is missing or out of date.

## For you

```sh
curl -fsSL https://raw.githubusercontent.com/spunwave/gpuq/main/install.sh | sh
```

This puts gpuq in `~/.local/bin`, its config in `~/.config/gpuq/config.toml`, and starts a
systemd user service that also runs while you are logged out. A user service can start and stop
your own `systemctl --user` services, such as ComfyUI.

- Upgrade: run the same command again.
- Uninstall: add `-s -- --uninstall` after `sh`. The config stays, unless you also add `--purge`.

## For every user of the machine

```sh
curl -fsSL https://raw.githubusercontent.com/spunwave/gpuq/main/install.sh | sh -s -- --system
```

The script lists what it will change and asks before it uses sudo. gpuq goes to
`/usr/local/bin`, its config to `/etc/gpuq/config.toml`, and the service runs as the system user
`gpuq`. Whoever may run jobs has to be in the `gpuq` group. You are added to it; log out and in
again for it to count. For the others:

```sh
sudo usermod -aG gpuq alice
```

- Upgrade: run the same command again. Running jobs keep their leases; jobs still in the queue
  stop with an error and have to be started again.
- Uninstall: `sh -s -- --system --uninstall`, with `--purge` to delete the config, the state and
  the `gpuq` user and group too.

As root the script always does this, `--system` or not.

## Packages

The package manager then removes gpuq and all its files. There is no repository yet, so to
upgrade, install the new package the same way. A running system service is restarted; if you use
the user service, run `gpuq setup` again.

Debian, Ubuntu (`arm64` instead of `amd64` on ARM):

```sh
curl -fsSLO https://github.com/spunwave/gpuq/releases/latest/download/gpuq-amd64.deb
sudo apt install ./gpuq-amd64.deb
sudo gpuq setup
```

Fedora (`aarch64` instead of `x86_64` on ARM):

```sh
sudo dnf install https://github.com/spunwave/gpuq/releases/latest/download/gpuq-x86_64.rpm
sudo gpuq setup
```

openSUSE:

```sh
sudo zypper install --allow-unsigned-rpm https://github.com/spunwave/gpuq/releases/latest/download/gpuq-x86_64.rpm
sudo gpuq setup
```

`sudo gpuq setup` starts gpuq for every user, `gpuq setup` without sudo only for you. The
packages are not signed; to check a download, compare it with `SHA256SUMS` on the
[release page](https://github.com/spunwave/gpuq/releases/latest).

Uninstall: `sudo apt remove gpuq` or `sudo dnf remove gpuq`. If you used the user service, run
`gpuq setup --remove` first.

## Arch Linux

gpuq is on the AUR: https://aur.archlinux.org/packages/gpuq

```sh
yay -S gpuq
sudo gpuq setup
```

Without an AUR helper:

```sh
git clone https://aur.archlinux.org/gpuq.git
cd gpuq
makepkg -si
sudo gpuq setup
```

`sudo gpuq setup` starts gpuq for every user, `gpuq setup` without sudo only for you. After an
upgrade, run it again: it restarts the service with the new version.

## Nix

gpuq is not in nixpkgs yet. From a clone of this repository:

```sh
nix-env -iE 'f: (import <nixpkgs> { }).callPackage ./packaging/nix/package.nix { }'
gpuq setup
```

`gpuq setup` works for the user service. On NixOS the system service goes in
`configuration.nix`, because `/etc` is read-only:

```nix
let gpuq = pkgs.callPackage /path/to/gpuq/packaging/nix/package.nix { };
in {
  environment.systemPackages = [ gpuq ];
  systemd.packages = [ gpuq ];
  systemd.services.gpuq.wantedBy = [ "multi-user.target" ];
  users.groups.gpuq = { };
  users.users.gpuq = { isSystemUser = true; group = "gpuq"; home = "/var/lib/gpuq"; };
  users.users.alice.extraGroups = [ "gpuq" ];
  environment.etc."gpuq/config.toml".text = ''
    [llm]
    backend = "none"
    [api]
    token_file = "/var/lib/gpuq/api-token"
  '';
}
```

## From source

Needs Rust 1.80 or later and a C compiler.

```sh
cargo install --locked --git https://github.com/spunwave/gpuq
~/.cargo/bin/gpuq setup
```

`sudo ~/.cargo/bin/gpuq setup` sets it up for every user instead; it copies the binary to
`/usr/local/bin`. Upgrade with the same two commands. To uninstall, run `gpuq setup --remove`
the way you ran `gpuq setup`, then `cargo uninstall gpuq` (and
`sudo rm /usr/local/bin/gpuq`).

For a build without network access see [packaging/](../packaging/README.md).

## Without systemd

`gpuq setup` writes the config and prints the command that starts the daemon, for your own
service manager. As root, create the `gpuq` user first if the daemon should not run as root.

## When something is wrong

| Message | Do this |
| --- | --- |
| `gpuq is not running` | the command on the line below it |
| `no usable GPU` | get `nvidia-smi` or the `amdgpu` driver working, then `gpuq setup` |
| `cannot run jobs yet`, `401 Unauthorized` | join the `gpuq` group and log in again, as the message says |
| `another program listens on 127.0.0.1:9390` | set `[api] port` in the config, and `GPUQ_API` for the clients |
| `is left from a system install` | one of the two commands in the message |
| `a gpuq daemon already answers` | stop the one you started by hand, then `gpuq setup` |

`gpuq check-config` shows which config is read and which GPUs were found. The logs are in
`journalctl --user -u gpuq`, or `journalctl -u gpuq` for the system service.
