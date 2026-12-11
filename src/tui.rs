//! The terminal dashboard. It follows the web dashboard: the same five views, the same headline
//! and limit logic, the same colours, each limit drawn as a stage record in braille, and no
//! boxes. Every view is built as a list of styled lines for the current width, so the body
//! scrolls and narrow terminals still work.

use crate::alerts::{AlertRecord, AlertSettings};
use crate::config::{load_config, load_history_thinned};
use crate::display::format_tokens;
use crate::insight::*;
use crate::model::{
    AccountSnapshot, CostBasis, DailyUsagePoint, DrawdownReport, HistoryPoint, LedgerTotals, Provider,
};
use crate::providers::collect_and_record;
use crate::records::{RecordEntry, Records};
use crate::sources::{MatchRule, SourceStatus};
use crate::windows::{WasteSummary, WasteTotals, WindowRecord};
use std::collections::BTreeMap;
use anyhow::Result;
use chrono::{DateTime, Local};
use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use ratatui::backend::CrosstermBackend;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph};
use ratatui::{Frame, Terminal};
use std::io;
use std::path::PathBuf;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

type L = Line<'static>;

/* ------------------------------------------------------------------ palette */

/// The web dashboard's dark theme: a true black ground, warm white ink in three strengths, two
/// rules, and one accent, the level, kept for the level itself (a limit's trace and reserve, the
/// mark, the selected view). Terminals without 24-bit colour get the terminal's own colours
/// instead: its light blue for the mark and the selected view, its own ink for what is left
/// (that blue can be too dark to read as a line of dots on a black ground), and no tint or
/// hatching.
#[derive(Clone, Copy)]
struct Pal {
    ground: Color,
    ink: Color,
    ink2: Color,
    ink3: Color,
    /// Hairlines.
    rule: Color,
    /// The heavier rule: section heads, table heads, chart axes.
    rule2: Color,
    /// The accent: the mark, the selected view.
    level: Color,
    /// What is left of a limit, on its chart and its meter, while it is fine.
    left: Color,
    warn: Color,
    crit: Color,
    /// What has been drawn down on a limit chart, hatched in dots this faint; None where the
    /// terminal has no colour quiet enough.
    hatch: Option<Color>,
}

impl Pal {
    fn detect() -> Self {
        let truecolor = std::env::var("COLORTERM")
            .map(|v| {
                let v = v.to_ascii_lowercase();
                v.contains("truecolor") || v.contains("24bit")
            })
            .unwrap_or(false);
        if truecolor {
            Pal::truecolor()
        } else {
            Pal::plain()
        }
    }
    fn truecolor() -> Self {
        let ground = Color::Rgb(5, 6, 8);
        let ink = Color::Rgb(243, 242, 237);
        let level = Color::Rgb(59, 147, 255);
        Pal {
            ground,
            ink,
            ink2: Color::Rgb(184, 187, 195),
            ink3: Color::Rgb(131, 138, 153),
            rule: Color::Rgb(27, 31, 40),
            rule2: Color::Rgb(48, 55, 70),
            level,
            left: level,
            warn: Color::Rgb(255, 176, 32),
            crit: Color::Rgb(255, 93, 93),
            hatch: Some(mix(ink, ground, HATCH)),
        }
    }
    fn plain() -> Self {
        Pal {
            ground: Color::Reset,
            ink: Color::Reset,
            ink2: Color::Reset,
            ink3: Color::DarkGray,
            rule: Color::DarkGray,
            rule2: Color::DarkGray,
            level: Color::LightBlue,
            left: Color::Reset,
            warn: Color::Yellow,
            crit: Color::Red,
            hatch: None,
        }
    }
    fn fg(&self, c: Color) -> Style {
        Style::default().fg(c)
    }
    fn bold(&self, c: Color) -> Style {
        Style::default().fg(c).add_modifier(Modifier::BOLD)
    }
    /// A figure's colour: ink while a limit is fine, amber when low, red when spent.
    fn tone(&self, s: Status) -> Color {
        match s {
            Status::Ok => self.ink,
            Status::Warn => self.warn,
            Status::Crit | Status::Spent => self.crit,
        }
    }
    /// A limit's trace and meter: the level while it is fine, amber when low or on course to run
    /// out, red when spent.
    fn trace(&self, s: Status) -> Color {
        match s {
            Status::Ok => self.left,
            _ => self.tone(s),
        }
    }
    /// `c` faded towards the ground, `t` of the way from the ground to it; None without 24-bit
    /// colour, where nothing can be faded.
    fn faded(&self, c: Color, t: f64) -> Option<Color> {
        matches!((c, self.ground), (Color::Rgb(..), Color::Rgb(..))).then(|| mix(c, self.ground, t))
    }
}

/// How strong the reserve's tint is against the ground: the web's 0.17.
const TINT: f64 = 0.17;
/// How strong the drawn-down hatching is against the ground.
const HATCH: f64 = 0.2;

/// `a` over `b` at opacity `t`, for 24-bit colours; `a` itself otherwise.
fn mix(a: Color, b: Color, t: f64) -> Color {
    match (a, b) {
        (Color::Rgb(ar, ag, ab), Color::Rgb(br, bg, bb)) => {
            let m = |x: u8, y: u8| (y as f64 + (x as f64 - y as f64) * t).round().clamp(0.0, 255.0) as u8;
            Color::Rgb(m(ar, br), m(ag, bg), m(ab, bb))
        }
        _ => a,
    }
}

/* -------------------------------------------------------------------- state */

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum View {
    Overview,
    Limits,
    Budget,
    Usage,
    Accounts,
}

const VIEWS: [View; 5] = [
    View::Overview,
    View::Limits,
    View::Budget,
    View::Usage,
    View::Accounts,
];

impl View {
    fn title(self) -> &'static str {
        match self {
            View::Overview => "Overview",
            View::Limits => "Limits",
            View::Budget => "Budget",
            View::Usage => "Usage",
            View::Accounts => "Accounts",
        }
    }
    fn index(self) -> usize {
        VIEWS.iter().position(|v| *v == self).unwrap_or(0)
    }
    fn step(self, by: isize) -> Self {
        let n = VIEWS.len() as isize;
        VIEWS[((self.index() as isize + by).rem_euclid(n)) as usize]
    }
}

struct App {
    report: Option<DrawdownReport>,
    /// History readings with their timestamps already parsed to milliseconds.
    history: Vec<(i64, HistoryPoint)>,
    /// The `alerts` section of the config, as read with the last reading.
    alert_settings: AlertSettings,
    /// What providers and servers said about the accounts, read with the last reading.
    said: Said,
    view: View,
    filter: Option<Provider>,
    scroll: usize,
    show_help: bool,
    refreshing: bool,
    last_refresh: Instant,
    updated: Option<DateTime<Local>>,
    interval_secs: u64,
    tick: usize,
    pal: Pal,
}

struct TerminalGuard;

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let _ = execute!(io::stdout(), LeaveAlternateScreen);
    }
}

/// One reading, with what the dashboard keeps beside it.
struct Refresh {
    report: DrawdownReport,
    history: Vec<(i64, HistoryPoint)>,
    alert_settings: AlertSettings,
    said: Said,
}

pub async fn run_tui(custom_cfg: Option<PathBuf>, interval_secs: u64) -> Result<()> {
    // Fail before taking over the screen if the config cannot be read.
    load_config(custom_cfg.as_deref())?;

    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen)?;
    let _guard = TerminalGuard;

    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;
    terminal.clear()?;

    let mut app = App {
        report: None,
        history: Vec::new(),
        alert_settings: AlertSettings::default(),
        said: Said::default(),
        view: View::Overview,
        filter: None,
        scroll: 0,
        show_help: false,
        refreshing: false,
        last_refresh: Instant::now(),
        updated: None,
        interval_secs: interval_secs.max(10),
        tick: 0,
        pal: Pal::detect(),
    };

    let (tx, mut rx) = mpsc::channel::<Refresh>(4);
    // The first reading takes a few seconds, so the screen comes up first and fills in.
    spawn_refresh(custom_cfg.clone(), tx.clone(), &mut app);

    loop {
        while let Ok(r) = rx.try_recv() {
            app.report = Some(r.report);
            app.history = r.history;
            app.alert_settings = r.alert_settings;
            app.said = r.said;
            app.refreshing = false;
            app.last_refresh = Instant::now();
            app.updated = Some(Local::now());
        }
        if !app.refreshing && app.last_refresh.elapsed().as_secs() >= app.interval_secs {
            spawn_refresh(custom_cfg.clone(), tx.clone(), &mut app);
        }

        app.tick = app.tick.wrapping_add(1);
        terminal.draw(|f| draw(f, &mut app))?;

        if !event::poll(Duration::from_millis(200))? {
            continue;
        }
        let Event::Key(key) = event::read()? else {
            continue;
        };
        if key.kind != KeyEventKind::Press {
            continue;
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            break;
        }
        if app.show_help {
            app.show_help = false;
            continue;
        }
        let page = terminal.size().map(|s| s.height as usize).unwrap_or(24).saturating_sub(6).max(1);
        match key.code {
            KeyCode::Char('q') | KeyCode::Esc => break,
            KeyCode::Char('?') => app.show_help = true,
            KeyCode::Tab | KeyCode::Right | KeyCode::Char('l') => {
                let next = app.view.step(1);
                set_view(&mut app, next);
            }
            KeyCode::BackTab | KeyCode::Left | KeyCode::Char('h') => {
                let prev = app.view.step(-1);
                set_view(&mut app, prev);
            }
            KeyCode::Char(c @ '1'..='5') => set_view(&mut app, VIEWS[c as usize - '1' as usize]),
            KeyCode::Char('f') => {
                app.filter = match app.filter {
                    None => Some(Provider::Claude),
                    Some(Provider::Claude) => Some(Provider::Codex),
                    Some(Provider::Codex) => Some(Provider::Agy),
                    Some(Provider::Agy) => Some(Provider::Grok),
                    Some(Provider::Grok) => Some(Provider::Api),
                    Some(Provider::Api) => Some(Provider::Local),
                    Some(Provider::Local) => None,
                };
                app.scroll = 0;
            }
            KeyCode::Char('r') => {
                if !app.refreshing {
                    spawn_refresh(custom_cfg.clone(), tx.clone(), &mut app);
                }
            }
            KeyCode::Down | KeyCode::Char('j') => app.scroll = app.scroll.saturating_add(1),
            KeyCode::Up | KeyCode::Char('k') => app.scroll = app.scroll.saturating_sub(1),
            KeyCode::PageDown | KeyCode::Char(' ') => app.scroll = app.scroll.saturating_add(page),
            KeyCode::PageUp => app.scroll = app.scroll.saturating_sub(page),
            KeyCode::Home | KeyCode::Char('g') => app.scroll = 0,
            KeyCode::End | KeyCode::Char('G') => app.scroll = usize::MAX / 2,
            _ => {}
        }
    }

    Ok(())
}

fn set_view(app: &mut App, view: View) {
    if app.view != view {
        app.view = view;
        app.scroll = 0;
    }
}

fn spawn_refresh(custom_cfg: Option<PathBuf>, tx: mpsc::Sender<Refresh>, app: &mut App) {
    app.refreshing = true;
    tokio::spawn(async move {
        if let Ok((cfg, cfg_path, _)) = load_config(custom_cfg.as_deref()) {
            let report = collect_and_record(&cfg.accounts, &cfg_path).await;
            let history = load_history_thinned(32)
                .into_iter()
                .filter_map(|h| parse_ms(&h.ts).map(|t| (t, h)))
                .collect();
            let said = said_of(&report);
            let _ = tx.send(Refresh { report, history, alert_settings: cfg.alerts, said }).await;
        }
    });
}

fn width(s: &str) -> usize {
    s.chars().count()
}

fn clip(t: &str, w: usize) -> String {
    if width(t) <= w {
        t.to_string()
    } else if w == 0 {
        String::new()
    } else {
        t.chars().take(w - 1).collect::<String>() + "…"
    }
}

fn wrap(text: &str, w: usize) -> Vec<String> {
    let w = w.max(8);
    let mut lines = Vec::new();
    let mut cur = String::new();
    for word in text.split_whitespace() {
        if !cur.is_empty() && width(&cur) + 1 + width(word) > w {
            lines.push(std::mem::take(&mut cur));
        }
        if !cur.is_empty() {
            cur.push(' ');
        }
        cur.push_str(word);
    }
    if !cur.is_empty() {
        lines.push(cur);
    }
    lines
}

fn sp(text: impl Into<String>, style: Style) -> Span<'static> {
    Span::styled(text.into(), style)
}

/// One line built left to right, tracking its width so columns line up.
#[derive(Default, Clone)]
struct RowB {
    spans: Vec<Span<'static>>,
    w: usize,
}

impl RowB {
    fn new() -> Self {
        Self::default()
    }
    fn put(mut self, text: impl Into<String>, style: Style) -> Self {
        let t = text.into();
        self.w += width(&t);
        self.spans.push(Span::styled(t, style));
        self
    }
    /// Pads with spaces up to column `col`.
    fn to(mut self, col: usize) -> Self {
        if self.w < col {
            self.spans.push(Span::raw(" ".repeat(col - self.w)));
            self.w = col;
        }
        self
    }
    fn gap(self, n: usize) -> Self {
        let col = self.w + n;
        self.to(col)
    }
    /// Left-aligned text in a column `w` wide.
    fn cell(self, text: &str, w: usize, style: Style) -> Self {
        let col = self.w + w;
        self.put(clip(text, w), style).to(col)
    }
    /// Right-aligned text in a column `w` wide.
    fn cell_r(self, text: &str, w: usize, style: Style) -> Self {
        let t = clip(text, w);
        let col = self.w + w - width(&t);
        self.to(col).put(t, style)
    }
    fn extend(mut self, spans: Vec<Span<'static>>) -> Self {
        for s in spans {
            self.w += width(&s.content);
            self.spans.push(s);
        }
        self
    }
    fn line(self) -> L {
        Line::from(self.spans)
    }
}

/// Sets blocks of lines side by side, each in a column `cw` wide.
fn beside(blocks: Vec<Vec<RowB>>, cw: usize, gap: usize) -> Vec<L> {
    let rows = blocks.iter().map(Vec::len).max().unwrap_or(0);
    (0..rows)
        .map(|i| {
            let mut row = RowB::new();
            for (j, block) in blocks.iter().enumerate() {
                row = row.to(j * (cw + gap));
                if let Some(r) = block.get(i) {
                    row = row.extend(r.spans.clone());
                }
            }
            row.line()
        })
        .collect()
}

fn blank() -> L {
    Line::from("")
}

/// A heavy rule, a title, and a caption beside it: the web dashboard's section head.
fn section(title: &str, caption: &str, w: usize, pal: &Pal) -> Vec<L> {
    let mut out = vec![Line::from(sp("━".repeat(w), pal.fg(pal.rule2)))];
    let room = w.saturating_sub(width(title) + 3);
    let mut row = RowB::new().put(title.to_string(), pal.bold(pal.ink));
    if !caption.is_empty() && room >= 24 {
        row = row.gap(3).put(clip(caption, room), pal.fg(pal.ink3));
    }
    out.push(row.line());
    out.push(blank());
    out
}

/// The rule under a table's or a group's head.
fn hairline(w: usize, pal: &Pal) -> L {
    Line::from(sp("─".repeat(w), pal.fg(pal.rule2)))
}

/// A horizontal meter: the lit part is what is left.
fn meter(frac: f64, w: usize, lit: Color, pal: &Pal) -> Vec<Span<'static>> {
    let frac = frac.clamp(0.0, 1.0);
    let n = if frac <= 0.005 { 0 } else { ((frac * w as f64).round() as usize).clamp(1, w) };
    vec![
        sp("━".repeat(n), Style::default().fg(lit)),
        sp("━".repeat(w - n), pal.fg(pal.rule)),
    ]
}

/* ------------------------------------------------------------------- charts */

/// Braille dots by row and column within a cell: two columns of four.
const BITS: [[u8; 2]; 4] = [[0x01, 0x08], [0x02, 0x10], [0x04, 0x20], [0x40, 0x80]];

/// What a dot on a limit chart belongs to, by which shows when two share a cell: a cell has one
/// colour, so it shows only its topmost layer.
const HATCHED: u8 = 1;
const AHEAD: u8 = 2;
const ESTIMATED: u8 = 3;
const RECORDED: u8 = 4;

/// The water-level symbol: drawdown's mark, and now on every limit chart.
const MARK: char = '▼';
/// The datum (full) and the floor (empty), drawn against the braille between them, so a trace at
/// 100% runs just under the one and a trace at 0% just over the other.
const DATUM: char = '▁';
const FLOOR: char = '▔';

/// Lines are drawn dot by dot along their length: whole where drawdown has readings, dashed for
/// the stretch before it was recording, dotted ahead of now.
fn solid(_: usize) -> bool {
    true
}
fn dashed(i: usize) -> bool {
    i % 6 < 4
}
fn dotted(i: usize) -> bool {
    i % 3 == 0
}

/// What has been drawn down is hatched with a dot on every fourth 45° diagonal, rising to the
/// right as a section is hatched on a drawing.
const HATCH_EVERY: usize = 4;

fn hatch_dot(px: usize, py: usize) -> bool {
    (px + py) % HATCH_EVERY == 0
}

/// `n` cells of a line in one of the chart's patterns, or of the hatching, for the legend.
fn chart_sample(n: usize, line: Option<fn(usize) -> bool>) -> String {
    (0..n)
        .map(|c| {
            let mut bits = 0u8;
            for (dy, row) in BITS.iter().enumerate() {
                for (dx, bit) in row.iter().enumerate() {
                    let px = c * 2 + dx;
                    let on = match line {
                        Some(on) => dy == 1 && on(px),
                        None => hatch_dot(px, dy),
                    };
                    if on {
                        bits |= bit;
                    }
                }
            }
            char::from_u32(0x2800 + bits as u32).unwrap_or(' ')
        })
        .collect()
}

/// One limit's window as a stage record, `w` cells wide: the datum along the top, `h` rows of
/// braille, and the floor along the bottom. Time runs from the window's start to its reset and the
/// trace is what was left: solid where drawdown has readings, dashed for the stretch before it was
/// recording (a straight line from full), dotted ahead of now, carrying the pace so far forward.
/// Up to now, the reserve under the trace is a flat tint of its colour, and what has been drawn
/// down above it is hatched in faint dots. Now is the water-level symbol, its tip on the trace.
fn burn_chart(x: &Limit, app: &App, w: usize, h: usize, now: i64) -> Vec<Vec<Span<'static>>> {
    let pal = &app.pal;
    let (dw, dh) = (w * 2, h * 4);
    let mut grid = vec![0u8; dw * dh];
    let mut plot = |x0: f64, y0: f64, x1: f64, y1: f64, layer: u8, on: fn(usize) -> bool| {
        let steps = (x1 - x0).abs().max((y1 - y0).abs()).ceil().max(1.0) as usize;
        for i in (0..=steps).filter(|i| on(*i)) {
            let t = i as f64 / steps as f64;
            let (px, py) = ((x0 + (x1 - x0) * t).round(), (y0 + (y1 - y0) * t).round());
            if px >= 0.0 && py >= 0.0 && (px as usize) < dw && (py as usize) < dh {
                let cell = &mut grid[py as usize * dw + px as usize];
                *cell = (*cell).max(layer);
            }
        }
    };
    let ymax = (dh - 1) as f64;
    let xmax = (dw - 1) as f64;
    let y_of = |v: f64| (100.0 - v.clamp(0.0, 100.0)) / 100.0 * ymax;
    let rem = x.b.remaining_percent.clamp(0.0, 100.0);
    // The level at each column of dots, from the window's start up to now.
    let mut level: Vec<Option<f64>> = vec![None; dw];
    // Where the water-level symbol goes: its column, and its row counted from the datum's.
    let mut mark: Option<(usize, usize)> = None;

    match x.pace {
        // No window running: the level as it stands, across the whole chart.
        None => {
            plot(0.0, y_of(rem), xmax, y_of(rem), ESTIMATED, dashed);
            level.fill(Some(rem));
        }
        Some(p) => {
            let start = p.reset - p.len;
            let x_of = |t: i64| ((t - start) as f64 / p.len as f64).clamp(0.0, 1.0) * xmax;
            let mut pts: Vec<(i64, f64)> = app
                .history
                .iter()
                .filter(|(t, _)| *t >= start && *t <= now)
                .filter_map(|(t, h)| h.bucket_remaining.get(&x.key).map(|v| (*t, v.clamp(0.0, 100.0))))
                .collect();
            pts.push((now, rem));
            let first = pts[0];
            let xn = x_of(now);

            if x_of(first.0) > 0.5 {
                plot(0.0, 0.0, x_of(first.0), y_of(first.1), ESTIMATED, dashed);
            }
            for pair in pts.windows(2) {
                let (a, b) = (pair[0], pair[1]);
                plot(x_of(a.0), y_of(a.1), x_of(b.0), y_of(a.1), RECORDED, solid);
                plot(x_of(b.0), y_of(a.1), x_of(b.0), y_of(b.1), RECORDED, solid);
            }
            if rem > 0.5 && xn < xmax - 2.0 {
                let rate = match p.kind {
                    PaceKind::Short { .. } | PaceKind::Ok { .. } => {
                        x.b.used_percent / (p.elapsed * p.len as f64)
                    }
                    _ => 0.0,
                };
                let end = (rem - rate * (p.reset - now) as f64).clamp(0.0, 100.0);
                if end > 0.0 || rate == 0.0 {
                    plot(xn, y_of(rem), xmax, y_of(end), AHEAD, dotted);
                } else {
                    plot(xn, y_of(rem), x_of(now + (rem / rate) as i64), ymax, AHEAD, dotted);
                }
            }
            for (px, slot) in level.iter_mut().enumerate().take(xn as usize + 1) {
                let t = start + (px as f64 / xmax * p.len as f64) as i64;
                *slot = Some(if t < first.0 && first.0 > start {
                    100.0 + (first.1 - 100.0) * (t - start) as f64 / (first.0 - start) as f64
                } else {
                    pts.iter().take_while(|pt| pt.0 <= t).last().map_or(first.1, |pt| pt.1)
                });
            }
            // The symbol's tip rests on the trace: in the trace's own cell when the trace lies in
            // its lower half, otherwise in the cell above, which may be the datum's.
            let y = y_of(rem).round() as usize;
            let row = (y / 4).min(h - 1);
            mark = Some(((xn as usize / 2).min(w - 1), if y % 4 >= 2 { row + 1 } else { row }));
        }
    }

    // Drawn down: above the trace, from the window's start up to now.
    if pal.hatch.is_some() {
        for (px, v) in level.iter().enumerate() {
            let Some(v) = v else { continue };
            for py in (0..y_of(*v).round() as usize).filter(|py| hatch_dot(px, *py)) {
                let cell = &mut grid[py * dw + px];
                *cell = (*cell).max(HATCHED);
            }
        }
    }
    // The reserve: in each column up to now, the rows from the trace's own down, so the tint meets
    // the hatching with nothing between; none where the trace lies on the floor.
    let reserve_from: Vec<Option<usize>> = (0..w)
        .map(|cx| {
            let y = level[cx * 2..cx * 2 + 2].iter().flatten().map(|v| y_of(*v).round() as usize).min()?;
            Some(if y + 1 >= dh { h } else { y / 4 })
        })
        .collect();

    let trace = pal.trace(x.status);
    let tint = pal.faded(trace, TINT);
    let colour = |layer: u8| match layer {
        RECORDED | ESTIMATED => trace,
        AHEAD => pal.faded(trace, 0.8).unwrap_or(trace),
        _ => pal.hatch.unwrap_or(pal.rule2),
    };
    // Each row as runs of one style.
    let runs = |cells: Vec<(char, Style)>| -> Vec<Span<'static>> {
        let mut spans: Vec<Span<'static>> = Vec::new();
        let mut run = String::new();
        let mut run_style = Style::default();
        for (ch, style) in cells {
            if style != run_style && !run.is_empty() {
                spans.push(sp(std::mem::take(&mut run), run_style));
            }
            run_style = style;
            run.push(ch);
        }
        if !run.is_empty() {
            spans.push(sp(run, run_style));
        }
        spans
    };
    let edge = |row: usize, ch: char| {
        runs((0..w)
            .map(|cx| if mark == Some((cx, row)) { (MARK, pal.fg(trace)) } else { (ch, pal.fg(pal.rule2)) })
            .collect())
    };

    let mut out = vec![edge(0, DATUM)];
    for cy in 0..h {
        let cells = (0..w)
            .map(|cx| {
                if mark == Some((cx, cy + 1)) {
                    return (MARK, pal.fg(trace));
                }
                let tinted = tint.is_some() && reserve_from[cx].is_some_and(|from| cy >= from);
                let mut top = 0u8;
                for (dy, row) in BITS.iter().enumerate() {
                    for dx in 0..row.len() {
                        top = top.max(grid[(cy * 4 + dy) * dw + cx * 2 + dx]);
                    }
                }
                // The hatching stops where the reserve begins.
                if tinted && top == HATCHED {
                    top = 0;
                }
                let mut bits = 0u8;
                for (dy, row) in BITS.iter().enumerate() {
                    for (dx, bit) in row.iter().enumerate() {
                        if top > 0 && grid[(cy * 4 + dy) * dw + cx * 2 + dx] == top {
                            bits |= bit;
                        }
                    }
                }
                let mut style = pal.fg(if top == 0 { pal.ink } else { colour(top) });
                if let (true, Some(t)) = (tinted, tint) {
                    style = style.bg(t);
                }
                (char::from_u32(0x2800 + bits as u32).filter(|_| top > 0).unwrap_or(' '), style)
            })
            .collect();
        out.push(runs(cells));
    }
    out.push(edge(h + 1, FLOOR));
    out
}

