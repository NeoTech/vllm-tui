//! The dashboard. It holds no logic of its own: keys and the `:` line become engine `Command`s.

use crate::engine::format::{self, count, duration, ms, opt, pct};
use crate::engine::metrics::Stats;
use crate::engine::nibbler::NibblerView;
use crate::engine::session::{Command, Output, Reading, Session};
use anyhow::Result;
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::layout::{Constraint, Flex, Layout, Rect};
use ratatui::style::{Color, Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Clear, Gauge, Paragraph, Sparkline, Wrap};
use ratatui::{DefaultTerminal, Frame};
use std::time::{Duration, Instant};

const ACCENT: Color = Color::Cyan;
const MESSAGE_TTL: Duration = Duration::from_secs(6);

pub fn run(session: Session) -> Result<()> {
    let mut terminal = ratatui::init();
    let result = App::new(session).run(&mut terminal);
    ratatui::restore();
    result
}

enum Mode {
    Normal,
    Command(String),
}

struct App {
    session: Session,
    mode: Mode,
    message: Option<(String, bool, Instant)>,
    help: bool,
    next_tick: Instant,
    quit: bool,
}

impl App {
    fn new(session: Session) -> App {
        App {
            session,
            mode: Mode::Normal,
            message: None,
            help: false,
            next_tick: Instant::now(),
            quit: false,
        }
    }

    fn run(mut self, terminal: &mut DefaultTerminal) -> Result<()> {
        while !self.quit {
            if !self.session.paused() && Instant::now() >= self.next_tick {
                self.next_tick = Instant::now() + self.session.config().interval;
                self.dispatch(Command::Tick);
            }
            terminal.draw(|f| self.draw(f))?;
            let wait = if self.session.paused() {
                Duration::from_millis(250)
            } else {
                self.next_tick
                    .saturating_duration_since(Instant::now())
                    .min(Duration::from_millis(250))
            };
            if event::poll(wait)?
                && let Event::Key(key) = event::read()?
                && key.kind == KeyEventKind::Press
            {
                self.on_key(key);
            }
        }
        Ok(())
    }

    fn dispatch(&mut self, cmd: Command) {
        let is_tick = cmd == Command::Tick;
        match cmd {
            Command::Rates { .. } | Command::Snapshot => {
                self.say("the dashboard already shows these; use the CLI subcommand for text", false);
                return;
            }
            Command::Help => {
                self.help = true;
                return;
            }
            Command::Interval(_) | Command::Url(_) | Command::Resume | Command::Reset => {
                self.next_tick = Instant::now();
            }
            _ => {}
        }
        match self.session.execute(cmd) {
            Ok(Output::Quit) => self.quit = true,
            Ok(Output::Message(m)) => self.say(&m, false),
            Ok(Output::Help(_)) => self.help = true,
            Ok(Output::Reading(_)) => {}
            // Tick errors stay visible in the header through `last_error`.
            Err(e) if !is_tick => self.say(&format!("{e:#}"), true),
            Err(_) => {}
        }
    }

    fn say(&mut self, text: &str, error: bool) {
        self.message = Some((text.to_string(), error, Instant::now()));
    }

