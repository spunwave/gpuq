// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 spunwave

//! `gpuq top`: `/status` live in the terminal, with why, release, hold, procs and reload.
//!
//! The screen is drawn from the `/status` JSON alone, polled every `--interval`. Keys turn
//! into the same requests the other client commands send.
use std::cell::Cell as StdCell;
use std::collections::HashMap;
use std::future::Future;
use std::io::IsTerminal;
use std::process::ExitCode;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

use hyper::StatusCode;
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::crossterm::terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen};
use ratatui::crossterm::{cursor, execute};
use ratatui::layout::{Constraint, Flex, Layout, Rect};
use ratatui::style::{Color, Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Cell, Clear, Paragraph, Row, Table, TableState};
use ratatui::{DefaultTerminal, Frame};
use serde_json::{json, Value};

use super::client::{self, ClientError};
use super::status::{
    age, arr, clock, explain, hold_line, immich_line, model_line, n, procs_text, s, watch_line,
};
use super::{bird, say};
use crate::text::unsafe_char;

/// How long one request may take before the screen says gpuq does not answer.
const TIMEOUT: Duration = Duration::from_secs(3);
/// The owner of holds taken from `gpuq top` when none is typed.
const HOLD_OWNER: &str = "gpuq-top";
/// What the hold prompt starts with.
const HOLD_DEFAULT: &str = "interactive all";
/// Rows shown at most in the lease and queue tables before they scroll.
const MAX_ROWS: usize = 8;

pub fn top(addr: &str, interval: f64) -> ExitCode {
    if !std::io::stdout().is_terminal() {
        say("top needs a terminal; use `gpuq status` (or `--json`) in scripts");
        return ExitCode::FAILURE;
    }
    // Requests run on a worker thread, so a slow or absent gpuq never freezes the screen.
    let rt = match tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            say(&format!("cannot start the runtime: {e}"));
            return ExitCode::FAILURE;
        }
    };
    let (tx, rx) = std::sync::mpsc::channel();
    // Signals end the loop like `q`, so the terminal is restored.
    if let Err(e) = rt.block_on(watch_signals(tx.clone())) {
        say(&format!("cannot watch signals: {e}"));
        return ExitCode::FAILURE;
    }
    let every = refresh(interval);
    let mut term = match ratatui::try_init() {
        Ok(t) => t,
        Err(e) => {
            say(&format!("cannot set up the terminal: {e}"));
            return ExitCode::FAILURE;
        }
    };
    let res = run_loop(&rt, &mut term, App::new(addr), every, tx, rx);
    ratatui::restore();
    rt.shutdown_background();
    match res {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            say(&format!("terminal: {e}"));
            ExitCode::FAILURE
        }
    }
}

/// The time between refreshes: at least 0.2 s, at most a day (`inf` and huge numbers too).
fn refresh(secs: f64) -> Duration {
    let secs = if secs.is_nan() { 1.0 } else { secs };
    Duration::from_secs_f64(secs.clamp(0.2, 86_400.0))
}

/// What the UI loop waits for.
enum Back {
    Status(Result<Value, String>),
    Done(Result<Done, String>),
    Input(Event),
    /// The terminal cannot be read any more.
    Lost(std::io::Error),
    Quit,
    /// SIGTSTP: give the terminal back, then stop.
    Stop,
    /// SIGCONT: take the terminal again.
    Cont,
}

/// How long the loop may take to end after a signal before the process exits anyway (writing
/// to a frozen terminal blocks).
const QUIT_GRACE: Duration = Duration::from_secs(1);

async fn watch_signals(tx: Sender<Back>) -> std::io::Result<()> {
    use nix::libc::{SIGCONT, SIGTSTP};
    use tokio::signal::unix::{signal, SignalKind};
    let mut int = signal(SignalKind::interrupt())?;
    let mut term = signal(SignalKind::terminate())?;
    let mut hup = signal(SignalKind::hangup())?;
    let mut quit = signal(SignalKind::quit())?;
    let mut stop = signal(SignalKind::from_raw(SIGTSTP))?;
    let mut cont = signal(SignalKind::from_raw(SIGCONT))?;
    tokio::spawn(async move {
        loop {
            let back = tokio::select! {
                _ = int.recv() => Back::Quit,
                _ = term.recv() => Back::Quit,
                _ = hup.recv() => Back::Quit,
                _ = quit.recv() => Back::Quit,
                _ = stop.recv() => Back::Stop,
                _ = cont.recv() => Back::Cont,
            };
            let quits = matches!(back, Back::Quit);
            let _ = tx.send(back);
            if quits {
                tokio::time::sleep(QUIT_GRACE).await;
                let _ = disable_raw_mode();
                std::process::exit(0);
            }
        }
    });
    Ok(())
}

/// Read the terminal on a thread of its own: once the terminal is gone, crossterm's read never
/// returns, and the UI loop must still end.
fn watch_input(tx: Sender<Back>) {
    std::thread::spawn(move || loop {
        let back = match event::read() {
            Ok(e) => Back::Input(e),
            Err(e) => Back::Lost(e),
        };
        let lost = matches!(back, Back::Lost(_));
        if tx.send(back).is_err() || lost {
            return;
        }
    });
}

/// Set the terminal up again after a stop: the shell used it meanwhile.
fn retake(term: &mut DefaultTerminal) -> std::io::Result<()> {
    // Off first: crossterm still counts it as on when the process was stopped by SIGSTOP.
    disable_raw_mode()?;
    enable_raw_mode()?;
    execute!(std::io::stdout(), EnterAlternateScreen, cursor::Hide)?;
    term.clear()
}

fn run_loop(
    rt: &tokio::runtime::Runtime,
    term: &mut DefaultTerminal,
    mut app: App,
    every: Duration,
    tx: Sender<Back>,
    rx: Receiver<Back>,
) -> std::io::Result<()> {
    watch_input(tx.clone());
    let mut next = Instant::now();
    // One status request at a time; the next one is asked for `every` after it answers.
    let mut polling = false;
    loop {
        if !polling && Instant::now() >= next {
            polling = true;
            let (tx, addr) = (tx.clone(), app.addr.clone());
            rt.spawn(async move {
                let _ = tx.send(Back::Status(get(&addr, "/status").await));
            });
        }
        term.draw(|f| app.draw(f))?;
        // While a request runs, its answer ends the wait.
        let wait = if polling {
            TIMEOUT
        } else {
            next.saturating_duration_since(Instant::now())
        };
        let mut back = match rx.recv_timeout(wait) {
            Ok(b) => Some(b),
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => return Ok(()),
        };
        // Everything that came in meanwhile, then one redraw.
        while let Some(b) = back {
            match b {
                Back::Status(r) => {
                    app.update(r);
                    polling = false;
                    next = Instant::now() + every;
                }
                Back::Done(r) => {
                    app.done(r);
                    // Show the effect at once.
                    next = Instant::now();
                }
                Back::Input(Event::Key(k)) if k.kind == KeyEventKind::Press => match app.key(k) {
                    Step::Quit => return Ok(()),
                    Step::Send(req) => {
                        app.note = Some(("sent; waiting for gpuq".into(), false));
                        let (tx, addr) = (tx.clone(), app.addr.clone());
                        rt.spawn(async move {
                            let _ = tx.send(Back::Done(perform(&addr, &req).await));
                        });
                    }
                    Step::None => {}
                },
                Back::Input(_) => {}
                Back::Lost(e) => return Err(e),
                Back::Quit => return Ok(()),
                Back::Stop => {
                    ratatui::restore();
                    let _ = nix::sys::signal::raise(nix::sys::signal::Signal::SIGSTOP);
                }
                Back::Cont => retake(term)?,
            }
            back = rx.try_recv().ok();
        }
    }
}

async fn get(addr: &str, path: &str) -> Result<Value, String> {
    match tokio::time::timeout(TIMEOUT, client::get_json(addr, path)).await {
        Ok(Ok(v)) => Ok(v),
        Ok(Err(ClientError::Down(_))) => Err(format!("gpuq is not running ({addr})")),
        Ok(Err(e)) => Err(e.to_string()),
        Err(_) => Err(format!(
            "gpuq did not answer within {}s ({addr})",
            TIMEOUT.as_secs()
        )),
    }
}

