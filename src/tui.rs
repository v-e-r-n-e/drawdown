//! The terminal dashboard. It follows the web dashboard: the same five views, the same headline
//! and limit logic, burndown charts drawn in braille, and no boxes. Every view is built as a list
//! of styled lines for the current width, so the body scrolls and narrow terminals still work.

use crate::config::{append_history, load_config, load_history_thinned};
use crate::display::format_tokens;
use crate::model::{
    AccountSnapshot, AuthStatus, DailyUsagePoint, HistoryPoint, Provider, QuotaBucket, DrawdownReport,
};
use crate::providers::collect_all;
use anyhow::Result;
use chrono::{DateTime, Local, TimeZone, Utc};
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

const PROVIDER_ORDER: [Provider; 3] = [Provider::Claude, Provider::Codex, Provider::Agy];

fn provider_name(p: Provider) -> &'static str {
    match p {
        Provider::Claude => "Claude",
        Provider::Codex => "Codex",
        Provider::Agy => "Antigravity",
    }
}

struct App {
    report: Option<DrawdownReport>,
    /// History readings with their timestamps already parsed to milliseconds.
    history: Vec<(i64, HistoryPoint)>,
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

type Refresh = (DrawdownReport, Vec<(i64, HistoryPoint)>);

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
        while let Ok((report, history)) = rx.try_recv() {
            app.report = Some(report);
            app.history = history;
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
                    Some(Provider::Agy) => None,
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
            let report = collect_all(&cfg.accounts, &cfg_path).await;
            let _ = append_history(&report);
            let history = load_history_thinned(32)
                .into_iter()
                .filter_map(|h| parse_ms(&h.ts).map(|t| (t, h)))
                .collect();
            let _ = tx.send((report, history)).await;
        }
    });
}

/* ------------------------------------------------------------- domain logic */
// The same rules as the web dashboard (src/ui.html): keep the two in step.

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Status {
    Spent,
    Crit,
    Warn,
    Ok,
}

#[derive(Debug, Clone, Copy)]
enum PaceKind {
    Spent,
    Fresh,
    /// On course to run out at `out_at`, `early` milliseconds before the reset.
    Short { out_at: i64, early: i64 },
    /// On course to reach the reset with `spare` percent unused.
    Ok { spare: f64 },
}

/// Where a window stands against the clock. `elapsed` is the share of the window already run.
#[derive(Debug, Clone, Copy)]
struct Pace {
    elapsed: f64,
    reset: i64,
    len: i64,
    kind: PaceKind,
}

struct Limit<'a> {
    snap: &'a AccountSnapshot,
    b: &'a QuotaBucket,
    pace: Option<Pace>,
    status: Status,
    group: String,
    key: String,
}

fn now_ms() -> i64 {
    Utc::now().timestamp_millis()
}

fn parse_ms(iso: &str) -> Option<i64> {
    DateTime::parse_from_rfc3339(iso).ok().map(|d| d.timestamp_millis())
}

fn win_ms(w: &str) -> Option<i64> {
    const HOUR: i64 = 3_600_000;
    const DAY: i64 = 24 * HOUR;
    let w = w.trim().to_ascii_lowercase();
    match w.as_str() {
        "weekly" | "7d" => return Some(7 * DAY),
        "monthly" | "30d" => return Some(30 * DAY),
        "daily" | "24h" => return Some(DAY),
        _ => {}
    }
    let digits: String = w.chars().take_while(|c| c.is_ascii_digit() || *c == '.').collect();
    let n: f64 = digits.parse().ok()?;
    match w[digits.len()..].trim().chars().next()? {
        'h' => Some((n * HOUR as f64) as i64),
        'd' => Some((n * DAY as f64) as i64),
        _ => None,
    }
}

fn win_name(w: &str) -> String {
    match w.to_ascii_lowercase().as_str() {
        "5h" => "5-hour".into(),
        "weekly" | "7d" => "Weekly".into(),
        "monthly" => "Monthly".into(),
        "daily" => "Daily".into(),
        _ => w.to_string(),
    }
}

fn win_rank(w: &str) -> usize {
    ["5h", "daily", "weekly", "7d", "monthly"]
        .iter()
        .position(|k| *k == w.to_ascii_lowercase())
        .unwrap_or(99)
}