    fn on_key(&mut self, key: KeyEvent) {
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            self.quit = true;
            return;
        }
        if let Mode::Command(buf) = &mut self.mode {
            match key.code {
                KeyCode::Esc => self.mode = Mode::Normal,
                KeyCode::Backspace => {
                    if buf.pop().is_none() {
                        self.mode = Mode::Normal;
                    }
                }
                KeyCode::Enter => {
                    let text = std::mem::take(buf);
                    self.mode = Mode::Normal;
                    if !text.trim().is_empty() {
                        match Command::parse(&text) {
                            Ok(cmd) => self.dispatch(cmd),
                            Err(e) => self.say(&format!("{e:#}"), true),
                        }
                    }
                }
                KeyCode::Char(c) => buf.push(c),
                _ => {}
            }
            return;
        }
        if self.help {
            self.help = false;
            return;
        }
        let interval = self.session.config().interval.as_secs_f64();
        let cmd = match key.code {
            KeyCode::Char('q') | KeyCode::Esc => Command::Quit,
            KeyCode::Char('p') | KeyCode::Char(' ') => Command::TogglePause,
            KeyCode::Char('r') => Command::Reset,
            KeyCode::Char('?') | KeyCode::Char('h') => Command::Help,
            KeyCode::Char('+') | KeyCode::Char('=') => {
                Command::Interval(Duration::from_secs_f64(step_interval(interval, true)))
            }
            KeyCode::Char('-') => {
                Command::Interval(Duration::from_secs_f64(step_interval(interval, false)))
            }
            KeyCode::Char(':') => {
                self.mode = Mode::Command(String::new());
                return;
            }
            _ => return,
        };
        self.dispatch(cmd);
    }

    fn draw(&self, f: &mut Frame) {
        let [header, tiles, body, footer] = Layout::vertical([
            Constraint::Length(3),
            Constraint::Length(4),
            Constraint::Min(8),
            Constraint::Length(1),
        ])
        .areas(f.area());
        self.draw_header(f, header);
        let reading = self.session.last();
        self.draw_tiles(f, tiles, reading);
        if let Some(r) = reading
            && let Some(n) = &r.nibbler
        {
            // Like Nibbler's web dashboard: speeds and slots on top, finished requests and agents below.
            let [top, lists] =
                Layout::vertical([Constraint::Min(9), Constraint::Percentage(40)]).areas(body);
            let [left, right] =
                Layout::horizontal([Constraint::Percentage(50), Constraint::Percentage(50)]).areas(top);
            self.draw_charts(f, left);
            draw_slots(f, right, r, n);
            let [done, agents] =
                Layout::horizontal([Constraint::Percentage(55), Constraint::Percentage(45)]).areas(lists);
            draw_finished(f, done, r, n);
            draw_agents(f, agents, r, n);
        } else {
            let [left, right] =
                Layout::horizontal([Constraint::Percentage(58), Constraint::Percentage(42)]).areas(body);
            self.draw_charts(f, left);
            self.draw_details(f, right, reading);
        }
        self.draw_footer(f, footer);
        if self.help {
            draw_help(f);
        }
    }

    fn draw_header(&self, f: &mut Frame, area: Rect) {
        let cfg = self.session.config();
        let model = self
            .session
            .last()
            .and_then(|r| r.model.clone())
            .unwrap_or_else(|| "connecting…".into());
        let status = if let Some(err) = self.session.last_error() {
            Span::styled(format!("● {err}"), Style::new().fg(Color::Red))
        } else if self.session.paused() {
            Span::styled("❚❚ paused", Style::new().fg(Color::Yellow))
        } else {
            Span::styled("● live", Style::new().fg(Color::Green))
        };
        let line = Line::from(vec![
            Span::styled(model, Style::new().bold()),
            "   ".into(),
            Span::styled(cfg.url.clone(), Style::new().dim()),
            "   ".into(),
            status,
            Span::styled(
                format!(
                    "   every {:.2}s · smoothed over {} polls",
                    cfg.interval.as_secs_f64(),
                    cfg.window
                ),
                Style::new().dim(),
            ),
        ]);
        let mut line = line;
        if let Some(r) = self.session.last()
            && let Some(n) = &r.nibbler
        {
            line.spans.insert(
                1,
                Span::styled(
                    format!(
                        "  nibbler {} · up {} · ctx {}",
                        n.version.as_deref().unwrap_or("?"),
                        duration(r.unix_ms as f64 / 1000.0 - n.since),
                        n.n_ctx.map_or("-".into(), |c| count(c as f64)),
                    ),
                    Style::new().dim(),
                ),
            );
        }
        let backend = self.session.last().map_or("vLLM", |r| r.backend.name());
        let block = Block::bordered().title(Span::styled(
            format!(" {backend} monitor "),
            Style::new().fg(ACCENT).bold(),
        ));
        f.render_widget(Paragraph::new(line).block(block), area);
    }

    fn draw_tiles(&self, f: &mut Frame, area: Rect, r: Option<&Reading>) {
        let cols: [Rect; 6] = Layout::horizontal([Constraint::Ratio(1, 6); 6]).areas(area);
        let w = r.and_then(|r| r.window.as_ref());
        let l = r.and_then(|r| r.latest.as_ref());
        let life = r.map(|r| &r.lifetime);
        let pick = |s: Option<&Stats>, g: fn(&Stats) -> Option<f64>| s.and_then(g);
        let nib = r.and_then(|r| r.nibbler.as_ref());
        let live = r.and_then(|r| r.gauges.decode_tps);

        tile(
            f,
            cols[0],
            "Generation",
            opt(pick(w, |s| s.gen_tps), 1, " tok/s"),
            format!("now {}", opt(pick(l, |s| s.gen_tps), 1, "")),
        );
        if nib.is_some() {
            // Finished requests' decode speed, or the running slots' while none finished lately.
            tile(
                f,
                cols[1],
                "Per request",
                opt(pick(w, |s| s.per_request_tps).or(live), 1, " tok/s"),
                format!("live {}", opt(live, 1, "")),
            );
            tile(
                f,
                cols[2],
                "Reading",
                opt(pick(w, |s| s.read_tps), 0, " tok/s"),
                format!(
                    "ttft {} · wall {}",
                    ms(pick(w, |s| s.ttft_mean_ms)),
                    opt(pick(w, |s| s.prefill_tps), 0, "")
                ),
            );
        } else {
            tile(
                f,
                cols[1],
                "Per request",
                opt(pick(w, |s| s.per_request_tps), 1, " tok/s"),
                format!("step {}", ms(pick(w, |s| s.step_ms))),
            );
            tile(
                f,
                cols[2],
                "Prefill (computed)",
                opt(pick(w, |s| s.prefill_tps), 0, " tok/s"),
                format!("ttft {}", ms(pick(w, |s| s.ttft_mean_ms))),
            );
        }
        let (running, waiting) = match (r, nib) {
            (Some(r), Some(n)) => (
                format!("{} / {} slots", r.gauges.running, n.total_slots),
                format!(
                    "{} queued · {} working",
                    r.gauges.waiting,
                    n.agents_working().map_or("-".into(), |a| a.to_string())
                ),
            ),
            (Some(r), None) => (
                format!("{} running", r.gauges.running),
                format!("{} waiting", r.gauges.waiting),
            ),
            _ => ("-".into(), String::new()),
        };
        tile(f, cols[3], "Requests", running, waiting);

        let kv = r.and_then(|r| r.gauges.kv_usage).unwrap_or(0.0).clamp(0.0, 1.0);
        let kv_color = match kv {
            k if k > 0.9 => Color::Red,
            k if k > 0.7 => Color::Yellow,
            _ => Color::Green,
        };
        f.render_widget(
            Gauge::default()
                .block(Block::bordered().title(if nib.is_some() { " Context used " } else { " KV cache " }))
                .gauge_style(Style::new().fg(kv_color))
                .ratio(kv)
                .label(pct(r.and_then(|r| r.gauges.kv_usage))),
            cols[4],
        );

        tile(
            f,
            cols[5],
            "Prefix cache",
            pct(pick(w, |s| s.prefix_hit_rate)),
            format!("lifetime {}", pct(pick(life, |s| s.prefix_hit_rate))),
        );
    }

    fn draw_charts(&self, f: &mut Frame, area: Rect) {
        let [top, mid, bottom] = Layout::vertical([Constraint::Ratio(1, 3); 3]).areas(area);
        let h = self.session.history();
        chart(f, top, "Generation tok/s", h.iter().map(|p| p.gen_tps), Color::Green);
        chart(f, mid, "Per request tok/s", h.iter().map(|p| p.per_request_tps), ACCENT);
        chart(f, bottom, "Prefill (computed) tok/s", h.iter().map(|p| p.prefill_tps), Color::Magenta);
    }

    fn draw_details(&self, f: &mut Frame, area: Rect, r: Option<&Reading>) {
        let [spec, rest] = Layout::vertical([Constraint::Min(7), Constraint::Length(8)]).areas(area);
        let w = r.and_then(|r| r.window.as_ref());
        let life = r.map(|r| &r.lifetime);

        let mut lines = vec![
            kv_line(
                "tokens/step",
                opt(w.and_then(|s| s.spec_mean_len), 2, ""),
                opt(life.and_then(|s| s.spec_mean_len), 2, ""),
            ),
            kv_line(
                "accepted",
                pct(w.and_then(|s| s.spec_accept_rate)),
                pct(life.and_then(|s| s.spec_accept_rate)),
            ),
            Line::default(),
        ];
        let bar_width = (spec.width as usize).saturating_sub(30).clamp(4, 30);
        let positions = life.map_or(0, |s| s.spec_accept_per_pos.len());
        for i in 0..positions {
            let now = w.and_then(|s| s.spec_accept_per_pos.get(i).copied());
            let lt = life.and_then(|s| s.spec_accept_per_pos.get(i).copied());
            let shown = now.or(lt).unwrap_or(0.0);
            lines.push(Line::from(vec![
                format!(" draft {}  ", i + 1).into(),
                Span::styled(bar(shown, bar_width), Style::new().fg(ACCENT)),
                format!(" {:>6}", pct(now)).into(),
                Span::styled(format!("  life {}", pct(lt)), Style::new().dim()),
            ]));
        }
        if positions == 0 {
            lines.push(Line::styled(" no speculative decoding data", Style::new().dim()));
        }
        f.render_widget(
            Paragraph::new(lines).block(
                Block::bordered()
                    .title(" Speculative decoding ")
                    .title_bottom(Line::styled(" window │ lifetime ", Style::new().dim())),
            ),
            spec,
        );

        let get = |g: fn(&Stats) -> Option<f64>| w.and_then(g);
        let lines = vec![
            Line::from(format!(
                " first token  mean {}  p50 {}  p90 {}",
                ms(get(|s| s.ttft_mean_ms)),
                ms(get(|s| s.ttft_p50_ms)),
                ms(get(|s| s.ttft_p90_ms))
            )),
            Line::from(format!(
                " decode step  mean {}  p50 {}  p90 {}",
                ms(get(|s| s.step_ms)),
                ms(get(|s| s.step_p50_ms)),
                ms(get(|s| s.step_p90_ms))
            )),
            Line::default(),
            Line::styled(" since server start", Style::new().dim()),
            Line::from(life.map_or(String::new(), |s| {
                format!(
                    " {} generated · {} prompt tokens",
                    count(s.generated_tokens),
                    count(s.prompt_tokens)
                )
            })),
            Line::from(life.map_or(vec![], |s| {
                let pre = Style::new().fg(if s.preemptions > 0.0 { Color::Red } else { Color::Reset });
                vec![
                    format!(" {} requests finished · ", count(s.finished_requests)).into(),
                    Span::styled(format!("{} preempted", count(s.preemptions)), pre),
                ]
            })),
        ];
        f.render_widget(
            Paragraph::new(lines).block(Block::bordered().title(" Latency & totals ")),
            rest,
        );
    }

    fn draw_footer(&self, f: &mut Frame, area: Rect) {
        let line = match &self.mode {
            Mode::Command(buf) => Line::from(vec![
                Span::styled(":", Style::new().fg(ACCENT).bold()),
                buf.as_str().into(),
                Span::styled("█", Style::new().fg(ACCENT)),
            ]),
            Mode::Normal => match &self.message {
                Some((m, err, at)) if at.elapsed() < MESSAGE_TTL => Line::styled(
                    format!(" {m}"),
                    Style::new().fg(if *err { Color::Red } else { Color::Yellow }),
                ),
                _ => Line::styled(
                    " q quit · p pause · r reset · +/- interval · : command · ? help",
                    Style::new().dim(),
                ),
            },
        };
        f.render_widget(Paragraph::new(line), area);
    }
}

