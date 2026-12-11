//! Alerts: a limit on course to run out early, running low, spent, refilled; a weekly window about
//! to reset with much of it unused; a sign that an account may be billing extra usage; and an
//! upcoming renewal.
//!
//! Each alert fires once per limit, per window, per kind (a competing tool re-fired on every
//! refresh). What has fired is kept in alerts_state.json; every alert raised is appended to
//! alerts.jsonl, which feeds `drawdown alerts` and the dashboards. When drawdown first sees a limit
//! it announces nothing that was already true, except that the limit is spent or running out.

use crate::calendar::{self, Calendar, Days};
use crate::config::data_dir;
use crate::insight::{
    all_limits, commas, countdown, limit_name, pace_sentence, pct, real_accounts, usd, when, win_ms,
    Limit, PaceKind, Status,
};
use crate::model::{AccountSnapshot, DrawdownReport, Provider};
use crate::route::Routing;
use chrono::{Duration, NaiveDate, NaiveTime, SecondsFormat, TimeZone, Utc};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::PathBuf;

const MIN: i64 = 60_000;
const HOUR: i64 = 60 * MIN;
const DAY: i64 = 24 * HOUR;

/* ---------------------------------------------------------------- settings */

/// The optional `alerts` section of config.json. Every field has a default, so a config file
/// without the section, or with only some fields, loads unchanged.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AlertSettings {
    /// Master switch. Off: nothing is logged or shown.
    pub enabled: bool,
    /// Show desktop notifications. Off: alerts are only logged.
    pub desktop: bool,
    pub running_out: bool,
    pub low: bool,
    pub spent: bool,
    pub refilled: bool,
    pub expiring_unused: bool,
    pub extra_usage: bool,
    pub renewal: bool,
    /// A provider's reported balance below the account's `low_balance_usd`.
    pub low_balance: bool,
    /// Percent-left lines that raise `low`.
    pub low_at: Vec<f64>,
    /// `running_out` when the pace runs a limit dry at least this share of its window (percent)
    /// before it resets.
    pub running_out_early_pct: f64,
    /// `expiring_unused` when a weekly window resets within this many hours...
    pub expiring_within_hours: f64,
    /// ...with at least this percent of it left.
    pub expiring_min_left_pct: f64,
    /// `renewal` this many days before a subscription renews.
    pub renewal_days: i64,
    /// `extra_usage` once this many turns have run while a limit stayed spent.
    pub extra_usage_min_turns: u64,
    /// Local hours ("22:00" to "08:00") when alerts are logged but not shown.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quiet_hours: Option<QuietHours>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QuietHours {
    pub start: String,
    pub end: String,
}

impl Default for AlertSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            desktop: true,
            running_out: true,
            low: true,
            spent: true,
            refilled: true,
            expiring_unused: true,
            extra_usage: true,
            renewal: true,
            low_balance: true,
            low_at: vec![25.0, 10.0],
            running_out_early_pct: 10.0,
            expiring_within_hours: 24.0,
            expiring_min_left_pct: 40.0,
            renewal_days: 3,
            extra_usage_min_turns: 2,
            quiet_hours: None,
        }
    }
}

impl AlertSettings {
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }

    fn kind_on(&self, k: AlertKind) -> bool {
        match k {
            AlertKind::RunningOut => self.running_out,
            AlertKind::Low => self.low,
            AlertKind::Spent => self.spent,
            AlertKind::Refilled => self.refilled,
            AlertKind::ExpiringUnused => self.expiring_unused,
            AlertKind::ExtraUsage => self.extra_usage,
            AlertKind::Renewal => self.renewal,
            AlertKind::LowBalance => self.low_balance,
        }
    }

    fn low_top(&self) -> f64 {
        self.low_at.iter().copied().fold(0.0, f64::max)
    }
}

pub fn in_quiet_hours(q: &QuietHours, t: NaiveTime) -> bool {
    let parse = |s: &str| NaiveTime::parse_from_str(s.trim(), "%H:%M").ok();
    let (Some(start), Some(end)) = (parse(&q.start), parse(&q.end)) else {
        return false;
    };
    if start == end {
        false
    } else if start < end {
        t >= start && t < end
    } else {
        // Over midnight, such as 22:00 to 08:00.
        t >= start || t < end
    }
}

/* ------------------------------------------------------------------ alerts */

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AlertKind {
    RunningOut,
    Low,
    Spent,
    Refilled,
    ExpiringUnused,
    ExtraUsage,
    Renewal,
    LowBalance,
}

impl AlertKind {
    pub fn label(&self) -> &'static str {
        match self {
            AlertKind::RunningOut => "Running out",
            AlertKind::Low => "Low",
            AlertKind::Spent => "Spent",
            AlertKind::Refilled => "Refilled",
            AlertKind::ExpiringUnused => "Unused",
            AlertKind::ExtraUsage => "Extra usage",
            AlertKind::Renewal => "Renewal",
            AlertKind::LowBalance => "Low balance",
        }
    }
}

/// One alert, as logged in alerts.jsonl and carried in the report.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AlertRecord {
    pub at: String,
    pub kind: AlertKind,
    pub account_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bucket_id: Option<String>,
    pub title: String,
    pub body: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remaining_pct: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resets_at: Option<String>,
    /// Whether it was handed to the desktop notifier. drawdown cannot confirm the system displayed
    /// it (macOS may hold notifications from osascript until they are allowed).
    #[serde(default)]
    pub shown: bool,
    /// Why not: "quiet_hours", "desktop_off", "batched" (folded into a summary notification),
    /// "no_notifier", or the notifier's error.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub held: Option<String>,
}

fn iso(ms: i64) -> String {
    Utc.timestamp_millis_opt(ms)
        .single()
        .map(|d| d.to_rfc3339_opts(SecondsFormat::Secs, true))
        .unwrap_or_default()
}

/* ------------------------------------------------------------------- state */

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct LimitState {
    /// Reset of the window this state belongs to, when known.
    pub reset_at: Option<i64>,
    pub last_pct: f64,
    pub last_at: i64,
    /// The limit fell below the top `low` line (or was spent) in this window.
    pub was_low: bool,
    /// Kinds already raised (or settled silently) in this window: "spent", "low:25",
    /// "running_out", "expiring_unused", "refilled".
    pub fired: BTreeSet<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct RenewalState {
    /// The renewal date last seen ("2026-12-25").
    pub date: String,
    /// Whether that renewal has been announced (or was already near when first seen).
    pub handled: bool,
}

/// Tokens counted while one limit stayed spent.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct ExtraRun {
    /// The spent limit's window: "<bucket_id>@<reset>"
    pub window: String,
    pub tokens: u64,
    pub turns: u64,
}

