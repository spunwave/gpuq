// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 spunwave

//! `gpuq daemon` and `gpuq check-config`: build everything from the config and run it.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{json, Value};
use tokio::net::TcpListener;
use tokio::sync::watch;
use tokio::task::JoinSet;

use super::say;
use crate::api::{Api, StatusExtra};
use crate::arbiter::{self, OffloadHook};
use crate::backend::llama_server::LlamaServer;
use crate::backend::llamaswap::LlamaSwap;
use crate::backend::models::ModelTable;
use crate::backend::none::NoBackend;
use crate::backend::ollama::Ollama;
use crate::backend::stopstart::StopStart;
use crate::backend::Backend;
use crate::config::{CardSpec, Config, ConfigError, GpuVendor, LlmBackend};
use crate::desktop;
use crate::gate::{Gate, GateOptions};
use crate::probe::detect::{make_probe, ProbeOptions, Vendor};
use crate::workload::hook::CommandHook;
use crate::workload::immich::{self, ImmichView};
use crate::workload::managed;
use crate::workload::service::ServiceControl;
use crate::workload::watch as watcher;

/// How long the tasks get to finish after a shutdown signal.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(10);
/// Same, with the Immich adapter configured: its release path gets 30 s.
const SHUTDOWN_GRACE_IMMICH: Duration = Duration::from_secs(35);

/// Every problem in a config error, one per line.
fn problems(e: &ConfigError) -> Vec<String> {
    match e {
        ConfigError::Invalid(items) => items.clone(),
        other => other.to_string().lines().map(str::to_owned).collect(),
    }
}

fn report_config_error(e: &ConfigError) {
    for p in problems(e) {
        say(&p);
    }
}

fn probe_options(c: &CardSpec) -> ProbeOptions {
    ProbeOptions {
        vendor: match c.vendor {
            GpuVendor::Auto => Vendor::Auto,
            GpuVendor::Amd => Vendor::Amd,
            GpuVendor::Nvidia => Vendor::Nvidia,
            GpuVendor::Intel => Vendor::Intel,
            GpuVendor::Command => Vendor::Command,
        },
        pci: c.pci.clone(),
        sysfs_root: c.sysfs_root.clone(),
        nvidia_index: c.nvidia_index,
        nvidia_smi: c.nvidia_smi.clone(),
        command: c.command.clone(),
    }
}

/// One probe per card. A card whose probe cannot be built is an error naming it.
fn build_cards(specs: Vec<CardSpec>) -> Result<Vec<arbiter::Card>, String> {
    specs
        .into_iter()
        .map(|c| {
            let pin_env = c.pin_env();
            let probe = make_probe(&probe_options(&c))
                .map_err(|e| format!("card {}: no usable VRAM probe: {e}", c.name))?;
            match c.env_summary() {
                Some(env) => tracing::info!("card {}: {}, {env}", c.name, probe.device()),
                None => tracing::info!("card {}: {}", c.name, probe.device()),
            }
            Ok(arbiter::Card {
                name: c.name,
                probe,
                margin_mib: c.margin_mib,
                whole_card_baseline_mib: c.whole_card_baseline_mib,
                env: c.env,
                vendor: c.vendor.as_str().to_owned(),
                pin_env,
            })
        })
        .collect()
}