fn draw_slots(f: &mut Frame, area: Rect, r: &Reading, n: &NibblerView) {
    let w = r.window.as_ref();
    let life = &r.lifetime;
    let mut lines = vec![
        kv_line(
            "accepted",
            pct(w.and_then(|s| s.spec_accept_rate)),
            pct(life.spec_accept_rate),
        ),
        kv_line(
            "prefix hit",
            pct(w.and_then(|s| s.prefix_hit_rate)),
            pct(life.prefix_hit_rate),
        ),
        Line::from(format!(
            " {} generated · {} prompt · {} finished",
            count(life.generated_tokens),
            count(life.prompt_tokens),
            count(life.finished_requests)
        )),
        Line::default(),
    ];
    for s in &n.slots {
        let style = match s.state.as_str() {
            _ if !s.is_processing => Style::new().dim(),
            "prefill" => Style::new().fg(Color::Magenta),
            _ => Style::new().fg(Color::Green),
        };
        lines.push(Line::styled(format!(" {}", format::slot_line(s)), style));
    }
    f.render_widget(
        Paragraph::new(lines).block(
            Block::bordered()
                .title(" Slots ")
                .title_bottom(Line::styled(" window │ life = since vllm-tui started ", Style::new().dim())),
        ),
        area,
    );
}

