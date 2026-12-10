//! Personal records: personal bests over everything the usage ledger holds, by the rules in
//! `docs/records.md` (that file is the specification; the tests below check this code against it).
//!
//! Every reading adds them to the report as `records`; `drawdown records` prints them and
//! `drawdown share` sends them to a public board.
//!
//! Days are the machine's local calendar days: a day runs from its first instant to the first
//! instant of the next, so a day when the clocks change is 23 or 25 hours long.
//!
//! Speed: adding up a few hundred thousand turns takes longer than a reading can spare, so the
//! turns from before the start of the day before yesterday are summed once and kept in
//! `records_cache.json` in the data folder, with a check of what they were summed from: for each
//! log folder, how many turns and the sum of every column records read (for `api` folders, the
//! recorded cost too). Each reading repeats that check (one pass over the ledger's index, inside
//! SQLite, in the same read transaction as everything else; the few `api` turns are read from the
//! table for their cost) and reads only the newer turns; as days pass, the newly settled days are
//! added to the cache. When the check differs, the day boundaries of any summed day have moved
//! (a new time zone), or the ledger was started afresh, everything is summed again.

use crate::config::data_dir;
use crate::ledger::{self, Ledger, Segment, TurnFigures};
use crate::model::{AccountSnapshot, BillingCycle, DrawdownReport, HistoryPoint, Provider};
use crate::windows::WindowRecord;
use anyhow::Result;
use chrono::{DateTime, Datelike, Duration, LocalResult, NaiveDate, NaiveTime, SecondsFormat, TimeZone, Utc};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

/// Version of the record rules. Bump it with `docs/records.md` whenever a definition changes.
pub const VERSION: u32 = 1;
/// Version of the cache's layout and of what it sums. A different version is summed again.
/// 2: `api` turns' recorded cost is summed and checked (December 2026).
const CACHE_VERSION: u32 = 2;
/// Version of `records_prices.json`. A different version is read again from the start of
/// history.jsonl. 2: readings without `subscription_usd` (taken before drawdown recorded it) are
/// told from readings with it unknown (December 2026).
const PRICES_VERSION: u32 = 2;
const CACHE_FILE: &str = "records_cache.json";
const PRICES_FILE: &str = "records_prices.json";
/// Turns from before the start of the local day this many days ago are kept summed.
const SETTLE_DAYS: i32 = 2;
/// A reading's subscription price holds until the next reading, if that comes within this long.
const PRICE_HOLDS_MS: i64 = 7 * 24 * 3_600_000;
/// Four weekly windows in a row span 28 days; one more day allows for a reset drawdown inferred.
const QUOTA_SPAN_MS: i64 = 29 * 24 * 3_600_000;

/* ------------------------------------------------------------------ events */

pub struct Event {
    pub id: &'static str,
    pub title: &'static str,
    pub unit: &'static str,
}

/// The events of version 1, in the order the contract lists them.
pub const EVENTS: [Event; 10] = [
    Event { id: "output_day", title: "Most output in a day", unit: "tokens" },
    Event { id: "output_week", title: "Most output in seven days", unit: "tokens" },
    Event { id: "output_month", title: "Most output in a month", unit: "tokens" },
    Event { id: "value_day", title: "Biggest day at API rates", unit: "usd" },
    Event { id: "session_output", title: "Biggest single session", unit: "tokens" },
    Event { id: "session_turns", title: "Most turns in a session", unit: "turns" },
    Event { id: "streak_days", title: "Longest streak", unit: "days" },
    Event { id: "return_month", title: "Best return on a plan", unit: "ratio" },
    Event { id: "quota_used", title: "Most of a weekly limit used", unit: "percent" },
    Event { id: "local_output_day", title: "Most output from your own hardware in a day", unit: "tokens" },
];

/// `return_month` classes, by the month's subscription dollars: up to $20, $100, $200, and more.
pub const CLASSES: [&str; 4] = ["to-20", "to-100", "to-200", "over-200"];

/// The provider ids records know, in the order they are listed. Turns from any other source are
/// left out of every record.
pub const PROVIDERS: [&str; 5] = ["agy", "api", "claude", "codex", "local"];

pub fn event(id: &str) -> Option<&'static Event> {
    EVENTS.iter().find(|e| e.id == id)
}

fn provider_index(p: &str) -> Option<u8> {
    PROVIDERS.iter().position(|x| *x == p).map(|i| i as u8)
}

fn bit(p: &str) -> u8 {
    provider_index(p).map_or(0, |i| 1 << i)
}

/// Claude, Codex and Antigravity: the subscriptions.
fn subscription_mask() -> u8 {
    bit("agy") | bit("claude") | bit("codex")
}

/// What every event but `local_output_day` counts: the subscriptions and API services.
fn paid_mask() -> u8 {
    subscription_mask() | bit("api")
}

fn local_mask() -> u8 {
    bit("local")
}

fn providers_of(mask: u8) -> Vec<String> {
    PROVIDERS
        .iter()
        .enumerate()
        .filter(|(i, _)| mask & (1 << i) != 0)
        .map(|(_, p)| p.to_string())
        .collect()
}

/// The API-rate value of one model's subscription turns; None when it cannot be known. `api`
/// turns are valued at what they were charged instead (`charged_usd`).
fn value_usd(provider: &str, model: &str, s: &Counts) -> Option<f64> {
    match provider {
        "claude" | "codex" | "agy" => Some(ledger::api_rate_usd(
            model,
            s[IN],
            s[OUT],
            s[CACHE_READ],
            s[CACHE_WRITE],
            s[CACHE_WRITE_1H],
        )),
        _ => None,
    }
}

/// What one day's `api` turns of one model under one log folder were charged, and how many turns
/// that covers, in the order the rest of drawdown prices a turn (`sources::turn_usd`): the cost
/// its log recorded, else the account's own price (`price`), else drawdown's price table. Turns
/// none of these prices are left out of both.
fn charged_usd(model: &str, c: &Charged, price: Option<crate::pricing::ModelPrice>) -> (f64, u64) {
    let (_, _, unlogged, logged_nanos, logged_turns) = *c;
    let mut usd = logged_nanos as f64 / 1e9;
    let mut turns = logged_turns;
    if unlogged[TURNS] > 0 {
        let counts = [unlogged[IN], unlogged[OUT], unlogged[CACHE_READ], unlogged[CACHE_WRITE], unlogged[CACHE_WRITE_1H], 0];
        // Linear in the counts, so pricing the day's sum is pricing each turn.
        let (v, basis) = crate::sources::turn_usd(None, model, &counts, price);
        if basis.unpriced_turns == 0 {
            usd += v;
            turns += unlogged[TURNS];
        }
    }
    (usd, turns)
}

/* ------------------------------------------------------------- the report */

/// Personal records, as the report and `drawdown records --json` carry them.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Records {
    /// Version of the record rules (docs/records.md)
    pub version: u32,
    /// The moment the records count to (RFC 3339, UTC)
    pub as_of: String,
    /// Today's local date
    pub today: String,
    /// The local date of the ledger's first turn
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_day: Option<String>,
    /// One per event the data supports (one per class for `return_month`), in the contract's order
    pub entries: Vec<RecordEntry>,
    /// The events the data cannot support yet, and why
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub absent: Vec<Absent>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RecordEntry {
    pub event: String,
    pub title: String,
    /// "tokens", "usd", "turns", "days", "ratio" or "percent"
    pub unit: String,
    pub value: RecordValue,
    /// First and last local day of the period (YYYY-MM-DD)
    pub start: String,
    pub end: String,
    /// `return_month` only: the class of the month's subscription dollars
    pub class: Option<String>,
    /// Provider ids that contributed, in alphabetical order
    pub providers: Vec<String>,
    /// The billed turns behind the value
    pub turns: u64,
    /// Day events: today's figure so far and where it ranks among all days
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub today: Option<TodayFigure>,
    /// Day events: the best day of the last 30, today included
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub best_30d: Option<PeriodFigure>,
    /// `streak_days`: the streak still running, if there is one
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current: Option<PeriodFigure>,
}

/// A whole number (tokens, turns, days) or an amount (dollars to the cent, a ratio to two places,
/// a percentage to one).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
#[serde(untagged)]
pub enum RecordValue {
    Count(u64),
    Amount(f64),
}

