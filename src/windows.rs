//! The record of past limit windows: how much of each one was left when it reset (capacity that
//! expired unused), and how long it sat at zero. Rebuilt from history.jsonl as readings arrive and
//! kept in windows.jsonl, so the record outlives any thinning of the history.
//!
//! Readings are sparse and some windows were already under way when drawdown first saw them, so
//! every figure carries how well it is supported, and a figure the readings cannot support is left
//! out rather than guessed.

use crate::config::{data_dir, history_path};
use crate::insight::{group_label, real_accounts, win_ms, win_name, win_rank};
use crate::model::{DrawdownReport, HistoryPoint, Provider};
use chrono::{SecondsFormat, TimeZone, Utc};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::PathBuf;

const MIN: i64 = 60_000;
const HOUR: i64 = 60 * MIN;
/// At or below this a limit is spent: the same line `insight::status_of` draws.
const ZERO: f64 = 0.5;
/// A rise of this many points between two readings is a refill, not noise.
const REFILL_JUMP: f64 = 5.0;
/// A smaller rise that lands at full is a refill of a lightly used window. Antigravity's readings
/// wander up by as much as 1.7 points without a refill, never to full.
const REFILL_TO_FULL: f64 = 2.0;
/// Readings further apart than this leave a hole in the record.
const GAP_OK: i64 = 30 * MIN;
/// Read at most this much of the end of windows.jsonl: months of windows.
const TAIL_BYTES: u64 = 4 * 1024 * 1024;

pub fn windows_path() -> PathBuf {
    data_dir().join("windows.jsonl")
}

fn state_path() -> PathBuf {
    data_dir().join("windows_state.json")
}

/* -------------------------------------------------------------------- types */

/// One closed window of one limit, as the readings show it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct WindowRecord {
    pub account_id: String,
    pub bucket_id: String,
    /// "5h", "weekly", ... Absent when drawdown never learned the window's length.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window: Option<String>,
    /// True for a limit on every model, false for a model-specific one inside it.
    pub all_models: bool,
    /// When the window began: the reset minus the window's length.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_at: Option<String>,
    /// When the limit reset.
    pub reset_at: String,
    /// True when the provider reported the reset time; false when it is inferred from the
    /// readings either side of the refill.
    pub reset_exact: bool,
    /// For an inferred reset, how far off it can be, in minutes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reset_within_min: Option<f64>,
    /// Percent left at the last reading before the reset: capacity that expired unused. Absent
    /// when that reading was too long before the reset to stand for it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unused_pct: Option<f64>,
    /// Minutes between the last reading and the reset (for an inferred reset, the whole gap).
    pub last_reading_min_before_reset: f64,
    /// Whether the limit reached zero. Absent when the readings cannot say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ran_dry: Option<bool>,
    /// First reading at zero. Absent when the limit was already at zero when the readings began.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub zero_at: Option<String>,
    /// Hours from reaching zero until the reset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hours_at_zero: Option<f64>,
    /// True when `hours_at_zero` is a lower bound: the limit was already at zero when the readings
    /// began, or a long gap hides when it got there.
    #[serde(default)]
    pub hours_at_zero_at_least: bool,
    /// Readings inside this window.
    pub readings: u32,
    pub first_reading_at: String,
    /// Share of the window the readings cover, not counting gaps over 30 minutes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub coverage_pct: Option<f64>,
    /// True when the readings began part-way through this window.
    pub started_mid_window: bool,
}

/// A window still running, as tracked between readings.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Open {
    first_at: i64,
    /// The window began at a reset drawdown saw (rather than part-way, at the first reading).
    after_reset: bool,
    last_at: i64,
    last_pct: f64,
    readings: u32,
    /// Time covered by readings no more than `GAP_OK` apart.
    observed_ms: i64,
    /// The reset the provider reported for this window, if any.
    reset_at: Option<i64>,
    /// First reading of the current stretch at zero.
    zero_since: Option<i64>,
    /// Gap between the last reading above zero and `zero_since`. None when the window was
    /// already at zero at its first reading.
    zero_gap: Option<i64>,
    /// Stretches at zero that ended without a reset (rare; a provider correcting itself).
    zero_done_ms: i64,
}

/// What drawdown knows about an account, kept so `drawdown waste` works without a fresh reading.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AccountMeta {
    pub label: String,
    pub provider: Provider,
    /// The monthly price drawdown last used for this account (0 when unknown).
    #[serde(default)]
    pub monthly_usd: f64,
}

/// What drawdown knows about a limit beyond its readings.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct LimitMeta {
    pub window: String,
    /// Model family for a model-specific limit ("Fable only"); empty for an all-models limit.
    #[serde(default)]
    pub group: String,
    pub all_models: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct WindowState {
    /// Bytes of history.jsonl already read.
    #[serde(default)]
    offset: u64,
    /// The start of history.jsonl when it was read, to notice a file that was rewritten.
    #[serde(default)]
    head: Option<String>,
    #[serde(default)]
    open: BTreeMap<String, Open>,
    #[serde(default)]
    pub accounts: BTreeMap<String, AccountMeta>,
    /// Account ids in the order the config lists them.
    #[serde(default)]
    pub order: Vec<String>,
    #[serde(default)]
    pub limits: BTreeMap<String, LimitMeta>,
}

/* ---------------------------------------------------------------- tracking */