/// One account's usage counters at the last reading, for the extra-usage detector.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct UsageState {
    pub at: i64,
    /// Tokens and turns per day, from the 30-day daily totals.
    pub days: BTreeMap<String, (u64, u64)>,
    /// Tokens and turns per model over 30 days.
    pub models: BTreeMap<String, (u64, u64)>,
    /// Live (not hand-entered) credit balances, by source and label.
    pub credits: BTreeMap<String, f64>,
    /// Limits at zero: bucket id -> the reset of the window they are spent in.
    pub spent: BTreeMap<String, Option<i64>>,
    #[serde(default)]
    pub run: Option<ExtraRun>,
    /// Extra-usage alerts already raised, by window.
    #[serde(default)]
    pub fired: BTreeSet<String>,
    /// The calendar `days` are keyed on: a local date and the instant (milliseconds) it began.
    /// None for days counted before December 2026, which were UTC days.
    #[serde(default)]
    pub days_on: Option<(String, i64)>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct AlertState {
    #[serde(default)]
    pub limits: BTreeMap<String, LimitState>,
    #[serde(default)]
    pub usage: BTreeMap<String, UsageState>,
    #[serde(default)]
    pub renewals: BTreeMap<String, RenewalState>,
    /// Login signed in to Claude Code's shared default profile at the last reading.
    #[serde(default)]
    pub shared_active: Option<String>,
    /// When alerts were last evaluated. None before the first time.
    #[serde(default)]
    pub last_at: Option<i64>,
    /// Accounts whose reported balance is below their `low_balance_usd` and has been announced;
    /// an account leaves when its balance is back at or above the line.
    #[serde(default)]
    pub low_balances: BTreeSet<String>,
}

pub fn state_path() -> PathBuf {
    data_dir().join("alerts_state.json")
}

pub fn feed_path() -> PathBuf {
    data_dir().join("alerts.jsonl")
}

pub fn load_state() -> AlertState {
    fs::read_to_string(state_path())
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

pub fn save_state(state: &AlertState) {
    let path = state_path();
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(json) = serde_json::to_string(state) {
        let tmp = path.with_extension("json.tmp");
        if fs::write(&tmp, json).is_ok() {
            let _ = fs::rename(&tmp, &path);
        }
    }
}

pub fn append_feed(records: &[AlertRecord]) {
    if records.is_empty() {
        return;
    }
    let path = feed_path();
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let mut text = String::new();
    for r in records {
        if let Ok(line) = serde_json::to_string(r) {
            text.push_str(&line);
            text.push('\n');
        }
    }
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&path) {
        let _ = f.write_all(text.as_bytes());
    }
}

/// The most recent alerts, newest first, at most `limit` of them and none older than `since`.
pub fn recent(limit: usize, since: Option<i64>) -> Vec<AlertRecord> {
    let Ok(mut f) = File::open(feed_path()) else {
        return Vec::new();
    };
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    let start = len.saturating_sub(512 * 1024);
    if f.seek(SeekFrom::Start(start)).is_err() {
        return Vec::new();
    }
    let mut buf = Vec::new();
    if f.read_to_end(&mut buf).is_err() {
        return Vec::new();
    }
    let mut out: Vec<AlertRecord> = buf
        .split(|&c| c == b'\n')
        .skip(usize::from(start > 0))
        .filter_map(|l| serde_json::from_slice::<AlertRecord>(l).ok())
        .filter(|r| since.is_none_or(|s| crate::insight::parse_ms(&r.at).is_some_and(|t| t >= s)))
        .collect();
    out.reverse();
    out.truncate(limit);
    out
}

/* --------------------------------------------------------------- evaluate */

fn cli_name(p: Provider) -> &'static str {
    match p {
        Provider::Claude => "Claude Code",
        Provider::Codex => "Codex",
        Provider::Agy => "Antigravity",
        Provider::Grok => "Grok Build",
        // No limits, so no alert names them.
        Provider::Api => "API",
        Provider::Local => "Local",
    }
}

fn resets_sentence(x: &Limit, now: i64) -> String {
    x.pace
        .map(|p| format!("It resets {}, in {}.", when(p.reset), countdown(p.reset - now)))
        .unwrap_or_default()
}

/// "Work has room: drawdown run claude-3": another account with spare capacity, one from the same
/// provider if there is one, else the best of any.
fn swap_hint(routing: Option<&Routing>, x: &Limit) -> String {
    if !x.group.is_empty() {
        return String::new(); // a model-specific limit: the account itself still works
    }
    let me = &x.snap.account;
    let Some(r) = routing else {
        return String::new();
    };
    let other = |c: &&crate::route::Choice| c.usable && c.account_id != me.id && c.binding.projected_unused_pct > 0.0;
    r.ranked
        .iter()
        .filter(other)
        .find(|c| c.provider == me.provider)
        .or_else(|| r.ranked.iter().find(other))
        .map(|c| format!(" {} has room: {}", c.label, c.command))
        .unwrap_or_default()
}

fn low_key(t: f64) -> String {
    format!("low:{}", t.round() as i64)
}

fn runs_out_early(x: &Limit, s: &AlertSettings) -> bool {
    // The same rule `insight::status_of` uses to warn on pace, with the lead adjustable.
    match x.pace {
        Some(p) => match p.kind {
            PaceKind::Short { early, .. } => {
                x.b.used_percent > 15.0 && early as f64 >= s.running_out_early_pct / 100.0 * p.len as f64
            }
            _ => false,
        },
        None => false,
    }
}

/// A weekly (or longer) window that resets soon with much of it left. Only the limit on all models
/// counts, unless the account has none (Antigravity has one per model family), so one window is not
/// announced twice.
fn expiring(x: &Limit, s: &AlertSettings, account_has_main: bool, now: i64) -> bool {
    let Some(p) = x.pace else {
        return false;
    };
    let long = win_ms(&x.b.window).is_some_and(|l| l >= 2 * DAY);
    long && (x.group.is_empty() || !account_has_main)
        && (p.reset - now) as f64 <= s.expiring_within_hours * HOUR as f64
        && x.b.remaining_percent >= s.expiring_min_left_pct
}

/// Everything one evaluation raised. Pure: no files, no clock, no notifications. Days (renewal
/// dates, once-a-day alerts) are the machine's local days; `evaluate_on` takes another calendar.
pub fn evaluate(
    report: &DrawdownReport,
    s: &AlertSettings,
    state: &mut AlertState,
    routing: Option<&Routing>,
    now: i64,
) -> Vec<AlertRecord> {
    evaluate_on(crate::calendar::machine(), report, s, state, routing, now)
}

