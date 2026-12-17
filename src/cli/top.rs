// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 spunwave

//! `gpuq top`: `/status` live in the terminal, with why, release, hold, procs and reload.
//!
//! The screen is drawn from the `/status` JSON alone, polled every `--interval`. Keys turn
//! into the same requests the other client commands send.
use std::collections::HashMap;
use std::io::IsTerminal;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use ratatui::crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::layout::{Constraint, Flex, Layout, Rect};
use ratatui::style::{Color, Style, Stylize};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, Cell, Clear, Paragraph, Row, Table, TableState, Wrap};
use ratatui::{DefaultTerminal, Frame};
use serde_json::{json, Value};

use super::client::{self, ClientError};
use super::say;
use super::status::{
    age, arr, clock, explain, hold_line, immich_line, model_line, n, procs_text, s,
};

/// How long one request may take before the screen says gpuq does not answer. `/status`
/// answers with a partial result within [`crate::api::STATUS_TIMEOUT`]; allow a second for the
/// network round trip.
const TIMEOUT: Duration = crate::api::STATUS_TIMEOUT.saturating_add(Duration::from_secs(1));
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
    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            say(&format!("cannot start the runtime: {e}"));
            return ExitCode::FAILURE;
        }
    };
    let every = Duration::from_secs_f64(interval.max(0.2));
    let mut term = match ratatui::try_init() {
        Ok(t) => t,
        Err(e) => {
            say(&format!("cannot set up the terminal: {e}"));
            return ExitCode::FAILURE;
        }
    };
    let res = run_loop(&rt, &mut term, App::new(addr), every);
    ratatui::restore();
    match res {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            say(&format!("terminal: {e}"));
            ExitCode::FAILURE
        }
    }
}

enum KeyResult {
    Keep,
    Refresh,
    Quit,
}

fn dispatch(
    rt: &tokio::runtime::Runtime,
    app: &mut App,
    k: KeyEvent,
) -> std::io::Result<KeyResult> {
    if k.kind != KeyEventKind::Press {
        return Ok(KeyResult::Keep);
    }
    Ok(match app.key(k) {
        Step::Quit => KeyResult::Quit,
        Step::Send(req) => {
            let r = rt.block_on(perform(&app.addr, &req));
            app.done(r);
            KeyResult::Refresh
        }
        Step::None => KeyResult::Keep,
    })
}