/// `gpuq check-config`.
pub fn check_config(path: Option<PathBuf>, strict: bool, watch: bool) -> ExitCode {
    let cfg = match Config::load(path.as_deref()) {
        Ok(c) => c,
        Err(e) => {
            report_config_error(&e);
            return ExitCode::FAILURE;
        }
    };
    match Config::resolve_path(path.as_deref()) {
        Ok(Some(p)) => outln!("config: {}", p.display()),
        _ => outln!("config: built-in defaults"),
    }
    let found = cfg.detect();
    let specs = cfg.cards_with(&found);
    out!("{}", cfg.describe_with(&found));
    let problems = cfg.reference_problems(&specs);
    if !problems.is_empty() {
        report_config_error(&ConfigError::Invalid(problems));
        return ExitCode::FAILURE;
    }
    let multi = specs.len() > 1;
    let mut failed = false;
    for (name, reading) in read_cards(specs) {
        match reading {
            Ok((device, r)) if multi => outln!(
                "probe {name}: {device}, {} / {} MiB used",
                r.used_mib,
                r.total_mib
            ),
            Ok((device, r)) => {
                outln!("probe: {device}, {} / {} MiB used", r.used_mib, r.total_mib)
            }
            Err(e) => {
                failed = true;
                if multi {
                    say(&format!("warning: card {name}: VRAM probe failed: {e}"));
                } else {
                    say(&format!("warning: VRAM probe failed: {e}"));
                }
            }
        }
    }
    if watch {
        show_watched(&cfg);
    }
    if failed && strict {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

/// `gpuq check-config --watch`: what the daemon, run by this user, would see right now.
#[cfg(unix)]
fn show_watched(cfg: &Config) {
    let source = watcher::Source::system(&cfg.watcher);
    if cfg.watch.is_empty() {
        outln!("watch: no [[watch]] rules");
    }
    for rule in &cfg.watch {
        if let Some(why) = rule.list_problem() {
            outln!("{why}");
        }
        let stop_if = rule.stop_if.iter().map(|m| ("stop_if", m.clone()));
        for (what, m) in [("match", rule.matcher())].into_iter().chain(stop_if) {
            let Some(found) = watcher::matching(&source.proc_root, source.uid, &m) else {
                say("cannot read /proc");
                return;
            };
            outln!("watch {} {what}: {} process(es)", rule.name, found.len());
            for f in found {
                // Command lines and cgroup names are other programs' text.
                let cut = |s: &str| {
                    crate::text::one_line(s)
                        .chars()
                        .take(160)
                        .collect::<String>()
                };
                outln!("  pid {}  exe {}", f.pid, cut(&f.exe));
                outln!("    cmdline {}", cut(&f.cmdline));
                outln!("    cgroup {}", cut(&f.cgroup));
            }
        }
    }
}

#[cfg(not(unix))]
fn show_watched(_: &Config) {
    outln!("watch: Linux only");
}

/// What a card's probe says: the device and its VRAM, or why it cannot be read.
pub(super) type CardReading = Result<(String, crate::probe::VramReading), String>;

/// One reading of every card, by name.
pub(super) fn read_cards(specs: Vec<CardSpec>) -> Vec<(String, CardReading)> {
    specs
        .into_iter()
        .map(|c| {
            let reading = match make_probe(&probe_options(&c)) {
                Ok(probe) => block_on_value(async move {
                    let device = probe.device();
                    (device, probe.read().await.map_err(|e| e.to_string()))
                })
                .map_err(|e| e.to_string())
                .and_then(|(device, r)| r.map(|r| (device, r))),
                Err(e) => Err(e.to_string()),
            };
            (c.name, reading)
        })
        .collect()
}

pub(super) fn block_on_value<T: Send + 'static>(
    fut: impl std::future::Future<Output = T> + Send + 'static,
) -> Result<T, std::io::Error> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map(|rt| rt.block_on(fut))
}

fn init_logging(verbose: bool) {
    use tracing_subscriber::EnvFilter;
    let default = if verbose { "debug" } else { "info" };
    let filter = ["GPUQ_LOG", "RUST_LOG"]
        .iter()
        .find_map(|k| std::env::var(k).ok().filter(|v| !v.is_empty()))
        .and_then(|spec| EnvFilter::try_new(spec).ok())
        .unwrap_or_else(|| EnvFilter::new(default));
    let b = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_ansi(std::io::IsTerminal::is_terminal(&std::io::stderr()))
        .with_writer(std::io::stderr);
    // journald stamps its own time.
    let _ = if std::env::var_os("JOURNAL_STREAM").is_some() {
        b.compact().without_time().with_target(false).try_init()
    } else {
        b.try_init()
    };
}

