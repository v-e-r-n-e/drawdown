//! The terminal dashboard. It follows the web dashboard: the same five views, the same headline
//! and limit logic, burndown charts drawn in braille, and no boxes. Every view is built as a list
//! of styled lines for the current width, so the body scrolls and narrow terminals still work.

use crate::alerts::{AlertRecord, AlertSettings};
use crate::config::{load_config, load_history_thinned};
use crate::display::format_tokens;
use crate::insight::*;
use crate::model::{
    AccountSnapshot, DailyUsagePoint, DrawdownReport, HistoryPoint, LedgerTotals, Provider,
};
use crate::providers::collect_and_record;
use crate::windows::{WasteSummary, WasteTotals, WindowRecord};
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

/// The web dashboard's dark palette: cutting-mat green and ivory. Terminals without 24-bit
/// colour get the terminal's own colours instead.
#[derive(Clone, Copy)]
struct Pal {
    ground: Color,
    ink: Color,
    ink2: Color,
    ink3: Color,
    rule: Color,
    rule2: Color,
    /// The area under a burndown line.
    fill: Color,
    warn: Color,
    crit: Color,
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
            Pal {
                ground: Color::Rgb(12, 51, 37),
                ink: Color::Rgb(243, 242, 219),
                ink2: Color::Rgb(206, 211, 190),
                ink3: Color::Rgb(155, 169, 150),
                rule: Color::Rgb(58, 89, 73),
                rule2: Color::Rgb(114, 135, 117),
                fill: Color::Rgb(25, 71, 54),
                warn: Color::Rgb(250, 216, 62),
                crit: Color::Rgb(255, 91, 75),
            }
        } else {
            Pal {
                ground: Color::Reset,
                ink: Color::Reset,
                ink2: Color::Reset,
                ink3: Color::DarkGray,
                rule: Color::DarkGray,
                rule2: Color::DarkGray,
                fill: Color::Reset,
                warn: Color::Yellow,
                crit: Color::Red,
            }
        }
    }
    fn fg(&self, c: Color) -> Style {
        Style::default().fg(c)
    }
    fn bold(&self, c: Color) -> Style {
        Style::default().fg(c).add_modifier(Modifier::BOLD)
    }
    fn tone(&self, s: Status) -> Color {
        match s {
            Status::Ok => self.ink,
            Status::Warn => self.warn,
            Status::Crit | Status::Spent => self.crit,
        }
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

type Refresh = (DrawdownReport, Vec<(i64, HistoryPoint)>, AlertSettings);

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
        while let Ok((report, history, alert_settings)) = rx.try_recv() {
            app.report = Some(report);
            app.history = history;
            app.alert_settings = alert_settings;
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
                    Some(Provider::Agy) => Some(Provider::Api),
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
            let _ = tx.send((report, history, cfg.alerts)).await;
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
    let mut out = vec![Line::from(sp("━".repeat(w), pal.fg(pal.ink)))];
    let room = w.saturating_sub(width(title) + 3);
    let mut row = RowB::new().put(title.to_string(), pal.bold(pal.ink));
    if !caption.is_empty() && room >= 24 {
        row = row.gap(3).put(clip(caption, room), pal.fg(pal.ink3));
    }
    out.push(row.line());
    out.push(blank());
    out
}

fn hairline(w: usize, pal: &Pal) -> L {
    Line::from(sp("─".repeat(w), pal.fg(pal.rule)))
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

/// One limit's window as a burndown in braille, `w` cells wide and `h` tall. Time runs from the
/// window's start to its reset and the line is what was left: bright where drawdown has readings,
/// dimmer for the stretch before it was recording (a straight line from full), and faint ahead of
/// now, carrying the pace so far forward. The area under the line up to now is shaded.
fn burn_chart(x: &Limit, app: &App, w: usize, h: usize, now: i64) -> Vec<Vec<Span<'static>>> {
    let pal = &app.pal;
    let (dw, dh) = (w * 2, h * 4);
    let mut grid = vec![0u8; dw * dh];
    let mut plot = |x0: f64, y0: f64, x1: f64, y1: f64, layer: u8| {
        let steps = (x1 - x0).abs().max((y1 - y0).abs()).ceil().max(1.0) as usize;
        for i in 0..=steps {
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
    let mut dot: Option<(usize, usize)> = None;
    // For each column up to now, the first row that lies wholly under the line.
    let mut shade: Vec<Option<usize>> = vec![None; w];

    match x.pace {
        None => plot(0.0, y_of(rem), xmax, y_of(rem), 2),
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
                plot(0.0, 0.0, x_of(first.0), y_of(first.1), 2);
            }
            for pair in pts.windows(2) {
                let (a, b) = (pair[0], pair[1]);
                plot(x_of(a.0), y_of(a.1), x_of(b.0), y_of(a.1), 3);
                plot(x_of(b.0), y_of(a.1), x_of(b.0), y_of(b.1), 3);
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
                    plot(xn, y_of(rem), xmax, y_of(end), 1);
                } else {
                    plot(xn, y_of(rem), x_of(now + (rem / rate) as i64), ymax, 1);
                }
            }
            let now_col = (xn as usize / 2).min(w - 1);
            dot = Some((now_col, (y_of(rem) as usize / 4).min(h - 1)));
            for (cx, slot) in shade.iter_mut().enumerate().take(now_col + 1) {
                let t = start + ((cx as f64 + 0.5) / w as f64 * p.len as f64) as i64;
                let v = if t < first.0 && first.0 > start {
                    100.0 + (first.1 - 100.0) * (t - start) as f64 / (first.0 - start) as f64
                } else {
                    pts.iter().take_while(|pt| pt.0 <= t).last().map_or(first.1, |pt| pt.1)
                };
                *slot = Some(y_of(v) as usize / 4 + 1);
            }
        }
    }

    const BITS: [[u8; 2]; 4] = [[0x01, 0x08], [0x02, 0x10], [0x04, 0x20], [0x40, 0x80]];
    let tone = pal.tone(x.status);
    let colour = |layer: u8| match layer {
        3 => tone,
        2 => pal.ink3,
        _ => pal.rule2,
    };
    (0..h)
        .map(|cy| {
            let mut spans: Vec<Span<'static>> = Vec::new();
            let mut run = String::new();
            let mut run_style = Style::default();
            for cx in 0..w {
                let shaded = shade[cx].is_some_and(|from| cy >= from);
                let (ch, fg) = if dot == Some((cx, cy)) {
                    ('●', tone)
                } else {
                    // A cell has one colour, so it shows only its topmost layer.
                    let mut top = 0u8;
                    for (dy, row) in BITS.iter().enumerate() {
                        for dx in 0..row.len() {
                            top = top.max(grid[(cy * 4 + dy) * dw + cx * 2 + dx]);
                        }
                    }
                    let mut bits = 0u8;
                    for (dy, row) in BITS.iter().enumerate() {
                        for (dx, bit) in row.iter().enumerate() {
                            if top > 0 && grid[(cy * 4 + dy) * dw + cx * 2 + dx] == top {
                                bits |= bit;
                            }
                        }
                    }
                    if top == 0 {
                        (' ', pal.ink)
                    } else {
                        (char::from_u32(0x2800 + bits as u32).unwrap_or(' '), colour(top))
                    }
                };
                let mut style = Style::default().fg(fg);
                if shaded && pal.fill != Color::Reset {
                    style = style.bg(pal.fill);
                }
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
        })
        .collect()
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
        let label = if r == 0 { format_tokens(max) } else { String::new() };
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
        row = row.put(cells, pal.fg(pal.ink));
        out.push(row.line());
    }
    let span = values.len() * (bar + gap);
    out.push(RowB::new().gap(GUTTER).put("─".repeat(span), pal.fg(pal.rule)).line());
    out
}