fn draw_finished(f: &mut Frame, area: Rect, r: &Reading, n: &NibblerView) {
    let now = r.unix_ms as f64 / 1000.0;
    let rows = area.height.saturating_sub(2) as usize;
    let mut lines: Vec<Line> = n
        .finished
        .iter()
        .take(rows)
        .map(|x| {
            let style = match x.finish.as_str() {
                "error" => Style::new().fg(Color::Red),
                "cancelled" => Style::new().fg(Color::Yellow),
                _ => Style::new(),
            };
            Line::styled(format!(" {}", format::finished_line(x, now)), style)
        })
        .collect();
    if lines.is_empty() {
        lines.push(Line::styled(" none yet", Style::new().dim()));
    }
    f.render_widget(
        Paragraph::new(lines).block(Block::bordered().title(format!(
            " Finished requests ({}) · prompt → written ",
            n.finished.len()
        ))),
        area,
    );
}

fn draw_agents(f: &mut Frame, area: Rect, r: &Reading, n: &NibblerView) {
    let now = r.unix_ms as f64 / 1000.0;
    let rows = area.height.saturating_sub(2) as usize;
    let lines: Vec<Line> = match &n.agents {
        None => vec![Line::styled(" /api/agents not available", Style::new().dim())],
        Some(a) if a.is_empty() => vec![Line::styled(" no agents lately", Style::new().dim())],
        Some(a) => a
            .iter()
            .take(rows)
            .map(|a| {
                let style = match a.state.as_str() {
                    "error" => Style::new().fg(Color::Red),
                    _ if a.active => Style::new().fg(Color::Green),
                    _ => Style::new().dim(),
                };
                Line::styled(format!(" {}", format::agent_line(a, now)), style)
            })
            .collect(),
    };
    f.render_widget(
        Paragraph::new(lines).block(Block::bordered().title(" Agents ")),
        area,
    );
}