/// The labels under a burndown: window start, now, and reset.
fn burn_axis(x: &Limit, w: usize) -> String {
    let Some(p) = x.pace else {
        return "No window running".into();
    };
    let mut cells: Vec<char> = vec![' '; w];
    let mut place = |text: &str, at: usize| {
        for (i, c) in text.chars().enumerate() {
            if at + i < w {
                cells[at + i] = c;
            }
        }
    };
    let start = tick_time(p.reset - p.len, p.len);
    let end = format!("Resets {}", tick_time(p.reset, p.len));
    place(&start, 0);
    place(&end, w.saturating_sub(width(&end)));
    let at = (p.elapsed * w as f64) as usize;
    let lo = width(&start) + 2;
    let hi = w.saturating_sub(width(&end) + 5);
    if at >= lo && at <= hi {
        place("Now", at.saturating_sub(1));
    }
    cells.into_iter().collect()
}

/// The gutter left of a column chart, where the tallest column is labelled.
const GUTTER: usize = 8;

/// How wide each column and the space after it can be for `n` columns in `room` cells, at most
/// three wide: the day chart's rule.
fn column_fit(n: usize, room: usize) -> (usize, usize) {
    if room >= n * 4 {
        (3, 1)
    } else if room >= n * 3 {
        (2, 1)
    } else if room >= n * 2 {
        (1, 1)
    } else {
        (1, 0)
    }
}

/// Token counts as columns of eighth blocks, `h` rows tall, after a gutter that labels the
/// tallest, and the axis under them. The drawing the day and month charts share.
fn columns(values: &[u64], bar: usize, gap: usize, h: usize, pal: &Pal) -> Vec<L> {
    const STEPS: [char; 9] = [' ', '▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
    let max = values.iter().copied().max().unwrap_or(0).max(1);
    let mut out = Vec::new();
    for r in 0..h {
        let k = h - 1 - r;
        let label = if r == 0 { tokens_in(max, GUTTER - 2) } else { String::new() };
        let mut row = RowB::new().cell_r(&label, GUTTER - 2, pal.fg(pal.ink3)).gap(2);
        let mut cells = String::new();
        for &v in values {
            let level = (v as f64 / max as f64 * (h * 8) as f64).round() as usize;
            let level = if v > 0 { level.max(1) } else { 0 };
            let fill = level.saturating_sub(k * 8).min(8);
            for _ in 0..bar {
                cells.push(STEPS[fill]);
            }
            for _ in 0..gap {
                cells.push(' ');
            }
        }
        row = row.put(cells, pal.fg(pal.ink2));
        out.push(row.line());
    }
    let span = values.len() * (bar + gap);
    out.push(RowB::new().gap(GUTTER).put("─".repeat(span), pal.fg(pal.rule2)).line());
    out
}

/// A token count in at most `w` characters, with fewer decimals when it needs them: "830.60M",
/// "830.6M", "831M".
fn tokens_in(n: u64, w: usize) -> String {
    let full = format_tokens(n);
    if width(&full) <= w || n < 1_000 {
        return full;
    }
    let (v, unit) = match n {
        1_000_000_000.. => (n as f64 / 1e9, "B"),
        1_000_000.. => (n as f64 / 1e6, "M"),
        _ => (n as f64 / 1e3, "K"),
    };
    (0..2)
        .rev()
        .map(|d| format!("{v:.d$}{unit}"))
        .find(|s| width(s) <= w)
        .unwrap_or(full)
}

/// Tokens per day as columns.
fn day_chart(days: &[DailyUsagePoint], w: usize, h: usize, pal: &Pal) -> Vec<L> {
    let gutter = GUTTER;
    let room = w.saturating_sub(gutter);
    if days.is_empty() || room < days.len() {
        return vec![Line::from(sp("No usage recorded yet.", pal.fg(pal.ink3)))];
    }
    // Thirty days of nothing is one line, not an empty chart.
    if days.iter().all(|d| d.total_tokens == 0) {
        return vec![Line::from(sp("No usage recorded in the last 30 days.", pal.fg(pal.ink3)))];
    }
    let (bar, gap) = column_fit(days.len(), room);
    let values: Vec<u64> = days.iter().map(|d| d.total_tokens).collect();
    let mut out = columns(&values, bar, gap, h, pal);
    let span = days.len() * (bar + gap);
    let short = |d: &str| {
        chrono::NaiveDate::parse_from_str(d, "%Y-%m-%d")
            .map(|n| n.format("%b %-d").to_string())
            .unwrap_or_else(|_| d.to_string())
    };
    let (first, last) = (short(&days[0].date), short(&days[days.len() - 1].date));
    out.push(
        RowB::new()
            .gap(gutter)
            .put(first, pal.fg(pal.ink3))
            .to(gutter + span.saturating_sub(width(&last)))
            .put(last, pal.fg(pal.ink3))
            .line(),
    );
    out
}

/// Styled parts wrapped to `w` as one paragraph: each part keeps its style on whichever line it
/// falls, and text with no space between two parts is never broken there.
fn wrap_spans(parts: &[(String, Style)], w: usize) -> Vec<L> {
    // Units are what lies between spaces: (a space before it, its pieces by style).
    let mut units: Vec<(bool, Vec<(String, Style)>)> = Vec::new();
    let mut gap = false;
    for (text, style) in parts {
        for ch in text.chars() {
            if ch == ' ' {
                gap = true;
                continue;
            }
            if gap || units.is_empty() {
                units.push((gap && !units.is_empty(), Vec::new()));
                gap = false;
            }
            let pieces = &mut units.last_mut().expect("a unit was just pushed").1;
            if pieces.last().map(|p| p.1) != Some(*style) {
                pieces.push((String::new(), *style));
            }
            pieces.last_mut().expect("a piece was just pushed").0.push(ch);
        }
    }
    let mut out = Vec::new();
    let mut row = RowB::new();
    for (space, pieces) in units {
        let uw: usize = pieces.iter().map(|p| width(&p.0)).sum();
        if row.w > 0 && row.w + 1 + uw > w {
            out.push(std::mem::take(&mut row).line());
        } else if row.w > 0 && space {
            row = row.put(" ", pieces[0].1);
        }
        for (t, st) in pieces {
            row = row.put(t, st);
        }
    }
    if row.w > 0 {
        out.push(row.line());
    }
    out
}

/// A path with the home folder written as `~`.
fn tilde(path: &str) -> String {
    let home = std::env::var("HOME").unwrap_or_default();
    match path.strip_prefix(&home) {
        Some(rest) if !home.is_empty() && (rest.is_empty() || rest.starts_with('/')) => format!("~{rest}"),
        _ => path.to_string(),
    }
}

/// "1st", "2nd", "11th", "103rd" for any count.
fn nth(n: u64) -> String {
    let suffix = match (n % 10, n % 100) {
        (_, 11..=13) => "th",
        (1, _) => "st",
        (2, _) => "nd",
        (3, _) => "rd",
        _ => "th",
    };
    format!("{n}{suffix}")
}

/* ------------------------------------- what api dollars rest on, and what providers said */

/// Dollars as the dashboard writes them, but never "$0" for a few tenths of a cent.
fn cents(v: f64) -> String {
    if v > 0.0 && v < 0.005 {
        "under $0.01".into()
    } else {
        usd(v)
    }
}

/// What an `api` dollar figure rests on, turn by turn: "$41.20 charged, $3.10 at list price, 12
/// turns with no price". Empty when no turn is behind it.
fn basis_text(b: &CostBasis) -> String {
    let mut parts = Vec::new();
    if b.logged_turns > 0 {
        parts.push(format!("{} charged", cents(b.logged_usd)));
    }
    if b.configured_turns > 0 {
        parts.push(format!("{} at the account's own price", cents(b.configured_usd)));
    }
    if b.list_turns > 0 {
        parts.push(format!("{} at list price", cents(b.list_usd)));
    }
    if b.unpriced_turns > 0 {
        parts.push(plural(b.unpriced_turns as usize, "turn with no price", "turns with no price"));
    }
    parts.join(", ")
}

/// The `api` accounts' basis over one span of their usage, added up; None when they have none.
fn api_basis(report: &DrawdownReport, span: fn(&crate::model::UsageSummary) -> &crate::model::TokenMetrics) -> Option<CostBasis> {
    let mut out = None;
    for s in report.accounts.iter().filter(|s| s.account.provider == Provider::Api) {
        CostBasis::merge(&mut out, &span(&s.usage).cost);
    }
    out.filter(|b| b.logged_turns + b.configured_turns + b.list_turns + b.unpriced_turns > 0)
}

/// The account that carries the raw log sources' turns that no account claims.
fn is_unassigned(snap: &AccountSnapshot) -> bool {
    snap.account.id == crate::sources::UNASSIGNED_ID
}

/// What a provider or a server said about an `api` or `local` account at the last reading: the
/// report's `accounts[].reported` (docs/connectors.md). Every field but `source` and
/// `fetched_at` may be absent, and when `error` is there every figure is absent.
#[derive(Debug, Clone, Default, PartialEq, serde::Deserialize)]
#[serde(default)]
struct Reported {
    /// "openrouter", "fireworks", "venice" or "metrics"
    source: String,
    fetched_at: String,
    error: Option<String>,
    balance_usd: Option<f64>,
    spend_usd: Option<f64>,
    /// "month", "lifetime" or "since"
    spend_period: Option<String>,
    spend_since: Option<String>,
    logs_usd: Option<f64>,
    unattributed_usd: Option<f64>,
    served_tokens: Option<u64>,
    served_since: Option<String>,
    logs_tokens: Option<u64>,
    unattributed_tokens: Option<u64>,
}

/// Every account's `reported`, by account id, and the month's usage charges by the providers' own
/// figures (`totals.projection.usage_charges_reported_usd`).
#[derive(Debug, Clone, Default, PartialEq)]
struct Said {
    accounts: BTreeMap<String, Reported>,
    charges_usd: Option<f64>,
}

/// Reads what the providers said from the report's JSON, so the dashboard shows it as soon as the
/// report carries it, whatever the Rust types are called. This is the one place to change to read
/// the typed fields instead (`snap.reported` and `projection.usage_charges_reported_usd`).
fn said_of(report: &DrawdownReport) -> Said {
    let accounts = report
        .accounts
        .iter()
        .filter_map(|s| Some((s.account.id.clone(), reported_in(&serde_json::to_value(s).ok()?)?)))
        .collect();
    let charges_usd = serde_json::to_value(&report.totals.projection)
        .ok()
        .and_then(|p| p.get("usage_charges_reported_usd")?.as_f64());
    Said { accounts, charges_usd }
}

/// An account's `reported`, from its snapshot as JSON.
fn reported_in(snap: &serde_json::Value) -> Option<Reported> {
    serde_json::from_value(snap.get("reported")?.clone()).ok()
}

/// "OpenRouter", or "the server" for a metrics URL.
fn reporter_name(source: &str) -> String {
    match source {
        "openrouter" => "OpenRouter".into(),
        "fireworks" => "Fireworks".into(),
        "venice" => "Venice".into(),
        "metrics" => "the server".into(),
        other => other.to_string(),
    }
}

/// What a provider or server said, as the Accounts view's label-and-value lines: the balance, the
/// provider's spend beside what the logs account for, the tokens a server served beside the
/// logs, or, when it could not be asked, why.
fn reported_lines(r: &Reported, now: i64) -> Vec<(&'static str, String)> {
    let who = reporter_name(&r.source);
    let metrics = r.source == "metrics";
    if let Some(e) = &r.error {
        return vec![(if metrics { "Server" } else { "Provider" }, e.clone())];
    }
    let at = parse_ms(&r.fetched_at).map(|t| format!(", at {}", short_time(t, now))).unwrap_or_default();
    let mut out = Vec::new();
    if let Some(b) = r.balance_usd {
        out.push(("Balance", format!("{} left with {who}{at}.", cents(b))));
    }
    // What the logs account for, and what is left over: (logs, the rest, and none left over).
    let against = |logs: String, rest: Option<(String, bool)>| match rest {
        Some((_, true)) => format!(" The logs account for all of it, {logs}."),
        Some((rest, false)) => format!(" The logs account for {logs}; {rest} not in them."),
        None => format!(" The logs account for {logs}."),
    };
    if let Some(s) = r.spend_usd {
        let since = r.spend_since.as_deref().and_then(|d| chrono::NaiveDate::parse_from_str(d, "%Y-%m-%d").ok());
        let period = match (r.spend_period.as_deref(), since) {
            (Some("month"), _) => " this month".to_string(),
            (Some("lifetime"), _) => " since the account began".to_string(),
            (_, Some(d)) => format!(" since {}", d.format("%-d %b")),
            _ => String::new(),
        };
        let mut text = format!("{}{period} by {who}'s count.", cents(s));
        if let Some(l) = r.logs_usd {
            let rest = r.unattributed_usd.map(|u| (format!("{} is", cents(u)), u < 0.005));
            text.push_str(&against(cents(l), rest));
        }
        out.push(("Spent", text));
    }
    if let Some(n) = r.served_tokens {
        let since = r.served_since.as_deref().and_then(parse_ms).map(|t| format!(" since {}", short_time(t, now))).unwrap_or_default();
        let mut text = format!("{} tokens{since} by {who}'s count.", format_tokens(n));
        if let Some(l) = r.logs_tokens {
            let rest = r.unattributed_tokens.map(|u| (format!("{} are", format_tokens(u)), u == 0));
            text.push_str(&against(format_tokens(l), rest));
        }
        out.push(("Served", text));
    }
    out
}

/* ------------------------------------------------------------------ records */

/// Rows a record list shows before it says how many more there are.
const RECORDS_TOP: usize = 12;

fn record_title(e: &RecordEntry) -> String {
    let class = match e.class.as_deref() {
        None => return e.title.clone(),
        Some("to-20") => "up to $20",
        Some("to-100") => "up to $100",
        Some("to-200") => "up to $200",
        Some(_) => "over $200",
    };
    format!("{} {class}", e.title)
}

/// When the record was set, as `drawdown records` writes it: a month still running ends ", so far".
fn record_period(e: &RecordEntry, today: &str) -> String {
    let t = crate::records::period_text(&e.start, &e.end);
    let running = chrono::NaiveDate::parse_from_str(today, "%Y-%m-%d")
        .ok()
        .and_then(|d| d.succ_opt())
        .is_some_and(|next| chrono::Datelike::day(&next) != 1);
    if (e.event == "output_month" || e.event == "return_month") && e.end == today && running {
        format!("{t}, so far")
    } else {
        t
    }
}

fn record_providers(ids: &[String]) -> String {
    ids.iter()
        .map(|p| Provider::from_str_loose(p).map(provider_name).unwrap_or(p.as_str()).to_string())
        .collect::<Vec<_>>()
        .join(", ")
}

/// How today stands against a record, where the record says: today's place among all days, or
/// the streak still running.
fn record_now(e: &RecordEntry) -> Option<String> {
    use crate::records::value_text;
    if let Some(t) = &e.today {
        let rank = t.rank.filter(|_| t.turns > 0)?;
        return Some(if rank == 1 {
            "Today, your biggest day yet".to_string()
        } else {
            format!("Today {}, your {} biggest day", value_text(&e.unit, t.value), nth(rank))
        });
    }
    let c = e.current.as_ref()?;
    let same = c.end == e.end && c.value == e.value;
    match e.event.as_str() {
        "streak_days" if same => Some("Still running".into()),
        "streak_days" => Some(format!("Current streak {}", value_text("days", c.value))),
        _ if same => None,
        _ => Some(format!("Latest {}", value_text(&e.unit, c.value))),
    }
}

/// The Overview's line about records, in parts (a figure, and what it is), when today holds a
/// record or is among the three biggest days of a day event. Empty otherwise.
fn today_parts(r: &Records) -> Vec<(String, String)> {
    let mut parts = Vec::new();
    for e in &r.entries {
        let Some(t) = &e.today else {
            continue;
        };
        let Some(rank) = t.rank.filter(|n| *n <= 3 && t.turns > 0) else {
            continue;
        };
        let what = match e.event.as_str() {
            "output_day" => "of output",
            "value_day" => "at API rates",
            "local_output_day" => "on your own hardware",
            _ => continue,
        };
        let place = if rank == 1 { "your biggest day yet".to_string() } else { format!("your {} biggest day", nth(rank)) };
        parts.push((crate::records::value_text(&e.unit, t.value), format!("{what}, {place}")));
    }
    parts
}

/// The Overview's line about today's records, wrapped to `w`; nothing when today has none.
fn today_line(r: &Records, w: usize, pal: &Pal) -> Vec<L> {
    let parts = today_parts(r);
    if parts.is_empty() {
        return Vec::new();
    }
    let mut spans = vec![("Today so far:".to_string(), pal.fg(pal.ink2))];
    for (i, (figure, what)) in parts.iter().enumerate() {
        let end = if i + 1 == parts.len() { "." } else { ";" };
        spans.push((format!(" {figure}"), pal.bold(pal.ink)));
        spans.push((format!(" {what}{end}"), pal.fg(pal.ink2)));
    }
    wrap_spans(&spans, w)
}

/// One record as the Usage view lists it.
struct RecordRow {
    title: String,
    value: String,
    period: String,
    providers: String,
    now: Option<String>,
}

/// The Usage view's records: one row per record, the bold figure the headline blocks use, then a
/// quiet line for each event that has none yet.
fn records_section(app: &App, report: &DrawdownReport, w: usize) -> Vec<L> {
    let pal = &app.pal;
    let Some(r) = report.records.as_ref() else {
        return Vec::new();
    };
    let since = r
        .first_day
        .as_deref()
        .and_then(|d| chrono::NaiveDate::parse_from_str(d, "%Y-%m-%d").ok())
        .map(|d| format!(", since {}", d.format("%-d %b %Y")))
        .unwrap_or_default();
    let mut out = section("Records", &format!("Personal bests over everything the ledger holds{since}."), w, pal);
    if r.entries.is_empty() {
        let text = "None yet. Each appears once the ledger holds enough to set it; drawdown records says what each one needs.";
        for l in wrap(text, w) {
            out.push(Line::from(sp(l, pal.fg(pal.ink3))));
        }
        out.push(blank());
        return out;
    }
    let rows: Vec<RecordRow> = r
        .entries
        .iter()
        .take(RECORDS_TOP)
        .map(|e| RecordRow {
            title: record_title(e),
            value: crate::records::value_text(&e.unit, e.value),
            period: record_period(e, &r.today),
            providers: record_providers(&e.providers),
            now: record_now(e),
        })
        .collect();
    let most = |f: fn(&RecordRow) -> usize| rows.iter().map(f).max().unwrap_or(0);
    let tw = (most(|r| width(&r.title)) + 3).min(46);
    let vw = most(|r| width(&r.value));
    let pw = most(|r| width(&r.period));
    let prw = most(|r| width(&r.providers));
    let now_w = most(|r| r.now.as_deref().map_or(0, width));
    // Title, figure and period on one line when they fit; then the providers and how today
    // stands, on the line or under the period.
    let base = tw + vw + 3 + pw;
    let wide = base <= w;
    let with_providers = wide && base + 3 + prw <= w;
    let now_inline = with_providers && base + 3 + prw + 3 + now_w <= w;
    let under = tw + vw + 3;
    for row in &rows {
        if wide {
            let mut line = RowB::new()
                .cell(&row.title, tw, pal.fg(pal.ink))
                .cell_r(&row.value, vw, pal.bold(pal.ink))
                .gap(3)
                .cell(&row.period, pw, pal.fg(pal.ink2));
            if with_providers {
                line = line.gap(3).cell(&row.providers, prw, pal.fg(pal.ink3));
            }
            if let (true, Some(now)) = (now_inline, &row.now) {
                line = line.gap(3).put(now.clone(), pal.fg(pal.ink));
            }
            out.push(line.line());
            if let (false, Some(now)) = (now_inline, &row.now) {
                out.push(RowB::new().gap(under).put(clip(now, w.saturating_sub(under)), pal.fg(pal.ink)).line());
            }
        } else {
            // The figure at the right edge, beside the title when it fits there and otherwise
            // beside the period under it; how today stands under that.
            let value_w = width(&row.value);
            let period_w = width(&row.period);
            if width(&row.title) + 2 + value_w <= w {
                out.push(
                    RowB::new()
                        .put(row.title.clone(), pal.fg(pal.ink))
                        .to(w - value_w)
                        .put(row.value.clone(), pal.bold(pal.ink))
                        .line(),
                );
                out.push(RowB::new().gap(2).put(clip(&row.period, w.saturating_sub(2)), pal.fg(pal.ink2)).line());
            } else {
                for l in wrap(&row.title, w) {
                    out.push(Line::from(sp(l, pal.fg(pal.ink))));
                }
                if 2 + period_w + 2 + value_w <= w {
                    out.push(
                        RowB::new()
                            .gap(2)
                            .put(row.period.clone(), pal.fg(pal.ink2))
                            .to(w - value_w)
                            .put(row.value.clone(), pal.bold(pal.ink))
                            .line(),
                    );
                } else {
                    out.push(RowB::new().gap(2).put(clip(&row.value, w.saturating_sub(2)), pal.bold(pal.ink)).line());
                    out.push(RowB::new().gap(2).put(clip(&row.period, w.saturating_sub(2)), pal.fg(pal.ink2)).line());
                }
            }
            if let Some(now) = &row.now {
                for l in wrap(now, w.saturating_sub(2)) {
                    out.push(RowB::new().gap(2).put(l, pal.fg(pal.ink)).line());
                }
            }
        }
    }
    out.extend(more_line(r.entries.len() - rows.len(), "record", "records", "drawdown records", w, pal));

    // The events with no record yet, each with why, quietly.
    if !r.absent.is_empty() {
        out.push(blank());
        let lead = if wide { tw } else { 2 };
        for a in &r.absent {
            let title = crate::records::event(&a.event).map_or(a.event.as_str(), |e| e.title);
            let text = format!("None yet. {}", a.reason);
            let mut lines = wrap(&text, w.saturating_sub(lead)).into_iter();
            if wide {
                out.push(
                    RowB::new()
                        .cell(title, tw, pal.fg(pal.ink3))
                        .put(lines.next().unwrap_or_default(), pal.fg(pal.ink3))
                        .line(),
                );
            } else {
                out.push(Line::from(sp(clip(title, w), pal.fg(pal.ink3))));
            }
            for l in lines {
                out.push(RowB::new().gap(lead).put(l, pal.fg(pal.ink3)).line());
            }
        }
    }

    out.push(blank());
    out
}

/* -------------------------------------------------------------------- views */

fn loading_lines(app: &App, w: usize) -> Vec<L> {
    let pal = &app.pal;
    let v = verdict(app.report.as_ref(), app.filter, now_ms());
    let mut out = vec![blank(), Line::from(sp(v.head, pal.bold(pal.ink)))];
    for l in wrap(&v.sub, w.min(92)) {
        out.push(Line::from(sp(l, pal.fg(pal.ink2))));
    }
    out.push(blank());
    // A sounding: the water-level symbol stepping along a level line while the reading runs.
    let n = 24;
    let at = (app.tick / 2) % n;
    let line = |k: usize| sp(DATUM.to_string().repeat(k), pal.fg(pal.rule2));
    out.push(Line::from(vec![line(at), sp(MARK.to_string(), pal.fg(pal.level)), line(n - 1 - at)]));
    out
}

/// While a reading runs, a reserve drawn down in one cell, over and over.
fn reading_glyph(tick: usize) -> &'static str {
    ["⣿", "⣶", "⣤", "⣀"][(tick / 2) % 4]
}