impl RecordValue {
    pub fn as_f64(self) -> f64 {
        match self {
            RecordValue::Count(n) => n as f64,
            RecordValue::Amount(v) => v,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TodayFigure {
    pub value: RecordValue,
    pub turns: u64,
    /// 1 for the best day on record. Absent while today has nothing to rank.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rank: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PeriodFigure {
    pub value: RecordValue,
    pub start: String,
    pub end: String,
    pub turns: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Absent {
    pub event: String,
    pub reason: String,
}

/* --------------------------------------------------------------- calendar */

/// The calendar days are counted in: the machine's time zone, or a made-up one in tests.
pub trait Calendar {
    /// The local date of an instant (microseconds since the epoch); None when out of range.
    fn date_of(&self, us: i64) -> Option<NaiveDate>;
    /// The first instant of a local date, in microseconds since the epoch.
    fn start_of(&self, d: NaiveDate) -> i64;
}

impl<Tz: TimeZone> Calendar for Tz {
    fn date_of(&self, us: i64) -> Option<NaiveDate> {
        DateTime::from_timestamp_micros(us).map(|t| t.with_timezone(self).date_naive())
    }

    fn start_of(&self, d: NaiveDate) -> i64 {
        let midnight = d.and_time(NaiveTime::MIN);
        // A clock change can skip local midnight (the day then begins when the clocks jump
        // forward) or repeat it (the day begins at the first one).
        for minute in 0..24 * 60 {
            let t = midnight + Duration::minutes(minute);
            match self.from_local_datetime(&t) {
                LocalResult::Single(x) => return x.timestamp_micros(),
                LocalResult::Ambiguous(a, b) => return a.timestamp_micros().min(b.timestamp_micros()),
                LocalResult::None => {}
            }
        }
        midnight.and_utc().timestamp_micros()
    }
}

/// Day numbers (days since 1 January of year 1) and the instants they start at, remembered.
struct Days<'a, C: Calendar + ?Sized> {
    cal: &'a C,
    starts: HashMap<i32, i64>,
    /// The day found last, with its first instant and the next day's
    cur: Option<(i32, i64, i64)>,
}

fn day_number(d: NaiveDate) -> i32 {
    d.num_days_from_ce()
}

fn date_of_number(n: i32) -> NaiveDate {
    NaiveDate::from_num_days_from_ce_opt(n).unwrap_or_default()
}

fn ymd(n: i32) -> String {
    date_of_number(n).format("%Y-%m-%d").to_string()
}

impl<'a, C: Calendar + ?Sized> Days<'a, C> {
    fn new(cal: &'a C) -> Self {
        Days { cal, starts: HashMap::new(), cur: None }
    }

    fn start(&mut self, day: i32) -> i64 {
        let cal = self.cal;
        *self.starts.entry(day).or_insert_with(|| cal.start_of(date_of_number(day)))
    }

    /// The day an instant falls in: the one whose first instant is at or before it and whose
    /// next day's first instant is after it.
    fn day_of(&mut self, us: i64) -> Option<i32> {
        if let Some((d, a, b)) = self.cur {
            if us >= a && us < b {
                return Some(d);
            }
        }
        let mut d = day_number(self.cal.date_of(us)?);
        for _ in 0..3 {
            if us < self.start(d) {
                d -= 1;
            } else if us >= self.start(d + 1) {
                d += 1;
            } else {
                break;
            }
        }
        let (a, b) = (self.start(d), self.start(d + 1));
        if us < a || us >= b {
            return None;
        }
        self.cur = Some((d, a, b));
        Some(d)
    }
}

/* -------------------------------------------------------------- summing */

/// Counts kept per group of turns: turns, input, output, cache read, cache write, the one-hour
/// part of cache write.
type Counts = [u64; 6];
const TURNS: usize = 0;
const IN: usize = 1;
const OUT: usize = 2;
const CACHE_READ: usize = 3;
const CACHE_WRITE: usize = 4;
const CACHE_WRITE_1H: usize = 5;

/// One day's turns of one model on one provider: (provider index, model id, counts).
type ModelSums = (u8, i64, Counts);

/// One session: turns, output, first and last turn (microseconds).
type Sess = (u64, u64, i64, i64);

/// One day's `api` turns of one model under one log folder, for what they were charged: (log
/// folder id, model id, the counts of the turns whose log recorded no cost, the recorded cost of
/// the others in billionths of a dollar, how many those are). Whole numbers, so sums do not
/// depend on the order they are added in.
type Charged = (i64, i64, Counts, i64, u64);

#[derive(Debug, Clone, Default, PartialEq)]
struct Agg {
    days: BTreeMap<i32, Vec<ModelSums>>,
    /// Sessions by (provider index, the ledger's session id)
    sessions: HashMap<(u8, i64), Sess>,
    /// `api` turns by day, for charged dollars
    charged: BTreeMap<i32, Vec<Charged>>,
}

/// A recorded cost in billionths of a dollar, when it is one (above zero, as `sources::turn_usd`
/// takes it).
fn logged_nanos(cost: Option<f64>) -> Option<i64> {
    cost.filter(|c| c.is_finite() && *c > 0.0).map(|c| (c * 1e9).round() as i64)
}

fn add_charged(list: &mut Vec<Charged>, x: Charged) {
    match list.iter_mut().find(|c| c.0 == x.0 && c.1 == x.1) {
        Some(c) => {
            for k in 0..6 {
                c.2[k] = c.2[k].saturating_add(x.2[k]);
            }
            c.3 = c.3.saturating_add(x.3);
            c.4 += x.4;
        }
        None => list.push(x),
    }
}

impl Agg {
    /// An `api` turn under log folder `root`, for charged dollars (besides `add`).
    fn add_charged(&mut self, root: i64, day: i32, t: &TurnFigures) {
        let x = match logged_nanos(t.cost) {
            Some(n) => (root, t.model_id, [0; 6], n, 1),
            None => (root, t.model_id, [1, t.input, t.output, t.cache_read, t.cache_write, t.cache_write_1h], 0, 0),
        };
        add_charged(self.charged.entry(day).or_default(), x);
    }

    fn add(&mut self, p: u8, day: i32, t: &TurnFigures) {
        let models = self.days.entry(day).or_default();
        let i = match models.iter().position(|m| m.0 == p && m.1 == t.model_id) {
            Some(i) => i,
            None => {
                models.push((p, t.model_id, [0; 6]));
                models.len() - 1
            }
        };
        let c = &mut models[i].2;
        c[TURNS] += 1;
        c[IN] = c[IN].saturating_add(t.input);
        c[OUT] = c[OUT].saturating_add(t.output);
        c[CACHE_READ] = c[CACHE_READ].saturating_add(t.cache_read);
        c[CACHE_WRITE] = c[CACHE_WRITE].saturating_add(t.cache_write);
        c[CACHE_WRITE_1H] = c[CACHE_WRITE_1H].saturating_add(t.cache_write_1h);
        if let Some(sid) = t.session_id {
            let s = self.sessions.entry((p, sid)).or_insert((0, 0, t.ts, t.ts));
            s.0 += 1;
            s.1 = s.1.saturating_add(t.output);
            s.2 = s.2.min(t.ts);
            s.3 = s.3.max(t.ts);
        }
    }

    /// Adds turns from a later stretch of time. Days do not overlap; sessions may.
    fn merge(&mut self, other: &Agg) {
        for (day, models) in &other.days {
            let mine = self.days.entry(*day).or_default();
            for &(p, m, c) in models {
                match mine.iter_mut().find(|x| x.0 == p && x.1 == m) {
                    Some(x) => {
                        for k in 0..6 {
                            x.2[k] = x.2[k].saturating_add(c[k]);
                        }
                    }
                    None => mine.push((p, m, c)),
                }
            }
        }
        for (k, s) in &other.sessions {
            let e = self.sessions.entry(*k).or_insert((0, 0, s.2, s.3));
            e.0 += s.0;
            e.1 = e.1.saturating_add(s.1);
            e.2 = e.2.min(s.2);
            e.3 = e.3.max(s.3);
        }
        for (day, list) in &other.charged {
            let mine = self.charged.entry(*day).or_default();
            for x in list {
                add_charged(mine, *x);
            }
        }
    }
}

fn is_api(p: u8) -> bool {
    PROVIDERS.get(p as usize) == Some(&"api")
}

/// Reads the turns of every folder in `roots` from `from` to `to` (microseconds) into `agg`.
fn scan<C: Calendar + ?Sized>(
    ledger: &Ledger,
    roots: &[(i64, u8)],
    from: i64,
    to: i64,
    days: &mut Days<C>,
    agg: &mut Agg,
) -> Result<()> {
    for &(root, p) in roots {
        let api = is_api(p);
        ledger.each_turn(root, from, to, api, |t| {
            if let Some(day) = days.day_of(t.ts) {
                agg.add(p, day, t);
                if api {
                    agg.add_charged(root, day, t);
                }
            }
        })?;
    }
    Ok(())
}

/// The check on one log folder's turns before `before`: `Ledger::turns_check`, and for an `api`
/// folder `Ledger::cost_check` as well.
fn root_check(ledger: &Ledger, id: i64, provider: &str, before: i64) -> Result<Vec<i64>> {
    let mut check = ledger.turns_check(id, before)?.to_vec();
    if provider == "api" {
        check.extend(ledger.cost_check(id, before)?);
    }
    Ok(check)
}

/* ------------------------------------------------------------------ cache */

/// The ledger's turns before `settled_before`, summed, with what they were summed from.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
struct LedgerCache {
    version: u32,
    /// The ledger's creation time and schema version
    ledger: (String, i64),
    /// Turns before this instant (microseconds; the start of a local day) are summed here
    settled_before: i64,
    /// Every local day the summed turns span, and the day that starts at `settled_before`, with
    /// the instant each starts: a change of time zone moves at least one of them
    day_starts: Vec<(i32, i64)>,
    /// Each log folder: id, provider, and `root_check` before `settled_before`
    roots: Vec<(i64, String, Vec<i64>)>,
    days: Vec<(i32, Vec<ModelSums>)>,
    sessions: Vec<(u8, i64, Sess)>,
    #[serde(default)]
    charged: Vec<(i32, Vec<Charged>)>,
}

impl LedgerCache {
    fn agg(&self) -> Agg {
        Agg {
            days: self.days.iter().cloned().collect(),
            sessions: self.sessions.iter().map(|&(p, id, s)| ((p, id), s)).collect(),
            charged: self.charged.iter().cloned().collect(),
        }
    }
}

fn read_json<T: for<'de> Deserialize<'de>>(path: &Path) -> Option<T> {
    serde_json::from_slice(&fs::read(path).ok()?).ok()
}

/// Written whole under a temporary name and moved into place, so a reader sees the old file or
/// the new one, never a mix.
fn write_json<T: Serialize>(path: &Path, value: &T) {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = path.with_extension(format!("json.{}-{seq}.tmp", std::process::id()));
    let Ok(bytes) = serde_json::to_vec(value) else {
        return;
    };
    if fs::write(&tmp, bytes).and_then(|_| fs::rename(&tmp, path)).is_err() {
        let _ = fs::remove_file(&tmp);
    }
}

/// The log folders records count: id and provider index.
fn known_roots(roots: &[(i64, String)]) -> Vec<(i64, u8)> {
    roots
        .iter()
        .filter_map(|(id, p)| provider_index(p).map(|i| (*id, i)))
        .collect()
}

/// Whether the cache still describes the ledger exactly: the same ledger, the same day
/// boundaries for every summed day, and for every log folder the same check before its end.
fn cache_holds<C: Calendar + ?Sized>(
    c: &LedgerCache,
    ledger: &Ledger,
    identity: &(String, i64),
    roots: &[(i64, String)],
    days: &mut Days<C>,
    today: i32,
) -> Result<bool> {
    if c.version != CACHE_VERSION || c.ledger != *identity {
        return Ok(false);
    }
    let Some(&(end_day, end_start)) = c.day_starts.last() else {
        return Ok(false);
    };
    // A clock turned back puts the summed part in the future: sum again.
    if end_start != c.settled_before || end_day > today {
        return Ok(false);
    }
    if c.day_starts.iter().any(|&(d, s)| days.start(d) != s) {
        return Ok(false);
    }
    let known: Vec<&(i64, String)> = roots.iter().filter(|r| provider_index(&r.1).is_some()).collect();
    for (id, provider) in &known {
        let check = root_check(ledger, *id, provider, c.settled_before)?;
        let ok = match c.roots.iter().find(|r| r.0 == *id) {
            Some(r) => r.1 == *provider && r.2 == check,
            None => check[0] == 0,
        };
        if !ok {
            return Ok(false);
        }
    }
    // A folder summed before must still be there.
    Ok(c.roots.iter().all(|r| known.iter().any(|k| k.0 == r.0)))
}

/// Sums the turns from the cache's end to the start of local day `end_day` into it, and takes
/// the check again at the new end. From an empty cache this sums the whole ledger.
fn settle<C: Calendar + ?Sized>(
    ledger: &Ledger,
    cache: LedgerCache,
    roots: &[(i64, String)],
    days: &mut Days<C>,
    end_day: i32,
) -> Result<LedgerCache> {
    let settled_before = days.start(end_day);
    let mut agg = cache.agg();
    let mut more = Agg::default();
    scan(ledger, &known_roots(roots), cache.settled_before, settled_before, days, &mut more)?;
    agg.merge(&more);
    let mut checks = Vec::new();
    for (id, p) in roots.iter().filter(|r| provider_index(&r.1).is_some()) {
        checks.push((*id, p.clone(), root_check(ledger, *id, p, settled_before)?));
    }
    let first = cache
        .day_starts
        .first()
        .map(|d| d.0)
        .or_else(|| agg.days.keys().next().copied())
        .unwrap_or(end_day)
        .min(end_day);
    Ok(LedgerCache {
        version: CACHE_VERSION,
        ledger: cache.ledger,
        settled_before,
        day_starts: (first..=end_day).map(|d| (d, days.start(d))).collect(),
        roots: checks,
        days: agg.days.into_iter().collect(),
        sessions: agg.sessions.into_iter().map(|((p, id), s)| (p, id, s)).collect(),
        charged: agg.charged.into_iter().collect(),
    })
}

/// How the cache was used for a reading.
#[derive(Debug, Clone, Copy, PartialEq)]
enum CacheUse {
    /// It held, and already reached two days back
    Used,
    /// It held, and the days since its end that are now settled were added to it
    Extended,
    /// It was missing or no longer held: the whole ledger was summed again
    Rebuilt,
}

/// Everything the ledger holds up to `now`, summed by day and by session, through the cache at
/// `cache_path`.
fn ledger_sums<C: Calendar + ?Sized>(
    ledger: &Ledger,
    days: &mut Days<C>,
    now_us: i64,
    today: i32,
    cache_path: &Path,
) -> Result<(Agg, HashMap<i64, String>, CacheUse)> {
    // One read transaction: the check, the summed part and the newer turns all see the same ledger.
    ledger.snapshot(|l| {
        let identity = l.identity()?;
        let roots = l.root_providers()?;
        let end_day = today - SETTLE_DAYS;
        let (cache, how) = match read_json::<LedgerCache>(cache_path) {
            Some(c) if cache_holds(&c, l, &identity, &roots, days, today)? => {
                if c.day_starts.last().is_some_and(|d| d.0 < end_day) {
                    (settle(l, c, &roots, days, end_day)?, CacheUse::Extended)
                } else {
                    (c, CacheUse::Used)
                }
            }
            _ => {
                let empty = LedgerCache {
                    version: CACHE_VERSION,
                    ledger: identity.clone(),
                    settled_before: i64::MIN,
                    day_starts: Vec::new(),
                    roots: Vec::new(),
                    days: Vec::new(),
                    sessions: Vec::new(),
                    charged: Vec::new(),
                };
                (settle(l, empty, &roots, days, end_day)?, CacheUse::Rebuilt)
            }
        };
        let mut agg = cache.agg();
        let mut fresh = Agg::default();
        // Turns stamped later than now (a clock set wrong) wait until their time comes.
        scan(l, &known_roots(&roots), cache.settled_before, now_us.saturating_add(1), days, &mut fresh)?;
        agg.merge(&fresh);
        if how != CacheUse::Used {
            write_json(cache_path, &cache);
        }
        Ok((agg, l.model_names_by_id()?, how))
    })
}

/* ------------------------------------------------------ subscription prices */

/// The monthly subscription price over time, from the readings in history.jsonl: stretches in
/// which it is known. Kept in `records_prices.json` and brought up to date from where it stopped.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
struct PriceLog {
    version: u32,
    /// Bytes of history.jsonl already read, and its first bytes then (to notice a rewrite)
    offset: u64,
    head: Option<String>,
    /// The last reading with a known price: when (milliseconds) and the price in cents
    last: Option<(i64, i64)>,
    /// Stretches with a known price: from, to (milliseconds), cents a month
    runs: Vec<(i64, i64, i64)>,
    /// Whether the latest reading that recorded the price had it known; None while no reading
    /// read has recorded it (for saying why `return_month` is absent)
    #[serde(default)]
    latest_known: Option<bool>,
    /// The first reading with a known price (milliseconds)
    #[serde(default)]
    first_known: Option<i64>,
}

impl PriceLog {
    /// One reading that recorded the price: `usd` is None when a plan had none. A reading with no
    /// known price is passed over; a known one holds until the next known one, if that comes
    /// within `PRICE_HOLDS_MS`. Readings taken before drawdown recorded the price are not added.
    fn add(&mut self, at_ms: i64, usd: Option<f64>) {
        self.latest_known = Some(usd.is_some_and(|u| u.is_finite() && u >= 0.0));
        let Some(cents) = usd.filter(|u| u.is_finite() && *u >= 0.0).map(|u| (u * 100.0).round() as i64) else {
            return;
        };
        if self.first_known.is_none_or(|f| at_ms < f) {
            self.first_known = Some(at_ms);
        }
        if let Some((t, c)) = self.last {
            if at_ms <= t {
                return;
            }
            if at_ms - t <= PRICE_HOLDS_MS {
                match self.runs.last_mut() {
                    Some(r) if r.1 == t && r.2 == c => r.1 = at_ms,
                    _ => self.runs.push((t, at_ms, c)),
                }
            }
        }
        self.last = Some((at_ms, cents));
    }

    /// The month's subscription dollars in cents, when the price is known for every moment of
    /// `[from, to)` (milliseconds): the average of the price over that time.
    fn month_cents(&self, from: i64, to: i64) -> Option<i64> {
        if to <= from {
            return None;
        }
        let mut covered: i64 = 0;
        let mut weighted: i128 = 0;
        for &(a, b, c) in &self.runs {
            let (lo, hi) = (a.max(from), b.min(to));
            if hi > lo {
                covered += hi - lo;
                weighted += i128::from(hi - lo) * i128::from(c);
            }
        }
        (covered == to - from).then(|| (weighted as f64 / (to - from) as f64).round() as i64)
    }
}

fn file_head(f: &mut File) -> Option<String> {
    let mut buf = [0u8; 64];
    f.seek(SeekFrom::Start(0)).ok()?;
    let n = f.read(&mut buf).ok()?;
    Some(String::from_utf8_lossy(&buf[..n]).into_owned())
}

/// Reads the readings added to history.jsonl since the last call. Only whole lines are taken.
fn update_prices(log: &mut PriceLog, history: &Path) -> bool {
    let Ok(mut f) = File::open(history) else {
        return false;
    };
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    let head = file_head(&mut f);
    if log.version != PRICES_VERSION || len < log.offset || (log.offset > 0 && head != log.head) {
        *log = PriceLog { version: PRICES_VERSION, ..PriceLog::default() };
    }
    if len == log.offset && log.head.is_some() {
        return false;
    }
    log.head = head;
    if f.seek(SeekFrom::Start(log.offset)).is_err() {
        return false;
    }
    let mut buf = Vec::new();
    if f.take(len.saturating_sub(log.offset)).read_to_end(&mut buf).is_err() {
        return false;
    }
    let Some(end) = buf.iter().rposition(|&c| c == b'\n') else {
        return true;
    };
    log.offset += (end + 1) as u64;
    for line in buf[..end].split(|&c| c == b'\n') {
        // Two writers racing can leave two readings on one line.
        for p in serde_json::Deserializer::from_slice(line).into_iter::<HistoryPoint>() {
            let Ok(p) = p else {
                break;
            };
            // A reading without the field predates it: it says nothing about the price.
            if let (Some(at), Some(usd)) = (crate::insight::parse_ms(&p.ts), p.subscription_usd) {
                log.add(at, usd);
            }
        }
    }
    true
}

/// The monthly price of the Claude, Codex and Antigravity subscriptions in a reading, when every
/// one has a known price: free plans count as $0, pay-as-you-go ones are not subscriptions, and a
/// monthly or annual plan with no price set or detected makes the figure unknown.
pub fn subscription_usd(report: &DrawdownReport) -> Option<f64> {
    let mut total = 0.0;
    for s in crate::insight::real_accounts(report, None) {
        if subscription_mask() & bit(s.account.provider.as_str()) == 0
            || s.account.id == crate::providers::claude::UNASSIGNED_ACCOUNT_ID
        {
            continue;
        }
        match s.account.billing_cycle {
            BillingCycle::Free | BillingCycle::PayAsYouGo => {}
            BillingCycle::Monthly | BillingCycle::Annual => {
                let c = s.effective_monthly_cost_usd;
                if !(c.is_finite() && c > 0.0) {
                    return None;
                }
                total += c;
            }
        }
    }
    Some(total)
}

/* ------------------------------------------------------------ the records */

/// Day figures from the first day with a turn to today, by day.
struct Series {
    first: i32,
    today: i32,
    paid_output: Vec<u64>,
    paid_turns: Vec<u64>,
    paid_mask: Vec<u8>,
    local_output: Vec<u64>,
    local_turns: Vec<u64>,
    /// Value of the paid turns with a known value, in cents, and how many such turns
    value_cents: Vec<i64>,
    value_turns: Vec<u64>,
    value_mask: Vec<u8>,
    /// Subscription turns only (for `return_month`): value in dollars, whether every one had a
    /// known value, and how many there were
    subs_usd: Vec<f64>,
    subs_known: Vec<bool>,
    subs_turns: Vec<u64>,
    subs_mask: Vec<u8>,
}

/// Each `api` log folder's account price (`price_per_mtok` or `price_like`), by folder id: for the
/// turns whose log recorded no cost.
type FolderPrices = HashMap<i64, crate::pricing::ModelPrice>;

impl Series {
    fn new(agg: &Agg, models: &HashMap<i64, String>, folder_prices: &FolderPrices, today: i32) -> Option<Series> {
        let first = *agg.days.keys().next()?;
        let first = first.min(today);
        let n = (today - first + 1) as usize;
        let mut s = Series {
            first,
            today,
            paid_output: vec![0; n],
            paid_turns: vec![0; n],
            paid_mask: vec![0; n],
            local_output: vec![0; n],
            local_turns: vec![0; n],
            value_cents: vec![0; n],
            value_turns: vec![0; n],
            value_mask: vec![0; n],
            subs_usd: vec![0.0; n],
            subs_known: vec![true; n],
            subs_turns: vec![0; n],
            subs_mask: vec![0; n],
        };
        let (paid, local, subs) = (paid_mask(), local_mask(), subscription_mask());
        for (&day, list) in &agg.days {
            if day < first || day > today {
                continue;
            }
            let i = (day - first) as usize;
            let mut usd = 0.0;
            for &(p, model, c) in list {
                let b = 1u8 << p;
                if b & paid != 0 {
                    s.paid_output[i] += c[OUT];
                    s.paid_turns[i] += c[TURNS];
                    s.paid_mask[i] |= b;
                    let name = models.get(&model).map(String::as_str).unwrap_or("");
                    // `api` turns are valued at what they were charged, below.
                    let v = if is_api(p) { None } else { value_usd(PROVIDERS[p as usize], name, &c) };
                    if let Some(v) = v {
                        usd += v;
                        s.value_turns[i] += c[TURNS];
                        s.value_mask[i] |= b;
                    }
                    if b & subs != 0 {
                        s.subs_turns[i] += c[TURNS];
                        s.subs_mask[i] |= b;
                        match v {
                            Some(v) => s.subs_usd[i] += v,
                            None => s.subs_known[i] = false,
                        }
                    }
                }
                if b & local != 0 {
                    s.local_output[i] += c[OUT];
                    s.local_turns[i] += c[TURNS];
                }
            }
            for c in agg.charged.get(&day).into_iter().flatten() {
                let name = models.get(&c.1).map(String::as_str).unwrap_or("");
                let (v, turns) = charged_usd(name, c, folder_prices.get(&c.0).copied());
                if turns > 0 {
                    usd += v;
                    s.value_turns[i] += turns;
                    s.value_mask[i] |= bit("api");
                }
            }
            s.value_cents[i] = (usd * 100.0).round() as i64;
        }
        Some(s)
    }

    fn len(&self) -> usize {
        self.paid_output.len()
    }

    fn day(&self, i: usize) -> i32 {
        self.first + i as i32
    }
}

/// The index of the largest value; of equal ones the earliest. None when every value is zero.
fn best<T: PartialOrd + Copy + Default>(values: &[T]) -> Option<usize> {
    let mut best: Option<usize> = None;
    for (i, v) in values.iter().enumerate() {
        if *v > T::default() && best.is_none_or(|b| *v > values[b]) {
            best = Some(i);
        }
    }
    best
}

/// Where day `t` ranks: 1 plus the days with a larger value plus the earlier days with the same
/// value (an equal record set earlier stands ahead of it). None when day `t` has nothing.
fn rank<T: PartialOrd + Copy + Default>(values: &[T], t: usize) -> Option<u64> {
    let v = *values.get(t)?;
    if !(v > T::default()) {
        return None;
    }
    let ahead = values
        .iter()
        .enumerate()
        .filter(|(j, x)| **x > v || (*j < t && **x == v))
        .count();
    Some(ahead as u64 + 1)
}

fn entry(ev: &Event, value: RecordValue, start: i32, end: i32, mask: u8, turns: u64) -> RecordEntry {
    RecordEntry {
        event: ev.id.to_string(),
        title: ev.title.to_string(),
        unit: ev.unit.to_string(),
        value,
        start: ymd(start),
        end: ymd(end),
        class: None,
        providers: providers_of(mask),
        turns,
        today: None,
        best_30d: None,
        current: None,
    }
}

fn ev(id: &str) -> &'static Event {
    event(id).expect("a known event")
}

fn cents(c: i64) -> RecordValue {
    RecordValue::Amount(c as f64 / 100.0)
}

/// A day event: the best day, today's figure and the best of the last 30 days.
fn day_event<T: PartialOrd + Copy + Default>(
    s: &Series,
    id: &str,
    values: &[T],
    turns: &[u64],
    masks: &[u8],
    as_value: impl Fn(T) -> RecordValue,
) -> Option<RecordEntry> {
    let b = best(values)?;
    let mut e = entry(ev(id), as_value(values[b]), s.day(b), s.day(b), masks[b], turns[b]);
    let t = s.len() - 1;
    e.today = Some(TodayFigure {
        value: as_value(values[t]),
        turns: turns[t],
        rank: rank(values, t),
    });
    let from = s.len().saturating_sub(30);
    e.best_30d = best(&values[from..]).map(|i| {
        let i = from + i;
        PeriodFigure { value: as_value(values[i]), start: ymd(s.day(i)), end: ymd(s.day(i)), turns: turns[i] }
    });
    Some(e)
}

/// The best seven days in a row, ending on or before today; of equal ones, the one that ended first.
fn output_week(s: &Series) -> Option<RecordEntry> {
    let n = s.len();
    let mut sums = vec![0u64; n];
    let mut run = 0u64;
    for i in 0..n {
        run += s.paid_output[i];
        if i >= 7 {
            run -= s.paid_output[i - 7];
        }
        sums[i] = run;
    }
    let e = best(&sums)?;
    let from = e.saturating_sub(6);
    let mask = s.paid_mask[from..=e].iter().fold(0, |a, m| a | m);
    let turns = s.paid_turns[from..=e].iter().sum();
    Some(entry(ev("output_week"), RecordValue::Count(sums[e]), s.day(e) - 6, s.day(e), mask, turns))
}

/// Calendar months from the first day's month to today's: (first day, the day after the last).
fn months(first: i32, today: i32) -> Vec<(i32, i32)> {
    let mut out = Vec::new();
    let f = date_of_number(first);
    let mut m = NaiveDate::from_ymd_opt(f.year(), f.month(), 1).unwrap_or(f);
    while day_number(m) <= today {
        let next = if m.month() == 12 {
            NaiveDate::from_ymd_opt(m.year() + 1, 1, 1)
        } else {
            NaiveDate::from_ymd_opt(m.year(), m.month() + 1, 1)
        };
        let Some(next) = next else {
            break;
        };
        out.push((day_number(m), day_number(next)));
        m = next;
    }
    out
}

/// The best calendar month. The month in progress can hold it; its end is then today.
fn output_month(s: &Series) -> Option<RecordEntry> {
    let ms = months(s.first, s.today);
    let figures: Vec<(u64, u64, u8)> = ms
        .iter()
        .map(|&(a, b)| {
            let lo = (a.max(s.first) - s.first) as usize;
            let hi = (b.min(s.today + 1) - s.first) as usize;
            (
                s.paid_output[lo..hi].iter().sum(),
                s.paid_turns[lo..hi].iter().sum(),
                s.paid_mask[lo..hi].iter().fold(0, |x, m| x | m),
            )
        })
        .collect();
    let values: Vec<u64> = figures.iter().map(|f| f.0).collect();
    let i = best(&values)?;
    let (a, b) = ms[i];
    let (v, turns, mask) = figures[i];
    Some(entry(ev("output_month"), RecordValue::Count(v), a, (b - 1).min(s.today), mask, turns))
}

/// Runs of days with at least one paid turn: (first index, last index).
fn streaks(s: &Series) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let mut start: Option<usize> = None;
    for i in 0..s.len() {
        match (s.paid_turns[i] > 0, start) {
            (true, None) => start = Some(i),
            (false, Some(a)) => {
                out.push((a, i - 1));
                start = None;
            }
            _ => {}
        }
    }
    if let Some(a) = start {
        out.push((a, s.len() - 1));
    }
    out
}

fn streak_days(s: &Series) -> Option<RecordEntry> {
    let runs = streaks(s);
    let lengths: Vec<u64> = runs.iter().map(|(a, b)| (b - a + 1) as u64).collect();
    let i = best(&lengths)?;
    let figure = |(a, b): (usize, usize)| {
        (
            s.paid_mask[a..=b].iter().fold(0, |x, m| x | m),
            s.paid_turns[a..=b].iter().sum::<u64>(),
        )
    };
    let (mask, turns) = figure(runs[i]);
    let mut e = entry(ev("streak_days"), RecordValue::Count(lengths[i]), s.day(runs[i].0), s.day(runs[i].1), mask, turns);
    // Still running: it reaches today, or yesterday while today has no turn yet.
    let t = s.len() - 1;
    e.current = runs
        .iter()
        .find(|(_, b)| *b == t || (*b + 1 == t && s.paid_turns[t] == 0))
        .map(|&(a, b)| PeriodFigure {
            value: RecordValue::Count((b - a + 1) as u64),
            start: ymd(s.day(a)),
            end: ymd(s.day(b)),
            turns: figure((a, b)).1,
        });
    Some(e)
}

/// The biggest session by `key`; of equal ones the one whose last turn came first.
fn session_event<C: Calendar + ?Sized>(
    agg: &Agg,
    days: &mut Days<C>,
    id: &str,
    key: impl Fn(&Sess) -> u64,
) -> Option<RecordEntry> {
    let paid = paid_mask();
    let (&(p, _), s) = agg
        .sessions
        .iter()
        .filter(|((p, _), s)| (1u8 << p) & paid != 0 && key(s) > 0)
        .min_by(|a, b| {
            key(b.1)
                .cmp(&key(a.1))
                .then(a.1 .3.cmp(&b.1 .3))
                .then(a.1 .2.cmp(&b.1 .2))
                .then(a.0.cmp(b.0))
        })?;
    let (start, end) = (days.day_of(s.2)?, days.day_of(s.3)?);
    Some(entry(ev(id), RecordValue::Count(key(s)), start, end, 1 << p, s.0))
}

fn class_of(cents: i64) -> &'static str {
    match cents {
        c if c <= 2_000 => CLASSES[0],
        c if c <= 10_000 => CLASSES[1],
        c if c <= 20_000 => CLASSES[2],
        _ => CLASSES[3],
    }
}

