<p align="center">
  <img src="docs/readme/cover.svg" width="100%" alt="gpuq by spunwave, with its logo, a coral flamingo that forms the letter q: share your GPUs without running out of VRAM. On a 24 GB GPU, ComfyUI does not fit next to llama.cpp, so it waits. Then it runs next to Blender.">
</p>

![gpuq top in a terminal: two GPUs with their VRAM bars, the running jobs, the ones that wait and why, and the latest events. The model is unloaded for two jobs, then loaded again.](docs/readme/top.svg)

[![CI status](https://github.com/spunwave/gpuq/actions/workflows/ci.yml/badge.svg)](https://github.com/spunwave/gpuq/actions/workflows/ci.yml)
[![License: GPL-3.0](https://img.shields.io/badge/license-GPL--3.0-blue)](LICENSE)

gpuq lets several programs share your GPUs without running out of VRAM: it queues jobs,
unloads LLM models and stops services until there is room. The terminal above is `gpuq top`:
what runs on each card, what waits, and why.

![Without gpuq, ComfyUI does not fit next to llama.cpp on the 24 GB GPU and runs out of memory. With gpuq, ComfyUI and Blender wait their turn, and run side by side once the card has room.](docs/overview.svg)

https://github.com/user-attachments/assets/272f1f68-e8ae-4331-a875-0ab0a6d31d86

```
torch.OutOfMemoryError: CUDA out of memory. Tried to allocate 2.00 GiB. GPU 0 has a total
capacity of 23.57 GiB of which 1.06 GiB is free.
```

```
ggml_backend_cuda_buffer_type_alloc_buffer: allocating 9216.00 MiB on device 0: cudaMalloc
failed: out of memory
```

This is what you get when several programs share a GPU. llama.cpp keeps a model loaded, ComfyUI
starts a workflow, a training script starts, and whichever asks for VRAM last fails. Each one
assumes it has the card to itself.

gpuq is a scheduler for Linux machines with one or more GPUs that hands the cards out in turn,
by priority and free VRAM. Programs that fit run side by side. When one does not fit, it
waits, or gpuq makes room: it unloads the model from the LLM server, stops a service, or
signals a lower-priority job so it can exit cleanly. HTTP requests to llama.cpp, Strata (through
llama-swap), Ollama, ComfyUI and similar servers are held until the card is free, so their
clients do not need to know about gpuq.

It is for a home server where llama.cpp, Strata or Ollama shares one card with ComfyUI and
Whisper, a gaming PC whose card also runs local AI, or a lab machine where several people run
jobs on the same GPUs.

## Install

```sh
curl -fsSL https://raw.githubusercontent.com/spunwave/gpuq/main/install.sh | sh
```

This installs gpuq for you, without root, and starts it as a service. Then:

```sh
gpuq status                              # the lease, the queue and each card's VRAM
gpuq run --vram 8G -- blender -b scene.blend -a
```

Several people use the machine? Then one gpuq for all of them:

```sh
curl -fsSL https://raw.githubusercontent.com/spunwave/gpuq/main/install.sh | sh -s -- --system
```

To upgrade, run the same command again. Packages for Debian, Ubuntu, Fedora and openSUSE, Arch
(AUR), Nix, building from source, uninstalling: [docs/install.md](docs/install.md).

A second `gpuq run` that does not fit next to the first waits in the queue until the card has
room. To put llama.cpp, Strata (through llama-swap), Ollama, ComfyUI or another server behind
gpuq, see [docs/integrations.md](docs/integrations.md) and the configs in [examples/](examples/).

gpuq works with any program that uses the GPU, not only AI tools: renders, video encodes,
simulations and compute jobs go through `gpuq run`. It is in early development; the
configuration format may change before 1.0.

How the scheduler works inside: [docs/how-it-works.md](docs/how-it-works.md).

## Features

- Priority classes, configurable
- Leases tied to a client connection, released when the client exits
- VRAM accounting, so jobs that fit can share the card
- Cooperative preemption: jobs receive a signal and exit on their own
- Service control through systemd, Docker, Podman, custom commands, or the server's own model
  unload API
- HTTP gate in front of LLM servers and services, holding requests while the GPU is busy
- Resident LLM model, reloaded with its KV cache after other jobs
- Every AMD and NVIDIA GPU detected and scheduled from one queue, with device ids worked out
  from PCI addresses; integrated GPUs can be left out
- Jobs on one card, on any card with room, or on several cards at once, granted all together
- LLM servers split over several cards, unloaded and reloaded on all of them together
- Optional per-class model hold: while an important client uses the LLM server, requests for
  other models from less important clients wait, so a server with one model at a time does
  not swap back and forth
- AMD and NVIDIA VRAM probes, plus a custom probe command
- Optional: the graphical desktop is stopped or moved to another GPU while its VRAM is needed,
  and given back afterwards

## Supported software

- Any command, through `gpuq run`: Blender, ffmpeg, training scripts, CUDA, ROCm or Vulkan programs
- Any service managed by systemd, Docker, Podman or custom commands
- Programs that integrate directly, through the [lease API](docs/lease-api.md)
- LLM servers, with model unloading: llama.cpp `llama-server`,
  [Strata](https://github.com/Niko1221/Strata) through llama-swap, llama-swap, Ollama, vLLM, SGLang
- ComfyUI, with request gating
- Stable Diffusion web UIs (AUTOMATIC1111, Forge, SD.Next), LM Studio and text-generation-webui,
  with request gating and model unloading through their APIs
- KoboldCpp, with request gating, stopped and started as a service
- Immich ML, by pausing its job queues until the GPU is free, or with request gating

Example configurations are in [examples/](examples/), including a Docker Compose stack of
Ollama, Open WebUI and ComfyUI ([examples/compose](examples/compose/)).

## Usage

The config is `~/.config/gpuq/config.toml`, or `/etc/gpuq/config.toml` for the whole machine.
`gpuq setup` writes one with no LLM server behind gpuq:

```toml
[llm]
backend = "none"
```

gpuq detects the GPUs itself. To leave one out, for example the CPU's integrated GPU, add
`exclude = ["0000:15:00.0"]` (its PCI address, shown by `gpuq check-config`) or
`skip_integrated = true` to a `[gpu]` table. Restart the service after a change:
`systemctl --user restart gpuq`, or `sudo systemctl restart gpuq`.

Run a job:

```sh
gpuq run --class batch --vram 8G -- blender -b scene.blend -a
```

A job goes to any card with room. With several GPUs, `--card NAME` pins it to one card,
`--card gpu0,gpu1` or `--card all` gives it several cards at once, and `--cards 2` any two
cards with room. `--vram` applies to each card.

Other commands:

```
gpuq status          show the current lease holders and the queue (--json: stable, schema 1)
gpuq top             the same, live in the terminal; end leases, hold the card, list processes
gpuq why ID|NAME     what a lease holds or a queued job waits for, and why
gpuq procs           processes using VRAM on each card, and their lease (or none)
gpuq release ID|NAME end someone's lease, or drop a queued job (--queued NAME: only that)
gpuq reload          re-read the config without a restart (also on SIGHUP)
gpuq hold            hold the GPU until interrupted
gpuq hold -- CMD     run CMD and hold the GPU exactly as long as it lives
gpuq hold --until-release --owner NAME / gpuq release --owner NAME   a toggle
gpuq setup           write a config, start the service, check access; again after an upgrade
gpuq check-config    validate the configuration and read the GPUs
gpuq daemon          run the scheduler
gpuq desktop         see "The desktop" below
```

To run an LLM server behind gpuq, see [docs/integrations.md](docs/integrations.md).

### The desktop

On a machine used mostly remotely, the display manager and the session hold VRAM on the card.
With `[desktop] policy = "stop"`, gpuq stops them while a large model is loaded or a job does
not fit, and starts the display manager again later. `policy = "offload"` restarts the desktop
on another GPU instead, when the monitors are connected there. Nothing happens while someone is
logged in at the seat. See [docs/desktop.md](docs/desktop.md).

```
gpuq desktop                 state and the processes on the card
gpuq desktop restore         give the desktop back now
```

## Roadmap

- One LLM server per GPU
- Web UI
- Foreground and game detection
- Prometheus metrics
- Intel VRAM probe

See [docs/roadmap.md](docs/roadmap.md).

## Documentation

- [Installing](docs/install.md)
- [How it works](docs/how-it-works.md)
- [Integrations](docs/integrations.md)
- [Configuration reference](docs/config.md)
- [The desktop](docs/desktop.md)
- [Lease API](docs/lease-api.md)
- [Roadmap](docs/roadmap.md)

## Building and testing

```sh
cargo build --release
cargo test
cargo clippy --all-targets -- -D warnings
```

The test suite does not require a GPU.

## License

Copyright (C) 2026 spunwave

gpuq is licensed under the GNU General Public License v3.0 or later. See [LICENSE](LICENSE).