/// The backend, plus the concrete llama-swap client when that is what it is.
struct Built {
    backend: Arc<dyn Backend>,
    swap: Option<Arc<LlamaSwap>>,
}

fn build_backend(cfg: &Config) -> Result<Built, String> {
    let l = &cfg.llm;
    let url = cfg.gate.backend.as_str();
    let model = if l.resident.is_empty() {
        "default"
    } else {
        l.resident.as_str()
    };
    let control = || {
        l.service
            .as_ref()
            .map(ServiceControl::from_spec)
            .ok_or_else(|| {
                format!(
                    "llm.backend = \"{}\" needs [llm.service]",
                    l.backend.as_str()
                )
            })
    };
    let start_timeout = l
        .service
        .as_ref()
        .map_or(l.load_timeout, |s| s.start_timeout.max(l.load_timeout));
    let plain = |backend: Arc<dyn Backend>| Built {
        backend,
        swap: None,
    };
    Ok(match l.backend {
        LlmBackend::LlamaSwap => {
            let table = ModelTable::new(&l.llama_swap_config)
                .with_cpu_models(l.cpu_models.iter().cloned())
                .with_slot_save_models(l.slot_save_models.iter().cloned())
                .with_cpu_markers(l.cpu_markers.iter().cloned());
            let swap =
                Arc::new(LlamaSwap::new(url, table, l.load_timeout).map_err(|e| e.to_string())?);
            Built {
                backend: swap.clone(),
                swap: Some(swap),
            }
        }
        // gpuq decides when models go: keep them loaded instead of Ollama's 5 min default.
        LlmBackend::Ollama => plain(Arc::new(
            Ollama::new(url)
                .with_cpu_models(l.cpu_models.iter().cloned())
                .with_keep_alive(serde_json::json!(-1))
                .with_load_timeout(l.load_timeout),
        )),
        LlmBackend::LlamaServer => plain(Arc::new(
            LlamaServer::new(url, model, control()?, !l.slot_save_models.is_empty())
                .with_start_timeout(start_timeout),
        )),
        LlmBackend::Vllm => plain(Arc::new(
            StopStart::vllm(url, model, control()?).with_start_timeout(start_timeout),
        )),
        LlmBackend::Sglang => plain(Arc::new(
            StopStart::sglang(url, model, control()?).with_start_timeout(start_timeout),
        )),
        LlmBackend::None => plain(Arc::new(NoBackend)),
    })
}

/// `/status` extra: what the backend has loaded, Immich and the desktop.
struct BackendStatus {
    backend: Arc<dyn Backend>,
    swap: Option<Arc<LlamaSwap>>,
    immich: Option<Arc<ImmichView>>,
    desktop: Option<desktop::Handle>,
}

/// The offload hook of the desktop task, bound once that task exists.
#[derive(Default)]
struct LateHook(std::sync::OnceLock<desktop::Handle>);

#[async_trait]
impl OffloadHook for LateHook {
    async fn run(&self, card: &str) -> bool {
        match self.0.get() {
            Some(h) => h.run(card).await,
            None => false,
        }
    }
}

/// The PCI address of a card: from the config or detection, else from an AMD probe's device.
fn card_pci(c: &CardSpec, probe: Option<&dyn crate::probe::VramProbe>) -> Option<String> {
    if let Some(p) = crate::probe::scan::normalize_pci(&c.pci) {
        return Some(p);
    }
    let dev = probe?.device();
    crate::probe::scan::normalize_pci(dev.strip_prefix("amd:")?)
}