/// POST and return gpuq's message, or its error.
async fn post(addr: &str, path: &str, body: &Value) -> Result<String, String> {
    answer(addr, client::post_json(addr, path, body)).await
}

/// The message in the reply to a POST, or its error.
async fn answer(
    addr: &str,
    reply: impl Future<Output = Result<(StatusCode, Value), ClientError>>,
) -> Result<String, String> {
    match tokio::time::timeout(TIMEOUT, reply).await {
        Ok(Ok((_, v))) if v.get("ok").and_then(Value::as_bool) == Some(true) => {
            if let Some(m) = v.get("message").and_then(Value::as_str) {
                return Ok(m.to_owned());
            }
            // POST /hold says "granted", or "queued" and why.
            let state = v.get("state").and_then(Value::as_str).unwrap_or("ok");
            Ok(
                match v
                    .get("why")
                    .and_then(Value::as_str)
                    .filter(|w| !w.is_empty())
                {
                    Some(why) => format!("hold {state}: {why}"),
                    None => format!("hold {state}"),
                },
            )
        }
        Ok(Ok((_, v))) => Err(v
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("refused")
            .to_owned()),
        Ok(Err(ClientError::Down(_))) => Err(format!("gpuq is not running ({addr})")),
        Ok(Err(e)) => Err(e.to_string()),
        Err(_) => Err(format!("gpuq did not answer within {}s", TIMEOUT.as_secs())),
    }
}

async fn perform(addr: &str, req: &Req) -> Result<Done, String> {
    match req {
        Req::Procs => {
            let v = get(addr, "/procs").await?;
            let text = procs_text(&v);
            Ok(Done::Show(
                "Processes with VRAM".into(),
                if text.is_empty() {
                    "No process holds VRAM.\n".into()
                } else {
                    text
                },
            ))
        }
        Req::Release(body) => post(addr, "/release", body).await.map(Done::Note),
        Req::Drop(name) => answer(addr, client::drop_queued(addr, name))
            .await
            .map(Done::Note),
        Req::EndHold(owner) => {
            still_held(&get(addr, "/status").await?, owner)?;
            post(addr, "/release", &json!({ "owner": owner }))
                .await
                .map(Done::Note)
        }
        Req::Hold(body) => post(addr, "/hold", body).await.map(Done::Note),
        Req::Reload => post(addr, "/reload", &json!({})).await.map(Done::Note),
    }
}

/// Whether `owner` still has a hold. Without one, `POST /release` would end a lease of that name.
fn still_held(st: &Value, owner: &str) -> Result<(), String> {
    if arr(st, "holds").iter().any(|h| s(h, "owner") == owner) {
        Ok(())
    } else {
        Err(format!("{owner} has no hold any more"))
    }
}

/// A request a key asks for.
#[derive(Clone, Debug, PartialEq)]
enum Req {
    /// `POST /release` with this body.
    Release(Value),
    /// Drop the queued job of this name.
    Drop(String),
    /// Release the hold of this owner.
    EndHold(String),
    /// `POST /hold` with this body.
    Hold(Value),
    Reload,
    Procs,
}

/// What a request gave back.
#[derive(Debug)]
enum Done {
    Note(String),
    Show(String, String),
}

#[derive(Debug, PartialEq)]
enum Step {
    None,
    Quit,
    Send(Req),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pane {
    Leases,
    Queue,
    Holds,
}

impl Pane {
    const ALL: [Pane; 3] = [Pane::Leases, Pane::Queue, Pane::Holds];

    fn idx(self) -> usize {
        self as usize
    }

    /// The `/status` array the pane lists.
    fn key(self) -> &'static str {
        match self {
            Pane::Leases => "leases",
            Pane::Queue => "queue",
            Pane::Holds => "holds",
        }
    }

    /// The fields that tell one row of the pane from another.
    fn identity(self) -> &'static [&'static str] {
        match self {
            Pane::Leases => &["id"],
            Pane::Queue => &["kind", "class", "name", "vram", "card"],
            Pane::Holds => &["owner"],
        }
    }

    /// Where row `sel` of `old` is in `new`: the same lease, job or hold, or when it is gone
    /// the row now in its place. Jobs that look the same keep their order.
    fn follow(self, old: &[Value], sel: usize, new: &[Value]) -> usize {
        let last = new.len().saturating_sub(1);
        let Some(row) = old.get(sel) else {
            return sel.min(last);
        };
        let same = |v: &&Value| self.identity().iter().all(|k| s(v, k) == s(row, k));
        let nth = old[..sel].iter().filter(same).count();
        let at: Vec<usize> = (0..new.len()).filter(|&i| same(&&new[i])).collect();
        at.get(nth).or(at.last()).copied().unwrap_or(sel.min(last))
    }
}

#[derive(Debug)]
enum Popup {
    Text {
        title: String,
        body: String,
        /// The first line shown; drawing keeps it within the text.
        scroll: StdCell<usize>,
    },
    Confirm {
        prompt: String,
        req: Req,
    },
    /// The hold prompt: `CLASS [VRAM] [OWNER]`.
    Hold {
        buf: String,
    },
    Help,
}

struct App {
    addr: String,
    /// The last status read, kept while gpuq does not answer.
    st: Option<Value>,
    /// Why the last read failed.
    err: Option<String>,
    /// When the last read succeeded, as Unix time.
    at: Option<u64>,
    pane: Pane,
    sel: [usize; 3],
    popup: Option<Popup>,
    /// The answer to the last request, and whether it is an error.
    note: Option<(String, bool)>,
    /// The color of the q in the name.
    coral: Color,
}

impl App {
    fn new(addr: &str) -> App {
        App {
            addr: addr.to_owned(),
            st: None,
            err: None,
            at: None,
            pane: Pane::Leases,
            sel: [0; 3],
            popup: None,
            note: None,
            coral: bird::coral(),
        }
    }

    fn update(&mut self, r: Result<Value, String>) {
        match r {
            Ok(st) => {
                for p in Pane::ALL {
                    self.sel[p.idx()] =
                        p.follow(self.rows(p), self.sel[p.idx()], arr(&st, p.key()));
                }
                self.st = Some(st);
                self.err = None;
                self.at = Some(unix_now());
            }
            Err(e) => self.err = Some(e),
        }
    }

    fn done(&mut self, r: Result<Done, String>) {
        match r {
            Ok(Done::Note(m)) => self.note = Some((m, false)),
            Ok(Done::Show(title, body)) => {
                self.note = None;
                // A late answer does not replace what is open, such as a half-typed hold.
                if self.popup.is_none() {
                    self.popup = Some(Popup::Text {
                        title,
                        body,
                        scroll: StdCell::new(0),
                    });
                }
            }
            Err(e) => self.note = Some((e, true)),
        }
    }

    fn rows(&self, p: Pane) -> &[Value] {
        self.st.as_ref().map_or(&[], |st| arr(st, p.key()))
    }

    fn selected(&self) -> Option<&Value> {
        self.rows(self.pane).get(self.sel[self.pane.idx()])
    }