fn overview(app: &App, w: usize) -> Vec<L> {
    let pal = &app.pal;
    let Some(report) = app.report.as_ref() else {
        return loading_lines(app, w);
    };
    let now = now_ms();
    let mut out = vec![blank()];
    // API and local accounts have no limits to judge, so with one of them shown alone the
    // headline is what they used.
    if let Some(p) = app.filter.filter(|p| p.is_metered()) {
        let (head, sub) = metered_headline(report, p);
        out.push(Line::from(sp(head, pal.bold(pal.ink))));
        for l in wrap(&sub, w.min(92)) {
            out.push(Line::from(sp(l, pal.fg(pal.ink2))));
        }
        out.push(blank());
        out.extend(recent_alerts(app, report, w, now));
        out.extend(trio(app, report, w));
        return out;
    }
    let v = verdict(app.report.as_ref(), app.filter, now);
    let next = next_lines(report, &v.sub, app.filter);
    for l in wrap(&v.head, w) {
        out.push(Line::from(sp(l, pal.bold(pal.tone(v.tone)))));
    }
    for l in wrap(&next.sub, w.min(92)) {
        out.push(Line::from(sp(l, pal.fg(pal.ink2))));
    }
    // The command in the brighter ink, as the Accounts view shows it.
    for (text, cmd) in &next.lines {
        out.extend(sentence_with_command(text, cmd, w.min(92), pal.fg(pal.ink2), pal.fg(pal.ink)));
    }
    if let Some(aside) = v.aside.and_then(|_| silent_aside(report, app.filter)) {
        for l in wrap(&aside, w.min(92)) {
            out.push(Line::from(sp(l, pal.fg(pal.ink3))));
        }
    }
    // Records are over every provider, so the line is left out when one is shown alone.
    if let (None, Some(r)) = (app.filter, report.records.as_ref()) {
        let line = today_line(r, w.min(92), pal);
        if !line.is_empty() {
            out.push(blank());
            out.extend(line);
        }
    }
    out.push(blank());
    if report.accounts.is_empty() {
        return out;
    }
    out.extend(section("Limits", "What is left in each window, and when it refills.", w, pal));
    out.extend(board(app, report, w, now));
    out.extend(recent_alerts(app, report, w, now));
    out.extend(trio(app, report, w));
    out
}

/// The verdict's note on accounts with no live reading, counting only accounts that could have
/// one: `api` and `local` accounts have no limits to read.
fn silent_aside(report: &DrawdownReport, filter: Option<Provider>) -> Option<String> {
    let silent = real_accounts(report, filter)
        .iter()
        .filter(|s| !s.account.provider.is_metered() && s.buckets.is_empty())
        .count();
    (silent > 0).then(|| {
        format!(
            "{} no live reading, so {} not counted here.",
            plural(silent, "account has", "accounts have"),
            if silent == 1 { "it is" } else { "they are" }
        )
    })
}

/// The Overview's headline with only API or only local accounts shown: they have no limits, so
/// it says what they used this month instead.
fn metered_headline(report: &DrawdownReport, p: Provider) -> (String, String) {
    let accounts: Vec<&AccountSnapshot> =
        real_accounts(report, Some(p)).into_iter().filter(|s| !is_unassigned(s)).collect();
    let head = format!("{} accounts have no limits.", provider_name(p));
    let kind = if p == Provider::Api { "API" } else { "local" };
    if accounts.is_empty() {
        return (head, format!("No {kind} account is set up. docs/sources.md says how to add one."));
    }
    let turns: u64 = accounts.iter().map(|s| s.usage.month_to_date.turns).sum();
    let tokens: u64 = accounts.iter().map(|s| s.usage.month_to_date.total_tokens).sum();
    let pr = &report.totals.projection;
    let sub = match p {
        Provider::Api if pr.usage_charges_mtd_usd > 0.0 => format!(
            "{} of usage charges so far this month, over {}; about {} by the month's end.",
            cents(pr.usage_charges_mtd_usd),
            plural(turns as usize, "turn", "turns"),
            usd(pr.usage_charges_projected_usd)
        ),
        Provider::Api if turns > 0 => format!("{} so far this month, with no dollar figure.", plural(turns as usize, "turn", "turns")),
        Provider::Api => "No usage charges so far this month.".into(),
        _ if turns > 0 => format!(
            "{} tokens on your own hardware so far this month, over {}.",
            format_tokens(tokens),
            plural(turns as usize, "turn", "turns")
        ),
        _ => "No turns on your own hardware so far this month.".into(),
    };
    (head, sub)
}

/// What the Overview says under the verdict about which account to use next.
#[derive(Debug, PartialEq)]
struct Next {
    /// The verdict's second line, less any suggestion moved out of it.
    sub: String,
    /// Sentences, each with the command it ends in (empty when it ends in none).
    lines: Vec<(String, String)>,
}

/// Splits a sentence that ends in ": drawdown run <id>" into the words, colon kept, and the command.
fn split_command(text: &str) -> (String, String) {
    match text.rfind(": drawdown run ") {
        Some(i) => (text[..=i].to_string(), text[i + 2..].to_string()),
        None => (text.to_string(), String::new()),
    }
}

/// The verdict's suggestion of another account on the same provider ("Work has at least 71%
/// left: drawdown run claude-2"), split off the end of its second line: the line without it, and
/// the account and the suggestion.
fn split_swap(sub: &str, report: &DrawdownReport) -> (String, Option<(String, String)>) {
    const RUN: &str = ": drawdown run ";
    let whole = (sub.to_string(), None);
    let Some(i) = sub.rfind(RUN) else {
        return whole;
    };
    let id = &sub[i + RUN.len()..];
    let Some(snap) = report.accounts.iter().find(|s| s.account.id == id) else {
        return whole;
    };
    let Some(start) = sub[..i].rfind(&format!(" {} has at least ", snap.account.label)) else {
        return whole;
    };
    (sub[..start].to_string(), Some((id.to_string(), sub[start + 1..].to_string())))
}

fn provider_of(report: &DrawdownReport, account_id: &str) -> Option<Provider> {
    report
        .accounts
        .iter()
        .find(|s| s.account.id == account_id)
        .map(|s| s.account.provider)
        .or_else(|| Provider::from_str_loose(account_id.split('-').next().unwrap_or("")))
}

/// The routing suggestion for the Overview, worded against the verdict: the verdict may already
/// suggest an account on the troubled limit's provider, so the two are told apart ("Within
/// Claude", "Overall") when they differ and the suggestion is not repeated when they agree. With a
/// provider shown alone the suggestion stays within it.
fn next_lines(report: &DrawdownReport, sub: &str, filter: Option<Provider>) -> Next {
    let (lead, swap) = split_swap(sub, report);
    let pool: Vec<&crate::route::Choice> = report
        .routing
        .as_ref()
        .map(|r| r.ranked.iter().filter(|c| filter.is_none_or(|p| c.provider == p)).collect())
        .unwrap_or_default();
    let pick = pool.first().copied().filter(|c| c.usable);
    let scope = match filter {
        None => "Overall".to_string(),
        Some(p) => format!("Within {}", provider_name(p)),
    };
    let pick_line = |c: &crate::route::Choice| {
        let out = c.binding.runs_out_at.as_deref().and_then(parse_ms);
        let text = match out {
            Some(o) => format!(
                "{scope}, {} has the most room for the time left, though at this pace it runs out {}:",
                c.label,
                when(o)
            ),
            None => format!("{scope}, {} has the most room for the time left:", c.label),
        };
        (text, c.command.clone())
    };
    let mut lines = Vec::new();
    match swap {
        Some((id, text)) => match pick {
            Some(c) if c.account_id != id && filter.is_none() => {
                let (words, cmd) = split_command(&text);
                let within = provider_of(report, &id).map(provider_name).unwrap_or("its provider");
                lines.push((format!("Within {within}, {words}"), cmd));
                lines.push(pick_line(c));
            }
            _ => lines.push(split_command(&text)),
        },
        // With one account there is nothing to choose between.
        None if pool.len() >= 2 => match pick {
            Some(c) => lines.push(pick_line(c)),
            None => {
                let first_back = pool.iter().find_map(|c| {
                    c.back_at.as_deref().and_then(parse_ms).map(|t| format!(" {} is back first, {}.", c.label, when(t)))
                });
                let who = filter.map(|p| format!("No {} account", provider_name(p))).unwrap_or("No account".into());
                lines.push((format!("{who} has room right now.{}", first_back.unwrap_or_default()), String::new()));
            }
        },
        None => {}
    }
    Next { sub: lead, lines }
}

/// A sentence that ends in a command, wrapped to `w`, with the command kept whole on one line.
fn sentence_with_command(text: &str, cmd: &str, w: usize, style: Style, cmd_style: Style) -> Vec<L> {
    let mut lines = wrap(text, w);
    let last = lines.pop().unwrap_or_default();
    let mut out: Vec<L> = lines.into_iter().map(|l| Line::from(sp(l, style))).collect();
    if cmd.is_empty() {
        out.push(Line::from(sp(last, style)));
    } else if width(&last) + 1 + width(cmd) <= w {
        out.push(RowB::new().put(last, style).gap(1).put(cmd.to_string(), cmd_style).line());
    } else {
        out.push(Line::from(sp(last, style)));
        out.push(Line::from(sp(cmd.to_string(), cmd_style)));
    }
    out
}

/// As many of the first sentences of `text` as fit in `w` whole, so no figure is cut short;
/// nothing when not even the first fits.
fn sentences_fit(text: &str, w: usize) -> String {
    let mut out = String::new();
    for part in text.split_inclusive(". ") {
        let next = format!("{out}{part}");
        if width(next.trim_end()) > w {
            break;
        }
        out = next;
    }
    out.trim_end().to_string()
}

/// "17:01" today, "Wed 17:01" in the last six days, "17 Nov" before that.
fn short_time(ms: i64, now: i64) -> String {
    let d = local(ms);
    let days = (local(now).date_naive() - d.date_naive()).num_days();
    if days == 0 {
        d.format("%H:%M").to_string()
    } else if (1..=6).contains(&days) {
        d.format("%a %H:%M").to_string()
    } else {
        d.format("%-d %b").to_string()
    }
}

const HOUR_MS: i64 = 3_600_000;

/// Alerts of the last 24 hours on the providers shown, newest first.
fn alerts_today(report: &DrawdownReport, filter: Option<Provider>, now: i64) -> Vec<&AlertRecord> {
    let mut list: Vec<(i64, &AlertRecord)> = report
        .alerts
        .iter()
        .filter_map(|a| parse_ms(&a.at).map(|t| (t, a)))
        .filter(|(t, _)| *t > now - 24 * HOUR_MS)
        .filter(|(_, a)| filter.is_none_or(|p| provider_of(report, &a.account_id) == Some(p)))
        .collect();
    list.sort_by(|a, b| b.0.cmp(&a.0));
    list.into_iter().map(|(_, a)| a).collect()
}

/// Under the limits board, the alerts of the last day, set out in the board's own columns: when,
/// what kind, and what it said. Nothing at all when there are none.
fn recent_alerts(app: &App, report: &DrawdownReport, w: usize, now: i64) -> Vec<L> {
    const SHOW: usize = 4;
    let pal = &app.pal;
    let list = alerts_today(report, app.filter, now);
    if list.is_empty() {
        return Vec::new();
    }
    let (nw, gw) = board_cols(&all_limits(report, app.filter, now), w);
    let wide = w >= 72;
    let lead = if wide { nw + gw + 3 } else { 11 };
    let caption = "The last 24 hours, newest first.";
    let mut head = RowB::new().put("Recent alerts", pal.bold(pal.ink)).gap(3);
    if wide {
        head = head.to(lead);
    }
    if head.w + width(caption) <= w {
        head = head.put(caption, pal.fg(pal.ink3));
    }
    let mut out = vec![head.line(), hairline(w, pal)];
    for a in list.iter().take(SHOW) {
        let at = parse_ms(&a.at).map(|t| short_time(t, now)).unwrap_or_default();
        let mut row = if wide {
            RowB::new().cell(&at, nw, pal.fg(pal.ink3)).cell(a.kind.label(), gw, pal.fg(pal.ink2)).gap(3)
        } else {
            RowB::new().cell(&at, lead, pal.fg(pal.ink3))
        };
        // A title that does not fit carries on under itself rather than lose a figure.
        let mut title = wrap(&a.title, w.saturating_sub(lead)).into_iter();
        row = row.put(title.next().unwrap_or_default(), pal.fg(pal.ink));
        let rest: Vec<String> = title.collect();
        let body = if rest.is_empty() && wide { sentences_fit(&a.body, w.saturating_sub(row.w + 2)) } else { String::new() };
        if !body.is_empty() {
            row = row.put(". ", pal.fg(pal.ink3)).put(body, pal.fg(pal.ink3));
        }
        out.push(row.line());
        for l in rest {
            out.push(RowB::new().gap(lead).put(l, pal.fg(pal.ink)).line());
        }
    }
    if list.len() > SHOW {
        let more = format!("{} more: drawdown alerts", list.len() - SHOW);
        out.push(RowB::new().gap(lead).put(clip(&more, w.saturating_sub(lead)), pal.fg(pal.ink3)).line());
    }
    out.push(blank());
    out
}

/// The board's account and group columns, which the alerts under it line up with.
fn board_cols(limits: &[Limit], w: usize) -> (usize, usize) {
    let nw = if w >= 110 { 24 } else { 16 };
    let longest = limits.iter().map(|x| width(&x.group)).max().unwrap_or(0).max(10);
    let gw = (longest + 2).min(if w >= 110 { 26 } else { 12 });
    (nw, gw)
}

/// Every account's limits as meters, grouped by provider, one column per window.
fn board(app: &App, report: &DrawdownReport, w: usize, now: i64) -> Vec<L> {
    let pal = &app.pal;
    let limits = all_limits(report, app.filter, now);
    let accounts = real_accounts(report, app.filter);
    let active = report.claude_shared_profile.as_ref().and_then(|sp| sp.active_account_id.clone());
    let (nw, gw) = board_cols(&limits, w);
    let gap = 3;
    let mut out = Vec::new();

    for prov in PROVIDER_ORDER {
        let snaps: Vec<&&AccountSnapshot> = accounts.iter().filter(|s| s.account.provider == prov).collect();
        if snaps.is_empty() {
            continue;
        }
        let mut wins: Vec<String> = Vec::new();
        for x in limits.iter().filter(|x| x.snap.account.provider == prov) {
            let k = x.b.window.to_ascii_lowercase();
            if !wins.contains(&k) {
                wins.push(k);
            }
        }
        wins.sort_by_key(|k| win_rank(k));
        if wins.is_empty() {
            wins.push("weekly".into());
        }
        let cellw = (w.saturating_sub(nw + gw + gap * wins.len()) / wins.len()).clamp(12, 66);

        let mut head = RowB::new().cell(provider_name(prov), nw + gw, pal.bold(pal.ink));
        for k in &wins {
            head = head.gap(gap).cell(&win_name(k), cellw, pal.fg(pal.ink3));
        }
        out.push(head.line());
        out.push(hairline(w, pal));

        for snap in snaps {
            let mine: Vec<&Limit> = limits.iter().filter(|x| x.snap.account.id == snap.account.id).collect();
            let in_use = active.as_deref() == Some(snap.account.id.as_str());
            let name_cell = |row: RowB, first: bool| {
                if !first {
                    return row.gap(nw);
                }
                let tag = if in_use { " in use" } else { "" };
                let col = row.w + nw;
                row.put(clip(&snap.account.label, nw - 1 - width(tag)), pal.bold(pal.ink))
                    .put(tag, pal.fg(pal.ink3))
                    .to(col)
            };
            if mine.is_empty() {
                let (label, tone, why) = state_of(snap);
                let text = format!("{label}. {why}");
                let colour = if tone == Status::Ok { pal.ink3 } else { pal.tone(tone) };
                out.push(
                    name_cell(RowB::new(), true)
                        .put(clip(&text, w.saturating_sub(nw)), pal.fg(colour))
                        .line(),
                );
                continue;
            }
            let mut groups: Vec<&str> = Vec::new();
            for x in &mine {
                if !groups.contains(&x.group.as_str()) {
                    groups.push(&x.group);
                }
            }
            for (gi, g) in groups.iter().enumerate() {
                let name = if g.is_empty() {
                    if groups.len() > 1 { "All models" } else { "" }
                } else {
                    g
                };
                let mut row = name_cell(RowB::new(), gi == 0).cell(name, gw, pal.fg(pal.ink2));
                for k in &wins {
                    row = row.gap(gap);
                    match mine.iter().find(|x| x.group == *g && x.b.window.to_ascii_lowercase() == *k) {
                        Some(x) => row = row.extend(limit_cell(x, cellw, now, pal)),
                        None => row = row.cell("no limit", cellw, pal.fg(pal.ink3)),
                    }
                }
                out.push(row.line());
            }
        }
        out.push(blank());
    }
    out
}

/// A meter, the percentage left, and when it refills. The meter is lit in the level, as a limit's
/// chart is drawn, and the figure in ink, each turning amber or red as the limit runs low.
fn limit_cell(x: &Limit, cellw: usize, now: i64, pal: &Pal) -> Vec<Span<'static>> {
    let tone = pal.tone(x.status);
    let note = reset_text(x, now);
    let notew = if cellw >= 40 { 24 } else { 0 };
    let barw = cellw.saturating_sub(5 + if notew > 0 { notew + 2 } else { 0 }).max(4);
    let mut row = RowB::new()
        .extend(meter(x.b.remaining_percent / 100.0, barw, pal.trace(x.status), pal))
        .cell_r(&format!("{}%", pct(x.b.remaining_percent)), 5, pal.bold(tone));
    if notew > 0 {
        let colour = if x.status == Status::Spent { pal.crit } else { pal.ink3 };
        row = row.gap(2).cell(&note, notew, pal.fg(colour));
    }
    row.to(cellw).spans
}

/// This month, value, and usage: the three figures under the board.
fn trio(app: &App, report: &DrawdownReport, w: usize) -> Vec<L> {
    let pal = &app.pal;
    let t = &report.totals;
    let (p, ts) = (&t.projection, &t.token_spend);

    let (fixed_in, all_fixed) = fixed_words(report);
    let mut month = if p.projected_variable_overage_usd > 0.005 {
        format!(
            "{} {fixed_in} plus about {} of metered use.",
            usd(p.fixed_monthly_subscriptions_usd),
            usd(p.projected_variable_overage_usd)
        )
    } else if p.fixed_monthly_subscriptions_usd > 0.0 {
        format!("{all_fixed} Day {} of {}.", p.day_of_month, p.days_in_month)
    } else {
        "No monthly prices are set yet.".to_string()
    };
    if let Some(next) = p.upcoming_renewals.first() {
        let due = if next.days_until == 0 {
            "today".to_string()
        } else {
            format!("in {}", plural(next.days_until.max(0) as usize, "day", "days"))
        };
        month.push_str(&format!(" Next charge is {}, {}, {due}.", next.label, usd(next.amount_usd)));
    }

    let (paid, worth) = (ts.actual_spend_30d_usd, ts.api_rate_30d_usd);
    let (value_num, value_note) = if paid > 0.0 && worth > 0.0 {
        let diff = if worth < paid {
            format!("That is {} more than paying per token.", usd(paid - worth))
        } else {
            format!("That is {} less than paying per token.", usd(worth - paid))
        };
        // API usage charges count on both sides: say so rather than hide them in the totals.
        let charges = api_basis(report, |u| &u.last_30d)
            .map(|b| b.total_usd())
            .filter(|c| *c > 0.0)
            .map(|c| format!(" Both include {} of API usage charges.", cents(c)))
            .unwrap_or_default();
        (
            times(worth / paid),
            format!("{} of usage at API rates for {} paid. {diff}{charges}", usd(worth), usd(paid)),
        )
    } else if worth > 0.0 {
        (usd(worth), "of usage at API rates. Add what each plan costs to see whether it pays for itself.".into())
    } else {
        ("—".into(), "No usage recorded in the last 30 days.".into())
    };

    let m = &ts.last_30d;
    let usage_note = if m.total_tokens > 0 {
        format!(
            "{}% of it cache reads: the conversation re-read each turn. {} of output over {} turns.",
            pct(m.cache_read_tokens as f64 / m.total_tokens as f64 * 100.0),
            format_tokens(m.output_tokens),
            commas(m.turns)
        )
    } else {
        "No session logs found yet.".into()
    };

    let facts = vec![
        ("This month", usd(p.projected_monthly_spend_usd), month),
        ("Value, last 30 days", value_num, value_note),
        ("Tokens, last 30 days", format_tokens(m.total_tokens), usage_note),
    ];
    let mut out = vec![Line::from(sp("━".repeat(w), pal.fg(pal.rule2)))];
    out.extend(fact_blocks(facts, w, pal));
    out
}

/// How the month's fixed costs are named: "in subscriptions", or, when a `local` account's monthly
/// cost is among them, "in monthly costs".
fn fixed_words(report: &DrawdownReport) -> (&'static str, &'static str) {
    if local_costs(report).is_empty() {
        ("in subscriptions", "All of it subscriptions.")
    } else {
        ("in monthly costs", "All of it fixed monthly costs.")
    }
}

/// The `local` accounts with a monthly cost: power, hardware, rent.
fn local_costs(report: &DrawdownReport) -> Vec<&AccountSnapshot> {
    real_accounts(report, Some(Provider::Local))
        .into_iter()
        .filter(|s| s.effective_monthly_cost_usd > 0.0)
        .collect()
}

/// The month's spend line by line, for the Budget view: the subscriptions, the usage charges of
/// `api` accounts with what they rest on and what the providers say, and each `local` account's
/// monthly cost. Each line is a name, a figure and a note. Nothing when subscriptions are all
/// there is, since the headline already says so.
fn spend_lines(report: &DrawdownReport, said: &Said) -> Vec<(String, String, String)> {
    let p = &report.totals.projection;
    let accounts = real_accounts(report, None);
    let locals = local_costs(report);
    let has_api = accounts.iter().any(|s| s.account.provider == Provider::Api && !is_unassigned(s))
        || p.usage_charges_mtd_usd > 0.0;
    if locals.is_empty() && !has_api {
        return Vec::new();
    }
    let mut out = Vec::new();
    let local_usd: f64 = locals.iter().map(|s| s.effective_monthly_cost_usd).sum();
    let plans = accounts
        .iter()
        .filter(|s| s.account.provider != Provider::Local && s.effective_monthly_cost_usd > 0.0)
        .count();
    if plans > 0 {
        let subs = (p.fixed_monthly_subscriptions_usd - local_usd).max(0.0);
        out.push(("Subscriptions".to_string(), usd(subs), format!("{}.", plural(plans, "plan", "plans"))));
    }
    if has_api {
        let mut note = if p.usage_charges_mtd_usd > 0.0 {
            format!("So far this month; about {} by its end.", usd(p.usage_charges_projected_usd))
        } else {
            "None so far this month.".to_string()
        };
        if let Some(b) = p.usage_charges_basis.as_ref().map(basis_text).filter(|t| !t.is_empty()) {
            note.push_str(&format!(" {}.", capitalised(&b)));
        }
        if let Some(r) = said.charges_usd {
            note.push_str(&format!(" The providers' own figure is {}.", cents(r)));
        }
        out.push(("Usage charges".to_string(), cents(p.usage_charges_mtd_usd), note));
    }
    for s in locals {
        out.push((s.account.label.clone(), usd(s.effective_monthly_cost_usd), "A month, for your own hardware.".to_string()));
    }
    out
}

/// Three facts side by side, each a label, a figure and a note; stacked when narrow. A fact with
/// no figure shows its note alone.
fn fact_blocks(facts: Vec<(&str, String, String)>, w: usize, pal: &Pal) -> Vec<L> {
    let narrow = w < 96;
    let gap = 4;
    let cw = if narrow { w } else { (w - 2 * gap) / 3 };
    let blocks: Vec<Vec<RowB>> = facts
        .into_iter()
        .map(|(label, num, note)| {
            let mut rows = vec![RowB::new().cell(label, cw, pal.fg(pal.ink3))];
            if !num.is_empty() {
                rows.push(RowB::new().cell(&num, cw, pal.bold(pal.ink)));
            }
            for l in wrap(&note, cw.min(64)) {
                rows.push(RowB::new().cell(&l, cw, pal.fg(pal.ink2)));
            }
            rows
        })
        .collect();

    let mut out = Vec::new();
    if narrow {
        for block in blocks {
            out.extend(block.into_iter().map(RowB::line));
            out.push(blank());
        }
    } else {
        out.extend(beside(blocks, cw, gap));
        out.push(blank());
    }
    out
}