/// The best month in each class of subscription spend, from the finished months whose value and
/// subscription price are both known.
fn return_month<C: Calendar + ?Sized>(s: &Series, prices: &PriceLog, days: &mut Days<C>) -> Vec<RecordEntry> {
    let mut best_by_class: BTreeMap<usize, (i64, RecordEntry)> = BTreeMap::new();
    for (a, b) in months(s.first, s.today) {
        if b > s.today {
            continue; // still running
        }
        let lo = (a.max(s.first) - s.first) as usize;
        let hi = (b - s.first) as usize;
        if !s.subs_known[lo..hi].iter().all(|k| *k) {
            continue;
        }
        let value: f64 = s.subs_usd[lo..hi].iter().sum();
        let value_cents = (value * 100.0).round() as i64;
        if value_cents <= 0 {
            continue;
        }
        let Some(spend) = prices.month_cents(days.start(a) / 1000, days.start(b) / 1000) else {
            continue;
        };
        if spend <= 0 {
            continue;
        }
        let ratio = ((value_cents as f64 / spend as f64) * 100.0).round() as i64;
        let class = class_of(spend);
        let ci = CLASSES.iter().position(|c| *c == class).unwrap_or(0);
        let mask = s.subs_mask[lo..hi].iter().fold(0, |x, m| x | m);
        let turns = s.subs_turns[lo..hi].iter().sum();
        let mut e = entry(ev("return_month"), cents(ratio), a, b - 1, mask, turns);
        e.class = Some(class.to_string());
        // Months come oldest first, so an equal ratio later never replaces the earlier one.
        if best_by_class.get(&ci).is_none_or(|(r, _)| ratio > *r) {
            best_by_class.insert(ci, (ratio, e));
        }
    }
    best_by_class.into_values().map(|(_, e)| e).collect()
}