#[async_trait]
impl StatusExtra for BackendStatus {
    async fn extra(&self) -> Value {
        let kind = self.backend.kind();
        let models = match &self.swap {
            Some(swap) => swap.running().await.map(|running| {
                running
                    .into_iter()
                    .map(|m| json!({"model": m.model, "state": m.state}))
                    .collect::<Vec<_>>()
            }),
            None => self.backend.loaded_gpu_models().await.map(|names| {
                names
                    .into_iter()
                    .map(|m| json!({"model": m, "state": "ready"}))
                    .collect()
            }),
        };
        let mut extra = match models {
            Ok(models) => json!({"backend": {"kind": kind, "models": models}}),
            Err(e) => json!({"backend": {"kind": kind, "error": e.to_string()}}),
        };
        if let (Some(view), Some(obj)) = (&self.immich, extra.as_object_mut()) {
            obj.insert("immich".into(), view.json());
        }
        if let (Some(d), Some(obj)) = (&self.desktop, extra.as_object_mut()) {
            obj.insert(
                "desktop".into(),
                serde_json::to_value(d.status()).unwrap_or(Value::Null),
            );
        }
        extra
    }
}

async fn bind(what: &str, host: &str, port: u16) -> Result<TcpListener, String> {
    let host = match host {
        "*" => "0.0.0.0",
        h => h.trim_start_matches('[').trim_end_matches(']'),
    };
    let l = TcpListener::bind((host, port))
        .await
        .map_err(|e| format!("cannot listen on {host}:{port} for the {what}: {e}"))?;
    tracing::info!("{what}: listening on {host}:{port}");
    Ok(l)
}

/// Resolves once `rx` holds true (or the sender is gone).
async fn stopped(mut rx: watch::Receiver<bool>) {
    let _ = rx.wait_for(|v| *v).await;
}

/// `gpuq daemon`.
pub fn run_daemon(path: Option<PathBuf>, verbose: bool) -> ExitCode {
    init_logging(verbose);
    let cfg = match Config::load(path.as_deref()) {
        Ok(c) => c,
        Err(e) => {
            report_config_error(&e);
            if path.is_some_and(|p| !p.exists()) {
                say(
                    "`gpuq setup` writes a config and starts the service (as root: for every user)",
                );
            }
            return ExitCode::FAILURE;
        }
    };
    let rt = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            say(&format!("cannot start the runtime: {e}"));
            return ExitCode::FAILURE;
        }
    };
    let code = match rt.block_on(serve(cfg, path.as_deref())) {
        Ok(()) => ExitCode::SUCCESS,
        Err(msg) => {
            say(&msg);
            ExitCode::FAILURE
        }
    };
    rt.shutdown_timeout(Duration::from_secs(1));
    code
}