fn limits_view(app: &App, w: usize) -> Vec<L> {
    let pal = &app.pal;
    let Some(report) = app.report.as_ref() else {
        return loading_lines(app, w);
    };
    let now = now_ms();
    let limits = all_limits(report, app.filter, now);
    let mut out = vec![blank()];
    out.extend(section(
        "Limits",
        "Each chart is one window, from its start to its reset. The line is what was left.",
        w,
        pal,
    ));
    if limits.is_empty() {
        out.push(Line::from(sp("No account has reported a limit yet.", pal.fg(pal.ink3))));
        return out;
    }
    let key = |glyph: &str, c: Color, text: &str| {
        vec![sp(glyph.to_string(), Style::default().fg(c)), sp(format!(" {text}    "), pal.fg(pal.ink3))]
    };
    let left = pal.trace(Status::Ok);
    let mut keys = vec![
        (chart_sample(3, Some(solid)), left, "recorded"),
        (chart_sample(4, Some(dashed)), left, "estimated, before drawdown was recording"),
        (MARK.to_string(), left, "now"),
        (chart_sample(4, Some(dotted)), pal.faded(left, 0.8).unwrap_or(left), "your pace carried forward"),
    ];
    // Last, so it is the one left out where the legend runs short of room.
    if let Some(hatch) = pal.hatch {
        keys.push((chart_sample(3, None), hatch, "drawn down"));
    }
    let mut legend = RowB::new();
    for (glyph, c, text) in keys {
        if legend.w + width(&glyph) + width(text) + 5 <= w {
            legend = legend.extend(key(&glyph, c, text));
        }
    }
    out.push(legend.line());
    out.push(blank());

    let gap = 6;
    let cols = if w >= 150 { 3 } else if w >= 96 { 2 } else { 1 };
    let cw = (w - gap * (cols - 1)) / cols;
    let chart_h = 6;
    for prov in PROVIDER_ORDER {
        let mine: Vec<&Limit> = limits.iter().filter(|x| x.snap.account.provider == prov).collect();
        if mine.is_empty() {
            continue;
        }
        out.push(Line::from(sp(provider_name(prov), pal.bold(pal.ink))));
        out.push(hairline(w, pal));
        out.push(blank());
        for chunk in mine.chunks(cols) {
            let blocks: Vec<Vec<RowB>> = chunk
                .iter()
                .map(|x| {
                    let tone = pal.tone(x.status);
                    let left = if x.status == Status::Spent {
                        "Used up".to_string()
                    } else {
                        format!("{}% left", pct(x.b.remaining_percent))
                    };
                    let mut rows = vec![RowB::new()
                        .cell(&limit_name(x), cw.saturating_sub(10), pal.bold(pal.ink))
                        .cell_r(&left, cw.min(10), pal.bold(tone))];
                    for spans in burn_chart(x, app, cw, chart_h, now) {
                        rows.push(RowB::new().extend(spans).to(cw));
                    }
                    rows.push(RowB::new().put(burn_axis(x, cw), pal.fg(pal.ink3)).to(cw));
                    let mut sentence = wrap(&pace_sentence(x, now), cw);
                    sentence.resize(2, String::new());
                    for l in sentence.into_iter().take(2) {
                        rows.push(RowB::new().cell(&l, cw, pal.fg(pal.ink2)));
                    }
                    rows.push(RowB::new().to(cw));
                    rows
                })
                .collect();
            out.extend(beside(blocks, cw, gap));
        }
    }
    out.extend(past_windows(app, report, w, now));
    out
}

/// "5h 56m", "at least 5h 56m", or "none", as `drawdown waste` writes time at zero.
fn zero_text(hours: f64, at_least: bool) -> String {
    if hours <= 0.0 {
        return "none".into();
    }
    let t = countdown((hours * HOUR_MS as f64).round() as i64);
    if at_least {
        format!("at least {t}")
    } else {
        t
    }
}

fn capitalised(s: &str) -> String {
    let mut c = s.chars();
    c.next().map(|f| f.to_uppercase().collect::<String>() + c.as_str()).unwrap_or_default()
}

/// The 30-day totals for the accounts shown, with how many of them have a dollar figure and how
/// many there are: the summary's own totals when every account is shown, otherwise added up from
/// the accounts of the one provider.
fn waste_totals(s: &WasteSummary, filter: Option<Provider>) -> (WasteTotals, usize, usize) {
    let accounts: Vec<_> = s.accounts.iter().filter(|a| filter.is_none_or(|p| a.provider == p)).collect();
    let priced = accounts.iter().filter(|a| a.totals.est_unused_usd.is_some()).count();
    if filter.is_none() {
        return (s.overall.clone(), priced, accounts.len());
    }
    let mut t = WasteTotals::default();
    let mut unused = 0.0;
    for a in &accounts {
        let at = &a.totals;
        t.weekly_windows += at.weekly_windows;
        unused += at.avg_unused_weekly_pct.unwrap_or(0.0) * at.weekly_windows as f64;
        t.hours_at_zero += at.hours_at_zero;
        t.model_hours_at_zero += at.model_hours_at_zero;
        t.hours_at_zero_at_least |= at.hours_at_zero_at_least;
        if let Some(e) = at.est_unused_usd {
            t.est_unused_usd = Some(t.est_unused_usd.unwrap_or(0.0) + e);
        }
    }
    t.avg_unused_weekly_pct = (t.weekly_windows > 0).then(|| unused / t.weekly_windows as f64);
    (t, priced, accounts.len())
}

/// The three figures over the record of past windows: what the weekly limits had left when they
/// reset, time at zero, and what the unused weekly capacity was worth. A figure the record cannot
/// support yet is left out and the note says why.
fn waste_facts(t: &WasteTotals, priced: usize, accounts: usize) -> Vec<(&'static str, String, String)> {
    let unused = match t.avg_unused_weekly_pct {
        Some(avg) => (
            format!("{}%", pct(avg)),
            format!(
                "Of each account's weekly limit on all models, averaged over {}.",
                plural(t.weekly_windows as usize, "reset", "resets")
            ),
        ),
        None => (String::new(), "No weekly limit on all models has reset with enough readings yet.".into()),
    };
    let at_least = t.hours_at_zero_at_least;
    let mut zero_note = if t.hours_at_zero > 0.0 {
        "A limit on all models sat at zero, so its account could not be used.".to_string()
    } else {
        "No limit on all models reached zero.".to_string()
    };
    if t.model_hours_at_zero > 0.0 {
        zero_note.push_str(&format!(
            " A limit on one model family sat at zero for {} while its account still worked.",
            zero_text(t.model_hours_at_zero, at_least)
        ));
    }
    let zero = capitalised(&zero_text(t.hours_at_zero, at_least && t.hours_at_zero > 0.0));
    let value = match t.est_unused_usd {
        Some(e) => {
            let mut note = "Each plan's monthly price spread over its weeks, times the share of its weekly limit left at each reset.".to_string();
            if priced < accounts {
                note.push_str(&format!(" From {priced} of {accounts} accounts; drawdown waste says why."));
            }
            (format!("About {}", usd(e.round())), note)
        }
        None => (
            String::new(),
            "No weekly limit on all models has reset on an account with a monthly price yet. drawdown waste says why.".into(),
        ),
    };
    vec![
        ("Left unused at reset", unused.0, unused.1),
        ("Time at zero", if t.hours_at_zero > 0.0 { zero } else { "None".into() }, zero_note),
        ("Unused weekly capacity, estimated", value.0, value.1),
    ]
}

/// The limit's name within its account: "Fable weekly on Home" is "Fable weekly", "Home weekly"
/// is "Weekly".
fn short_limit_name(name: &str, label: &str) -> String {
    if let Some(rest) = name.strip_suffix(&format!(" on {label}")) {
        return rest.to_string();
    }
    match name.strip_prefix(&format!("{label} ")) {
        Some(rest) => capitalised(rest),
        None => name.to_string(),
    }
}

/// One entry in a limit's row of past windows.
enum Past<'a> {
    /// The window still running, at zero since `since`.
    Dry { since: i64, before_readings: bool },
    Closed(&'a WindowRecord),
}

/// What a past window's figure cannot say by itself: how long it sat at zero, or why it is
/// missing or partial.
fn past_note(p: &Past, now: i64) -> String {
    match p {
        Past::Dry { since, before_readings: true } => format!("at least {} at zero", countdown(now - since)),
        Past::Dry { since, .. } => format!("{} at zero so far", countdown(now - since)),
        Past::Closed(w) => match (w.ran_dry, w.hours_at_zero) {
            (Some(true), Some(h)) => format!("{} at zero", zero_text(h, w.hours_at_zero_at_least)),
            (Some(true), None) => "reached zero".into(),
            _ if w.unused_pct.is_none() => "no reading near reset".into(),
            _ if w.started_mid_window => "from mid-window".into(),
            _ => String::new(),
        },
    }
}

/// Past windows' cells have a meter, the figure (5), two spaces and when it reset (9).
const PAST_FIXED: usize = 16;

/// How many past windows fit in `room` beside each other, `gap` apart, and how wide their meters
/// can be (6 to 12).
fn past_fit(most: usize, room: usize, gap: usize) -> (usize, usize) {
    for n in (1..=most.max(1)).rev() {
        let need = n * (PAST_FIXED + 6) + (n - 1) * gap;
        if need <= room {
            let meter = ((room - (n - 1) * gap) / n - PAST_FIXED).min(12);
            return (n, meter);
        }
    }
    (1, 6)
}

/// After the burndown charts: what each limit had left at its recent resets and how long it sat at
/// zero, from the record of past windows, under the 30-day figures.
fn past_windows(app: &App, report: &DrawdownReport, w: usize, now: i64) -> Vec<L> {
    let pal = &app.pal;
    let mut out = section(
        "Past windows",
        "What each limit had left when it reset, over the last 30 days.",
        w,
        pal,
    );
    let empty = |mut out: Vec<L>| {
        out.push(Line::from(sp(
            "No window has reset since drawdown began recording. Each one is recorded as it resets.",
            pal.fg(pal.ink3),
        )));
        out.push(blank());
        out
    };
    let Some(waste) = report.waste.as_ref() else {
        return empty(out);
    };

    // The limits with something to show, by provider and account.
    let mut groups: Vec<(Provider, Vec<(String, Vec<(String, Vec<Past>)>)>)> = Vec::new();
    for prov in PROVIDER_ORDER.into_iter().filter(|p| app.filter.is_none_or(|f| f == *p)) {
        let mut accounts = Vec::new();
        for a in waste.accounts.iter().filter(|a| a.provider == prov) {
            let mut limits = Vec::new();
            for l in waste.limits.iter().filter(|l| l.account_id == a.account_id) {
                let mut cells: Vec<Past> = Vec::new();
                if let Some(z) = l.at_zero_since.as_deref().and_then(parse_ms) {
                    cells.push(Past::Dry { since: z, before_readings: l.at_zero_before_readings });
                }
                cells.extend(l.windows.iter().map(Past::Closed));
                if !cells.is_empty() {
                    limits.push((short_limit_name(&l.name, &a.label), cells));
                }
            }
            if !limits.is_empty() {
                accounts.push((a.label.clone(), limits));
            }
        }
        if !accounts.is_empty() {
            groups.push((prov, accounts));
        }
    }
    if groups.is_empty() {
        return empty(out);
    }

    let (totals, priced, n_accounts) = waste_totals(waste, app.filter);
    out.extend(fact_blocks(waste_facts(&totals, priced, n_accounts), w, pal));

    // Below 96 columns each account's name takes a line of its own, so the limits keep theirs
    // whole and two windows still fit beside them.
    let wide = w >= 96;
    let nw = if w >= 110 { 24 } else { 16 };
    let longest = groups
        .iter()
        .flat_map(|(_, a)| a.iter().flat_map(|(_, l)| l.iter().map(|(n, _)| width(n))))
        .max()
        .unwrap_or(0);
    let gw = (longest + 2).clamp(12, if w >= 110 { 26 } else if wide { 14 } else { 16 });
    let lead = if wide { nw + gw } else { gw };
    let gap = 3;
    let most = groups
        .iter()
        .flat_map(|(_, a)| a.iter().flat_map(|(_, l)| l.iter().map(|(_, c)| c.len())))
        .max()
        .unwrap_or(1);
    let (n, mw) = past_fit(most, w.saturating_sub(lead), gap);
    let cellw = mw + PAST_FIXED;

    for (prov, accounts) in groups {
        let caption = "Left at each reset, newest first";
        let mut head = RowB::new().cell(provider_name(prov), lead, pal.bold(pal.ink));
        if head.w + width(caption) <= w {
            head = head.put(caption, pal.fg(pal.ink3));
        }
        out.push(head.line());
        out.push(hairline(w, pal));
        for (label, limits) in accounts {
            if !wide {
                out.push(Line::from(sp(label.clone(), pal.bold(pal.ink))));
            }
            for (i, (short, cells)) in limits.iter().enumerate() {
                let mut row = RowB::new();
                if wide {
                    let name = if i == 0 { label.as_str() } else { "" };
                    row = row.cell(name, nw - 1, pal.bold(pal.ink)).gap(1);
                }
                row = row.cell(short, gw - 2, pal.fg(pal.ink2)).gap(2);
                let mut notes = RowB::new().gap(lead);
                let mut any_note = false;
                for (k, p) in cells.iter().take(n).enumerate() {
                    if k > 0 {
                        row = row.gap(gap);
                        notes = notes.to(row.w);
                    }
                    let (frac, figure, tone, at) = match p {
                        Past::Dry { .. } => (Some(0.0), "0%".to_string(), pal.crit, "not reset".to_string()),
                        Past::Closed(win) => (
                            win.unused_pct.map(|u| u / 100.0),
                            win.unused_pct.map(|u| format!("{}%", pct(u))).unwrap_or_default(),
                            pal.ink,
                            parse_ms(&win.reset_at).map(|t| short_time(t, now)).unwrap_or_default(),
                        ),
                    };
                    row = row
                        .extend(meter(frac.unwrap_or(0.0), mw, pal.ink2, pal))
                        .cell_r(&figure, 5, pal.bold(tone))
                        .gap(2)
                        .cell(&at, 9, pal.fg(pal.ink3));
                    let note = past_note(p, now);
                    if !note.is_empty() {
                        // A note may run on into the space before the next window.
                        any_note = true;
                        notes = notes.put(clip(&note, cellw + gap - 1), pal.fg(pal.ink3));
                    }
                }
                out.push(row.line());
                if any_note {
                    out.push(notes.line());
                }
            }
        }
        out.push(blank());
    }
    out
}

fn budget_view(app: &App, w: usize) -> Vec<L> {
    let pal = &app.pal;
    let Some(report) = app.report.as_ref() else {
        return loading_lines(app, w);
    };
    let t = &report.totals;
    let p = &t.projection;
    let mut out = vec![blank()];

    out.extend(section("This month", &format!("Day {} of {}.", p.day_of_month, p.days_in_month), w, pal));
    out.push(Line::from(sp(usd(p.projected_monthly_spend_usd), pal.bold(pal.ink))));
    let (fixed_in, all_fixed) = fixed_words(report);
    let note = if p.projected_variable_overage_usd > 0.005 {
        format!(
            "{} {fixed_in} plus about {} of metered use. {} a year at this rate.",
            usd(p.fixed_monthly_subscriptions_usd),
            usd(p.projected_variable_overage_usd),
            usd(p.projected_annual_spend_usd)
        )
    } else if p.projected_monthly_spend_usd < 0.005 {
        "Nothing paid this month: no account has a price set.".to_string()
    } else {
        format!("{all_fixed} {} a year at this rate.", usd(p.projected_annual_spend_usd))
    };
    for l in wrap(&note, w) {
        out.push(Line::from(sp(l, pal.fg(pal.ink2))));
    }
    out.push(blank());
    let nw = (w / 4).clamp(14, 28);
    let pw = (w / 5).clamp(10, 22);
    // The month's spend line by line, in the Subscriptions table's columns: a name, the figure
    // under "Per month", and a note where the renewal would be.
    let lines = spend_lines(report, &app.said);
    if !lines.is_empty() {
        let fig = lines.iter().map(|l| width(&l.1)).max().unwrap_or(0).max(11);
        let (lead, narrow) = if w >= nw + pw + fig + 4 + 24 { (nw + pw, false) } else { (nw.min(16), true) };
        for (name, figure, note) in &lines {
            let row = RowB::new().cell(name, lead, pal.bold(pal.ink)).cell_r(figure, fig, pal.fg(pal.ink));
            let at = row.w + 4;
            let room = w.saturating_sub(at);
            if narrow && room < 24 {
                out.push(row.line());
                for l in wrap(note, w.saturating_sub(2)) {
                    out.push(RowB::new().gap(2).put(l, pal.fg(pal.ink3)).line());
                }
                continue;
            }
            let mut notes = wrap(note, room).into_iter();
            out.push(row.gap(4).put(notes.next().unwrap_or_default(), pal.fg(pal.ink3)).line());
            for l in notes {
                out.push(RowB::new().gap(at).put(l, pal.fg(pal.ink3)).line());
            }
        }
        out.push(blank());
    }

    // Plans with a fixed price: an API account billed only per token, and a local account (its
    // cost is a line of its own above), are not subscriptions.
    let subs: Vec<&AccountSnapshot> = real_accounts(report, app.filter)
        .into_iter()
        .filter(|s| match s.account.provider {
            Provider::Local => false,
            Provider::Api => s.effective_monthly_cost_usd > 0.0,
            _ => true,
        })
        .collect();
    let head = pal.fg(pal.ink3);
    if !subs.is_empty() {
        out.extend(section("Subscriptions", "What each account costs and when it renews.", w, pal));
        out.push(
            RowB::new()
                .cell("Account", nw, head)
                .cell("Plan", pw, head)
                .cell_r("Per month", 11, head)
                .gap(4)
                .cell("Renews", 22, head)
                .cell("Card", w.saturating_sub(nw + pw + 37), head)
                .line(),
        );
        out.push(hairline(w, pal));
        for snap in subs {
            let renews = snap.account.renewal_day.or(snap.detected_renewal_day);
            let due = p.upcoming_renewals.iter().find(|r| r.account_id == snap.account.id);
            let renew_text = match (renews, due) {
                (Some(d), Some(r)) if r.days_until == 0 => format!("the {}, today", ordinal(d)),
                (Some(d), Some(r)) => format!("the {}, in {}", ordinal(d), plural(r.days_until.max(0) as usize, "day", "days")),
                (Some(d), None) => format!("the {}", ordinal(d)),
                _ => "—".into(),
            };
            let cost = if snap.effective_monthly_cost_usd > 0.0 {
                usd(snap.effective_monthly_cost_usd)
            } else {
                "—".into()
            };
            out.push(
                RowB::new()
                    .cell(&snap.account.label, nw, pal.bold(pal.ink))
                    .cell(&plan_of(snap), pw, pal.fg(pal.ink2))
                    .cell_r(&cost, 11, pal.fg(pal.ink))
                    .gap(4)
                    .cell(&renew_text, 22, pal.fg(pal.ink2))
                    .cell(
                        snap.account.payment_method.as_deref().unwrap_or(""),
                        w.saturating_sub(nw + pw + 37),
                        pal.fg(pal.ink3),
                    )
                    .line(),
            );
        }
        out.push(blank());
    }

    out.extend(section(
        "Paid against API rates",
        &format!(
            "The last 30 days of usage, priced per token, beside what the plans cost. Prices as of {}.",
            crate::pricing::PRICES_AS_OF
        ),
        w,
        pal,
    ));
    // A provider with neither usage nor spend in the 30 days has nothing to compare.
    let rows: Vec<&crate::model::ProviderRollup> = t
        .by_provider
        .iter()
        .filter(|r| app.filter.is_none_or(|f| f == r.provider))
        .filter(|r| r.tokens_30d > 0 || r.actual_spend_30d_usd > 0.0 || r.api_equiv_30d_usd > 0.0)
        .collect();
    if rows.is_empty() {
        out.push(Line::from(sp("No usage and nothing paid in the last 30 days.", head)));
    } else {
        out.extend(paid_table(app, report, &rows, nw, w));
    }
    out.push(blank());

    // One card is no breakdown.
    if t.spend_by_card.len() > 1 {
        out.extend(section("By card", "", w, pal));
        for (card, amount) in &t.spend_by_card {
            out.push(
                RowB::new()
                    .cell(card, nw + pw, pal.bold(pal.ink))
                    .cell_r(&format!("{} a month", usd(*amount)), 18, pal.fg(pal.ink))
                    .cell_r(&format!("{} a year", usd(*amount * 12.0)), 18, pal.fg(pal.ink3))
                    .line(),
            );
        }
        out.push(blank());
    }
    out
}

/// What each provider's last 30 days were paid and would have cost per token, and the total.
fn paid_table(app: &App, report: &DrawdownReport, rows: &[&crate::model::ProviderRollup], nw: usize, w: usize) -> Vec<L> {
    let pal = &app.pal;
    let t = &report.totals;
    let head = pal.fg(pal.ink3);
    // Paid, At API rates, Value and Tokens; tokens go first on a narrow terminal, then value.
    // With only API or local usage in view, the columns they leave empty go.
    let subscribed = rows.iter().any(|r| !r.provider.is_metered());
    let priced = rows.iter().any(|r| r.provider != Provider::Local);
    let cols = [
        (12, 0),
        if priced { (16, 1) } else { (0, 99) },
        if subscribed { (10, 2) } else { (0, 99) },
        (12, 3),
    ];
    let (nw, keep) = table_fit(w, 10, nw, &cols);
    let row_of = |name: &str, figures: [String; 4], name_style: Style, styles: [Style; 4]| -> L {
        let mut row = RowB::new().cell(name, nw, name_style);
        for i in 0..4 {
            if keep[i] && cols[i].0 > 0 {
                row = row.cell_r(&figures[i], cols[i].0, styles[i]);
            }
        }
        row.line()
    };
    let mut out = vec![
        row_of("Provider", ["Paid", "At API rates", "Value", "Tokens"].map(String::from), head, [head; 4]),
        hairline(w, pal),
    ];
    let value = |paid: f64, worth: f64| if paid > 0.0 && worth > 0.0 { times(worth / paid) } else { "—".into() };
    for r in rows {
        // Local turns have no dollar figure: what they would cost is not shown as $0.
        let local = r.provider == Provider::Local;
        let worth = if local { String::new() } else { usd(r.api_equiv_30d_usd) };
        // Paying per token is paying the API rate: a multiple of it says nothing.
        let times_text = if r.provider.is_metered() { String::new() } else { value(r.actual_spend_30d_usd, r.api_equiv_30d_usd) };
        out.push(row_of(
            provider_name(r.provider),
            [usd(r.actual_spend_30d_usd), worth, times_text, format_tokens(r.tokens_30d)],
            pal.bold(pal.ink),
            [pal.fg(pal.ink2), pal.fg(pal.ink), pal.fg(pal.ink), pal.fg(pal.ink2)],
        ));
        // An API service's dollars are what it charged, on both sides: say what they rest on.
        let note = match r.provider {
            Provider::Api => api_basis(report, |u| &u.last_30d)
                .map(|b| format!("What the usage cost: {}.", basis_text(&b))),
            Provider::Local => Some("Your own hardware: its monthly cost, and no per-token price.".to_string()),
            _ => None,
        };
        if let Some(note) = note {
            let indent = if w >= nw + 30 { nw } else { 2 };
            for l in wrap(&note, w.saturating_sub(indent)) {
                out.push(RowB::new().gap(indent).put(l, pal.fg(pal.ink3)).line());
            }
        }
    }
    if app.filter.is_none() {
        let ts = &t.token_spend;
        out.push(hairline(w, pal));
        out.push(row_of(
            "All",
            [
                usd(ts.actual_spend_30d_usd),
                usd(ts.api_rate_30d_usd),
                value(ts.actual_spend_30d_usd, ts.api_rate_30d_usd),
                format_tokens(ts.last_30d.total_tokens),
            ],
            pal.bold(pal.ink),
            [pal.bold(pal.ink); 4],
        ));
    }
    out
}