    fn key(&mut self, k: KeyEvent) -> Step {
        if k.modifiers.contains(KeyModifiers::CONTROL) && k.code == KeyCode::Char('c') {
            return Step::Quit;
        }
        // Ctrl-R is not r, and Ctrl-H is not a letter to type.
        if k.modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
        {
            return Step::None;
        }
        if let Some(p) = self.popup.take() {
            return self.popup_key(p, k);
        }
        self.note = None;
        match k.code {
            KeyCode::Char('q') | KeyCode::Esc => Step::Quit,
            KeyCode::Tab | KeyCode::Right => {
                self.pane = Pane::ALL[(self.pane.idx() + 1) % 3];
                Step::None
            }
            KeyCode::BackTab | KeyCode::Left => {
                self.pane = Pane::ALL[(self.pane.idx() + 2) % 3];
                Step::None
            }
            KeyCode::Down | KeyCode::Char('j') => {
                let len = self.rows(self.pane).len();
                let sel = &mut self.sel[self.pane.idx()];
                *sel = (*sel + 1).min(len.saturating_sub(1));
                Step::None
            }
            KeyCode::Up | KeyCode::Char('k') => {
                let sel = &mut self.sel[self.pane.idx()];
                *sel = sel.saturating_sub(1);
                Step::None
            }
            KeyCode::Enter | KeyCode::Char('w') => {
                self.why();
                Step::None
            }
            KeyCode::Char('r') | KeyCode::Delete => {
                self.ask_release();
                Step::None
            }
            KeyCode::Char('h') => {
                self.popup = Some(Popup::Hold {
                    buf: HOLD_DEFAULT.into(),
                });
                Step::None
            }
            KeyCode::Char('p') => Step::Send(Req::Procs),
            KeyCode::Char('R') => {
                self.popup = Some(Popup::Confirm {
                    prompt: "Reload the config? Changes that need a restart are only named.".into(),
                    req: Req::Reload,
                });
                Step::None
            }
            KeyCode::Char('?') => {
                self.popup = Some(Popup::Help);
                Step::None
            }
            _ => Step::None,
        }
    }

    fn popup_key(&mut self, p: Popup, k: KeyEvent) -> Step {
        match p {
            Popup::Help => Step::None,
            Popup::Text {
                title,
                body,
                scroll,
            } => {
                let at = scroll.get();
                scroll.set(match k.code {
                    KeyCode::Esc | KeyCode::Char('q') | KeyCode::Enter => return Step::None,
                    KeyCode::Down | KeyCode::Char('j') => at + 1,
                    KeyCode::Up | KeyCode::Char('k') => at.saturating_sub(1),
                    KeyCode::PageDown | KeyCode::Char(' ') => at + 10,
                    KeyCode::PageUp => at.saturating_sub(10),
                    _ => at,
                });
                self.popup = Some(Popup::Text {
                    title,
                    body,
                    scroll,
                });
                Step::None
            }
            Popup::Confirm { req, .. } => match k.code {
                KeyCode::Char('y' | 'Y') => Step::Send(req),
                _ => {
                    self.note = Some(("cancelled".into(), false));
                    Step::None
                }
            },
            Popup::Hold { mut buf } => match k.code {
                KeyCode::Esc => {
                    self.note = Some(("cancelled".into(), false));
                    Step::None
                }
                KeyCode::Enter => match hold_body(&buf) {
                    Some(body) => Step::Send(Req::Hold(body)),
                    None => {
                        self.note = Some(("a hold needs a class".into(), true));
                        Step::None
                    }
                },
                KeyCode::Backspace => {
                    buf.pop();
                    self.popup = Some(Popup::Hold { buf });
                    Step::None
                }
                KeyCode::Char(c) => {
                    buf.push(c);
                    self.popup = Some(Popup::Hold { buf });
                    Step::None
                }
                _ => {
                    self.popup = Some(Popup::Hold { buf });
                    Step::None
                }
            },
        }
    }

    /// The `why` text of the selected row.
    fn why(&mut self) {
        let (Some(st), Some(row)) = (&self.st, self.selected()) else {
            return;
        };
        let who = match self.pane {
            Pane::Leases => s(row, "id"),
            Pane::Queue => s(row, "name"),
            Pane::Holds => s(row, "owner"),
        };
        let mut body = explain(st, who);
        if body.is_empty() {
            body = format!("{who} is gone.\n");
        }
        self.popup = Some(Popup::Text {
            title: format!("Why: {who}"),
            body,
            scroll: StdCell::new(0),
        });
    }

    fn ask_release(&mut self) {
        let Some(row) = self.selected() else {
            return;
        };
        let (prompt, req) = match self.pane {
            Pane::Leases => (
                format!(
                    "End lease {} {}/{}? Its job is asked to stop.",
                    s(row, "id"),
                    s(row, "class"),
                    s(row, "name")
                ),
                Req::Release(json!({ "id": s(row, "id") })),
            ),
            Pane::Queue if s(row, "kind") == "llm" => {
                self.note = Some(("an LLM request cannot be dropped".into(), true));
                return;
            }
            Pane::Queue => (
                format!(
                    "Drop queued {}/{} from the queue?",
                    s(row, "class"),
                    s(row, "name")
                ),
                Req::Drop(s(row, "name").to_owned()),
            ),
            Pane::Holds => (
                format!("Release the hold of {}?", s(row, "owner")),
                Req::EndHold(s(row, "owner").to_owned()),
            ),
        };
        self.popup = Some(Popup::Confirm { prompt, req });
    }

    fn draw(&self, f: &mut Frame) {
        self.draw_all(f);
        // Names come from whoever asked for a lease: nothing in them may reach the terminal as
        // a control sequence.
        for c in &mut f.buffer_mut().content {
            if c.symbol().chars().any(unsafe_char) {
                let clean = c.symbol().replace(char::is_control, "\u{fffd}");
                c.set_symbol(&clean.replace(unsafe_char, ""));
            }
        }
    }

