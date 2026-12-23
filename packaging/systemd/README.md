# systemd units

`gpuq setup` installs and starts these; [docs/install.md](../../docs/install.md) is the guide.

- `gpuq.service` runs gpuq for the whole machine, as the `gpuq` system user from
  `gpuq.sysusers`. `sudo gpuq setup` enables the packaged one, or writes
  `/etc/systemd/system/gpuq.service` when there is none. Logs: `journalctl -u gpuq`.
- `gpuq.user.service` runs gpuq for one user. `gpuq setup` writes it to
  `~/.config/systemd/user/gpuq.service`. It can control `systemctl --user` services such as
  ComfyUI. Logs: `journalctl --user -u gpuq`.

A unit that `gpuq setup` wrote says so on its first line, and is replaced by the next run. Change
it with `systemctl edit gpuq` (or `systemctl --user edit gpuq`), which keeps your part in a file
of its own. A unit without that line is never changed.

By hand, without `gpuq setup`:

```sh
sudo install -m 755 gpuq /usr/bin/gpuq
sudo install -m 644 gpuq.service /etc/systemd/system/
sudo install -m 644 gpuq.sysusers /usr/lib/sysusers.d/gpuq.conf
sudo systemd-sysusers && sudo systemctl daemon-reload
# write /etc/gpuq/config.toml, with [api] token_file (docs/config.md, "Sharing the token")
sudo systemctl enable --now gpuq
```
