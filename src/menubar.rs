//! `drawdown menubar`: a small item in the macOS menu bar. A template icon and the tightest limit's
//! percentage in the bar; the headline, every limit and a few commands in its menu.
//!
//! The item is also a poller, like `serve`: it reads every account on the configured interval
//! through `collect_and_record`, so the history, the saved reading and anything else wired in there
//! keep running with only the menu bar open. Each reading runs in a short-lived child of this
//! binary (`menubar --read-once`), so the memory a scan of the session logs takes goes back to the
//! system when it ends and a stuck reading can be stopped. When another drawdown process is already
//! saving readings, the item shows theirs and only reads itself if they stop.
//!
//! What the item shows (`build_model`) is plain data, built the same way on every platform, so
//! `--dump` and the tests see exactly the rows the menu gets. Only `gui` (the event loop, status
//! item and menu) and `rich` (the menu's column layout) are macOS code.

use crate::config::load_last_report;
use crate::insight::{
    all_limits, countdown, headline_limit, local, now_ms, parse_ms, pct, provider_name, real_accounts, reset_text,
    state_of, verdict, when, win_rank, Limit, PaceKind, Status, PROVIDER_ORDER,
};
use crate::line::{limit_label, tightest};
use crate::model::{AccountSnapshot, DrawdownReport};
use anyhow::Result;
use clap::Args;
use serde::Serialize;
use std::path::PathBuf;

#[derive(Args, Debug, Clone)]
pub struct MenubarArgs {
    /// Print the title and the menu rows the item would show now, from the saved reading, and exit
    #[arg(long)]
    pub dump: bool,
    /// Port of the web dashboard that "Open dashboard" opens (it starts `drawdown serve` there if
    /// nothing is listening)
    #[arg(long, default_value_t = 7742)]
    pub port: u16,
    /// Start the menu bar item at login: writes a LaunchAgent to ~/Library/LaunchAgents and loads it
    #[arg(long, conflicts_with_all = ["dump", "uninstall"])]
    pub install: bool,
    /// Stop starting it at login: unloads the LaunchAgent and removes it
    #[arg(long, conflicts_with = "dump")]
    pub uninstall: bool,
    /// Take one reading, save it and exit: how the running item reads
    #[arg(long, hide = true, conflicts_with_all = ["dump", "install", "uninstall"])]
    pub read_once: bool,
}

/// The LaunchAgent's label, and the name of its plist.
#[cfg(any(target_os = "macos", test))]
pub const LAUNCH_AGENT_LABEL: &str = "sh.drawdown.menubar";
/// A reading older than this is marked as old: the icon is drawn faint and the menu says when.
const STALE_AFTER_MS: i64 = 15 * 60_000;
/// Sentences longer than this many characters are broken over two menu rows.
const WRAP: usize = 56;

pub fn run(config: Option<PathBuf>, args: MenubarArgs, json: bool) -> Result<()> {
    if args.read_once {
        read_once(config.as_deref());
    }
    if args.dump {
        let saved = load_last_report();
        let view = View {
            report: saved.as_ref().map(|s| &s.report),
            read_at: saved.as_ref().map(|s| read_time(&s.report, s.written_at)),
            reading: false,
            asked: false,
            problem: None,
        };
        let model = build_model(&view, now_ms());
        if json {
            println!("{}", serde_json::to_string_pretty(&model)?);
        } else {
            print!("{}", dump(&model));
        }
        return Ok(());
    }
    #[cfg(target_os = "macos")]
    {
        if args.install {
            return login::install(config.as_deref());
        }
        if args.uninstall {
            return login::uninstall();
        }
        gui::run(config, args.port)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (config, args.port, args.install, args.uninstall);
        anyhow::bail!(
            "The menu bar item is macOS only. Here, `drawdown line` fits a status bar and `drawdown serve` runs the dashboard."
        )
    }
}

/// `--read-once` exits with this when the config file cannot be read.
const READ_ONCE_NO_CONFIG: i32 = 3;

/// One reading through `collect_and_record`, which saves it for the item to pick up, then exit.
fn read_once(config: Option<&std::path::Path>) -> ! {
    let (cfg, path, _) = match crate::config::load_config(config) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("drawdown menubar: {e:#}");
            std::process::exit(READ_ONCE_NO_CONFIG);
        }
    };
    let rt = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("drawdown menubar: could not start a reading: {e}");
            std::process::exit(1);
        }
    };
    rt.block_on(crate::providers::collect_and_record(&cfg.accounts, &path));
    std::process::exit(0)
}

/// When the reading was taken: the report's own time, or failing that when its file was written.
fn read_time(report: &DrawdownReport, written_at: std::time::SystemTime) -> i64 {
    parse_ms(&report.generated_at).unwrap_or_else(|| system_ms(written_at))
}

fn system_ms(t: std::time::SystemTime) -> i64 {
    t.duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

/* ---------------------------------------------------------------- the model */

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    OpenDashboard,
    OpenLimits,
    OpenAccounts,
    ReadNow,
    Quit,
}