    fn draw_all(&self, f: &mut Frame) {
        let area = f.area();
        let Some(st) = &self.st else {
            let [head, foot] =
                Layout::vertical([Constraint::Min(1), Constraint::Length(1)]).areas(area);
            let msg = match &self.err {
                Some(e) => Line::from(e.clone().red()),
                None => Line::from("connecting".yellow()),
            };
            f.render_widget(
                Paragraph::new(vec![
                    Line::from(vec![
                        "gpuq top".bold(),
                        Span::from(format!("   {}", self.addr)).dark_gray(),
                    ]),
                    Line::from(""),
                    msg,
                    Line::from("Retrying; q quits.".dark_gray()),
                ]),
                indent(head),
            );
            self.draw_footer(f, foot);
            return;
        };
        let cards = arr(st, "cards");
        let holds = arr(st, "holds");
        let overdue = overdue_lines(st);
        // The state, the error and the answer to the last key stay on a short terminal.
        let [head, middle, foot] = Layout::vertical([
            Constraint::Length(2),
            Constraint::Min(0),
            Constraint::Length(1),
        ])
        .areas(area);
        let [_, cards_a, _, leases, queue, holds_a, recent] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Length(cards.len().max(1) as u16),
            Constraint::Length(1),
            Constraint::Length(section_h(arr(st, "leases").len(), 0)),
            Constraint::Length(section_h(arr(st, "queue").len(), overdue.len())),
            Constraint::Length(if holds.is_empty() {
                0
            } else {
                section_h(holds.len(), 0)
            }),
            // Recent events give way first on a short terminal.
            Constraint::Min(0),
        ])
        .areas(middle);
        self.draw_header(f, indent(head), st);
        let colors = lease_colors(st);
        draw_cards(f, indent(cards_a), st, &colors);
        self.draw_section(f, leases, Pane::Leases, st, &colors, Vec::new());
        self.draw_section(f, queue, Pane::Queue, st, &colors, overdue);
        if !holds.is_empty() {
            self.draw_section(f, holds_a, Pane::Holds, st, &colors, Vec::new());
        }
        draw_history(f, recent, st);
        self.draw_footer(f, foot);
        self.draw_popup(f, area);
    }

    /// `● live 17:03:33   gpuq 0.4.1   127.0.0.1:9390   state jobs   LLM idle 6m`, then the
    /// backend and Immich, quieter.
    fn draw_header(&self, f: &mut Frame, area: Rect, st: &Value) {
        let at = self.at.map_or_else(String::new, clock);
        let mut first = match &self.err {
            Some(_) => vec![Span::from(format!("● stale since {at}")).red().bold()],
            None => vec![Span::from(format!("● live {at}")).green()],
        };
        first.extend([
            "   gpu".bold(),
            "q".bold().fg(self.coral),
            Span::from(format!(" {}", s(st, "version"))).bold(),
            Span::from(format!("   {}", self.addr)).dark_gray(),
            "   state ".dark_gray(),
            Span::from(s(st, "state").to_owned()).bold(),
        ]);
        let llm = has_llm(st);
        if llm {
            first.extend([
                "   LLM ".dark_gray(),
                Span::from(format!(
                    "{} in flight, idle {}",
                    n(st, "inflight_llm"),
                    age(n(st, "llm_idle_s"))
                )),
            ]);
        }
        let mut second: Vec<Span> = Vec::new();
        if let Some(e) = &self.err {
            second.push(Span::from(format!("{e}   ")).red());
        }
        if let (true, Some(Value::String(e))) = (llm, st.get("backend")) {
            second.push(Span::from(format!("backend: {e}")).red());
        } else if let (true, Some(b)) = (llm, st.get("backend")) {
            if let Some(models) = b.get("models").and_then(Value::as_array) {
                let list: Vec<String> = models.iter().map(model_line).collect();
                let text = if list.is_empty() {
                    "empty".to_owned()
                } else {
                    list.join(", ")
                };
                second.push(Span::from(format!("backend {text}")).dark_gray());
            }
            if let Some(e) = b.get("error").and_then(Value::as_str) {
                second.push(Span::from(format!("  {e}")).red());
            }
        }
        if let Some(im) = st.get("immich").filter(|v| v.is_object()) {
            second.push(Span::from(format!("   immich {}", immich_line(im))).dark_gray());
        }
        if let Some(h) = st.get("model_hold").filter(|v| v.is_object()) {
            second.push(Span::from(format!("   holding {}", hold_line(h))).yellow());
        }
        if let Some(line) = watch_line(st) {
            second.push(Span::from(format!("   watch {line}")).dark_gray());
        }
        f.render_widget(
            Paragraph::new(vec![Line::from(first), Line::from(second)]),
            area,
        );
    }

    /// A heading, the table (or "none"), extra lines, and a blank line below.
    fn draw_section(
        &self,
        f: &mut Frame,
        area: Rect,
        pane: Pane,
        st: &Value,
        colors: &HashMap<&str, Color>,
        extra: Vec<Line>,
    ) {
        let rows = arr(st, pane.key());
        let focused = pane == self.pane;
        let title = match pane {
            Pane::Leases => "LEASES",
            Pane::Queue => "WAITING",
            Pane::Holds => "HOLDS",
        };
        let table_h = if rows.is_empty() {
            1
        } else {
            1 + rows.len().min(MAX_ROWS) as u16
        };
        let [head, table_a, extra_a] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Length(table_h),
            Constraint::Length(extra.len() as u16),
        ])
        .areas(area);
        f.render_widget(
            Paragraph::new(Line::from(vec![
                if focused { "› ".bold() } else { "  ".into() },
                Span::from(title).bold(),
                Span::from(format!("  {}", rows.len())).dark_gray(),
            ])),
            head,
        );
        f.render_widget(Paragraph::new(extra), indent(extra_a));
        if rows.is_empty() {
            f.render_widget(Paragraph::new("none".dark_gray()), indent(table_a));
            return;
        }
        let card = |w: u16| {
            if arr(st, "cards").len() > 1 {
                Constraint::Length(w)
            } else {
                Constraint::Length(0)
            }
        };
        let (header, widths, body): (Vec<&str>, Vec<Constraint>, Vec<Row>) = match pane {
            Pane::Leases => (
                vec![
                    "", "CLASS", "NAME", "VRAM", "AGE", "CARD", "LEASE", "PID", "",
                ],
                vec![
                    Constraint::Length(1),
                    Constraint::Length(12),
                    Constraint::Length(24),
                    Constraint::Length(10),
                    Constraint::Length(7),
                    card(8),
                    Constraint::Length(12),
                    Constraint::Length(9),
                    Constraint::Length(16),
                ],
                rows.iter()
                    .map(|l| lease_row(l, colors.get(s(l, "id")).copied()))
                    .collect(),
            ),
            Pane::Queue => (
                vec!["CLASS", "NAME", "VRAM", "WAITED", "CARD", "WHY"],
                vec![
                    Constraint::Length(12),
                    Constraint::Length(24),
                    Constraint::Length(10),
                    Constraint::Length(9),
                    card(8),
                    Constraint::Fill(1),
                ],
                rows.iter().map(queue_row).collect(),
            ),
            Pane::Holds => (
                vec!["OWNER", "CLASS", "STATE", "VRAM", "LIVES", "SINCE"],
                vec![
                    Constraint::Length(16),
                    Constraint::Length(12),
                    Constraint::Length(18),
                    Constraint::Length(10),
                    Constraint::Length(28),
                    Constraint::Length(8),
                ],
                rows.iter().map(hold_row).collect(),
            ),
        };
        let table = Table::new(body, widths)
            .header(Row::new(header).dark_gray())
            .column_spacing(2)
            .flex(Flex::Start)
            .row_highlight_style(if focused {
                Style::new().bg(Color::Indexed(237))
            } else {
                Style::new()
            });
        let mut state = TableState::default();
        state.select(Some(self.sel[pane.idx()]));
        f.render_stateful_widget(table, indent(table_a), &mut state);
    }

    fn draw_footer(&self, f: &mut Frame, area: Rect) {
        let line = match &self.note {
            Some((m, true)) => Line::from(m.clone().red()),
            Some((m, false)) => Line::from(m.clone().green()),
            None => Line::from(
                KEYS.iter()
                    .flat_map(|(k, what)| {
                        [
                            Span::from(*k).bold(),
                            Span::from(format!(" {what}   ")).dark_gray(),
                        ]
                    })
                    .collect::<Vec<_>>(),
            ),
        };
        f.render_widget(Paragraph::new(line), indent(area));
    }

    fn draw_popup(&self, f: &mut Frame, area: Rect) {
        let Some(p) = &self.popup else {
            return;
        };
        match p {
            Popup::Text {
                title,
                body,
                scroll,
            } => {
                let (r, lines) = text_box(area, body);
                let page = usize::from(r.height.saturating_sub(2));
                let at = scroll.get().min(lines.len().saturating_sub(page));
                scroll.set(at);
                f.render_widget(Clear, r);
                f.render_widget(
                    Paragraph::new(lines.into_iter().skip(at).take(page).collect::<Vec<_>>())
                        .block(
                            Block::bordered()
                                .title(format!(" {title} "))
                                .title_bottom(" esc close  ↑↓ scroll ".dim())
                                .border_style(Style::new().cyan()),
                        ),
                    r,
                );
            }
            Popup::Confirm { prompt, .. } => {
                let (r, lines) = text_box(area, prompt);
                f.render_widget(Clear, r);
                f.render_widget(
                    Paragraph::new(lines).block(
                        Block::bordered()
                            .title(" Confirm ")
                            .title_bottom(" y yes   any other key cancels ".dim())
                            .border_style(Style::new().yellow()),
                    ),
                    r,
                );
            }
            Popup::Hold { buf } => {
                let r = centered(area, 90, 4);
                // The end of a long line stays in view: "> ", the text and the cursor.
                let room = usize::from(r.width.saturating_sub(5));
                let mut shown = buf.as_str();
                while Span::from(shown).width() > room {
                    let mut rest = shown.chars();
                    rest.next();
                    shown = rest.as_str();
                }
                f.render_widget(Clear, r);
                f.render_widget(
                    Paragraph::new(vec![
                        Line::from(
                            format!(
                                "CLASS [VRAM] [OWNER]; VRAM defaults to all, OWNER to {HOLD_OWNER}"
                            )
                            .dim(),
                        ),
                        Line::from(vec![Span::from("> "), Span::from(shown).bold(), "█".into()]),
                    ])
                    .block(
                        Block::bordered()
                            .title(" Hold the card until released ")
                            .title_bottom(" enter hold   esc cancel ".dim())
                            .border_style(Style::new().cyan()),
                    ),
                    r,
                );
            }
            Popup::Help => {
                let (r, lines) = text_box(area, HELP);
                f.render_widget(Clear, r);
                f.render_widget(
                    Paragraph::new(lines).block(
                        Block::bordered()
                            .title(" Keys ")
                            .border_style(Style::new().cyan()),
                    ),
                    r,
                );
            }
        }
    }
}