fn run_loop(
    rt: &tokio::runtime::Runtime,
    term: &mut DefaultTerminal,
    mut app: App,
    every: Duration,
) -> std::io::Result<()> {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut next = Instant::now();
    let mut fetching = false;
    loop {
        if let Ok(r) = rx.try_recv() {
            app.update(r);
            fetching = false;
            next = Instant::now() + every;
        }
        if !fetching && Instant::now() >= next {
            let addr = app.addr.clone();
            let tx = tx.clone();
            rt.spawn(async move {
                let _ = tx.send(get(&addr, "/status").await);
            });
            fetching = true;
        }
        term.draw(|f| app.draw(f))?;
        if fetching {
            // Drive the fetch in short slices so keys and drawing stay responsive.
            let done = rt.block_on(async {
                tokio::select! {
                    r = rx.recv() => Some(r),
                    _ = tokio::time::sleep(Duration::from_millis(50)) => None,
                }
            });
            if let Some(r) = done {
                if let Some(r) = r {
                    app.update(r);
                }
                fetching = false;
                next = Instant::now() + every;
            }
            if event::poll(Duration::ZERO)? {
                if let Event::Key(k) = event::read()? {
                    match dispatch(rt, &mut app, k)? {
                        KeyResult::Quit => return Ok(()),
                        KeyResult::Refresh => next = Instant::now(),
                        KeyResult::Keep => {}
                    }
                }
            }
            continue;
        }
        if !event::poll(next.saturating_duration_since(Instant::now()))? {
            continue;
        }
        if let Event::Key(k) = event::read()? {
            match dispatch(rt, &mut app, k)? {
                KeyResult::Quit => return Ok(()),
                KeyResult::Refresh => next = Instant::now(),
                KeyResult::Keep => {}
            }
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
    match tokio::time::timeout(TIMEOUT, client::post_json(addr, path, body)).await {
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
        Req::Hold(body) => post(addr, "/hold", body).await.map(Done::Note),
        Req::Reload => post(addr, "/reload", &json!({})).await.map(Done::Note),
    }
}

/// A request a key asks for.
#[derive(Clone, Debug, PartialEq)]
enum Req {
    /// `POST /release` with this body.
    Release(Value),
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
}

#[derive(Debug)]
enum Popup {
    Text {
        title: String,
        body: String,
        scroll: u16,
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
        }
    }

    fn update(&mut self, r: Result<Value, String>) {
        match r {
            Ok(st) => {
                for p in Pane::ALL {
                    let len = arr(&st, p.key()).len();
                    self.sel[p.idx()] = self.sel[p.idx()].min(len.saturating_sub(1));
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
                self.popup = Some(Popup::Text {
                    title,
                    body,
                    scroll: 0,
                })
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
                let scroll = match k.code {
                    KeyCode::Esc | KeyCode::Char('q') | KeyCode::Enter => return Step::None,
                    KeyCode::Down | KeyCode::Char('j') => scroll.saturating_add(1),
                    KeyCode::Up | KeyCode::Char('k') => scroll.saturating_sub(1),
                    KeyCode::PageDown | KeyCode::Char(' ') => scroll.saturating_add(10),
                    KeyCode::PageUp => scroll.saturating_sub(10),
                    _ => scroll,
                };
                let max = u16::try_from(body.lines().count()).unwrap_or(u16::MAX);
                self.popup = Some(Popup::Text {
                    title,
                    body,
                    scroll: scroll.min(max.saturating_sub(1)),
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
            scroll: 0,
        });
    }

    fn ask_release(&mut self) {
        let Some(row) = self.selected() else {
            return;
        };
        let (prompt, body) = match self.pane {
            Pane::Leases => (
                format!(
                    "End lease {} {}/{}? Its job is asked to stop.",
                    s(row, "id"),
                    s(row, "class"),
                    s(row, "name")
                ),
                json!({ "id": s(row, "id") }),
            ),
            Pane::Queue => (
                format!(
                    "Drop queued {}/{} from the queue?",
                    s(row, "class"),
                    s(row, "name")
                ),
                json!({ "id": s(row, "name") }),
            ),
            Pane::Holds => (
                format!("Release the hold of {}?", s(row, "owner")),
                json!({ "owner": s(row, "owner") }),
            ),
        };
        self.popup = Some(Popup::Confirm {
            prompt,
            req: Req::Release(body),
        });
    }

    fn draw(&self, f: &mut Frame) {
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
        let [head, _, cards_a, _, leases, queue, holds_a, recent, foot] = Layout::vertical([
            Constraint::Length(2),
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
            Constraint::Length(1),
        ])
        .areas(area);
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
            Span::from(format!("   gpuq {}", s(st, "version"))).bold(),
            Span::from(format!("   {}", self.addr)).dark_gray(),
            "   state ".dark_gray(),
            Span::from(s(st, "state").to_owned()).bold(),
            "   LLM ".dark_gray(),
            Span::from(format!(
                "{} in flight, idle {}",
                n(st, "inflight_llm"),
                age(n(st, "llm_idle_s"))
            )),
        ]);
        let mut second: Vec<Span> = Vec::new();
        if let Some(e) = &self.err {
            second.push(Span::from(format!("{e}   ")).red());
        }
        if let Some(e) = st.get("error").and_then(Value::as_str) {
            second.push(Span::from(e.to_owned()).red());
        }
        if let Some(Value::String(e)) = st.get("backend") {
            second.push(Span::from(format!("backend: {e}")).red());
        } else if let Some(b) = st.get("backend") {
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
                let inner = usize::from((area.width * 90 / 100).saturating_sub(2)).max(1);
                let rows: usize = body
                    .lines()
                    .map(|l| l.chars().count().div_ceil(inner).max(1))
                    .sum();
                let r = centered(area, 90, u16::try_from(rows + 2).unwrap_or(u16::MAX));
                f.render_widget(Clear, r);
                f.render_widget(
                    Paragraph::new(body.as_str())
                        .wrap(Wrap { trim: false })
                        .scroll((*scroll, 0))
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
                let r = centered(area, 70, 4);
                f.render_widget(Clear, r);
                f.render_widget(
                    Paragraph::new(prompt.as_str())
                        .wrap(Wrap { trim: true })
                        .block(
                            Block::bordered()
                                .title(" Confirm ")
                                .title_bottom(" y yes   any other key cancels ".dim())
                                .border_style(Style::new().yellow()),
                        ),
                    r,
                );
            }
            Popup::Hold { buf } => {
                let r = centered(area, 70, 5);
                f.render_widget(Clear, r);
                f.render_widget(
                    Paragraph::new(vec![
                        Line::from(
                            format!(
                                "CLASS [VRAM] [OWNER]; VRAM defaults to all, OWNER to {HOLD_OWNER}"
                            )
                            .dim(),
                        ),
                        Line::from(vec![
                            Span::from("> "),
                            Span::from(buf.as_str()).bold(),
                            "█".into(),
                        ]),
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
                let text = Text::from(HELP);
                let r = centered(area, 70, text.lines.len() as u16 + 2);
                f.render_widget(Clear, r);
                f.render_widget(
                    Paragraph::new(text).block(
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
r, del        end the selected lease, drop the queued job, or release the hold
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
        if c.get("llm").and_then(Value::as_bool) == Some(true) && state != "llm" {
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
        let leased: u64 = parts.iter().map(|p| p.0).sum();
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
        let mut tail = vec![
            Span::from(format!("  {used} / {total} MiB  ")),
            Span::from(format!("{:.0}%", ratio * 100.0)).fg(color),
            Span::from(format!("   leased {leased} MiB")).dark_gray(),
        ];
        if c.get("vram_stale").and_then(Value::as_bool) == Some(true) {
            let text = match c.get("vram_age_s").and_then(Value::as_u64) {
                Some(age) => format!("   VRAM stale {}s", age),
                None => "   VRAM stale".to_owned(),
            };
            tail.push(Span::from(text).yellow());
        }
        tail.push(about);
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
        sum += mib;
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
    let w = area.width * pct / 100;
    let h = h.min(area.height);
    Rect {
        x: area.x + (area.width - w) / 2,
        y: area.y + (area.height - h) / 2,
        width: w,
        height: h,
    }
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
        let (w, h) = (140, 40);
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
            Step::Send(Req::Release(json!({"id": "render"})))
        );
        press(&mut a, KeyCode::Tab);
        press(&mut a, KeyCode::Char('r'));
        assert_eq!(
            press(&mut a, KeyCode::Char('y')),
            Step::Send(Req::Release(json!({"owner": "steam"})))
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
}