fn iso(ms: i64) -> String {
    Utc.timestamp_millis_opt(ms)
        .single()
        .map(|d| d.to_rfc3339_opts(SecondsFormat::Secs, true))
        .unwrap_or_default()
}

fn round1(v: f64) -> f64 {
    (v * 10.0).round() / 10.0
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

/// Milliseconds as hours, to the nearest 36 seconds.
fn hours(ms: i64) -> f64 {
    round2(ms as f64 / HOUR as f64)
}

fn split_key(key: &str) -> (&str, &str) {
    key.split_once(':').unwrap_or((key, ""))
}

/// A limit's window and kind when no reading has said: from its id, which every provider builds
/// from the window ("claude-7d", "gemini-5h", "3p-weekly", "claude-7d-fable").
fn guess_meta(key: &str, accounts: &BTreeMap<String, AccountMeta>) -> LimitMeta {
    let (account, bucket) = split_key(key);
    let b = bucket.to_ascii_lowercase();
    let window = if b.contains("5h") {
        "5h"
    } else if b.contains("7d") || b.contains("weekly") {
        "weekly"
    } else if b.contains("daily") {
        "daily"
    } else if b.contains("monthly") {
        "monthly"
    } else {
        ""
    };
    let provider = accounts.get(account).map(|a| a.provider).or_else(|| {
        Provider::from_str_loose(account.split('-').next().unwrap_or(""))
    });
    let all_models = match provider {
        Some(Provider::Claude) => b == "claude-5h" || b == "claude-7d",
        Some(Provider::Codex) => true,
        _ => false,
    };
    // The model family is what is left of the id without the provider and the window:
    // "claude-7d-fable" -> "Fable", "gemini-5h" -> "Gemini".
    let group = if all_models {
        String::new()
    } else {
        let words: Vec<String> = b
            .split(['-', '_'])
            .filter(|w| !w.is_empty() && !["claude", "codex", "5h", "7d", "weekly", "daily", "monthly"].contains(w))
            .map(|w| {
                let mut c = w.chars();
                c.next().map(|f| f.to_uppercase().collect::<String>() + c.as_str()).unwrap_or_default()
            })
            .collect();
        if words.is_empty() { bucket.to_string() } else { words.join(" ") }
    };
    LimitMeta { window: window.into(), group, all_models }
}

impl WindowState {
    pub fn meta(&self, key: &str) -> LimitMeta {
        self.limits.get(key).cloned().unwrap_or_else(|| guess_meta(key, &self.accounts))
    }

    /// Note each account's label and price and each limit's window from a fresh reading.
    pub fn learn(&mut self, report: &DrawdownReport) {
        let mut order = Vec::new();
        for snap in real_accounts(report, None) {
            order.push(snap.account.id.clone());
            self.accounts.insert(
                snap.account.id.clone(),
                AccountMeta {
                    label: snap.account.label.clone(),
                    provider: snap.account.provider,
                    monthly_usd: snap.effective_monthly_cost_usd,
                },
            );
            for b in &snap.buckets {
                let group = group_label(snap, b);
                self.limits.insert(
                    format!("{}:{}", snap.account.id, b.id),
                    LimitMeta { window: b.window.clone(), all_models: group.is_empty(), group },
                );
            }
        }
        for id in self.order.drain(..) {
            if !order.contains(&id) {
                order.push(id);
            }
        }
        self.order = order;
    }

    /// The limits with a window still running at zero, and since when.
    pub fn dry_since(&self, key: &str) -> Option<(i64, bool, i64)> {
        let o = self.open.get(key)?;
        o.zero_since.map(|z| (z, o.zero_gap.is_none(), o.last_at))
    }
}

/// How a window ended.
struct Close {
    reset_at: i64,
    exact: bool,
    /// For an inferred reset: the first reading after the refill.
    after_at: Option<i64>,
}

fn open_window(at: i64, pct: f64, reset: Option<i64>, after_reset: bool) -> Open {
    let zero = pct <= ZERO;
    Open {
        first_at: at,
        after_reset,
        last_at: at,
        last_pct: pct,
        readings: 1,
        observed_ms: 0,
        reset_at: reset,
        zero_since: zero.then_some(at),
        zero_gap: None,
        zero_done_ms: 0,
    }
}

/// Whether a reading at `at` belongs to a new window of the same limit: the reset the provider
/// reported has passed, the provider moved the reset well past the old one, or the limit rose by a
/// refill's worth (small rises are noise, unless they land at full). The one rule both the window
/// record and the alerts use.
pub fn new_window(
    old_reset: Option<i64>,
    new_reset: Option<i64>,
    old_pct: f64,
    new_pct: f64,
    at: i64,
    len: Option<i64>,
) -> bool {
    let passed = old_reset.is_some_and(|r| at >= r);
    let moved = matches!((old_reset, new_reset), (Some(a), Some(b)) if b - a > (len.unwrap_or(0) / 4).max(30 * MIN));
    let rise = new_pct - old_pct;
    let refilled = rise >= REFILL_JUMP || (rise >= REFILL_TO_FULL && new_pct >= 99.5);
    passed || moved || refilled
}

/// Feed one reading of one limit. Returns the window it closed, if it closed one.
fn feed(
    open: &mut BTreeMap<String, Open>,
    key: &str,
    meta: &LimitMeta,
    at: i64,
    pct: f64,
    reset: Option<i64>,
) -> Option<WindowRecord> {
    // A reset time already past says nothing about the window now running.
    let reset = reset.filter(|r| *r > at);
    let Some(o) = open.get_mut(key) else {
        open.insert(key.to_string(), open_window(at, pct, reset, false));
        return None;
    };
    if at <= o.last_at {
        return None; // out of order or repeated
    }
    let len = win_ms(&meta.window);
    let passed = o.reset_at.is_some_and(|r| at >= r);
    if new_window(o.reset_at, reset, o.last_pct, pct, at, len) {
        let close = match o.reset_at {
            Some(r) if passed => Close { reset_at: r, exact: true, after_at: None },
            _ => Close { reset_at: o.last_at + (at - o.last_at) / 2, exact: false, after_at: Some(at) },
        };
        let rec = close_window(key, meta, o, close);
        *o = open_window(at, pct, reset, true);
        return Some(rec);
    }
    let gap = at - o.last_at;
    if gap <= GAP_OK {
        o.observed_ms += gap;
    }
    if pct <= ZERO {
        if o.zero_since.is_none() {
            o.zero_since = Some(at);
            o.zero_gap = Some(gap);
        }
    } else if let Some(z) = o.zero_since.take() {
        // Back above zero without a refill: count the stretch and carry on.
        o.zero_done_ms += o.last_at - z;
        o.zero_gap = None;
    }
    o.last_at = at;
    o.last_pct = pct;
    o.readings += 1;
    if reset.is_some() {
        o.reset_at = reset;
    }
    None
}

fn close_window(key: &str, meta: &LimitMeta, o: &Open, close: Close) -> WindowRecord {
    let (account, bucket) = split_key(key);
    let len = win_ms(&meta.window);
    let reset = close.reset_at;
    // How long before the reset nothing was read. For an inferred reset the refill could have
    // happened anywhere in the gap, so the whole gap counts.
    let blind = close.after_at.unwrap_or(reset) - o.last_at;
    let tolerance = len.map(|l| l / 20).unwrap_or(0).max(GAP_OK);
    let unused_pct = if o.last_pct <= ZERO {
        Some(0.0)
    } else if blind <= tolerance {
        Some(round1(o.last_pct))
    } else {
        None
    };
    let dry = o.zero_since.is_some() || o.zero_done_ms > 0;
    let ran_dry = if dry {
        Some(true)
    } else if unused_pct.is_some() {
        Some(false)
    } else {
        None
    };
    let (zero_at, hours_at_zero, at_least) = match o.zero_since {
        Some(z) => {
            let ms = (reset - z).max(0) + o.zero_done_ms;
            // When the limit got to zero is known to within the gap before the first zero reading.
            let at_least = match o.zero_gap {
                None => true,
                Some(g) => g > (15 * MIN).max(ms / 10),
            };
            let zero_at = o.zero_gap.map(|_| iso(z));
            (zero_at, Some(hours(ms)), at_least)
        }
        None if o.zero_done_ms > 0 => (None, Some(hours(o.zero_done_ms)), true),
        None => (None, None, false),
    };
    let start = len.map(|l| reset - l);
    let coverage_pct = len.map(|l| {
        let mut seen = o.observed_ms;
        if close.after_at.is_none() && blind <= GAP_OK {
            seen += blind;
        }
        // Idle readings from before a window that starts at first use can push this past the
        // window's length; such a window was watched throughout.
        round1((seen as f64 / l as f64 * 100.0).clamp(0.0, 100.0))
    });
    WindowRecord {
        account_id: account.to_string(),
        bucket_id: bucket.to_string(),
        window: (!meta.window.is_empty()).then(|| meta.window.clone()),
        all_models: meta.all_models,
        start_at: start.map(iso),
        reset_at: iso(reset),
        reset_exact: close.exact,
        reset_within_min: close.after_at.map(|a| round1((a - o.last_at) as f64 / 2.0 / MIN as f64)),
        unused_pct,
        last_reading_min_before_reset: round1(blind as f64 / MIN as f64),
        ran_dry,
        zero_at,
        hours_at_zero,
        hours_at_zero_at_least: at_least,
        readings: o.readings,
        first_reading_at: iso(o.first_at),
        coverage_pct,
        started_mid_window: !o.after_reset,
    }
}

/// Close every window whose reported reset has passed, even with no reading since.
fn expire(state: &mut WindowState, now: i64, out: &mut Vec<WindowRecord>) {
    let due: Vec<String> = state
        .open
        .iter()
        .filter(|(_, o)| o.reset_at.is_some_and(|r| r <= now))
        .map(|(k, _)| k.clone())
        .collect();
    for key in due {
        let meta = state.meta(&key);
        if let Some(o) = state.open.remove(&key) {
            let reset = o.reset_at.unwrap_or(now);
            out.push(close_window(&key, &meta, &o, Close { reset_at: reset, exact: true, after_at: None }));
        }
    }
}

fn feed_point(state: &mut WindowState, p: &HistoryPoint, out: &mut Vec<WindowRecord>) {
    let Some(at) = crate::insight::parse_ms(&p.ts) else {
        return;
    };
    for (key, pct) in &p.bucket_remaining {
        let reset = p.bucket_resets.get(key).and_then(|r| crate::insight::parse_ms(r));
        let meta = state.meta(key);
        if let Some(rec) = feed(&mut state.open, key, &meta, at, *pct, reset) {
            out.push(rec);
        }
    }
}

/* ------------------------------------------------------------- persistence */

pub fn load_state() -> WindowState {
    fs::read_to_string(state_path())
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

pub fn save_state(state: &WindowState) {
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

fn file_head(path: &std::path::Path) -> Option<String> {
    let mut f = File::open(path).ok()?;
    let mut buf = [0u8; 64];
    let n = f.read(&mut buf).ok()?;
    Some(String::from_utf8_lossy(&buf[..n]).into_owned())
}

/// Readings appended to history.jsonl since the last call. Only whole lines are taken, so a
/// reading being written right now waits for the next call.
fn read_new_points(state: &mut WindowState) -> Vec<HistoryPoint> {
    let path = history_path();
    let Ok(mut f) = File::open(&path) else {
        return Vec::new();
    };
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    let head = file_head(&path);
    if len < state.offset || (state.offset > 0 && head != state.head) {
        // The file was replaced or thinned: read it again. Windows already recorded are not
        // recorded twice (see `append_records`).
        state.offset = 0;
        state.open.clear();
    }
    state.head = head;
    if f.seek(SeekFrom::Start(state.offset)).is_err() {
        return Vec::new();
    }
    let mut buf = Vec::new();
    if f.take(len.saturating_sub(state.offset)).read_to_end(&mut buf).is_err() {
        return Vec::new();
    }
    let Some(end) = buf.iter().rposition(|&c| c == b'\n') else {
        return Vec::new();
    };
    state.offset += (end + 1) as u64;
    parse_points(&buf[..end])
}

/// Every reading in a run of JSON lines. Two writers racing can leave two readings on one line,
/// so each line is read as a stream; anything unreadable is skipped.
fn parse_points(bytes: &[u8]) -> Vec<HistoryPoint> {
    let mut out = Vec::new();
    for line in bytes.split(|&c| c == b'\n') {
        for p in serde_json::Deserializer::from_slice(line).into_iter::<HistoryPoint>() {
            match p {
                Ok(p) => out.push(p),
                Err(_) => break,
            }
        }
    }
    out
}

/// The closed windows on record, oldest first (only the newest few months are read).
pub fn load_records() -> Vec<WindowRecord> {
    let Ok(mut f) = File::open(windows_path()) else {
        return Vec::new();
    };
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    let start = len.saturating_sub(TAIL_BYTES);
    if f.seek(SeekFrom::Start(start)).is_err() {
        return Vec::new();
    }
    let mut buf = Vec::new();
    if f.read_to_end(&mut buf).is_err() {
        return Vec::new();
    }
    let body = if start > 0 {
        // Drop the partial first line.
        match buf.iter().position(|&c| c == b'\n') {
            Some(i) => &buf[i + 1..],
            None => &[][..],
        }
    } else {
        &buf[..]
    };
    body.split(|&c| c == b'\n')
        .filter_map(|l| serde_json::from_slice::<WindowRecord>(l).ok())
        .collect()
}

/// Two records of the same window: same limit, resets closer together than any two of its
/// windows can be.
fn same_window(a: &WindowRecord, b: &WindowRecord) -> bool {
    if a.account_id != b.account_id || a.bucket_id != b.bucket_id {
        return false;
    }
    let (Some(ra), Some(rb)) = (crate::insight::parse_ms(&a.reset_at), crate::insight::parse_ms(&b.reset_at)) else {
        return false;
    };
    let len = a.window.as_deref().and_then(win_ms).unwrap_or(0);
    (ra - rb).abs() < (len / 2).max(HOUR)
}

/// The records in `new` that are not on file yet.
fn unrecorded(existing: &[WindowRecord], new: Vec<WindowRecord>) -> Vec<WindowRecord> {
    let mut fresh: Vec<WindowRecord> = Vec::new();
    for w in new {
        if existing.iter().chain(fresh.iter()).any(|e| same_window(e, &w)) {
            continue;
        }
        fresh.push(w);
    }
    fresh
}

fn append_records(new: Vec<WindowRecord>) -> Vec<WindowRecord> {
    if new.is_empty() {
        return new;
    }
    let fresh = unrecorded(&load_records(), new);
    if fresh.is_empty() {
        return fresh;
    }
    let path = windows_path();
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let mut text = String::new();
    for w in &fresh {
        if let Ok(line) = serde_json::to_string(w) {
            text.push_str(&line);
            text.push('\n');
        }
    }
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&path) {
        let _ = f.write_all(text.as_bytes());
    }
    fresh
}

/// Bring the record up to date: read the readings added to history.jsonl since the last call,
/// close windows whose reset has passed, and append the newly closed ones to windows.jsonl.
/// Returns the windows recorded by this call.
pub fn update(state: &mut WindowState, now: i64) -> Vec<WindowRecord> {
    let mut closed = Vec::new();
    for p in read_new_points(state) {
        feed_point(state, &p, &mut closed);
    }
    expire(state, now, &mut closed);
    append_records(closed)
}

/* ---------------------------------------------------------------- summary */

/// Totals over a period, for one account or all of them.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct WasteTotals {
    /// Closed windows of the main weekly limit (the one on all models) with a known unused share.
    pub weekly_windows: u32,
    /// Average percent of the main weekly limit left unused at its reset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avg_unused_weekly_pct: Option<f64>,
    /// Hours an all-models limit sat at zero, so the account could not be used at all. Overlapping
    /// limits are counted once.
    pub hours_at_zero: f64,
    /// Hours a model-specific limit sat at zero while the account itself had room.
    pub model_hours_at_zero: f64,
    /// True when some stretch at zero began before the readings did, so the hours are a floor.
    pub hours_at_zero_at_least: bool,
    /// Estimated dollar value of main weekly capacity that expired unused. An estimate: see `method`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub est_unused_usd: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AccountWaste {
    pub account_id: String,
    pub label: String,
    pub provider: Provider,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub monthly_price_usd: Option<f64>,
    #[serde(flatten)]
    pub totals: WasteTotals,
    /// Why there is no dollar figure, when there is none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct LimitWaste {
    /// "<account_id>:<bucket_id>"
    pub key: String,
    pub account_id: String,
    pub bucket_id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window: Option<String>,
    pub all_models: bool,
    /// Average percent unused at reset over `windows` that have the figure.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avg_unused_pct: Option<f64>,
    /// When the window now running reached zero, if it is at zero.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at_zero_since: Option<String>,
    /// True when the limit was already at zero at the first reading, so `at_zero_since` is when
    /// the readings began rather than when it ran dry.
    #[serde(default)]
    pub at_zero_before_readings: bool,
    /// Recent closed windows, newest first.
    pub windows: Vec<WindowRecord>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct WasteSummary {
    pub days: u32,
    pub since: String,
    pub overall: WasteTotals,
    pub accounts: Vec<AccountWaste>,
    pub limits: Vec<LimitWaste>,
    /// How the dollar estimate is made, in a sentence.
    pub method: String,
}

pub const METHOD: &str = "Estimate: each account's monthly price spread over its weeks (x12/52), times the share of its main weekly limit left at each reset in the period. Model-specific and 5-hour limits are not added, because they overlap the main one.";

/// The account's main weekly limit: the weekly window on all models. None when it has none or
/// more than one, since the plan's price cannot then be pinned to one pool.
fn main_weekly<'a>(keys: impl Iterator<Item = &'a String>, state: &WindowState) -> Option<String> {
    let found: Vec<&String> = keys
        .filter(|k| {
            let m = state.meta(k);
            m.all_models && win_ms(&m.window).is_some_and(|l| l >= 6 * 24 * HOUR && l <= 8 * 24 * HOUR)
        })
        .collect();
    (found.len() == 1).then(|| found[0].clone())
}

/// Merge overlapping [from, to) stretches and add up their hours.
fn union_hours(mut spans: Vec<(i64, i64)>) -> f64 {
    spans.retain(|(a, b)| b > a);
    spans.sort();
    let mut total = 0i64;
    let mut cur: Option<(i64, i64)> = None;
    for (a, b) in spans {
        match cur {
            Some((ca, cb)) if a <= cb => cur = Some((ca, cb.max(b))),
            Some((ca, cb)) => {
                total += cb - ca;
                cur = Some((a, b));
            }
            None => cur = Some((a, b)),
        }
    }
    if let Some((a, b)) = cur {
        total += b - a;
    }
    hours(total)
}

pub fn limit_title(label: &str, meta: &LimitMeta) -> String {
    let w = if meta.window.is_empty() { "limit".to_string() } else { win_name(&meta.window).to_lowercase() };
    if meta.all_models || meta.group.is_empty() {
        format!("{label} {w}")
    } else {
        format!("{} {w} on {label}", meta.group.trim_end_matches(" only"))
    }
}

/// The waste summary over the last `days` days, from the closed windows on record and the windows
/// still running. Pure: everything it needs is passed in.
pub fn summarize(state: &WindowState, records: &[WindowRecord], days: u32, now: i64) -> WasteSummary {
    let since = now - days as i64 * 24 * HOUR;
    let in_period: Vec<&WindowRecord> = records
        .iter()
        .filter(|w| crate::insight::parse_ms(&w.reset_at).is_some_and(|r| r > since && r <= now))
        .collect();

    // Every limit drawdown knows of, by account.
    let mut keys: BTreeSet<String> = state.limits.keys().cloned().collect();
    keys.extend(state.open.keys().cloned());
    keys.extend(in_period.iter().map(|w| format!("{}:{}", w.account_id, w.bucket_id)));
    let mut account_ids: Vec<String> = state.order.clone();
    for k in &keys {
        let a = split_key(k).0.to_string();
        if !account_ids.contains(&a) {
            account_ids.push(a);
        }
    }

    let mut accounts = Vec::new();
    let mut limits = Vec::new();
    let mut overall = WasteTotals::default();
    let mut overall_unused: Vec<f64> = Vec::new();

    for id in &account_ids {
        let Some(meta) = state.accounts.get(id) else {
            continue;
        };
        let mine: Vec<&String> = keys.iter().filter(|k| split_key(k).0 == id).collect();
        if mine.is_empty() {
            continue;
        }
        let main = main_weekly(mine.iter().copied(), state);
        let mut zero_all: Vec<(i64, i64)> = Vec::new();
        let mut zero_model: Vec<(i64, i64)> = Vec::new();
        let mut at_least = false;
        let mut main_unused: Vec<f64> = Vec::new();

        let mut sorted = mine.clone();
        sorted.sort_by_key(|k| {
            let m = state.meta(k);
            (!m.all_models, win_rank(&m.window), (*k).clone())
        });
        for key in sorted {
            let lm = state.meta(key);
            let (_, bucket) = split_key(key);
            let mut ws: Vec<WindowRecord> = in_period
                .iter()
                .filter(|w| w.account_id == *id && w.bucket_id == bucket)
                .map(|w| (*w).clone())
                .collect();
            ws.sort_by(|a, b| b.reset_at.cmp(&a.reset_at));
            for w in &ws {
                let reset = crate::insight::parse_ms(&w.reset_at).unwrap_or(now);
                if let Some(h) = w.hours_at_zero {
                    let from = reset - (h * HOUR as f64) as i64;
                    let span = (from.max(since), reset.min(now));
                    if w.all_models { zero_all.push(span) } else { zero_model.push(span) }
                    at_least |= w.hours_at_zero_at_least;
                }
                if Some(key) == main.as_ref() {
                    if let Some(u) = w.unused_pct {
                        main_unused.push(u);
                    }
                }
            }
            let mut at_zero_since = None;
            let mut at_zero_before_readings = false;
            if let Some((z, from_start, last)) = state.dry_since(key) {
                let span = (z.max(since), last.min(now));
                if lm.all_models { zero_all.push(span) } else { zero_model.push(span) }
                at_least |= from_start;
                at_zero_since = Some(iso(z));
                at_zero_before_readings = from_start;
            }
            let unused: Vec<f64> = ws.iter().filter_map(|w| w.unused_pct).collect();
            limits.push(LimitWaste {
                key: key.clone(),
                account_id: id.clone(),
                bucket_id: bucket.to_string(),
                name: limit_title(&meta.label, &lm),
                window: (!lm.window.is_empty()).then(|| lm.window.clone()),
                all_models: lm.all_models,
                avg_unused_pct: (!unused.is_empty()).then(|| round1(unused.iter().sum::<f64>() / unused.len() as f64)),
                at_zero_since,
                at_zero_before_readings,
                windows: ws.into_iter().take(6).collect(),
            });
        }

        let price = (meta.monthly_usd > 0.0).then_some(meta.monthly_usd);
        let (est, note) = match (price, &main) {
            (None, _) => (None, Some("No monthly price, so no dollar figure.".to_string())),
            (Some(_), None) => (
                None,
                Some("No single weekly limit covers every model, so the price cannot be pinned to one pool.".to_string()),
            ),
            (Some(_), Some(_)) if main_unused.is_empty() => {
                (None, Some("No weekly window has closed with enough readings yet.".to_string()))
            }
            (Some(p), Some(_)) => {
                let weekly = p * 12.0 / 52.0;
                (Some((main_unused.iter().map(|u| weekly * u / 100.0).sum::<f64>() * 100.0).round() / 100.0), None)
            }
        };
        let totals = WasteTotals {
            weekly_windows: main_unused.len() as u32,
            avg_unused_weekly_pct: (!main_unused.is_empty())
                .then(|| round1(main_unused.iter().sum::<f64>() / main_unused.len() as f64)),
            hours_at_zero: union_hours(zero_all),
            model_hours_at_zero: union_hours(zero_model),
            hours_at_zero_at_least: at_least,
            est_unused_usd: est,
        };
        overall.weekly_windows += totals.weekly_windows;
        overall.hours_at_zero = round2(overall.hours_at_zero + totals.hours_at_zero);
        overall.model_hours_at_zero = round2(overall.model_hours_at_zero + totals.model_hours_at_zero);
        overall.hours_at_zero_at_least |= totals.hours_at_zero_at_least;
        if let Some(e) = est {
            overall.est_unused_usd = Some(((overall.est_unused_usd.unwrap_or(0.0) + e) * 100.0).round() / 100.0);
        }
        overall_unused.extend(main_unused);
        accounts.push(AccountWaste {
            account_id: id.clone(),
            label: meta.label.clone(),
            provider: meta.provider,
            monthly_price_usd: price,
            totals,
            note,
        });
    }
    overall.avg_unused_weekly_pct =
        (!overall_unused.is_empty()).then(|| round1(overall_unused.iter().sum::<f64>() / overall_unused.len() as f64));

    WasteSummary { days, since: iso(since), overall, accounts, limits, method: METHOD.to_string() }
}

#[cfg(test)]
mod tests {
    use super::*;

    const T0: i64 = 1_796_000_000_000; // a fixed instant, minutes apart below

    fn weekly(all: bool) -> LimitMeta {
        LimitMeta { window: "weekly".into(), group: if all { String::new() } else { "Fable only".into() }, all_models: all }
    }

    fn run(meta: &LimitMeta, readings: &[(i64, f64, Option<i64>)]) -> Vec<WindowRecord> {
        let mut open = BTreeMap::new();
        readings
            .iter()
            .filter_map(|(at, pct, reset)| feed(&mut open, "a:w", meta, *at, *pct, *reset))
            .collect()
    }

    #[test]
    fn a_refill_without_a_reported_reset_closes_the_window_between_the_readings() {
        // Readings every 2 minutes, part-way through a weekly window, refilled between the last two.
        let mut rs: Vec<(i64, f64, Option<i64>)> = (0..10).map(|i| (T0 + i * 2 * MIN, 49.0, None)).collect();
        rs.push((T0 + 10 * 2 * MIN, 100.0, None));
        let out = run(&weekly(true), &rs);
        assert_eq!(out.len(), 1);
        let w = &out[0];
        assert!(!w.reset_exact);
        assert_eq!(w.reset_within_min, Some(1.0));
        assert_eq!(w.reset_at, iso(T0 + 19 * MIN));
        assert_eq!(w.unused_pct, Some(49.0));
        assert_eq!(w.ran_dry, Some(false));
        assert_eq!(w.readings, 10);
        assert!(w.started_mid_window);
        // 18 minutes of readings out of a week
        assert_eq!(w.coverage_pct, Some(0.2));
    }

    #[test]
    fn a_reported_reset_gives_an_exact_close_and_the_time_at_zero() {
        let reset = T0 + 10 * HOUR;
        let rs = vec![
            (T0, 20.0, Some(reset)),
            (T0 + HOUR, 5.0, Some(reset)),
            (T0 + HOUR + 10 * MIN, 0.0, Some(reset)),
            (T0 + 5 * HOUR, 0.0, Some(reset)),
            (reset + 2 * MIN, 100.0, Some(reset + 7 * 24 * HOUR)),
        ];
        let out = run(&weekly(true), &rs);
        assert_eq!(out.len(), 1);
        let w = &out[0];
        assert!(w.reset_exact);
        assert_eq!(w.reset_at, iso(reset));
        assert_eq!(w.unused_pct, Some(0.0));
        assert_eq!(w.ran_dry, Some(true));
        assert_eq!(w.zero_at, Some(iso(T0 + HOUR + 10 * MIN)));
        assert_eq!(w.hours_at_zero, Some(8.83));
        assert!(!w.hours_at_zero_at_least);
    }

    #[test]
    fn a_window_already_at_zero_when_readings_began_gives_a_floor_not_a_figure() {
        let rs = vec![(T0, 0.0, None), (T0 + 3 * HOUR, 0.0, None), (T0 + 3 * HOUR + 2 * MIN, 100.0, None)];
        let w = &run(&weekly(false), &rs)[0];
        assert_eq!(w.zero_at, None);
        assert!(w.hours_at_zero_at_least);
        assert_eq!(w.hours_at_zero, Some(3.02));
        assert!(!w.all_models);
    }

    #[test]
    fn a_long_gap_before_the_reset_leaves_the_unused_share_out() {
        // Last reading at 60%, then nothing for two days, then a refill.
        let rs = vec![(T0, 70.0, None), (T0 + 10 * MIN, 60.0, None), (T0 + 48 * HOUR, 100.0, None)];
        let w = &run(&weekly(true), &rs)[0];
        assert_eq!(w.unused_pct, None);
        assert_eq!(w.ran_dry, None);
        // A 5-hour limit's tolerance is 30 minutes: a 40-minute gap is too long.
        let five = LimitMeta { window: "5h".into(), group: String::new(), all_models: true };
        let rs = vec![(T0, 70.0, None), (T0 + 40 * MIN, 100.0, None)];
        assert_eq!(run(&five, &rs)[0].unused_pct, None);
        let rs = vec![(T0, 70.0, None), (T0 + 20 * MIN, 100.0, None)];
        assert_eq!(run(&five, &rs)[0].unused_pct, Some(70.0));
    }

    #[test]
    fn a_small_rise_to_full_is_a_refill_but_a_small_rise_short_of_it_is_noise() {
        let rs = vec![(T0, 95.33, None), (T0 + 2 * MIN, 100.0, None)];
        assert_eq!(run(&weekly(true), &rs).len(), 1);
        let rs = vec![(T0, 98.4, None), (T0 + 2 * MIN, 99.9, None)];
        assert!(run(&weekly(true), &rs).is_empty());
        let rs = vec![(T0, 91.0, None), (T0 + 2 * MIN, 92.7, None)];
        assert!(run(&weekly(true), &rs).is_empty());
    }

    #[test]
    fn small_rises_are_noise_and_stale_resets_are_ignored() {
        let reset = T0 + 3 * HOUR;
        let rs = vec![
            (T0, 96.5, Some(reset)),
            (T0 + 2 * MIN, 96.8, Some(reset)),
            // A reset already in the past, as a cached reading reports after its window ended.
            (T0 + 4 * MIN, 96.0, Some(T0 - HOUR)),
        ];
        assert!(run(&weekly(true), &rs).is_empty());
    }

    #[test]
    fn a_reset_that_moves_a_long_way_is_a_new_window() {
        let r1 = T0 + HOUR;
        let rs = vec![(T0, 50.0, Some(r1)), (T0 + 2 * MIN, 50.0, Some(r1 + 7 * 24 * HOUR))];
        let out = run(&weekly(true), &rs);
        assert_eq!(out.len(), 1);
        assert!(!out[0].reset_exact);
    }

    #[test]
    fn recording_the_same_windows_twice_adds_nothing() {
        let rs = vec![(T0, 40.0, None), (T0 + 2 * MIN, 100.0, None)];
        let first = run(&weekly(true), &rs);
        let again = run(&weekly(true), &rs);
        assert_eq!(unrecorded(&first, again).len(), 0);
        // A slightly different inference of the same reset (thinned history) is still the same.
        let thinned = vec![(T0 - 20 * MIN, 41.0, None), (T0 + 30 * MIN, 100.0, None)];
        assert_eq!(unrecorded(&first, run(&weekly(true), &thinned)).len(), 0);
        // A window a week later is not.
        let later = vec![(T0 + 7 * 24 * HOUR, 30.0, None), (T0 + 7 * 24 * HOUR + 2 * MIN, 100.0, None)];
        assert_eq!(unrecorded(&first, run(&weekly(true), &later)).len(), 1);
    }

    #[test]
    fn merged_lines_from_racing_writers_are_both_read() {
        let a = r#"{"ts":"2026-12-09T22:39:20Z","total_monthly_cost_usd":0.0,"tokens_today":1,"estimated_api_value_30d_usd":0.0,"bucket_remaining":{"a:w":10.0}}"#;
        let b = r#"{"ts":"2026-12-09T22:41:20Z","total_monthly_cost_usd":0.0,"tokens_today":1,"estimated_api_value_30d_usd":0.0,"bucket_remaining":{"a:w":9.0},"bucket_resets":{"a:w":"2026-12-10T00:00:00Z"}}"#;
        let text = format!("{a}{b}\nnot json\n{a}");
        let pts = parse_points(text.as_bytes());
        assert_eq!(pts.len(), 3);
        assert_eq!(pts[1].bucket_resets.get("a:w").map(String::as_str), Some("2026-12-10T00:00:00Z"));
    }

    #[test]
    fn the_dollar_estimate_uses_only_the_main_weekly_limit() {
        let mut state = WindowState::default();
        state.accounts.insert(
            "a".into(),
            AccountMeta { label: "Work".into(), provider: Provider::Claude, monthly_usd: 200.0 },
        );
        state.accounts.insert(
            "b".into(),
            AccountMeta { label: "Home".into(), provider: Provider::Claude, monthly_usd: 0.0 },
        );
        state.order = vec!["a".into(), "b".into()];
        state.limits.insert("a:claude-7d".into(), weekly(true));
        state.limits.insert("a:claude-7d-fable".into(), weekly(false));
        state.limits.insert("a:claude-5h".into(), LimitMeta { window: "5h".into(), group: String::new(), all_models: true });
        state.limits.insert("b:claude-7d".into(), weekly(true));
        let now = T0 + 20 * 24 * HOUR;
        let rec = |acct: &str, bucket: &str, reset: i64, unused: f64, zero_h: Option<f64>, all: bool, window: &str| WindowRecord {
            account_id: acct.into(),
            bucket_id: bucket.into(),
            window: Some(window.into()),
            all_models: all,
            start_at: None,
            reset_at: iso(reset),
            reset_exact: true,
            reset_within_min: None,
            unused_pct: Some(unused),
            last_reading_min_before_reset: 2.0,
            ran_dry: Some(zero_h.is_some()),
            zero_at: None,
            hours_at_zero: zero_h,
            hours_at_zero_at_least: false,
            readings: 100,
            first_reading_at: iso(reset - HOUR),
            coverage_pct: Some(90.0),
            started_mid_window: false,
        };
        let records = vec![
            rec("a", "claude-7d", T0 + 7 * 24 * HOUR, 52.0, None, true, "weekly"),
            rec("a", "claude-7d", T0 + 14 * 24 * HOUR, 0.0, Some(10.0), true, "weekly"),
            // Inside the all-models limit: never priced, and its hours at zero are counted apart.
            rec("a", "claude-7d-fable", T0 + 14 * 24 * HOUR, 0.0, Some(30.0), false, "weekly"),
            // A 5-hour window at zero during the weekly one's dry stretch: counted once.
            rec("a", "claude-5h", T0 + 14 * 24 * HOUR - 2 * HOUR, 0.0, Some(3.0), true, "5h"),
            rec("a", "claude-5h", T0 + 3 * 24 * HOUR, 80.0, None, true, "5h"),
            // Older than the period.
            rec("a", "claude-7d", T0 - 20 * 24 * HOUR, 90.0, None, true, "weekly"),
            rec("b", "claude-7d", T0 + 7 * 24 * HOUR, 30.0, None, true, "weekly"),
        ];
        let s = summarize(&state, &records, 30, now);
        let a = &s.accounts[0];
        assert_eq!(a.totals.weekly_windows, 2);
        assert_eq!(a.totals.avg_unused_weekly_pct, Some(26.0));
        // $200 a month is $46.15 a week; 52% of one week unused.
        assert_eq!(a.totals.est_unused_usd, Some(24.0));
        assert_eq!(a.totals.hours_at_zero, 10.0);
        assert_eq!(a.totals.model_hours_at_zero, 30.0);
        let b = &s.accounts[1];
        assert_eq!(b.totals.est_unused_usd, None);
        assert!(b.note.is_some());
        assert_eq!(s.overall.est_unused_usd, Some(24.0));
        assert_eq!(s.overall.avg_unused_weekly_pct, Some(27.3));
        assert_eq!(s.overall.weekly_windows, 3);
        // Limits list newest first, the main limits before the model-specific one.
        let names: Vec<&str> = s.limits.iter().map(|l| l.name.as_str()).collect();
        assert_eq!(names, vec!["Work 5-hour", "Work weekly", "Fable weekly on Work", "Home weekly"]);
    }

    #[test]
    fn the_window_and_kind_are_guessed_from_the_id_when_no_reading_said() {
        let accounts = BTreeMap::new();
        assert_eq!(guess_meta("claude-2:claude-7d", &accounts).window, "weekly");
        assert!(guess_meta("claude-2:claude-7d", &accounts).all_models);
        assert!(!guess_meta("claude-2:claude-7d-fable", &accounts).all_models);
        assert_eq!(guess_meta("agy-default:gemini-5h", &accounts).window, "5h");
        assert!(!guess_meta("agy-default:3p-weekly", &accounts).all_models);
        assert_eq!(guess_meta("claude-2:claude-7d-fable", &accounts).group, "Fable");
        assert_eq!(guess_meta("agy-default:gemini-5h", &accounts).group, "Gemini");
    }
}