const HELP: &str = "\
q, esc        quit
tab, ← →      switch between leases, queue and holds
↑ ↓, j k      select a row
w, enter      why: what the selected row holds or waits for
r, del        end the lease, drop the queued job, or release the hold
h             hold the card until released (CLASS [VRAM] [OWNER])
p             processes with VRAM on each card, and their leases
R             reload the config
?             this help

VRAM bar: one color per lease (its ■ in LEASES), gray for other use
(LLM, desktop, processes without a lease), ░ free.";

/// The keys listed in the footer.
const KEYS: [(&str, &str); 9] = [
    ("q", "quit"),
    ("tab", "section"),
    ("↑↓", "select"),
    ("w", "why"),
    ("r", "release"),
    ("h", "hold"),
    ("p", "procs"),
    ("R", "reload"),
    ("?", "help"),
];

/// Rows of a section: heading, column names and rows (or "none"), extra lines, a blank line.
fn section_h(rows: usize, extra: usize) -> u16 {
    let table = if rows == 0 { 1 } else { 1 + rows.min(MAX_ROWS) };
    (1 + table + extra + 1) as u16
}

/// `area` two columns in, lined up under the section headings.
fn indent(area: Rect) -> Rect {
    Rect {
        x: area.x + 2,
        width: area.width.saturating_sub(2),
        ..area
    }
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// `8192MiB` -> 8192; `all` -> the card's total.
fn lease_mib(vram: &str, total: u64) -> u64 {
    if vram == "all" {
        return total;
    }
    vram.strip_suffix("MiB")
        .and_then(|m| m.parse().ok())
        .unwrap_or(0)
}

/// Whether gpuq runs an LLM backend (`[llm] backend = "none"` does not).
fn has_llm(st: &Value) -> bool {
    st.get("backend")
        .and_then(|b| b.get("kind"))
        .and_then(Value::as_str)
        != Some("none")
}

/// Lease colors: blue, orange, orchid, teal, purple. Neighbors differ most, since a taken
/// color passes to the next one. None is green, yellow or red, which say how full a card is.
const LEASE_COLORS: [Color; 5] = [
    Color::Indexed(39),
    Color::Indexed(215),
    Color::Indexed(170),
    Color::Indexed(43),
    Color::Indexed(141),
];

/// A color per lease: the one its id hashes to, or the next one no other lease has, so a
/// lease keeps its color while others come and go.
fn lease_colors(st: &Value) -> HashMap<&str, Color> {
    let mut taken = [false; LEASE_COLORS.len()];
    let mut out = HashMap::new();
    for l in arr(st, "leases") {
        let id = s(l, "id");
        let start = id.bytes().fold(0usize, |h, b| {
            h.wrapping_mul(31).wrapping_add(usize::from(b))
        }) % LEASE_COLORS.len();
        let k = (0..LEASE_COLORS.len())
            .map(|i| (start + i) % LEASE_COLORS.len())
            .find(|&k| !taken[k])
            .unwrap_or(start);
        taken[k] = true;
        out.insert(id, LEASE_COLORS[k]);
    }
    out
}

/// `gpu0  ██████░░░░░  5123 / 24560 MiB  21%   leased 12288 MiB   jobs, amd:0000:03:00.0`.
/// The bar has each lease's declared VRAM in its color, then other use in gray. The text
/// sits beside the bar, never on it.
fn draw_cards(f: &mut Frame, area: Rect, st: &Value, colors: &HashMap<&str, Color>) {
    let cards = arr(st, "cards");
    let rows = Layout::vertical(vec![Constraint::Length(1); cards.len().max(1)]).split(area);
    for (c, row) in cards.iter().zip(rows.iter()) {
        let name = s(c, "name");
        let state = s(c, "state");
        let mut about = vec![state];
        // The LLM's own card, while jobs hold it.
        if c.get("llm").and_then(Value::as_bool) == Some(true) && state != "llm" && has_llm(st) {
            about.push("LLM card");
        }
        about.push(s(c, "device"));
        let about = Span::from(format!("   {}", about.join(", "))).dark_gray();
        let head = Span::from(format!("{name:<6}")).bold();
        let Some(v) = c.get("vram").filter(|v| v.is_object()) else {
            let e = c.get("vram_error").and_then(Value::as_str).unwrap_or("?");
            f.render_widget(
                Paragraph::new(Line::from(vec![
                    head,
                    Span::from(format!("VRAM unreadable: {e}")).red(),
                    about,
                ])),
                *row,
            );
            continue;
        };
        let (used, total) = (n(v, "used_mib"), n(v, "total_mib"));
        let mut parts: Vec<(u64, Color)> = arr(st, "leases")
            .iter()
            .filter(|l| arr(l, "cards").iter().any(|x| x.as_str() == Some(name)))
            .map(|l| {
                (
                    lease_mib(s(l, "vram"), total),
                    colors.get(s(l, "id")).copied().unwrap_or(Color::Gray),
                )
            })
            .collect();
        let leased = parts.iter().fold(0u64, |sum, p| sum.saturating_add(p.0));
        parts.push((used.saturating_sub(leased), Color::Gray));
        let ratio = if total == 0 {
            0.0
        } else {
            (used as f64 / total as f64).clamp(0.0, 1.0)
        };
        let color = match ratio {
            r if r >= 0.9 => Color::Red,
            r if r >= 0.7 => Color::Yellow,
            _ => Color::Green,
        };
        let tail = vec![
            Span::from(format!("  {used} / {total} MiB  ")),
            Span::from(format!("{:.0}%", ratio * 100.0)).fg(color),
            Span::from(format!("   leased {leased} MiB")).dark_gray(),
            about,
        ];
        let fixed = head.width() + Line::from(tail.clone()).width();
        let bar_w = usize::from(row.width).saturating_sub(fixed).min(40);
        let mut line = vec![head];
        if bar_w >= 10 {
            line.extend(bar(bar_w, total, &parts));
        }
        line.extend(tail);
        f.render_widget(Paragraph::new(Line::from(line)), *row);
    }
}

/// `width` cells for `total` MiB: each `(MiB, color)` part in turn as `█` (at least one cell
/// when not empty, so a small lease still shows), the rest `░`.
fn bar(width: usize, total: u64, parts: &[(u64, Color)]) -> Vec<Span<'static>> {
    let mut spans = Vec::new();
    let (mut sum, mut prev) = (0u64, 0usize);
    for &(mib, color) in parts.iter().filter(|p| p.0 > 0) {
        sum = sum.saturating_add(mib);
        let end = (sum.min(total) as f64 / total.max(1) as f64 * width as f64).round() as usize;
        let end = end.max(prev + 1).min(width);
        if end > prev {
            spans.push(Span::from("█".repeat(end - prev)).fg(color));
            prev = end;
        }
    }
    if prev < width {
        spans.push(Span::from("░".repeat(width - prev)).dark_gray());
    }
    spans
}

fn lease_row(l: &Value, color: Option<Color>) -> Row<'static> {
    let note = if l.get("yield_requested").and_then(Value::as_bool) == Some(true) {
        Cell::from("asked to yield").yellow()
    } else if l.get("yieldable").and_then(Value::as_bool) == Some(true) {
        Cell::from("yieldable").dark_gray()
    } else {
        Cell::from("")
    };
    let pid = l
        .get("pid")
        .and_then(Value::as_u64)
        .map_or("-".to_owned(), |p| p.to_string());
    Row::new(vec![
        Cell::from("■").fg(color.unwrap_or(Color::Gray)),
        Cell::from(s(l, "class").to_owned()),
        Cell::from(s(l, "name").to_owned()).bold(),
        Cell::from(s(l, "vram").to_owned()),
        Cell::from(age(n(l, "age_s"))),
        Cell::from(s(l, "card").to_owned()),
        Cell::from(s(l, "id").to_owned()).dark_gray(),
        Cell::from(pid).dark_gray(),
        note,
    ])
}