/// What `quota_used` needs besides the window record.
pub struct QuotaInputs<'a> {
    pub windows: &'a [WindowRecord],
    /// Provider of each account id
    pub providers: &'a HashMap<String, Provider>,
    /// Turns an account logged in a stretch of time (microseconds)
    pub turns: &'a dyn Fn(&str, i64, i64) -> u64,
}

/// A window of an account's main weekly limit: the one that covers all models, 6 to 8 days long.
fn main_weekly(w: &WindowRecord) -> bool {
    w.all_models
        && w.window
            .as_deref()
            .and_then(crate::insight::win_ms)
            .is_some_and(|l| (6 * 86_400_000..=8 * 86_400_000).contains(&l))
}

/// Each account's main weekly windows, oldest first, for accounts of a counted provider with
/// exactly one such limit (an account with two cannot be pinned to one).
fn weekly_windows<'a>(q: &QuotaInputs<'a>) -> BTreeMap<&'a str, Vec<&'a WindowRecord>> {
    let mut by_account: BTreeMap<&str, Vec<&WindowRecord>> = BTreeMap::new();
    for w in q.windows.iter().filter(|w| main_weekly(w)) {
        by_account.entry(w.account_id.as_str()).or_default().push(w);
    }
    by_account.retain(|account, ws| {
        let provider = q.providers.get(*account).map(|p| p.as_str()).unwrap_or("");
        paid_mask() & bit(provider) != 0 && ws.iter().all(|w| w.bucket_id == ws[0].bucket_id)
    });
    for ws in by_account.values_mut() {
        ws.sort_by_key(|w| crate::insight::parse_ms(&w.reset_at).unwrap_or(0));
    }
    by_account
}

/// Four windows in a row: the average share used at reset in tenths of a percent, and the first
/// window's start and the last one's reset (milliseconds). None unless every window's share and
/// start are known and the four lie within 29 days, so no window is missing between them.
fn quota_run(run: &[&WindowRecord]) -> Option<(i64, i64, i64)> {
    let used: Option<Vec<f64>> = run.iter().map(|w| w.unused_pct.map(|u| (100.0 - u).clamp(0.0, 100.0))).collect();
    let start = crate::insight::parse_ms(run.first()?.start_at.as_deref()?)?;
    if run.iter().any(|w| w.start_at.as_deref().and_then(crate::insight::parse_ms).is_none()) {
        return None;
    }
    let end = crate::insight::parse_ms(&run.last()?.reset_at)?;
    let used = used?;
    (end - start <= QUOTA_SPAN_MS).then(|| ((used.iter().sum::<f64>() / used.len() as f64 * 10.0).round() as i64, start, end))
}

/// The highest average share used at reset over four weekly windows in a row of one account's
/// main weekly limit; `current` is the account's last four closed windows, when they qualify.
fn quota_used<C: Calendar + ?Sized>(q: &QuotaInputs, days: &mut Days<C>) -> Option<RecordEntry> {
    // (average in tenths, start ms, end ms, account)
    let mut best_run: Option<(i64, i64, i64, &str)> = None;
    let mut latest: Option<(i64, i64, i64, &str)> = None;
    for (account, ws) in weekly_windows(q) {
        for run in ws.windows(4) {
            let Some((avg, start, end)) = quota_run(run) else {
                continue;
            };
            if avg > 0 && best_run.is_none_or(|(b, _, e, _)| avg > b || (avg == b && end < e)) {
                best_run = Some((avg, start, end, account));
            }
        }
        if let Some(last4) = ws.len().checked_sub(4).map(|i| &ws[i..]) {
            if let Some((avg, start, end)) = quota_run(last4) {
                if avg > 0 && latest.is_none_or(|(_, _, e, _)| end > e) {
                    latest = Some((avg, start, end, account));
                }
            }
        }
    }
    let figure = |(avg, start, end, account): (i64, i64, i64, &str), days: &mut Days<C>| {
        let (from_us, to_us) = (start.saturating_mul(1000), end.saturating_mul(1000));
        Some((
            RecordValue::Amount(avg as f64 / 10.0),
            days.day_of(from_us)?,
            days.day_of(to_us - 1)?,
            bit(q.providers.get(account)?.as_str()),
            (q.turns)(account, from_us, to_us),
        ))
    };
    let (value, first, last, mask, turns) = figure(best_run?, days)?;
    let mut e = entry(ev("quota_used"), value, first, last, mask, turns);
    e.current = latest.and_then(|l| figure(l, days)).map(|(value, a, b, _, turns)| PeriodFigure {
        value,
        start: ymd(a),
        end: ymd(b),
        turns,
    });
    Some(e)
}

/// Every event from the summed ledger, the price log and the window record.
fn records_from<C: Calendar + ?Sized>(
    agg: &Agg,
    models: &HashMap<i64, String>,
    folder_prices: &FolderPrices,
    prices: &PriceLog,
    quota: &QuotaInputs,
    days: &mut Days<C>,
    now: DateTime<Utc>,
) -> Records {
    let today = days.day_of(now.timestamp_micros()).unwrap_or_else(|| day_number(now.date_naive()));
    let series = Series::new(agg, models, folder_prices, today);
    let mut entries: Vec<RecordEntry> = Vec::new();
    if let Some(s) = &series {
        entries.extend(day_event(s, "output_day", &s.paid_output, &s.paid_turns, &s.paid_mask, RecordValue::Count));
        entries.extend(output_week(s));
        entries.extend(output_month(s));
        entries.extend(day_event(s, "value_day", &s.value_cents, &s.value_turns, &s.value_mask, cents));
        entries.extend(session_event(agg, days, "session_output", |x| x.1));
        entries.extend(session_event(agg, days, "session_turns", |x| x.0));
        entries.extend(streak_days(s));
        entries.extend(return_month(s, prices, days));
    }
    entries.extend(quota_used(quota, days));
    if let Some(s) = &series {
        let local = vec![local_mask(); s.len()];
        entries.extend(day_event(s, "local_output_day", &s.local_output, &s.local_turns, &local, RecordValue::Count));
    }
    let order = |id: &str| EVENTS.iter().position(|e| e.id == id).unwrap_or(EVENTS.len());
    entries.sort_by_key(|e| (order(&e.event), e.class.as_deref().and_then(|c| CLASSES.iter().position(|x| *x == c))));
    let absent = EVENTS
        .iter()
        .filter(|e| !entries.iter().any(|x| x.event == e.id))
        .map(|e| Absent {
            event: e.id.to_string(),
            reason: match e.id {
                "return_month" if series.as_ref().is_some_and(|s| s.subs_turns.iter().any(|t| *t > 0)) => {
                    return_month_absent(prices, days, today)
                }
                _ => why_absent(e.id, series.as_ref(), quota),
            },
        })
        .collect();
    Records {
        version: VERSION,
        as_of: now.to_rfc3339_opts(SecondsFormat::Secs, true),
        today: ymd(today),
        first_day: agg.days.keys().next().map(|d| ymd(*d)),
        entries,
        absent,
    }
}

/// The first day of the month after the one day `d` falls in.
fn next_month(d: i32) -> i32 {
    let m = date_of_number(d);
    let next = if m.month() == 12 {
        NaiveDate::from_ymd_opt(m.year() + 1, 1, 1)
    } else {
        NaiveDate::from_ymd_opt(m.year(), m.month() + 1, 1)
    };
    next.map_or(d + 31, day_number)
}

fn month_start(d: i32) -> i32 {
    let m = date_of_number(d);
    NaiveDate::from_ymd_opt(m.year(), m.month(), 1).map_or(d, day_number)
}

const NEEDS: &str = "It needs a finished calendar month with every subscription's price known throughout.";

/// Why `return_month` has no record: which of its needs the data does not meet yet, and from when
/// it can.
fn return_month_absent<C: Calendar + ?Sized>(prices: &PriceLog, days: &mut Days<C>, today: i32) -> String {
    let month_name = |d: i32| date_of_number(d).format("%B %Y").to_string();
    match (prices.latest_known, prices.first_known) {
        (Some(false), _) => "drawdown does not know every subscription's price: at the latest reading a monthly or annual plan had no price set or detected. Give it one in the dashboard's account settings or as monthly_cost_usd in config.json (or mark a free plan as free), and the record can begin with the next full month.".into(),
        (Some(true), Some(first)) => {
            let Some(first_day) = days.day_of(first.saturating_mul(1000)) else {
                return NEEDS.into();
            };
            // The first month that starts at or after the first reading with a known price.
            let this = month_start(first_day);
            let start = if days.start(this) >= first.saturating_mul(1000) { this } else { next_month(this) };
            let since = date_of_number(first_day).format("%-d %B %Y");
            if next_month(start) > today {
                return format!(
                    "{NEEDS} Readings have recorded the price since {since}, so the first month that can count is {}, once it ends, if drawdown takes a reading at least every 7 days until then.",
                    month_name(start)
                );
            }
            // Months have ended since: say why the latest of them did not count.
            let mut last = start;
            while next_month(next_month(last)) <= today {
                last = next_month(last);
            }
            let end = next_month(last);
            let why = match prices.month_cents(days.start(last) / 1000, days.start(end) / 1000) {
                None => "the subscription price was not known for all of it (more than 7 days passed between two readings, or a reading had a plan with no price)",
                Some(0) => "the plans cost $0 that month, and a $0 plan has no return",
                Some(_) => "no subscription turn that month has a value at API rates",
            };
            format!("{NEEDS} {} did not count: {why}.", month_name(last))
        }
        // No reading read has recorded the price: they were all taken before drawdown did.
        _ => format!(
            "{NEEDS} No reading in history.jsonl records the subscriptions' price yet (readings record it from this version of drawdown on), so the first month that can count is {}, once it ends.",
            month_name(next_month(today))
        ),
    }
}

fn why_absent(id: &str, s: Option<&Series>, q: &QuotaInputs) -> String {
    let any_paid = s.is_some_and(|s| s.paid_turns.iter().any(|t| *t > 0));
    match id {
        "return_month" => "No subscription turns (Claude, Codex, Antigravity) in the ledger: the record sets their value at API rates against the plans' price.".into(),
        "quota_used" => {
            let n = weekly_windows(q).values().map(Vec::len).max().unwrap_or(0);
            format!(
                "It needs four weekly windows in a row on one account, each with the share left at its reset known; the most drawdown has recorded on one account so far is {n}."
            )
        }
        "local_output_day" => "No output from a local account (models on your own hardware) in the ledger.".into(),
        "value_day" if any_paid => "No turn in the ledger has a known dollar value.".into(),
        "session_output" | "session_turns" if any_paid => "No turn in the ledger belongs to a session.".into(),
        _ if any_paid => "No output tokens in the ledger from subscriptions or API services.".into(),
        _ => "No turns in the ledger from subscriptions or API services yet.".into(),
    }
}

/* -------------------------------------------------------------- entry points */

/// False when `DRAWDOWN_NO_RECORDS` is set: readings then leave records out.
fn enabled() -> bool {
    std::env::var_os("DRAWDOWN_NO_RECORDS").is_none()
}

fn cache_path() -> PathBuf {
    data_dir().join(CACHE_FILE)
}

fn prices_path() -> PathBuf {
    data_dir().join(PRICES_FILE)
}

/// Each `api` log folder's account price, from the `api` accounts' own prices by account id
/// (`ledger::account_prices`): a raw log source's `api` folder is `<source key>#<account id>`.
fn folder_prices(ledger: &Ledger, accounts: &HashMap<String, crate::pricing::ModelPrice>) -> FolderPrices {
    if accounts.is_empty() {
        return FolderPrices::new();
    }
    ledger
        .root_paths()
        .unwrap_or_default()
        .into_iter()
        .filter(|(_, p, _)| p == "api")
        .filter_map(|(id, _, path)| Some((id, *accounts.get(path.rsplit_once('#')?.1)?)))
        .collect()
}