fn usage_view(app: &App, w: usize) -> Vec<L> {
    let pal = &app.pal;
    let Some(report) = app.report.as_ref() else {
        return loading_lines(app, w);
    };
    let ts = &report.totals.token_spend;
    let m = &ts.last_30d;
    let head = pal.fg(pal.ink3);
    let mut out = vec![blank()];

    let caption = if report.sources.is_empty() {
        "Counted from each CLI's own session logs on this machine."
    } else {
        "Counted from each CLI's own session logs and your log sources, on this machine."
    };
    out.extend(section("Last 30 days", caption, w, pal));
    out.push(Line::from(sp(format!("{} tokens", format_tokens(m.total_tokens)), pal.bold(pal.ink))));
    // API usage charges are in the dollar figure: say how much, and what it rests on.
    let charged = api_basis(report, |u| &u.last_30d)
        .filter(|b| b.total_usd() > 0.0)
        .map(|b| format!(" {} of it is API usage charges: {}.", cents(b.total_usd()), basis_text(&b)))
        .unwrap_or_default();
    let note = format!("{} at API rates over {} turns.{charged}", usd(ts.api_rate_30d_usd), commas(m.turns));
    for l in wrap(&note, w) {
        out.push(Line::from(sp(l, pal.fg(pal.ink2))));
    }
    out.push(blank());
    let total = m.total_tokens.max(1) as f64;
    let barw = w.saturating_sub(16 + 10 + 8 + 4 + 44).clamp(10, 48);
    for (label, n, what) in [
        ("Cache reads", m.cache_read_tokens, "the conversation so far, re-read each turn"),
        ("Cache writes", m.cache_write_tokens, "new context stored for later turns"),
        ("Input", m.input_tokens, "fresh input that was not cached"),
        ("Output", m.output_tokens, "what the models wrote, thinking included"),
    ] {
        let share = n as f64 / total;
        let mut row = RowB::new()
            .cell(label, 16, pal.fg(pal.ink))
            .cell_r(&format_tokens(n), 10, pal.fg(pal.ink))
            .cell_r(&format!("{:.1}%", share * 100.0), 8, pal.fg(pal.ink2))
            .gap(2)
            .extend(meter(share, barw, pal.ink2, pal));
        if w >= 16 + 10 + 8 + 2 + barw + 2 + 24 {
            let room = w - row.w - 2;
            row = row.gap(2).put(clip(what, room), pal.fg(pal.ink3));
        }
        out.push(row.line());
    }
    out.push(blank());

    out.extend(records_section(app, report, w));

    out.extend(section("Day by day", "Tokens per day, all accounts.", w, pal));
    out.extend(day_chart(&ts.daily_30d, w, 8, pal));
    out.push(blank());

    out.extend(section("By model", "", w, pal));
    let mw = (w / 3).clamp(18, 36);
    // Tokens, At API rates, Turns, Share and its meter; on a narrow terminal the meter goes
    // first, then the turns.
    let model_cols = [(12, 1), (14, 0), (10, 3), (8, 2), (2 + 8, 4)];
    let (nw, keep) = table_fit(w, 14, mw, &model_cols);
    let used: usize = nw + model_cols.iter().zip(&keep).take(4).filter(|(_, k)| **k).map(|(c, _)| c.0).sum::<usize>();
    let sharew = w.saturating_sub(used + 4).clamp(8, 40);
    if ts.by_model_30d.is_empty() {
        out.push(Line::from(sp("No usage recorded in the last 30 days.", pal.fg(pal.ink3))));
    } else {
        let mut h = RowB::new().cell("Model", nw, head);
        for (i, text) in ["Tokens", "At API rates", "Turns", "Share"].into_iter().enumerate() {
            if keep[i] {
                h = h.cell_r(text, model_cols[i].0, head);
            }
        }
        out.push(h.line());
        out.push(hairline(w, pal));
    }
    let local = local_models(report);
    for row in ts.by_model_30d.iter().take(12) {
        // A model run only on your own hardware has no dollar figure, rather than $0.
        let priced = row.api_rate_usd > 0.0 || !local.contains(&row.model);
        let mut line = RowB::new().cell(&row.model, nw, pal.bold(pal.ink));
        if keep[0] {
            line = line.cell_r(&format_tokens(row.total_tokens), 12, pal.fg(pal.ink));
        }
        if keep[1] {
            line = line.cell_r(if priced { usd(row.api_rate_usd) } else { String::new() }.as_str(), 14, pal.fg(pal.ink));
        }
        if keep[2] {
            line = line.cell_r(&commas(row.turns), 10, pal.fg(pal.ink2));
        }
        if priced {
            if keep[3] {
                line = line.cell_r(&share_text(row.share_of_api_spend_pct), 8, pal.fg(pal.ink2));
            }
            if keep[4] {
                line = line.gap(2).extend(meter(row.share_of_api_spend_pct / 100.0, sharew, pal.ink2, pal));
            }
        } else {
            // In line with the meters, or just after the last figure when they are gone.
            let gap = if keep[3] { 8 + 2 } else { 2 };
            if w > line.w + gap + 8 {
                let room = w - line.w - gap;
                line = line.gap(gap).put(clip("your own hardware", room), pal.fg(pal.ink3));
            }
        }
        out.push(line.line());
    }
    out.push(blank());

    out.extend(section("By account", "", w, pal));
    let money = Money::of(app.filter);
    // Tokens, the dollars, Turns, Today, and the provider; the provider goes first, as the
    // view's filter may already say it.
    let acc_cols = [(12, 1), if money == Money::None { (0, 99) } else { (14, 0) }, (10, 3), (10, 2), (3 + 11, 4)];
    let (nw, keep) = table_fit(w, 14, mw, &acc_cols);
    let mut rows: Vec<&AccountSnapshot> = report
        .accounts
        .iter()
        .filter(|s| app.filter.is_none_or(|p| p == s.account.provider))
        .collect();
    if rows.is_empty() {
        out.push(Line::from(sp("No account to show. Add one with: drawdown connect", head)));
    } else {
        let mut h = RowB::new().cell("Account", nw, head);
        for (i, text) in ["Tokens", money.head(), "Turns", "Today"].into_iter().enumerate() {
            if keep[i] && acc_cols[i].0 > 0 {
                h = h.cell_r(text, acc_cols[i].0, head);
            }
        }
        out.push(h.line());
        out.push(hairline(w, pal));
    }
    rows.sort_by(|a, b| b.usage.last_30d.total_tokens.cmp(&a.usage.last_30d.total_tokens));
    for snap in rows {
        let u = &snap.usage;
        // Local turns and turns no account claims have no dollar figure: nothing, not $0.
        let dollars = match snap.account.provider {
            Provider::Local => String::new(),
            Provider::Api if is_unassigned(snap) => String::new(),
            _ => cents(u.last_30d.estimated_api_value_usd),
        };
        let mut row = RowB::new().cell(&snap.account.label, nw, pal.bold(pal.ink));
        if keep[0] {
            row = row.cell_r(&format_tokens(u.last_30d.total_tokens), 12, pal.fg(pal.ink));
        }
        if keep[1] && money != Money::None {
            row = row.cell_r(&dollars, 14, pal.fg(pal.ink));
        }
        if keep[2] {
            row = row.cell_r(&commas(u.last_30d.turns), 10, pal.fg(pal.ink2));
        }
        if keep[3] {
            row = row.cell_r(&format_tokens(u.today.total_tokens), 10, pal.fg(pal.ink2));
        }
        if keep[4] {
            row = row.gap(3).put(provider_name(snap.account.provider), pal.fg(pal.ink3));
        }
        out.push(row.line());
        // An API account's dollars are what the usage cost: say what that rests on.
        if let Some(b) = u.last_30d.cost.as_ref().filter(|_| snap.account.provider == Provider::Api && keep[1]) {
            let text = basis_text(b);
            if !text.is_empty() {
                let indent = if w >= nw + 30 { nw } else { 2 };
                for l in wrap(&format!("{}.", capitalised(&text)), w.saturating_sub(indent)) {
                    out.push(RowB::new().gap(indent).put(l, pal.fg(pal.ink3)).line());
                }
            }
        }
    }
    out.push(blank());
    let now = now_ms();
    out.extend(by_project(app, report, w, now));
    out.extend(by_session(app, report, w, now));
    out.extend(by_month(app, report, w));
    out
}

/// Models that ran on a `local` account in the last 30 days: their turns have no dollar figure.
fn local_models(report: &DrawdownReport) -> Vec<String> {
    report
        .accounts
        .iter()
        .filter(|s| s.account.provider == Provider::Local)
        .flat_map(|s| s.usage.by_model_30d.keys().cloned())
        .collect()
}

/// What the dollar columns of the usage tables show for the provider in view: the API-rate
/// value, what `api` usage cost, or nothing for `local` turns.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Money {
    ApiRates,
    Cost,
    None,
}

impl Money {
    fn of(filter: Option<Provider>) -> Money {
        match filter {
            Some(Provider::Api) => Money::Cost,
            Some(Provider::Local) => Money::None,
            _ => Money::ApiRates,
        }
    }
    fn head(self) -> &'static str {
        match self {
            Money::Cost => "Cost",
            _ => "At API rates",
        }
    }
    /// "most expensive at API rates first", in the tables' captions.
    fn order(self) -> &'static str {
        match self {
            Money::ApiRates => "most expensive at API rates first",
            Money::Cost => "most expensive first, at what the usage cost",
            Money::None => "most tokens first",
        }
    }
}

/// A table's first column, which takes what room is left between `min` and `max`, and the rest,
/// each a width (with the space before it) and a rank: 0 is the last to go as the width shrinks.
/// Returns the first column's width and which of the others are kept. A column goes only after
/// every column ranked below it has gone.
fn table_fit(w: usize, min: usize, max: usize, cols: &[(usize, usize)]) -> (usize, Vec<bool>) {
    let mut order: Vec<usize> = (0..cols.len()).collect();
    order.sort_by_key(|&i| cols[i].1);
    let mut keep = vec![false; cols.len()];
    let mut used = 0;
    for i in order {
        if min + used + cols[i].0 > w {
            break;
        }
        used += cols[i].0;
        keep[i] = true;
    }
    (w.saturating_sub(used).clamp(min, max.max(min)), keep)
}

/// The narrowest and widest a table's name column may be. When every column fits at its natural
/// width the names take the same width as the tables above it, so the figures line up down the
/// view; otherwise they take what their longest needs, and on a narrow terminal give that up
/// before a figure goes.
fn name_span(w: usize, longest: usize, mw: usize, rest: usize) -> (usize, usize) {
    let fit = (longest + 2).clamp(14, mw);
    if mw + rest <= w {
        (mw, mw)
    } else if w >= 96 {
        (fit, fit)
    } else {
        (fit.min(18), fit)
    }
}

/// As many names as fit in `w`, then "+2" for the rest.
fn names_fit(names: &[String], w: usize) -> String {
    for k in (1..=names.len()).rev() {
        let more = names.len() - k;
        let mut s = names[..k].join(", ");
        if more > 0 {
            s.push_str(&format!(" +{more}"));
        }
        if width(&s) <= w {
            return s;
        }
    }
    match names.len() {
        0 => String::new(),
        1 => clip(&names[0], w),
        n => {
            let more = format!(" +{}", n - 1);
            clip(&names[0], w.saturating_sub(width(&more))) + &more
        }
    }
}

fn share_text(share: f64) -> String {
    if share > 0.0 && share < 0.5 {
        "<1%".to_string()
    } else {
        format!("{share:.0}%")
    }
}

/// The line under a table cut to its top rows: how many more, and the command that lists them.
fn more_line(more: usize, one: &str, many: &str, cmd: &str, w: usize, pal: &Pal) -> Vec<L> {
    if more == 0 {
        return Vec::new();
    }
    let dim = pal.fg(pal.ink3);
    sentence_with_command(&more_text(more, one, many), cmd, w, dim, dim)
}

fn more_text(more: usize, one: &str, many: &str) -> String {
    format!("{more} more {}. All of them:", if more == 1 { one } else { many })
}

/// One project as the Usage view lists it, for every provider or for the one shown.
#[derive(Debug, Clone, PartialEq)]
struct ProjectRow {
    name: String,
    tokens: u64,
    turns: u64,
    usd: f64,
    share: f64,
    /// Only when every provider is shown: the project's last turn on any of them.
    last: Option<i64>,
    accounts: Vec<String>,
    /// False when all of it ran on your own hardware (or no account claimed it), so it has no
    /// dollar figure at all.
    priced: bool,
}

/// The projects to list, most expensive first. With one provider shown, each project's figures are
/// that provider's part of it and the shares are of that provider's total.
fn project_rows(report: &DrawdownReport, filter: Option<Provider>) -> Vec<ProjectRow> {
    let projects = &report.breakdown.projects;
    let Some(f) = filter else {
        return projects
            .iter()
            .map(|p| ProjectRow {
                name: p.name.clone(),
                tokens: p.total_tokens,
                turns: p.turns,
                usd: p.api_rate_usd,
                share: p.share_pct,
                last: parse_ms(&p.last_active),
                accounts: p.by_account.iter().map(|a| a.label.clone()).collect(),
                priced: p.api_rate_usd > 0.0 || p.by_provider.iter().any(|s| s.id != "local" && s.id != "unassigned"),
            })
            .collect();
    };
    let mut rows: Vec<ProjectRow> = projects
        .iter()
        .filter_map(|p| {
            let part = p.by_provider.iter().find(|s| Provider::from_str_loose(&s.id) == Some(f))?;
            (part.turns > 0 || part.total_tokens > 0).then(|| ProjectRow {
                name: p.name.clone(),
                tokens: part.total_tokens,
                turns: part.turns,
                usd: part.api_rate_usd,
                share: 0.0,
                last: None,
                accounts: p
                    .by_account
                    .iter()
                    .filter(|a| provider_of(report, &a.id) == Some(f))
                    .map(|a| a.label.clone())
                    .collect(),
                priced: f != Provider::Local,
            })
        })
        .collect();
    // Local turns have no dollars, so their shares are of tokens.
    if Money::of(filter) == Money::None {
        let total: u64 = rows.iter().map(|r| r.tokens).sum();
        for r in &mut rows {
            r.share = if total > 0 { r.tokens as f64 / total as f64 * 100.0 } else { 0.0 };
        }
        rows.sort_by(|a, b| b.tokens.cmp(&a.tokens));
        return rows;
    }
    let total: f64 = rows.iter().map(|r| r.usd).sum();
    for r in &mut rows {
        r.share = if total > 0.0 { r.usd / total * 100.0 } else { 0.0 };
    }
    rows.sort_by(|a, b| b.usd.total_cmp(&a.usd));
    rows
}

/// Rows a table shows before it says how many more there are.
const TOP: usize = 12;

fn by_project(app: &App, report: &DrawdownReport, w: usize, now: i64) -> Vec<L> {
    let pal = &app.pal;
    let head = pal.fg(pal.ink3);
    let money = Money::of(app.filter);
    let mut out = section("By project", &format!("The last 30 days, {}.", money.order()), w, pal);
    let rows = project_rows(report, app.filter);
    if rows.is_empty() {
        for l in wrap("No usage recorded in a project folder in the last 30 days.", w) {
            out.push(Line::from(sp(l, head)));
        }
        out.push(blank());
        return out;
    }
    let shown = &rows[..rows.len().min(TOP)];
    let with_last = app.filter.is_none();
    let mw = (w / 3).clamp(18, 36);
    // Tokens, At API rates, Turns and Share line up with the tables above; then a share meter,
    // when the project was last active, and which accounts ran it.
    let cols = [
        (12, 1),
        if money == Money::None { (0, 99) } else { (14, 0) },
        (10, 5),
        (8, 2),
        (2 + 14, 6),
        (if with_last { 3 + 11 } else { 0 }, if with_last { 3 } else { 99 }),
        (3 + 16, 4),
    ];
    let longest = shown.iter().map(|r| width(&r.name)).max().unwrap_or(0);
    let accounts = shown.iter().map(|r| width(&r.accounts.join(", "))).max().unwrap_or(0).min(48);
    let natural: usize = cols[..6].iter().map(|c| c.0).sum::<usize>() + 3 + accounts;
    let (lo, hi) = name_span(w, longest, mw, natural);
    let (nw, keep) = table_fit(w, lo, hi, &cols);
    let accw = w.saturating_sub(nw + cols.iter().zip(&keep).take(6).filter(|(_, k)| **k).map(|(c, _)| c.0).sum::<usize>() + 3);
    let mut h = RowB::new().cell("Project", nw, head);
    for (i, (text, right)) in [
        ("Tokens", true),
        (money.head(), true),
        ("Turns", true),
        ("Share", true),
        ("", false),
        ("Last active", false),
        ("Accounts", false),
    ]
    .into_iter()
    .enumerate()
    {
        if !keep[i] || cols[i].0 == 0 {
            continue;
        }
        h = match (i, right) {
            (4, _) => h.gap(cols[4].0),
            (_, true) => h.cell_r(text, cols[i].0, head),
            (6, _) => h.gap(3).cell(text, accw, head),
            _ => h.gap(3).cell(text, cols[i].0 - 3, head),
        };
    }
    out.push(h.line());
    out.push(hairline(w, pal));
    for r in shown {
        let mut row = RowB::new().cell(&r.name, nw, pal.bold(pal.ink));
        if keep[0] {
            row = row.cell_r(&format_tokens(r.tokens), 12, pal.fg(pal.ink));
        }
        // A share of the dollars means nothing for a project with none.
        let has_share = r.priced || money == Money::None;
        if keep[1] && money != Money::None {
            row = row.cell_r(if r.priced { cents(r.usd) } else { String::new() }.as_str(), 14, pal.fg(pal.ink));
        }
        if keep[2] {
            row = row.cell_r(&commas(r.turns), 10, pal.fg(pal.ink2));
        }
        if keep[3] {
            row = row.cell_r(if has_share { share_text(r.share) } else { String::new() }.as_str(), 8, pal.fg(pal.ink2));
        }
        if keep[4] {
            row = if has_share { row.gap(2).extend(meter(r.share / 100.0, 14, pal.ink2, pal)) } else { row.gap(16) };
        }
        if keep[5] && with_last {
            let last = r.last.map(|t| short_time(t, now)).unwrap_or_default();
            row = row.gap(3).cell(&last, 11, pal.fg(pal.ink2));
        }
        if keep[6] {
            row = row.gap(3).put(names_fit(&r.accounts, accw), pal.fg(pal.ink3));
        }
        out.push(row.line());
    }
    out.extend(more_line(rows.len() - shown.len(), "project", "projects", "drawdown projects", w, pal));
    out.push(blank());
    out
}

fn by_session(app: &App, report: &DrawdownReport, w: usize, now: i64) -> Vec<L> {
    let pal = &app.pal;
    let head = pal.fg(pal.ink3);
    let money = Money::of(app.filter);
    let mut out = section("Sessions", &format!("The last 7 days, {}.", money.order()), w, pal);
    let mut rows: Vec<&crate::model::SessionUsage> = report
        .breakdown
        .sessions
        .iter()
        .filter(|s| app.filter.is_none_or(|p| p == s.provider))
        .collect();
    if rows.is_empty() {
        out.push(Line::from(sp("No sessions recorded in the last 7 days.", head)));
        out.push(blank());
        return out;
    }
    if money == Money::None {
        rows.sort_by(|a, b| b.total_tokens.cmp(&a.total_tokens));
    }
    let shown = &rows[..rows.len().min(TOP)];
    let mw = (w / 3).clamp(18, 36);
    let accw = shown.iter().map(|s| width(&s.account_label)).max().unwrap_or(0).clamp(8, 24);
    let dollars = if money == Money::None { (0, 99) } else { (14, 0) };
    let cols = [(12, 1), dollars, (10, 5), (3 + 10, 2), (3 + accw, 3), (3 + 16, 4)];
    let longest = shown.iter().map(|s| width(&s.project)).max().unwrap_or(0);
    let models = shown.iter().map(|s| width(&s.model)).max().unwrap_or(0).min(32);
    let natural: usize = cols[..5].iter().map(|c| c.0).sum::<usize>() + 3 + models;
    let (lo, hi) = name_span(w, longest, mw, natural);
    let (nw, keep) = table_fit(w, lo, hi, &cols);
    let modelw = w.saturating_sub(nw + cols.iter().zip(&keep).take(5).filter(|(_, k)| **k).map(|(c, _)| c.0).sum::<usize>() + 3);
    let mut h = RowB::new().cell("Project", nw, head);
    let heads = ["Tokens", money.head(), "Turns", "Last turn", "Account", "Model"];
    for (i, text) in heads.into_iter().enumerate() {
        if !keep[i] || cols[i].0 == 0 {
            continue;
        }
        h = match i {
            0..=2 => h.cell_r(text, cols[i].0, head),
            5 => h.gap(3).cell(text, modelw, head),
            _ => h.gap(3).cell(text, cols[i].0 - 3, head),
        };
    }
    out.push(h.line());
    out.push(hairline(w, pal));
    for s in shown {
        let mut row = RowB::new().cell(&s.project, nw, pal.bold(pal.ink));
        if keep[0] {
            row = row.cell_r(&format_tokens(s.total_tokens), 12, pal.fg(pal.ink));
        }
        if keep[1] && money != Money::None {
            // A session on your own hardware has no dollar figure in a mixed list either.
            let d = if s.provider == Provider::Local { String::new() } else { cents(s.api_rate_usd) };
            row = row.cell_r(&d, 14, pal.fg(pal.ink));
        }
        if keep[2] {
            row = row.cell_r(&commas(s.turns), 10, pal.fg(pal.ink2));
        }
        if keep[3] {
            let last = parse_ms(&s.last_at).map(|t| short_time(t, now)).unwrap_or_default();
            row = row.gap(3).cell(&last, 10, pal.fg(pal.ink2));
        }
        if keep[4] {
            row = row.gap(3).cell(&s.account_label, accw, pal.fg(pal.ink2));
        }
        if keep[5] {
            row = row.gap(3).cell(&s.model, modelw, pal.fg(pal.ink3));
        }
        out.push(row.line());
    }
    out.extend(more_line(rows.len() - shown.len(), "session", "sessions", "drawdown sessions", w, pal));
    out.push(blank());
    out
}

/// One calendar month of the ledger, for every provider or for the one shown.
#[derive(Debug, Clone, PartialEq)]
struct MonthRow {
    /// "2026-02"
    month: String,
    tokens: u64,
    turns: u64,
    usd: f64,
}

/// Every month from the ledger's first to its last, months without a turn included, so the chart's
/// columns are evenly spaced in time. With one provider shown, its part of each month, starting
/// from its first month.
fn month_rows(ledger: &LedgerTotals, filter: Option<Provider>) -> Vec<MonthRow> {
    let found: Vec<MonthRow> = ledger
        .by_month
        .iter()
        .map(|m| match filter {
            None => MonthRow { month: m.month.clone(), tokens: m.total_tokens, turns: m.turns, usd: m.api_rate_usd },
            Some(f) => {
                let part = m.by_provider.iter().find(|s| Provider::from_str_loose(&s.id) == Some(f));
                MonthRow {
                    month: m.month.clone(),
                    tokens: part.map_or(0, |s| s.total_tokens),
                    turns: part.map_or(0, |s| s.turns),
                    usd: part.map_or(0.0, |s| s.api_rate_usd),
                }
            }
        })
        .skip_while(|m| m.turns == 0 && m.tokens == 0)
        .collect();
    let parse = |m: &str| chrono::NaiveDate::parse_from_str(&format!("{m}-01"), "%Y-%m-%d").ok();
    let (Some(first), Some(last)) = (
        found.first().and_then(|m| parse(&m.month)),
        found.last().and_then(|m| parse(&m.month)),
    ) else {
        return found;
    };
    let mut out = Vec::new();
    let mut d = first;
    while d <= last && out.len() < 1200 {
        let key = d.format("%Y-%m").to_string();
        out.push(found.iter().find(|m| m.month == key).cloned().unwrap_or(MonthRow {
            month: key,
            tokens: 0,
            turns: 0,
            usd: 0.0,
        }));
        d = d.checked_add_months(chrono::Months::new(1)).unwrap_or(last + chrono::Days::new(1));
    }
    out
}

/// "Feb" for a month, "Feb 2026" for the first one shown and for each January.
fn month_label(month: &str, first: bool) -> String {
    let Ok(d) = chrono::NaiveDate::parse_from_str(&format!("{month}-01"), "%Y-%m-%d") else {
        return month.to_string();
    };
    if first || month.ends_with("-01") {
        d.format("%b %Y").to_string()
    } else {
        d.format("%b").to_string()
    }
}

fn by_month(app: &App, report: &DrawdownReport, w: usize) -> Vec<L> {
    let pal = &app.pal;
    let months = report.breakdown.ledger.as_ref().map(|l| month_rows(l, app.filter)).unwrap_or_default();
    let first = months.first().map(|m| month_label(&m.month, true)).unwrap_or_default();
    let caption = if months.is_empty() {
        "Tokens per month, kept after the logs are gone.".to_string()
    } else {
        format!("Tokens per month since {first}, kept after the logs are gone.")
    };
    let mut out = section("By month", &caption, w, pal);
    let money = Money::of(app.filter);
    // What a month's dollars are, after the figure: none for local turns.
    let what = |v: f64| match money {
        Money::ApiRates => format!("{} at API rates", usd(v)),
        Money::Cost => format!("{} in usage charges", cents(v)),
        Money::None => String::new(),
    };
    if months.len() < 2 {
        let text = match months.first() {
            Some(m) if money == Money::None => format!(
                "Only {} so far: {} tokens. Earlier months appear here as they pass.",
                month_label(&m.month, true),
                format_tokens(m.tokens)
            ),
            Some(m) => format!(
                "Only {} so far: {} tokens, {}. Earlier months appear here as they pass.",
                month_label(&m.month, true),
                format_tokens(m.tokens),
                what(m.usd)
            ),
            None => "No usage recorded yet.".to_string(),
        };
        for l in wrap(&text, w) {
            out.push(Line::from(sp(l, pal.fg(pal.ink3))));
        }
        out.push(blank());
        return out;
    }

    let tokens: u64 = months.iter().map(|m| m.tokens).sum();
    let turns: u64 = months.iter().map(|m| m.turns).sum();
    let dollars: f64 = months.iter().map(|m| m.usd).sum();
    out.push(Line::from(sp(format!("{} tokens", format_tokens(tokens)), pal.bold(pal.ink))));
    let charges: f64 = report
        .breakdown
        .ledger
        .iter()
        .flat_map(|l| l.by_month.iter().filter_map(|m| m.usage_charges.as_ref()))
        .map(CostBasis::total_usd)
        .sum();
    let note = match money {
        Money::None => format!("Over {} turns. The last column is this month so far.", commas(turns)),
        Money::ApiRates if charges > 0.0 => format!(
            "{} over {} turns, {} of it API usage charges. The last column is this month so far.",
            what(dollars),
            commas(turns),
            cents(charges)
        ),
        _ => format!("{} over {} turns. The last column is this month so far.", what(dollars), commas(turns)),
    };
    for l in wrap(&note, w) {
        out.push(Line::from(sp(l, pal.fg(pal.ink2))));
    }
    out.push(blank());

    let n = months.len();
    let room = w.saturating_sub(GUTTER);
    let values: Vec<u64> = months.iter().map(|m| m.tokens).collect();
    // Wide enough to label every column with its month and figures; otherwise the day chart's
    // columns with the first and last month under them, and the figures in a table.
    let cell = (room / n).min(12);
    if cell >= 9 {
        // About as heavy as the day chart's columns, with each month's figures under its own.
        let bar = (cell - 2) / 2;
        out.extend(columns(&values, bar, cell - bar, 6, pal));
        for (k, style) in [(0, pal.fg(pal.ink3)), (1, pal.fg(pal.ink)), (2, pal.fg(pal.ink2))] {
            let mut row = RowB::new().gap(GUTTER);
            for (i, m) in months.iter().enumerate() {
                let text = match k {
                    // The caption has the first month's year when the column is too narrow for it.
                    0 => month_label(&m.month, i == 0 && cell >= 10),
                    1 if m.turns > 0 => format_tokens(m.tokens),
                    2 if m.turns > 0 && money != Money::None => cents(m.usd),
                    _ => String::new(),
                };
                row = row.to(GUTTER + i * cell).cell(&text, cell, style);
            }
            out.push(row.line());
        }
        out.push(blank());
        return out;
    }

    if room < n {
        out.push(Line::from(sp("Make this window wider to see the months as a chart.", pal.fg(pal.ink3))));
    } else {
        let (bar, gap) = column_fit(n, room);
        out.extend(columns(&values, bar, gap, 6, pal));
        let span = n * (bar + gap);
        let (a, b) = (month_label(&months[0].month, true), month_label(&months[n - 1].month, false));
        out.push(
            RowB::new()
                .gap(GUTTER)
                .put(a, pal.fg(pal.ink3))
                .to(GUTTER + span.saturating_sub(width(&b)))
                .put(b, pal.fg(pal.ink3))
                .line(),
        );
    }
    out.push(blank());
    let head = pal.fg(pal.ink3);
    let cols = [(12, 0), if money == Money::None { (0, 99) } else { (14, 1) }, (10, 2)];
    let (nw, keep) = table_fit(w, 10, 18, &cols);
    let mut h = RowB::new().cell("Month", nw, head);
    for (i, text) in ["Tokens", money.head(), "Turns"].into_iter().enumerate() {
        if keep[i] && cols[i].0 > 0 {
            h = h.cell_r(text, cols[i].0, head);
        }
    }
    out.push(h.line());
    out.push(hairline(w, pal));
    let start = n.saturating_sub(TOP);
    for (i, m) in months.iter().enumerate().skip(start) {
        let mut row = RowB::new().cell(&month_label(&m.month, i == start), nw, pal.bold(pal.ink));
        let figures = [format_tokens(m.tokens), cents(m.usd), commas(m.turns)];
        for (k, f) in figures.iter().enumerate() {
            if keep[k] && cols[k].0 > 0 {
                let f = if m.turns > 0 { f.as_str() } else { "" };
                row = row.cell_r(f, cols[k].0, pal.fg(if k == 2 { pal.ink2 } else { pal.ink }));
            }
        }
        out.push(row.line());
    }
    if start > 0 {
        out.push(Line::from(sp(format!("{} earlier, in the chart above.", plural(start, "month", "months")), head)));
    }
    out.push(blank());
    out
}