async fn serve(cfg: Config, path: Option<&Path>) -> Result<(), String> {
    let source = match Config::resolve_path(path) {
        Ok(Some(p)) => p.display().to_string(),
        _ => "built-in defaults".to_owned(),
    };
    tracing::info!(
        "gpuq {} starting, config: {source}, backend: {}",
        env!("GPUQ_VERSION"),
        cfg.llm.backend.as_str()
    );

    let specs = cfg.cards_with(&cfg.detect());
    let problems = cfg.reference_problems(&specs);
    if !problems.is_empty() {
        return Err(ConfigError::Invalid(problems).to_string());
    }
    let desktop_card = cfg.desktop_card(&specs);
    let desktop_spec = specs.iter().find(|c| c.name == desktop_card).cloned();
    let scan_cards: Vec<(String, PathBuf, String)> = specs
        .iter()
        .filter_map(|c| Some((c.name.clone(), c.sysfs_root.clone(), card_pci(c, None)?)))
        .collect();
    let cards = build_cards(specs)?;
    let Built { backend, swap } = build_backend(&cfg)?;
    let command_hook: Option<Arc<dyn OffloadHook>> = (!cfg.hooks.offload.is_empty()).then(|| {
        Arc::new(CommandHook::new(
            cfg.hooks.offload.clone(),
            cfg.hooks.offload_timeout,
        )) as Arc<dyn OffloadHook>
    });
    // The desktop task needs the arbiter, and the arbiter its hook: bind it once both exist.
    let desktop_hook = Arc::new(LateHook::default());
    let hook = match (cfg.desktop.enabled(), command_hook) {
        (false, h) => h,
        (true, None) => Some(desktop_hook.clone() as Arc<dyn OffloadHook>),
        (true, Some(h)) => Some(Arc::new(desktop::Chain(vec![
            desktop_hook.clone() as Arc<dyn OffloadHook>,
            h,
        ])) as Arc<dyn OffloadHook>),
    };

    let gate_listener = match cfg.llm.backend {
        LlmBackend::None => None,
        _ => Some(bind("gate", &cfg.gate.host, cfg.gate.port).await?),
    };
    let api_listener = bind("api", &cfg.api.host, cfg.api.port).await?;
    let (api_token, token_source) = crate::config::token::for_daemon(&cfg.api)?;
    tracing::info!("api: clients authenticate with the token from {token_source}");

    let desktop_probe = cards
        .iter()
        .find(|c| c.name == desktop_card)
        .map(|c| c.probe.clone());
    let handle = arbiter::spawn_cards(cfg.arbiter_settings(), cards, 0, backend.clone(), hook);
    // Per API port so concurrent daemons do not share one file; the same daemon keeps its
    // path across a restart on the same address. Without a state dir, `gpuq run` jobs still
    // re-adopt their leases after a restart, taken on trust.
    let resume_file = cfg
        .api
        .holds_path()
        .map(|p| p.with_file_name(format!("resumes-{}.json", cfg.api.port)));
    if resume_file.is_none() {
        tracing::warn!(
            "no state dir (XDG_STATE_HOME or HOME): after a restart, lease resumes cannot be \
             checked and are taken on trust"
        );
    }
    handle.set_resume_file(resume_file);
    let (stop_tx, stop_rx) = watch::channel(false);
    let mut tasks = JoinSet::new();

    let desktop = if cfg.desktop.enabled() {
        let d = &cfg.desktop;
        let pci = desktop_spec
            .as_ref()
            .and_then(|c| card_pci(c, desktop_probe.as_deref()));
        let nodes = match (&pci, &desktop_spec) {
            (Some(p), Some(c)) => desktop::procs::Nodes::for_pci(&c.sysfs_root, p),
            _ => desktop::procs::Nodes::default(),
        };
        if nodes.is_empty() {
            tracing::warn!(
                "desktop: no DRM nodes found for {desktop_card}; processes on it cannot be checked"
            );
        }
        let card = match (&pci, &desktop_spec) {
            (Some(p), Some(c)) => Some((c.sysfs_root.clone(), p.clone())),
            _ => None,
        };
        let sys = desktop::system::Real::new(
            nodes,
            card,
            desktop_probe,
            &d.user,
            d.elevate.clone(),
            d.command_timeout,
            d.stop_timeout,
        );
        let input = d
            .wake_on_input
            .then(|| desktop::input::InputWatch::start(d.input_devices.clone()));
        let parts = desktop::Parts {
            card: desktop_card.clone(),
            pci,
            sys: Arc::new(sys),
            work: Arc::new(desktop::Gpuq {
                arbiter: handle.clone(),
                backend: backend.clone(),
            }),
            input,
            arbiter: Some(handle.clone()),
        };
        let h = desktop::spawn(d.clone(), parts, stop_rx.clone()).await;
        let _ = desktop_hook.0.set(h.clone());
        Some(h)
    } else {
        None
    };

    if let Some(listener) = gate_listener {
        let options = GateOptions {
            backend_url: cfg.gate.backend.clone(),
            model_classes: cfg
                .llm
                .model_classes
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect::<HashMap<_, _>>(),
        };
        let gate = Gate::new(options, backend.clone(), handle.clone());
        tasks.spawn(gate.serve(listener, stopped(stop_rx.clone())));
    }
    let immich_view = cfg.immich.as_ref().map(|_| ImmichView::new());
    let extra = Arc::new(BackendStatus {
        backend,
        swap,
        immich: immich_view.clone(),
        desktop: desktop.clone(),
    });
    let current = Arc::new(std::sync::Mutex::new(cfg.clone()));
    let (rules_tx, rules_rx) = tokio::sync::watch::channel(watcher::Setup {
        rules: cfg.watch.clone(),
        shared: cfg.watcher.clone(),
        stamps: file_stamps(path, &cfg),
    });
    let reloader: crate::api::Reloader = {
        let (h, cur, path) = (handle.clone(), current.clone(), path.map(Path::to_path_buf));
        Arc::new(move || reload_config(path.as_deref(), &cur, &h, &rules_tx))
    };
    let holds = crate::api::Holds::new(cfg.api.holds_path());
    holds.restore(&handle);
    let board = watcher::Board::new(&cfg.watch);
    let mut api = Api::new(handle.clone(), extra)
        .with_token(api_token)
        .with_host(cfg.api.host.clone())
        .with_yield_signal(cfg.run.yield_signal.clone())
        .with_reload(reloader.clone())
        .with_procs(proc_scan(scan_cards, cfg.api.procs_elevate.clone()))
        .with_holds(holds.clone())
        .with_watch(board.clone());
    if let Some(d) = desktop {
        api = api.with_desktop(d);
    }
    tasks.spawn(api.serve(api_listener, stopped(stop_rx.clone())));
    if let (Some(im), Some(view)) = (cfg.immich.clone(), immich_view) {
        let (arbiter, rx) = (handle.clone(), stop_rx.clone());
        tasks.spawn(async move {
            if let Err(e) = immich::run(im, arbiter, rx, view).await {
                tracing::error!("immich adapter stopped: {e:#}");
            }
        });
    }
    // Also without entries: a reload can bring some, and holds of earlier ones must end.
    #[cfg(unix)]
    {
        tasks.spawn(watcher::run(
            rules_rx.clone(),
            watcher::Source::system(&cfg.watcher),
            handle.clone(),
            holds,
            board,
            stop_rx.clone(),
        ));
        if let Ok(Some(file)) = Config::resolve_path(path) {
            let (cur, reload, rx) = (current.clone(), reloader.clone(), stop_rx.clone());
            tasks.spawn(auto_reload(file, cur, reload, rules_rx.clone(), rx));
        }
    }
    let services = cfg.service.clone();
    let managed_rx = stop_rx.clone();
    tasks.spawn(async move {
        if let Err(e) = managed::run(services, handle, managed_rx).await {
            tracing::error!("managed services stopped: {e}");
        }
    });

    sd_notify_ready();
    wait_for_signal(reloader).await;
    tracing::info!("shutting down");
    let _ = stop_tx.send(true);
    // The Immich adapter may need to stop its container (up to 30 s) before the card is free.
    let grace = if cfg.immich.is_some() {
        SHUTDOWN_GRACE_IMMICH
    } else {
        SHUTDOWN_GRACE
    };
    let drain = async { while tasks.join_next().await.is_some() {} };
    if tokio::time::timeout(grace, drain).await.is_err() {
        tracing::warn!(
            "tasks still running after {}s; exiting anyway",
            grace.as_secs()
        );
    }
    Ok(())
}