/// `evaluate`, with days on the calendar `cal`.
pub fn evaluate_on<C: Calendar + ?Sized>(
    cal: &C,
    report: &DrawdownReport,
    s: &AlertSettings,
    state: &mut AlertState,
    routing: Option<&Routing>,
    now: i64,
) -> Vec<AlertRecord> {
    let mut days = Days::new(cal);
    let today = days.date_at(Utc.timestamp_millis_opt(now).single().unwrap_or_else(Utc::now));
    // The day-by-day counts the extra-usage check compares are keyed by local day; this says on
    // which calendar (see `UsageState::days_on`).
    let days_on = Some((today.format("%Y-%m-%d").to_string(), days.start(calendar::day_number(today)) / 1000));
    let first_run = state.last_at.is_none();
    let mut out: Vec<AlertRecord> = Vec::new();
    let mut emit = |kind: AlertKind, account: &str, x: Option<&Limit>, title: String, body: String| {
        if s.kind_on(kind) {
            out.push(AlertRecord {
                at: iso(now),
                kind,
                account_id: account.to_string(),
                bucket_id: x.map(|x| x.b.id.clone()),
                title,
                body: body.trim().to_string(),
                remaining_pct: x.map(|x| (x.b.remaining_percent * 10.0).round() / 10.0),
                resets_at: x.and_then(|x| x.pace).map(|p| iso(p.reset)),
                shown: false,
                held: None,
            });
        }
    };

    let limits = all_limits(report, None, now);
    let low_top = s.low_top();
    for x in &limits {
        let left = x.b.remaining_percent;
        let reset = x.pace.map(|p| p.reset);
        let len = win_ms(&x.b.window);
        let name = limit_name(x);
        let account = x.snap.account.id.as_str();
        let has_main = limits.iter().any(|y| y.snap.account.id == account && y.group.is_empty());
        let mut ls = match state.limits.remove(&x.key) {
            None => {
                // First sight: settle what is already true without a word, apart from spent and
                // running out, which are worth saying once.
                let mut ls = LimitState { reset_at: reset, last_pct: left, last_at: now, ..Default::default() };
                for t in &s.low_at {
                    if left < *t {
                        ls.fired.insert(low_key(*t));
                    }
                }
                if expiring(x, s, has_main, now) {
                    ls.fired.insert("expiring_unused".into());
                }
                ls
            }
            Some(old) => {
                if crate::windows::new_window(old.reset_at, reset, old.last_pct, left, now, len) {
                    let mut ls = LimitState { reset_at: reset, last_pct: left, last_at: now, ..Default::default() };
                    if old.was_low && left > low_top {
                        let next = x
                            .pace
                            .map(|p| format!(" The next reset is {}.", when(p.reset)))
                            .unwrap_or_default();
                        emit(AlertKind::Refilled, account, Some(x), format!("{name} has reset"), format!("{}% left.{next}", pct(left)));
                        ls.fired.insert("refilled".into());
                    }
                    ls
                } else {
                    old
                }
            }
        };

        // The most serious condition first, and one alert per limit per reading.
        let crossed: Vec<f64> = s.low_at.iter().copied().filter(|t| left < *t && !ls.fired.contains(&low_key(*t))).collect();
        if x.status == Status::Spent {
            if !ls.fired.contains("spent") {
                let body = if x.group.is_empty() {
                    format!("{}{}", resets_sentence(x, now), swap_hint(routing, x))
                } else {
                    format!("Other models still work. {}", resets_sentence(x, now))
                };
                emit(AlertKind::Spent, account, Some(x), format!("{name} is spent"), body);
            }
            ls.fired.insert("spent".into());
            ls.fired.insert("running_out".into());
            for t in &s.low_at {
                ls.fired.insert(low_key(*t));
            }
        } else if !crossed.is_empty() {
            let short = runs_out_early(x, s);
            let pace = if short { format!(" {}", pace_sentence(x, now)) } else { String::new() };
            emit(
                AlertKind::Low,
                account,
                Some(x),
                format!("{name} is down to {}%", pct(left)),
                format!("{}{pace}{}", resets_sentence(x, now), swap_hint(routing, x)),
            );
            for t in crossed {
                ls.fired.insert(low_key(t));
            }
            if short {
                ls.fired.insert("running_out".into());
            }
        } else if runs_out_early(x, s) && !ls.fired.contains("running_out") {
            emit(
                AlertKind::RunningOut,
                account,
                Some(x),
                format!("{name} is running out"),
                format!("{} {}% left now.{}", pace_sentence(x, now), pct(left), swap_hint(routing, x)),
            );
            ls.fired.insert("running_out".into());
        } else if expiring(x, s, has_main, now) && !ls.fired.contains("expiring_unused") {
            emit(
                AlertKind::ExpiringUnused,
                account,
                Some(x),
                format!("{name} has {}% left and resets soon", pct(left)),
                format!("{} Use it before then: drawdown run {account}", resets_sentence(x, now)),
            );
            ls.fired.insert("expiring_unused".into());
        }
        if left < low_top || x.status == Status::Spent {
            ls.was_low = true;
        }
        ls.last_pct = left;
        ls.last_at = now;
        if reset.is_some() {
            ls.reset_at = reset;
        }
        state.limits.insert(x.key.clone(), ls);
    }

    // Extra usage, account by account.
    let shared = report.claude_shared_profile.as_ref();
    let active = shared.and_then(|sp| sp.active_account_id.clone().or_else(|| sp.active_identity.clone()));
    let login_changed = shared.is_some() && !first_run && state.shared_active != active;
    for snap in real_accounts(report, None) {
        let mine: Vec<&Limit> = limits.iter().filter(|x| x.snap.account.id == snap.account.id).collect();
        let prev = state.usage.remove(&snap.account.id);
        // Shared-profile usage is split by which login was active, and a change of login is only
        // noticed at the next reading: turns between the two may sit under the wrong account.
        let unreliable = login_changed && snap.account.provider == Provider::Claude;
        // Days counted on another calendar (another time zone, or the UTC days drawdown counted
        // before December 2026) do not line up with today's: nothing is compared across them.
        let moved = prev.as_ref().is_some_and(|p| {
            p.days_on.as_ref().and_then(|(d, ms)| {
                let d = NaiveDate::parse_from_str(d, "%Y-%m-%d").ok()?;
                Some(days.start(calendar::day_number(d)) / 1000 == *ms)
            }) != Some(true)
        });
        let (mut next, finding) =
            detect_extra(prev.as_ref(), snap, &mine, unreliable || moved, s.extra_usage_min_turns, now, &today);
        next.days_on = days_on.clone();
        state.usage.insert(snap.account.id.clone(), next);
        if let Some(f) = finding {
            emit(AlertKind::ExtraUsage, &snap.account.id, f.limit, f.title, f.body);
        }
    }
    state.shared_active = active;

    // Renewals, counted from the local date, as `days_until` is.
    for r in &report.totals.projection.upcoming_renewals {
        let date = (today + Duration::days(r.days_until)).format("%Y-%m-%d").to_string();
        let near = (0..=s.renewal_days).contains(&r.days_until);
        let entry = state.renewals.get(&r.account_id).cloned();
        let handled = match entry {
            // First sight: a renewal already near is not news.
            None => near,
            Some(e) if e.date != date => false,
            Some(e) => e.handled,
        };
        if near && !handled {
            let when_text = match r.days_until {
                0 => "today".to_string(),
                1 => "tomorrow".to_string(),
                n => format!("in {n} days"),
            };
            let day = (today + Duration::days(r.days_until)).format("%a %-d %b");
            let card = r.payment_method.as_deref().filter(|c| !c.trim().is_empty()).map(|c| format!(" on {c}")).unwrap_or_default();
            emit(
                AlertKind::Renewal,
                &r.account_id,
                None,
                format!("{} renews {when_text}", r.label),
                format!("{}{card}, on {day}.", usd(r.amount_usd)),
            );
        }
        state.renewals.insert(r.account_id.clone(), RenewalState { date, handled: handled || near });
    }

    // Provider balances below the account's line: once, until the balance is back above it.
    let mut below = BTreeSet::new();
    for snap in &report.accounts {
        let Some(line) = snap.account.connector.low_balance_usd.filter(|l| l.is_finite()) else {
            continue;
        };
        let Some(r) = snap.reported.as_ref().filter(|r| r.error.is_none()) else {
            // Nothing reported this time: what was announced stays announced.
            if state.low_balances.contains(&snap.account.id) {
                below.insert(snap.account.id.clone());
            }
            continue;
        };
        let Some(balance) = r.balance_usd else {
            if state.low_balances.contains(&snap.account.id) {
                below.insert(snap.account.id.clone());
            }
            continue;
        };
        if balance >= line {
            continue;
        }
        if !state.low_balances.contains(&snap.account.id) {
            let service = crate::connectors::Service::of(&snap.account).map_or(r.source.as_str(), |s| s.name());
            emit(
                AlertKind::LowBalance,
                &snap.account.id,
                None,
                format!("{} is down to {}", snap.account.label, usd(balance)),
                format!("{service} reports {} of credit left, below the {} set in low_balance_usd.", usd(balance), usd(line)),
            );
        }
        below.insert(snap.account.id.clone());
    }
    state.low_balances = below;

    // Forget limits and accounts not seen for a month.
    state.limits.retain(|_, l| now - l.last_at < 30 * DAY);
    state.usage.retain(|_, u| now - u.at < 30 * DAY);
    state.last_at = Some(now);
    out
}