fn queue_row(w: &Value) -> Row<'static> {
    let waited = age(n(w, "wait_s"));
    let waited = if w.get("overdue").and_then(Value::as_bool) == Some(true) {
        Cell::from(format!("{waited} !")).red()
    } else {
        Cell::from(waited)
    };
    let vram = match (s(w, "kind"), w.get("vram").and_then(Value::as_str)) {
        ("llm", _) => "LLM".to_owned(),
        (_, Some(v)) => v.to_owned(),
        _ => "-".to_owned(),
    };
    Row::new(vec![
        Cell::from(s(w, "class").to_owned()),
        Cell::from(s(w, "name").to_owned()).bold(),
        Cell::from(vram),
        waited,
        Cell::from(s(w, "card").to_owned()),
        Cell::from(s(w, "why").to_owned()).dark_gray(),
    ])
}

fn hold_row(h: &Value) -> Row<'static> {
    let state = match h.get("lease").and_then(Value::as_str) {
        Some(l) => Cell::from(format!("granted {l}")),
        None => Cell::from("queued").yellow(),
    };
    let lives = match h.get("pid").and_then(Value::as_u64) {
        Some(pid) => format!(
            "while pid {pid} {}",
            h.get("cmd").and_then(Value::as_str).unwrap_or("")
        ),
        None => "until released".to_owned(),
    };
    Row::new(vec![
        Cell::from(s(h, "owner").to_owned()).bold(),
        Cell::from(s(h, "class").to_owned()),
        state,
        Cell::from(s(h, "vram").to_owned()),
        Cell::from(lives).dark_gray(),
        Cell::from(clock(n(h, "since"))).dark_gray(),
    ])
}

/// One line per class whose waits went past its `max_wait` (from `wait_stats`).
fn overdue_lines(st: &Value) -> Vec<Line<'static>> {
    let Some(ws) = st.get("wait_stats").and_then(Value::as_object) else {
        return Vec::new();
    };
    ws.iter()
        .filter(|(_, v)| n(v, "over_max_wait") > 0)
        .map(|(class, v)| {
            let f = |k: &str| v.get(k).and_then(Value::as_f64).unwrap_or(0.0);
            let mean = f("total_s") / n(v, "count").max(1) as f64;
            Line::from(
                format!(
                    "! {class}: {} of {} waits went past max_wait (mean {}, longest {})",
                    n(v, "over_max_wait"),
                    n(v, "count"),
                    age(mean.round() as u64),
                    age(f("max_s").round() as u64)
                )
                .yellow(),
            )
        })
        .collect()
}

fn draw_history(f: &mut Frame, area: Rect, st: &Value) {
    let [head, body] = Layout::vertical([Constraint::Length(1), Constraint::Min(0)]).areas(area);
    f.render_widget(Paragraph::new(Line::from("  RECENT".bold())), head);
    let history = arr(st, "history");
    let fit = usize::from(body.height);
    let lines: Vec<Line> = history[history.len().saturating_sub(fit)..]
        .iter()
        .map(|h| {
            let msg = s(h, "msg");
            let lower = msg.to_ascii_lowercase();
            let problem = ["error", "fail", "cannot", "refused", "max_wait"]
                .iter()
                .any(|w| lower.contains(w));
            Line::from(vec![
                Span::from(format!("{}  ", clock(n(h, "t")))).dark_gray(),
                if problem {
                    Span::from(msg.to_owned()).red()
                } else {
                    Span::from(msg.to_owned())
                },
            ])
        })
        .collect();
    f.render_widget(Paragraph::new(lines), indent(body));
}

/// A box `pct` percent wide and `h` rows high (at most the area's) in the middle of `area`.
fn centered(area: Rect, pct: u16, h: u16) -> Rect {
    let w = (u32::from(area.width) * u32::from(pct) / 100) as u16;
    let h = h.min(area.height);
    Rect {
        x: area.x + (area.width - w) / 2,
        y: area.y + (area.height - h) / 2,
        width: w,
        height: h,
    }
}

/// `text` wrapped, and the popup it fits in.
fn text_box(area: Rect, text: &str) -> (Rect, Vec<Line<'static>>) {
    let width = centered(area, 90, 0).width.saturating_sub(2);
    let lines = wrap(text, usize::from(width));
    let h = u16::try_from(lines.len() + 2).unwrap_or(u16::MAX);
    (centered(area, 90, h), lines)
}

/// `text` as lines at most `width` cells wide, broken after spaces where there are any.
fn wrap(text: &str, width: usize) -> Vec<Line<'static>> {
    let cells = |t: &str| Span::from(t).width();
    let width = width.max(1);
    let mut out = Vec::new();
    for line in text.lines() {
        let (mut cur, mut used) = (String::new(), 0);
        for word in line.split_inclusive(' ') {
            if used > 0 && used + cells(word.trim_end()) > width {
                out.push(Line::from(std::mem::take(&mut cur)));
                used = 0;
            }
            for c in word.chars() {
                let w = cells(c.encode_utf8(&mut [0; 4]));
                if used > 0 && used + w > width {
                    if c == ' ' {
                        continue;
                    }
                    out.push(Line::from(std::mem::take(&mut cur)));
                    used = 0;
                }
                cur.push(c);
                used += w;
            }
        }
        out.push(Line::from(cur));
    }
    out
}