/// `GET /procs`: the DRM holders of each card, scanned in-process, or through `elevate`
/// (`gpuq scan-drm`) to see other users' processes. Nothing runs until asked.
fn proc_scan(cards: Vec<(String, PathBuf, String)>, elevate: Vec<String>) -> crate::api::ProcScan {
    let cards = Arc::new(cards);
    Arc::new(move || {
        let (cards, elevate) = (cards.clone(), elevate.clone());
        Box::pin(async move {
            let mut out = serde_json::Map::new();
            for (name, sysfs, pci) in cards.iter() {
                let holders = if elevate.is_empty() {
                    let nodes = desktop::procs::Nodes::for_pci(sysfs, pci);
                    let scan = desktop::procs::scan(Path::new("/proc"), &nodes);
                    serde_json::to_value(scan.holders).unwrap_or_default()
                } else {
                    let exe = std::env::current_exe()
                        .map(|p| {
                            p.to_string_lossy()
                                .trim_end_matches(" (deleted)")
                                .to_owned()
                        })
                        .unwrap_or_else(|_| "gpuq".into());
                    let mut argv = elevate.clone();
                    argv.extend([exe, "scan-drm".into(), "--sysfs".into()]);
                    argv.push(sysfs.to_string_lossy().into_owned());
                    argv.extend(["--pci".into(), pci.clone()]);
                    match desktop::system::run(&argv, Duration::from_secs(10)).await {
                        Ok(text) => serde_json::from_str::<Value>(&text)
                            .ok()
                            .and_then(|v| v.get("holders").cloned())
                            .unwrap_or_default(),
                        Err(e) => json!({ "error": e }),
                    }
                };
                out.insert(name.clone(), holders);
            }
            Value::Object(out)
        })
    })
}