/* ------------------------------------------------------------ extra usage */

/// What the detector found, ready to word.
pub struct ExtraFinding<'a> {
    pub limit: Option<&'a Limit<'a>>,
    pub title: String,
    pub body: String,
}

fn counters(snap: &AccountSnapshot) -> (BTreeMap<String, (u64, u64)>, BTreeMap<String, (u64, u64)>) {
    let days = snap.usage.by_day_30d.iter().map(|(d, m)| (d.clone(), (m.total_tokens, m.turns))).collect();
    let models = snap.usage.by_model_30d.iter().map(|(n, m)| (n.clone(), (m.total_tokens, m.turns))).collect();
    (days, models)
}

/// Tokens and turns added since `prev`. Per day, so turns ageing out of the 30-day totals never
/// count as new and a new day's first turns do.
fn added_by_day(prev: &BTreeMap<String, (u64, u64)>, cur: &BTreeMap<String, (u64, u64)>) -> (u64, u64) {
    let newest_prev = prev.keys().next_back();
    let mut tok = 0u64;
    let mut turns = 0u64;
    for (day, (t, n)) in cur {
        match prev.get(day) {
            Some((pt, pn)) => {
                tok += t.saturating_sub(*pt);
                turns += n.saturating_sub(*pn);
            }
            None if newest_prev.is_none_or(|p| day > p) => {
                tok += t;
                turns += n;
            }
            None => {}
        }
    }
    (tok, turns)
}

/// Tokens and turns added since `prev` on models whose name contains `family`. Per-model totals
/// cover 30 rolling days, so turns ageing out make this a floor, never an overcount.
fn added_for_family(prev: &BTreeMap<String, (u64, u64)>, cur: &BTreeMap<String, (u64, u64)>, family: &str) -> (u64, u64) {
    let mut tok = 0u64;
    let mut turns = 0u64;
    for (model, (t, n)) in cur {
        if !model.to_ascii_lowercase().contains(family) {
            continue;
        }
        let (pt, pn) = prev.get(model).copied().unwrap_or((0, 0));
        tok += t.saturating_sub(pt);
        turns += n.saturating_sub(pn);
    }
    (tok, turns)
}

/// The model family a model-specific limit covers, as it appears in model names: "Fable only" ->
/// "fable", "Gemini" -> "gemini". None when the label is not one word a model name would carry.
fn family_word(group: &str) -> Option<String> {
    let g = group.trim().trim_end_matches(" only").trim();
    (!g.is_empty() && !g.contains(' ')).then(|| g.to_ascii_lowercase())
}

fn same_window(a: Option<i64>, b: Option<i64>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => (a - b).abs() <= 10 * MIN,
        (None, None) => true,
        _ => false,
    }
}

/// The extra-usage detector. drawdown cannot see a bill, only the symptom: a limit at zero while the
/// account's token count keeps rising in the same window. When a plan limit is spent and the CLI
/// carries on, it may be running on pay-as-you-go extra usage.
///
/// Tokens count only when, between two consecutive readings:
/// - the same limit was at zero at both readings, in the same window that has not reset (a limit
///   that hit zero between them may have done so after the tokens ran; a window that rolled over
///   refilled the limit);
/// - for a limit on all models, any of the account's tokens count; for a model-specific limit
///   (a premium model's weekly limit) while the account's own limits have room, only tokens on that
///   model family count, since the other models are still allowed and expected to run;
/// - the readings are not either side of a change of login in Claude Code's shared default profile,
///   whose usage is attributed to accounts by which login was active and can land on the wrong one
///   until the change is noticed (`unreliable`).
///
/// The alert needs `min_turns` turns, so the turn in flight when the limit ran out does not trip it,
/// and is raised once per window. A live credit or extra-usage balance that falls between readings is
/// the same symptom seen directly (hand-entered balances are ignored), raised at most once a day.
pub fn detect_extra<'a>(
    prev: Option<&UsageState>,
    snap: &AccountSnapshot,
    limits: &[&'a Limit<'a>],
    unreliable: bool,
    min_turns: u64,
    now: i64,
    today: &NaiveDate,
) -> (UsageState, Option<ExtraFinding<'a>>) {
    let (days, models) = counters(snap);
    let credits: BTreeMap<String, f64> = snap
        .credits
        .iter()
        .filter(|c| c.source != "manual" && !c.unlimited)
        .map(|c| (format!("{}:{}", c.source, c.label.as_deref().unwrap_or(&c.unit)), c.remaining))
        .collect();
    let spent: BTreeMap<String, Option<i64>> = limits
        .iter()
        .filter(|x| x.status == Status::Spent)
        .map(|x| (x.b.id.clone(), x.pace.map(|p| p.reset)))
        .collect();
    let mut next = UsageState { at: now, days, models, credits, spent, run: None, fired: BTreeSet::new(), days_on: None };
    let Some(prev) = prev else {
        return (next, None);
    };
    // Only today's credit alerts (today on the local calendar) and windows from the last week
    // still matter.
    let today_suffix = format!(":{}", today.format("%Y-%m-%d"));
    next.fired = prev
        .fired
        .iter()
        .filter(|f| match f.strip_prefix("credits:") {
            Some(rest) => rest.ends_with(&today_suffix),
            None => f
                .rsplit_once('@')
                .and_then(|(_, m)| m.parse::<i64>().ok())
                .is_none_or(|m| m == 0 || m * MIN > now - 8 * DAY),
        })
        .cloned()
        .collect();
    if unreliable {
        next.run = prev.run.clone();
        return (next, None);
    }

    let held = |x: &&&Limit| {
        let reset = x.pace.map(|p| p.reset);
        prev.spent.get(&x.b.id).is_some_and(|r| same_window(*r, reset)) && reset.is_none_or(|r| r > now)
    };
    let main_spent: Option<&Limit> = limits.iter().filter(|x| x.group.is_empty() && x.status == Status::Spent).find(held).copied();
    let main_room = limits.iter().all(|x| !x.group.is_empty() || x.status != Status::Spent);
    let model_spent: Option<(&Limit, String)> = if main_room {
        limits
            .iter()
            .filter(|x| !x.group.is_empty() && x.status == Status::Spent)
            .filter(held)
            .find_map(|x| family_word(&x.group).map(|w| (*x, w)))
    } else {
        None
    };

    let (limit, added, family) = match (main_spent, model_spent) {
        (Some(x), _) => (x, added_by_day(&prev.days, &next.days), None),
        (None, Some((x, w))) => (x, added_for_family(&prev.models, &next.models, &w), Some(w)),
        (None, None) => {
            return credit_finding(prev, next, snap, today);
        }
    };
    let window = format!("{}@{}", limit.b.id, limit.pace.map(|p| p.reset / MIN).unwrap_or(0));
    let mut run = match prev.run.clone() {
        Some(r) if r.window == window => r,
        _ => ExtraRun { window: window.clone(), tokens: 0, turns: 0 },
    };
    run.tokens += added.0;
    run.turns += added.1;
    next.run = Some(run.clone());
    if run.turns >= min_turns.max(1) && run.tokens > 0 && !next.fired.contains(&window) {
        next.fired.insert(window);
        let label = &snap.account.label;
        let on = family.as_deref().map(|f| {
            let mut c = f.chars();
            let cap: String = c.next().map(|h| h.to_uppercase().collect::<String>() + c.as_str()).unwrap_or_default();
            format!(" on {cap}")
        }).unwrap_or_default();
        let resets = limit.pace.map(|p| format!(" The limit resets {}.", when(p.reset))).unwrap_or_default();
        let body = format!(
            "{} is spent, yet {} tokens{on} over {} turns ran after that. {} may be running on pay-as-you-go extra usage: check the account's billing settings.{resets}",
            limit_name(limit),
            commas(run.tokens),
            run.turns,
            cli_name(snap.account.provider),
        );
        return (next, Some(ExtraFinding { limit: Some(limit), title: format!("{label} may be billing extra usage"), body }));
    }
    let (next, credit) = credit_finding(prev, next, snap, today);
    (next, credit)
}

