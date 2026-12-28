# Changelog

All notable changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this
project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- `[[watch]]`: opt-in; the daemon holds an exclusive class by itself while a program of its own
  user runs, found by executable, command line, cgroup scope or a list of names (`exe_list`).
  With `stop_if`, the class's `on_hold` is run again when a model server is started beside it.
- `[watcher]`: timings, defaults per class, `rules_dir` (a folder of rule files, which cannot
  hold commands; see `examples/watch.d`), `on_event` for notifications and `auto_reload`.
- `gpuq status` and `top` show the `[[watch]]` rules, `gpuq check-config --watch` lists the
  processes each one matches, and `gpuq reload` applies changed rules.
- The program of a command (`on_hold`, `on_release`, `on_event` and a service's `start`, `stop`
  and `status`) may start with `~/`.
- `gpuq --version` in a terminal shows the gpuq flamingo beside the version. In a pipe or a file,
  and in a terminal that is narrow, is `dumb` or has no UTF-8 locale, it is still the one line.
  `NO_COLOR` is respected.

### Changed

- The q of gpuq in the header of `gpuq top` is coral, the color of the logo.

### Fixed

- After a restart of gpuq during a job, an LLM request or a new job no longer gets the card
  before the running job has taken its lease back. The wait ends when the job is back or gone,
  at the latest after `resume_grace_s`.

## [0.6.1] - 2026-12-24

Fixes for the first days of 0.6.0, and one new option: dropping a queued job without touching a
running one of the same name.

### Added

- `gpuq release --queued NAME` (`POST /release` with `{"queued": NAME}`) drops the queued job
  NAME and never ends a running one. An older daemon refuses the request. `gpuq top` uses it, so
  it can now drop a queued job whose name a running one has too.

### Changed

- `gpuq release NAME` still ends the running job when a queued one has the same name, and now
  says that the queued one is still there and how to drop it.
- Without an LLM backend (`[llm] backend = "none"`), `gpuq top` leaves out the LLM details.
- Dependencies updated, among them `rustls-webpki`, `webpki-roots`, `serde_json` and `url`,
  whose older versions have published advisories, and yanked versions of `serde` and
  `pin-project-lite`.

### Fixed

- Commands no longer panic when nobody reads their output, as in `gpuq setup | head -1`. `gpuq
  setup` then finishes its work, and `gpuq run` keeps its job running when the log it writes to
  goes away.
- Control characters in a job name no longer reach the terminal through `gpuq status` and the
  other commands. The daemon replaces them in new names, and `--json` output escapes them.
- `gpuq --version` of a package built inside another git repository, such as the AUR one, shows
  the commit of the release and not of that repository.