/// Halves or doubles-ish through a fixed ladder of sensible intervals.
fn step_interval(current: f64, longer: bool) -> f64 {
    const STEPS: [f64; 8] = [0.25, 0.5, 1.0, 2.0, 5.0, 10.0, 30.0, 60.0];
    if longer {
        STEPS.into_iter().find(|s| *s > current + 1e-9).unwrap_or(60.0)
    } else {
        STEPS.into_iter().rev().find(|s| *s < current - 1e-9).unwrap_or(0.25)
    }
}

fn tile(f: &mut Frame, area: Rect, title: &str, value: String, sub: String) {
    let text = vec![
        Line::styled(value, Style::new().bold()),
        Line::styled(sub, Style::new().dim()),
    ];
    f.render_widget(
        Paragraph::new(text).block(Block::bordered().title(format!(" {title} "))),
        area,
    );
}

fn chart(f: &mut Frame, area: Rect, title: &str, values: impl Iterator<Item = f64>, color: Color) {
    let values: Vec<f64> = values.collect();
    let width = area.width.saturating_sub(2) as usize;
    let tail = &values[values.len().saturating_sub(width)..];
    let max = tail.iter().copied().fold(0.0, f64::max);
    let data: Vec<u64> = tail.iter().map(|v| v.max(0.0).round() as u64).collect();
    let title = format!(
        " {title}  now {}  max {} ",
        opt(tail.last().copied(), 1, ""),
        opt((!tail.is_empty()).then_some(max), 1, "")
    );
    f.render_widget(
        Sparkline::default()
            .block(Block::bordered().title(title))
            .style(Style::new().fg(color))
            .data(data),
        area,
    );
}

fn kv_line(label: &str, window: String, lifetime: String) -> Line<'static> {
    Line::from(vec![
        format!(" {label:<12}").into(),
        Span::styled(format!("{window:>8}"), Style::new().bold()),
        Span::styled(format!("   life {lifetime}"), Style::new().dim()),
    ])
}

fn bar(frac: f64, width: usize) -> String {
    let filled = (frac.clamp(0.0, 1.0) * width as f64).round() as usize;
    "█".repeat(filled) + &"░".repeat(width - filled)
}

fn draw_help(f: &mut Frame) {
    let text = crate::engine::session::HELP;
    let height = text.lines().count() as u16 + 2;
    let [area] = Layout::vertical([Constraint::Length(height)])
        .flex(Flex::Center)
        .areas(f.area());
    let [area] = Layout::horizontal([Constraint::Length(92)])
        .flex(Flex::Center)
        .areas(area);
    f.render_widget(Clear, area);
    f.render_widget(
        Paragraph::new(text)
            .wrap(Wrap { trim: false })
            .block(Block::bordered().title(" Help — any key closes ").fg(ACCENT)),
        area,
    );
}