fn accounts_view(app: &App, w: usize) -> Vec<L> {
    let pal = &app.pal;
    let Some(report) = app.report.as_ref() else {
        return loading_lines(app, w);
    };
    // Turns no account claims are shown with the log sources they came from.
    let accounts: Vec<&AccountSnapshot> =
        real_accounts(report, app.filter).into_iter().filter(|s| !is_unassigned(s)).collect();
    let active = report.claude_shared_profile.as_ref().and_then(|sp| sp.active_account_id.clone());
    let now = now_ms();
    let mut out = vec![blank()];
    out.extend(section(
        "Accounts",
        &format!("{} tracked. Add one with: drawdown connect", accounts.len()),
        w,
        pal,
    ));
    let lw = 14;
    for prov in ALL_PROVIDERS {
        let snaps: Vec<&&AccountSnapshot> = accounts.iter().filter(|s| s.account.provider == prov).collect();
        if snaps.is_empty() {
            continue;
        }
        out.push(Line::from(sp(provider_name(prov), pal.bold(pal.ink))));
        out.push(hairline(w, pal));
        for snap in snaps {
            let (label, tone, why) = state_of(snap);
            let state_colour = if tone == Status::Ok {
                if is_live(snap) { pal.ink } else { pal.ink3 }
            } else {
                pal.tone(tone)
            };
            let tag = if active.as_deref() == Some(snap.account.id.as_str()) { "  in use now" } else { "" };
            out.push(
                RowB::new()
                    .put(snap.account.label.clone(), pal.bold(pal.ink))
                    .put(tag, pal.fg(pal.ink3))
                    .to(w.saturating_sub(width(label)))
                    .put(label, pal.bold(state_colour))
                    .line(),
            );
            let field = |name: &str, value: String, c: Color| {
                RowB::new().cell(name, lw, pal.fg(pal.ink3)).put(clip(&value, w.saturating_sub(lw)), pal.fg(c)).line()
            };
            // A sentence too long for one line carries on under itself.
            let fields = |name: &str, value: &str, c: Color| -> Vec<L> {
                wrap(value, w.saturating_sub(lw))
                    .into_iter()
                    .enumerate()
                    .map(|(i, l)| field(if i == 0 { name } else { "" }, l, c))
                    .collect()
            };
            let metered = snap.account.provider.is_metered();
            let plan = plan_of(snap);
            let cost = match (snap.account.provider, snap.effective_monthly_cost_usd > 0.0) {
                (Provider::Api, true) => format!("billed per token, plus {} a month", usd(snap.effective_monthly_cost_usd)),
                (Provider::Api, false) => "billed per token".into(),
                (Provider::Local, false) => "no monthly cost set".into(),
                (_, true) => format!("{} a month", usd(snap.effective_monthly_cost_usd)),
                (_, false) => "no price set".into(),
            };
            let renews = snap
                .account
                .renewal_day
                .or(snap.detected_renewal_day)
                .map(|d| format!(", renews on the {}", ordinal(d)))
                .unwrap_or_default();
            out.push(field(
                "Plan",
                format!("{}, {cost}{renews}", if plan.is_empty() { "No plan set" } else { plan.as_str() }),
                pal.ink2,
            ));
            if metered {
                // Which turns of the log sources are this account's, rather than a sign-in.
                let rules = rules_text(&snap.account.rules.effective_rules());
                if !rules.is_empty() {
                    out.extend(fields("Claims", &format!("Turns with {rules}."), pal.ink2));
                }
            } else {
                out.push(field("Signed in as", ident_of(snap), pal.ink2));
            }
            out.extend(fields("Reading", &why, pal.ink2));
            if let Some(dir) = &snap.account.profile_dir {
                out.push(field("Profile", dir.clone(), pal.ink2));
            }
            if let Some(r) = app.said.accounts.get(&snap.account.id) {
                let calm = r.error.is_some();
                for (name, text) in reported_lines(r, now) {
                    out.extend(fields(name, &text, if calm { pal.ink3 } else { pal.ink }));
                }
            }
            // An API or local account has no CLI of its own to start.
            if !metered {
                out.push(field("Start it", format!("drawdown run {}", snap.account.id), pal.ink));
            }
            if let Some(hint) = &snap.hint {
                // Some hints mark a command with backticks, for the web page; here it is plain text.
                let hint = hint.replace('`', "");
                for (i, l) in wrap(&hint, w.saturating_sub(lw)).into_iter().enumerate() {
                    out.push(field(if i == 0 { "Note" } else { "" }, l, pal.ink3));
                }
            }
            for warning in &snap.warnings {
                for (i, l) in wrap(warning, w.saturating_sub(lw)).into_iter().enumerate() {
                    out.push(field(if i == 0 { "Warning" } else { "" }, l, pal.warn));
                }
            }
            out.push(blank());
        }
    }
    out.extend(sources_block(app, report, w));
    out.extend(alerts_block(app, report, w));
    out
}

/// An account's match rules in words: "provider openrouter, or host openrouter.ai".
fn rules_text(rules: &[MatchRule]) -> String {
    rules
        .iter()
        .map(|r| {
            [("source", &r.source), ("provider", &r.provider), ("host", &r.host), ("model", &r.model)]
                .into_iter()
                .filter_map(|(name, v)| v.as_ref().map(|v| format!("{name} {}", v.items().join(" or "))))
                .collect::<Vec<_>>()
                .join(" and ")
        })
        .filter(|t| !t.is_empty())
        .collect::<Vec<_>>()
        .join(", or ")
}

/// What one log source held at the last reading, as label-and-value lines.
fn source_lines(s: &SourceStatus) -> Vec<(&'static str, String)> {
    let mut files = if s.files_read == 0 {
        format!("{}. Nothing new at the last reading.", plural(s.files, "file", "files"))
    } else {
        format!(
            "{}; {} read at the last reading, adding {}.",
            plural(s.files, "file", "files"),
            s.files_read,
            plural(s.turns_added, "turn", "turns")
        )
    };
    if s.files_not_logs > 0 {
        files.push_str(&format!(" {} no JSON.", plural(s.files_not_logs, "file holds", "files hold")));
    }
    if s.files_read_by_another_source > 0 {
        files.push_str(&format!(" {} read by another source.", plural(s.files_read_by_another_source, "file is", "files are")));
    }
    if s.turns_rerouted > 0 {
        files.push_str(&format!(
            " {} moved to another account because the match rules changed.",
            plural(s.turns_rerouted, "turn", "turns")
        ));
    }
    let mut out = vec![("Files", files)];
    if !s.skipped.is_empty() {
        let mut why: Vec<(&String, &u64)> = s.skipped.iter().collect();
        why.sort_by(|a, b| b.1.cmp(a.1));
        let text = why
            .iter()
            .map(|(reason, n)| format!("{reason}, {}", plural(**n as usize, "time", "times")))
            .collect::<Vec<_>>()
            .join("; ");
        out.push(("Not counted", capitalised(&text) + "."));
    }
    for warning in &s.warnings {
        out.push(("Warning", warning.clone()));
    }
    out
}

/// The Accounts view's record of the raw log sources: each source and what it held, the turns no
/// account claims, and how to add one. Read-only: sources are set in the config file.
fn sources_block(app: &App, report: &DrawdownReport, w: usize) -> Vec<L> {
    let pal = &app.pal;
    // Log sources feed only API and local accounts.
    if app.filter.is_some_and(|p| !p.is_metered()) {
        return Vec::new();
    }
    let lw = 14;
    let mut out = section("Log sources", "Other tools' logs, read for API and local accounts. Set in the config file.", w, pal);
    let field = |name: &str, value: &str, c: Color| -> Vec<L> {
        wrap(value, w.saturating_sub(lw))
            .into_iter()
            .enumerate()
            .map(|(i, l)| RowB::new().cell(if i == 0 { name } else { "" }, lw, pal.fg(pal.ink3)).put(l, pal.fg(c)).line())
            .collect()
    };
    let unassigned = report.accounts.iter().find(|s| is_unassigned(s)).filter(|s| s.usage.last_30d.turns > 0);
    if report.sources.is_empty() && unassigned.is_none() {
        out.extend(sentence_with_command(
            "None. To count another tool's usage from its logs, start with:",
            "drawdown ingest scan <path>",
            w,
            pal.fg(pal.ink3),
            pal.fg(pal.ink),
        ));
        out.push(blank());
        return out;
    }
    for s in &report.sources {
        let path = tilde(&s.path);
        // An empty drop-in folder is one quiet line, or two when its path is long.
        if s.files == 0 && s.skipped.is_empty() && s.warnings.is_empty() {
            let one = format!("{path}, no files yet");
            if width(&one) <= w.saturating_sub(lw) {
                out.push(RowB::new().cell(&s.name, lw, pal.bold(pal.ink)).put(one, pal.fg(pal.ink3)).line());
            } else {
                out.push(
                    RowB::new()
                        .cell(&s.name, lw, pal.bold(pal.ink))
                        .put(clip(&path, w.saturating_sub(lw)), pal.fg(pal.ink3))
                        .line(),
                );
                out.extend(field("Files", "None yet.", pal.ink3));
            }
            out.push(blank());
            continue;
        }
        out.push(
            RowB::new()
                .cell(&s.name, lw, pal.bold(pal.ink))
                .put(clip(&path, w.saturating_sub(lw)), pal.fg(pal.ink2))
                .line(),
        );
        for (name, text) in source_lines(s) {
            let c = match name {
                "Warning" => pal.warn,
                "Files" => pal.ink2,
                _ => pal.ink3,
            };
            out.extend(field(name, &text, c));
        }
        out.push(blank());
    }
    if let Some(u) = unassigned {
        let m = &u.usage.last_30d;
        let text = format!(
            "{} and {} tokens in the last 30 days that no account claims.",
            plural(m.turns as usize, "turn", "turns"),
            format_tokens(m.total_tokens)
        );
        out.extend(field("Unassigned", &text, pal.ink));
    }
    out.extend(field(
        "Add one",
        "drawdown ingest scan <path> reads a log, records nothing, and says which accounts and config to add.",
        pal.ink2,
    ));
    out.push(blank());
    out
}

/// How alerts are set, in the Accounts view's label-and-value lines: whether they are on, what
/// raises one, and where to change that. Read-only: the settings live in the config file.
fn alert_lines(s: &AlertSettings, config_path: &str, low_balance_set: bool) -> Vec<(&'static str, String)> {
    let mut out = Vec::new();
    if !s.enabled {
        out.push(("Status", "Off. None are raised or logged.".to_string()));
    } else {
        let mut state = if s.desktop {
            "On. Each is shown as a desktop notification and logged.".to_string()
        } else {
            "On, but only logged: desktop notifications are off.".to_string()
        };
        if let (true, Some(q)) = (s.desktop, &s.quiet_hours) {
            state.push_str(&format!(" From {} to {} they are logged, not shown.", q.start, q.end));
        }
        out.push(("Status", state));
        let low = {
            let mut at: Vec<f64> = s.low_at.clone();
            at.sort_by(|a, b| b.total_cmp(a));
            let at: Vec<String> = at.iter().map(|v| format!("{}%", pct(*v))).collect();
            match at.len() {
                0 => "low".to_string(),
                1 => format!("low at {}", at[0]),
                n => format!("low at {} and {}", at[..n - 1].join(", "), at[n - 1]),
            }
        };
        let kinds = [
            (s.running_out, "running out early".to_string()),
            (s.low, low),
            (s.spent, "spent".to_string()),
            (s.refilled, "refilled".to_string()),
            (s.expiring_unused, "a weekly limit about to reset mostly unused".to_string()),
            (s.extra_usage, "possible extra usage".to_string()),
            (s.renewal, format!("renewals {} ahead", plural(s.renewal_days.max(0) as usize, "day", "days"))),
            // Only an account given a `low_balance_usd` can raise this one.
            (s.low_balance && low_balance_set, "a provider's balance below the level you set".to_string()),
        ];
        let on: Vec<String> = kinds.iter().filter(|(on, _)| *on).map(|(_, t)| t.clone()).collect();
        let raised = if on.is_empty() { "Nothing: every kind is switched off.".to_string() } else { capitalised(&on.join(", ")) + "." };
        out.push(("Raised for", raised));
    }
    let path = tilde(config_path);
    out.push(("Change them", format!("Add an \"alerts\" section to {path}. Every field is optional; docs/alerts.md lists them.")));
    out.push(("See them", "drawdown alerts lists the latest. drawdown alerts test sends a sample.".to_string()));
    out
}

fn alerts_block(app: &App, report: &DrawdownReport, w: usize) -> Vec<L> {
    let pal = &app.pal;
    let lw = 14;
    let mut out = section("Alerts", "Notices about your limits and renewals. Set in the config file.", w, pal);
    let low_balance_set = report.accounts.iter().any(|s| s.account.connector.low_balance_usd.is_some());
    for (name, value) in alert_lines(&app.alert_settings, &report.config_path, low_balance_set) {
        for (i, l) in wrap(&value, w.saturating_sub(lw)).into_iter().enumerate() {
            let colour = if name == "See them" || name == "Status" { pal.ink } else { pal.ink2 };
            out.push(
                RowB::new()
                    .cell(if i == 0 { name } else { "" }, lw, pal.fg(pal.ink3))
                    .put(l, pal.fg(colour))
                    .line(),
            );
        }
    }
    out.push(blank());
    out
}

/* --------------------------------------------------------------------- draw */

fn draw(f: &mut Frame, app: &mut App) {
    let pal = app.pal;
    let area = f.area();
    let base = Style::default().fg(pal.ink).bg(pal.ground);
    f.render_widget(Block::default().style(base), area);
    if area.width < 44 || area.height < 10 {
        f.render_widget(Paragraph::new("Make this window larger to see drawdown.").style(base), area);
        return;
    }

    let pad: u16 = if area.width >= 72 { 3 } else { 1 };
    let w = (area.width - 2 * pad).min(168);
    let top: u16 = if area.height >= 28 { 1 } else { 0 };
    let nav = Rect::new(area.x + pad, area.y + top, w, 1);
    let rule = Rect::new(area.x + pad, area.y + top + 1, w, 1);
    let body = Rect::new(area.x + pad, area.y + top + 2, w, area.height - top - 3);
    let foot = Rect::new(area.x + pad, area.y + area.height - 1, w, 1);
    let wu = w as usize;

    // The mark and wordmark and the views on the left, the last reading on the right. The view on
    // show is in ink, with a bar in the level on the rule under it.
    let mut row = RowB::new().put(MARK.to_string(), pal.fg(pal.level)).put(" drawdown", pal.bold(pal.ink)).gap(4);
    let mut current = (0, 0);
    for v in VIEWS {
        let style = if v == app.view {
            current = (row.w, width(v.title()));
            pal.bold(pal.ink)
        } else {
            pal.fg(pal.ink3)
        };
        row = row.put(v.title(), style).gap(3);
    }
    let only = app.filter.map(|p| format!("{} only  ·  ", provider_name(p))).unwrap_or_default();
    let status = if app.refreshing {
        format!("{only}Reading ")
    } else {
        let next = app.interval_secs.saturating_sub(app.last_refresh.elapsed().as_secs());
        match app.updated {
            Some(at) => format!("{only}Read at {}, next in {next}s", at.format("%H:%M")),
            None => format!("{only}Waiting"),
        }
    };
    // On a narrow terminal, fall back to the time alone.
    let short = match (app.refreshing, app.updated) {
        (true, _) => "Reading ".to_string(),
        (false, Some(at)) => at.format("%H:%M").to_string(),
        (false, None) => String::new(),
    };
    let glyph = if app.refreshing { reading_glyph(app.tick) } else { "" };
    for text in [status, short] {
        let tw = width(&text) + width(glyph);
        if row.w + tw + 2 <= wu {
            row = row.to(wu - tw).put(text, pal.fg(pal.ink3)).put(glyph, pal.fg(pal.level));
            break;
        }
    }
    f.render_widget(Paragraph::new(row.line()).style(base), nav);
    let under = RowB::new()
        .put("─".repeat(current.0), pal.fg(pal.rule))
        .put("━".repeat(current.1), pal.fg(pal.level))
        .put("─".repeat(wu.saturating_sub(current.0 + current.1)), pal.fg(pal.rule));
    f.render_widget(Paragraph::new(under.line()).style(base), rule);

    let lines = match app.view {
        View::Overview => overview(app, wu),
        View::Limits => limits_view(app, wu),
        View::Budget => budget_view(app, wu),
        View::Usage => usage_view(app, wu),
        View::Accounts => accounts_view(app, wu),
    };
    let max_scroll = lines.len().saturating_sub(body.height as usize);
    app.scroll = app.scroll.min(max_scroll);
    let more = max_scroll - app.scroll;
    f.render_widget(Paragraph::new(lines).style(base).scroll((app.scroll as u16, 0)), body);

    let mut keys = RowB::new();
    for (key, what) in [("1-5", "view"), ("↑↓", "scroll"), ("f", "filter"), ("r", "read now"), ("?", "keys"), ("q", "quit")] {
        keys = keys.put(key, pal.fg(pal.ink2)).put(format!(" {what}"), pal.fg(pal.ink3)).gap(3);
    }
    if more > 0 {
        for hint in [format!("{} below ↓", plural(more, "line", "lines")), "more ↓".to_string()] {
            if keys.w + width(&hint) <= wu {
                keys = keys.to(wu - width(&hint)).put(hint, pal.fg(pal.ink2));
                break;
            }
        }
    }
    f.render_widget(Paragraph::new(keys.line()).style(base), foot);

    if app.show_help {
        draw_help(f, area, &pal);
    }
}