/// The `POST /hold` body for `CLASS [VRAM] [OWNER]`; None without a class.
fn hold_body(input: &str) -> Option<Value> {
    let mut words = input.split_whitespace();
    let class = words.next()?;
    let vram = words.next().unwrap_or("all");
    let owner = words.next().unwrap_or(HOLD_OWNER);
    Some(json!({ "class": class, "vram": vram, "name": owner }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::backend::TestBackend;
    use ratatui::style::Modifier;
    use ratatui::Terminal;

    fn status() -> Value {
        json!({
            "version": "0.4.1", "state": "jobs", "inflight_llm": 0, "llm_idle_s": 65,
            "cards": [{"name": "gpu0", "device": "amd:0000:03:00.0", "state": "jobs", "llm": true,
                       "vram": {"used_mib": 20000, "total_mib": 24560, "gtt_mib": 0}}],
            "leases": [
                {"id": "L1-1", "class": "voice", "name": "gpu-tts", "card": "gpu0",
                 "cards": ["gpu0"], "vram": "8192MiB", "age_s": 902, "pid": 42,
                 "yieldable": true, "yield_requested": false},
                {"id": "L1-2", "class": "realtime", "name": "promo", "card": "gpu0",
                 "cards": ["gpu0"], "vram": "12288MiB", "age_s": 30, "pid": 43,
                 "yieldable": false, "yield_requested": false}
            ],
            "queue": [{"kind": "job", "class": "batch", "name": "render", "card": "gpu0",
                       "vram": "4096MiB", "wait_s": 400, "why": "needs 4096 MiB, 3000 free",
                       "max_wait_s": 300, "overdue": true}],
            "holds": [{"owner": "steam", "class": "game", "pid": null, "since": 0,
                       "lease": null, "vram": "all"}],
            "wait_stats": {"voice": {"count": 4, "total_s": 400.0, "max_s": 300.0,
                                     "last_s": 10.0, "over_max_wait": 1}},
            "history": [{"t": 0, "msg": "grant L1-2 realtime/promo"}],
        })
    }

    fn app() -> App {
        let mut a = App::new("127.0.0.1:9390");
        a.update(Ok(status()));
        a
    }

    fn press(a: &mut App, code: KeyCode) -> Step {
        a.key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    fn screen(a: &App) -> String {
        screen_of(a, 140, 40)
    }

    fn screen_of(a: &App, w: u16, h: u16) -> String {
        let mut t = Terminal::new(TestBackend::new(w, h)).unwrap();
        t.draw(|f| a.draw(f)).unwrap();
        t.backend()
            .buffer()
            .content
            .chunks(usize::from(w))
            .map(|row| row.iter().map(|c| c.symbol()).collect::<String>() + "\n")
            .collect()
    }

    #[test]
    fn shows_cards_leases_queue_holds_and_waits() {
        let out = screen(&app());
        assert!(out.contains("20000 / 24560 MiB  81%"), "{out}");
        assert!(out.contains("● live"), "{out}");
        assert!(out.contains("grant L1-2"), "{out}");
        // Both leases are on gpu0: 8192 + 12288.
        assert!(out.contains("leased 20480 MiB"), "{out}");
        assert!(out.contains("L1-1") && out.contains("gpu-tts"), "{out}");
        assert!(out.contains("6m40s !"), "overdue wait is marked: {out}");
        assert!(out.contains("needs 4096 MiB, 3000 free"), "{out}");
        assert!(out.contains("steam") && out.contains("queued"), "{out}");
        assert!(
            out.contains("! voice: 1 of 4 waits went past max_wait"),
            "{out}"
        );
        assert!(out.contains("grant L1-2 realtime/promo"), "{out}");
    }

    #[test]
    fn no_llm_talk_without_an_llm_backend() {
        let mut st = status();
        st["backend"] = json!({"kind": "none", "models": []});
        let mut a = App::new("127.0.0.1:9390");
        a.update(Ok(st));
        let out = screen(&a);
        assert!(!out.contains("LLM"), "{out}");
        assert!(!out.contains("backend"), "{out}");
        // With a backend, its models and the LLM's card are shown.
        let mut st = status();
        st["backend"] =
            json!({"kind": "llama-swap", "models": [{"model": "qwen", "state": "ready"}]});
        a.update(Ok(st));
        let out = screen(&a);
        assert!(out.contains("backend qwen (ready)"), "{out}");
        assert!(out.contains("LLM card"), "{out}");
    }

    #[test]
    fn down_daemon_is_said_and_old_status_kept() {
        let mut a = App::new("127.0.0.1:9");
        a.update(Err("gpuq is not running (127.0.0.1:9)".into()));
        assert!(screen(&a).contains("gpuq is not running (127.0.0.1:9)"));
        let mut a = app();
        a.update(Err("gpuq did not answer within 3s".into()));
        let out = screen(&a);
        assert!(out.contains("● stale since"), "{out}");
        assert!(out.contains("gpuq did not answer within 3s"), "{out}");
        assert!(out.contains("L1-2"), "last status stays on screen: {out}");
    }

    /// The cells of screen line `y`, and its text.
    fn line_of(buf: &ratatui::buffer::Buffer, y: usize) -> (Vec<ratatui::buffer::Cell>, String) {
        let w = usize::from(buf.area.width);
        let row = buf.content[w * y..w * (y + 1)].to_vec();
        let text = row.iter().map(|c| c.symbol()).collect();
        (row, text)
    }

    #[test]
    fn the_q_of_the_name_is_coral_at_every_width() {
        let mut a = app();
        for color in [
            Color::Rgb(0xE5, 0x53, 0x4B),
            Color::Indexed(167),
            Color::Reset,
        ] {
            a.coral = color;
            for w in [40, 80, 119, 120, 200] {
                let mut t = Terminal::new(TestBackend::new(w, 30)).unwrap();
                t.draw(|f| a.draw(f)).unwrap();
                let (row, text) = line_of(t.backend().buffer(), 0);
                let start = text.find("   gpuq 0.4.1").expect(&text);
                let start = text[..start].chars().count() + 3;
                let name: Vec<Color> = row[start..start + 10].iter().map(|c| c.fg).collect();
                let mut want = [Color::Reset; 10];
                want[3] = color;
                assert_eq!(name, want, "{w} columns");
                assert!(row[start..start + 10]
                    .iter()
                    .all(|c| c.modifier.contains(Modifier::BOLD)));
            }
        }
    }

    #[test]
    fn card_text_is_not_drawn_over_the_bar() {
        let mut t = Terminal::new(TestBackend::new(140, 40)).unwrap();
        t.draw(|f| app().draw(f)).unwrap();
        // The card is the fourth line (header, blank line): name, bar, then the numbers on
        // the default background.
        let (row, text) = line_of(t.backend().buffer(), 3);
        let start = text.find("20000 / 24560").expect(&text);
        let start = text[..start].chars().count();
        assert!(
            row[start..start + 13].iter().all(|c| c.bg == Color::Reset),
            "{text}"
        );
    }

    #[test]
    fn each_lease_has_its_color_in_the_bar_and_its_row() {
        let mut st = status();
        // 23000 used, 20480 of it declared by the two leases: 2520 MiB of other use.
        st["cards"][0]["vram"]["used_mib"] = json!(23000);
        let colors: HashMap<String, Color> = lease_colors(&st)
            .into_iter()
            .map(|(k, v)| (k.to_owned(), v))
            .collect();
        let (c1, c2) = (colors["L1-1"], colors["L1-2"]);
        assert_ne!(c1, c2);
        let mut a = App::new("127.0.0.1:9390");
        a.update(Ok(st));
        let mut t = Terminal::new(TestBackend::new(140, 40)).unwrap();
        t.draw(|f| a.draw(f)).unwrap();
        let buf = t.backend().buffer();
        let (bar, text) = line_of(buf, 3);
        let bar_colors: Vec<Color> = bar
            .iter()
            .filter(|c| c.symbol() == "█")
            .map(|c| c.fg)
            .collect();
        for c in [c1, c2, Color::Gray] {
            assert!(bar_colors.contains(&c), "{c:?} missing from {text}");
        }
        assert!(text.contains('░'), "{text}");
        // Each lease row starts with a ■ in the same color as its part of the bar.
        for (name, color) in [("gpu-tts", c1), ("promo", c2)] {
            let y = (0..40)
                .find(|&y| line_of(buf, y).1.contains(name))
                .expect(name);
            let (row, text) = line_of(buf, y);
            let mark = row.iter().find(|c| c.symbol() == "■").expect(&text);
            assert_eq!(mark.fg, color, "{text}");
        }
    }

    #[test]
    fn a_small_lease_still_shows_in_the_bar() {
        let spans = bar(40, 24560, &[(100, Color::Cyan), (0, Color::Gray)]);
        assert_eq!(spans[0].content, "█");
        assert_eq!(spans[0].style.fg, Some(Color::Cyan));
        assert_eq!(spans[1].content.chars().count(), 39);
        // Absurd sizes fill the bar.
        let huge = (u64::MAX, Color::Cyan);
        assert_eq!(bar(9, 1, &[huge, huge])[0].content.chars().count(), 9);
    }

    #[test]
    fn release_asks_first_and_targets_the_selected_row() {
        let mut a = app();
        press(&mut a, KeyCode::Down);
        assert_eq!(press(&mut a, KeyCode::Char('r')), Step::None);
        assert!(matches!(&a.popup, Some(Popup::Confirm { prompt, .. }) if prompt.contains("L1-2")));
        assert_eq!(
            press(&mut a, KeyCode::Char('y')),
            Step::Send(Req::Release(json!({"id": "L1-2"})))
        );
        // Queued jobs are dropped by name, holds released by owner.
        press(&mut a, KeyCode::Tab);
        press(&mut a, KeyCode::Char('r'));
        assert_eq!(
            press(&mut a, KeyCode::Char('y')),
            Step::Send(Req::Drop("render".into()))
        );
        press(&mut a, KeyCode::Tab);
        press(&mut a, KeyCode::Char('r'));
        assert_eq!(
            press(&mut a, KeyCode::Char('y')),
            Step::Send(Req::EndHold("steam".into()))
        );
    }

    #[test]
    fn release_cancelled_sends_nothing() {
        let mut a = app();
        press(&mut a, KeyCode::Char('r'));
        assert_eq!(press(&mut a, KeyCode::Char('n')), Step::None);
        assert!(a.popup.is_none());
        // Esc closes the confirmation, it does not quit.
        press(&mut a, KeyCode::Char('R'));
        assert_eq!(press(&mut a, KeyCode::Esc), Step::None);
        assert_eq!(press(&mut a, KeyCode::Esc), Step::Quit);
    }

    #[test]
    fn selection_follows_a_shrinking_list() {
        let mut a = app();
        press(&mut a, KeyCode::Down);
        let mut st = status();
        st["leases"].as_array_mut().unwrap().remove(1);
        a.update(Ok(st));
        press(&mut a, KeyCode::Char('r'));
        assert_eq!(
            press(&mut a, KeyCode::Char('y')),
            Step::Send(Req::Release(json!({"id": "L1-1"})))
        );
        // Nothing to release in an empty list.
        let mut st = status();
        st["leases"] = json!([]);
        a.update(Ok(st));
        press(&mut a, KeyCode::Char('r'));
        assert!(a.popup.is_none());
    }

    #[test]
    fn hold_prompt_builds_the_request() {
        let mut a = app();
        press(&mut a, KeyCode::Char('h'));
        assert_eq!(
            press(&mut a, KeyCode::Enter),
            Step::Send(Req::Hold(
                json!({"class": "interactive", "vram": "all", "name": "gpuq-top"})
            ))
        );
        press(&mut a, KeyCode::Char('h'));
        for _ in 0..HOLD_DEFAULT.len() {
            press(&mut a, KeyCode::Backspace);
        }
        for c in "game 8G steam".chars() {
            press(&mut a, KeyCode::Char(c));
        }
        assert_eq!(
            press(&mut a, KeyCode::Enter),
            Step::Send(Req::Hold(
                json!({"class": "game", "vram": "8G", "name": "steam"})
            ))
        );
        press(&mut a, KeyCode::Char('h'));
        for _ in 0..HOLD_DEFAULT.len() {
            press(&mut a, KeyCode::Backspace);
        }
        assert_eq!(press(&mut a, KeyCode::Enter), Step::None);
        assert!(matches!(&a.note, Some((_, true))));
    }

    #[test]
    fn why_explains_the_selected_row() {
        let mut a = app();
        press(&mut a, KeyCode::Tab);
        press(&mut a, KeyCode::Char('w'));
        match &a.popup {
            Some(Popup::Text { body, .. }) => {
                assert!(body.contains("queued job batch/render"), "{body}");
                assert!(body.contains("max_wait 300s, passed"), "{body}");
            }
            p => panic!("expected the why popup, got {p:?}"),
        }
    }

    #[test]
    fn a_lease_is_not_ended_once_the_hold_of_its_name_is_gone() {
        let mut st = status();
        assert_eq!(still_held(&st, "steam"), Ok(()));
        st["holds"] = json!([]);
        assert!(still_held(&st, "steam").is_err());
    }

    #[test]
    fn an_llm_request_is_not_offered_for_dropping() {
        let mut st = status();
        st["queue"][0]["kind"] = json!("llm");
        let mut a = app();
        a.update(Ok(st));
        press(&mut a, KeyCode::Tab);
        press(&mut a, KeyCode::Char('r'));
        assert!(a.popup.is_none());
        assert!(matches!(&a.note, Some((_, true))));
    }

    #[test]
    fn selection_stays_on_its_row_when_others_move() {
        let mut a = app();
        press(&mut a, KeyCode::Down);
        let mut st = status();
        let gone = st["leases"].as_array_mut().unwrap().remove(0);
        a.update(Ok(st));
        assert_eq!(s(a.selected().unwrap(), "id"), "L1-2");
        let mut st = status();
        st["leases"].as_array_mut().unwrap().insert(0, gone);
        a.update(Ok(st));
        assert_eq!(s(a.selected().unwrap(), "id"), "L1-2");
        assert_eq!(a.sel[0], 2);
        // Jobs that look the same keep their order.
        let job = |n: &str| json!({"kind": "job", "name": n});
        let (old, new) = (
            [job("a"), job("x"), job("x")],
            [job("b"), job("x"), job("a"), job("x")],
        );
        assert_eq!(Pane::Queue.follow(&old, 2, &new), 3);
        assert_eq!(Pane::Queue.follow(&old, 1, &new), 1);
        assert_eq!(Pane::Queue.follow(&old, 0, &[]), 0);
    }

    #[test]
    fn control_characters_in_names_do_not_reach_the_terminal() {
        let evil = "\x1b]0;t\x07\u{9b}5m\r\n\tx\u{202e}y";
        let mut st = status();
        for (list, key) in [("leases", "name"), ("queue", "why"), ("holds", "owner")] {
            st[list][0][key] = json!(evil);
        }
        st["history"][0]["msg"] = json!(evil);
        st["state"] = json!(evil);
        let mut a = app();
        a.update(Ok(st));
        for code in ['x', 'w', 'q', 'r'] {
            press(&mut a, KeyCode::Char(code));
            let out = screen(&a);
            assert!(!out.replace('\n', "").chars().any(unsafe_char), "{out:?}");
            assert!(out.contains("\u{fffd}]0;t"), "{out}");
        }
    }

    #[test]
    fn a_long_text_scrolls_to_its_end_and_no_further() {
        let mut a = app();
        let names: Vec<String> = (0..900).map(|i| format!("batch/q{i}")).collect();
        a.done(Ok(Done::Show("Why".into(), names.join(", "))));
        assert!(!screen(&a).contains("batch/q899"));
        for _ in 0..500 {
            press(&mut a, KeyCode::PageDown);
        }
        assert!(screen(&a).contains("batch/q899"));
        press(&mut a, KeyCode::Up);
        assert!(!screen(&a).contains("batch/q899"), "one line up shows");
    }

    #[test]
    fn wrap_breaks_after_spaces_and_inside_long_words() {
        let text = |t: &str, w| -> Vec<String> {
            wrap(t, w)
                .iter()
                .map(|l| l.to_string().trim_end().to_owned())
                .collect()
        };
        assert_eq!(text("one two three\n\nx", 7), ["one two", "three", "", "x"]);
        assert_eq!(text("abcdefgh ij", 3), ["abc", "def", "gh", "ij"]);
        assert_eq!(text("日本語", 4), ["日本", "語"]);
        assert_eq!(text("ab", 0), ["a", "b"]);
    }

    #[test]
    fn help_is_whole_on_an_80_by_24_terminal() {
        let mut a = app();
        press(&mut a, KeyCode::Char('?'));
        let out = screen_of(&a, 80, 24);
        for line in HELP.lines() {
            assert!(out.contains(line), "{line:?} in\n{out}");
        }
    }

    #[test]
    fn the_error_and_the_answer_stay_on_a_short_terminal() {
        let mut a = app();
        a.update(Err("no answer".into()));
        a.note = Some(("released L1-1".into(), false));
        let out = screen_of(&a, 60, 5);
        assert!(
            out.contains("stale since") && out.contains("no answer"),
            "{out}"
        );
        assert!(out.contains("released L1-1"), "{out}");
        for (w, h) in [(1, 1), (2, 2), (1, 9), (9, 1), (300, 3), (1000, 9)] {
            for code in ['w', 'q', 'r', 'n', 'h', '?'] {
                press(&mut a, KeyCode::Char(code));
                screen_of(&a, w, h);
            }
        }
    }

    #[test]
    fn a_late_answer_keeps_what_is_open() {
        let mut a = app();
        a.note = Some(("sent; waiting for gpuq".into(), false));
        press(&mut a, KeyCode::Char('h'));
        a.done(Ok(Done::Show("Processes".into(), "none".into())));
        assert!(matches!(a.popup, Some(Popup::Hold { .. })));
        assert!(a.note.is_none());
        // Ctrl-H is not a letter.
        a.key(KeyEvent::new(KeyCode::Char('h'), KeyModifiers::CONTROL));
        assert!(matches!(&a.popup, Some(Popup::Hold { buf }) if buf == HOLD_DEFAULT));
    }

    #[test]
    fn any_interval_is_a_time() {
        assert_eq!(refresh(0.0), Duration::from_millis(200));
        assert_eq!(refresh(2.0), Duration::from_secs(2));
        assert_eq!(refresh(f64::NAN), Duration::from_secs(1));
        assert_eq!(refresh(f64::INFINITY), Duration::from_secs(86_400));
    }
}