/// The files of the config the daemon was started with, and their state.
fn file_stamps(path: Option<&Path>, cfg: &Config) -> Vec<crate::config::Stamp> {
    match Config::resolve_path(path) {
        Ok(Some(file)) => crate::config::stamps(&file, cfg),
        _ => Vec::new(),
    }
}

/// While `[watcher] auto_reload` is on: reload when the config's files have changed and then
/// stayed the same for one look, so that a file is not read half-written.
#[cfg(unix)]
async fn auto_reload(
    file: PathBuf,
    current: Arc<std::sync::Mutex<Config>>,
    reload: crate::api::Reloader,
    mut setup: tokio::sync::watch::Receiver<watcher::Setup>,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) {
    use crate::config::stamps;
    let cfg = || current.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let latest = |setup: &mut tokio::sync::watch::Receiver<watcher::Setup>| {
        let s = setup.borrow_and_update();
        (s.shared.auto_reload, s.stamps.clone())
    };
    let (mut on, mut applied) = latest(&mut setup);
    let mut last = Vec::new();
    loop {
        // Nothing wakes this up while it is off.
        tokio::select! {
            _ = shutdown.wait_for(|s| *s) => return,
            new = setup.changed() => {
                if new.is_err() {
                    return;
                }
                (on, applied) = latest(&mut setup);
                continue;
            }
            _ = tokio::time::sleep(Duration::from_secs(1)), if on => {}
        }
        let now = stamps(&file, &cfg());
        let settled = now == std::mem::replace(&mut last, now.clone());
        if !settled || now == applied {
            continue;
        }
        let event = match reload() {
            Ok(msg) => {
                (on, applied) = latest(&mut setup);
                let restart = msg.split_once("; ").map(|(_, r)| format!(" ({r})"));
                let n = setup.borrow().rules.len();
                watcher::Event::Reloaded(format!(
                    "{n} rules in use{}.",
                    restart.unwrap_or_default()
                ))
            }
            Err(e) => {
                applied = now;
                tracing::warn!("reload failed, keeping the running config: {e}");
                watcher::Event::ReloadFailed(e)
            }
        };
        let on_event = setup.borrow().shared.on_event.clone();
        event.send(&on_event);
    }
}