/// Tokens per day as columns.
fn day_chart(days: &[DailyUsagePoint], w: usize, h: usize, pal: &Pal) -> Vec<L> {
    let gutter = GUTTER;
    let room = w.saturating_sub(gutter);
    if days.is_empty() || room < days.len() {
        return vec![Line::from(sp("No usage recorded yet.", pal.fg(pal.ink3)))];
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

/* -------------------------------------------------------------------- views */

fn loading_lines(app: &App, w: usize) -> Vec<L> {
    let pal = &app.pal;
    let v = verdict(app.report.as_ref(), app.filter, now_ms());
    let mut out = vec![blank(), Line::from(sp(v.head, pal.bold(pal.ink)))];
    for l in wrap(&v.sub, w.min(92)) {
        out.push(Line::from(sp(l, pal.fg(pal.ink2))));
    }
    out.push(blank());
    // Chalk tally marks: four strokes, then the fifth across them.
    let n = (app.tick / 2) % 24;
    let mut marks = String::new();
    for group in 0..(n / 5) {
        let _ = group;
        marks.push_str("┼┼┼┼  ");
    }
    marks.push_str(&"│".repeat(n % 5));
    out.push(Line::from(sp(marks, pal.fg(pal.ink))));
    out
}

fn overview(app: &App, w: usize) -> Vec<L> {
    let pal = &app.pal;
    let Some(report) = app.report.as_ref() else {
        return loading_lines(app, w);
    };
    let now = now_ms();
    let v = verdict(app.report.as_ref(), app.filter, now);
    let next = next_lines(report, &v.sub, app.filter);
    let mut out = vec![blank()];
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
    if let Some(aside) = v.aside {
        for l in wrap(&aside, w.min(92)) {
            out.push(Line::from(sp(l, pal.fg(pal.ink3))));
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
                        None => row = row.cell("no limit", cellw, pal.fg(pal.rule2)),
                    }
                }
                out.push(row.line());
            }
        }
        out.push(blank());
    }
    out
}