/// A live credit or extra-usage balance that fell since the last reading.
fn credit_finding<'a>(prev: &UsageState, mut next: UsageState, snap: &AccountSnapshot, today: &NaiveDate) -> (UsageState, Option<ExtraFinding<'a>>) {
    let day = today.format("%Y-%m-%d");
    for c in snap.credits.iter().filter(|c| c.source != "manual" && !c.unlimited) {
        let id = format!("{}:{}", c.source, c.label.as_deref().unwrap_or(&c.unit));
        let Some(before) = prev.credits.get(&id).copied() else {
            continue;
        };
        let fired_id = format!("credits:{id}:{day}");
        if c.remaining < before - 0.005 && !next.fired.contains(&fired_id) {
            next.fired.insert(fired_id);
            let usd_unit = c.unit.eq_ignore_ascii_case("usd") || c.unit == "$";
            let fmt = |v: f64| if usd_unit { format!("${v:.2}") } else { format!("{} {}", commas(v.round().max(0.0) as u64), c.unit) };
            let what = c.label.clone().unwrap_or_else(|| "credit balance".into());
            let body = format!(
                "Its {what} went down from {} to {} since the last reading. {} may be running on pay-as-you-go extra usage: check the account's billing settings.",
                fmt(before),
                fmt(c.remaining),
                cli_name(snap.account.provider)
            );
            return (next, Some(ExtraFinding { limit: None, title: format!("{} may be billing extra usage", snap.account.label), body }));
        }
    }
    (next, None)
}

/* ---------------------------------------------------------------- deliver */

/// Decide which alerts are shown and send them. `notify` is the notifier (`notify::send` outside
/// tests). More than three at once: three are shown and the rest folded into one summary.
pub fn deliver(
    mut alerts: Vec<AlertRecord>,
    s: &AlertSettings,
    local_time: NaiveTime,
    notify: &mut dyn FnMut(&str, &str) -> Result<(), String>,
) -> Vec<AlertRecord> {
    let quiet = s.quiet_hours.as_ref().is_some_and(|q| in_quiet_hours(q, local_time));
    let mut shown = 0usize;
    let mut batched = 0usize;
    for a in alerts.iter_mut() {
        if quiet {
            a.held = Some("quiet_hours".into());
        } else if !s.desktop {
            a.held = Some("desktop_off".into());
        } else if shown >= 3 {
            a.held = Some("batched".into());
            batched += 1;
        } else {
            match notify(&a.title, &a.body) {
                Ok(()) => {
                    a.shown = true;
                    shown += 1;
                }
                Err(e) => a.held = Some(e),
            }
        }
    }
    if batched > 0 {
        let _ = notify(
            &format!("{} more {} from drawdown", batched, if batched == 1 { "alert" } else { "alerts" }),
            "Run drawdown alerts to see them all.",
        );
    }
    alerts
}

/* --------------------------------------------------------------- terminal */

