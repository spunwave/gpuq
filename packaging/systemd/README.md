# systemd units

`gpuq.service` runs gpuq as the `gpuq` system user. The packages install it but do not
enable it, because the configuration has to be written first:

```sh
gpuq check-config
sudo systemctl enable --now gpuq
```

Logs are in `journalctl -u gpuq`.

`gpuq run` and the other commands that change something need the API token. For users other
than `gpuq`, set `token_file = "/var/lib/gpuq/api-token"` under `[api]` in
`/etc/gpuq/config.toml`, restart, and add them to the `gpuq` group: the daemon creates the file
mode `0640`, readable by that group (`docs/config.md`, "Sharing the token").

To control `systemctl --user` services such as ComfyUI, use `gpuq.user.service` instead
(`systemctl --user enable --now gpuq`, with `loginctl enable-linger` so it runs without a
login session).

When installing with `cargo install`, copy the binary, the unit and the system user:

```sh
sudo install -m 755 ~/.cargo/bin/gpuq /usr/bin/gpuq
sudo install -m 644 packaging/systemd/gpuq.service /etc/systemd/system/
sudo install -m 644 packaging/systemd/gpuq.sysusers /usr/lib/sysusers.d/gpuq.conf
sudo systemd-sysusers && sudo systemctl daemon-reload
```