/// Records as of `now`, from an open ledger and the files in the data folder. `account_prices`:
/// the `api` accounts' own prices, by account id.
fn compute(
    ledger: &Ledger,
    now: DateTime<Utc>,
    segments: &[Segment],
    providers: HashMap<String, Provider>,
    account_prices: &HashMap<String, crate::pricing::ModelPrice>,
) -> Result<Records> {
    let started = std::time::Instant::now();
    let cal = chrono::Local;
    let mut days = Days::new(&cal);
    let now_us = now.timestamp_micros();
    let today = days.day_of(now_us).unwrap_or_else(|| day_number(now.date_naive()));
    let (agg, models, how) = ledger_sums(ledger, &mut days, now_us, today, &cache_path())?;
    let folder_prices = folder_prices(ledger, account_prices);

    let mut prices: PriceLog = read_json(&prices_path()).unwrap_or_default();
    if update_prices(&mut prices, &crate::config::history_path()) {
        write_json(&prices_path(), &prices);
    }

    let windows = crate::windows::load_records();
    let mut providers = providers;
    for (id, meta) in crate::windows::load_state().accounts {
        providers.entry(id).or_insert(meta.provider);
    }
    let count = |account: &str, from: i64, to: i64| -> u64 {
        segments
            .iter()
            .filter(|s| s.account_id == account)
            .map(|s| {
                let lo = s.range.from.map_or(from, |f| f.max(from));
                let hi = s.range.to.map_or(to, |t| t.min(to));
                if lo < hi {
                    ledger.count_turns(s.provider, &s.root, lo, hi).unwrap_or(0)
                } else {
                    0
                }
            })
            .sum()
    };
    let quota = QuotaInputs { windows: &windows, providers: &providers, turns: &count };
    let out = records_from(&agg, &models, &folder_prices, &prices, &quota, &mut days, now);
    if std::env::var_os("DRAWDOWN_RECORDS_TIMING").is_some() {
        eprintln!(
            "records: {:.1} ms ({})",
            started.elapsed().as_secs_f64() * 1000.0,
            match how {
                CacheUse::Used => "from the cache",
                CacheUse::Extended => "from the cache, newly settled days added",
                CacheUse::Rebuilt => "summed the whole ledger",
            }
        );
    }
    Ok(out)
}

/// The report's records, from the reading's accounts. None when the ledger is off, cannot be read,
/// or `DRAWDOWN_NO_RECORDS` is set. Never fails or panics a reading.
pub fn for_report(snapshots: &[AccountSnapshot]) -> Option<Records> {
    if !enabled() || !ledger::enabled() {
        return None;
    }
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let ledger = Ledger::open().ok()?;
        let segments = ledger::segments_for_report(snapshots);
        let providers = snapshots.iter().map(|s| (s.account.id.clone(), s.account.provider)).collect();
        let prices = ledger::account_prices(snapshots.iter().map(|s| &s.account));
        compute(&ledger, ledger::reading_time(), &segments, providers, &prices).ok()
    }))
    .ok()
    .flatten()
}

/// Records for `drawdown records` and `drawdown share`: the configured log folders brought up to
/// date first, as `drawdown sessions` does, without asking any CLI.
pub fn from_config(config: Option<&Path>) -> Result<Records> {
    if !ledger::enabled() {
        anyhow::bail!("The usage ledger is turned off (DRAWDOWN_NO_LEDGER is set), and records come only from it.");
    }
    let (cfg, _, _) = crate::config::load_config(config)?;
    let segments = ledger::segments_from_config(&cfg.accounts);
    let mut ledger = Ledger::open()?;
    let mut done = std::collections::HashSet::new();
    for s in &segments {
        if done.insert((s.provider, s.root.clone())) {
            ledger.sync(s.provider, &s.root)?;
        }
    }
    ledger.compact_if_due()?;
    let providers = cfg.accounts.iter().map(|a| (a.id.clone(), a.provider)).collect();
    let prices = ledger::account_prices(&cfg.accounts);
    compute(&ledger, ledger::reading_time(), &segments, providers, &prices)
}

pub fn run_records(config: Option<&Path>, json: bool) -> Result<()> {
    let r = from_config(config)?;
    if json {
        println!("{}", serde_json::to_string_pretty(&r)?);
    } else {
        use std::io::IsTerminal;
        let color = std::io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none();
        print!("{}", render(&r, color));
    }
    Ok(())
}

/* -------------------------------------------------------------- rendering */

fn parse_day(s: &str) -> Option<NaiveDate> {
    NaiveDate::parse_from_str(s, "%Y-%m-%d").ok()
}

/// "Thu 13 Nov 2026", "7–13 Nov 2026", "28 Oct – 3 Nov 2026", "November 2026".
pub fn period_text(start: &str, end: &str) -> String {
    let (Some(a), Some(b)) = (parse_day(start), parse_day(end)) else {
        return format!("{start} to {end}");
    };
    if a == b {
        return a.format("%a %-d %b %Y").to_string();
    }
    let last_of_month = b.succ_opt().is_none_or(|n| n.month() != b.month());
    if a.day() == 1 && a.year() == b.year() && a.month() == b.month() && last_of_month {
        return a.format("%B %Y").to_string();
    }
    if a.year() == b.year() && a.month() == b.month() {
        format!("{}–{}", a.day(), b.format("%-d %b %Y"))
    } else if a.year() == b.year() {
        format!("{} – {}", a.format("%-d %b"), b.format("%-d %b %Y"))
    } else {
        format!("{} – {}", a.format("%-d %b %Y"), b.format("%-d %b %Y"))
    }
}

/// Dollars to the cent, with thousands separated: "$1,234.56".
pub fn dollars(v: f64) -> String {
    let c = (v * 100.0).round() as i64;
    format!("${}.{:02}", crate::insight::commas((c / 100).unsigned_abs()), (c % 100).abs())
}

pub fn value_text(unit: &str, v: RecordValue) -> String {
    match (unit, v) {
        ("usd", v) => dollars(v.as_f64()),
        ("ratio", v) => format!("{:.2}x the plan price", v.as_f64()),
        ("percent", v) => format!("{:.1}% used", v.as_f64()),
        (unit, RecordValue::Count(n)) => {
            let unit = match (unit, n) {
                ("days", 1) => "day",
                ("turns", 1) => "turn",
                ("tokens", 1) => "token",
                (u, _) => u,
            };
            format!("{} {unit}", crate::insight::commas(n))
        }
        (unit, RecordValue::Amount(x)) => format!("{x} {unit}"),
    }
}

fn ordinal(n: u64) -> String {
    let suffix = match (n % 10, n % 100) {
        (_, 11..=13) => "th",
        (1, _) => "st",
        (2, _) => "nd",
        (3, _) => "rd",
        _ => "th",
    };
    format!("{n}{suffix}")
}

fn provider_names(ids: &[String]) -> String {
    ids.iter()
        .map(|p| match Provider::from_str_loose(p) {
            Some(p) => crate::insight::provider_name(p).to_string(),
            None if p == "api" => "API".to_string(),
            None if p == "local" => "Local".to_string(),
            None => p.clone(),
        })
        .collect::<Vec<_>>()
        .join(", ")
}

pub fn render(r: &Records, color: bool) -> String {
    let c = |code: &'static str| if color { code } else { "" };
    let (bold, dim, reset) = (c("\x1b[1m"), c("\x1b[2m"), c("\x1b[0m"));
    let since = r
        .first_day
        .as_deref()
        .and_then(parse_day)
        .map(|d| format!(", from the ledger's first turn on {}", d.format("%-d %b %Y")))
        .unwrap_or_default();
    let mut out = format!("{bold}Personal records{reset}  {dim}local days{since}{reset}\n\n");
    for e in &r.entries {
        let title = match &e.class {
            Some(class) => format!("{} ({})", e.title, class_label(class)),
            None => e.title.clone(),
        };
        let period = if e.event == "output_month" || e.event == "return_month" {
            let t = period_text(&e.start, &e.end);
            if e.end == r.today && parse_day(&e.end).and_then(|d| d.succ_opt()).is_some_and(|n| n.day() != 1) {
                format!("{t}, so far")
            } else {
                t
            }
        } else {
            period_text(&e.start, &e.end)
        };
        // A count of turns beside a value that is already turns would say the same thing twice.
        let turns = if e.unit == "turns" {
            String::new()
        } else {
            format!(" · {} {}", crate::insight::commas(e.turns), if e.turns == 1 { "turn" } else { "turns" })
        };
        out.push_str(&format!(
            "  {:<44}{:>26}   {:<26} {dim}{}{turns}{reset}\n",
            title,
            value_text(&e.unit, e.value),
            period,
            provider_names(&e.providers),
        ));
    }
    for a in &r.absent {
        let title = event(&a.event).map(|e| e.title).unwrap_or(a.event.as_str());
        out.push_str(&format!("  {:<44}{:>26}\n    {dim}{}{reset}\n", title, "none yet", a.reason));
    }
    let mut today: Vec<String> = Vec::new();
    for e in &r.entries {
        let Some(t) = &e.today else {
            continue;
        };
        if t.turns == 0 {
            continue;
        }
        let what = match e.event.as_str() {
            "output_day" => "output",
            "value_day" => "at API rates",
            "local_output_day" => "on your own hardware",
            _ => continue,
        };
        let place = match t.rank {
            Some(1) => ", your biggest day".to_string(),
            Some(n) => format!(", your {} biggest day", ordinal(n)),
            None => String::new(),
        };
        today.push(format!("{} {what}{place}", value_text(&e.unit, t.value)));
    }
    if let Some(cur) = r.entries.iter().find(|e| e.event == "streak_days").and_then(|e| e.current.as_ref()) {
        today.push(format!("a streak of {}", value_text("days", cur.value)));
    }
    if !today.is_empty() {
        out.push_str(&format!("\n{bold}Today so far{reset}  {}\n", today.join("; ")));
    }
    out.push_str(&format!(
        "\n{dim}Output tokens include reasoning. Dollar figures are estimates at API rates from drawdown's price table (checked {}). The rules: docs/records.md{reset}\n",
        crate::pricing::PRICES_AS_OF
    ));
    out
}

fn class_label(class: &str) -> &'static str {
    match class {
        "to-20" => "plans up to $20 a month",
        "to-100" => "plans up to $100 a month",
        "to-200" => "plans up to $200 a month",
        _ => "plans over $200 a month",
    }
}