/// A meter, the percentage left, and when it refills.
fn limit_cell(x: &Limit, cellw: usize, now: i64, pal: &Pal) -> Vec<Span<'static>> {
    let tone = pal.tone(x.status);
    let note = reset_text(x, now);
    let notew = if cellw >= 40 { 24 } else { 0 };
    let barw = cellw.saturating_sub(5 + if notew > 0 { notew + 2 } else { 0 }).max(4);
    let mut row = RowB::new()
        .extend(meter(x.b.remaining_percent / 100.0, barw, tone, pal))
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

    let mut month = if p.projected_variable_overage_usd > 0.005 {
        format!(
            "{} in subscriptions plus about {} of metered use.",
            usd(p.fixed_monthly_subscriptions_usd),
            usd(p.projected_variable_overage_usd)
        )
    } else if p.fixed_monthly_subscriptions_usd > 0.0 {
        format!("All of it subscriptions. Day {} of {}.", p.day_of_month, p.days_in_month)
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
        (
            times(worth / paid),
            format!("{} of usage at API rates for {} paid. {diff}", usd(worth), usd(paid)),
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
    let mut out = vec![Line::from(sp("━".repeat(w), pal.fg(pal.ink)))];
    out.extend(fact_blocks(facts, w, pal));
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
    let mut legend = RowB::new();
    for (glyph, c, text) in [
        ("⠒⠒⠒", pal.ink, "recorded"),
        ("⠒⠒⠒", pal.ink3, "estimated, before drawdown was recording"),
        ("●", pal.ink, "now"),
        ("⠒⠒⠒", pal.rule2, "your pace carried forward"),
    ] {
        if legend.w + width(glyph) + width(text) + 5 <= w {
            legend = legend.extend(key(glyph, c, text));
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
                    rows.push(RowB::new().put("─".repeat(cw), pal.fg(pal.rule)));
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
                        .extend(meter(frac.unwrap_or(0.0), mw, pal.ink, pal))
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
    let note = if p.projected_variable_overage_usd > 0.005 {
        format!(
            "{} in subscriptions plus about {} of metered use. {} a year at this rate.",
            usd(p.fixed_monthly_subscriptions_usd),
            usd(p.projected_variable_overage_usd),
            usd(p.projected_annual_spend_usd)
        )
    } else {
        format!("All of it subscriptions. {} a year at this rate.", usd(p.projected_annual_spend_usd))
    };
    out.push(Line::from(sp(note, pal.fg(pal.ink2))));
    out.push(blank());

    out.extend(section("Subscriptions", "What each account costs and when it renews.", w, pal));
    let nw = (w / 4).clamp(14, 28);
    let pw = (w / 5).clamp(10, 22);
    let head = pal.fg(pal.ink3);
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
    for snap in real_accounts(report, app.filter) {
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

    out.extend(section(
        "Paid against API rates",
        &format!(
            "The last 30 days of usage, priced per token, beside what the plans cost. Prices as of {}.",
            crate::pricing::PRICES_AS_OF
        ),
        w,
        pal,
    ));
    out.push(
        RowB::new()
            .cell("Provider", nw, head)
            .cell_r("Paid", 12, head)
            .cell_r("At API rates", 16, head)
            .cell_r("Value", 10, head)
            .cell_r("Tokens", 12, head)
            .line(),
    );
    out.push(hairline(w, pal));
    let value = |paid: f64, worth: f64| if paid > 0.0 && worth > 0.0 { times(worth / paid) } else { "—".into() };
    for r in &t.by_provider {
        if app.filter.is_some_and(|f| f != r.provider) {
            continue;
        }
        out.push(
            RowB::new()
                .cell(provider_name(r.provider), nw, pal.bold(pal.ink))
                .cell_r(&usd(r.actual_spend_30d_usd), 12, pal.fg(pal.ink2))
                .cell_r(&usd(r.api_equiv_30d_usd), 16, pal.fg(pal.ink))
                .cell_r(&value(r.actual_spend_30d_usd, r.api_equiv_30d_usd), 10, pal.fg(pal.ink))
                .cell_r(&format_tokens(r.tokens_30d), 12, pal.fg(pal.ink2))
                .line(),
        );
    }
    if app.filter.is_none() {
        let ts = &t.token_spend;
        out.push(hairline(w, pal));
        out.push(
            RowB::new()
                .cell("All", nw, pal.bold(pal.ink))
                .cell_r(&usd(ts.actual_spend_30d_usd), 12, pal.bold(pal.ink))
                .cell_r(&usd(ts.api_rate_30d_usd), 16, pal.bold(pal.ink))
                .cell_r(&value(ts.actual_spend_30d_usd, ts.api_rate_30d_usd), 10, pal.bold(pal.ink))
                .cell_r(&format_tokens(ts.last_30d.total_tokens), 12, pal.bold(pal.ink))
                .line(),
        );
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

fn usage_view(app: &App, w: usize) -> Vec<L> {
    let pal = &app.pal;
    let Some(report) = app.report.as_ref() else {
        return loading_lines(app, w);
    };
    let ts = &report.totals.token_spend;
    let m = &ts.last_30d;
    let head = pal.fg(pal.ink3);
    let mut out = vec![blank()];

    out.extend(section("Last 30 days", "Counted from each CLI's own session logs on this machine.", w, pal));
    out.push(Line::from(sp(format!("{} tokens", format_tokens(m.total_tokens)), pal.bold(pal.ink))));
    out.push(Line::from(sp(
        format!("{} at API rates over {} turns.", usd(ts.api_rate_30d_usd), commas(m.turns)),
        pal.fg(pal.ink2),
    )));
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
            .extend(meter(share, barw, pal.ink, pal));
        if w >= 16 + 10 + 8 + 2 + barw + 2 + 24 {
            let room = w - row.w - 2;
            row = row.gap(2).put(clip(what, room), pal.fg(pal.ink3));
        }
        out.push(row.line());
    }
    out.push(blank());

    out.extend(section("Day by day", "Tokens per day, all accounts.", w, pal));
    out.extend(day_chart(&ts.daily_30d, w, 8, pal));
    out.push(blank());

    out.extend(section("By model", "", w, pal));
    let mw = (w / 3).clamp(18, 36);
    let sharew = w.saturating_sub(mw + 12 + 14 + 10 + 8 + 4).clamp(8, 40);
    out.push(
        RowB::new()
            .cell("Model", mw, head)
            .cell_r("Tokens", 12, head)
            .cell_r("At API rates", 14, head)
            .cell_r("Turns", 10, head)
            .cell_r("Share", 8, head)
            .line(),
    );
    out.push(hairline(w, pal));
    for row in ts.by_model_30d.iter().take(12) {
        out.push(
            RowB::new()
                .cell(&row.model, mw, pal.bold(pal.ink))
                .cell_r(&format_tokens(row.total_tokens), 12, pal.fg(pal.ink))
                .cell_r(&usd(row.api_rate_usd), 14, pal.fg(pal.ink))
                .cell_r(&commas(row.turns), 10, pal.fg(pal.ink2))
                .cell_r(
                    &if row.share_of_api_spend_pct > 0.0 && row.share_of_api_spend_pct < 0.5 {
                        "<1%".to_string()
                    } else {
                        format!("{:.0}%", row.share_of_api_spend_pct)
                    },
                    8,
                    pal.fg(pal.ink2),
                )
                .gap(2)
                .extend(meter(row.share_of_api_spend_pct / 100.0, sharew, pal.ink, pal))
                .line(),
        );
    }
    out.push(blank());

    out.extend(section("By account", "", w, pal));
    out.push(
        RowB::new()
            .cell("Account", mw, head)
            .cell_r("Tokens", 12, head)
            .cell_r("At API rates", 14, head)
            .cell_r("Turns", 10, head)
            .cell_r("Today", 10, head)
            .line(),
    );
    out.push(hairline(w, pal));
    let mut rows: Vec<&AccountSnapshot> = report
        .accounts
        .iter()
        .filter(|s| app.filter.is_none_or(|p| p == s.account.provider))
        .collect();
    rows.sort_by(|a, b| b.usage.last_30d.total_tokens.cmp(&a.usage.last_30d.total_tokens));
    for snap in rows {
        let u = &snap.usage;
        out.push(
            RowB::new()
                .cell(&snap.account.label, mw, pal.bold(pal.ink))
                .cell_r(&format_tokens(u.last_30d.total_tokens), 12, pal.fg(pal.ink))
                .cell_r(&usd(u.last_30d.estimated_api_value_usd), 14, pal.fg(pal.ink))
                .cell_r(&commas(u.last_30d.turns), 10, pal.fg(pal.ink2))
                .cell_r(&format_tokens(u.today.total_tokens), 10, pal.fg(pal.ink2))
                .gap(3)
                .put(provider_name(snap.account.provider), pal.fg(pal.ink3))
                .line(),
        );
    }
    out.push(blank());
    let now = now_ms();
    out.extend(by_project(app, report, w, now));
    out.extend(by_session(app, report, w, now));
    out.extend(by_month(app, report, w));
    out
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
            })
        })
        .collect();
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
    let mut out = section("By project", "The last 30 days, most expensive at API rates first.", w, pal);
    let rows = project_rows(report, app.filter);
    if rows.is_empty() {
        out.push(Line::from(sp("No usage recorded in a project folder in the last 30 days.", head)));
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
        (14, 0),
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
        ("At API rates", true),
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
        if keep[1] {
            row = row.cell_r(&usd(r.usd), 14, pal.fg(pal.ink));
        }
        if keep[2] {
            row = row.cell_r(&commas(r.turns), 10, pal.fg(pal.ink2));
        }
        if keep[3] {
            row = row.cell_r(&share_text(r.share), 8, pal.fg(pal.ink2));
        }
        if keep[4] {
            row = row.gap(2).extend(meter(r.share / 100.0, 14, pal.ink, pal));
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
    let mut out = section("Sessions", "The last 7 days, most expensive at API rates first.", w, pal);
    let rows: Vec<&crate::model::SessionUsage> = report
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
    let shown = &rows[..rows.len().min(TOP)];
    let mw = (w / 3).clamp(18, 36);
    let accw = shown.iter().map(|s| width(&s.account_label)).max().unwrap_or(0).clamp(8, 24);
    let cols = [(12, 1), (14, 0), (10, 5), (3 + 10, 2), (3 + accw, 3), (3 + 16, 4)];
    let longest = shown.iter().map(|s| width(&s.project)).max().unwrap_or(0);
    let models = shown.iter().map(|s| width(&s.model)).max().unwrap_or(0).min(32);
    let natural: usize = cols[..5].iter().map(|c| c.0).sum::<usize>() + 3 + models;
    let (lo, hi) = name_span(w, longest, mw, natural);
    let (nw, keep) = table_fit(w, lo, hi, &cols);
    let modelw = w.saturating_sub(nw + cols.iter().zip(&keep).take(5).filter(|(_, k)| **k).map(|(c, _)| c.0).sum::<usize>() + 3);
    let mut h = RowB::new().cell("Project", nw, head);
    let heads = ["Tokens", "At API rates", "Turns", "Last turn", "Account", "Model"];
    for (i, text) in heads.into_iter().enumerate() {
        if !keep[i] {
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
        if keep[1] {
            row = row.cell_r(&usd(s.api_rate_usd), 14, pal.fg(pal.ink));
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
    if months.len() < 2 {
        let text = match months.first() {
            Some(m) => format!(
                "Only {} so far: {} tokens, {} at API rates. Earlier months appear here as they pass.",
                month_label(&m.month, true),
                format_tokens(m.tokens),
                usd(m.usd)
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
    let note = format!("{} at API rates over {} turns. The last column is this month so far.", usd(dollars), commas(turns));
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
                    2 if m.turns > 0 => usd(m.usd),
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
    let cols = [(12, 0), (14, 1), (10, 2)];
    let (nw, keep) = table_fit(w, 10, 18, &cols);
    let mut h = RowB::new().cell("Month", nw, head);
    for (i, text) in ["Tokens", "At API rates", "Turns"].into_iter().enumerate() {
        if keep[i] {
            h = h.cell_r(text, cols[i].0, head);
        }
    }
    out.push(h.line());
    out.push(hairline(w, pal));
    let start = n.saturating_sub(TOP);
    for (i, m) in months.iter().enumerate().skip(start) {
        let mut row = RowB::new().cell(&month_label(&m.month, i == start), nw, pal.bold(pal.ink));
        let figures = [format_tokens(m.tokens), usd(m.usd), commas(m.turns)];
        for (k, f) in figures.iter().enumerate() {
            if keep[k] {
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
    let accounts = real_accounts(report, app.filter);
    let active = report.claude_shared_profile.as_ref().and_then(|sp| sp.active_account_id.clone());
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
            let plan = plan_of(snap);
            let cost = if snap.effective_monthly_cost_usd > 0.0 {
                format!("{} a month", usd(snap.effective_monthly_cost_usd))
            } else {
                "no price set".into()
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
            out.push(field("Signed in as", ident_of(snap), pal.ink2));
            out.push(field("Reading", why, pal.ink2));
            if let Some(dir) = &snap.account.profile_dir {
                out.push(field("Profile", dir.clone(), pal.ink2));
            }
            out.push(field("Start it", format!("drawdown run {}", snap.account.id), pal.ink));
            if let Some(hint) = &snap.hint {
                for (i, l) in wrap(hint, w.saturating_sub(lw)).into_iter().enumerate() {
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
    out.extend(alerts_block(app, report, w));
    out
}

/// How alerts are set, in the Accounts view's label-and-value lines: whether they are on, what
/// raises one, and where to change that. Read-only: the settings live in the config file.
fn alert_lines(s: &AlertSettings, config_path: &str) -> Vec<(&'static str, String)> {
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
        ];
        let on: Vec<String> = kinds.iter().filter(|(on, _)| *on).map(|(_, t)| t.clone()).collect();
        let raised = if on.is_empty() { "Nothing: every kind is switched off.".to_string() } else { capitalised(&on.join(", ")) + "." };
        out.push(("Raised for", raised));
    }
    let home = std::env::var("HOME").unwrap_or_default();
    let path = match config_path.strip_prefix(&home) {
        Some(rest) if !home.is_empty() => format!("~{rest}"),
        _ => config_path.to_string(),
    };
    out.push(("Change them", format!("Add an \"alerts\" section to {path}. Every field is optional; the README lists them.")));
    out.push(("See them", "drawdown alerts lists the latest. drawdown alerts test sends a sample.".to_string()));
    out
}

fn alerts_block(app: &App, report: &DrawdownReport, w: usize) -> Vec<L> {
    let pal = &app.pal;
    let lw = 14;
    let mut out = section("Alerts", "Notices about your limits and renewals. Set in the config file.", w, pal);
    for (name, value) in alert_lines(&app.alert_settings, &report.config_path) {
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

    // Wordmark and views on the left, the last reading on the right.
    let mut row = RowB::new().put("drawdown", pal.bold(pal.ink)).gap(4);
    for v in VIEWS {
        let style = if v == app.view {
            pal.bold(pal.ink).add_modifier(Modifier::UNDERLINED)
        } else {
            pal.fg(pal.ink3)
        };
        row = row.put(v.title(), style).gap(3);
    }
    let only = app.filter.map(|p| format!("{} only  ·  ", provider_name(p))).unwrap_or_default();
    let status = if app.refreshing {
        let marks = ["│   ", "││  ", "│││ ", "││││", "┼┼┼┼"][(app.tick / 2) % 5];
        format!("{only}Counting {marks}")
    } else {
        let next = app.interval_secs.saturating_sub(app.last_refresh.elapsed().as_secs());
        match app.updated {
            Some(at) => format!("{only}Read at {}, next in {next}s", at.format("%H:%M")),
            None => format!("{only}Waiting"),
        }
    };
    // On a narrow terminal, fall back to the time alone.
    let short = match (app.refreshing, app.updated) {
        (true, _) => "Counting".to_string(),
        (false, Some(at)) => at.format("%H:%M").to_string(),
        (false, None) => String::new(),
    };
    for text in [status, short] {
        if row.w + width(&text) + 2 <= wu {
            row = row.to(wu - width(&text)).put(text, pal.fg(pal.ink3));
            break;
        }
    }
    f.render_widget(Paragraph::new(row.line()).style(base), nav);
    f.render_widget(Paragraph::new(hairline(wu, &pal)).style(base), rule);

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
        let p = pal();
        let r = report(vec![]);
        let app = App {
            report: Some(r),
            history: Vec::new(),
            alert_settings: AlertSettings::default(),
            view: View::Usage,
            filter: None,
            scroll: 0,
            show_help: false,
            refreshing: false,
            last_refresh: Instant::now(),
            updated: None,
            interval_secs: 60,
            tick: 0,
            pal: p,
        };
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
        let on = alert_lines(&AlertSettings::default(), "/home/u/.config/drawdown/config.json");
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
        let l = alert_lines(&quiet, "c");
        assert!(l[0].1.ends_with("From 22:00 to 08:00 they are logged, not shown."));
        assert!(!l[1].1.contains("refilled") && !l[1].1.contains("renewals"));

        let logged = AlertSettings { desktop: false, ..AlertSettings::default() };
        assert_eq!(alert_lines(&logged, "c")[0].1, "On, but only logged: desktop notifications are off.");

        let off = AlertSettings { enabled: false, ..AlertSettings::default() };
        let l = alert_lines(&off, "c");
        assert_eq!(l[0], ("Status", "Off. None are raised or logged.".to_string()));
        assert_eq!(l.len(), 3);
    }
}