- The install guide says that gpuq is on the [AUR](https://aur.archlinux.org/packages/gpuq).

### Upgrading from 0.6.0

Your config works as it is. As with every upgrade that restarts the service, running `gpuq run`
jobs keep their lease and jobs still in the queue stop with an error.

## [0.6.0] - 2026-12-23

One command installs gpuq and starts it, and `gpuq top` shows it live in the terminal.

### Added

- `gpuq setup` writes a config, installs and starts the systemd service and checks that you can
  run jobs: for you alone, or as root for every user. `--dry-run` only says what it would
  change; `--remove` undoes it, and `--purge` also deletes the config and the state.
- `install.sh` runs it, so one command goes from nothing to a running gpuq, and the same command
  upgrades it. It also installs the man pages and completions, and has `--uninstall`,
  `--no-setup` and `--yes`.
- `gpuq top`: the status live in the terminal (each card's VRAM, leases, queue, holds, queue
  waits, recent events), with keys to explain a row, end a lease or drop a queued job, hold
  the card until released, list the processes with VRAM and reload the config. `?` lists the
  keys.
- Release packages also under names without the version (`gpuq-amd64.deb`, `gpuq-x86_64.rpm`,
  and `arm64`, `aarch64`), so a link to the latest one stays the same.
- [An install guide](https://github.com/spunwave/gpuq/blob/main/docs/install.md): every way to
  install, upgrade and uninstall.

### Changed

- "gpuq is not running" and a missing config are followed by the command to run next, and a
  refused token by what to do about it.
- `install.sh` as root installs for the whole machine, and `--system` also sets up the service;
  `--no-setup` only copies the files. `--bindir` copies only the binary, as before. It stops
  when gpuq is already installed as a package.
- The `.deb` no longer ships `/etc/gpuq/config.toml`; `gpuq setup` writes it. An existing one
  stays.
- Upgrading the `.deb` or `.rpm` restarts the system service if it runs, and removing the package
  stops it. Before, the old daemon kept running in both cases.

### Fixed

- `install.sh` works where `/tmp` is mounted `noexec`, and an upgrade that fails halfway keeps
  the old binary.
- The Docker Compose example sets `[api] token_file`, without which only root and the `gpuq`
  user could run jobs.

### Upgrading from 0.5.0

Your config works as it is, and the HTTP API and the existing commands are the same. Running
`gpuq run` jobs keep their lease through the upgrade. Look at these before you start:

- Jobs still waiting in the queue stop with an error when the service restarts, which package
  upgrades and `install.sh` now do. Upgrade while the queue is empty, or start them again.
- If you started `gpuq daemon` by hand, `install.sh` replaces the binary but does not touch that
  daemon, and ends with an error. Stop the daemon, then run `gpuq setup`.
- If you use a systemd user service with the `.deb` or `.rpm`, run `gpuq setup` after the
  upgrade: packages only restart the system service.
- Scripts that install gpuq on new machines: after installing the `.deb`, run `gpuq setup` or
  write `/etc/gpuq/config.toml` before starting the service. Add `--no-setup` to `install.sh`
  to get only the files and no service.

From 0.4.1 or older, read the upgrade notes of 0.5.0 too.

## [0.5.0] - 2026-12-18

### Added

- `[class.NAME]`: optional scheduling rules per class (`priority`, `wait_for_llm_idle`,
  `max_wait`, `preempts`, `yieldable`, `vram`, `exclusive`, `aliases`). A config with only
  class names behaves as before.
- `max_wait` and `preempts`: past its `max_wait`, a waiter that preempts `"llm"` only waits
  the gap after the last LLM request, and yieldable leases of the classes it preempts are
  asked to yield whatever their priority.
- Exclusive classes and `evict`, `unload_llm`, `deny`/`deny_hint`, `on_hold`/`on_release`.
- `gpuq hold -- CMD` holds a lease exactly as long as CMD lives; `gpuq hold --until-release
  [--owner NAME]` and `gpuq release --owner NAME` toggle a hold the daemon keeps across
  restarts (`[api] holds_file`).
- `gpuq release ID|NAME` (`POST /release`) ends a lease or drops a queued job.
- `gpuq reload` and SIGHUP re-read the config and apply classes, class rules and scheduling
  settings; other changed sections are named as needing a restart.
- `gpuq why ID|NAME|CLASS` explains a lease or a queued job.
- `gpuq procs` (`GET /procs`) lists the processes with VRAM on each card and the lease each
  belongs to; `[api] procs_elevate` lets it see other users' processes.
- `GET /status` carries `schema` and `version`; queue entries show `max_wait_s` and
  `overdue`; per-class wait statistics with `[api] wait_stats = true`.
- `gpuq --version` and the daemon's start line include the git commit.

### Changed

- The idle wait before a job takes the LLM's card comes from the class's
  `wait_for_llm_idle`; `idle_wait_classes` is kept as shorthand for `"idle"`.
- A revoked lease also reads as a yield request, so services managed by gpuq stop when
  evicted or released.

### Fixed

- An unload whose backend still reports models loaded after `settle_timeout` now fails and
  backs off instead of granting the card over the loaded model; waiting jobs say why. The
  timeout counts from the unload itself, not from before the slot saves.
- A lease asking for more VRAM than a card can ever offer (its total minus `margin_mib`) is
  refused with a 400 instead of waiting forever, and a queued one is refused (`denied` event)
  as soon as the card's size is known. Such a job no longer unloads the LLM or holds back
  other work; whether a job fits on an emptied card is judged by the card's size only.

### Security

- **Breaking:** the control API authenticates. Mutating routes (`POST /lease`, `/release`,
  `/hold`, `/reload`, `/desktop/release`, `/desktop/restore`) answer `401` without
  `Authorization: Bearer <token>` and `415` without `Content-Type: application/json`, and
  refuse a foreign `Origin` (`403`). Every route but `/healthz` refuses a `Host` that does not
  name the daemon (`403`, DNS rebinding). On a non-loopback `[api] host` the read-only routes
  need the token too, and such a host is refused unless `token_file` or `token` is set.
- New `[api] token_file` and `[api] token`. The daemon and the CLI look for the token in the
  same order: `GPUQ_TOKEN`, `token_file`, `token`, then `~/.local/state/gpuq/api-token`, which
  the daemon generates (mode `0600`) and keeps across restarts when nothing is configured. A
  `token_file` the daemon creates is mode `0640`, for sharing by group. The daemon logs where
  its token comes from, and refuses to start when it would have to generate one but has no
  `XDG_STATE_HOME` or `HOME` to keep it in. A refused CLI says where its token came from.
- Re-adopting a lease (`resume_id`) needs the new `resume_token` of its `granted` event,
  a secret only the lease's client gets; the id alone, shown in `/status` and the history, no
  longer takes a lease over. A resume works within a short window (at least 5 s, or
  `resume_grace_s`) after a connection loss or a restart, queues when the cards are busy
  instead of being granted over another lease, obeys `deny`, and is refused for revoked
  (`gpuq release`, evicted), unknown, expired or still-active leases, with a `code` in the
  error. Resume tokens survive a restart in `resumes-PORT.json` (mode `0600`) next to the
  holds file; without a state dir, resumes after a restart are taken on trust as before.

Upgrading: with the daemon and its clients under one user, nothing to do. When other users
run `gpuq` against it (the packaged `gpuq` system user, or a daemon run from someone else's
account), set `[api] token_file` to a path the daemon can create, restart it, and add those
users to the daemon's group (`docs/config.md`, "Sharing the token"); or hand them the token
through `GPUQ_TOKEN`. Scripts that call the API directly need the two headers
(`docs/lease-api.md`). Jobs started by an older `gpuq run` cannot re-adopt their lease after
the upgrade (they have no resume token): restart the daemon while no `gpuq run` job runs.

## [0.4.1] - 2026-11-10

### Added

- `[service.control] kind = "http"`: for servers that unload their model through their own
  API and keep running. Releasing the lease POSTs to `unload_url`, the next lease POSTs to
  `load_url`, each with an optional JSON body. Requests outside `gpu_paths` keep passing while
  the model is unloaded.
- Examples for the AUTOMATIC1111, Forge and SD.Next web UIs (`/sdapi/v1/unload-checkpoint`),
  LM Studio (`/api/v1/models/unload`), text-generation-webui (`/v1/internal/model/unload`) and
  KoboldCpp (systemd stop and start).
- `examples/compose/`: Ollama, Open WebUI and ComfyUI in Docker Compose, with gpuq on the
  host gating Ollama and starting and stopping the ComfyUI container.
- `install.sh`: downloads the release binary for x86_64 or aarch64, checks it against
  `SHA256SUMS` and installs it to `~/.local/bin` or, with `--system`, `/usr/local/bin`.
- README: the out-of-memory errors gpuq prevents and who it is for.

### Changed

- README and docs: diagrams in `docs/diagrams/`, each in a light and a dark variant, show the
  problem, what happens to a request, two GPUs and the HTTP gate. They replace
  `docs/demo.gif`, `docs/overview.svg` and `docs/architecture.svg`; the demo recording
  scripts in `docs/demo/` are removed.
- Examples use current model names (`qwen3.8`).

## [0.4.0] - 2026-11-03

### Added

- `[desktop]`: free the VRAM the graphical desktop holds on a card. `policy = "stop"` stops the
  configured user units and display manager while an LLM model from `models` is loaded, less
  than `min_free_mib` is free, or a job does not fit, and starts the display manager again
  `restore_delay_s` after the last reason. `policy = "offload"` restarts the desktop pointed at
  another card instead (`[desktop.offload]`), checks that it left the card, and uses
  `fallback` when it cannot. Off by default. Never acts while a user is logged in at the seat.
- The processes holding a card are found through `/proc/*/fd` and DRM fdinfo by PCI address,
  with their resident VRAM; processes in `ignore`, such as a headless compositor, never count
  as the desktop. Nothing is killed: only the configured units are stopped and started.
- Each change is checked: units down or up, the desktop's processes gone, VRAM before and
  after; a release that does not complete is rolled back. After each change the system and
  user journals are read for new errors, failed units and core dumps.
- After a stop, `session_env` is set in the user manager and the D-Bus activation environment,
  so D-Bus activated services do not start against the display that is gone.
- `gpuq desktop [status|release|restore]`, `GET /desktop`, `POST /desktop/release` and
  `POST /desktop/restore`; `gpuq status` and `GET /status` show the desktop state.
- Optional `wake_on_input`: a key press at the seat restores the desktop.
- `[llm.class_tuning.<class>] hold_other_models_s`: while that class uses the LLM, and that
  long after its last request, requests of less important classes for another model wait, so a
  server with one model at a time does not swap back and forth. Same-model and more important
  requests pass. `gpuq status` shows a `holding` line and `GET /status` a `model_hold` object;
  the log has one line when a hold starts and one when it ends.

### Fixed

- A lease on one AMD or Intel card now also gets `DRI_PRIME=pci-<address>!`, so Vulkan and
  OpenGL programs see that card and no other. `HIP_VISIBLE_DEVICES` and `ROCR_VISIBLE_DEVICES`
  only steer ROCm: a Vulkan build of whisper.cpp took Vulkan device 0, the integrated GPU,
  while gpuq had unloaded the LLM from the card it leased. Leases on several cards get no pin,
  since Mesa takes a single device. A `DRI_PRIME` set in the card's own env is kept.
- An unreachable Immich is logged once, and again when it is back, instead of on every poll.
- `gpuq check-config` no longer shows a gate address when `backend = "none"`, where no gate
  runs.
- A `gpuq run` or `gpuq hold` whose connection to gpuq breaks says so instead of printing the
  bare HTTP error.

### Changed

- CI runs on pushes to every branch, not only `main`.

## [0.3.1] - 2026-10-17

### Changed

- README: a short statement of the problem gpuq solves and an overview diagram at the top;
  systemd setup moved to `packaging/systemd/README.md`. No code changes.

## [0.3.0] - 2026-10-17

### Added

- Leases on several cards at once: `gpuq run --card gpu0,gpu1`, `--card all` and `--cards N`
  (any N cards with room); in the lease API `"cards": [...]`, `"card": "all"` or a comma list,
  and `"card_count": N`. `--vram` applies to each card. A multi-card lease is granted all at
  once or not at all and holds nothing while it waits. Later leases of its class or below do
  not overtake it on its cards. A yieldable multi-card lease is asked to yield when something
  more important needs any one of its cards.
- The env of a multi-card lease is the cards' env merged in grant order
  (`CUDA_VISIBLE_DEVICES=GPU-a,GPU-b`), and `GPUQ_CARD` is a comma list. Cards of different
  vendors can share a lease only when their env uses different variables.
- The LLM can span several cards: `llm.card` takes a list, and `[llm.models.<id>]` gives a
  model its own `cards` or its `vram`. A model that does not fit on the LLM's card gets the
  fewest extra cards that fit it; for llama-swap models the size is estimated from their GGUF
  files. The LLM is unloaded from all its cards when a job needs any of them, and reloaded on
  all of them.
- `llama-server` and other servers started by gpuq with `[llm.service] kind = "command"` get
  the cards' env and `GPUQ_CARD`; llama-server with several cards also gets
  `LLAMA_ARG_SPLIT_MODE` and `LLAMA_ARG_TENSOR_SPLIT` from the free VRAM of each card.
- A `[[service]]` can name several cards: `card = ["gpu0", "gpu1"]`.
- `gpuq status` and `GET /status` show multi-card leases, a `cards` list per lease and
  `llm_cards`. The `granted` event has `cards`.
- `docs/architecture.svg`, a diagram of the parts of gpuq, in the README and in
  `how-it-works.md`.

### Changed

- gpuq detects every AMD and NVIDIA GPU and manages all of them when the config has no
  `[[gpu.card]]` and does not pin a single device in `[gpu]` (`pci`, `nvidia_index`,
  `vendor = "command"` or `"intel"`). Cards are named gpu0, gpu1, ... (discrete first, largest
  first). Each card gets its device id from its PCI address: `CUDA_VISIBLE_DEVICES=<UUID>` on
  NVIDIA, `ROCR_VISIBLE_DEVICES=GPU-<unique_id>` (or the ROCm index from the KFD topology) on
  AMD. Leave cards out with `gpu.exclude = ["<pci address>"]` or `gpu.skip_integrated = true`.
  A single detected card now hands its device id to jobs too.
- A job that names no card goes to any card with room instead of the primary card. Send
  `"card": "primary"` (or `--card primary`) for the old behaviour. Services and the Immich
  adapter still default to the primary card.
- `gpu.nvidia_index` has no default any more; setting it means one NVIDIA card.
- `all` is a reserved card name.
- CPU markers (`llm.cpu_markers`) are also looked for in the `env` list of a llama-swap model.

## [0.2.0] - 2026-10-17

### Changed

- The project is renamed from gpud to gpuq, because another project is already called gpud.
  The binary, crate, systemd units, system user and paths change with it:
  - binary `gpud` is now `gpuq`
  - `/etc/gpud/config.toml` is now `/etc/gpuq/config.toml`, and
    `~/.config/gpud/config.toml` is now `~/.config/gpuq/config.toml`
  - `gpud.service` is now `gpuq.service` (system and user units), and the `gpud` system
    user and group are now `gpuq`
  - environment variables `GPUD_API`, `GPUD_LOG`, `GPUD_LEASE_ID`, `GPUD_YIELD_FILE` and
    `GPUD_CARD` are now `GPUQ_API`, `GPUQ_LOG`, `GPUQ_LEASE_ID`, `GPUQ_YIELD_FILE` and
    `GPUQ_CARD`
  - the Immich state file moves from `gpud/immich.json` to `gpuq/immich.json` under the
    state directory. Its `paused_by_gpud` field, also reported by `status --json` and the
    control API, is now `paused_by_gpuq`. Resume any Immich queues paused by gpud before
    upgrading.

  To upgrade, stop and disable `gpud.service`, move `/etc/gpud` to `/etc/gpuq`, install
  gpuq, then enable `gpuq.service`.

### Added

- Man pages for `gpuq` and each subcommand, generated from the command line definitions.
- Shell completions for bash, zsh and fish.
- Packaging recipes for Arch Linux (AUR), Fedora and openSUSE (RPM spec), Debian and
  Ubuntu (debian/ directory) and Nix.
- Release asset `gpuq-<version>-vendor.tar.xz` with the vendored dependencies, for
  builds without network access.
- Release tarballs, `.deb` and `.rpm` packages include the man pages and completions.

### Fixed

- Tests pick listener ports outside the ephemeral range, so they no longer collide with
  ports in use by outgoing connections.
- Tests no longer fail at random when a child process forked by another test inherits a
  socket used to check that a port is free.
- The crate builds with Rust 1.80 again, as declared in `rust-version`.

## [0.1.1] - 2026-10-17

### Added

- Several GPUs in one arbiter, with one queue. A job can be pinned to a card with
  `--card NAME` or placed on the first card with room with `--card any`.
- Immich ML adapter: pauses Immich job queues until the GPU is free, or gates its
  requests.

### Fixed

- Held ComfyUI prompts get a UUID, because ComfyUI rejects other ids.
- `gpud run` kills its job when it dies itself, so an orphaned job does not keep using the
  card outside a lease.
- `gpud status` prints history times as HH:MM:SS.

## [0.1.0] - 2026-10-16

### Added

- First release of the Rust version.
- Arbiter with priority classes, leases tied to the client connection and VRAM
  accounting.
- Cooperative preemption by signal.
- Service control through systemd, Docker, Podman or custom commands.
- HTTP gate in front of LLM servers and services.
- LLM backends: llama-swap, Ollama, llama.cpp `llama-server`, vLLM, SGLang.
- Managed services, with a ComfyUI flavor.
- AMD and NVIDIA VRAM probes, a custom probe command and an offload hook.
- Control API and the `daemon`, `check-config`, `status`, `run` and `hold` commands.
- Static musl binaries, `.deb` and `.rpm` packages, and a PKGBUILD.

[Unreleased]: https://github.com/spunwave/gpuq/compare/v0.6.1...HEAD
[0.6.1]: https://github.com/spunwave/gpuq/compare/v0.6.0...v0.6.1
[0.6.0]: https://github.com/spunwave/gpuq/compare/v0.5.0...v0.6.0
[0.5.0]: https://github.com/spunwave/gpuq/compare/v0.4.1...v0.5.0
[0.4.1]: https://github.com/spunwave/gpuq/compare/v0.4.0...v0.4.1
[0.4.0]: https://github.com/spunwave/gpuq/compare/v0.3.1...v0.4.0
[0.3.1]: https://github.com/spunwave/gpuq/compare/v0.3.0...v0.3.1
[0.3.0]: https://github.com/spunwave/gpuq/compare/v0.2.0...v0.3.0
[0.2.0]: https://github.com/spunwave/gpuq/compare/v0.1.1...v0.2.0
[0.1.1]: https://github.com/spunwave/gpuq/compare/v0.1.0...v0.1.1
[0.1.0]: https://github.com/spunwave/gpuq/releases/tag/v0.1.0