/* ------------------------------------------------------------------ tests */

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{FixedOffset, NaiveDateTime};
    use serde_json::Value;

    /* Two made-up time zones with real-world clock changes. */

    const H: i64 = 3_600_000_000;

    fn utc_us(s: &str) -> i64 {
        DateTime::parse_from_rfc3339(s).unwrap().timestamp_micros()
    }

    /// Offsets (seconds east of UTC) that apply from each instant (microseconds) on.
    fn offset_at(rules: &[(i64, i32)], us: i64) -> i32 {
        let mut o = rules[0].1;
        for &(from, off) in rules {
            if us >= from {
                o = off;
            }
        }
        o
    }

    fn local_candidates(rules: &[(i64, i32)], local: &NaiveDateTime) -> LocalResult<FixedOffset> {
        let mut offs: Vec<i32> = rules.iter().map(|r| r.1).collect();
        offs.sort();
        offs.dedup();
        let mut hits: Vec<(i64, i32)> = offs
            .iter()
            .filter_map(|&o| {
                let us = local.and_utc().timestamp_micros() - i64::from(o) * 1_000_000;
                (offset_at(rules, us) == o).then_some((us, o))
            })
            .collect();
        hits.sort();
        match hits.as_slice() {
            [] => LocalResult::None,
            [(_, o)] => LocalResult::Single(FixedOffset::east_opt(*o).unwrap()),
            [(_, a), .., (_, b)] => LocalResult::Ambiguous(FixedOffset::east_opt(*a).unwrap(), FixedOffset::east_opt(*b).unwrap()),
        }
    }

    macro_rules! test_zone {
        ($name:ident, $rules:expr) => {
            #[derive(Clone, Copy, Debug)]
            struct $name;
            impl $name {
                fn rules() -> Vec<(i64, i32)> {
                    $rules
                }
            }
            impl TimeZone for $name {
                type Offset = FixedOffset;
                fn from_offset(_: &FixedOffset) -> Self {
                    $name
                }
                fn offset_from_local_date(&self, local: &NaiveDate) -> LocalResult<FixedOffset> {
                    local_candidates(&Self::rules(), &local.and_time(NaiveTime::MIN))
                }
                fn offset_from_local_datetime(&self, local: &NaiveDateTime) -> LocalResult<FixedOffset> {
                    local_candidates(&Self::rules(), local)
                }
                fn offset_from_utc_date(&self, utc: &NaiveDate) -> FixedOffset {
                    self.offset_from_utc_datetime(&utc.and_time(NaiveTime::MIN))
                }
                fn offset_from_utc_datetime(&self, utc: &NaiveDateTime) -> FixedOffset {
                    FixedOffset::east_opt(offset_at(&Self::rules(), utc.and_utc().timestamp_micros())).unwrap()
                }
            }
        };
    }

    // New York in 2026: clocks go forward at 02:00 on 8 March and back at 02:00 on 1 November.
    test_zone!(NewYork, vec![
        (i64::MIN, -5 * 3600),
        (utc_us("2026-03-08T07:00:00Z"), -4 * 3600),
        (utc_us("2026-11-01T06:00:00Z"), -5 * 3600),
    ]);

    // Clocks changed at midnight (as Santiago does): back from Saturday 24:00 to 23:00 on
    // 4 April, so 23:00-24:00 happens twice; forward from 00:00 to 01:00 on 6 September, so that
    // day begins at 01:00.
    test_zone!(Midnight, vec![
        (i64::MIN, -3 * 3600),
        (utc_us("2026-04-05T03:00:00Z"), -4 * 3600),
        (utc_us("2026-09-06T04:00:00Z"), -3 * 3600),
    ]);

    fn d(s: &str) -> NaiveDate {
        NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap()
    }

    fn hours_in<C: Calendar>(cal: &C, day: &str) -> f64 {
        let a = cal.start_of(d(day));
        let b = cal.start_of(d(day).succ_opt().unwrap());
        (b - a) as f64 / H as f64
    }

    #[test]
    fn days_start_at_local_midnight_and_clock_changes_make_23_and_25_hour_days() {
        assert_eq!(NewYork.start_of(d("2026-03-07")), utc_us("2026-03-07T05:00:00Z"));
        assert_eq!(NewYork.start_of(d("2026-03-09")), utc_us("2026-03-09T04:00:00Z"));
        assert_eq!(hours_in(&NewYork, "2026-03-08"), 23.0);
        assert_eq!(hours_in(&NewYork, "2026-11-01"), 25.0);
        assert_eq!(hours_in(&NewYork, "2026-06-01"), 24.0);
        // Midnight skipped: the day begins when the clocks jump, at 01:00.
        assert_eq!(Midnight.start_of(d("2026-09-06")), utc_us("2026-09-06T04:00:00Z"));
        assert_eq!(hours_in(&Midnight, "2026-09-06"), 23.0);
        // The hour before midnight happens twice: Saturday is 25 hours long, Sunday starts once.
        assert_eq!(hours_in(&Midnight, "2026-04-04"), 25.0);
        assert_eq!(Midnight.start_of(d("2026-04-05")), utc_us("2026-04-05T04:00:00Z"));
        // Every instant lands in the day whose bounds hold it, on both sides of each change.
        for cal in [&NewYork as &dyn Calendar, &Midnight as &dyn Calendar] {
            let mut days = Days::new(cal);
            for day in ["2026-03-08", "2026-11-01", "2026-04-04", "2026-04-05", "2026-09-06"] {
                let n = day_number(d(day));
                let (a, b) = (cal.start_of(d(day)), cal.start_of(d(day).succ_opt().unwrap()));
                assert_eq!(days.day_of(a), Some(n), "{day} start");
                assert_eq!(days.day_of(b - 1), Some(n), "{day} last microsecond");
                assert_eq!(days.day_of(a - 1), Some(n - 1), "{day} before");
                assert_eq!(days.day_of(b), Some(n + 1), "{day} after");
            }
        }
    }

    /* Records from hand-made turns. */

    const C: u8 = 2; // claude
    const X: u8 = 3; // codex
    const A: u8 = 1; // api
    const L: u8 = 4; // local

    #[derive(Clone)]
    struct Turn {
        p: u8,
        at: &'static str,
        model: i64,
        session: Option<i64>,
        input: u64,
        output: u64,
    }

    fn t(p: u8, at: &'static str, session: i64, output: u64) -> Turn {
        Turn { p, at, model: 1, session: Some(session), input: 1000, output }
    }

    fn agg_of<Cal: Calendar>(cal: &Cal, turns: &[Turn]) -> Agg {
        let mut days = Days::new(cal);
        let mut agg = Agg::default();
        for x in turns {
            let ts = utc_us(x.at);
            let fig = TurnFigures {
                ts,
                model_id: x.model,
                session_id: x.session,
                input: x.input,
                output: x.output,
                ..TurnFigures::default()
            };
            let day = days.day_of(ts).unwrap();
            agg.add(x.p, day, &fig);
            if x.p == A {
                agg.add_charged(1, day, &fig);
            }
        }
        agg
    }

    fn models() -> HashMap<i64, String> {
        HashMap::from([(1, "claude-sonnet-4-6".to_string()), (2, "gpt-5-codex".to_string())])
    }

    fn no_quota() -> (Vec<WindowRecord>, HashMap<String, Provider>) {
        (Vec::new(), HashMap::new())
    }

    fn run<Cal: Calendar>(cal: &Cal, turns: &[Turn], now: &str, prices: &PriceLog) -> Records {
        let agg = agg_of(cal, turns);
        let (w, p) = no_quota();
        let zero = |_: &str, _: i64, _: i64| 0u64;
        let q = QuotaInputs { windows: &w, providers: &p, turns: &zero };
        let mut days = Days::new(cal);
        records_from(&agg, &models(), &FolderPrices::new(), prices, &q, &mut days, DateTime::parse_from_rfc3339(now).unwrap().with_timezone(&Utc))
    }

    fn get<'a>(r: &'a Records, id: &str) -> &'a RecordEntry {
        r.entries.iter().find(|e| e.event == id).unwrap_or_else(|| panic!("no {id}: {:?}", r.absent))
    }

    #[test]
    fn a_day_is_the_local_day_and_the_extra_hour_of_a_25_hour_day_counts() {
        // 1 November 2026 in New York runs 04:00Z to 05:00Z the next day: 25 hours.
        let turns = [
            t(C, "2026-11-01T04:30:00Z", 1, 100), // 00:30 EDT, 1 Nov
            t(C, "2026-11-02T04:30:00Z", 1, 200), // 23:30 EST, still 1 Nov
            t(C, "2026-11-02T05:30:00Z", 1, 250), // 00:30 EST, 2 Nov
            t(X, "2026-10-31T03:59:00Z", 9, 400), // 23:59 EDT on 30 Oct
        ];
        let r = run(&NewYork, &turns, "2026-11-03T12:00:00Z", &PriceLog::default());
        let e = get(&r, "output_day");
        assert_eq!((e.value, e.start.as_str(), e.turns), (RecordValue::Count(400), "2026-10-30", 1));
        assert_eq!(e.providers, vec!["codex"]);
        // The 1st holds 300 (two turns), the 2nd 250: the 1st ranks after the 30th.
        let w = get(&r, "output_week");
        assert_eq!((w.value, w.start.as_str(), w.end.as_str()), (RecordValue::Count(950), "2026-10-27", "2026-11-02"));
        assert_eq!(w.providers, vec!["claude", "codex"]);
        assert_eq!(w.turns, 4);
        // Today (3 Nov) has nothing: no rank, but the figure is there.
        let today = e.today.as_ref().unwrap();
        assert_eq!((today.value, today.turns, today.rank), (RecordValue::Count(0), 0, None));
    }

    #[test]
    fn ties_go_to_the_period_that_ended_first_and_today_ranks_behind_an_equal_day() {
        let turns = [
            t(C, "2026-06-01T15:00:00Z", 1, 500),
            t(C, "2026-06-03T15:00:00Z", 2, 500),
            t(C, "2026-06-05T15:00:00Z", 3, 300),
            t(C, "2026-06-10T15:00:00Z", 4, 500), // today, equal to two earlier days
        ];
        let r = run(&NewYork, &turns, "2026-06-10T20:00:00Z", &PriceLog::default());
        let e = get(&r, "output_day");
        assert_eq!(e.start, "2026-06-01");
        let today = e.today.as_ref().unwrap();
        assert_eq!((today.value, today.rank), (RecordValue::Count(500), Some(3)));
        assert_eq!(e.best_30d.as_ref().unwrap().start, "2026-06-01");
        // Sessions of equal output: the one whose last turn came first.
        let s = get(&r, "session_output");
        assert_eq!((s.value, s.start.as_str()), (RecordValue::Count(500), "2026-06-01"));
        // Streaks of one day each: the first.
        let k = get(&r, "streak_days");
        assert_eq!((k.value, k.start.as_str()), (RecordValue::Count(1), "2026-06-01"));
        assert_eq!(k.current.as_ref().unwrap().start, "2026-06-10");
    }

    #[test]
    fn a_session_spans_days_and_its_id_under_two_accounts_is_one_session() {
        // Session 7 runs past local midnight; the same id under two log folders of the same
        // provider (two accounts) adds up into one session.
        let turns = [
            t(C, "2026-06-01T03:00:00Z", 7, 100), // 23:00 on 31 May
            t(C, "2026-06-01T05:00:00Z", 7, 100), // 01:00 on 1 June
            t(C, "2026-06-01T06:00:00Z", 7, 100),
            t(X, "2026-06-01T06:00:00Z", 7, 50), // another provider: another session
            t(C, "2026-06-02T12:00:00Z", 8, 250),
        ];
        let mut agg = agg_of(&NewYork, &turns[..2]);
        agg.merge(&agg_of(&NewYork, &turns[2..]));
        let (w, p) = no_quota();
        let zero = |_: &str, _: i64, _: i64| 0u64;
        let q = QuotaInputs { windows: &w, providers: &p, turns: &zero };
        let mut days = Days::new(&NewYork);
        let now = DateTime::parse_from_rfc3339("2026-06-03T12:00:00Z").unwrap().with_timezone(&Utc);
        let r = records_from(&agg, &models(), &FolderPrices::new(), &PriceLog::default(), &q, &mut days, now);
        let s = get(&r, "session_output");
        assert_eq!((s.value, s.start.as_str(), s.end.as_str(), s.turns), (RecordValue::Count(300), "2026-05-31", "2026-06-01", 3));
        assert_eq!(s.providers, vec!["claude"]);
        let n = get(&r, "session_turns");
        assert_eq!((n.value, n.turns), (RecordValue::Count(3), 3));
        // Streak: 31 May to 2 June, three days, still running as of yesterday.
        let k = get(&r, "streak_days");
        assert_eq!((k.value, k.start.as_str(), k.end.as_str()), (RecordValue::Count(3), "2026-05-31", "2026-06-02"));
        assert!(k.current.is_some());
    }

    #[test]
    fn turns_with_no_output_count_as_turns_but_never_make_a_record_on_their_own() {
        let turns = [t(C, "2026-06-01T15:00:00Z", 1, 0), t(C, "2026-06-01T16:00:00Z", 1, 0)];
        let r = run(&NewYork, &turns, "2026-06-02T15:00:00Z", &PriceLog::default());
        for id in ["output_day", "output_week", "output_month", "session_output"] {
            assert!(r.entries.iter().all(|e| e.event != id), "{id} must be absent");
            assert!(r.absent.iter().any(|a| a.event == id));
        }
        // They are still turns: a session of two turns, a one-day streak, a day with a value.
        assert_eq!(get(&r, "session_turns").value, RecordValue::Count(2));
        assert_eq!(get(&r, "streak_days").turns, 2);
        assert!(matches!(get(&r, "value_day").value, RecordValue::Amount(v) if v > 0.0));
    }

    #[test]
    fn local_turns_count_only_for_their_own_record_and_api_turns_count_everywhere_else() {
        let turns = [
            t(L, "2026-06-01T15:00:00Z", 1, 9_000),
            t(A, "2026-06-02T15:00:00Z", 2, 300),
            t(C, "2026-06-03T15:00:00Z", 3, 200),
        ];
        let r = run(&NewYork, &turns, "2026-06-03T20:00:00Z", &PriceLog::default());
        let day = get(&r, "output_day");
        assert_eq!((day.value, day.providers.clone()), (RecordValue::Count(300), vec!["api".to_string()]));
        let local = get(&r, "local_output_day");
        assert_eq!((local.value, local.start.as_str(), local.providers.clone()), (RecordValue::Count(9_000), "2026-06-01", vec!["local".to_string()]));
        assert_eq!(get(&r, "session_output").value, RecordValue::Count(300));
        assert_eq!(get(&r, "output_month").value, RecordValue::Count(500));
        // The streak skips the day with only local turns.
        assert_eq!(get(&r, "streak_days").start, "2026-06-02");
    }

    #[test]
    fn value_day_is_the_api_rate_value_in_cents() {
        // 1,000 input and 1,000,000 output on Sonnet 4.6: $0.003 + $15.00.
        let turns = [t(C, "2026-06-01T15:00:00Z", 1, 1_000_000)];
        let r = run(&NewYork, &turns, "2026-06-01T20:00:00Z", &PriceLog::default());
        assert_eq!(get(&r, "value_day").value, RecordValue::Amount(15.0));
        assert_eq!(get(&r, "value_day").today.as_ref().unwrap().rank, Some(1));
    }

    #[test]
    fn a_month_in_progress_holds_output_month_with_today_as_its_end() {
        let turns = [
            t(C, "2026-05-10T15:00:00Z", 1, 100),
            t(C, "2026-06-02T15:00:00Z", 2, 150),
        ];
        let r = run(&NewYork, &turns, "2026-06-03T15:00:00Z", &PriceLog::default());
        let m = get(&r, "output_month");
        assert_eq!((m.value, m.start.as_str(), m.end.as_str()), (RecordValue::Count(150), "2026-06-01", "2026-06-03"));
        let turns = [t(C, "2026-05-10T15:00:00Z", 1, 200), t(C, "2026-06-02T15:00:00Z", 2, 150)];
        let r = run(&NewYork, &turns, "2026-06-03T15:00:00Z", &PriceLog::default());
        let m = get(&r, "output_month");
        assert_eq!((m.start.as_str(), m.end.as_str()), ("2026-05-01", "2026-05-31"));
    }

    /// Readings every few hours over each stretch in turn: (from, to, every hours, price).
    fn readings(stretches: &[(&str, &str, i64, Option<f64>)]) -> PriceLog {
        let mut log = PriceLog::default();
        for &(from, to, every_hours, usd) in stretches {
            let (mut at, end) = (utc_us(from) / 1000, utc_us(to) / 1000);
            while at <= end {
                log.add(at, usd);
                at += every_hours * 3_600_000;
            }
        }
        log
    }

    fn priced(from: &str, to: &str, every_hours: i64, usd: f64) -> PriceLog {
        readings(&[(from, to, every_hours, Some(usd))])
    }

    #[test]
    fn return_month_needs_a_finished_month_with_its_price_known_throughout() {
        // $15 of Sonnet value on each of two May days: $30.00 of value.
        let turns = [
            t(C, "2026-05-10T15:00:00Z", 1, 1_000_000),
            t(C, "2026-05-20T15:00:00Z", 2, 1_000_000),
            t(C, "2026-06-02T15:00:00Z", 3, 1_000_000),
        ];
        let now = "2026-06-03T15:00:00Z";
        // Readings every 6 hours from before May to after it, at $20 a month.
        let prices = priced("2026-04-28T00:00:00Z", "2026-06-02T00:00:00Z", 6, 20.0);
        let r = run(&NewYork, &turns, now, &prices);
        let e = get(&r, "return_month");
        assert_eq!(e.class.as_deref(), Some("to-20"));
        assert_eq!((e.start.as_str(), e.end.as_str()), ("2026-05-01", "2026-05-31"));
        assert_eq!(e.value, RecordValue::Amount(1.5));
        assert_eq!(e.turns, 2);
        // June is still running, so it never counts.
        assert_eq!(r.entries.iter().filter(|e| e.event == "return_month").count(), 1);

        // Readings that start on 2 May leave the first day of May unknown: no record.
        let late = priced("2026-05-02T00:00:00Z", "2026-06-02T00:00:00Z", 6, 20.0);
        assert!(run(&NewYork, &turns, now, &late).entries.iter().all(|e| e.event != "return_month"));
        // A gap of more than 7 days between readings inside May: no record.
        let gap = readings(&[
            ("2026-04-28T00:00:00Z", "2026-05-10T00:00:00Z", 6, Some(20.0)),
            ("2026-05-18T00:00:00Z", "2026-06-02T00:00:00Z", 6, Some(20.0)),
        ]);
        assert!(run(&NewYork, &turns, now, &gap).entries.iter().all(|e| e.event != "return_month"));
        // A gap of exactly 7 days still counts: the earlier price holds until the next reading.
        let week = readings(&[
            ("2026-04-28T00:00:00Z", "2026-05-10T00:00:00Z", 6, Some(20.0)),
            ("2026-05-17T00:00:00Z", "2026-06-02T00:00:00Z", 6, Some(20.0)),
        ]);
        assert_eq!(get(&run(&NewYork, &turns, now, &week), "return_month").value, RecordValue::Amount(1.5));
        // Readings with an unknown price (an account with no price) are passed over: the known
        // price before them holds until the next known one, if that comes within 7 days.
        let blip = readings(&[
            ("2026-04-28T00:00:00Z", "2026-05-15T00:00:00Z", 6, Some(20.0)),
            ("2026-05-15T02:00:00Z", "2026-05-17T02:00:00Z", 6, None),
            ("2026-05-17T06:00:00Z", "2026-06-02T00:00:00Z", 6, Some(20.0)),
        ]);
        assert_eq!(get(&run(&NewYork, &turns, now, &blip), "return_month").value, RecordValue::Amount(1.5));
        // API turns are not subscription turns: they add nothing to the value.
        let mut with_api = turns.to_vec();
        with_api.push(t(A, "2026-05-12T15:00:00Z", 4, 5_000_000));
        let r = run(&NewYork, &with_api, now, &prices);
        assert_eq!((get(&r, "return_month").value, get(&r, "return_month").turns), (RecordValue::Amount(1.5), 2));
    }

    #[test]
    fn a_price_change_mid_month_is_averaged_over_the_time_and_sets_the_class() {
        let turns = [t(C, "2026-05-10T15:00:00Z", 1, 1_000_000)];
        // $100 for May 1-16 local, then $300: 15.x days at $100 and the rest at $300.
        let prices = readings(&[
            ("2026-04-28T00:00:00Z", "2026-05-16T04:00:00Z", 1, Some(100.0)),
            ("2026-05-16T05:00:00Z", "2026-06-02T00:00:00Z", 1, Some(300.0)),
        ]);
        let r = run(&NewYork, &turns, "2026-06-03T15:00:00Z", &prices);
        let e = get(&r, "return_month");
        // May in New York: 1 May 04:00Z to 1 June 04:00Z. $100 until 16 May 05:00Z (the reading
        // at 04:00Z holds until the next one), then $300.
        let (m0, m1) = (utc_us("2026-05-01T04:00:00Z") / 1000, utc_us("2026-06-01T04:00:00Z") / 1000);
        let switch = utc_us("2026-05-16T05:00:00Z") / 1000;
        let spend = ((switch - m0) as f64 * 10_000.0 + (m1 - switch) as f64 * 30_000.0) / (m1 - m0) as f64;
        assert_eq!(e.class.as_deref(), Some(class_of(spend.round() as i64)));
        assert_eq!(e.class.as_deref(), Some("over-200"));
        assert_eq!(e.value, RecordValue::Amount((1500.3 / spend.round() * 100.0).round() / 100.0));
    }

    fn window(account: &str, start: &str, reset: &str, unused: Option<f64>) -> WindowRecord {
        WindowRecord {
            account_id: account.into(),
            bucket_id: "claude-7d".into(),
            window: Some("weekly".into()),
            all_models: true,
            start_at: Some(start.into()),
            reset_at: reset.into(),
            reset_exact: true,
            reset_within_min: None,
            unused_pct: unused,
            last_reading_min_before_reset: 5.0,
            ran_dry: Some(false),
            zero_at: None,
            hours_at_zero: None,
            hours_at_zero_at_least: false,
            readings: 100,
            first_reading_at: start.into(),
            coverage_pct: Some(90.0),
            started_mid_window: false,
        }
    }

    fn weeks(account: &str, unused: &[Option<f64>]) -> Vec<WindowRecord> {
        let base = utc_us("2026-05-02T16:00:00Z") / 1000;
        let week = 7 * 86_400_000;
        let iso = |ms: i64| DateTime::from_timestamp_millis(ms).unwrap().to_rfc3339_opts(SecondsFormat::Secs, true);
        unused
            .iter()
            .enumerate()
            .map(|(i, u)| window(account, &iso(base + i as i64 * week), &iso(base + (i as i64 + 1) * week), *u))
            .collect()
    }

    fn quota(ws: &[WindowRecord]) -> Option<RecordEntry> {
        let providers = HashMap::from([("c1".to_string(), Provider::Claude), ("c2".to_string(), Provider::Claude)]);
        let turns = |a: &str, _: i64, _: i64| if a == "c1" { 42 } else { 7 };
        let q = QuotaInputs { windows: ws, providers: &providers, turns: &turns };
        quota_used(&q, &mut Days::new(&NewYork))
    }

    #[test]
    fn quota_used_averages_four_weekly_windows_in_a_row_and_never_guesses() {
        // Three windows are not enough.
        assert!(quota(&weeks("c1", &[Some(10.0), Some(20.0), Some(30.0)])).is_none());
        // Four: used 90, 80, 70, 60 -> 75.0.
        let e = quota(&weeks("c1", &[Some(10.0), Some(20.0), Some(30.0), Some(40.0)])).unwrap();
        assert_eq!((e.value, e.turns), (RecordValue::Amount(75.0), 42));
        assert_eq!((e.start.as_str(), e.end.as_str()), ("2026-05-02", "2026-05-30"));
        assert_eq!(e.providers, vec!["claude"]);
        // A window without a known share breaks the run; it is not skipped.
        assert!(quota(&weeks("c1", &[Some(10.0), None, Some(30.0), Some(40.0), Some(5.0)])).is_none());
        // A missing week between windows breaks it too.
        let mut ws = weeks("c1", &[Some(10.0), Some(20.0), Some(30.0), Some(40.0), Some(1.0)]);
        ws.remove(2);
        assert!(quota(&ws).is_none());
        // The best run across accounts; on equal averages, the one that ended first.
        let mut ws = weeks("c1", &[Some(10.0), Some(10.0), Some(10.0), Some(10.0)]);
        ws.extend(weeks("c2", &[Some(10.0), Some(10.0), Some(10.0), Some(10.0), Some(0.0)]));
        let e = quota(&ws).unwrap();
        assert_eq!((e.value, e.turns), (RecordValue::Amount(92.5), 7));
    }

    #[test]
    fn the_subscription_price_is_known_only_when_every_plan_has_one() {
        use crate::route::tests::{account, report};
        let priced = |id: &str, p: Provider, cycle: BillingCycle, usd: f64| {
            let mut a = account(id, p, vec![]);
            a.account.billing_cycle = cycle;
            a.effective_monthly_cost_usd = usd;
            a
        };
        let mut accounts = vec![
            priced("claude-1", Provider::Claude, BillingCycle::Monthly, 200.0),
            priced("codex-1", Provider::Codex, BillingCycle::Annual, 20.0),
            priced("agy-1", Provider::Agy, BillingCycle::Free, 0.0),
            priced("claude-2", Provider::Claude, BillingCycle::PayAsYouGo, 0.0),
            // The shared profile's unassigned logins are not an account with a plan.
            priced(crate::providers::claude::UNASSIGNED_ACCOUNT_ID, Provider::Claude, BillingCycle::Monthly, 0.0),
        ];
        assert_eq!(subscription_usd(&report(accounts.clone())), Some(220.0));
        // A monthly plan with no price set or detected makes the whole figure unknown.
        accounts.push(priced("codex-2", Provider::Codex, BillingCycle::Monthly, 0.0));
        assert_eq!(subscription_usd(&report(accounts)), None);
        assert_eq!(subscription_usd(&report(vec![])), Some(0.0));
    }

    #[test]
    fn periods_read_as_people_write_them() {
        assert_eq!(period_text("2026-11-13", "2026-11-13"), "Fri 13 Nov 2026");
        assert_eq!(period_text("2026-11-07", "2026-11-13"), "7–13 Nov 2026");
        assert_eq!(period_text("2026-10-28", "2026-11-03"), "28 Oct – 3 Nov 2026");
        assert_eq!(period_text("2025-12-28", "2026-01-03"), "28 Dec 2025 – 3 Jan 2026");
        assert_eq!(period_text("2026-11-01", "2026-11-30"), "November 2026");
        assert_eq!(dollars(1234.5), "$1,234.50");
        assert_eq!(value_text("tokens", RecordValue::Count(18_234_567)), "18,234,567 tokens");
        assert_eq!(ordinal(2), "2nd");
        assert_eq!(ordinal(11), "11th");
        assert_eq!(ordinal(23), "23rd");
    }

    #[test]
    fn values_serialise_as_whole_numbers_or_amounts() {
        assert_eq!(serde_json::to_string(&RecordValue::Count(18_234_567)).unwrap(), "18234567");
        assert_eq!(serde_json::to_string(&RecordValue::Amount(412.37)).unwrap(), "412.37");
        let back: RecordValue = serde_json::from_str("18234567").unwrap();
        assert_eq!(back, RecordValue::Count(18_234_567));
        let back: RecordValue = serde_json::from_str("1.5").unwrap();
        assert_eq!(back, RecordValue::Amount(1.5));
    }

    /* Through a real ledger, built from hand-written Claude Code logs. */

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "drawdown-records-{name}-{}-{}",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn claude_line(id: &str, ts: &str, session: &str, output: u64) -> String {
        serde_json::json!({
            "timestamp": ts,
            "sessionId": session,
            "cwd": "/home/u/project",
            "message": {"id": id, "model": "claude-sonnet-4-6", "usage": {
                "input_tokens": 10, "output_tokens": output,
                "cache_read_input_tokens": 0, "cache_creation_input_tokens": 0}}
        })
        .to_string()
    }

    fn append(path: &Path, lines: &[String]) {
        use std::io::Write;
        let mut f = fs::OpenOptions::new().create(true).append(true).open(path).unwrap();
        for l in lines {
            writeln!(f, "{l}").unwrap();
        }
    }

    #[test]
    fn the_cache_gives_the_same_records_as_summing_everything_and_notices_any_change() {
        let dir = temp("cache");
        let root = dir.join("projects");
        fs::create_dir_all(root.join("p")).unwrap();
        let log = root.join("p").join("s1.jsonl");
        let mut lines = Vec::new();
        for i in 0..40u64 {
            let ts = DateTime::from_timestamp(utc_us("2026-05-01T15:00:00Z") / 1_000_000 + i as i64 * 86_400 / 2, 0)
                .unwrap()
                .to_rfc3339_opts(SecondsFormat::Secs, true);
            lines.push(claude_line(&format!("msg_{i}"), &ts, if i < 20 { "s1" } else { "s2" }, 100 + i));
        }
        append(&log, &lines);
        let db = dir.join("ledger.db");
        let mut l = Ledger::open_at(&db).unwrap();
        l.sync(Provider::Claude, &root).unwrap();
        let cache = dir.join(CACHE_FILE);
        let now = DateTime::parse_from_rfc3339("2026-05-21T12:00:00Z").unwrap().with_timezone(&Utc);
        let sums = |l: &Ledger| {
            let mut days = Days::new(&NewYork);
            let today = days.day_of(now.timestamp_micros()).unwrap();
            ledger_sums(l, &mut days, now.timestamp_micros(), today, &cache).unwrap()
        };
        let whole = |l: &Ledger| {
            let mut days = Days::new(&NewYork);
            let mut agg = Agg::default();
            let roots: Vec<(i64, u8)> = l.root_providers().unwrap().iter().map(|(id, p)| (*id, provider_index(p).unwrap())).collect();
            scan(l, &roots, i64::MIN, now.timestamp_micros() + 1, &mut days, &mut agg).unwrap();
            agg
        };
        let (first, _, how) = sums(&l);
        assert_eq!(how, CacheUse::Rebuilt);
        assert_eq!(first, whole(&l));
        let (again, _, how) = sums(&l);
        assert_eq!(how, CacheUse::Used, "the second reading comes from the cache");
        assert_eq!(again, first);

        // A turn added today is read without summing again.
        append(&log, &[claude_line("msg_new", "2026-05-21T11:00:00Z", "s2", 5)]);
        l.sync(Provider::Claude, &root).unwrap();
        let (third, _, how) = sums(&l);
        assert_eq!(how, CacheUse::Used);
        assert_eq!(third, whole(&l));

        // A copy of an old turn with more output replaces it: the cache notices.
        append(&log, &[claude_line("msg_3", "2026-05-02T15:00:00Z", "s1", 9_999)]);
        l.sync(Provider::Claude, &root).unwrap();
        let (fourth, _, how) = sums(&l);
        assert_eq!(how, CacheUse::Rebuilt, "a change to a summed turn sums everything again");
        assert_eq!(fourth, whole(&l));

        // A copy with the same output half a second later and other input counts replaces it too
        // (the ledger keeps the later of two equal copies), and is noticed as well.
        let mut copy: Value = serde_json::from_str(&claude_line("msg_4", "2026-05-03T15:00:00.500Z", "s1", 104)).unwrap();
        copy["message"]["usage"]["input_tokens"] = serde_json::json!(5_000);
        append(&log, &[copy.to_string()]);
        l.sync(Provider::Claude, &root).unwrap();
        let (changed, _, how) = sums(&l);
        assert_eq!(how, CacheUse::Rebuilt);
        assert_eq!(changed, whole(&l));
        assert_ne!(changed, fourth);

        // An old turn from a log seen for the first time: noticed too.
        append(&root.join("p").join("s3.jsonl"), &[claude_line("msg_old", "2026-05-03T15:00:00Z", "s3", 7)]);
        l.sync(Provider::Claude, &root).unwrap();
        let (fifth, _, how) = sums(&l);
        assert_eq!(how, CacheUse::Rebuilt);
        assert_eq!(fifth, whole(&l));

        // A zone with the same day boundaries over the summed days (in May, Midnight's offset is
        // New York's) gives the same sums, so the cache stands; one with other boundaries does not.
        let mut days = Days::new(&Midnight);
        let today = days.day_of(now.timestamp_micros()).unwrap();
        let (same, _, how) = ledger_sums(&l, &mut days, now.timestamp_micros(), today, &cache).unwrap();
        assert_eq!(how, CacheUse::Used);
        assert_eq!(same, fifth);
        let mut days = Days::new(&Utc);
        let today = days.day_of(now.timestamp_micros()).unwrap();
        let (_, _, how) = ledger_sums(&l, &mut days, now.timestamp_micros(), today, &cache).unwrap();
        assert_eq!(how, CacheUse::Rebuilt);

        // Days later, the days settled since are added to the cache, not summed from scratch,
        // and the result is still exactly the whole ledger's.
        append(&log, &[claude_line("msg_late", "2026-05-27T15:00:00Z", "s2", 11)]);
        l.sync(Provider::Claude, &root).unwrap();
        let later = now + Duration::days(9);
        let at_later = |l: &Ledger| {
            let mut days = Days::new(&Utc);
            let today = days.day_of(later.timestamp_micros()).unwrap();
            ledger_sums(l, &mut days, later.timestamp_micros(), today, &cache).unwrap()
        };
        let (extended, _, how) = at_later(&l);
        assert_eq!(how, CacheUse::Extended);
        let mut days = Days::new(&Utc);
        let mut everything = Agg::default();
        let roots = known_roots(&l.root_providers().unwrap());
        scan(&l, &roots, i64::MIN, later.timestamp_micros() + 1, &mut days, &mut everything).unwrap();
        assert_eq!(extended, everything);
        let stored: LedgerCache = read_json(&cache).unwrap();
        assert_eq!(stored.settled_before, utc_us("2026-05-28T00:00:00Z"));
        let (_, _, how) = at_later(&l);
        assert_eq!(how, CacheUse::Used);
        let _ = fs::remove_dir_all(&dir);
    }

    /// A pi session log line for one assistant turn of an API service.
    fn pi_turn(n: u32, ts: &str, model: &str, input: u64, output: u64, cost: Option<f64>) -> String {
        let mut usage = serde_json::json!({"input": input, "output": output, "cacheRead": 0, "cacheWrite": 0, "totalTokens": input + output});
        if let Some(c) = cost {
            usage["cost"] = serde_json::json!({"total": c});
        }
        serde_json::json!({"type": "message", "id": format!("n{n}"), "timestamp": ts, "message": {
            "role": "assistant", "provider": "openrouter", "model": model,
            "responseId": format!("gen-{n:010}-abcdefghij"), "timestamp": utc_us(ts) / 1000, "usage": usage}})
        .to_string()
    }

    /// A ledger with one pi log of OpenRouter turns, claimed by the `api` account "or".
    fn api_ledger(dir: &Path, turns: &[String]) -> (Ledger, i64) {
        let logs = dir.join("logs");
        fs::create_dir_all(&logs).unwrap();
        let mut text = serde_json::json!({"type": "session", "version": 3, "id": "sess-a", "timestamp": "2026-06-01T12:00:00Z", "cwd": "/home/u/project"}).to_string();
        for t in turns {
            text.push('\n');
            text.push_str(t);
        }
        fs::write(logs.join("s.jsonl"), text + "\n").unwrap();
        let src = crate::sources::Source::from_config(&crate::sources::SourceConfig {
            path: logs.display().to_string(),
            name: Some("pi".into()),
            map: BTreeMap::new(),
            counters: crate::sources::Counters::Auto,
            cost_unit: None,
            enabled: true,
        });
        let accounts: Vec<crate::model::AccountConfig> =
            vec![serde_json::from_value(serde_json::json!({"id": "or", "provider": "api", "label": "OR", "service": "openrouter"})).unwrap()];
        let mut l = Ledger::open_at(&dir.join("ledger.db")).unwrap();
        l.sync_source(&src, &crate::sources::Router::new(&accounts), &[]).unwrap();
        let root = l.root_paths().unwrap().into_iter().find(|r| r.1 == "api").map(|r| r.0).unwrap();
        (l, root)
    }

    #[test]
    fn api_turns_count_at_what_they_were_charged() {
        let dir = temp("charged");
        // On 2 June: a turn whose log recorded $2.50, and one with no cost of 1M input and 1M output.
        let (l, root) = api_ledger(
            &dir,
            &[
                pi_turn(1, "2026-06-02T15:00:00Z", "claude-sonnet-4-6", 1_000, 1_000_000, Some(2.5)),
                pi_turn(2, "2026-06-02T16:00:00Z", "claude-sonnet-4-6", 1_000_000, 1_000_000, None),
                pi_turn(3, "2026-06-03T16:00:00Z", "vendor/made-up-model", 1_000_000, 1_000_000, None),
            ],
        );
        let now = DateTime::parse_from_rfc3339("2026-06-05T12:00:00Z").unwrap().with_timezone(&Utc);
        let value_day = |prices: &FolderPrices| {
            let mut days = Days::new(&NewYork);
            let today = days.day_of(now.timestamp_micros()).unwrap();
            let cache = dir.join(CACHE_FILE);
            let _ = fs::remove_file(&cache);
            let (agg, models, _) = ledger_sums(&l, &mut days, now.timestamp_micros(), today, &cache).unwrap();
            let (w, p) = no_quota();
            let zero = |_: &str, _: i64, _: i64| 0u64;
            let q = QuotaInputs { windows: &w, providers: &p, turns: &zero };
            let r = records_from(&agg, &models, prices, &PriceLog::default(), &q, &mut days, now);
            let e = get(&r, "value_day").clone();
            (e.value, e.turns, e.start, e.providers)
        };
        // No account price: the logged $2.50, and the unlogged turn at drawdown's list price.
        let list = crate::pricing::known_price("claude-sonnet-4-6").unwrap().estimate_usd(1_000_000, 1_000_000, 0, 0);
        let expect = ((2.5 + list) * 100.0).round() / 100.0;
        assert_eq!(value_day(&FolderPrices::new()), (RecordValue::Amount(expect), 2, "2026-06-02".to_string(), vec!["api".to_string()]));
        // The account's own price comes before the price table: $1 in and $10 out per million.
        let own = crate::pricing::ModelPrice { input_per_mtok: 1.0, output_per_mtok: 10.0, cache_read_per_mtok: 1.0, cache_write_per_mtok: 1.0 };
        let priced = FolderPrices::from([(root, own)]);
        assert_eq!(value_day(&priced).0, RecordValue::Amount(13.5));
        // A turn no price covers (3 June, a made-up model) is left out of the value and the count:
        // with the account's price it is covered, $11.00, below 2 June's $13.50.
        let (_, _, start, _) = value_day(&priced);
        assert_eq!(start, "2026-06-02");

        // The cache's check notices a change in a recorded cost alone: the same turns with another
        // cost check the same on the index and differently on the cost.
        let dir2 = temp("charged2");
        let (l2, root2) = api_ledger(
            &dir2,
            &[
                pi_turn(1, "2026-06-02T15:00:00Z", "claude-sonnet-4-6", 1_000, 1_000_000, Some(2.75)),
                pi_turn(2, "2026-06-02T16:00:00Z", "claude-sonnet-4-6", 1_000_000, 1_000_000, None),
                pi_turn(3, "2026-06-03T16:00:00Z", "vendor/made-up-model", 1_000_000, 1_000_000, None),
            ],
        );
        let before = utc_us("2026-06-04T00:00:00Z");
        assert_eq!(l.turns_check(root, before).unwrap()[..6], l2.turns_check(root2, before).unwrap()[..6]);
        assert_ne!(root_check(&l, root, "api", before).unwrap()[10..], root_check(&l2, root2, "api", before).unwrap()[10..]);
        assert_eq!(root_check(&l, root, "api", before).unwrap()[10..], [1, 2_500_000_000]);
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&dir2);
    }

    #[test]
    fn return_month_says_exactly_what_is_missing() {
        let turns = [t(C, "2026-12-02T15:00:00Z", 1, 1_000_000), t(C, "2026-12-10T15:00:00Z", 2, 1_000_000)];
        let now = "2026-12-10T20:00:00Z";
        let reason = |log: &PriceLog, now: &str| {
            run(&NewYork, &turns, now, log).absent.into_iter().find(|a| a.event == "return_month").unwrap().reason
        };
        // Every reading was taken before drawdown recorded the price: nothing is said to be missing.
        assert_eq!(
            reason(&PriceLog::default(), now),
            "It needs a finished calendar month with every subscription's price known throughout. No reading in history.jsonl records the subscriptions' price yet (readings record it from this version of drawdown on), so the first month that can count is January 2027, once it ends."
        );
        // Prices recorded since 10 December: January is the first whole month.
        let log = priced("2026-12-10T15:00:00Z", "2026-12-10T20:00:00Z", 1, 1000.0);
        assert_eq!(
            reason(&log, now),
            "It needs a finished calendar month with every subscription's price known throughout. Readings have recorded the price since 10 December 2026, so the first month that can count is January 2027, once it ends, if drawdown takes a reading at least every 7 days until then."
        );
        // A plan with no price at the latest reading.
        let mut unknown = log.clone();
        unknown.add(utc_us("2026-12-10T20:00:00Z") / 1000 + 1, None);
        assert!(reason(&unknown, now).starts_with("drawdown does not know every subscription's price"));
        // January ended with a gap of more than 7 days in it.
        let gap = readings(&[
            ("2026-12-10T15:00:00Z", "2027-01-10T00:00:00Z", 6, Some(1000.0)),
            ("2027-01-20T00:00:00Z", "2027-02-03T00:00:00Z", 6, Some(1000.0)),
        ]);
        assert_eq!(
            reason(&gap, "2027-02-03T12:00:00Z"),
            "It needs a finished calendar month with every subscription's price known throughout. January 2027 did not count: the subscription price was not known for all of it (more than 7 days passed between two readings, or a reading had a plan with no price)."
        );
    }

    #[test]
    fn prices_are_read_from_history_as_it_grows_and_again_when_it_is_rewritten() {
        let dir = temp("prices");
        let path = dir.join("history.jsonl");
        // A reading as drawdown writes it: the price, or null when a plan has none.
        let point = |ts: &str, usd: Option<f64>| {
            let mut v = serde_json::json!({"ts": ts, "total_monthly_cost_usd": 0.0, "tokens_today": 0,
                "estimated_api_value_30d_usd": 0.0, "bucket_remaining": {}});
            v["subscription_usd"] = serde_json::json!(usd);
            v.to_string()
        };
        // A reading taken before drawdown recorded the price: no field at all.
        let older = |ts: &str| {
            serde_json::json!({"ts": ts, "total_monthly_cost_usd": 0.0, "tokens_today": 0,
                "estimated_api_value_30d_usd": 0.0, "bucket_remaining": {}})
            .to_string()
        };
        // Older readings say nothing: no price is known, and none is said to be missing.
        append(&path, &[older("2026-04-30T00:00:00Z")]);
        let mut log = PriceLog::default();
        assert!(update_prices(&mut log, &path));
        assert_eq!((log.latest_known, log.first_known, log.last), (None, None, None));
        append(&path, &[point("2026-05-01T00:00:00Z", Some(20.0)), point("2026-05-02T00:00:00Z", Some(20.0))]);
        assert!(update_prices(&mut log, &path));
        assert_eq!(log.first_known, Some(utc_us("2026-05-01T00:00:00Z") / 1000));
        assert_eq!(log.runs, vec![(utc_us("2026-05-01T00:00:00Z") / 1000, utc_us("2026-05-02T00:00:00Z") / 1000, 2000)]);
        // Nothing new: nothing to do. A half-written line waits.
        assert!(!update_prices(&mut log, &path));
        {
            use std::io::Write;
            let mut f = fs::OpenOptions::new().append(true).open(&path).unwrap();
            write!(f, "{}", point("2026-05-03T00:00:00Z", Some(20.0))).unwrap();
        }
        update_prices(&mut log, &path);
        assert_eq!(log.runs.len(), 1);
        assert_eq!(log.runs[0].1, utc_us("2026-05-02T00:00:00Z") / 1000);
        assert_eq!(log.latest_known, Some(true));
        append(&path, &[String::new(), point("2026-05-04T00:00:00Z", None)]);
        update_prices(&mut log, &path);
        assert_eq!(log.runs[0].1, utc_us("2026-05-03T00:00:00Z") / 1000);
        assert_eq!(log.latest_known, Some(false), "the latest reading had a plan with no price");
        // An older build's reading after it changes nothing.
        append(&path, &[older("2026-05-04T01:00:00Z")]);
        update_prices(&mut log, &path);
        assert_eq!(log.latest_known, Some(false));
        // Rewritten from the start: read again.
        fs::write(&path, format!("{}\n", point("2026-04-01T00:00:00Z", Some(100.0)))).unwrap();
        assert!(update_prices(&mut log, &path));
        assert_eq!(log.last, Some((utc_us("2026-04-01T00:00:00Z") / 1000, 10_000)));
        assert!(log.runs.is_empty());
        let _ = fs::remove_dir_all(&dir);
    }
}