fn pace_of(b: &QuotaBucket, now: i64) -> Option<Pace> {
    let len = win_ms(&b.window)?;
    let reset = parse_ms(b.resets_at.as_deref()?)?;
    if reset <= now {
        return None;
    }
    let left = ((reset - now) as f64 / len as f64).min(1.0);
    let elapsed = 1.0 - left;
    let kind = if b.remaining_percent <= 0.5 {
        PaceKind::Spent
    } else if elapsed < 0.04 || b.used_percent < 1.0 {
        PaceKind::Fresh
    } else if b.used_percent / elapsed > 100.0 {
        let out_at = now + ((b.remaining_percent / b.used_percent) * elapsed * len as f64) as i64;
        PaceKind::Short { out_at, early: reset - out_at }
    } else {
        PaceKind::Ok { spare: 100.0 - b.used_percent / elapsed }
    };
    Some(Pace { elapsed, reset, len, kind })
}

fn status_of(b: &QuotaBucket, p: Option<&Pace>) -> Status {
    let r = b.remaining_percent;
    if r <= 0.5 {
        return Status::Spent;
    }
    if r < 10.0 {
        return Status::Crit;
    }
    if r < 25.0 {
        return Status::Warn;
    }
    if let Some(Pace { kind: PaceKind::Short { early, .. }, len, .. }) = p {
        if b.used_percent > 15.0 && *early as f64 > 0.1 * *len as f64 {
            return Status::Warn;
        }
    }
    Status::Ok
}

fn group_label(snap: &AccountSnapshot, b: &QuotaBucket) -> String {
    let g = b.group.trim();
    let lower = g.to_ascii_lowercase();
    if g.is_empty() || lower == "claude" || lower == "codex" {
        return String::new();
    }
    if snap.account.provider == Provider::Claude && lower.starts_with("claude ") {
        return format!("{} only", &g[7..]);
    }
    if lower.ends_with(" models") {
        return g[..g.len() - 7].to_string();
    }
    g.to_string()
}

fn limit_name(x: &Limit) -> String {
    let w = win_name(&x.b.window).to_lowercase();
    if x.group.is_empty() {
        format!("{} {w}", x.snap.account.label)
    } else {
        format!("{} {w} on {}", x.group.trim_end_matches(" only"), x.snap.account.label)
    }
}

/// The stand-in account that carries shared-profile usage drawdown could not assign to a login.
fn is_pool(report: &DrawdownReport, snap: &AccountSnapshot) -> bool {
    report
        .claude_shared_profile
        .as_ref()
        .and_then(|sp| sp.unassigned_account_id.as_deref())
        .is_some_and(|id| id == snap.account.id)
}

fn real_accounts<'a>(app: &'a App, report: &'a DrawdownReport) -> Vec<&'a AccountSnapshot> {
    report
        .accounts
        .iter()
        .filter(|s| !is_pool(report, s))
        .filter(|s| app.filter.is_none_or(|p| p == s.account.provider))
        .collect()
}

fn all_limits<'a>(app: &'a App, report: &'a DrawdownReport, now: i64) -> Vec<Limit<'a>> {
    let mut out = Vec::new();
    for snap in real_accounts(app, report) {
        for b in &snap.buckets {
            let pace = pace_of(b, now);
            out.push(Limit {
                snap,
                b,
                status: status_of(b, pace.as_ref()),
                pace,
                group: group_label(snap, b),
                key: format!("{}:{}", snap.account.id, b.id),
            });
        }
    }
    out
}

fn is_live(snap: &AccountSnapshot) -> bool {
    matches!(snap.auth_status, AuthStatus::LiveOauth | AuthStatus::LocalAndHook)
}

fn state_of(snap: &AccountSnapshot) -> (&'static str, Status, String) {
    match snap.auth_status {
        AuthStatus::LiveOauth => ("Live", Status::Ok, "Limits are read straight from the provider.".into()),
        AuthStatus::LocalAndHook => (
            "Live",
            Status::Ok,
            "Limits come from this profile's own CLI: after each turn, and on request when it is idle.".into(),
        ),
        AuthStatus::LocalOnly => (
            "Waiting for a reading",
            Status::Ok,
            "Signed in. Limits appear after the first turn runs in this profile.".into(),
        ),
        AuthStatus::NeedsAuth => (
            "Sign-in needed",
            Status::Warn,
            format!("This profile is not signed in. Run: drawdown auth {}", snap.account.id),
        ),
        AuthStatus::NotInstalled => (
            "CLI not found",
            Status::Ok,
            format!("drawdown could not find the {} command.", snap.account.provider.as_str()),
        ),
        AuthStatus::Error => (
            "Could not read",
            Status::Crit,
            "The provider did not answer the last check.".into(),
        ),
    }
}