fn draw_help(f: &mut Frame, area: Rect, pal: &Pal) {
    let keys = [
        ("1 2 3 4 5", "Overview, Limits, Budget, Usage, Accounts"),
        ("Tab  ← →", "Next or previous view"),
        ("↑ ↓  j k", "Scroll a line"),
        ("PgUp PgDn", "Scroll a screen"),
        ("g  G", "Top or bottom"),
        ("f", "Show one provider at a time"),
        ("r", "Read every account again now"),
        ("q  Esc", "Quit"),
    ];
    let (pw, ph) = (60u16.min(area.width - 2), keys.len() as u16 + 4);
    let popup = Rect::new(
        area.x + (area.width - pw) / 2,
        area.y + area.height.saturating_sub(ph) / 2,
        pw,
        ph.min(area.height),
    );
    let mut lines = vec![blank()];
    for (key, what) in keys {
        lines.push(RowB::new().gap(2).cell(key, 12, pal.bold(pal.ink)).put(what, pal.fg(pal.ink2)).line());
    }
    f.render_widget(Clear, popup);
    f.render_widget(
        Paragraph::new(lines).style(Style::default().fg(pal.ink).bg(pal.ground)).block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(pal.fg(pal.rule2))
                .title(sp(" Keys ", pal.bold(pal.ink))),
        ),
        popup,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::QuotaBucket;
    use chrono::{TimeZone, Utc};

    fn bucket(window: &str, remaining: f64, resets_in_ms: Option<i64>, now: i64) -> QuotaBucket {
        QuotaBucket {
            id: "b".into(),
            group: String::new(),
            name: "n".into(),
            window: window.into(),
            remaining_percent: remaining,
            used_percent: 100.0 - remaining,
            resets_at: resets_in_ms.and_then(|ms| Utc.timestamp_millis_opt(now + ms).single()).map(|d| d.to_rfc3339()),
            description: None,
            source: "test".into(),
        }
    }

    #[test]
    fn window_lengths_parse() {
        assert_eq!(win_ms("5h"), Some(5 * 3_600_000));
        assert_eq!(win_ms("Weekly"), Some(7 * 86_400_000));
        assert_eq!(win_ms("3d"), Some(3 * 86_400_000));
        assert_eq!(win_ms("soon"), None);
    }

    #[test]
    fn pace_and_status_follow_the_web_rules() {
        let now = 1_800_000_000_000;
        // Half the window gone with 20% left: on course to run out early.
        let b = bucket("5h", 20.0, Some(150 * 60_000), now);
        let p = pace_of(&b, now).unwrap();
        assert!(matches!(p.kind, PaceKind::Short { .. }));
        assert_eq!(status_of(&b, Some(&p)), Status::Warn);
        // Nothing left is spent whatever the clock says.
        let b = bucket("weekly", 0.0, Some(3_600_000), now);
        assert_eq!(status_of(&b, pace_of(&b, now).as_ref()), Status::Spent);
        // No reset time means no pace.
        assert!(pace_of(&bucket("weekly", 80.0, None, now), now).is_none());
    }

    #[test]
    fn text_helpers() {
        assert_eq!(usd(16274.4), "$16,274");
        assert_eq!(usd(12.5), "$12.50");
        assert_eq!(usd(200.0), "$200");
        assert_eq!(countdown(2 * 3_600_000 + 5 * 60_000), "2h 05m");
        assert_eq!(ordinal(11), "11th");
        assert_eq!(ordinal(22), "22nd");
        assert_eq!(clip("Antigravity", 6), "Antig…");
        assert_eq!(wrap("one two three", 8), vec!["one two", "three"]);
    }

    /* ------------------------------------------------- the sections added for the new data */

    use crate::alerts::AlertKind;
    use crate::model::{MonthUsage, ProjectUsage, UsageSlice};
    use crate::route::tests::{account, bucket as rbucket, report, H, NOW};
    use crate::windows::AccountWaste;

    fn text(lines: &[L]) -> Vec<String> {
        lines.iter().map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect()).collect()
    }

    fn pal() -> Pal {
        Pal::detect()
    }

    #[test]
    fn columns_go_least_important_first_and_names_keep_their_room() {
        // (width, rank): tokens, dollars, turns, share
        let cols = [(12, 1), (14, 0), (10, 3), (8, 2)];
        assert_eq!(table_fit(120, 20, 36, &cols), (36, vec![true, true, true, true]));
        // 20 + 14 + 12 + 8 = 54: turns goes first.
        assert_eq!(table_fit(60, 20, 36, &cols), (26, vec![true, true, false, true]));
        // Then share, then tokens; dollars stay longest.
        assert_eq!(table_fit(50, 20, 36, &cols), (24, vec![true, true, false, false]));
        assert_eq!(table_fit(36, 20, 36, &cols), (22, vec![false, true, false, false]));
        // A narrower, less important column does not jump the queue.
        assert_eq!(table_fit(47, 20, 36, &[(14, 0), (20, 1), (5, 2)]), (33, vec![true, false, false]));

        // Wide enough for every column: the names line up with the tables above.
        assert_eq!(name_span(164, 25, 36, 120), (36, 36));
        // Not wide enough: names take what the longest needs.
        assert_eq!(name_span(114, 25, 36, 100), (27, 27));
        // Narrow: names give way to the figures, but not below 18.
        assert_eq!(name_span(78, 25, 26, 100), (18, 26));
        assert_eq!(name_span(48, 6, 18, 100), (14, 14));
    }

    #[test]
    fn rows_beyond_the_top_say_how_many_and_where_the_rest_are() {
        assert_eq!(more_text(105, "project", "projects"), "105 more projects. All of them:");
        assert_eq!(more_text(1, "session", "sessions"), "1 more session. All of them:");
        let p = pal();
        assert!(more_line(0, "project", "projects", "drawdown projects", 80, &p).is_empty());
        // The command is never cut: it moves to its own line instead.
        let narrow = text(&more_line(105, "project", "projects", "drawdown projects", 40, &p));
        assert_eq!(narrow, vec!["105 more projects. All of them:", "drawdown projects"]);
        let wide = text(&more_line(105, "project", "projects", "drawdown projects", 80, &p));
        assert_eq!(wide, vec!["105 more projects. All of them: drawdown projects"]);
    }

    #[test]
    fn account_names_fit_whole_then_count_the_rest() {
        let names: Vec<String> = ["Shared Claude usage pool", "Work", "Codex Plus"].map(String::from).to_vec();
        assert_eq!(names_fit(&names, 60), "Shared Claude usage pool, Work, Codex Plus");
        assert_eq!(names_fit(&names, 40), "Shared Claude usage pool, Work +1");
        assert_eq!(names_fit(&names, 27), "Shared Claude usage pool +2");
        assert_eq!(names_fit(&names, 16), "Shared Claud… +2");
        assert_eq!(names_fit(&[], 16), "");
    }

    #[test]
    fn alert_bodies_keep_whole_sentences_or_none() {
        let body = "At this pace it runs out on Fri at 02:27, 4d 11h before it resets. 24% left now.";
        assert_eq!(sentences_fit(body, 200), body);
        assert_eq!(sentences_fit(body, 70), "At this pace it runs out on Fri at 02:27, 4d 11h before it resets.");
        assert_eq!(sentences_fit(body, 40), "");
    }

    fn short_report() -> DrawdownReport {
        // C1 is nearly spent; C2, on the same provider, has room and resets in six hours; X1 on
        // Codex resets in an hour untouched, so routing prefers it.
        let mut r = report(vec![
            account("c1", Provider::Claude, vec![rbucket("claude-7d", "Claude", "weekly", 5.0, Some(48 * H))]),
            account("c2", Provider::Claude, vec![rbucket("claude-7d", "Claude", "weekly", 60.0, Some(6 * H))]),
            account("x1", Provider::Codex, vec![rbucket("codex-primary", "Codex", "weekly", 100.0, Some(H))]),
        ]);
        r.routing = Some(crate::route::plan(&r, None, NOW));
        r
    }

    #[test]
    fn the_routing_line_is_told_apart_from_the_verdicts_swap() {
        let r = short_report();
        let v = verdict(Some(&r), None, NOW);
        assert!(v.sub.ends_with(" C2 has at least 60% left: drawdown run c2"), "{}", v.sub);
        let next = next_lines(&r, &v.sub, None);
        assert!(!next.sub.contains("drawdown run"), "{}", next.sub);
        assert_eq!(
            next.lines,
            vec![
                ("Within Claude, C2 has at least 60% left:".to_string(), "drawdown run c2".to_string()),
                ("Overall, X1 has the most room for the time left:".to_string(), "drawdown run x1".to_string()),
            ]
        );
    }

    #[test]
    fn the_routing_line_is_not_repeated_when_it_agrees_with_the_verdict() {
        let mut r = report(vec![
            account("c1", Provider::Claude, vec![rbucket("claude-7d", "Claude", "weekly", 5.0, Some(48 * H))]),
            account("c2", Provider::Claude, vec![rbucket("claude-7d", "Claude", "weekly", 60.0, Some(6 * H))]),
        ]);
        r.routing = Some(crate::route::plan(&r, None, NOW));
        let v = verdict(Some(&r), None, NOW);
        let next = next_lines(&r, &v.sub, None);
        assert_eq!(next.lines, vec![("C2 has at least 60% left:".to_string(), "drawdown run c2".to_string())]);
    }

    #[test]
    fn the_routing_line_without_a_swap_and_with_one_provider_shown() {
        let mut r = report(vec![
            account("c1", Provider::Claude, vec![rbucket("claude-7d", "Claude", "weekly", 90.0, Some(140 * H))]),
            account("x1", Provider::Codex, vec![rbucket("codex-primary", "Codex", "weekly", 100.0, Some(H))]),
        ]);
        r.routing = Some(crate::route::plan(&r, None, NOW));
        let next = next_lines(&r, "The tightest limit is C1 weekly at 90%.", None);
        assert_eq!(next.sub, "The tightest limit is C1 weekly at 90%.");
        assert_eq!(
            next.lines,
            vec![("Overall, X1 has the most room for the time left:".to_string(), "drawdown run x1".to_string())]
        );
        // One Claude account: nothing to choose between.
        assert!(next_lines(&r, "", Some(Provider::Claude)).lines.is_empty());
        // No routing in the report: nothing said.
        r.routing = None;
        assert!(next_lines(&r, "", None).lines.is_empty());
    }

    #[test]
    fn split_command_keeps_the_colon_with_the_words() {
        assert_eq!(
            split_command("Work has at least 71% left: drawdown run claude-2"),
            ("Work has at least 71% left:".to_string(), "drawdown run claude-2".to_string())
        );
        assert_eq!(split_command("No account has room."), ("No account has room.".to_string(), String::new()));
    }

    fn alert(at: i64, account: &str) -> AlertRecord {
        AlertRecord {
            at: Utc.timestamp_millis_opt(at).single().unwrap().to_rfc3339(),
            kind: AlertKind::Low,
            account_id: account.into(),
            bucket_id: None,
            title: "t".into(),
            body: "b".into(),
            remaining_pct: None,
            resets_at: None,
            shown: true,
            held: None,
        }
    }

    #[test]
    fn recent_alerts_are_the_last_day_newest_first_and_follow_the_filter() {
        let mut r = short_report();
        r.alerts = vec![alert(NOW - 30 * H, "c1"), alert(NOW - 2 * H, "c1"), alert(NOW - H, "x1")];
        let all = alerts_today(&r, None, NOW);
        assert_eq!(all.iter().map(|a| a.account_id.as_str()).collect::<Vec<_>>(), vec!["x1", "c1"]);
        let claude = alerts_today(&r, Some(Provider::Claude), NOW);
        assert_eq!(claude.len(), 1);
        assert_eq!(claude[0].account_id, "c1");
        // None in the last day: the Overview shows nothing at all.
        r.alerts = vec![alert(NOW - 30 * H, "c1")];
        assert!(alerts_today(&r, None, NOW).is_empty());
    }

    #[test]
    fn short_times_get_longer_with_age() {
        let noon = Local.with_ymd_and_hms(2026, 12, 10, 12, 0, 0).single().unwrap().timestamp_millis();
        assert_eq!(short_time(noon - 3 * H, noon), "09:00");
        assert_eq!(short_time(noon - 48 * H, noon), "Tue 12:00");
        assert_eq!(short_time(noon - 10 * 24 * H, noon), "30 Nov");
    }

    fn window(unused: Option<f64>, dry: Option<f64>, at_least: bool, mid: bool) -> WindowRecord {
        WindowRecord {
            account_id: "a".into(),
            bucket_id: "claude-7d".into(),
            window: Some("weekly".into()),
            all_models: true,
            start_at: None,
            reset_at: "2026-12-09T23:00:00Z".into(),
            reset_exact: true,
            reset_within_min: None,
            unused_pct: unused,
            last_reading_min_before_reset: 1.0,
            ran_dry: if dry.is_some() { Some(true) } else { unused.map(|_| false) },
            zero_at: None,
            hours_at_zero: dry,
            hours_at_zero_at_least: at_least,
            readings: 10,
            first_reading_at: "2026-12-09T17:00:00Z".into(),
            coverage_pct: Some(3.5),
            started_mid_window: mid,
        }
    }

    #[test]
    fn past_windows_say_what_the_readings_cannot_vouch_for() {
        let n = |w: WindowRecord| past_note(&Past::Closed(&w), NOW);
        assert_eq!(n(window(Some(0.0), Some(5.92), true, true)), "at least 5h 55m at zero");
        assert_eq!(n(window(Some(0.0), Some(2.5), false, false)), "2h 30m at zero");
        assert_eq!(n(window(None, None, false, false)), "no reading near reset");
        assert_eq!(n(window(Some(49.0), None, false, true)), "from mid-window");
        assert_eq!(n(window(Some(49.0), None, false, false)), "");
        let dry = Past::Dry { since: NOW - 25 * H, before_readings: true };
        assert_eq!(past_note(&dry, NOW), "at least 1d 1h at zero");
        let dry = Past::Dry { since: NOW - 3 * H, before_readings: false };
        assert_eq!(past_note(&dry, NOW), "3h 00m at zero so far");

        assert_eq!(short_limit_name("Fable weekly on Home", "Home"), "Fable weekly");
        assert_eq!(short_limit_name("Home weekly", "Home"), "Weekly");
        assert_eq!(short_limit_name("Gemini 5-hour on Studio / Antigravity", "Studio / Antigravity"), "Gemini 5-hour");

        // As many windows as fit, meters 6 to 12 wide.
        assert_eq!(past_fit(3, 117, 3), (3, 12));
        assert_eq!(past_fit(3, 48, 3), (2, 6));
        assert_eq!(past_fit(3, 30, 3), (1, 12));
        assert_eq!(past_fit(1, 10, 3), (1, 6));
    }

    fn waste_account(id: &str, provider: Provider, t: WasteTotals) -> AccountWaste {
        AccountWaste {
            account_id: id.into(),
            label: id.to_uppercase(),
            provider,
            monthly_price_usd: Some(200.0),
            totals: t,
            note: None,
        }
    }

    #[test]
    fn waste_totals_add_up_one_providers_accounts() {
        let a = WasteTotals {
            weekly_windows: 1,
            avg_unused_weekly_pct: Some(40.0),
            hours_at_zero: 2.0,
            model_hours_at_zero: 0.0,
            hours_at_zero_at_least: false,
            est_unused_usd: Some(18.46),
        };
        let b = WasteTotals {
            weekly_windows: 3,
            avg_unused_weekly_pct: Some(20.0),
            hours_at_zero: 1.0,
            model_hours_at_zero: 5.0,
            hours_at_zero_at_least: true,
            est_unused_usd: Some(27.69),
        };
        let s = WasteSummary {
            days: 30,
            since: String::new(),
            overall: WasteTotals { weekly_windows: 9, ..Default::default() },
            accounts: vec![
                waste_account("a", Provider::Claude, a),
                waste_account("b", Provider::Claude, b),
                waste_account("x", Provider::Codex, WasteTotals::default()),
            ],
            limits: vec![],
            method: String::new(),
        };
        // Every account shown: the summary's own totals.
        let (all, priced, n) = waste_totals(&s, None);
        assert_eq!((all.weekly_windows, priced, n), (9, 2, 3));
        let (t, priced, n) = waste_totals(&s, Some(Provider::Claude));
        assert_eq!((t.weekly_windows, priced, n), (4, 2, 2));
        // Weighted by resets: (40 + 3 × 20) / 4.
        assert_eq!(t.avg_unused_weekly_pct, Some(25.0));
        assert_eq!((t.hours_at_zero, t.model_hours_at_zero, t.hours_at_zero_at_least), (3.0, 5.0, true));
        assert!((t.est_unused_usd.unwrap() - 46.15).abs() < 1e-9);
        let (t, priced, _) = waste_totals(&s, Some(Provider::Codex));
        assert_eq!((t.avg_unused_weekly_pct, t.est_unused_usd, priced), (None, None, 0));
    }

    #[test]
    fn waste_figures_are_left_out_rather_than_shown_as_zero() {
        let facts = waste_facts(&WasteTotals::default(), 0, 3);
        assert_eq!(facts[0].1, "");
        assert!(facts[0].2.starts_with("No weekly limit on all models has reset"));
        assert_eq!(facts[1].1, "None");
        assert_eq!(facts[1].2, "No limit on all models reached zero.");
        assert_eq!(facts[2].1, "");

        let t = WasteTotals {
            weekly_windows: 1,
            avg_unused_weekly_pct: Some(49.0),
            hours_at_zero: 0.0,
            model_hours_at_zero: 29.89,
            hours_at_zero_at_least: true,
            est_unused_usd: Some(22.62),
        };
        let facts = waste_facts(&t, 1, 5);
        assert_eq!(facts[0].1, "49%");
        assert!(facts[0].2.ends_with("averaged over 1 reset."));
        assert!(facts[1].2.contains("sat at zero for at least 1d 5h while its account still worked"));
        assert_eq!(facts[2].0, "Unused weekly capacity, estimated");
        assert_eq!(facts[2].1, "About $23");
        assert!(facts[2].2.ends_with("From 1 of 5 accounts; drawdown waste says why."));
    }

    fn slice(id: &str, tokens: u64, usd: f64) -> UsageSlice {
        UsageSlice { id: id.into(), label: id.into(), total_tokens: tokens, turns: tokens / 10, api_rate_usd: usd }
    }

    #[test]
    fn projects_under_a_filter_show_that_providers_part() {
        let mut r = short_report();
        r.breakdown.projects = vec![
            ProjectUsage {
                name: "big".into(),
                total_tokens: 1000,
                turns: 100,
                api_rate_usd: 90.0,
                share_pct: 90.0,
                last_active: "2026-12-09T23:00:00Z".into(),
                by_provider: vec![slice("claude", 900, 80.0), slice("codex", 100, 10.0)],
                by_account: vec![slice("c1", 900, 80.0), slice("x1", 100, 10.0)],
                ..Default::default()
            },
            ProjectUsage {
                name: "small".into(),
                total_tokens: 100,
                turns: 10,
                api_rate_usd: 10.0,
                share_pct: 10.0,
                last_active: "2026-12-08T23:00:00Z".into(),
                by_provider: vec![slice("codex", 100, 10.0)],
                by_account: vec![slice("x1", 100, 10.0)],
                ..Default::default()
            },
        ];
        let all = project_rows(&r, None);
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].share, 90.0);
        assert!(all[0].last.is_some());
        assert_eq!(all[0].accounts, vec!["c1", "x1"]);

        let codex = project_rows(&r, Some(Provider::Codex));
        assert_eq!(codex.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(), vec!["big", "small"]);
        assert_eq!((codex[0].tokens, codex[0].usd, codex[0].share), (100, 10.0, 50.0));
        assert_eq!(codex[0].accounts, vec!["x1"]);
        // The project's last turn may have been on another provider, so it is not shown.
        assert_eq!(codex[0].last, None);
        assert_eq!(project_rows(&r, Some(Provider::Agy)), vec![]);
    }

    fn month(m: &str, parts: Vec<UsageSlice>) -> MonthUsage {
        MonthUsage {
            month: m.into(),
            total_tokens: parts.iter().map(|s| s.total_tokens).sum(),
            turns: parts.iter().map(|s| s.turns).sum(),
            api_rate_usd: parts.iter().map(|s| s.api_rate_usd).sum(),
            by_provider: parts,
            usage_charges: None,
        }
    }

    #[test]
    fn months_run_without_gaps_from_the_first_with_usage() {
        let ledger = LedgerTotals {
            by_month: vec![
                month("2026-11", vec![slice("codex", 100, 1.0)]),
                month("2027-01", vec![slice("claude", 300, 3.0)]),
                month("2027-02", vec![slice("claude", 200, 2.0), slice("codex", 50, 0.5)]),
            ],
            ..Default::default()
        };
        let all = month_rows(&ledger, None);
        assert_eq!(
            all.iter().map(|m| (m.month.as_str(), m.tokens)).collect::<Vec<_>>(),
            vec![("2026-11", 100), ("2026-12", 0), ("2027-01", 300), ("2027-02", 250)]
        );
        // Claude's history starts at its first month.
        let claude = month_rows(&ledger, Some(Provider::Claude));
        assert_eq!(claude.iter().map(|m| (m.month.as_str(), m.tokens)).collect::<Vec<_>>(), vec![("2027-01", 300), ("2027-02", 200)]);
        assert!(month_rows(&LedgerTotals::default(), None).is_empty());

        assert_eq!(month_label("2026-11", true), "Nov 2026");
        assert_eq!(month_label("2026-12", false), "Dec");
        assert_eq!(month_label("2027-01", false), "Jan 2027");
    }

    #[test]
    fn thin_data_gets_one_calm_line_not_a_table() {
        let app = app_with(report(vec![]), None);
        let r = app.report.as_ref().unwrap();
        for (lines, says) in [
            (by_project(&app, r, 100, NOW), "No usage recorded in a project folder in the last 30 days."),
            (by_session(&app, r, 100, NOW), "No sessions recorded in the last 7 days."),
            (by_month(&app, r, 100), "No usage recorded yet."),
            (past_windows(&app, r, 100, NOW), "No window has reset since drawdown began recording."),
        ] {
            let t = text(&lines);
            // Rule, title, blank, the line, blank: no heading row, no hairline, no dashes.
            assert_eq!(t.len(), 5, "{t:?}");
            assert!(t[3].starts_with(says), "{t:?}");
            assert!(!t.iter().any(|l| l.contains('—') || l.starts_with('─')), "{t:?}");
        }
        assert!(recent_alerts(&app, r, 100, NOW).is_empty());

        // One month in the ledger: a sentence, not a chart of one column.
        let mut r1 = report(vec![]);
        r1.breakdown.ledger = Some(LedgerTotals {
            by_month: vec![month("2026-12", vec![slice("claude", 2_000_000, 1.5)])],
            ..Default::default()
        });
        let t = text(&by_month(&app, &r1, 100));
        assert_eq!(t.len(), 5, "{t:?}");
        assert_eq!(t[3], "Only Dec 2026 so far: 2.00M tokens, $1.50 at API rates. Earlier months appear here as they pass.");
    }

    #[test]
    fn alert_settings_read_back_in_plain_words() {
        let on = alert_lines(&AlertSettings::default(), "/home/u/.config/drawdown/config.json", false);
        assert_eq!(on[0], ("Status", "On. Each is shown as a desktop notification and logged.".to_string()));
        assert!(on[1].1.starts_with("Running out early, low at 25% and 10%, spent,"));
        assert!(on[1].1.ends_with("renewals 3 days ahead."));
        assert_eq!(on[2].0, "Change them");

        let quiet = AlertSettings {
            quiet_hours: Some(crate::alerts::QuietHours { start: "22:00".into(), end: "08:00".into() }),
            refilled: false,
            renewal: false,
            ..AlertSettings::default()
        };
        let l = alert_lines(&quiet, "c", false);
        assert!(l[0].1.ends_with("From 22:00 to 08:00 they are logged, not shown."));
        assert!(!l[1].1.contains("refilled") && !l[1].1.contains("renewals"));

        let logged = AlertSettings { desktop: false, ..AlertSettings::default() };
        assert_eq!(alert_lines(&logged, "c", false)[0].1, "On, but only logged: desktop notifications are off.");

        let off = AlertSettings { enabled: false, ..AlertSettings::default() };
        let l = alert_lines(&off, "c", false);
        assert_eq!(l[0], ("Status", "Off. None are raised or logged.".to_string()));
        assert_eq!(l.len(), 3);
    }

    /* ---------------------------- records, api and local accounts, what providers said */

    use crate::model::{CostBasis, TokenMetrics};
    use serde_json::json;

    fn app_with(r: DrawdownReport, filter: Option<Provider>) -> App {
        App {
            report: Some(r),
            history: Vec::new(),
            alert_settings: AlertSettings::default(),
            said: Said::default(),
            view: View::Usage,
            filter,
            scroll: 0,
            show_help: false,
            refreshing: false,
            last_refresh: Instant::now(),
            updated: None,
            interval_secs: 60,
            tick: 0,
            pal: Pal::truecolor(),
        }
    }

    fn metrics(tokens: u64, turns: u64, usd: f64, cost: Option<CostBasis>) -> TokenMetrics {
        TokenMetrics {
            input_tokens: tokens / 2,
            output_tokens: tokens / 10,
            cache_read_tokens: tokens - tokens / 2 - tokens / 10,
            total_tokens: tokens,
            turns,
            estimated_api_value_usd: usd,
            cost,
            ..Default::default()
        }
    }

    /// An `api` or `local` account as the raw log sources report it.
    fn metered(id: &str, provider: Provider, label: &str, rules: serde_json::Value, month: TokenMetrics) -> AccountSnapshot {
        let mut s = account(id, provider, vec![]);
        s.account.label = label.into();
        s.account.rules = serde_json::from_value(rules).unwrap();
        s.auth_status = crate::model::AuthStatus::LocalOnly;
        s.detected_plan = Some(if provider == Provider::Local { "Local models".into() } else { "API usage".into() });
        s.usage.month_to_date = month.clone();
        s.usage.last_30d = month;
        s
    }

    fn basis() -> CostBasis {
        CostBasis {
            logged_usd: 41.2,
            logged_turns: 380,
            configured_usd: 0.0,
            configured_turns: 0,
            list_usd: 3.1,
            list_turns: 12,
            unpriced_turns: 12,
        }
    }

    fn records_fixture() -> Records {
        serde_json::from_value(json!({
            "version": 1, "as_of": "2026-12-10T19:30:00Z", "today": "2026-12-10", "first_day": "2026-03-03",
            "entries": [
                { "event": "output_day", "title": "Most output in a day", "unit": "tokens", "value": 4812300,
                  "start": "2026-11-17", "end": "2026-11-17", "class": null, "providers": ["claude", "codex"], "turns": 3904,
                  "today": { "value": 1204551, "turns": 1187, "rank": 2 } },
                { "event": "output_month", "title": "Most output in a month", "unit": "tokens", "value": 58003442,
                  "start": "2026-12-01", "end": "2026-12-10", "class": null, "providers": ["api", "claude"], "turns": 41876 },
                { "event": "value_day", "title": "Biggest day at API rates", "unit": "usd", "value": 412.37,
                  "start": "2026-12-10", "end": "2026-12-10", "class": null, "providers": ["claude"], "turns": 1187,
                  "today": { "value": 412.37, "turns": 1187, "rank": 1 } },
                { "event": "streak_days", "title": "Longest streak", "unit": "days", "value": 26,
                  "start": "2026-11-09", "end": "2026-12-04", "class": null, "providers": ["agy", "claude", "codex"], "turns": 52317,
                  "current": { "value": 3, "start": "2026-12-08", "end": "2026-12-10", "turns": 1500 } },
                { "event": "return_month", "title": "Best return on a plan", "unit": "ratio", "value": 3.25,
                  "start": "2026-11-01", "end": "2026-11-30", "class": "to-200", "providers": ["claude"], "turns": 41000 },
                { "event": "local_output_day", "title": "Most output from your own hardware in a day", "unit": "tokens", "value": 1780212,
                  "start": "2026-08-26", "end": "2026-08-26", "class": null, "providers": ["local"], "turns": 2072,
                  "today": { "value": 0, "turns": 0 } }
            ],
            "absent": [
                { "event": "quota_used", "reason": "It needs four weekly windows in a row on one account, each with the share left at its reset known; the most drawdown has recorded on one account so far is 1." }
            ]
        }))
        .unwrap()
    }

    fn rollup(p: Provider, tokens: u64, paid: f64, worth: f64) -> crate::model::ProviderRollup {
        serde_json::from_value(json!({
            "provider": p, "display_name": p.display_name(), "account_count": 1, "live_count": 0,
            "monthly_cost_usd": paid, "projected_monthly_spend_usd": paid, "usd_credits_remaining": 0.0,
            "non_usd_credits_remaining": 0.0, "tokens_today": 0, "tokens_7d": tokens, "tokens_mtd": tokens,
            "tokens_30d": tokens, "api_equiv_30d_usd": worth, "api_equiv_mtd_usd": worth,
            "actual_spend_30d_usd": paid
        }))
        .unwrap()
    }

    /// A Claude subscription, an OpenRouter account with charged and list-priced usage, a
    /// Fireworks account, a rig at home, unassigned turns, records, two sources, and what the
    /// providers said. Invented names throughout.
    fn rich() -> (DrawdownReport, Said) {
        let mut c1 = account("c1", Provider::Claude, vec![rbucket("claude-7d", "Claude", "weekly", 60.0, Some(6 * H))]);
        c1.effective_monthly_cost_usd = 200.0;
        c1.usage.last_30d = metrics(9_000_000, 900, 310.0, None);
        let or = metered("or", Provider::Api, "OpenRouter", json!({"service": "openrouter"}), metrics(2_400_000, 404, 44.3, Some(basis())));
        let fw = metered("fw", Provider::Api, "Fireworks", json!({"service": "fireworks"}), TokenMetrics::default());
        let mut rig = metered("rig", Provider::Local, "Rig at home", json!({"match": {"source": "harness", "provider": "home-server"}}), metrics(1_100_000, 77, 0.0, None));
        rig.effective_monthly_cost_usd = 25.0;
        rig.usage.by_model_30d.insert("local-model-q4".into(), metrics(1_100_000, 77, 0.0, None));
        let mut un = metered(crate::sources::UNASSIGNED_ID, Provider::Api, "Unassigned usage", json!({}), metrics(300_000, 41, 0.0, None));
        un.hint = Some("Turns from raw log sources that no api or local account claims.".into());
        let mut r = report(vec![c1, or, fw, rig, un]);
        let p = &mut r.totals.projection;
        p.fixed_monthly_subscriptions_usd = 225.0;
        p.projected_variable_overage_usd = 38.44;
        p.projected_monthly_spend_usd = 263.44;
        p.usage_charges_mtd_usd = 12.4;
        p.usage_charges_projected_usd = 38.44;
        p.usage_charges_basis = Some(CostBasis { logged_usd: 11.2, logged_turns: 120, list_usd: 1.2, list_turns: 4, ..Default::default() });
        r.totals.by_provider = vec![
            rollup(Provider::Claude, 9_000_000, 200.0, 310.0),
            rollup(Provider::Codex, 0, 0.0, 0.0),
            rollup(Provider::Api, 2_400_000, 44.3, 44.3),
            rollup(Provider::Local, 1_100_000, 25.0, 0.0),
        ];
        r.records = Some(records_fixture());
        r.sources = vec![
            SourceStatus {
                name: "harness".into(),
                path: "/home/u/logs/harness".into(),
                files: 12,
                files_read: 2,
                turns_added: 140,
                skipped: [(crate::sources::SKIP_ZERO.to_string(), 12), (crate::sources::SKIP_NO_CHANGE.to_string(), 3)].into(),
                warnings: vec!["harness: \"map\" names fields drawdown does not read (tokns).".into()],
                ..Default::default()
            },
            SourceStatus { name: "inbox".into(), path: "/home/u/.local/share/drawdown/inbox".into(), ..Default::default() },
        ];
        let said = Said {
            accounts: [
                (
                    "or".to_string(),
                    Reported {
                        source: "openrouter".into(),
                        fetched_at: "2026-11-29T23:00:00Z".into(),
                        balance_usd: Some(41.27),
                        spend_usd: Some(58.73),
                        spend_period: Some("month".into()),
                        spend_since: Some("2026-11-01".into()),
                        logs_usd: Some(55.1),
                        unattributed_usd: Some(3.63),
                        ..Default::default()
                    },
                ),
                (
                    "fw".to_string(),
                    Reported {
                        source: "fireworks".into(),
                        fetched_at: "2026-11-29T23:00:00Z".into(),
                        error: Some("FIREWORKS_KEY is not set, so drawdown could not ask Fireworks.".into()),
                        ..Default::default()
                    },
                ),
                (
                    "rig".to_string(),
                    Reported {
                        source: "metrics".into(),
                        fetched_at: "2026-11-29T23:00:00Z".into(),
                        served_tokens: Some(1_250_000),
                        served_since: Some("2026-11-27T09:00:00Z".into()),
                        logs_tokens: Some(1_100_000),
                        unattributed_tokens: Some(150_000),
                        ..Default::default()
                    },
                ),
            ]
            .into(),
            charges_usd: Some(13.2),
        };
        (r, said)
    }

    #[test]
    fn api_dollars_say_what_they_rest_on() {
        assert_eq!(basis_text(&basis()), "$41.20 charged, $3.10 at list price, 12 turns with no price");
        let one = CostBasis { configured_usd: 0.004, configured_turns: 1, unpriced_turns: 1, ..Default::default() };
        assert_eq!(basis_text(&one), "under $0.01 at the account's own price, 1 turn with no price");
        assert_eq!(basis_text(&CostBasis::default()), "");
        let (r, _) = rich();
        // The two API accounts' last 30 days, added up; the unassigned turns have no basis.
        let b = api_basis(&r, |u| &u.last_30d).unwrap();
        assert_eq!((b.logged_turns, b.list_turns, b.unpriced_turns), (380, 12, 12));
        assert!(api_basis(&report(vec![]), |u| &u.last_30d).is_none());
    }

    #[test]
    fn what_a_provider_said_reads_in_plain_words() {
        let (_, said) = rich();
        let or = reported_lines(&said.accounts["or"], NOW);
        assert_eq!(or[0].0, "Balance");
        assert!(or[0].1.starts_with("$41.27 left with OpenRouter, at "), "{}", or[0].1);
        assert_eq!(
            or[1],
            ("Spent", "$58.73 this month by OpenRouter's count. The logs account for $55.10; $3.63 is not in them.".to_string())
        );
        // An error is the one sentence, and no figure.
        assert_eq!(
            reported_lines(&said.accounts["fw"], NOW),
            vec![("Provider", "FIREWORKS_KEY is not set, so drawdown could not ask Fireworks.".to_string())]
        );
        let rig = reported_lines(&said.accounts["rig"], NOW);
        assert_eq!(rig.len(), 1);
        assert_eq!(rig[0].0, "Served");
        assert!(rig[0].1.starts_with("1.25M tokens since "), "{}", rig[0].1);
        assert!(rig[0].1.ends_with("by the server's count. The logs account for 1.10M; 150.0K are not in them."), "{}", rig[0].1);

        // All of it in the logs; a figure for the account's whole life; nothing known but the source.
        let all = Reported {
            source: "venice".into(),
            spend_usd: Some(10.0),
            spend_period: Some("lifetime".into()),
            logs_usd: Some(10.0),
            unattributed_usd: Some(0.0),
            ..Default::default()
        };
        assert_eq!(
            reported_lines(&all, NOW),
            vec![("Spent", "$10 since the account began by Venice's count. The logs account for all of it, $10.".to_string())]
        );
        assert!(reported_lines(&Reported { source: "openrouter".into(), ..Default::default() }, NOW).is_empty());
        let down = Reported { source: "metrics".into(), error: Some("The server did not answer.".into()), ..Default::default() };
        assert_eq!(reported_lines(&down, NOW)[0].0, "Server");
    }

    #[test]
    fn what_providers_said_is_read_by_its_json_shape() {
        let snap = json!({
            "account": {"id": "or"},
            "reported": { "source": "openrouter", "fetched_at": "2026-12-10T18:00:00Z", "balance_usd": 41.27 }
        });
        let r = reported_in(&snap).unwrap();
        assert_eq!((r.source.as_str(), r.balance_usd, r.spend_usd), ("openrouter", Some(41.27), None));
        assert!(reported_in(&json!({"account": {"id": "c1"}})).is_none());
        // Until the report carries the field, nothing is said and nothing is shown.
        let (r, _) = rich();
        assert_eq!(said_of(&r), Said::default());
    }

    #[test]
    fn records_say_when_they_were_set_and_how_today_stands() {
        let r = records_fixture();
        let e = |id: &str| r.entries.iter().find(|e| e.event == id).unwrap();
        assert_eq!(record_title(e("return_month")), "Best return on a plan up to $200");
        assert_eq!(record_title(e("output_day")), "Most output in a day");
        // A month still running says so.
        assert_eq!(record_period(e("output_month"), &r.today), "1–10 Dec 2026, so far");
        assert_eq!(record_period(e("output_month"), "2026-12-31"), "1–10 Dec 2026");
        assert_eq!(record_period(e("output_day"), &r.today), "Tue 17 Nov 2026");
        assert_eq!(record_providers(&e("streak_days").providers), "Antigravity, Claude, Codex");
        assert_eq!(record_providers(&e("output_month").providers), "API, Claude");

        assert_eq!(record_now(e("output_day")).as_deref(), Some("Today 1,204,551 tokens, your 2nd biggest day"));
        assert_eq!(record_now(e("value_day")).as_deref(), Some("Today, your biggest day yet"));
        assert_eq!(record_now(e("streak_days")).as_deref(), Some("Current streak 3 days"));
        // Nothing today on your own hardware: nothing said.
        assert_eq!(record_now(e("local_output_day")), None);

        // The Overview's line: the day events where today is in the top three, biggest first in
        // the order of the events.
        let parts = today_parts(&r);
        assert_eq!(
            parts,
            vec![
                ("1,204,551 tokens".to_string(), "of output, your 2nd biggest day".to_string()),
                ("$412.37".to_string(), "at API rates, your biggest day yet".to_string()),
            ]
        );
        let line = text(&today_line(&r, 200, &Pal::truecolor()));
        assert_eq!(
            line,
            vec!["Today so far: 1,204,551 tokens of output, your 2nd biggest day; $412.37 at API rates, your biggest day yet."]
        );
        // Fourth biggest is not news.
        let mut fourth = records_fixture();
        for e in &mut fourth.entries {
            if let Some(t) = e.today.as_mut() {
                t.rank = t.rank.map(|_| 4);
            }
        }
        assert!(today_parts(&fourth).is_empty());
    }

    #[test]
    fn the_records_section_gives_figures_presence_and_absences_one_quiet_line() {
        let (r, _) = rich();
        let app = app_with(r, None);
        let r = app.report.as_ref().unwrap();
        for w in [170, 120, 84, 50] {
            let lines = records_section(&app, r, w);
            let t = text(&lines);
            assert!(t.iter().all(|l| width(l) <= w), "{w}: {t:#?}");
            assert!(t[1].starts_with("Records"), "{w}: {t:#?}");
            assert!(t.iter().any(|l| l.contains("4,812,300 tokens")), "{w}");
            assert!(t.iter().any(|l| l.contains("3.25x the plan price")), "{w}");
            assert!(t.iter().any(|l| l.contains("Most of a weekly limit used")), "{w}");
            assert!(t.iter().any(|l| l.contains("None yet. It needs four weekly windows")), "{w}");
            // The figure is in the headline blocks' bold.
            let figure = lines.iter().flat_map(|l| l.spans.iter()).find(|s| s.content.contains("4,812,300 tokens")).unwrap();
            assert!(figure.style.add_modifier.contains(Modifier::BOLD));
        }
        // Wide: each record on one line, with how today stands at its end.
        let t = text(&records_section(&app, r, 170));
        let day = t.iter().find(|l| l.starts_with("Most output in a day")).unwrap();
        assert!(day.contains("Tue 17 Nov 2026") && day.contains("Claude, Codex") && day.ends_with("Today 1,204,551 tokens, your 2nd biggest day"), "{day}");

        // No records yet: one calm line, not ten.
        let mut none = report(vec![]);
        none.records = Some(Records { entries: vec![], ..records_fixture() });
        let t = text(&records_section(&app_with(none.clone(), None), &none, 120));
        assert_eq!(t.len(), 5, "{t:#?}");
        assert!(t[3].starts_with("None yet."));
        // The ledger off: no records at all, and no section.
        assert!(records_section(&app_with(report(vec![]), None), &report(vec![]), 100).is_empty());
    }

    #[test]
    fn the_month_is_spent_line_by_line() {
        let (r, said) = rich();
        let lines = spend_lines(&r, &said);
        assert_eq!(lines[0], ("Subscriptions".to_string(), "$200".to_string(), "1 plan.".to_string()));
        assert_eq!(lines[1].0, "Usage charges");
        assert_eq!(lines[1].1, "$12.40");
        assert_eq!(
            lines[1].2,
            "So far this month; about $38.44 by its end. $11.20 charged, $1.20 at list price. The providers' own figure is $13.20."
        );
        assert_eq!(lines[2], ("Rig at home".to_string(), "$25".to_string(), "A month, for your own hardware.".to_string()));
        assert_eq!(fixed_words(&r), ("in monthly costs", "All of it fixed monthly costs."));

        // Subscriptions alone: the headline says it all.
        let subs = report(vec![account("c1", Provider::Claude, vec![])]);
        assert!(spend_lines(&subs, &Said::default()).is_empty());
        assert_eq!(fixed_words(&subs).0, "in subscriptions");
        // An API account with no charges yet still has its line, and no providers' figure.
        let mut api = subs.clone();
        api.accounts.push(metered("or", Provider::Api, "OpenRouter", json!({"service": "openrouter"}), TokenMetrics::default()));
        let l = spend_lines(&api, &Said::default());
        assert_eq!(l.len(), 1, "{l:?}");
        assert_eq!(l[0], ("Usage charges".to_string(), "$0".to_string(), "None so far this month.".to_string()));
    }

    #[test]
    fn match_rules_sources_and_paths_in_plain_words() {
        let rules = |v: serde_json::Value| rules_text(&serde_json::from_value::<crate::sources::AccountRules>(v).unwrap().effective_rules());
        assert_eq!(rules(json!({"service": "openrouter"})), "provider openrouter, or host openrouter.ai");
        assert_eq!(
            rules(json!({"match": {"source": "harness", "provider": ["home-server", "rig"]}})),
            "source harness and provider home-server or rig"
        );
        assert_eq!(rules(json!({})), "");

        let (r, _) = rich();
        let s = source_lines(&r.sources[0]);
        assert_eq!(s[0], ("Files", "12 files; 2 read at the last reading, adding 140 turns.".to_string()));
        assert_eq!(
            s[1],
            (
                "Not counted",
                "Usage of zeros (a failed or aborted request), 12 times; a running total that did not change, 3 times.".to_string()
            )
        );
        assert_eq!(s[2].0, "Warning");
        assert_eq!(source_lines(&r.sources[1])[0].1, "0 files. Nothing new at the last reading.");

        let home = std::env::var("HOME").unwrap_or_default();
        if !home.is_empty() {
            assert_eq!(tilde(&format!("{home}/logs")), "~/logs");
            assert_eq!(tilde(&format!("{home}x/logs")), format!("{home}x/logs"));
        }
        assert_eq!(tilde("/srv/logs"), "/srv/logs");
    }

    #[test]
    fn api_and_local_shown_alone_say_what_they_used() {
        let (r, _) = rich();
        assert_eq!(
            metered_headline(&r, Provider::Api),
            (
                "API accounts have no limits.".to_string(),
                "$12.40 of usage charges so far this month, over 404 turns; about $38.44 by the month's end.".to_string()
            )
        );
        assert_eq!(
            metered_headline(&r, Provider::Local).1,
            "1.10M tokens on your own hardware so far this month, over 77 turns."
        );
        let none = report(vec![account("c1", Provider::Claude, vec![])]);
        assert_eq!(metered_headline(&none, Provider::Local).1, "No local account is set up. docs/sources.md says how to add one.");
        // The verdict's note on accounts with no reading leaves out those that never have one.
        assert_eq!(silent_aside(&r, None), None);
        let mut quiet = r.clone();
        quiet.accounts.push(account("x1", Provider::Codex, vec![]));
        assert_eq!(silent_aside(&quiet, None).as_deref(), Some("1 account has no live reading, so it is not counted here."));
    }

    #[test]
    fn local_turns_have_no_dollar_figure_anywhere() {
        let (mut r, said) = rich();
        r.breakdown.projects = vec![ProjectUsage {
            name: "bench".into(),
            total_tokens: 1000,
            turns: 10,
            api_rate_usd: 0.0,
            last_active: "2026-11-29T23:00:00Z".into(),
            by_provider: vec![slice("local", 1000, 0.0)],
            by_account: vec![slice("rig", 1000, 0.0)],
            ..Default::default()
        }];
        let mut app = app_with(r, None);
        app.said = said;
        let rows = project_rows(app.report.as_ref().unwrap(), None);
        assert!(!rows[0].priced);
        let local = project_rows(app.report.as_ref().unwrap(), Some(Provider::Local));
        assert_eq!((local[0].share, local[0].priced), (100.0, false));
        for filter in [None, Some(Provider::Local)] {
            app.filter = filter;
            let t = text(&usage_view(&app, 170)).join("\n");
            let bench = t.lines().find(|l| l.starts_with("bench")).unwrap();
            assert!(!bench.contains('$'), "{bench}");
            let rig = t.lines().find(|l| l.starts_with("Rig at home")).unwrap();
            assert!(!rig.contains('$'), "{rig}");
        }
        app.filter = None;
        let t = text(&budget_view(&app, 120));
        let local_row = t.iter().find(|l| l.starts_with("Local ")).unwrap();
        assert!(!local_row.contains("$0") && local_row.contains("$25"), "{local_row}");
        // The API row says what its dollars rest on.
        let i = t.iter().position(|l| l.starts_with("API ")).unwrap();
        assert!(t[i + 1].trim_start().starts_with("What the usage cost: $41.20 charged"), "{:?}", &t[i..i + 2]);
    }

    #[test]
    fn the_accounts_view_shows_sources_and_what_providers_said() {
        let (r, said) = rich();
        let mut app = app_with(r, None);
        app.said = said;
        let t = text(&accounts_view(&app, 120));
        let joined = t.join("\n");
        assert!(joined.contains("Claims        Turns with provider openrouter, or host openrouter.ai."), "{joined}");
        assert!(joined.contains("Balance       $41.27 left with OpenRouter"), "{joined}");
        assert!(joined.contains("Provider      FIREWORKS_KEY is not set"), "{joined}");
        assert!(joined.contains("Served        1.25M tokens since"), "{joined}");
        // No CLI to start for an API or local account; the unassigned turns are with the sources.
        assert!(!joined.contains("drawdown run or") && !joined.contains("drawdown run rig"), "{joined}");
        assert!(joined.contains("drawdown run c1"));
        assert!(joined.contains("Log sources"));
        assert!(joined.contains("harness       /home/u/logs/harness"), "{joined}");
        assert!(joined.contains("Unassigned    41 turns and 300.0K tokens in the last 30 days that no account claims."), "{joined}");
        assert!(!t.iter().any(|l| l.starts_with("Unassigned usage")), "{joined}");
        // One provider with limits shown: no log sources.
        app.filter = Some(Provider::Claude);
        assert!(!text(&accounts_view(&app, 120)).join("\n").contains("Log sources"));
        // No sources at all: one line on how to add one.
        let bare = app_with(report(vec![account("c1", Provider::Claude, vec![])]), None);
        let t = text(&sources_block(&bare, bare.report.as_ref().unwrap(), 100));
        assert_eq!(t.len(), 5, "{t:#?}");
        assert_eq!(t[3], "None. To count another tool's usage from its logs, start with: drawdown ingest scan <path>");
    }

    #[test]
    fn styled_parts_wrap_without_losing_their_style() {
        let p = Pal::truecolor();
        let parts = vec![
            ("Today so far:".to_string(), p.fg(p.ink2)),
            (" 1,204,551 tokens".to_string(), p.bold(p.ink)),
            (" of output;".to_string(), p.fg(p.ink2)),
        ];
        let lines = wrap_spans(&parts, 24);
        assert_eq!(text(&lines), vec!["Today so far: 1,204,551", "tokens of output;"]);
        assert!(lines[1].spans[0].style.add_modifier.contains(Modifier::BOLD));
        // Text with no space between two parts stays together.
        let glued = vec![("$412.37".to_string(), p.bold(p.ink)), (";".to_string(), p.fg(p.ink2))];
        assert_eq!(text(&wrap_spans(&glued, 4)), vec!["$412.37;"]);
        assert_eq!(tokens_in(830_600_000, 6), "830.6M");
        assert_eq!(tokens_in(4_480_000_000, 6), "4.48B");
        assert_eq!(tokens_in(999, 2), "999");
        assert_eq!(nth(2), "2nd");
        assert_eq!(nth(112), "112th");
        assert_eq!(nth(103), "103rd");
    }

    /// Every view, every filter, every width from 44 to 170: nothing panics, with the full
    /// fixture and with nothing at all.
    #[test]
    fn every_view_renders_at_every_width_with_and_without_data() {
        let (r, said) = rich();
        let mut empty = report(vec![]);
        empty.records = Some(Records { entries: vec![], ..records_fixture() });
        for (r, said) in [(r, said), (empty, Said::default())] {
            let mut app = app_with(r, None);
            app.said = said;
            for filter in [None, Some(Provider::Claude), Some(Provider::Codex), Some(Provider::Agy), Some(Provider::Grok), Some(Provider::Api), Some(Provider::Local)] {
                app.filter = filter;
                for w in [44, 50, 63, 84, 95, 96, 120, 170] {
                    for view in [overview, limits_view, budget_view, usage_view, accounts_view] {
                        let lines = view(&app, w);
                        assert!(!lines.is_empty());
                    }
                    // The new sections stay inside the width.
                    let rp = app.report.as_ref().unwrap();
                    for lines in [records_section(&app, rp, w), sources_block(&app, rp, w)] {
                        for l in text(&lines) {
                            assert!(width(&l) <= w, "{w} {filter:?}: {l}");
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn nothing_at_all_is_said_in_calm_lines() {
        let mut r = report(vec![]);
        r.totals.token_spend.daily_30d =
            vec![DailyUsagePoint { date: "2026-12-10".into(), ..Default::default() }; 30];
        let app = app_with(r, None);
        let usage = text(&usage_view(&app, 84)).join("\n");
        // The chart and the model table: one line each; no header over no rows.
        assert_eq!(usage.matches("No usage recorded in the last 30 days.").count(), 2, "{usage}");
        assert!(usage.contains("No account to show. Add one with: drawdown connect"), "{usage}");
        assert!(!usage.contains("At API rates     Turns"), "{usage}");
        let budget = text(&budget_view(&app, 84)).join("\n");
        assert!(budget.contains("Nothing paid this month: no account has a price set."), "{budget}");
    }

    #[test]
    fn a_grok_account_shows_in_every_view_with_its_own_state() {
        let grok = || {
            let mut g1 = account("g1", Provider::Grok, vec![rbucket("grok-weekly", "Grok", "weekly", 59.0, Some(29 * H))]);
            g1.usage.last_30d = metrics(375_600, 8, 0.43, None);
            let mut g2 = account("g2", Provider::Grok, vec![]);
            g2.auth_status = crate::model::AuthStatus::LocalOnly;
            let c1 = account("c1", Provider::Claude, vec![rbucket("claude-7d", "Claude", "weekly", 60.0, Some(6 * H))]);
            report(vec![c1, g1, g2])
        };
        for filter in [None, Some(Provider::Grok)] {
            let app = app_with(grok(), filter);
            for w in [44, 84, 120] {
                for view in [overview, limits_view, budget_view, usage_view, accounts_view] {
                    let t = text(&view(&app, w)).join("\n");
                    assert!(t.contains("G1") || t.contains("Grok"), "{t}");
                }
            }
        }
        let app = app_with(grok(), Some(Provider::Grok));
        let limits = text(&limits_view(&app, 120)).join("\n");
        assert!(limits.contains("59%") && !limits.contains("C1"), "{limits}");
        let accounts = text(&accounts_view(&app, 120)).join("\n");
        assert!(accounts.contains("As of last use") && accounts.contains("Waiting for a reading"), "{accounts}");
        // Named for the provider, the limit reads as the account's weekly limit, with no model family.
        assert!(!limits.contains("Grok weekly on"), "{limits}");
    }

    /// Writes every view of the fixture as ANSI text, for looking at: set DRAWDOWN_TUI_DUMP to a
    /// folder and run `cargo test --release -- --ignored dump_fixture_views`.
    #[test]
    #[ignore]
    fn dump_fixture_views() {
        let Some(dir) = std::env::var_os("DRAWDOWN_TUI_DUMP") else {
            return;
        };
        let dir = PathBuf::from(dir);
        let (r, said) = rich();
        let mut app = app_with(r, None);
        app.said = said;
        let ansi = |lines: &[L]| -> String {
            let sgr = |c: Color, bg: bool| match c {
                Color::Rgb(r, g, b) => format!("\x1b[{};2;{r};{g};{b}m", if bg { 48 } else { 38 }),
                Color::DarkGray => "\x1b[90m".into(),
                Color::LightBlue => "\x1b[94m".into(),
                Color::Yellow => "\x1b[33m".into(),
                Color::Red => "\x1b[31m".into(),
                _ => String::new(),
            };
            let mut out = String::new();
            for l in lines {
                for s in &l.spans {
                    let mut pre = String::new();
                    if let Some(c) = s.style.fg {
                        pre.push_str(&sgr(c, false));
                    }
                    if let Some(c) = s.style.bg {
                        pre.push_str(&sgr(c, true));
                    }
                    if s.style.add_modifier.contains(Modifier::BOLD) {
                        pre.push_str("\x1b[1m");
                    }
                    out.push_str(&format!("{pre}{}\x1b[0m", s.content));
                }
                out.push('\n');
            }
            out
        };
        for (pal_name, pal) in [("tc", Pal::truecolor()), ("plain", Pal::plain())] {
            // The first reading still running.
            let mut waiting = app_with(report(vec![]), None);
            (waiting.report, waiting.pal, waiting.tick) = (None, pal, 14);
            for w in [170, 50] {
                std::fs::write(dir.join(format!("fx-{pal_name}-all-{w}-load.ansi")), ansi(&overview(&waiting, w))).unwrap();
            }
            app.pal = pal;
            for (fname, filter) in [("all", None), ("api", Some(Provider::Api)), ("local", Some(Provider::Local))] {
                app.filter = filter;
                for w in [170, 120, 84, 50] {
                    for (vname, view) in [
                        ("ov", overview as fn(&App, usize) -> Vec<L>),
                        ("lim", limits_view),
                        ("bud", budget_view),
                        ("use", usage_view),
                        ("acc", accounts_view),
                    ] {
                        let path = dir.join(format!("fx-{pal_name}-{fname}-{w}-{vname}.ansi"));
                        std::fs::write(path, ansi(&view(&app, w))).unwrap();
                    }
                }
            }
        }
    }
}