impl Action {
    /// Where in the dashboard it opens.
    #[cfg(target_os = "macos")]
    pub fn fragment(self) -> &'static str {
        match self {
            Action::OpenLimits => "#limits",
            Action::OpenAccounts => "#accounts",
            _ => "",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RowKind {
    /// The verdict's headline, in bold.
    Headline,
    /// A line of plain grey text.
    Note,
    /// A provider's name above its limits.
    Section,
    /// One limit: mark, account, limit, percent left, reset.
    Limit,
    /// An account with no limits to show: mark, account, its state.
    Account,
    Command,
    Separator,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Row {
    pub kind: RowKind,
    pub cells: Vec<String>,
    pub enabled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub action: Option<Action>,
}

impl Row {
    fn text(kind: RowKind, text: impl Into<String>, action: Option<Action>) -> Row {
        Row { kind, cells: vec![text.into()], enabled: action.is_some(), action }
    }

    fn separator() -> Row {
        Row { kind: RowKind::Separator, cells: Vec::new(), enabled: false, action: None }
    }

    /// The row as one line of plain text, cells separated by two spaces.
    pub fn plain(&self) -> String {
        self.cells.iter().filter(|c| !c.is_empty()).cloned().collect::<Vec<_>>().join("  ")
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Bar {
    /// Text beside the icon: the tightest limit's percentage left, "12% low", "Spent", or nothing
    /// while there is no limit to show.
    pub title: String,
    /// How high the icon's level stands: 4 above three quarters left, 0 when a limit is spent.
    pub level: u8,
    /// A limit is low, on course to run out before it resets, or spent.
    pub attention: bool,
    /// The reading is more than 15 minutes old: the icon is drawn faint.
    pub stale: bool,
    pub tooltip: String,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct MenuModel {
    pub bar: Bar,
    pub rows: Vec<Row>,
}

/// What the item knows at a moment.
pub struct View<'a> {
    /// The last good reading, if there is one.
    pub report: Option<&'a DrawdownReport>,
    /// When it was taken (ms).
    pub read_at: Option<i64>,
    /// A reading is under way.
    pub reading: bool,
    /// The reading under way is one the user asked for with "Read now": the bar says so, because
    /// the menu closes on the click and nothing else would show it was heard.
    pub asked: bool,
    /// What went wrong with the last attempt, if it failed.
    pub problem: Option<String>,
}

pub fn build_model(v: &View, now: i64) -> MenuModel {
    let stale = v.read_at.is_some_and(|t| now - t > STALE_AFTER_MS);
    let head = verdict(v.report, None, now);
    let mut rows = vec![Row::text(RowKind::Headline, head.head.clone(), Some(Action::OpenDashboard))];
    for line in wrap(&head.sub, WRAP).into_iter().chain(head.aside.iter().flat_map(|a| wrap(a, WRAP))) {
        rows.push(Row::text(RowKind::Note, line, None));
    }

    if let Some(report) = v.report {
        let limits = all_limits(report, None, now);
        for prov in PROVIDER_ORDER {
            let accounts = real_accounts(report, Some(prov));
            if accounts.is_empty() {
                continue;
            }
            rows.push(Row::separator());
            rows.push(Row::text(RowKind::Section, provider_name(prov), None));
            for snap in accounts {
                let mut mine: Vec<&Limit> = limits.iter().filter(|x| x.snap.account.id == snap.account.id).collect();
                if mine.is_empty() {
                    rows.push(account_row(snap));
                    continue;
                }
                mine.sort_by_key(|x| (win_rank(&x.b.window), x.group.clone()));
                rows.extend(mine.into_iter().map(|x| limit_row(x, now)));
            }
        }
    }

    // The routing suggestion's place: see `use_next_row`.
    if let Some(row) = use_next_row(v.report) {
        rows.push(Row::separator());
        rows.push(row);
    }

    rows.push(Row::separator());
    if let Some(status) = status_text(v, now) {
        rows.extend(wrap(&status, WRAP).into_iter().map(|l| Row::text(RowKind::Note, l, None)));
    }
    let mut read = Row::text(RowKind::Command, "Read now", Some(Action::ReadNow));
    read.enabled = !v.reading;
    rows.push(read);
    rows.push(Row::text(RowKind::Command, "Open dashboard", Some(Action::OpenDashboard)));
    rows.push(Row::separator());
    rows.push(Row::text(RowKind::Command, "Quit drawdown", Some(Action::Quit)));

    let mut bar = bar(v.report, now);
    if v.reading && v.asked {
        bar.title = "Reading…".into();
    }
    bar.stale = stale;
    bar.tooltip = match status_text(v, now) {
        Some(s) => format!("drawdown: {} {s}", head.head),
        None => format!("drawdown: {}", head.head),
    };
    MenuModel { bar, rows }
}

/// The routing suggestion (`drawdown next`), shown above the reading status: the account with
/// the most room for the time left, across every provider. A suggestion only.
fn use_next_row(report: Option<&DrawdownReport>) -> Option<Row> {
    let routing = report?.routing.as_ref()?;
    let best = routing.ranked.iter().find(|c| Some(&c.account_id) == routing.best.as_ref())?;
    Some(Row::text(
        RowKind::Note,
        format!("Most room: {} ({}% left). {}", best.label, pct(best.binding.remaining_pct), best.command),
        None,
    ))
}

fn bar(report: Option<&DrawdownReport>, now: i64) -> Bar {
    let mut bar = Bar { title: String::new(), level: 4, attention: false, stale: false, tooltip: String::new() };
    let Some(report) = report else {
        return bar;
    };
    let limits = all_limits(report, None, now);
    // What is left where the work is going: of each provider's headline limit, the tightest.
    // A model-specific limit or an idle account running out shows in the menu, not up here.
    let heads: Vec<&Limit> = PROVIDER_ORDER.iter().filter_map(|p| headline_limit(report, &limits, *p)).collect();
    let Some(worst) = tightest(heads) else {
        return bar;
    };
    let left = worst.b.remaining_percent;
    bar.level = level_of(left, worst.status);
    bar.attention = worst.status != Status::Ok;
    // Always the number; a word beside it once it needs attention, so it reads without colour.
    bar.title = match worst.status {
        Status::Spent => "Spent".into(),
        Status::Crit | Status::Warn => format!("{}% low", pct(left)),
        Status::Ok => format!("{}%", pct(left)),
    };
    bar
}

fn level_of(left: f64, status: Status) -> u8 {
    match left {
        _ if status == Status::Spent => 0,
        l if l < 25.0 => 1,
        l if l < 50.0 => 2,
        l if l < 75.0 => 3,
        _ => 4,
    }
}

/// "16:20" today, "Fri 04:23" within the week, "Fri 18 Dec 04:23" beyond it.
fn short_when(ms: i64, now: i64) -> String {
    let (d, today) = (local(ms), local(now).date_naive());
    let fmt = if d.date_naive() == today {
        "%H:%M"
    } else if ms - now < 6 * 86_400_000 {
        "%a %H:%M"
    } else {
        "%a %-d %b %H:%M"
    };
    d.format(fmt).to_string()
}

fn limit_row(x: &Limit, now: i64) -> Row {
    let mark = if x.status == Status::Ok { "" } else { "!" };
    // Every row's last column starts with its reset, so the column reads down evenly; a limit on
    // course to run out first says when, as the estimate it is.
    let reset = match x.pace.map(|p| p.kind) {
        Some(PaceKind::Short { out_at, .. }) if x.status != Status::Ok => {
            let r = reset_text(x, now);
            let out = format!("on pace to run out by {}", short_when(out_at, now));
            if r.is_empty() { out } else { format!("{r}, {out}") }
        }
        _ => reset_text(x, now),
    };
    Row {
        kind: RowKind::Limit,
        cells: vec![
            mark.into(),
            x.snap.account.label.clone(),
            limit_label(x),
            format!("{}%", pct(x.b.remaining_percent)),
            reset,
        ],
        enabled: true,
        action: Some(Action::OpenLimits),
    }
}

fn account_row(snap: &AccountSnapshot) -> Row {
    let (word, tone, _) = state_of(snap);
    let state = if word == "Live" { "No limits reported" } else { word };
    Row {
        kind: RowKind::Account,
        cells: vec![if tone == Status::Ok { "" } else { "!" }.into(), snap.account.label.clone(), state.into()],
        enabled: true,
        action: Some(Action::OpenAccounts),
    }
}

/// How fresh the reading is, or why it is not.
fn status_text(v: &View, now: i64) -> Option<String> {
    if v.reading {
        return Some("Reading now…".into());
    }
    if let Some(p) = &v.problem {
        return Some(p.clone());
    }
    let t = v.read_at?;
    Some(if now - t > STALE_AFTER_MS {
        format!("Last read {}, {} ago", when(t), countdown(now - t))
    } else {
        format!("Read {}", when(t))
    })
}

/// Breaks text into menu rows: each sentence on a row of its own, and a sentence longer than
/// `width` characters broken at spaces.
fn wrap(text: &str, width: usize) -> Vec<String> {
    let mut lines = Vec::new();
    for sentence in text.split_inclusive(". ") {
        let mut cur = String::new();
        for word in sentence.split_whitespace() {
            if !cur.is_empty() && cur.chars().count() + 1 + word.chars().count() > width {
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
    }
    lines
}

/// The accounts a new reading could not read (an error and no limits) go back to their last good
/// reading. Returns the merged report and, for each account kept, its label and when it was read.
#[cfg(any(target_os = "macos", test))]
pub fn keep_last_good(prev: Option<&DrawdownReport>, mut next: DrawdownReport) -> (DrawdownReport, Vec<(String, String)>) {
    let mut kept = Vec::new();
    if let Some(prev) = prev {
        for snap in next.accounts.iter_mut() {
            if snap.auth_status != crate::model::AuthStatus::Error || !snap.buckets.is_empty() {
                continue;
            }
            if let Some(old) = prev.accounts.iter().find(|o| o.account.id == snap.account.id && !o.buckets.is_empty()) {
                kept.push((old.account.label.clone(), old.collected_at.clone()));
                *snap = old.clone();
            }
        }
    }
    (next, kept)
}

/// The status line for accounts kept from an earlier reading.
#[cfg(any(target_os = "macos", test))]
pub fn kept_problem(kept: &[(String, String)]) -> Option<String> {
    let hhmm = |iso: &str| {
        parse_ms(iso).map(|t| local(t).format("%H:%M").to_string()).unwrap_or_default()
    };
    match kept {
        [] => None,
        [(label, at)] => Some(format!("{label} could not be read. Showing its reading from {}.", hhmm(at))),
        many => Some(format!(
            "{} accounts could not be read. Showing their readings from {} and earlier.",
            many.len(),
            many.iter().map(|(_, at)| at.as_str()).max().map(hhmm).unwrap_or_default()
        )),
    }
}

/// The menu as text, for `--dump`: columns padded with spaces so they line up in a terminal.
pub fn dump(m: &MenuModel) -> String {
    let b = &m.bar;
    let mut flags = Vec::new();
    if b.attention {
        flags.push("needs attention");
    }
    if b.stale {
        flags.push("faint: reading is old");
    }
    let flags = if flags.is_empty() { String::new() } else { format!(", {}", flags.join(", ")) };
    let mut out = format!("Menu bar:  [icon: level {} of 4{flags}]  {}\n", b.level, b.title);
    out.push_str(&format!("Tooltip:   {}\n\n", b.tooltip));

    let tabled: Vec<&Row> = m.rows.iter().filter(|r| r.kind == RowKind::Limit).collect();
    let width = |i: usize| tabled.iter().map(|r| r.cells[i].chars().count()).max().unwrap_or(0);
    let account_w = m
        .rows
        .iter()
        .filter(|r| matches!(r.kind, RowKind::Limit | RowKind::Account))
        .map(|r| r.cells[1].chars().count())
        .max()
        .unwrap_or(0);
    let (limit_w, left_w) = (width(2), width(3));
    for r in &m.rows {
        let line = match r.kind {
            RowKind::Separator => "─".repeat(40),
            RowKind::Limit => format!(
                "{:<1}  {:<account_w$}  {:<limit_w$}  {:>left_w$}  {}",
                r.cells[0], r.cells[1], r.cells[2], r.cells[3], r.cells[4]
            ),
            RowKind::Account => format!("{:<1}  {:<account_w$}  {}", r.cells[0], r.cells[1], r.cells[2]),
            _ => r.plain(),
        };
        let line = if !r.enabled && r.kind != RowKind::Separator && r.kind != RowKind::Note && r.kind != RowKind::Section {
            format!("{line}  (dimmed)")
        } else {
            line
        };
        out.push_str(line.trim_end());
        out.push('\n');
    }
    out
}

/* --------------------------------------------------------------------- icon */

/// The drawdown glyph as RGBA, 32 pixels square (16 points at 2 pixels per point): the product's
/// mark, the water-level symbol (a triangle pointing down, its tip resting on a short level line),
/// standing over a baseline. It is a template, so only alpha matters and the system colours it to
/// suit a light or dark bar. `level` 4 to 0 sets how high the level stands: near the top with
/// plenty left, falling a step at a time, and at 0 (a limit spent) the level line lies on the
/// baseline. `faint` draws it at under half strength for an old reading.
///
/// The level line and the baseline are two whole pixel rows each, and the levels are four rows
/// apart, so the lines stay crisp and the levels stay apart at 1x too, where AppKit draws the image
/// at half size.
#[cfg(any(target_os = "macos", test))]
pub fn glyph(level: u8, faint: bool) -> Vec<u8> {
    const S: usize = 32;
    // Pixel coordinates, y downwards, as (left, right, top, bottom). The baseline: rows 28 and 29,
    // from x 2 to 30.
    let base = (2.0, 30.0, 28.0, 30.0);
    // The level line: two rows from x 6 to 26, its top row at `top`; on the baseline at 0.
    let top = [28.0, 24.0, 20.0, 16.0, 12.0][level.min(4) as usize];
    let line = (6.0, 26.0, top, top + 2.0);
    // The triangle, in the mark's proportions: 12 wide at its base and 10 tall, its tip on the
    // level line at the middle.
    let (tri_w, tri_h, mid) = (12.0, 10.0, 16.0);
    let strength = if faint { 0.45 } else { 1.0 };

    let in_rect = |(l, r, t, b): (f64, f64, f64, f64), x: f64, y: f64| (l..r).contains(&x) && (t..b).contains(&y);
    let in_tri = |x: f64, y: f64| {
        // 1 along the base, 0 at the tip.
        let k = (top - y) / tri_h;
        (0.0..=1.0).contains(&k) && (x - mid).abs() <= k * tri_w / 2.0
    };

    let mut rgba = vec![0u8; S * S * 4];
    const N: usize = 4; // samples per pixel side
    for py in 0..S {
        for px in 0..S {
            let mut hits = 0;
            for sy in 0..N {
                for sx in 0..N {
                    let x = px as f64 + (sx as f64 + 0.5) / N as f64;
                    let y = py as f64 + (sy as f64 + 0.5) / N as f64;
                    if in_tri(x, y) || in_rect(line, x, y) || in_rect(base, x, y) {
                        hits += 1;
                    }
                }
            }
            let alpha = (hits as f64 / (N * N) as f64 * strength * 255.0).round() as u8;
            rgba[(py * S + px) * 4 + 3] = alpha;
        }
    }
    rgba
}

/* ---------------------------------------------------------------- readings */

/// What the menu bar's poller does next.
#[cfg(any(target_os = "macos", test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// Someone else saved a reading (written at this time): show it instead of reading.
    Adopt(std::time::SystemTime),
    /// Read every account now.
    Collect,
    /// Nothing to do for this long; then look again.
    Wait(std::time::Duration),
}

/// `shown_at`: when the reading on show was taken. `seen`: the file time of the saved reading last
/// shown or written here. `written`: the saved reading's file time now. `others`: someone else has
/// been saving readings, so their next one is waited for (half an interval more, at least 30
/// seconds) before reading here. Between readings the poller looks at the file once a minute.
#[cfg(any(target_os = "macos", test))]
pub fn next_step(
    now: std::time::SystemTime,
    shown_at: Option<std::time::SystemTime>,
    seen: Option<std::time::SystemTime>,
    written: Option<std::time::SystemTime>,
    others: bool,
    interval: std::time::Duration,
) -> Step {
    use std::time::Duration;
    if let Some(w) = written.filter(|w| Some(*w) != seen) {
        return Step::Adopt(w);
    }
    let wait = if others { interval + (interval / 2).max(Duration::from_secs(30)) } else { interval };
    match shown_at.map(|t| t + wait).and_then(|due| due.duration_since(now).ok()) {
        Some(left) if !left.is_zero() => Step::Wait(left.min(Duration::from_secs(60))),
        _ => Step::Collect,
    }
}

/* ------------------------------------------------------------ start at login */

#[cfg(any(target_os = "macos", test))]
mod login {
    use super::LAUNCH_AGENT_LABEL;
    use std::path::{Path, PathBuf};

    /// Variables that decide where drawdown keeps its files, plus `PATH`, which launchd would
    /// otherwise cut down to the system folders, so the provider CLIs could not be found.
    pub const CARRIED_ENV: [&str; 7] = [
        "PATH",
        "DRAWDOWN_CONFIG_DIR",
        "DRAWDOWN_DATA_DIR",
        "TALLY_CONFIG_DIR",
        "TALLY_DATA_DIR",
        "XDG_CONFIG_HOME",
        "XDG_DATA_HOME",
    ];

    pub fn plist_path(home: &Path) -> PathBuf {
        home.join("Library").join("LaunchAgents").join(format!("{LAUNCH_AGENT_LABEL}.plist"))
    }

    fn xml(s: &str) -> String {
        s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
    }

    /// The LaunchAgent: run `drawdown menubar` once when the user logs in, and not again if it
    /// quits (no keep-alive), so "Quit drawdown" means quit.
    pub fn plist(exe: &Path, config: Option<&Path>, env: &[(String, String)], log: &Path) -> String {
        let mut args = vec![exe.display().to_string()];
        if let Some(c) = config {
            args.push("--config".into());
            args.push(c.display().to_string());
        }
        args.push("menubar".into());
        let args: String = args.iter().map(|a| format!("\t\t<string>{}</string>\n", xml(a))).collect();
        let env: String = env
            .iter()
            .map(|(k, v)| format!("\t\t<key>{}</key>\n\t\t<string>{}</string>\n", xml(k), xml(v)))
            .collect();
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>Label</key>
	<string>{label}</string>
	<key>ProgramArguments</key>
	<array>
{args}	</array>
	<key>EnvironmentVariables</key>
	<dict>
{env}	</dict>
	<key>RunAtLoad</key>
	<true/>
	<key>KeepAlive</key>
	<false/>
	<key>ProcessType</key>
	<string>Interactive</string>
	<key>LimitLoadToSessionType</key>
	<string>Aqua</string>
	<key>StandardOutPath</key>
	<string>{log}</string>
	<key>StandardErrorPath</key>
	<string>{log}</string>
</dict>
</plist>
"#,
            label = LAUNCH_AGENT_LABEL,
            log = xml(&log.display().to_string()),
        )
    }

    #[cfg(target_os = "macos")]
    fn launchctl(args: &[&str]) -> std::io::Result<std::process::ExitStatus> {
        std::process::Command::new("launchctl")
            .args(args)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
    }

    #[cfg(target_os = "macos")]
    fn gui_domain() -> anyhow::Result<String> {
        let out = std::process::Command::new("id").arg("-u").output()?;
        let uid = String::from_utf8_lossy(&out.stdout).trim().to_string();
        anyhow::ensure!(!uid.is_empty() && uid.chars().all(|c| c.is_ascii_digit()), "Could not tell the user ID");
        Ok(format!("gui/{uid}"))
    }

    #[cfg(target_os = "macos")]
    pub fn install(config: Option<&Path>) -> anyhow::Result<()> {
        use anyhow::Context;
        let exe = std::env::current_exe()?.canonicalize()?;
        let config = config.map(|c| c.canonicalize().unwrap_or_else(|_| c.to_path_buf()));
        let env: Vec<(String, String)> = CARRIED_ENV
            .iter()
            .filter_map(|k| std::env::var(k).ok().filter(|v| !v.is_empty()).map(|v| (k.to_string(), v)))
            .collect();
        let log = crate::config::data_dir().join("menubar.log");
        let path = plist_path(&crate::config::home_dir());
        std::fs::create_dir_all(path.parent().unwrap())?;
        if let Some(dir) = log.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = path.with_extension("plist.tmp");
        std::fs::write(&tmp, plist(&exe, config.as_deref(), &env, &log))?;
        std::fs::rename(&tmp, &path).with_context(|| format!("Could not write {}", path.display()))?;

        let domain = gui_domain()?;
        // Replace a copy loaded earlier, then load this one; RunAtLoad starts it now.
        let _ = launchctl(&["bootout", &format!("{domain}/{LAUNCH_AGENT_LABEL}")]);
        let status = launchctl(&["bootstrap", &domain, &path.display().to_string()])?;
        anyhow::ensure!(status.success(), "launchctl could not load {}", path.display());
        println!("drawdown menubar now starts when you log in, and is starting now.");
        println!("It runs {}. If you move or replace that file, run `drawdown menubar --install` again.", exe.display());
        println!("To stop it starting at login: drawdown menubar --uninstall");
        Ok(())
    }

    #[cfg(target_os = "macos")]
    pub fn uninstall() -> anyhow::Result<()> {
        let path = plist_path(&crate::config::home_dir());
        let domain = gui_domain()?;
        let _ = launchctl(&["bootout", &format!("{domain}/{LAUNCH_AGENT_LABEL}")]);
        if path.exists() {
            std::fs::remove_file(&path)?;
            println!("drawdown menubar no longer starts at login, and the copy started at login has quit.");
        } else {
            println!("drawdown menubar was not set to start at login.");
        }
        Ok(())
    }
}

/* ---------------------------------------------------------- the macOS item */

/// The menu's text layout: a monospaced-digit font, so percentages and times keep their width,
/// and tab stops, so the limit rows line up in columns although the font is proportional.
#[cfg(target_os = "macos")]
mod rich {
    use objc2::rc::Retained;
    use objc2::runtime::AnyObject;
    use objc2::AllocAnyThread;
    use objc2_app_kit::{
        NSAttributedStringNSStringDrawing, NSFont, NSFontAttributeName, NSFontWeightRegular,
        NSFontWeightSemibold, NSMutableParagraphStyle, NSParagraphStyleAttributeName,
        NSTextAlignment, NSTextTab,
    };
    use objc2_foundation::{NSArray, NSAttributedString, NSDictionary, NSString};

    pub struct Fonts {
        pub body: Retained<NSFont>,
        pub bold: Retained<NSFont>,
    }

    impl Fonts {
        /// The menu's own font size, so the rows match every other menu.
        pub fn new() -> Fonts {
            let size = NSFont::menuFontOfSize(0.0).pointSize();
            // SAFETY: reading AppKit's font weight constants.
            let (regular, semibold) = unsafe { (NSFontWeightRegular, NSFontWeightSemibold) };
            Fonts {
                body: NSFont::monospacedDigitSystemFontOfSize_weight(size, regular),
                bold: NSFont::systemFontOfSize_weight(size, semibold),
            }
        }
    }

    fn styled(text: &str, font: &NSFont, style: Option<&NSMutableParagraphStyle>) -> Retained<NSAttributedString> {
        // SAFETY: the keys are AppKit's attribute names and each value has the type its key takes.
        unsafe {
            let font: &AnyObject = font;
            let mut keys: Vec<&NSString> = vec![NSFontAttributeName];
            let mut values: Vec<&AnyObject> = vec![font];
            if let Some(style) = style {
                keys.push(NSParagraphStyleAttributeName);
                values.push(style);
            }
            let attrs = NSDictionary::from_slices(&keys, &values);
            NSAttributedString::new_with_attributes(&NSString::from_str(text), &attrs)
        }
    }

    pub fn width(text: &str, font: &NSFont) -> f64 {
        styled(text, font, None).size().width
    }

    pub fn bold(text: &str, fonts: &Fonts) -> Retained<NSAttributedString> {
        styled(text, &fonts.bold, None)
    }

    /// Cells joined by tabs, with a tab stop for each: `(x, right_aligned)`.
    pub fn columns(cells: &[String], stops: &[(f64, bool)], font: &NSFont) -> Retained<NSAttributedString> {
        let tabs: Vec<Retained<NSTextTab>> = stops
            .iter()
            .map(|&(x, right)| {
                let align = if right { NSTextAlignment::Right } else { NSTextAlignment::Left };
                // SAFETY: an empty options dictionary is valid.
                unsafe { NSTextTab::initWithTextAlignment_location_options(NSTextTab::alloc(), align, x, &NSDictionary::new()) }
            })
            .collect();
        let style = NSMutableParagraphStyle::new();
        style.setTabStops(Some(&NSArray::from_retained_slice(&tabs)));
        styled(&cells.join("\t"), font, Some(&style))
    }
}

#[cfg(target_os = "macos")]
mod gui {
    use super::*;
    use crate::config::{data_dir, last_report_written_at, load_config};
    use std::path::Path;
    use std::process::{Child, Command, Stdio};
    use std::sync::mpsc::{channel, Receiver, RecvTimeoutError};
    use std::sync::Arc;
    use std::time::{Duration, Instant, SystemTime};
    use tao::event::{Event, StartCause};
    use tao::event_loop::{ControlFlow, EventLoopBuilder, EventLoopProxy};
    use tao::platform::macos::{ActivationPolicy, EventLoopExtMacOS};
    use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
    use tray_icon::{Icon, TrayIcon, TrayIconBuilder, TrayIconEvent};

    enum UserEvent {
        Reading(Reading),
        Menu(MenuEvent),
        /// The pointer is over the item: freshen the countdowns before the menu opens.
        Hover,
    }

    enum Reading {
        Started,
        Done { report: Box<DrawdownReport>, read_at: i64 },
        Failed { message: String },
    }

    enum Request {
        ReadNow,
    }

    /// Everything the item shows comes from here; the menu is rebuilt from it.
    #[derive(Default)]
    struct State {
        report: Option<DrawdownReport>,
        read_at: Option<i64>,
        reading: bool,
        asked: bool,
        problem: Option<String>,
    }

    impl State {
        fn apply(&mut self, r: Reading) {
            match r {
                Reading::Started => self.reading = true,
                Reading::Done { report, read_at } => {
                    let (merged, kept) = keep_last_good(self.report.as_ref(), *report);
                    self.problem = kept_problem(&kept);
                    self.report = Some(merged);
                    self.read_at = Some(read_at);
                    self.reading = false;
                    self.asked = false;
                }
                Reading::Failed { message } => {
                    self.reading = false;
                    self.asked = false;
                    self.problem = Some(match self.read_at {
                        Some(t) => format!("{message} Showing the reading from {}.", local(t).format("%H:%M")),
                        None => message,
                    });
                }
            }
        }

        fn model(&self) -> MenuModel {
            let view = View {
                report: self.report.as_ref(),
                read_at: self.read_at,
                reading: self.reading,
                asked: self.asked,
                problem: self.problem.clone(),
            };
            build_model(&view, now_ms())
        }
    }

    pub fn run(config: Option<PathBuf>, port: u16) -> Result<()> {
        let Some(_lock) = single_instance()? else {
            eprintln!("drawdown menubar is already running.");
            return Ok(());
        };

        let mut event_loop = EventLoopBuilder::<UserEvent>::with_user_event().build();
        // A status item only: no Dock icon, no app menu, and no taking focus at launch.
        event_loop.set_activation_policy(ActivationPolicy::Accessory);
        event_loop.set_dock_visibility(false);
        event_loop.set_activate_ignoring_other_apps(false);

        let proxy = event_loop.create_proxy();
        MenuEvent::set_event_handler(Some(Arc::new(move |e: MenuEvent| {
            let _ = proxy.send_event(UserEvent::Menu(e));
        })));
        // Every tray event goes through a handler, or they would pile up in an unread channel.
        let proxy = event_loop.create_proxy();
        TrayIconEvent::set_event_handler(Some(move |e: TrayIconEvent| {
            if matches!(e, TrayIconEvent::Enter { .. }) {
                let _ = proxy.send_event(UserEvent::Hover);
            }
        }));

        let (requests, inbox) = channel();
        let proxy = event_loop.create_proxy();
        let poller_config = config.clone();
        std::thread::Builder::new()
            .name("drawdown-poller".into())
            .spawn(move || poller(poller_config, proxy, inbox))?;

        let mut state = State::default();
        let mut ui: Option<Ui> = None;
        let mut quitting = false;
        event_loop.run(move |event, _, control_flow| {
            match event {
                Event::NewEvents(StartCause::Init) => match Ui::new(&state.model()) {
                    Ok(u) => ui = Some(u),
                    Err(e) => {
                        eprintln!("drawdown menubar: could not add the menu bar item: {e:#}");
                        quitting = true;
                    }
                },
                Event::NewEvents(StartCause::ResumeTimeReached { .. }) | Event::UserEvent(UserEvent::Hover) => {
                    if let Some(ui) = ui.as_mut() {
                        ui.show(&state.model());
                    }
                }
                Event::UserEvent(UserEvent::Reading(r)) => {
                    state.apply(r);
                    if let Some(ui) = ui.as_mut() {
                        ui.show(&state.model());
                    }
                }
                Event::UserEvent(UserEvent::Menu(e)) => {
                    let Some(ui) = ui.as_mut() else { return };
                    match ui.action_of(&e) {
                        Some(Action::ReadNow) if !state.reading => {
                            eprintln!("drawdown menubar: Read now clicked");
                            let _ = requests.send(Request::ReadNow);
                            state.reading = true;
                            state.asked = true;
                            ui.show(&state.model());
                        }
                        Some(Action::Quit) => {
                            ui.stop_dashboard();
                            quitting = true;
                        }
                        Some(a @ (Action::OpenDashboard | Action::OpenLimits | Action::OpenAccounts)) => {
                            ui.open_dashboard(port, config.as_deref(), a.fragment());
                        }
                        _ => {}
                    }
                }
                _ => {}
            }
            *control_flow = if quitting { ControlFlow::Exit } else { ControlFlow::WaitUntil(next_minute()) };
        })
    }

    /// Countdowns in the menu change once a minute, so the item wakes on the minute and not between.
    fn next_minute() -> Instant {
        let into = now_ms().rem_euclid(60_000) as u64;
        Instant::now() + Duration::from_millis(60_000 - into + 20)
    }

    /// One menu bar item per data folder: a second copy (say, one started at login and one by
    /// hand) quits at once.
    fn single_instance() -> Result<Option<std::fs::File>> {
        let dir = data_dir();
        std::fs::create_dir_all(&dir)?;
        let file = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(dir.join("menubar.lock"))?;
        match file.try_lock() {
            Ok(()) => Ok(Some(file)),
            Err(std::fs::TryLockError::WouldBlock) => Ok(None),
            Err(std::fs::TryLockError::Error(e)) => Err(e.into()),
        }
    }

    /* ----------------------------------------------------------- readings */

    /// Reads on the configured interval on its own thread, and tells the UI. If another process
    /// keeps saving readings, it shows those and reads itself only when they stop. The thread
    /// sleeps between steps: at most a minute, or until "Read now".
    fn poller(config: Option<PathBuf>, proxy: EventLoopProxy<UserEvent>, inbox: Receiver<Request>) {
        let send = |r: Reading| {
            let _ = proxy.send_event(UserEvent::Reading(r));
        };
        // The saved reading we last showed or wrote, by its file time.
        let mut seen: Option<SystemTime> = None;
        // When the reading on show was taken.
        let mut shown_at: Option<SystemTime> = None;
        // Whether someone else is saving readings.
        let mut others = false;

        loop {
            let step = next_step(
                SystemTime::now(),
                shown_at,
                seen,
                last_report_written_at(),
                others,
                poll_interval(config.as_deref()),
            );
            match step {
                Step::Adopt(written) => {
                    // Marked as seen even if it cannot be read, so a broken file is not retried in
                    // a loop; the next reading replaces it.
                    seen = Some(written);
                    if let Some(s) = load_last_report() {
                        // Our own first look at the file at launch is not someone else polling.
                        others = shown_at.is_some();
                        shown_at = Some(s.written_at);
                        send(Reading::Done { read_at: read_time(&s.report, s.written_at), report: Box::new(s.report) });
                    }
                    continue;
                }
                Step::Wait(pause) => match inbox.recv_timeout(pause) {
                    Ok(Request::ReadNow) => {}
                    Err(RecvTimeoutError::Timeout) => continue,
                    Err(RecvTimeoutError::Disconnected) => return,
                },
                Step::Collect => {}
            }
            // Asked for with "Read now" (just received, or waiting while a step ran): then the
            // reading asks each provider afresh instead of reusing its last answer.
            let mut asked = matches!(step, Step::Wait(_));
            while inbox.try_recv().is_ok() {
                asked = true;
            }

            send(Reading::Started);
            let began = Instant::now();
            let outcome = read_in_child(config.as_deref(), asked);
            if asked {
                eprintln!("drawdown menubar: the reading asked for took {:.1}s", began.elapsed().as_secs_f64());
            }
            // A "Read now" sent while this reading ran has been answered by it. Cleared before the
            // result is shown, so a click after that is never lost.
            while inbox.try_recv().is_ok() {}
            match outcome {
                Ok(()) => match load_last_report() {
                    Some(s) => {
                        seen = Some(s.written_at);
                        send(Reading::Done { read_at: read_time(&s.report, s.written_at), report: Box::new(s.report) });
                    }
                    None => send(Reading::Failed { message: "The reading was not saved.".into() }),
                },
                Err(message) => send(Reading::Failed { message }),
            }
            shown_at = Some(SystemTime::now());
            others = false;
        }
    }

    /// A reading that has not finished by then is stopped.
    const READING_TIMEOUT: Duration = Duration::from_secs(300);

    /// Runs one reading in a child of this binary, which saves it through `collect_and_record` and
    /// exits. A reading scans every session log and touches a hundred megabytes or more; in a child,
    /// all of it goes back to the system when the reading ends, and the item itself stays small.
    /// The child's errors go to the item's own stderr (the log, when started at login).
    fn read_in_child(config: Option<&Path>, fresh: bool) -> Result<(), String> {
        let started = std::env::current_exe().and_then(|exe| {
            let mut cmd = Command::new(exe);
            if let Some(c) = config {
                cmd.arg("--config").arg(c);
            }
            if fresh {
                cmd.env(crate::providers::FRESH_ENV, "1");
            }
            cmd.args(["menubar", "--read-once"]).stdin(Stdio::null()).stdout(Stdio::null()).spawn()
        });
        let mut child = match started {
            Ok(c) => c,
            Err(e) => {
                eprintln!("drawdown menubar: could not start a reading: {e}");
                return Err("Could not start a reading.".into());
            }
        };
        let deadline = Instant::now() + READING_TIMEOUT;
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(250)),
                Ok(None) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    eprintln!("drawdown menubar: a reading ran past {} minutes and was stopped", READING_TIMEOUT.as_secs() / 60);
                    return Err("The reading took too long and was stopped.".into());
                }
                Err(e) => {
                    eprintln!("drawdown menubar: lost track of a reading: {e}");
                    return Err("The reading stopped part way.".into());
                }
            }
        };
        match status.code() {
            Some(0) => Ok(()),
            Some(READ_ONCE_NO_CONFIG) => Err("Could not read the config file.".into()),
            _ => {
                eprintln!("drawdown menubar: a reading ended with {status}");
                Err("The reading stopped part way.".into())
            }
        }
    }

    fn poll_interval(config: Option<&Path>) -> Duration {
        let secs = load_config(config).map(|(c, _, _)| c.poll_interval_seconds).unwrap_or(120);
        Duration::from_secs(secs.max(30))
    }

    /* ----------------------------------------------------------------- UI */

    enum Item {
        Text(MenuItem),
        Separator,
    }

    struct Ui {
        tray: TrayIcon,
        items: Vec<Item>,
        shown: MenuModel,
        stops: Vec<(f64, bool)>,
        fonts: rich::Fonts,
        dashboard: Option<Child>,
    }

    impl Ui {
        fn new(model: &MenuModel) -> Result<Ui> {
            let fonts = rich::Fonts::new();
            let stops = stops_for(&model.rows, &fonts);
            let (menu, items) = build_menu(&model.rows, &stops, &fonts)?;
            let tray = TrayIconBuilder::new()
                .with_icon_templated(icon(&model.bar)?)
                .with_title(&model.bar.title)
                .with_tooltip(&model.bar.tooltip)
                .with_menu(Box::new(menu))
                .with_autosave_name(LAUNCH_AGENT_LABEL)
                .build()?;
            Ok(Ui { tray, items, shown: model.clone(), stops, fonts, dashboard: None })
        }

        /// Brings the item up to date, changing only what differs.
        fn show(&mut self, model: &MenuModel) {
            if *model == self.shown {
                return;
            }
            let (old, new) = (&self.shown.bar, &model.bar);
            if old.title != new.title {
                self.tray.set_title(Some(&new.title));
            }
            if (old.level, old.stale) != (new.level, new.stale) {
                if let Ok(i) = icon(new) {
                    let _ = self.tray.set_icon_templated(Some(i));
                }
            }
            if old.tooltip != new.tooltip {
                let _ = self.tray.set_tooltip(Some(&new.tooltip));
            }

            let stops = stops_for(&model.rows, &self.fonts);
            let same_shape = self.shown.rows.len() == model.rows.len()
                && self.shown.rows.iter().zip(&model.rows).all(|(a, b)| a.kind == b.kind && a.action == b.action);
            if same_shape {
                for ((item, old), new) in self.items.iter().zip(&self.shown.rows).zip(&model.rows) {
                    let Item::Text(item) = item else { continue };
                    let tabled = matches!(new.kind, RowKind::Limit | RowKind::Account);
                    if old.cells != new.cells || (tabled && stops != self.stops) {
                        set_label(item, new, &stops, &self.fonts);
                    }
                    if old.enabled != new.enabled {
                        item.set_enabled(new.enabled);
                    }
                }
            } else if let Ok((menu, items)) = build_menu(&model.rows, &stops, &self.fonts) {
                self.tray.set_menu(Some(Box::new(menu)));
                self.items = items;
            }
            self.stops = stops;
            self.shown = model.clone();
        }

        fn action_of(&self, e: &MenuEvent) -> Option<Action> {
            let i: usize = e.id.0.strip_prefix("row-")?.parse().ok()?;
            self.shown.rows.get(i)?.action
        }

        /// Opens the dashboard in the browser, first starting `drawdown serve` if nothing answers
        /// on its port. A server started here stops when the menu bar item quits.
        fn open_dashboard(&mut self, port: u16, config: Option<&Path>, fragment: &str) {
            let url = format!("http://127.0.0.1:{port}/{fragment}");
            let ours_running = self.dashboard.as_mut().is_some_and(|c| matches!(c.try_wait(), Ok(None)));
            if !listening(port) && !ours_running {
                let mut cmd = Command::new(std::env::current_exe().unwrap_or_else(|_| PathBuf::from("drawdown")));
                if let Some(c) = config {
                    cmd.arg("--config").arg(c);
                }
                cmd.args(["serve", "--port", &port.to_string()])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null());
                match cmd.spawn() {
                    Ok(child) => self.dashboard = Some(child),
                    Err(e) => eprintln!("drawdown menubar: could not start the dashboard: {e}"),
                }
            }
            // Wait for the server off the main thread, then hand the address to the browser.
            std::thread::spawn(move || {
                for _ in 0..50 {
                    if listening(port) {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
                let _ = Command::new("open").arg(&url).stdout(Stdio::null()).stderr(Stdio::null()).status();
            });
        }

        fn stop_dashboard(&mut self) {
            if let Some(mut child) = self.dashboard.take() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }

    fn listening(port: u16) -> bool {
        let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
        std::net::TcpStream::connect_timeout(&addr, Duration::from_millis(250)).is_ok()
    }

    fn icon(bar: &Bar) -> Result<Icon> {
        Ok(Icon::from_rgba_with_scale(glyph(bar.level, bar.stale), 32, 32, 2.0)?)
    }

    fn build_menu(rows: &[Row], stops: &[(f64, bool)], fonts: &rich::Fonts) -> Result<(Menu, Vec<Item>)> {
        let menu = Menu::new();
        let mut items = Vec::with_capacity(rows.len());
        for (i, row) in rows.iter().enumerate() {
            if row.kind == RowKind::Separator {
                menu.append(&PredefinedMenuItem::separator())?;
                items.push(Item::Separator);
                continue;
            }
            let item = MenuItem::with_id(format!("row-{i}"), row.plain(), row.enabled, None);
            set_label(&item, row, stops, fonts);
            menu.append(&item)?;
            items.push(Item::Text(item));
        }
        Ok((menu, items))
    }

    /// Headline in the menu's bold; limit and account rows in columns; the rest as plain text,
    /// which AppKit greys when the row is disabled.
    fn set_label(item: &MenuItem, row: &Row, stops: &[(f64, bool)], fonts: &rich::Fonts) {
        match row.kind {
            RowKind::Headline => item.set_attributed_title(Some(&rich::bold(&row.plain(), fonts))),
            RowKind::Limit | RowKind::Account => {
                item.set_attributed_title(Some(&rich::columns(&row.cells, stops, &fonts.body)))
            }
            _ => item.set_text(row.plain()),
        }
    }

    /// Tab stops for the limit rows, measured in the menu font: account and limit start at the
    /// left of their columns, the percentage lines up on its right edge, the reset text follows.
    fn stops_for(rows: &[Row], fonts: &rich::Fonts) -> Vec<(f64, bool)> {
        const GAP: f64 = 14.0;
        let widest = |col: usize, kinds: &[RowKind]| {
            rows.iter()
                .filter(|r| kinds.contains(&r.kind))
                .filter_map(|r| r.cells.get(col))
                .map(|c| rich::width(c, &fonts.body))
                .fold(0.0, f64::max)
        };
        let both = [RowKind::Limit, RowKind::Account];
        let limits = [RowKind::Limit];
        let mark = rich::width("!", &fonts.body) + 8.0;
        let account = mark + widest(1, &both) + GAP;
        let left = account + widest(2, &limits) + GAP + widest(3, &limits);
        vec![(mark, false), (account, false), (left, true), (left + GAP, false)]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::line::tests::{account, bucket, iso, mixed, report, NOW};
    use crate::model::AuthStatus;
    use chrono::Timelike;
    use std::path::Path;

    fn view(r: Option<&DrawdownReport>) -> View<'_> {
        View { report: r, read_at: Some(NOW - 60_000), reading: false, asked: false, problem: None }
    }

    fn texts(m: &MenuModel) -> Vec<String> {
        m.rows.iter().map(|r| r.plain()).collect()
    }

    #[test]
    fn the_bar_shows_the_tightest_limit_and_marks_trouble_in_words() {
        let r = mixed();
        let m = build_model(&view(Some(&r)), NOW);
        assert_eq!((m.bar.title.as_str(), m.bar.level, m.bar.attention), ("12% low", 1, true));

        let fine = report(vec![account("claude-a", "claude", "Personal", vec![bucket("5h", "Claude", "5h", 62.0, Some(190))])]);
        let m = build_model(&view(Some(&fine)), NOW);
        assert_eq!((m.bar.title.as_str(), m.bar.level, m.bar.attention), ("62%", 3, false));

        let spent = report(vec![account("claude-a", "claude", "Personal", vec![bucket("5h", "Claude", "5h", 0.0, Some(65))])]);
        let m = build_model(&view(Some(&spent)), NOW);
        assert_eq!((m.bar.title.as_str(), m.bar.level, m.bar.attention), ("Spent", 0, true));
    }

    #[test]
    fn a_spent_model_limit_or_an_idle_account_does_not_take_over_the_bar() {
        // The account has room for every model; only its premium-model allowance is gone.
        let r = report(vec![account(
            "claude-a",
            "claude",
            "Personal",
            vec![
                bucket("claude-7d", "Claude", "weekly", 40.0, Some(3 * 24 * 60)),
                bucket("claude-7d-fable", "Fable", "weekly", 0.0, Some(3 * 24 * 60)),
            ],
        )]);
        let m = build_model(&view(Some(&r)), NOW);
        assert_eq!(m.bar.title, "40%");
        // The spent limit is still in the menu, marked.
        assert!(m.rows.iter().any(|row| row.kind == RowKind::Limit && row.cells[0] == "!" && row.cells[3] == "0%"));
    }

    #[test]
    fn the_menu_has_the_verdict_then_each_provider_then_the_commands() {
        let r = mixed();
        let m = build_model(&view(Some(&r)), NOW);
        let t = texts(&m);
        assert_eq!(t[0], "Work weekly is down to 12%.");
        assert_eq!(m.rows[0].kind, RowKind::Headline);
        let claude = t.iter().position(|s| s == "Claude").unwrap();
        assert_eq!(m.rows[claude].kind, RowKind::Section);
        assert_eq!(m.rows[claude + 1].cells, vec!["", "Personal", "5-hour", "62%", "resets in 3h 10m"]);
        assert_eq!(m.rows[claude + 2].cells, vec!["", "Personal", "Weekly", "80%", "resets in 3d 0h"]);
        let codex = t.iter().position(|s| s == "Codex").unwrap();
        let low = &m.rows[codex + 2].cells;
        assert_eq!(low[..4], ["!", "Work", "Weekly", "12%"]);
        // 88% used with 70% of the week gone: on course to run out before the reset.
        assert!(low[4].starts_with("resets in 2d 3h, on pace to run out by "), "{}", low[4]);
        assert_eq!(m.rows[codex + 2].action, Some(Action::OpenLimits));
        let agy = t.iter().position(|s| s == "Antigravity").unwrap();
        assert_eq!(m.rows[agy + 1].cells, vec!["", "Google", "Gemini 5-hour", "100%", "untouched"]);
        // The read time is in local time, so only its start is fixed.
        let tail = &t[t.len() - 5..];
        assert!(tail[0].starts_with("Read "), "{}", tail[0]);
        assert_eq!(tail[1..], ["Read now", "Open dashboard", "", "Quit drawdown"]);
        assert_eq!(m.rows[m.rows.len() - 2].kind, RowKind::Separator);
    }

    #[test]
    fn running_out_before_the_reset_is_marked_with_its_time() {
        let r = report(vec![account("claude-a", "claude", "Personal", vec![
            bucket("7d", "Claude", "weekly", 40.0, Some(5 * 1440 + 14 * 60)),
        ])]);
        let m = build_model(&view(Some(&r)), NOW);
        let row = m.rows.iter().find(|r| r.kind == RowKind::Limit).unwrap();
        assert_eq!(row.cells[0], "!");
        assert!(row.cells[4].starts_with("resets in 5d 14h, on pace to run out by "), "{}", row.cells[4]);
        assert_eq!(m.bar.title, "40% low");
    }

    #[test]
    fn empty_states_use_the_dashboards_words() {
        let m = build_model(&View { report: None, read_at: None, reading: true, asked: false, problem: None }, NOW);
        assert_eq!(texts(&m)[0], "Reading your accounts.");
        assert_eq!(m.bar.title, "");
        assert!(texts(&m).contains(&"Reading now…".to_string()));
        // A reading the user asked for says so in the bar, where it shows with the menu closed.
        let r = mixed();
        let quiet = build_model(&View { report: Some(&r), read_at: Some(NOW), reading: true, asked: false, problem: None }, NOW);
        let asked = build_model(&View { report: Some(&r), read_at: Some(NOW), reading: true, asked: true, problem: None }, NOW);
        assert_ne!(quiet.bar.title, "Reading…");
        assert_eq!(asked.bar.title, "Reading…");
        assert!(!m.rows.iter().find(|r| r.action == Some(Action::ReadNow)).unwrap().enabled);

        let none = report(vec![]);
        let m = build_model(&view(Some(&none)), NOW);
        assert_eq!(texts(&m)[0], "Nothing to track yet.");
        assert_eq!(texts(&m)[1..4], [
            "Connect an account and drawdown starts tracking its",
            "limits, usage and cost.",
            "Run: drawdown connect",
        ]);

        let silent = report(vec![account("codex-a", "codex", "Work", vec![])]);
        let m = build_model(&view(Some(&silent)), NOW);
        assert_eq!(texts(&m)[0], "No live limits yet.");
        let row = m.rows.iter().find(|r| r.kind == RowKind::Account).unwrap();
        assert_eq!(row.cells, vec!["", "Work", "Waiting for a reading"]);
        assert_eq!(row.action, Some(Action::OpenAccounts));
    }

    #[test]
    fn an_old_reading_is_faint_and_says_how_old() {
        let r = mixed();
        let v = View { report: Some(&r), read_at: Some(NOW - 40 * 60_000), reading: false, asked: false, problem: None };
        let m = build_model(&v, NOW);
        assert!(m.bar.stale);
        assert!(texts(&m).iter().any(|t| t.starts_with("Last read ") && t.ends_with(", 40m ago")), "{:?}", texts(&m));
    }

    #[test]
    fn an_account_that_fails_keeps_its_last_good_reading() {
        let before = mixed();
        let mut after = mixed();
        after.accounts[1].auth_status = AuthStatus::Error;
        after.accounts[1].buckets.clear();
        after.accounts[1].collected_at = iso(NOW + 120_000);
        let (merged, kept) = keep_last_good(Some(&before), after);
        assert_eq!(merged.accounts[1].buckets.len(), 2);
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].0, "Work");
        let p = kept_problem(&kept).unwrap();
        assert!(p.starts_with("Work could not be read. Showing its reading from "), "{p}");

        // A failure with nothing to fall back on stays as it is.
        let mut alone = mixed();
        alone.accounts[1].auth_status = AuthStatus::Error;
        alone.accounts[1].buckets.clear();
        let (merged, kept) = keep_last_good(None, alone);
        assert!(merged.accounts[1].buckets.is_empty() && kept.is_empty());
    }

    #[test]
    fn dump_lines_the_columns_up() {
        let r = mixed();
        let d = dump(&build_model(&view(Some(&r)), NOW));
        assert!(d.starts_with("Menu bar:  [icon: level 1 of 4, needs attention]  12% low\n"), "{d}");
        assert!(d.contains("\n   Personal  5-hour          62%  resets in 3h 10m\n"), "{d}");
        assert!(d.contains("\n!  Work      Weekly          12%  resets in 2d 3h, on pace to run out by "), "{d}");
        assert!(d.contains("\n   Google    Gemini 5-hour  100%  untouched\n"), "{d}");
        assert!(d.ends_with("\nRead now\nOpen dashboard\n────────────────────────────────────────\nQuit drawdown\n"), "{d}");
    }

    #[test]
    fn sentences_start_rows_and_long_ones_wrap() {
        assert_eq!(wrap("one two three four", 9), vec!["one two", "three", "four"]);
        assert_eq!(wrap("It is low. It resets soon.", 40), vec!["It is low.", "It resets soon."]);
        assert!(wrap("", 9).is_empty());
    }

    #[test]
    fn run_out_times_are_short() {
        let at = |mins: i64| short_when(NOW + mins * 60_000, NOW);
        let local_now = local(NOW);
        // Later the same local day: the time alone.
        let minutes_left_today = 24 * 60 - (local_now.hour() * 60 + local_now.minute()) as i64;
        if minutes_left_today > 2 {
            assert_eq!(at(1).len(), 5);
        }
        // Within the week: the weekday; beyond it, the date as well.
        assert_eq!(at(3 * 1440).split(' ').count(), 2);
        assert_eq!(at(10 * 1440).split(' ').count(), 4);
    }

    #[test]
    fn the_glyph_falls_further_as_the_limit_runs_down() {
        let alpha = |img: &[u8], x: usize, y: usize| img[(y * 32 + x) * 4 + 3];
        let full = glyph(4, false);
        let spent = glyph(0, false);
        assert_eq!(full.len(), 32 * 32 * 4);
        // The baseline is two solid rows with nothing just above or below it.
        for x in 3..29 {
            assert_eq!((alpha(&full, x, 28), alpha(&full, x, 29)), (255, 255));
            assert_eq!(alpha(&full, x, 30), 0);
        }
        assert_eq!(alpha(&full, 16, 27), 0);
        // The level line: two solid rows near the top with room left, gone from there when spent,
        // where it lies on the baseline.
        for x in 7..25 {
            assert_eq!((alpha(&full, x, 12), alpha(&full, x, 13)), (255, 255));
            assert_eq!((alpha(&full, x, 14), alpha(&spent, x, 12)), (0, 0));
        }
        // The triangle stands on the line: high with room left, on the baseline when spent.
        assert_eq!((alpha(&full, 16, 7), alpha(&full, 16, 22)), (255, 0));
        assert_eq!((alpha(&spent, 16, 22), alpha(&spent, 16, 7)), (255, 0));
        // It narrows to its tip: nothing beside the tip, just above the line.
        assert_eq!(alpha(&full, 12, 11), 0);
        // Each level stands four rows under the one above it, so the five can be told apart.
        let tops: Vec<usize> =
            (0..=4).map(|l| (0..32).find(|y| alpha(&glyph(l, false), 16, *y) > 0).unwrap()).collect();
        assert_eq!(tops, vec![18, 14, 10, 6, 2]);
        // The corners stay empty.
        assert_eq!((alpha(&full, 30, 2), alpha(&full, 1, 2)), (0, 0));
        // Faint is the same shape at under half strength.
        assert_eq!(alpha(&glyph(4, true), 16, 28), 115);
    }

    /// A PNG of 8-bit RGB pixels, stored uncompressed: enough to look at the glyph.
    fn png(w: usize, h: usize, rgb: &[u8]) -> Vec<u8> {
        fn crc(data: &[u8]) -> u32 {
            let mut c = 0xffff_ffffu32;
            for &b in data {
                c ^= b as u32;
                for _ in 0..8 {
                    c = if c & 1 != 0 { 0xedb8_8320 ^ (c >> 1) } else { c >> 1 };
                }
            }
            !c
        }
        fn chunk(out: &mut Vec<u8>, kind: &[u8], data: &[u8]) {
            out.extend((data.len() as u32).to_be_bytes());
            let body = [kind, data].concat();
            out.extend(&body);
            out.extend(crc(&body).to_be_bytes());
        }
        let mut raw = Vec::new();
        for row in rgb.chunks(w * 3) {
            raw.push(0); // no filter
            raw.extend(row);
        }
        let mut z = vec![0x78, 0x01];
        let blocks: Vec<&[u8]> = raw.chunks(65_535).collect();
        for (i, block) in blocks.iter().enumerate() {
            let n = block.len() as u16;
            z.push((i + 1 == blocks.len()) as u8);
            z.extend(n.to_le_bytes());
            z.extend((!n).to_le_bytes());
            z.extend(*block);
        }
        let (mut a, mut b) = (1u32, 0u32);
        for &x in &raw {
            a = (a + x as u32) % 65_521;
            b = (b + a) % 65_521;
        }
        z.extend(((b << 16) | a).to_be_bytes());
        let mut ihdr = Vec::new();
        ihdr.extend((w as u32).to_be_bytes());
        ihdr.extend((h as u32).to_be_bytes());
        ihdr.extend([8, 2, 0, 0, 0]);
        let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
        chunk(&mut out, b"IHDR", &ihdr);
        chunk(&mut out, b"IDAT", &z);
        chunk(&mut out, b"IEND", &[]);
        out
    }

    /// Writes levels 4 to 0, then 4 and 1 faint, as PNGs on a light and a dark bar, for looking
    /// at: set DRAWDOWN_ICON_DUMP to a folder and run
    /// `cargo test --release -- --ignored dump_the_glyphs`. One sheet eight times the size, and the
    /// true size at 2x and at 1x, where AppKit draws the image at half size.
    #[test]
    #[ignore]
    fn dump_the_glyphs() {
        let Some(dir) = std::env::var_os("DRAWDOWN_ICON_DUMP") else {
            return;
        };
        let dir = PathBuf::from(dir);
        let alphas: Vec<Vec<f64>> = (0..=4u8)
            .rev()
            .map(|l| glyph(l, false))
            .chain([glyph(4, true), glyph(1, true)])
            .map(|img| img.chunks(4).map(|p| p[3] as f64 / 255.0).collect())
            .collect();
        // At 1x, each point is the mean of two by two pixels.
        let half = |a: &[f64]| -> Vec<f64> {
            (0..16 * 16)
                .map(|i| {
                    let (x, y) = (i % 16 * 2, i / 16 * 2);
                    (a[y * 32 + x] + a[y * 32 + x + 1] + a[(y + 1) * 32 + x] + a[(y + 1) * 32 + x + 1]) / 4.0
                })
                .collect()
        };
        for (bar, ground, ink) in [("light", [236.0, 236.0, 236.0], [0.0, 0.0, 0.0]), ("dark", [38.0, 38.0, 40.0], [255.0, 255.0, 255.0])] {
            for (size, side, zoom, gap) in [("8x", 32usize, 8usize, 48usize), ("2x", 32, 1, 16), ("1x", 16, 1, 10)] {
                let icons: Vec<Vec<f64>> = alphas.iter().map(|a| if side == 16 { half(a) } else { a.clone() }).collect();
                let cell = side * zoom;
                let (w, h) = (gap + icons.len() * (cell + gap), cell + 2 * gap);
                let mut rgb = Vec::with_capacity(w * h * 3);
                for y in 0..h {
                    for x in 0..w {
                        let (i, cx, cy) = ((x.saturating_sub(gap)) / (cell + gap), (x.saturating_sub(gap)) % (cell + gap), y.wrapping_sub(gap));
                        let a = if x >= gap && i < icons.len() && cx < cell && cy < cell {
                            icons[i][cy / zoom * side + cx / zoom]
                        } else {
                            0.0
                        };
                        for k in 0..3 {
                            rgb.push((ground[k] * (1.0 - a) + ink[k] * a).round() as u8);
                        }
                    }
                }
                std::fs::write(dir.join(format!("glyph-{bar}-{size}.png")), png(w, h, &rgb)).unwrap();
            }
        }
    }

    #[test]
    fn the_poller_reads_on_its_interval_unless_someone_else_does() {
        use std::time::{Duration, SystemTime};
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        let s = |secs: u64| t0 + Duration::from_secs(secs);
        let two_min = Duration::from_secs(120);
        // Nothing on show yet: read.
        assert_eq!(next_step(t0, None, None, None, false, two_min), Step::Collect);
        // A saved reading nobody has shown: show it.
        assert_eq!(next_step(t0, None, None, Some(s(0)), false, two_min), Step::Adopt(s(0)));
        // Our own reading 30 seconds ago: look again in a minute at most.
        assert_eq!(next_step(s(30), Some(s(0)), Some(s(0)), Some(s(0)), false, two_min), Step::Wait(Duration::from_secs(60)));
        assert_eq!(next_step(s(100), Some(s(0)), Some(s(0)), Some(s(0)), false, two_min), Step::Wait(Duration::from_secs(20)));
        // Two minutes on, nobody else has saved one: read.
        assert_eq!(next_step(s(120), Some(s(0)), Some(s(0)), Some(s(0)), false, two_min), Step::Collect);
        // Someone else saved one at 90 seconds: show theirs.
        assert_eq!(next_step(s(100), Some(s(0)), Some(s(0)), Some(s(90)), false, two_min), Step::Adopt(s(90)));
        // While they keep polling, give their next one an extra minute before reading here.
        assert_eq!(next_step(s(215), Some(s(90)), Some(s(90)), Some(s(90)), true, two_min), Step::Wait(Duration::from_secs(55)));
        assert_eq!(next_step(s(270), Some(s(90)), Some(s(90)), Some(s(90)), true, two_min), Step::Collect);
    }

    #[test]
    fn the_login_item_runs_this_binary_at_login_without_keep_alive() {
        let p = login::plist(
            Path::new("/home/u/bin/drawdown"),
            Some(Path::new("/home/u/cfg & more/config.json")),
            &[("PATH".into(), "/home/u/bin:/usr/bin".into())],
            Path::new("/home/u/.local/share/drawdown/menubar.log"),
        );
        assert!(p.contains("<key>Label</key>\n\t<string>sh.drawdown.menubar</string>"));
        assert!(p.contains(
            "\t\t<string>/home/u/bin/drawdown</string>\n\t\t<string>--config</string>\n\t\t<string>/home/u/cfg &amp; more/config.json</string>\n\t\t<string>menubar</string>\n"
        ));
        assert!(p.contains("<key>RunAtLoad</key>\n\t<true/>"));
        assert!(p.contains("<key>KeepAlive</key>\n\t<false/>"));
        assert!(p.contains("\t\t<key>PATH</key>\n\t\t<string>/home/u/bin:/usr/bin</string>\n"));
        assert!(p.contains("<string>/home/u/.local/share/drawdown/menubar.log</string>"));
        assert_eq!(
            login::plist_path(Path::new("/home/u")),
            PathBuf::from("/home/u/Library/LaunchAgents/sh.drawdown.menubar.plist")
        );
        assert!(login::CARRIED_ENV.contains(&"DRAWDOWN_DATA_DIR"));
    }
}