fn plan_of(snap: &AccountSnapshot) -> String {
    let p = snap.detected_plan.as_deref().unwrap_or(&snap.account.plan).trim();
    let mut c = p.chars();
    match c.next() {
        Some(f) => f.to_uppercase().collect::<String>() + c.as_str(),
        None => String::new(),
    }
}

fn ident_of(snap: &AccountSnapshot) -> String {
    if let Some(id) = snap.detected_identity.as_ref().or(snap.account.account_identifier.as_ref()) {
        return id.clone();
    }
    match (snap.account.provider, is_live(snap)) {
        (Provider::Agy, true) => "Signed in with Google".into(),
        (Provider::Agy, false) => "Not signed in".into(),
        _ => "No email detected".into(),
    }
}

/* --------------------------------------------------------------- formatting */

fn commas(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    out
}

fn usd(v: f64) -> String {
    let sign = if v < 0.0 { "-" } else { "" };
    let a = v.abs();
    if a >= 100.0 || (a - a.round()).abs() < 0.005 {
        format!("{sign}${}", commas(a.round() as u64))
    } else {
        format!("{sign}${a:.2}")
    }
}

fn pct(v: f64) -> String {
    format!("{:.0}", v.clamp(0.0, 100.0))
}

fn times(x: f64) -> String {
    if x >= 10.0 {
        format!("{x:.0}×")
    } else {
        format!("{x:.1}×")
    }
}

fn countdown(ms: i64) -> String {
    let mins = (ms.max(0) / 60_000).max(0);
    let (d, h, m) = (mins / 1440, (mins % 1440) / 60, mins % 60);
    if d > 0 {
        format!("{d}d {h}h")
    } else if h > 0 {
        format!("{h}h {m:02}m")
    } else {
        format!("{m}m")
    }
}

fn local(ms: i64) -> DateTime<Local> {
    Local.timestamp_millis_opt(ms).single().unwrap_or_else(Local::now)
}

/// "at 14:30" today, "on Sat at 14:30" otherwise.
fn when(ms: i64) -> String {
    let d = local(ms);
    if d.date_naive() == Local::now().date_naive() {
        format!("at {}", d.format("%H:%M"))
    } else {
        format!("on {}", d.format("%a at %H:%M"))
    }
}

fn tick_time(ms: i64, len: i64) -> String {
    let d = local(ms);
    if len <= 86_400_000 {
        d.format("%H:%M").to_string()
    } else {
        d.format("%a %H:%M").to_string()
    }
}

fn ordinal(n: u8) -> String {
    let suffix = match (n % 10, n % 100) {
        (1, 11) | (2, 12) | (3, 13) => "th",
        (1, _) => "st",
        (2, _) => "nd",
        (3, _) => "rd",
        _ => "th",
    };
    format!("{n}{suffix}")
}