/// Re-read the config. Classes, class rules, watch rules and the scheduling settings apply at
/// once; other changes are named and need a restart.
fn reload_config(
    path: Option<&Path>,
    current: &std::sync::Mutex<Config>,
    handle: &arbiter::Handle,
    rules: &tokio::sync::watch::Sender<watcher::Setup>,
) -> Result<String, String> {
    let mut cur = current.lock().unwrap_or_else(|e| e.into_inner());
    let before = file_stamps(path, &cur);
    let new = Config::load(path).map_err(|e| e.to_string())?;
    let stamps = match Config::resolve_path(path) {
        Ok(Some(file)) => crate::config::loaded_stamps(&file, &before, &new),
        _ => Vec::new(),
    };
    // What is left different once the reloadable parts are taken from the new config.
    let mut rest = cur.clone();
    rest.classes = new.classes.clone();
    rest.class = new.class.clone();
    {
        let (r, n) = (&mut rest.llm, &new.llm);
        r.idle = n.idle;
        r.idle_wait_classes = n.idle_wait_classes.clone();
        r.gap = n.gap;
        r.class_tuning = n.class_tuning.clone();
        r.reload_when_idle = n.reload_when_idle;
        r.reload_delay = n.reload_delay;
        r.reload_slack_mib = n.reload_slack_mib;
        r.reload_wait = n.reload_wait;
        r.resume_grace = n.resume_grace;
        r.batch_hold = n.batch_hold;
        r.batch_hold_count = n.batch_hold_count;
    }
    let mut restart = Vec::new();
    for (name, differs) in [
        ("[gate]", rest.gate != new.gate),
        ("[api]", rest.api != new.api),
        ("[gpu]", rest.gpu != new.gpu),
        ("[hooks]", rest.hooks != new.hooks),
        ("[llm] backend/models/model_classes", rest.llm != new.llm),
        ("[run]", rest.run != new.run),
        ("[[service]]", rest.service != new.service),
        ("[immich]", rest.immich != new.immich),
        ("[desktop]", rest.desktop != new.desktop),
    ] {
        if differs {
            restart.push(name);
        }
    }
    handle
        .reload(new.arbiter_settings())
        .map_err(|e| e.to_string())?;
    // Keep the running values of what was not applied, so the next reload compares right.
    let mut applied = cur.clone();
    applied.classes = new.classes.clone();
    applied.class = new.class.clone();
    applied.llm = rest.llm.clone();
    applied.watch = new.watch.clone();
    applied.watcher = new.watcher.clone();
    // Sent also when nothing differs: an `exe_list` file may have changed.
    rules.send_replace(watcher::Setup {
        rules: new.watch,
        shared: new.watcher,
        stamps,
    });
    *cur = applied;
    let mut msg =
        "reloaded: classes, class rules, watch rules and scheduling settings applied".to_owned();
    if !restart.is_empty() {
        msg.push_str(&format!(
            "; changed but needs a restart: {}",
            restart.join(", ")
        ));
    }
    tracing::info!("{msg}");
    Ok(msg)
}

#[cfg(unix)]
async fn wait_for_signal(reload: crate::api::Reloader) {
    use tokio::signal::unix::{signal, SignalKind};
    let (Ok(mut term), Ok(mut int), Ok(mut hup)) = (
        signal(SignalKind::terminate()),
        signal(SignalKind::interrupt()),
        signal(SignalKind::hangup()),
    ) else {
        tracing::error!("cannot install signal handlers; waiting for ctrl-c only");
        let _ = tokio::signal::ctrl_c().await;
        return;
    };
    loop {
        tokio::select! {
            _ = term.recv() => return,
            _ = int.recv() => return,
            _ = hup.recv() => {
                if let Err(e) = reload() {
                    tracing::warn!("reload failed, keeping the running config: {e}");
                }
            }
        }
    }
}

#[cfg(not(unix))]
async fn wait_for_signal(_reload: crate::api::Reloader) {
    let _ = tokio::signal::ctrl_c().await;
}

/// Tell systemd (`Type=notify`) that the listeners are up. Best effort.
fn sd_notify_ready() {
    #[cfg(unix)]
    if let Some(addr) = std::env::var_os("NOTIFY_SOCKET").filter(|v| !v.is_empty()) {
        if let Err(e) = notify(&addr, b"READY=1") {
            tracing::warn!("sd_notify failed: {e}");
        }
    }
}

#[cfg(unix)]
fn notify(addr: &std::ffi::OsStr, msg: &[u8]) -> std::io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::net::UnixDatagram;
    let sock = UnixDatagram::unbound()?;
    let bytes = addr.as_bytes();
    if let Some(name) = bytes.strip_prefix(b"@") {
        #[cfg(target_os = "linux")]
        {
            use std::os::linux::net::SocketAddrExt;
            let a = std::os::unix::net::SocketAddr::from_abstract_name(name)?;
            sock.send_to_addr(msg, &a)?;
            return Ok(());
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = name;
            return Err(std::io::Error::other("abstract sockets need Linux"));
        }
    }
    sock.send_to(msg, Path::new(addr))?;
    Ok(())
}