pub fn render_feed(records: &[AlertRecord], color: bool) -> String {
    let c = |code: &'static str| if color { code } else { "" };
    let (bold, dim, reset) = (c("\x1b[1m"), c("\x1b[2m"), c("\x1b[0m"));
    if records.is_empty() {
        return format!(
            "No alerts yet. drawdown raises them as it reads your limits (drawdown serve, tui or watch).\n{dim}Run drawdown alerts test to check that notifications reach you.{reset}\n"
        );
    }
    let mut out = String::new();
    for r in records {
        let at = crate::insight::parse_ms(&r.at)
            .map(|t| crate::insight::local(t).format("%a %d %b %H:%M").to_string())
            .unwrap_or_else(|| r.at.clone());
        let held = match r.held.as_deref() {
            Some("quiet_hours") => " (quiet hours: logged, not shown)".to_string(),
            Some("desktop_off") => " (logged only)".to_string(),
            Some("batched") => " (in a summary notification)".to_string(),
            Some("no_notifier") => " (no notifier on this system)".to_string(),
            Some(e) => format!(" (not shown: {e})"),
            None => String::new(),
        };
        out.push_str(&format!("{dim}{at}{reset}  {:<12} {bold}{}{reset}\n", r.kind.label(), r.title));
        out.push_str(&format!("{:<31}{dim}{}{held}{reset}\n", "", r.body));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{CreditBalance, TokenMetrics};
    use crate::route::tests::{account, bucket, report, H, NOW};

    /// The tests count days in UTC, named here, so they read the same on every machine.
    fn evaluate(report: &DrawdownReport, s: &AlertSettings, state: &mut AlertState, routing: Option<&Routing>, now: i64) -> Vec<AlertRecord> {
        evaluate_on(&Utc, report, s, state, routing, now)
    }

    fn usage_day(snap: &mut AccountSnapshot, day: &str, model: &str, tokens: u64, turns: u64) {
        let m = TokenMetrics { total_tokens: tokens, turns, ..Default::default() };
        snap.usage.by_day_30d.insert(day.into(), m.clone());
        snap.usage.by_model_30d.insert(model.into(), m);
    }

    fn kinds(v: &[AlertRecord]) -> Vec<AlertKind> {
        v.iter().map(|a| a.kind).collect()
    }

    fn quiet_settings() -> AlertSettings {
        AlertSettings::default()
    }

    #[test]
    fn each_alert_fires_once_per_window_across_readings() {
        let s = quiet_settings();
        let mut st = AlertState::default();
        // Resets are fixed instants (offsets from NOW); readings move forward in time.
        let r1 = 3 * 24 * H;
        let r2 = r1 + 7 * 24 * H;
        let at = |left: f64, reset: i64| report(vec![account("a", Provider::Claude, vec![bucket("claude-7d", "Claude", "weekly", left, Some(reset))])]);
        // First run: 60% left, nothing to say.
        assert!(evaluate(&at(60.0, r1), &s, &mut st, None, NOW).is_empty());
        // Crosses 25%: one low alert, and the same reading again says nothing.
        let got = evaluate(&at(20.0, r1), &s, &mut st, None, NOW + H);
        assert_eq!(kinds(&got), vec![AlertKind::Low]);
        assert_eq!(got[0].title, "A weekly is down to 20%");
        // Burning fast, so the low alert carries the pace and no separate running-out one follows.
        assert!(got[0].body.contains("At this pace it runs out"), "{}", got[0].body);
        assert!(evaluate(&at(20.0, r1), &s, &mut st, None, NOW + H + 2 * 60_000).is_empty());
        assert!(evaluate(&at(19.0, r1), &s, &mut st, None, NOW + 2 * H).is_empty());
        // Crosses 10%, then spent, each once.
        assert_eq!(kinds(&evaluate(&at(8.0, r1), &s, &mut st, None, NOW + 3 * H)), vec![AlertKind::Low]);
        assert_eq!(kinds(&evaluate(&at(0.0, r1), &s, &mut st, None, NOW + 4 * H)), vec![AlertKind::Spent]);
        for i in 5..72 {
            assert!(evaluate(&at(0.0, r1), &s, &mut st, None, NOW + i * H).is_empty());
        }
        // The window resets: refilled once, then quiet; the next window can go low again.
        let got = evaluate(&at(100.0, r2), &s, &mut st, None, NOW + r1 + H);
        assert_eq!(kinds(&got), vec![AlertKind::Refilled]);
        assert_eq!(got[0].title, "A weekly has reset");
        assert!(evaluate(&at(99.0, r2), &s, &mut st, None, NOW + r1 + 2 * H).is_empty());
        assert_eq!(kinds(&evaluate(&at(20.0, r2), &s, &mut st, None, NOW + 6 * 24 * H)), vec![AlertKind::Low]);
    }

    #[test]
    fn a_spent_alert_points_to_another_account_of_the_same_provider_first() {
        let s = quiet_settings();
        let mut st = AlertState::default();
        let r = report(vec![
            account("a", Provider::Claude, vec![bucket("claude-7d", "Claude", "weekly", 0.0, Some(2 * 24 * H))]),
            account("b", Provider::Claude, vec![bucket("claude-7d", "Claude", "weekly", 90.0, Some(5 * 24 * H))]),
            // Ranks first overall (full, resetting sooner), but it is another provider.
            account("x", Provider::Codex, vec![bucket("codex-primary", "Codex", "weekly", 100.0, Some(20 * H))]),
        ]);
        let routing = crate::route::plan(&r, None, NOW);
        assert_eq!(routing.best.as_deref(), Some("x"));
        let got = evaluate(&r, &s, &mut st, Some(&routing), NOW);
        assert_eq!(kinds(&got), vec![AlertKind::Spent]);
        assert!(got[0].body.ends_with(" B has room: drawdown run b"), "{}", got[0].body);
    }

    #[test]
    fn first_sight_announces_only_spent_and_running_out() {
        let s = quiet_settings();
        let mut st = AlertState::default();
        let r = report(vec![
            // Already low: settled silently.
            account("low", Provider::Claude, vec![bucket("claude-7d", "Claude", "weekly", 15.0, Some(6 * 24 * H + 20 * H))]),
            // Already spent: said once.
            account("gone", Provider::Claude, vec![bucket("claude-7d", "Claude", "weekly", 0.0, Some(2 * 24 * H))]),
            // On course to run out long before its reset: said once.
            account("fast", Provider::Codex, vec![bucket("codex-primary", "Codex", "weekly", 50.0, Some(6 * 24 * H))]),
            // Resets within a day with most of it unused: settled silently.
            account("idle", Provider::Claude, vec![bucket("claude-7d", "Claude", "weekly", 90.0, Some(10 * H))]),
        ]);
        let first = evaluate(&r, &s, &mut st, None, NOW);
        assert_eq!(kinds(&first), vec![AlertKind::Spent, AlertKind::RunningOut]);
        assert_eq!(first[0].title, "GONE weekly is spent");
        assert!(first[1].body.starts_with("At this pace it runs out"));
        assert!(evaluate(&r, &s, &mut st, None, NOW + 120_000).is_empty());
    }

    #[test]
    fn a_weekly_window_about_to_expire_unused_is_announced_once_when_it_gets_close() {
        let s = quiet_settings();
        let mut st = AlertState::default();
        let r = report(vec![account("a", Provider::Claude, vec![
            bucket("claude-7d", "Claude", "weekly", 70.0, Some(30 * H)),
            bucket("claude-7d-fable", "Claude Fable", "weekly", 95.0, Some(30 * H)),
        ])]);
        assert!(evaluate(&r, &s, &mut st, None, NOW).is_empty());
        let got = evaluate(&r, &s, &mut st, None, NOW + 7 * H);
        // The all-models limit only: the model-specific one inside it is not announced again.
        assert_eq!(kinds(&got), vec![AlertKind::ExpiringUnused]);
        assert_eq!(got[0].title, "A weekly has 70% left and resets soon");
        assert!(got[0].body.ends_with("Use it before then: drawdown run a"));
        assert!(evaluate(&r, &s, &mut st, None, NOW + 10 * H).is_empty());
    }

    #[test]
    fn switches_and_quiet_hours() {
        let mut s = quiet_settings();
        s.spent = false;
        let mut st = AlertState::default();
        let r = report(vec![account("a", Provider::Claude, vec![bucket("claude-7d", "Claude", "weekly", 0.0, Some(H))])]);
        assert!(evaluate(&r, &s, &mut st, None, NOW).is_empty());

        let q = QuietHours { start: "22:00".into(), end: "08:00".into() };
        let t = |h: u32, m: u32| NaiveTime::from_hms_opt(h, m, 0).unwrap();
        assert!(in_quiet_hours(&q, t(23, 30)));
        assert!(in_quiet_hours(&q, t(2, 0)));
        assert!(!in_quiet_hours(&q, t(8, 0)));
        assert!(!in_quiet_hours(&q, t(12, 0)));
        let day = QuietHours { start: "12:00".into(), end: "14:00".into() };
        assert!(in_quiet_hours(&day, t(13, 59)));
        assert!(!in_quiet_hours(&day, t(14, 0)));
        assert!(!in_quiet_hours(&QuietHours { start: "nope".into(), end: "08:00".into() }, t(3, 0)));

        // In quiet hours an alert is logged, not shown.
        let mut s = quiet_settings();
        s.quiet_hours = Some(q);
        let alert = AlertRecord {
            at: iso(NOW),
            kind: AlertKind::Spent,
            account_id: "a".into(),
            bucket_id: None,
            title: "t".into(),
            body: "b".into(),
            remaining_pct: None,
            resets_at: None,
            shown: false,
            held: None,
        };
        let mut sent = 0;
        let out = deliver(vec![alert.clone()], &s, t(23, 0), &mut |_, _| {
            sent += 1;
            Ok(())
        });
        assert_eq!((sent, out[0].shown, out[0].held.as_deref()), (0, false, Some("quiet_hours")));
        let mut sent = 0;
        let out = deliver(vec![alert.clone(); 5], &s, t(12, 0), &mut |_, _| {
            sent += 1;
            Ok(())
        });
        // Three shown, two folded into one summary notification.
        assert_eq!(sent, 4);
        assert_eq!(out.iter().filter(|a| a.shown).count(), 3);
        assert_eq!(out[4].held.as_deref(), Some("batched"));
    }

    #[test]
    fn a_spent_limit_with_tokens_still_rising_may_be_extra_usage() {
        let s = quiet_settings();
        let mut st = AlertState::default();
        let reading = |tokens: u64, turns: u64| {
            let mut a = account("a", Provider::Claude, vec![bucket("claude-7d", "Claude", "weekly", 0.0, Some(2 * 24 * H))]);
            usage_day(&mut a, "2026-12-10", "claude-opus-5-5", tokens, turns);
            report(vec![a])
        };
        // First reading (spent: said once), a baseline for usage.
        assert_eq!(kinds(&evaluate(&reading(1_000, 10), &s, &mut st, None, NOW)), vec![AlertKind::Spent]);
        // One more turn: could be the one in flight when the limit ran out.
        assert!(evaluate(&reading(51_000, 11), &s, &mut st, None, NOW + 120_000).is_empty());
        // A second turn: raised, with the tokens counted since the limit was spent.
        let got = evaluate(&reading(91_000, 12), &s, &mut st, None, NOW + 240_000);
        assert_eq!(kinds(&got), vec![AlertKind::ExtraUsage]);
        assert_eq!(got[0].title, "A may be billing extra usage");
        assert!(got[0].body.starts_with("A weekly is spent, yet 90,000 tokens over 2 turns ran after that."), "{}", got[0].body);
        assert!(got[0].body.contains("may be running on pay-as-you-go extra usage"));
        // Once per window.
        assert!(evaluate(&reading(200_000, 20), &s, &mut st, None, NOW + 360_000).is_empty());
    }

    #[test]
    fn extra_usage_false_positives_are_guarded() {
        let s = quiet_settings();
        let min = 60_000;

        // 1. A model-specific limit at zero while the account has room: other models are allowed,
        //    so their tokens are expected.
        let mut st = AlertState::default();
        let other_models = |tokens: u64, turns: u64| {
            let mut a = account("a", Provider::Claude, vec![
                bucket("claude-7d", "Claude", "weekly", 40.0, Some(2 * 24 * H)),
                bucket("claude-7d-fable", "Claude Fable", "weekly", 0.0, Some(2 * 24 * H)),
            ]);
            usage_day(&mut a, "2026-12-10", "claude-opus-5-5", tokens, turns);
            report(vec![a])
        };
        evaluate(&other_models(1_000, 1), &s, &mut st, None, NOW);
        assert!(evaluate(&other_models(500_000, 30), &s, &mut st, None, NOW + 2 * min).is_empty());
        assert!(evaluate(&other_models(900_000, 60), &s, &mut st, None, NOW + 4 * min).is_empty());
        // ...but tokens on that very family while its limit is spent are the symptom.
        let mut a = account("a", Provider::Claude, vec![
            bucket("claude-7d", "Claude", "weekly", 40.0, Some(2 * 24 * H)),
            bucket("claude-7d-fable", "Claude Fable", "weekly", 0.0, Some(2 * 24 * H)),
        ]);
        usage_day(&mut a, "2026-12-10", "claude-opus-5-5", 900_000, 60);
        a.usage.by_model_30d.insert("claude-fable-5-2".into(), TokenMetrics { total_tokens: 70_000, turns: 3, ..Default::default() });
        let got = evaluate(&report(vec![a]), &s, &mut st, None, NOW + 6 * min);
        assert_eq!(kinds(&got), vec![AlertKind::ExtraUsage]);
        assert!(got[0].body.contains("70,000 tokens on Fable over 3 turns"), "{}", got[0].body);

        // 2. Shared default profile: a change of login between readings can put turns under the
        //    wrong account until it is noticed.
        let mut st = AlertState::default();
        let shared = |login: &str, tokens: u64, turns: u64| {
            let mut a = account("a", Provider::Claude, vec![bucket("claude-7d", "Claude", "weekly", 0.0, Some(2 * 24 * H))]);
            usage_day(&mut a, "2026-12-10", "claude-opus-5-5", tokens, turns);
            let mut r = report(vec![a]);
            r.claude_shared_profile = Some(crate::model::ClaudeSharedProfile {
                path: "/home/u/.claude/projects".into(),
                active_account_id: Some(login.into()),
                ..Default::default()
            });
            r
        };
        evaluate(&shared("a", 1_000, 1), &s, &mut st, None, NOW);
        assert!(evaluate(&shared("b", 400_000, 9), &s, &mut st, None, NOW + 2 * min).is_empty());
        // The next pair of readings under one login counts again.
        assert!(evaluate(&shared("b", 400_000, 9), &s, &mut st, None, NOW + 4 * min).is_empty());
        assert_eq!(kinds(&evaluate(&shared("b", 500_000, 12), &s, &mut st, None, NOW + 6 * min)), vec![AlertKind::ExtraUsage]);

        // 3. The limit hit zero between the two readings: the tokens may have run before it did.
        let mut st = AlertState::default();
        let one = |left: f64, tokens: u64, turns: u64| {
            let mut a = account("a", Provider::Claude, vec![bucket("claude-7d", "Claude", "weekly", left, Some(2 * 24 * H))]);
            usage_day(&mut a, "2026-12-10", "claude-opus-5-5", tokens, turns);
            report(vec![a])
        };
        evaluate(&one(3.0, 1_000, 1), &s, &mut st, None, NOW);
        let got = evaluate(&one(0.0, 300_000, 8), &s, &mut st, None, NOW + 2 * min);
        assert_eq!(kinds(&got), vec![AlertKind::Spent]);

        // 4. The window rolled over between readings: a fresh limit, no symptom.
        let mut st = AlertState::default();
        let roll = |left: f64, reset_in: i64, tokens: u64, turns: u64| {
            let mut a = account("a", Provider::Claude, vec![bucket("claude-5h", "Claude", "5h", left, Some(reset_in))]);
            usage_day(&mut a, "2026-12-10", "claude-opus-5-5", tokens, turns);
            report(vec![a])
        };
        evaluate(&roll(0.0, 2 * min, 1_000, 1), &s, &mut st, None, NOW);
        let got = evaluate(&roll(90.0, 5 * H - 2 * min, 300_000, 8), &s, &mut st, None, NOW + 4 * min);
        assert!(!kinds(&got).contains(&AlertKind::ExtraUsage));

        // 5. Old turns ageing out of the 30-day totals never count as new.
        let mut st = AlertState::default();
        let mut a = account("a", Provider::Claude, vec![bucket("claude-7d", "Claude", "weekly", 0.0, Some(2 * 24 * H))]);
        usage_day(&mut a, "2026-11-10", "claude-opus-5-5", 9_000_000, 90);
        usage_day(&mut a, "2026-12-10", "claude-opus-5-5", 1_000, 1);
        evaluate(&report(vec![a.clone()]), &s, &mut st, None, NOW);
        a.usage.by_day_30d.remove("2026-11-10");
        assert!(evaluate(&report(vec![a]), &s, &mut st, None, NOW + 2 * min).is_empty());

        // 6. The days were counted on another calendar: the same turns grouped into other days
        //    are not new. NOW is 01:33 UTC on 30 November, 20:33 on the 29th five hours behind.
        use crate::calendar::test_zones::Minus5;
        let spent = |days: &[(&str, u64, u64)]| {
            let mut a = account("a", Provider::Claude, vec![bucket("claude-7d", "Claude", "weekly", 0.0, Some(2 * 24 * H))]);
            for (d, tokens, turns) in days {
                usage_day(&mut a, d, "claude-opus-5-5", *tokens, *turns);
            }
            report(vec![a])
        };
        let utc_days = spent(&[("2026-11-28", 50_000, 2), ("2026-11-29", 10_000, 1), ("2026-11-30", 300_000, 6)]);
        let local_days = |more: u64, turns: u64| spent(&[("2026-11-28", 20_000, 1), ("2026-11-29", 340_000 + more, 8 + turns)]);
        let mut st = AlertState::default();
        evaluate(&utc_days, &s, &mut st, None, NOW);
        // The machine moves five hours west: nothing ran, nothing is raised.
        assert!(evaluate_on(&Minus5, &local_days(0, 0), &s, &mut st, None, NOW + 2 * min).is_empty());
        // Two turns that did run after that are counted, and only they.
        assert!(evaluate_on(&Minus5, &local_days(30_000, 1), &s, &mut st, None, NOW + 4 * min).is_empty());
        let got = evaluate_on(&Minus5, &local_days(70_000, 2), &s, &mut st, None, NOW + 6 * min);
        assert_eq!(kinds(&got), vec![AlertKind::ExtraUsage]);
        assert!(got[0].body.contains("yet 70,000 tokens over 2 turns"), "{}", got[0].body);
        // Days saved before drawdown recorded their calendar (UTC days) are not compared either.
        let mut st = AlertState::default();
        evaluate(&utc_days, &s, &mut st, None, NOW);
        st.usage.get_mut("a").unwrap().days_on = None;
        assert!(evaluate_on(&Minus5, &local_days(0, 0), &s, &mut st, None, NOW + 2 * min).is_empty());
        assert!(st.usage["a"].days_on.is_some());
    }

    #[test]
    fn a_live_balance_that_falls_is_the_same_symptom_and_hand_entered_ones_are_ignored() {
        let s = quiet_settings();
        let mut st = AlertState::default();
        let with = |remaining: f64, source: &str| {
            let mut a = account("a", Provider::Claude, vec![bucket("claude-7d", "Claude", "weekly", 50.0, Some(2 * 24 * H))]);
            a.credits.push(CreditBalance {
                remaining,
                total: Some(50.0),
                unit: "USD".into(),
                unlimited: false,
                source: source.into(),
                label: Some("Claude Extra Usage".into()),
            });
            report(vec![a])
        };
        evaluate(&with(50.0, "manual"), &s, &mut st, None, NOW);
        assert!(evaluate(&with(20.0, "manual"), &s, &mut st, None, NOW + 120_000).is_empty());
        evaluate(&with(50.0, "claude-statusline"), &s, &mut st, None, NOW + 240_000);
        let got = evaluate(&with(42.5, "claude-statusline"), &s, &mut st, None, NOW + 360_000);
        assert_eq!(kinds(&got), vec![AlertKind::ExtraUsage]);
        assert!(got[0].body.starts_with("Its Claude Extra Usage went down from $50.00 to $42.50"), "{}", got[0].body);
        // Once a day.
        assert!(evaluate(&with(40.0, "claude-statusline"), &s, &mut st, None, NOW + 480_000).is_empty());
    }

    #[test]
    fn renewals_are_announced_once_when_they_come_near_but_not_on_first_sight() {
        use crate::model::RenewalItem;
        let s = quiet_settings();
        let with = |days: i64| {
            let mut r = report(vec![]);
            r.totals.projection.upcoming_renewals = vec![RenewalItem {
                account_id: "a".into(),
                label: "Work".into(),
                provider: Provider::Claude,
                renewal_day: 12,
                days_until: days,
                amount_usd: 200.0,
                payment_method: Some("Card".into()),
            }];
            r
        };
        let mut st = AlertState::default();
        assert!(evaluate(&with(2), &s, &mut st, None, NOW).is_empty());
        let mut st = AlertState::default();
        assert!(evaluate(&with(5), &s, &mut st, None, NOW).is_empty());
        assert!(evaluate(&with(4), &s, &mut st, None, NOW + 24 * H).is_empty());
        let got = evaluate(&with(3), &s, &mut st, None, NOW + 48 * H);
        assert_eq!(kinds(&got), vec![AlertKind::Renewal]);
        assert_eq!(got[0].title, "Work renews in 3 days");
        assert!(got[0].body.starts_with("$200 on Card, on "));
        assert!(evaluate(&with(2), &s, &mut st, None, NOW + 72 * H).is_empty());
        // Next month's renewal is news again.
        assert_eq!(kinds(&evaluate(&with(1), &s, &mut st, None, NOW + 32 * 24 * H)), vec![AlertKind::Renewal]);
    }

    #[test]
    fn settings_load_from_a_partial_section_and_stay_out_of_a_default_config() {
        let s: AlertSettings = serde_json::from_str(r#"{"low": false, "quiet_hours": {"start": "22:00", "end": "07:30"}}"#).unwrap();
        assert!(!s.low && s.spent && s.enabled);
        assert_eq!(s.low_at, vec![25.0, 10.0]);
        let cfg: crate::config::DrawdownConfig = serde_json::from_str(r#"{"accounts": []}"#).unwrap();
        assert!(cfg.alerts.is_default());
        assert!(!serde_json::to_string(&cfg).unwrap().contains("alerts"));
    }

    fn with_balance(line: Option<f64>, balance: Option<f64>) -> AccountSnapshot {
        let mut s = account("api-or", Provider::Api, vec![]);
        s.account.label = "OpenRouter".into();
        s.account.rules.service = Some("openrouter".into());
        s.account.connector.api_key_env = Some("OPENROUTER_API_KEY".into());
        s.account.connector.low_balance_usd = line;
        s.reported = Some(crate::model::Reported {
            source: "openrouter".into(),
            fetched_at: iso(NOW),
            balance_usd: balance,
            ..Default::default()
        });
        s
    }

    #[test]
    fn a_low_balance_is_announced_once_until_it_is_topped_up() {
        let s = quiet_settings();
        let mut st = AlertState::default();
        let at = |b: f64| report(vec![with_balance(Some(10.0), Some(b))]);
        // Above the line: nothing.
        assert!(evaluate(&at(12.0), &s, &mut st, None, NOW).is_empty());
        // Below it: once.
        let got = evaluate(&at(4.2), &s, &mut st, None, NOW + H);
        assert_eq!(kinds(&got), vec![AlertKind::LowBalance]);
        assert_eq!(got[0].title, "OpenRouter is down to $4.20");
        assert_eq!(got[0].body, "OpenRouter reports $4.20 of credit left, below the $10 set in low_balance_usd.");
        assert_eq!(serde_json::to_value(got[0].kind).unwrap(), "low_balance");
        assert!(evaluate(&at(3.0), &s, &mut st, None, NOW + 2 * H).is_empty());
        // A reading that could not ask the provider changes nothing.
        let mut failed = with_balance(Some(10.0), None);
        failed.reported.as_mut().unwrap().error = Some("OpenRouter did not answer within 10 seconds.".into());
        assert!(evaluate(&report(vec![failed]), &s, &mut st, None, NOW + 3 * H).is_empty());
        assert!(evaluate(&at(2.0), &s, &mut st, None, NOW + 4 * H).is_empty());
        // Topped up, then low again: announced again.
        assert!(evaluate(&at(50.0), &s, &mut st, None, NOW + 5 * H).is_empty());
        assert_eq!(kinds(&evaluate(&at(9.0), &s, &mut st, None, NOW + 6 * H)), vec![AlertKind::LowBalance]);
        // Already below when first seen: worth saying once.
        let mut fresh = AlertState::default();
        assert_eq!(kinds(&evaluate(&at(1.0), &s, &mut fresh, None, NOW)), vec![AlertKind::LowBalance]);
        // No line set, or the kind turned off: never.
        let mut none = AlertState::default();
        assert!(evaluate(&report(vec![with_balance(None, Some(1.0))]), &s, &mut none, None, NOW).is_empty());
        let off = AlertSettings { low_balance: false, ..AlertSettings::default() };
        assert!(evaluate(&at(1.0), &off, &mut AlertState::default(), None, NOW).is_empty());
    }
}