fn plural(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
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

/* ----------------------------------------------------------------- headline */

struct Verdict {
    head: String,
    sub: String,
    aside: Option<String>,
    tone: Status,
}

fn verdict(app: &App, now: i64) -> Verdict {
    let plain = |head: &str, sub: String| Verdict { head: head.into(), sub, aside: None, tone: Status::Ok };
    let Some(report) = app.report.as_ref() else {
        return plain(
            "Reading your accounts.",
            "Checking live limits and scanning session logs. The first pass can take a few seconds.".into(),
        );
    };
    if report.accounts.is_empty() {
        return plain(
            "Nothing to track yet.",
            "Connect an account and drawdown starts tracking its limits, usage and cost. Run: drawdown connect".into(),
        );
    }
    let accounts = real_accounts(app, report);
    let limits = all_limits(app, report, now);
    if limits.is_empty() {
        return plain(
            "No live limits yet.",
            format!(
                "{} set up, but none has reported a limit. The Accounts view says what each one needs.",
                plural(accounts.len(), "account is", "accounts are")
            ),
        );
    }
    let silent = accounts.iter().filter(|s| s.buckets.is_empty()).count();
    let aside = (silent > 0).then(|| {
        format!(
            "{} no live reading, so {} not counted here.",
            plural(silent, "account has", "accounts have"),
            if silent == 1 { "it is" } else { "they are" }
        )
    });

    let mut sorted: Vec<&Limit> = limits.iter().collect();
    sorted.sort_by(|a, b| {
        a.status.cmp(&b.status).then(a.b.remaining_percent.total_cmp(&b.b.remaining_percent))
    });
    let worst = sorted[0];
    let spent = limits.iter().filter(|x| x.status == Status::Spent).count();
    let low = limits.iter().filter(|x| matches!(x.status, Status::Crit | Status::Warn)).count();
    let resets = |x: &Limit| {
        x.pace
            .map(|p| format!("It resets {}, in {}.", when(p.reset), countdown(p.reset - now)))
            .unwrap_or_default()
    };

    if worst.status == Status::Ok {
        return Verdict {
            head: "Plenty of room.".into(),
            sub: format!(
                "The tightest limit is {} at {}%. {}",
                limit_name(worst),
                pct(worst.b.remaining_percent),
                resets(worst)
            ),
            aside,
            tone: Status::Ok,
        };
    }

    // Another account on the same provider with room to spare.
    let swap = accounts
        .iter()
        .filter(|s| {
            s.account.provider == worst.snap.account.provider
                && s.account.id != worst.snap.account.id
                && !s.buckets.is_empty()
        })
        .map(|s| (s, s.buckets.iter().map(|b| b.remaining_percent).fold(100.0, f64::min)))
        .max_by(|a, b| a.1.total_cmp(&b.1))
        .filter(|(_, room)| *room >= 25.0)
        .map(|(s, room)| {
            format!(" {} has at least {}% left: drawdown run {}", s.account.label, pct(room), s.account.id)
        })
        .unwrap_or_default();

    let tone = if spent > 0 || limits.iter().any(|x| x.status == Status::Crit) {
        Status::Crit
    } else {
        Status::Warn
    };
    if spent + low == 1 {
        let head = if worst.status == Status::Spent {
            format!("{} is spent.", limit_name(worst))
        } else {
            format!("{} is down to {}%.", limit_name(worst), pct(worst.b.remaining_percent))
        };
        return Verdict { head, sub: format!("{}{swap}", resets(worst)), aside, tone };
    }
    let mut parts = Vec::new();
    if spent > 0 {
        parts.push(format!("{} spent", plural(spent, "limit", "limits")));
    }
    if low > 0 {
        parts.push(format!("{low} running low"));
    }
    let mut head = parts.join(", ") + ".";
    if let Some(first) = head.get(0..1) {
        head = first.to_uppercase() + &head[1..];
    }
    let lead = if worst.status == Status::Spent {
        format!("{} is used up. {}", limit_name(worst), resets(worst))
    } else {
        format!(
            "Lowest is {} at {}%. {}",
            limit_name(worst),
            pct(worst.b.remaining_percent),
            resets(worst)
        )
    };
    Verdict { head, sub: format!("{lead}{swap}"), aside, tone }
}

fn pace_sentence(x: &Limit, now: i64) -> String {
    let Some(p) = x.pace else {
        return if x.b.remaining_percent >= 99.5 {
            "Untouched. The window starts when you next use it.".into()
        } else {
            "The provider has not said when this resets.".into()
        };
    };
    match p.kind {
        PaceKind::Spent => format!("Used up. It refills {}.", when(p.reset)),
        PaceKind::Fresh => format!("Barely touched, with {} still to run.", countdown(p.reset - now)),
        PaceKind::Short { out_at, early } => format!(
            "At this pace it runs out {}, {} before it resets.",
            when(out_at),
            countdown(early)
        ),
        PaceKind::Ok { spare } if spare >= 8.0 => {
            format!("On pace to reach the reset with about {}% unused.", pct(spare))
        }
        PaceKind::Ok { .. } => "On pace to last until the reset, with little to spare.".into(),
    }
}

fn reset_text(x: &Limit, now: i64) -> String {
    let spent = x.b.remaining_percent < 0.5;
    let reset = x.b.resets_at.as_deref().and_then(parse_ms).filter(|r| *r > now);
    match (spent, reset) {
        (true, Some(r)) => format!("used up, back in {}", countdown(r - now)),
        (true, None) => "used up".into(),
        (false, Some(r)) => format!("resets in {}", countdown(r - now)),
        (false, None) if x.b.remaining_percent >= 99.5 => "untouched".into(),
        (false, None) => String::new(),
    }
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

/// Tokens per day as columns.
fn day_chart(days: &[DailyUsagePoint], w: usize, h: usize, pal: &Pal) -> Vec<L> {
    const STEPS: [char; 9] = [' ', '▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
    let gutter = 8;
    let room = w.saturating_sub(gutter);
    if days.is_empty() || room < days.len() {
        return vec![Line::from(sp("No usage recorded yet.", pal.fg(pal.ink3)))];
    }
    let (bar, gap) = if room >= days.len() * 4 {
        (3, 1)
    } else if room >= days.len() * 3 {
        (2, 1)
    } else if room >= days.len() * 2 {
        (1, 1)
    } else {
        (1, 0)
    };
    let max = days.iter().map(|d| d.total_tokens).max().unwrap_or(0).max(1);
    let mut out = Vec::new();
    for r in 0..h {
        let k = h - 1 - r;
        let label = if r == 0 { format_tokens(max) } else { String::new() };
        let mut row = RowB::new().cell_r(&label, gutter - 2, pal.fg(pal.ink3)).gap(2);
        let mut cells = String::new();
        for d in days {
            let level = (d.total_tokens as f64 / max as f64 * (h * 8) as f64).round() as usize;
            let level = if d.total_tokens > 0 { level.max(1) } else { 0 };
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
    let span = days.len() * (bar + gap);
    out.push(RowB::new().gap(gutter).put("─".repeat(span), pal.fg(pal.rule)).line());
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
    let v = verdict(app, now_ms());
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
    let v = verdict(app, now);
    let mut out = vec![blank()];
    for l in wrap(&v.head, w) {
        out.push(Line::from(sp(l, pal.bold(pal.tone(v.tone)))));
    }
    for l in wrap(&v.sub, w.min(92)) {
        out.push(Line::from(sp(l, pal.fg(pal.ink2))));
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
    out.extend(trio(app, report, w));
    out
}

/// Every account's limits as meters, grouped by provider, one column per window.
fn board(app: &App, report: &DrawdownReport, w: usize, now: i64) -> Vec<L> {
    let pal = &app.pal;
    let limits = all_limits(app, report, now);
    let accounts = real_accounts(app, report);
    let active = report.claude_shared_profile.as_ref().and_then(|sp| sp.active_account_id.clone());
    let nw = if w >= 110 { 24 } else { 16 };
    let longest = limits.iter().map(|x| width(&x.group)).max().unwrap_or(0).max(10);
    let gw = (longest + 2).min(if w >= 110 { 26 } else { 12 });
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

    let facts = [
        ("This month", usd(p.projected_monthly_spend_usd), month),
        ("Value, last 30 days", value_num, value_note),
        ("Tokens, last 30 days", format_tokens(m.total_tokens), usage_note),
    ];
    let narrow = w < 96;
    let gap = 4;
    let cw = if narrow { w } else { (w - 2 * gap) / 3 };
    let blocks: Vec<Vec<RowB>> = facts
        .into_iter()
        .map(|(label, num, note)| {
            let mut rows = vec![
                RowB::new().cell(label, cw, pal.fg(pal.ink3)),
                RowB::new().cell(&num, cw, pal.bold(pal.ink)),
            ];
            for l in wrap(&note, cw.min(64)) {
                rows.push(RowB::new().cell(&l, cw, pal.fg(pal.ink2)));
            }
            rows
        })
        .collect();

    let mut out = vec![Line::from(sp("━".repeat(w), pal.fg(pal.ink)))];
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
    let limits = all_limits(app, report, now);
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
    for snap in real_accounts(app, report) {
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
    out
}

fn accounts_view(app: &App, w: usize) -> Vec<L> {
    let pal = &app.pal;
    let Some(report) = app.report.as_ref() else {
        return loading_lines(app, w);
    };
    let accounts = real_accounts(app, report);
    let active = report.claude_shared_profile.as_ref().and_then(|sp| sp.active_account_id.clone());
    let mut out = vec![blank()];
    out.extend(section(
        "Accounts",
        &format!("{} tracked. Add one with: drawdown connect", accounts.len()),
        w,
        pal,
    ));
    let lw = 14;
    for prov in PROVIDER_ORDER {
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
}
