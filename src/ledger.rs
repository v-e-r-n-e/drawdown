//! The usage ledger: one row per billed turn drawdown has counted, kept in SQLite at
//! `<data dir>/ledger.db`.
//!
//! It does two jobs. It is the scan cache: for every log file it remembers how far it has been
//! read, so a reading parses only what was appended since the last one. And it is the record:
//! Claude Code deletes session logs after about 30 days, but a turn counted here stays, so the
//! history reaches back past what the logs keep.
//!
//! A row holds the log folder it came from, a key that identifies the turn, its time, the model
//! name, the token counts, the session id and the working directory the session ran in. Never
//! message text, prompts or tool output. Dollars from the price table are not stored: they come
//! from `src/pricing.rs` when the rows are read, so a price correction applies to old turns too.
//! The one dollar figure stored is the cost a raw log source recorded for a turn, when it did.
//!
//! Raw log sources (`src/sources.rs`) are any other harness's logs. Their turns are kept under
//! roots of their own (see `SCHEMA_V2`), out of every path the built-in readers use, and a turn
//! one of those readers already counted is not counted again.
//!
//! The same turn is never counted twice:
//! - Claude Code repeats an assistant message on several lines (one per content block) and copies
//!   earlier messages into a resumed session. A turn is keyed by its message id within one log
//!   folder, as the direct scan does; of the copies, the one with the most output, and of those
//!   the latest, is kept.
//! - Codex logs each event's tokens on its own and, in older logs, only a running total; the
//!   ledger keeps the running total per file between readings, so a file read in several pieces
//!   gives the same counts as one read whole. An event logged twice in a row is counted once.
//! - An Antigravity conversation is a SQLite file that changes in place; when it changes, its
//!   turns are read again and replace the ones stored for it.
//! - A Grok Build session's `usage.json` is rewritten whole after each prompt; when it changes, its
//!   turns are read again and replace the ones stored for it. A turn is keyed by its number, end
//!   time and model, so a copy of the file elsewhere (a fork) gives the same keys. A usage file
//!   that is not in the form Grok Build 1.x writes is noted (`state` = `unreadable`) and keeps any
//!   turns stored from it before.
//!
//! Set `DRAWDOWN_NO_LEDGER=1` to read the logs directly, as drawdown did before the ledger.

use crate::calendar::{self, Calendar, Days};
use crate::config::{data_dir, home_dir, load_config};
use crate::model::{
    AccountConfig, AccountSnapshot, CreditBalance, LedgerTotals, MonthUsage, ProjectUsage,
    Provider, QuotaBucket, SessionUsage, TokenMetrics, UsageBreakdown, UsageSlice, UsageSummary,
};
use crate::pricing::lookup_price;
use crate::providers::{agy_usage, claude, codex, grok};
use anyhow::{anyhow, Context, Result};
use chrono::{DateTime, Duration as ChronoDuration, NaiveDate, SecondsFormat, TimeZone, Utc};
use rusqlite::{params, Connection, ErrorCode, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const FILE_NAME: &str = "ledger.db";
/// Bump with a migration step in `Ledger::migrate` whenever the tables change.
pub const SCHEMA_VERSION: i64 = 2;
const US_PER_DAY: i64 = 86_400_000_000;
/// A log file untouched for longer than this holds no turn inside the 30-day window. The direct
/// scan skips such files, and a log folder counts as a usage source only if it has a newer one.
const RECENT_FILE_SECS: u64 = 31 * 86_400;
/// How many sessions the report lists.
pub const SESSION_LIMIT: usize = 50;
const UNKNOWN_PROJECT: &str = "Unknown folder";
const AGY_MODEL_PREFIX: &str = "antigravity-model-";

/// False when `DRAWDOWN_NO_LEDGER` is set (to anything but `0` or `false`): every reading then
/// scans the logs directly, as before the ledger.
pub fn enabled() -> bool {
    match std::env::var("DRAWDOWN_NO_LEDGER") {
        Ok(v) => {
            let v = v.trim();
            v.is_empty() || v == "0" || v.eq_ignore_ascii_case("false")
        }
        Err(_) => true,
    }
}

pub fn path() -> PathBuf {
    data_dir().join(FILE_NAME)
}

/// A testing aid for comparing readings on logs that are still being written:
/// `DRAWDOWN_USAGE_AS_OF=<RFC 3339 time>` makes every usage reading, with the ledger or without,
/// count as if it were that time. The windows end there and later turns are left out. Unset in
/// normal use.
pub fn as_of() -> Option<DateTime<Utc>> {
    let v = std::env::var("DRAWDOWN_USAGE_AS_OF").ok()?;
    DateTime::parse_from_rfc3339(v.trim())
        .ok()
        .map(|d| d.with_timezone(&Utc))
}

/// The time a usage reading counts to: now, or `DRAWDOWN_USAGE_AS_OF` when set.
pub fn reading_time() -> DateTime<Utc> {
    as_of().unwrap_or_else(Utc::now)
}

const SCHEMA_V1: &str = "
CREATE TABLE IF NOT EXISTS meta (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
);
-- A folder of logs: a Claude profile's projects folder, a Codex sessions folder, an
-- Antigravity conversations folder.
CREATE TABLE IF NOT EXISTS roots (
    id       INTEGER PRIMARY KEY,
    provider TEXT NOT NULL,
    path     TEXT NOT NULL,
    UNIQUE (provider, path)
);
-- Every log file seen, and how far it has been read.
CREATE TABLE IF NOT EXISTS files (
    id             INTEGER PRIMARY KEY,
    root_id        INTEGER NOT NULL,
    path           TEXT NOT NULL UNIQUE,
    size           INTEGER NOT NULL,
    mtime_ns       INTEGER NOT NULL,
    inode          INTEGER NOT NULL,
    parsed_to      INTEGER NOT NULL,
    state          TEXT,
    present        INTEGER NOT NULL DEFAULT 1,
    rate_limits_ts INTEGER,
    rate_limits    TEXT
);
CREATE INDEX IF NOT EXISTS files_by_root ON files(root_id);
-- Model names as logged. `name` is set when a log gives only a number (Antigravity).
CREATE TABLE IF NOT EXISTS models (
    id   INTEGER PRIMARY KEY,
    raw  TEXT NOT NULL UNIQUE,
    name TEXT
);
-- Working directories sessions ran in, and the project folder each is counted under.
CREATE TABLE IF NOT EXISTS folders (
    id      INTEGER PRIMARY KEY,
    path    TEXT NOT NULL UNIQUE,
    project TEXT
);
CREATE TABLE IF NOT EXISTS sessions (
    id   INTEGER PRIMARY KEY,
    name TEXT NOT NULL UNIQUE
);
-- One row per billed turn: counts, ids, times and references. Never message text.
CREATE TABLE IF NOT EXISTS turns (
    id             INTEGER PRIMARY KEY,
    root_id        INTEGER NOT NULL,
    key            TEXT NOT NULL,
    ts             INTEGER NOT NULL,
    model_id       INTEGER NOT NULL,
    input          INTEGER NOT NULL,
    output         INTEGER NOT NULL,
    cache_read     INTEGER NOT NULL,
    cache_write    INTEGER NOT NULL,
    cache_write_1h INTEGER NOT NULL,
    reasoning      INTEGER NOT NULL,
    session_id     INTEGER,
    folder_id      INTEGER,
    file_id        INTEGER,
    UNIQUE (root_id, key)
);
-- Holds every column a reading sums, so a window is one stretch of this index and the table
-- itself is not visited.
CREATE INDEX IF NOT EXISTS turns_by_root_time ON turns(
    root_id, ts, model_id, input, output, cache_read, cache_write, cache_write_1h, reasoning,
    folder_id, session_id
);
CREATE INDEX IF NOT EXISTS turns_by_file ON turns(file_id);
-- Sums for past calendar months, so the history does not re-add every turn each reading. The
-- months are local; `meta` holds where each began (`month_starts`), so a new time zone sums them
-- again (see `Ledger::cache_months`).
CREATE TABLE IF NOT EXISTS month_totals (
    month          TEXT NOT NULL,
    provider       TEXT NOT NULL,
    model          TEXT NOT NULL,
    turns          INTEGER NOT NULL,
    input          INTEGER NOT NULL,
    output         INTEGER NOT NULL,
    cache_read     INTEGER NOT NULL,
    cache_write    INTEGER NOT NULL,
    cache_write_1h INTEGER NOT NULL,
    PRIMARY KEY (month, provider, model)
);
";

/// Version 2: raw log sources. Adding columns leaves every existing row as it is (both start
/// NULL), so the migration rewrites nothing and a ledger whose logs are gone keeps its history.
/// - `turns.cost`: the dollars a log recorded for the turn, when it recorded any.
/// - `turns.dest_id`: where a turn from a raw log source was sent, so a change to the accounts'
///   match rules can route stored turns again.
/// A source's files hang under a root with provider `source`; its turns under one root per
/// account that claims them (provider `api` or `local`, path `<source>#<account id>`), or
/// `unassigned` (path `<source>#`) when none does.
const SCHEMA_V2: &str = "
ALTER TABLE turns ADD COLUMN cost REAL;
ALTER TABLE turns ADD COLUMN dest_id INTEGER;
CREATE TABLE IF NOT EXISTS dests (
    id       INTEGER PRIMARY KEY,
    provider TEXT NOT NULL,
    host     TEXT NOT NULL,
    UNIQUE (provider, host)
);
";

/* ------------------------------------------------------------------ time */

/// Microseconds since the epoch, rounded up, so `ts >= ceil_us(t)` holds exactly when a turn at
/// `ts` (logged to the millisecond) is at or after `t`.
fn ceil_us(t: DateTime<Utc>) -> i64 {
    match t.timestamp_nanos_opt() {
        Some(ns) => ns.div_euclid(1000) + i64::from(ns.rem_euclid(1000) > 0),
        None => t.timestamp_micros(),
    }
}

fn from_us(us: i64) -> DateTime<Utc> {
    Utc.timestamp_micros(us).single().unwrap_or_else(Utc::now)
}

fn rfc3339(us: i64) -> String {
    from_us(us).to_rfc3339_opts(SecondsFormat::Secs, true)
}

/// "2026-12", the UTC month of an instant. Only for `forget_months_from`, when the cached months
/// say nothing about an instant.
fn utc_month_key(us: i64) -> String {
    from_us(us).format("%Y-%m").to_string()
}

fn ns_since_epoch(t: SystemTime) -> i64 {
    t.duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos().min(i64::MAX as u128) as i64)
        .unwrap_or(0)
}

fn recent_cutoff() -> SystemTime {
    SystemTime::now()
        .checked_sub(Duration::from_secs(RECENT_FILE_SECS))
        .unwrap_or(UNIX_EPOCH)
}

/// The reporting windows of a reading, drawn the same way by the ledger and the direct scans:
/// today and month-to-date are local calendar periods (`crate::calendar`), today from the start
/// of the local day and this month from the start of its local 1st; the 7- and 30-day windows roll
/// with the clock. Days in the day-by-day figures are local days too.
#[derive(Clone)]
pub struct Window {
    c30: i64,
    c7: i64,
    /// Earliest turn any window wants: the 30-day cutoff or the 1st of the month, whichever is first
    lo: i64,
    /// Today and the 1st of this month, as day numbers (`calendar::day_number`)
    today: i32,
    month_first: i32,
    /// The local days from the one holding `lo` to tomorrow: day `first + i` begins at
    /// `starts[i]`, and the last entry is where tomorrow ends. Every turn a reading counts is in
    /// one of them, so a turn's day is a search of a short list, not a time zone lookup.
    first: i32,
    starts: Vec<i64>,
    cal: &'static (dyn Calendar + Sync),
}

impl Window {
    /// The windows of a reading at `now`, on the machine's calendar.
    pub fn at(now: DateTime<Utc>) -> Self {
        Self::on(calendar::machine(), now)
    }

    /// The same on another calendar (tests).
    pub fn on(cal: &'static (dyn Calendar + Sync), now: DateTime<Utc>) -> Self {
        let c30 = ceil_us(now - ChronoDuration::days(30));
        let c7 = ceil_us(now - ChronoDuration::days(7));
        let mut days = Days::new(cal);
        let today = calendar::day_number(days.date_at(now));
        let month_first = calendar::day_number(calendar::first_of_month(calendar::date_of_number(today)));
        let lo = c30.min(days.start(month_first));
        let first = days.day_of(lo).unwrap_or(month_first).min(month_first);
        let starts = (first..=today + 2).map(|d| days.start(d)).collect();
        Window { c30, c7, lo, today, month_first, first, starts, cal }
    }

    /// The local day (`calendar::day_number`) a turn at `ts` (microseconds) falls on.
    fn day_of(&self, ts: i64) -> i32 {
        match self.starts.partition_point(|&s| s <= ts) {
            // Before the windows, or after tomorrow (a clock set wrong): ask the calendar.
            0 => Days::new(self.cal).day_of(ts).unwrap_or(self.first - 1),
            i if i == self.starts.len() => Days::new(self.cal).day_of(ts).unwrap_or(self.today + 2),
            i => self.first + i as i32 - 1,
        }
    }

    fn start_of_day(&self, day: i32) -> i64 {
        self.starts[(day - self.first) as usize]
    }

    /// The first instant of today, on the local calendar.
    pub fn today_start(&self) -> DateTime<Utc> {
        from_us(self.start_of_day(self.today))
    }

    /// The first instant of this month (its local 1st).
    pub fn month_start(&self) -> DateTime<Utc> {
        from_us(self.start_of_day(self.month_first))
    }

    /// The local day `t` falls on, as the day-by-day figures key it ("2026-12-10").
    pub fn day_key(&self, t: DateTime<Utc>) -> String {
        calendar::ymd(self.day_of(t.timestamp_micros()))
    }
}

/// Turns at or after `from` and before `to`, in microseconds; `None` leaves that end open.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct TimeRange {
    pub from: Option<i64>,
    pub to: Option<i64>,
}

impl TimeRange {
    pub const ALL: TimeRange = TimeRange { from: None, to: None };
}

/// Splits time at each change of login: the login active in each stretch, `None` before the
/// first. The same rule as `login_at` in the Claude provider: a turn belongs to the last change
/// at or before it.
pub fn login_ranges(timeline: &[(DateTime<Utc>, String)]) -> Vec<(TimeRange, Option<&str>)> {
    let starts: Vec<i64> = timeline.iter().map(|(t, _)| ceil_us(*t)).collect();
    let mut out = vec![(
        TimeRange {
            from: None,
            to: starts.first().copied(),
        },
        None,
    )];
    for (i, (_, email)) in timeline.iter().enumerate() {
        out.push((
            TimeRange {
                from: Some(starts[i]),
                to: starts.get(i + 1).copied(),
            },
            Some(email.as_str()),
        ));
    }
    out
}

/* ------------------------------------------------------------- the ledger */

pub struct Ledger {
    conn: Connection,
    path: PathBuf,
}

enum OpenFailure {
    /// Not a database, or a damaged one
    Damaged(anyhow::Error),
    /// Written by a newer drawdown, with this schema version
    Newer(i64),
    Other(anyhow::Error),
}

fn classify(e: rusqlite::Error) -> OpenFailure {
    if is_damage(&e) {
        OpenFailure::Damaged(e.into())
    } else {
        OpenFailure::Other(e.into())
    }
}

fn is_damage(e: &rusqlite::Error) -> bool {
    matches!(
        e,
        rusqlite::Error::SqliteFailure(f, _)
            if matches!(f.code, ErrorCode::NotADatabase | ErrorCode::DatabaseCorrupt)
    )
}

impl Ledger {
    pub fn open() -> Result<Self> {
        Self::open_at(&path())
    }

    /// Opens the ledger at `path`, creating it or bringing its tables up to date. A file that is
    /// not a readable ledger is renamed `<name>.unreadable-<time>` and a new one started, so a
    /// reading never fails on it; the new ledger fills from the logs on disk.
    pub fn open_at(path: &Path) -> Result<Self> {
        match Self::try_open(path) {
            Ok(l) => Ok(l),
            Err(OpenFailure::Damaged(_)) => {
                set_aside(path)?;
                Self::try_open(path).map_err(|f| match f {
                    OpenFailure::Damaged(e) | OpenFailure::Other(e) => e,
                    OpenFailure::Newer(v) => anyhow!("schema {v}"),
                })
            }
            Err(OpenFailure::Newer(v)) => Err(anyhow!(
                "{} was written by a newer drawdown (schema {v}, this one reads {SCHEMA_VERSION})",
                path.display()
            )),
            Err(OpenFailure::Other(e)) => Err(e),
        }
    }

    fn try_open(path: &Path) -> std::result::Result<Self, OpenFailure> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| OpenFailure::Other(e.into()))?;
        }
        let conn = Connection::open(path).map_err(classify)?;
        conn.busy_timeout(Duration::from_secs(30)).map_err(classify)?;
        // Reading the schema is what finds a file that is not a database.
        conn.query_row("SELECT count(*) FROM sqlite_schema", [], |r| r.get::<_, i64>(0))
            .map_err(classify)?;
        let version: i64 = conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .map_err(classify)?;
        if version > SCHEMA_VERSION {
            return Err(OpenFailure::Newer(version));
        }
        if version == 0 {
            // A new file: 16 KB pages, so a month of turns is a few hundred page reads. This
            // takes effect only before the first table is written.
            conn.execute_batch("PRAGMA page_size = 16384;").map_err(classify)?;
        }
        conn.query_row("PRAGMA journal_mode=WAL", [], |r| r.get::<_, String>(0))
            .map_err(classify)?;
        // The write-ahead log is cut back to 4 MB after a large write (the first reading).
        conn.execute_batch("PRAGMA synchronous=NORMAL; PRAGMA journal_size_limit=4194304;")
            .map_err(classify)?;
        let mut ledger = Ledger {
            conn,
            path: path.to_path_buf(),
        };
        if version < SCHEMA_VERSION {
            // Never `Damaged`: a migration that fails leaves the file as it was (one transaction)
            // and the reading reads the logs directly, so history is never set aside for it.
            ledger.migrate().map_err(|e| OpenFailure::Other(e.into()))?;
        }
        Ok(ledger)
    }

    /// Brings the tables up to `SCHEMA_VERSION`, one version at a time.
    fn migrate(&mut self) -> rusqlite::Result<()> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let version: i64 = tx.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        if version < 1 {
            tx.execute_batch(SCHEMA_V1)?;
            tx.execute(
                "INSERT OR IGNORE INTO meta (key, value) VALUES ('created_at', ?1)",
                [Utc::now().to_rfc3339()],
            )?;
        }
        if version < 2 {
            tx.execute_batch(SCHEMA_V2)?;
        }
        tx.execute_batch(&format!("PRAGMA user_version = {SCHEMA_VERSION}"))?;
        tx.commit()
    }

    pub fn is_empty(&self) -> Result<bool> {
        Ok(self
            .conn
            .query_row("SELECT NOT EXISTS (SELECT 1 FROM files)", [], |r| r.get(0))?)
    }

    fn root_id(&self, provider: Provider, root: &Path) -> Result<Option<i64>> {
        Ok(self
            .conn
            .prepare_cached("SELECT id FROM roots WHERE provider = ?1 AND path = ?2")?
            .query_row(params![provider.as_str(), root_key(root)], |r| r.get(0))
            .optional()?)
    }

    /// How many usage files under a Grok Build sessions folder are present, and how many of
    /// those were not in the form drawdown knows when last read.
    fn grok_files(&self, root: &Path) -> Result<grok::GrokFiles> {
        let Some(root_id) = self.root_id(Provider::Grok, root)? else {
            return Ok(grok::GrokFiles::default());
        };
        let (found, unreadable): (i64, i64) = self.conn.prepare_cached(
            "SELECT COUNT(*), COALESCE(SUM(state IS ?2), 0) FROM files WHERE root_id = ?1 AND present = 1",
        )?
        .query_row(params![root_id, GROK_UNREADABLE], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(grok::GrokFiles { found: uint(found) as usize, unreadable: uint(unreadable) as usize })
    }

    fn ensure_root(&self, provider: Provider, root: &Path) -> Result<i64> {
        if let Some(id) = self.root_id(provider, root)? {
            return Ok(id);
        }
        self.conn.execute(
            "INSERT OR IGNORE INTO roots (provider, path) VALUES (?1, ?2)",
            params![provider.as_str(), root_key(root)],
        )?;
        self.root_id(provider, root)?
            .ok_or_else(|| anyhow!("could not record {}", root.display()))
    }

    /// Display names of the models, by id: the name a log gave, or the one learned for a number.
    fn model_names(&self) -> Result<HashMap<i64, String>> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT id, COALESCE(name, raw) FROM models")?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    fn agy_model_numbers(&self) -> Result<BTreeMap<u64, String>> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT raw, name FROM models WHERE name IS NOT NULL")?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        let mut out = BTreeMap::new();
        for row in rows {
            let (raw, name) = row?;
            if let Some(n) = raw
                .strip_prefix(AGY_MODEL_PREFIX)
                .and_then(|n| n.parse::<u64>().ok())
            {
                out.insert(n, name);
            }
        }
        Ok(out)
    }
}

/// Keeps an unreadable ledger beside the new one, for inspection.
fn set_aside(path: &Path) -> Result<()> {
    let stamp = Utc::now().format("%Y%m%dT%H%M%S");
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| FILE_NAME.to_string());
    let aside = path.with_file_name(format!("{name}.unreadable-{stamp}"));
    if path.exists() {
        fs::rename(path, &aside)
            .with_context(|| format!("could not move the unreadable {} aside", path.display()))?;
    }
    for suffix in ["-wal", "-shm"] {
        let side = PathBuf::from(format!("{}{suffix}", path.display()));
        if side.exists() {
            let _ = fs::rename(&side, PathBuf::from(format!("{}{suffix}", aside.display())));
        }
    }
    Ok(())
}

/// After a failed read: a damaged ledger is moved aside so the next reading starts a new one.
fn note_failure(err: &anyhow::Error) {
    if err
        .downcast_ref::<rusqlite::Error>()
        .is_some_and(is_damage)
    {
        let _ = set_aside(&path());
    }
}

fn root_key(root: &Path) -> String {
    root.to_string_lossy().into_owned()
}

fn int(v: u64) -> i64 {
    i64::try_from(v).unwrap_or(i64::MAX)
}

fn uint(v: i64) -> u64 {
    u64::try_from(v).unwrap_or(0)
}

/// FNV-1a, 64 bits: a short key that stays the same across builds and platforms.
fn fnv64(s: &str) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in s.as_bytes() {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/* -------------------------------------------------------------- scanning */

#[derive(Debug, Clone)]
struct Found {
    path: PathBuf,
    size: u64,
    mtime_ns: i64,
    inode: u64,
    recent: bool,
}

#[derive(Debug, Clone)]
struct Known {
    id: i64,
    path: String,
    size: u64,
    mtime_ns: i64,
    inode: u64,
    parsed_to: u64,
    state: Option<String>,
    present: bool,
}

struct Job {
    found: Found,
    known: Option<Known>,
    from: u64,
    state: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
struct Row {
    key: String,
    ts: i64,
    model: String,
    input: u64,
    output: u64,
    cache_read: u64,
    cache_write: u64,
    cache_write_1h: u64,
    reasoning: u64,
    session: Option<String>,
    project: Option<String>,
}

#[derive(Default)]
struct Parsed {
    rows: Vec<Row>,
    /// Byte offset parsing reached: a line still being written waits for the next reading
    end: u64,
    state: Option<String>,
    /// Codex: the newest rate-limit reading in the part read (time, readings)
    rate_limits: Option<(i64, String)>,
    /// Antigravity: model numbers named for the first time
    learned: Vec<(u64, String)>,
    /// Antigravity: the conversation was read whole, so its stored turns are replaced
    replace: bool,
}

/// What a sync did.
#[derive(Debug, Default, Clone, Serialize)]
pub struct SyncStats {
    pub files: usize,
    pub parsed: usize,
    pub bytes: u64,
    pub rows: usize,
    /// Whether the folder holds a log file new enough to have turns in the 30-day window
    #[serde(skip)]
    pub recent: bool,
}

#[cfg(unix)]
fn inode_of(meta: &fs::Metadata) -> u64 {
    use std::os::unix::fs::MetadataExt;
    meta.ino()
}

#[cfg(not(unix))]
fn inode_of(_meta: &fs::Metadata) -> u64 {
    0
}

/// Every `*.jsonl` under `dir`, walked as the direct scan walks it.
fn walk_jsonl(dir: &Path, cutoff: SystemTime, out: &mut Vec<Found>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            walk_jsonl(&path, cutoff, out);
        } else if path.extension().and_then(|s| s.to_str()) == Some("jsonl") {
            let Ok(meta) = fs::metadata(&path) else {
                continue;
            };
            let modified = meta.modified().ok();
            out.push(Found {
                size: meta.len(),
                mtime_ns: modified.map(ns_since_epoch).unwrap_or(0),
                inode: inode_of(&meta),
                recent: modified.map_or(true, |m| m >= cutoff),
                path,
            });
        }
    }
}

/// Grok Build's session usage files: `<sessions>/<cwd folder>/<session id>/usage.json`.
fn walk_grok(dir: &Path, cutoff: SystemTime, out: &mut Vec<Found>) {
    for (path, meta) in grok::usage_files(dir) {
        let modified = meta.modified().ok();
        out.push(Found {
            size: meta.len(),
            mtime_ns: modified.map(ns_since_epoch).unwrap_or(0),
            inode: inode_of(&meta),
            recent: modified.map_or(true, |m| m >= cutoff),
            path,
        });
    }
}

/// Antigravity's conversation files. One still being written keeps its newest rows in the
/// write-ahead log beside it, so that file counts towards "has this changed" when it holds any.
/// (An empty one is touched by every reader that opens the conversation, readers included.)
fn walk_agy(dir: &Path, cutoff: SystemTime, out: &mut Vec<Found>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) != Some("db") {
            continue;
        }
        let Ok(meta) = fs::metadata(&path) else {
            continue;
        };
        let mut modified = meta.modified().unwrap_or(UNIX_EPOCH);
        let mut size = meta.len();
        if let Ok(wal) = fs::metadata(path.with_extension("db-wal")) {
            if wal.len() > 0 {
                modified = modified.max(wal.modified().unwrap_or(UNIX_EPOCH));
                size += wal.len();
            }
        }
        out.push(Found {
            size,
            mtime_ns: ns_since_epoch(modified),
            inode: inode_of(&meta),
            recent: modified >= cutoff,
            path,
        });
    }
}

/// Calls `f` with each complete line from byte `from` on, and returns where reading stopped. A
/// last line with no newline yet is taken only if it already parses as JSON; otherwise its writer
/// is still busy and it waits for the next reading. A line that is not valid UTF-8 is skipped.
fn read_lines(path: &Path, from: u64, mut f: impl FnMut(&str)) -> io::Result<u64> {
    let mut file = File::open(path)?;
    file.seek(SeekFrom::Start(from))?;
    let mut reader = BufReader::with_capacity(256 * 1024, file);
    let mut buf: Vec<u8> = Vec::with_capacity(64 * 1024);
    let mut pos = from;
    loop {
        buf.clear();
        let n = reader.read_until(b'\n', &mut buf)?;
        if n == 0 {
            break;
        }
        if buf.last() != Some(&b'\n')
            && serde_json::from_slice::<serde::de::IgnoredAny>(&buf).is_err()
        {
            break;
        }
        pos += n as u64;
        let mut end = buf.len();
        while end > 0 && matches!(buf[end - 1], b'\n' | b'\r') {
            end -= 1;
        }
        if let Ok(text) = std::str::from_utf8(&buf[..end]) {
            f(text);
        }
    }
    Ok(pos)
}

/// Of two copies of one turn, whether `new` should replace `old`: the copy with the most output
/// wins (a message streamed in parts), then the latest. An exact repeat keeps the first, so a
/// turn copied into a resumed session stays with the session it was first logged in.
fn replaces(new: &Row, old: &Row) -> bool {
    new.output > old.output || (new.output == old.output && new.ts > old.ts)
}

/* Claude Code */

#[derive(Deserialize)]
struct ClaudeLine {
    #[serde(default)]
    timestamp: Option<Value>,
    #[serde(default)]
    message: Option<ClaudeMessage>,
    #[serde(default, rename = "requestId")]
    request_id: Option<Value>,
    #[serde(default, rename = "sessionId")]
    session_id: Option<Value>,
    #[serde(default)]
    cwd: Option<Value>,
}

/// Only these fields of a message are read; its content is skipped unparsed.
#[derive(Deserialize)]
struct ClaudeMessage {
    #[serde(default)]
    id: Option<Value>,
    #[serde(default)]
    model: Option<Value>,
    #[serde(default)]
    usage: Option<Value>,
}

/// One assistant turn from a Claude Code log line, read by the same rules as the direct scan
/// (`scan_turns` in the Claude provider). The key is None when the line has neither a message
/// id nor a request id.
fn claude_row(line: &str) -> Option<(Option<String>, Row)> {
    let parsed: ClaudeLine = match serde_json::from_str(line) {
        Ok(p) => p,
        Err(_) => {
            // Whatever the quick reader rejects goes through the general one, so the two
            // readers always agree with the direct scan.
            let v: Value = serde_json::from_str(line).ok()?;
            let msg = v.get("message")?;
            ClaudeLine {
                timestamp: v.get("timestamp").cloned(),
                message: Some(ClaudeMessage {
                    id: msg.get("id").cloned(),
                    model: msg.get("model").cloned(),
                    usage: msg.get("usage").cloned(),
                }),
                request_id: v.get("requestId").cloned(),
                session_id: v.get("sessionId").cloned(),
                cwd: v.get("cwd").cloned(),
            }
        }
    };
    let msg = parsed.message?;
    let usage = msg.usage?;
    let ts = parsed
        .timestamp
        .as_ref()
        .and_then(|t| t.as_str())
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())?
        .with_timezone(&Utc);
    let count = |k: &str| usage.get(k).and_then(|x| x.as_u64()).unwrap_or(0);
    let input = count("input_tokens");
    let output = count("output_tokens");
    let cache_read = count("cache_read_input_tokens");
    let cache_write = count("cache_creation_input_tokens");
    let cache_write_1h = usage
        .get("cache_creation")
        .and_then(|c| c.get("ephemeral_1h_input_tokens"))
        .and_then(|x| x.as_u64())
        .unwrap_or(0);
    if input == 0 && output == 0 && cache_read == 0 && cache_write == 0 {
        return None;
    }
    let text = |v: &Option<Value>| {
        v.as_ref()
            .and_then(|x| x.as_str())
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    let key = msg
        .id
        .as_ref()
        .and_then(|id| id.as_str())
        .or_else(|| parsed.request_id.as_ref().and_then(|id| id.as_str()))
        .map(str::to_string);
    Some((
        key,
        Row {
            key: String::new(),
            ts: ceil_us(ts),
            model: msg
                .model
                .as_ref()
                .and_then(|m| m.as_str())
                .unwrap_or("claude-sonnet")
                .to_string(),
            input,
            output,
            cache_read,
            cache_write,
            cache_write_1h,
            reasoning: 0,
            session: text(&parsed.session_id),
            project: text(&parsed.cwd),
        },
    ))
}

fn parse_claude_file(path: &Path, from: u64) -> io::Result<Parsed> {
    let mut rows: Vec<Row> = Vec::new();
    let mut index: HashMap<String, usize> = HashMap::new();
    let file = path.display().to_string();
    let end = read_lines(path, from, |line| {
        if !line.contains("\"usage\"") {
            return;
        }
        let Some((key, mut row)) = claude_row(line) else {
            return;
        };
        // A turn with neither id is keyed by what it holds, so reading its file again finds it.
        row.key = key.unwrap_or_else(|| {
            let content = format!(
                "{file}|{}|{}|{}|{}|{}",
                row.ts, row.input, row.output, row.cache_read, row.cache_write
            );
            format!("anon:{:016x}", fnv64(&content))
        });
        match index.get(&row.key) {
            Some(&i) => {
                if replaces(&row, &rows[i]) {
                    rows[i] = row;
                }
            }
            None => {
                index.insert(row.key.clone(), rows.len());
                rows.push(row);
            }
        }
    })?;
    Ok(Parsed {
        rows,
        end,
        ..Parsed::default()
    })
}

/* Codex */

/// What reading a Codex log needs to carry from one part of a file to the next.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct CodexState {
    model: String,
    /// Running totals (input, cached, output, reasoning) for logs that only report those
    prev: [u64; 4],
    session: Option<String>,
    cwd: Option<String>,
    rate_limits_ts: Option<i64>,
}

impl Default for CodexState {
    fn default() -> Self {
        CodexState {
            model: "gpt-5-codex".to_string(),
            prev: [0; 4],
            session: None,
            cwd: None,
            rate_limits_ts: None,
        }
    }
}

/// The newest rate-limit reading of a Codex log, as stored: percentages and reset times.
#[derive(Serialize, Deserialize)]
struct StoredLimits {
    buckets: Vec<QuotaBucket>,
    credits: Option<CreditBalance>,
}

/// Reads a Codex rollout from byte `from`, by the rules of `scan_codex_sessions` in the Codex
/// provider, except that no event is skipped for its age: the ledger keeps every turn.
fn parse_codex_file(path: &Path, from: u64, state: Option<&str>, now_us: i64) -> io::Result<Parsed> {
    let mut st: CodexState = state
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or_default();
    let stem = path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut rows: Vec<Row> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut rate_limits = None;
    let end = read_lines(path, from, |line| {
        if !line.contains("token_count")
            && !line.contains("rate_limits")
            && !line.contains("turn_context")
            && !line.contains("session_meta")
        {
            return;
        }
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            return;
        };
        let ts_text = v.get("timestamp").and_then(|t| t.as_str());
        let ts = ts_text
            .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
            .map(|dt| dt.with_timezone(&Utc));
        let payload = v.get("payload").unwrap_or(&v);
        let event_type = payload
            .get("type")
            .or_else(|| v.get("type"))
            .and_then(|t| t.as_str())
            .unwrap_or("");

        if event_type == "turn_context" || event_type == "session_meta" {
            if let Some(m) = payload
                .get("model")
                .or_else(|| payload.get("model_name"))
                .and_then(|x| x.as_str())
            {
                if !m.is_empty() {
                    st.model = m.to_string();
                }
            }
            if event_type == "session_meta" && st.session.is_none() {
                st.session = payload
                    .get("id")
                    .or_else(|| payload.get("session_id"))
                    .and_then(|x| x.as_str())
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
            }
            if let Some(cwd) = payload
                .get("cwd")
                .and_then(|x| x.as_str())
                .filter(|s| !s.is_empty())
            {
                st.cwd = Some(cwd.to_string());
            }
        }

        if let Some(rl) = payload.get("rate_limits").or_else(|| v.get("rate_limits")) {
            if !rl.is_null() {
                let event_us = ts.map(ceil_us).unwrap_or(now_us);
                if st.rate_limits_ts.map_or(true, |prev| event_us >= prev) {
                    let (buckets, credits, _) =
                        codex::parse_codex_rate_limits_value(rl, "codex-session-log");
                    if !buckets.is_empty() {
                        st.rate_limits_ts = Some(event_us);
                        rate_limits = serde_json::to_string(&StoredLimits { buckets, credits })
                            .ok()
                            .map(|j| (event_us, j));
                    }
                }
            }
        }

        if event_type != "token_count" {
            return;
        }
        let Some(event_ts) = ts else {
            return;
        };
        let info = payload.get("info").unwrap_or(payload);
        let count = |node: &Value, k: &str| node.get(k).and_then(|x| x.as_u64()).unwrap_or(0);
        let (inp, cached, out_tok, reasoning) = if let Some(last) = info.get("last_token_usage") {
            let total_in = count(last, "input_tokens");
            let cached_in = count(last, "cached_input_tokens");
            (
                total_in.saturating_sub(cached_in),
                cached_in,
                count(last, "output_tokens"),
                count(last, "reasoning_output_tokens"),
            )
        } else if let Some(tot) = info.get("total_token_usage") {
            let now = [
                count(tot, "input_tokens"),
                count(tot, "cached_input_tokens"),
                count(tot, "output_tokens"),
                count(tot, "reasoning_output_tokens"),
            ];
            let d: Vec<u64> = (0..4).map(|i| now[i].saturating_sub(st.prev[i])).collect();
            st.prev = now;
            (d[0].saturating_sub(d[1]), d[1], d[2], d[3])
        } else {
            return;
        };
        if inp == 0 && cached == 0 && out_tok == 0 {
            return;
        }
        let running = info
            .get("total_token_usage")
            .and_then(|t| t.get("total_tokens"))
            .and_then(|x| x.as_u64())
            .map_or_else(|| "-".to_string(), |t| t.to_string());
        let content = format!(
            "{stem}|{}|{running}|{inp}|{cached}|{out_tok}|{reasoning}",
            ts_text.unwrap_or("")
        );
        // Some Codex versions log the same event twice in a row.
        if !seen.insert(content.clone()) {
            return;
        }
        rows.push(Row {
            key: format!("{:016x}", fnv64(&content)),
            ts: ceil_us(event_ts),
            model: st.model.clone(),
            input: inp,
            output: out_tok,
            cache_read: cached,
            cache_write: 0,
            cache_write_1h: 0,
            reasoning,
            session: st.session.clone(),
            project: st.cwd.clone(),
        });
    })?;
    Ok(Parsed {
        rows,
        end,
        state: serde_json::to_string(&st).ok(),
        rate_limits,
        ..Parsed::default()
    })
}

/* Antigravity */

fn parse_agy_file(found: &Found, models: &BTreeMap<u64, String>) -> Option<Parsed> {
    let mtime_secs = found.mtime_ns.div_euclid(1_000_000_000);
    let conv = agy_usage::read_for_ledger(&found.path, mtime_secs, models)?;
    let stem = found
        .path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let rows = conv
        .turns
        .iter()
        .enumerate()
        .map(|(i, &(ts, model, input, output, cache_read, reasoning))| Row {
            key: format!("{stem}#{i}"),
            ts: ts.saturating_mul(1_000_000),
            model: format!("{AGY_MODEL_PREFIX}{model}"),
            input,
            output,
            cache_read,
            cache_write: 0,
            cache_write_1h: 0,
            reasoning,
            session: Some(stem.clone()),
            project: conv.workspace.clone(),
        })
        .collect();
    Some(Parsed {
        rows,
        end: found.size,
        learned: conv.learned,
        replace: true,
        ..Parsed::default()
    })
}

/* Grok Build */

/// What `files.state` holds for a Grok Build usage file that is not in the form drawdown knows.
const GROK_UNREADABLE: &str = "unreadable";

fn parse_grok_file(found: &Found) -> Option<Parsed> {
    let mtime = UNIX_EPOCH + Duration::from_nanos(u64::try_from(found.mtime_ns).unwrap_or(0));
    match grok::read_session(&found.path, mtime) {
        Ok(s) => Some(Parsed {
            rows: s
                .turns
                .into_iter()
                .map(|t| Row {
                    key: t.key,
                    ts: ceil_us(t.ts),
                    model: t.model,
                    input: t.input,
                    output: t.output,
                    cache_read: t.cache_read,
                    cache_write: t.cache_write,
                    cache_write_1h: 0,
                    reasoning: t.reasoning,
                    session: s.session.clone(),
                    project: s.project.clone(),
                })
                .collect(),
            end: found.size,
            replace: true,
            ..Parsed::default()
        }),
        // Noted, so it is not read again until it changes; turns stored from it stay.
        Err(grok::ReadError::Unexpected) => Some(Parsed {
            end: found.size,
            state: Some(GROK_UNREADABLE.to_string()),
            ..Parsed::default()
        }),
        // Gone or being replaced: tried again at the next reading.
        Err(grok::ReadError::Io) => None,
    }
}

/// Parses each job on a small pool of threads; results come back in job order. A job that
/// could not be read gives None and is tried again at the next reading.
fn parse_all(provider: Provider, jobs: &[Job], models: &BTreeMap<u64, String>) -> Vec<Option<Parsed>> {
    let n = jobs.len();
    if n == 0 {
        return Vec::new();
    }
    let now_us = ceil_us(Utc::now());
    let parse_one = |job: &Job| -> Option<Parsed> {
        match provider {
            Provider::Claude => parse_claude_file(&job.found.path, job.from).ok(),
            Provider::Codex => {
                parse_codex_file(&job.found.path, job.from, job.state.as_deref(), now_us).ok()
            }
            Provider::Agy => parse_agy_file(&job.found, models),
            Provider::Grok => parse_grok_file(&job.found),
            // Raw log sources are read by `sync_source`.
            Provider::Api | Provider::Local => None,
        }
    };
    let threads = std::thread::available_parallelism()
        .map(|t| t.get())
        .unwrap_or(4)
        .clamp(1, 8)
        .min(n);
    if threads == 1 {
        return jobs.iter().map(parse_one).collect();
    }
    let next = AtomicUsize::new(0);
    let mut out: Vec<Option<Parsed>> = (0..n).map(|_| None).collect();
    std::thread::scope(|s| {
        let workers: Vec<_> = (0..threads)
            .map(|_| {
                s.spawn(|| {
                    let mut done = Vec::new();
                    loop {
                        let i = next.fetch_add(1, Ordering::Relaxed);
                        if i >= n {
                            break;
                        }
                        done.push((i, parse_one(&jobs[i])));
                    }
                    done
                })
            })
            .collect();
        for w in workers {
            for (i, p) in w.join().unwrap_or_default() {
                out[i] = p;
            }
        }
    });
    out
}

const UPSERT_TURN: &str = "
INSERT INTO turns (root_id, key, ts, model_id, input, output, cache_read, cache_write,
                   cache_write_1h, reasoning, session_id, folder_id, file_id)
VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
ON CONFLICT (root_id, key) DO UPDATE SET
    ts = excluded.ts, model_id = excluded.model_id, input = excluded.input,
    output = excluded.output, cache_read = excluded.cache_read,
    cache_write = excluded.cache_write, cache_write_1h = excluded.cache_write_1h,
    reasoning = excluded.reasoning, session_id = excluded.session_id,
    folder_id = excluded.folder_id, file_id = excluded.file_id
WHERE excluded.output > turns.output
   OR (excluded.output = turns.output AND excluded.ts > turns.ts)";

/// An Antigravity step read again: the new reading replaces the stored one.
const REPLACE_TURN: &str = "
INSERT INTO turns (root_id, key, ts, model_id, input, output, cache_read, cache_write,
                   cache_write_1h, reasoning, session_id, folder_id, file_id)
VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
ON CONFLICT (root_id, key) DO UPDATE SET
    ts = excluded.ts, model_id = excluded.model_id, input = excluded.input,
    output = excluded.output, cache_read = excluded.cache_read,
    cache_write = excluded.cache_write, cache_write_1h = excluded.cache_write_1h,
    reasoning = excluded.reasoning, session_id = excluded.session_id,
    folder_id = excluded.folder_id, file_id = excluded.file_id";

/// A turn as stored, apart from its key and file: time, model, counts, session, folder.
type StoredTurn = (i64, i64, [i64; 6], Option<i64>, Option<i64>);

/// Small lookup tables (models, folders, sessions): the id for a name, adding it when new.
#[derive(Clone, Copy)]
enum Names {
    Models,
    Folders,
    Sessions,
}

impl Names {
    fn sql(self) -> (&'static str, &'static str) {
        match self {
            Names::Models => (
                "SELECT id FROM models WHERE raw = ?1",
                "INSERT INTO models (raw) VALUES (?1)",
            ),
            Names::Folders => (
                "SELECT id FROM folders WHERE path = ?1",
                "INSERT INTO folders (path) VALUES (?1)",
            ),
            Names::Sessions => (
                "SELECT id FROM sessions WHERE name = ?1",
                "INSERT INTO sessions (name) VALUES (?1)",
            ),
        }
    }
}

fn intern(
    conn: &Connection,
    cache: &mut HashMap<String, i64>,
    table: Names,
    name: &str,
) -> rusqlite::Result<i64> {
    if let Some(&id) = cache.get(name) {
        return Ok(id);
    }
    let (select, insert) = table.sql();
    let id = match conn
        .prepare_cached(select)?
        .query_row([name], |r| r.get(0))
        .optional()?
    {
        Some(id) => id,
        None => {
            conn.prepare_cached(insert)?.execute([name])?;
            conn.last_insert_rowid()
        }
    };
    cache.insert(name.to_string(), id);
    Ok(id)
}

/// A parsed turn as it is stored, with its model, session and folder as ids.
fn stored_form(
    conn: &Connection,
    row: &Row,
    models: &mut HashMap<String, i64>,
    sessions: &mut HashMap<String, i64>,
    folders: &mut HashMap<String, i64>,
) -> rusqlite::Result<StoredTurn> {
    let model_id = intern(conn, models, Names::Models, &row.model)?;
    let session_id = row
        .session
        .as_deref()
        .map(|s| intern(conn, sessions, Names::Sessions, s))
        .transpose()?;
    let folder_id = row
        .project
        .as_deref()
        .map(|p| intern(conn, folders, Names::Folders, p))
        .transpose()?;
    let counts = [
        int(row.input),
        int(row.output),
        int(row.cache_read),
        int(row.cache_write),
        int(row.cache_write_1h),
        int(row.reasoning),
    ];
    Ok((row.ts, model_id, counts, session_id, folder_id))
}

impl Ledger {
    /// Brings the ledger up to date with the logs under `root`: new files are read whole,
    /// grown ones from where the last reading stopped, shrunk or replaced ones again from the
    /// start. Turns from files that have since been deleted stay.
    pub fn sync(&mut self, provider: Provider, root: &Path) -> Result<SyncStats> {
        let cutoff = recent_cutoff();
        let mut found = Vec::new();
        match provider {
            Provider::Claude | Provider::Codex => walk_jsonl(root, cutoff, &mut found),
            Provider::Agy => walk_agy(root, cutoff, &mut found),
            Provider::Grok => walk_grok(root, cutoff, &mut found),
            // Raw log sources are read by `sync_source`.
            Provider::Api | Provider::Local => {}
        }
        let mut stats = SyncStats {
            files: found.len(),
            recent: match provider {
                Provider::Agy => root.is_dir(),
                _ => found.iter().any(|f| f.recent),
            },
            ..SyncStats::default()
        };
        let root_id = self.ensure_root(provider, root)?;
        let known = self.known_files(root_id)?;

        let mut jobs: Vec<Job> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        let mut back: Vec<i64> = Vec::new();
        for f in found {
            let key = f.path.to_string_lossy().into_owned();
            let k = known.get(&key).cloned();
            seen.insert(key);
            match k {
                Some(k) if k.size == f.size && k.mtime_ns == f.mtime_ns && k.inode == f.inode => {
                    if !k.present {
                        back.push(k.id);
                    }
                }
                // Grown in place: read on from where the last reading stopped. (Antigravity's
                // and Grok Build's files change in place, so they are always read whole.)
                Some(k)
                    if provider != Provider::Agy
                        && provider != Provider::Grok
                        && k.inode == f.inode
                        && f.size >= k.parsed_to
                        && (provider != Provider::Codex || k.state.is_some() || k.parsed_to == 0) =>
                {
                    jobs.push(Job {
                        from: k.parsed_to,
                        state: k.state.clone(),
                        known: Some(k),
                        found: f,
                    });
                }
                // New, shrunk or replaced: read from the start.
                k => jobs.push(Job {
                    from: 0,
                    state: None,
                    known: k,
                    found: f,
                }),
            }
        }
        let gone: Vec<i64> = known
            .values()
            .filter(|k| k.present && !seen.contains(&k.path))
            .map(|k| k.id)
            .collect();
        if jobs.is_empty() && gone.is_empty() && back.is_empty() {
            return Ok(stats);
        }
        // Oldest first: of two exact copies of a turn, the one first logged keeps it.
        jobs.sort_by_key(|j| j.found.mtime_ns);
        let models = if provider == Provider::Agy {
            self.agy_model_numbers()?
        } else {
            BTreeMap::new()
        };
        let parsed = parse_all(provider, &jobs, &models);
        stats.parsed = parsed.iter().filter(|p| p.is_some()).count();
        stats.bytes = jobs
            .iter()
            .zip(&parsed)
            .filter_map(|(j, p)| p.as_ref().map(|p| p.end.saturating_sub(j.from)))
            .sum();
        stats.rows = self.apply(root_id, &jobs, parsed, &gone, &back)?;
        Ok(stats)
    }

    fn known_files(&self, root_id: i64) -> Result<HashMap<String, Known>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT id, path, size, mtime_ns, inode, parsed_to, state, present FROM files WHERE root_id = ?1",
        )?;
        let rows = stmt.query_map([root_id], |r| {
            Ok(Known {
                id: r.get(0)?,
                path: r.get(1)?,
                size: uint(r.get(2)?),
                mtime_ns: r.get(3)?,
                inode: uint(r.get(4)?),
                parsed_to: uint(r.get(5)?),
                state: r.get(6)?,
                present: r.get::<_, i64>(7)? != 0,
            })
        })?;
        let mut out = HashMap::new();
        for k in rows {
            let k = k?;
            out.insert(k.path.clone(), k);
        }
        Ok(out)
    }

    /// Writes one sync's results in a single transaction. A file another drawdown process
    /// recorded in the meantime is left to it.
    fn apply(
        &mut self,
        root_id: i64,
        jobs: &[Job],
        parsed: Vec<Option<Parsed>>,
        gone: &[i64],
        back: &[i64],
    ) -> Result<usize> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut written = 0usize;
        let mut earliest: Option<i64> = None;
        let mut model_ids = HashMap::new();
        let mut folder_ids = HashMap::new();
        let mut session_ids = HashMap::new();
        {
            let mut grown = tx.prepare_cached(
                "UPDATE files SET size = ?1, mtime_ns = ?2, parsed_to = ?3, state = ?4, present = 1,
                     rate_limits_ts = COALESCE(?5, rate_limits_ts), rate_limits = COALESCE(?6, rate_limits)
                 WHERE id = ?7 AND parsed_to = ?8 AND size = ?9 AND mtime_ns = ?10 AND inode = ?11",
            )?;
            let mut reread = tx.prepare_cached(
                "UPDATE files SET size = ?1, mtime_ns = ?2, inode = ?3, parsed_to = ?4, state = ?5,
                     present = 1, rate_limits_ts = ?6, rate_limits = ?7
                 WHERE id = ?8 AND parsed_to = ?9 AND size = ?10 AND mtime_ns = ?11 AND inode = ?12",
            )?;
            let mut insert_file = tx.prepare_cached(
                "INSERT INTO files (root_id, path, size, mtime_ns, inode, parsed_to, state, present,
                                    rate_limits_ts, rate_limits)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 1, ?8, ?9)
                 ON CONFLICT (path) DO NOTHING",
            )?;
            let mut upsert = tx.prepare_cached(UPSERT_TURN)?;
            let mut replace = tx.prepare_cached(REPLACE_TURN)?;
            let mut file_rows = tx.prepare_cached(
                "SELECT key, ts, model_id, input, output, cache_read, cache_write, cache_write_1h,
                        reasoning, session_id, folder_id
                 FROM turns WHERE file_id = ?1",
            )?;
            let mut drop_row = tx.prepare_cached("DELETE FROM turns WHERE root_id = ?1 AND key = ?2")?;
            let mut name_model = tx.prepare_cached(
                "INSERT INTO models (raw, name) VALUES (?1, ?2)
                 ON CONFLICT (raw) DO UPDATE SET name = COALESCE(models.name, excluded.name)",
            )?;
            // Rows to write: (time, job, row, file, replaces the stored row)
            let mut pending: Vec<(i64, usize, usize, i64, bool)> = Vec::new();
            for (j, (job, p)) in jobs.iter().zip(&parsed).enumerate() {
                let Some(p) = p else {
                    continue;
                };
                let f = &job.found;
                let (rl_ts, rl) = match &p.rate_limits {
                    Some((ts, json)) => (Some(*ts), Some(json.as_str())),
                    None => (None, None),
                };
                let file_id = match &job.known {
                    Some(k) => {
                        let changed = if job.from > 0 {
                            grown.execute(params![
                                int(f.size), f.mtime_ns, int(p.end), p.state, rl_ts, rl,
                                k.id, int(k.parsed_to), int(k.size), k.mtime_ns, int(k.inode)
                            ])?
                        } else {
                            reread.execute(params![
                                int(f.size), f.mtime_ns, int(f.inode), int(p.end), p.state, rl_ts, rl,
                                k.id, int(k.parsed_to), int(k.size), k.mtime_ns, int(k.inode)
                            ])?
                        };
                        if changed == 0 {
                            continue;
                        }
                        k.id
                    }
                    None => {
                        let added = insert_file.execute(params![
                            root_id,
                            f.path.to_string_lossy(),
                            int(f.size),
                            f.mtime_ns,
                            int(f.inode),
                            int(p.end),
                            p.state,
                            rl_ts,
                            rl
                        ])?;
                        if added == 0 {
                            continue;
                        }
                        tx.last_insert_rowid()
                    }
                };
                for (number, name) in &p.learned {
                    name_model.execute(params![format!("{AGY_MODEL_PREFIX}{number}"), name])?;
                }
                if !p.replace {
                    pending.extend((0..p.rows.len()).map(|i| (p.rows[i].ts, j, i, file_id, false)));
                    continue;
                }
                // A conversation read again: keep the steps that are unchanged, write those that
                // changed or are new, and drop those no longer in it.
                let mut stored: HashMap<String, StoredTurn> = HashMap::new();
                {
                    let rows = file_rows.query_map([file_id], |r| {
                        let mut counts = [0i64; 6];
                        for (k, c) in counts.iter_mut().enumerate() {
                            *c = r.get(3 + k)?;
                        }
                        Ok((
                            r.get::<_, String>(0)?,
                            (r.get(1)?, r.get(2)?, counts, r.get(9)?, r.get(10)?),
                        ))
                    })?;
                    for row in rows {
                        let (k, v) = row?;
                        stored.insert(k, v);
                    }
                }
                for (i, row) in p.rows.iter().enumerate() {
                    let now = stored_form(&tx, row, &mut model_ids, &mut session_ids, &mut folder_ids)?;
                    match stored.remove(&row.key) {
                        Some(old) if old == now => {}
                        old => {
                            if let Some(old) = old {
                                earliest = Some(earliest.map_or(old.0, |e| e.min(old.0)));
                            }
                            pending.push((row.ts, j, i, file_id, true));
                        }
                    }
                }
                for (key, old) in stored {
                    earliest = Some(earliest.map_or(old.0, |e| e.min(old.0)));
                    drop_row.execute(params![root_id, key])?;
                }
            }
            // Oldest first, so the time index fills in order and a window reads as one stretch.
            // The sort is stable: of two copies with the same time, the older file's goes first.
            pending.sort_by_key(|x| x.0);
            for (ts, j, i, file_id, replaces_stored) in pending {
                let Some(row) = parsed[j].as_ref().map(|p| &p.rows[i]) else {
                    continue;
                };
                let (_, model_id, c, session_id, folder_id) =
                    stored_form(&tx, row, &mut model_ids, &mut session_ids, &mut folder_ids)?;
                let stmt = if replaces_stored { &mut replace } else { &mut upsert };
                let changed = stmt.execute(params![
                    root_id, row.key, ts, model_id, c[0], c[1], c[2], c[3], c[4], c[5], session_id,
                    folder_id, file_id
                ])?;
                if changed > 0 {
                    earliest = Some(earliest.map_or(ts, |e| e.min(ts)));
                    written += 1;
                }
            }
            let mut mark = tx.prepare_cached("UPDATE files SET present = ?1 WHERE id = ?2")?;
            for id in gone {
                mark.execute(params![0, id])?;
            }
            for id in back {
                mark.execute(params![1, id])?;
            }
        }
        if let Some(ts) = earliest {
            // A row replaced by a later copy of the same turn was at most a day older.
            forget_months_from(&tx, ts.saturating_sub(US_PER_DAY))?;
        }
        if written >= COMPACT_AFTER_ROWS {
            tx.execute(
                "INSERT INTO meta (key, value) VALUES ('compact', '1')
                 ON CONFLICT (key) DO UPDATE SET value = excluded.value",
                [],
            )?;
        }
        tx.commit()?;
        Ok(written)
    }

    /// After a large build, rewrites the file once so each index lies in order on disk: a
    /// window of turns is then one contiguous read, even when the file is not in memory. Takes
    /// about a second for a year of heavy use.
    pub fn compact_if_due(&mut self) -> Result<()> {
        let due: Option<String> = self
            .conn
            .query_row("SELECT value FROM meta WHERE key = 'compact'", [], |r| r.get(0))
            .optional()?;
        if due.is_some() {
            self.compact()?;
        }
        Ok(())
    }

    fn compact(&mut self) -> Result<()> {
        self.conn.execute_batch("VACUUM;")?;
        self.conn.execute("DELETE FROM meta WHERE key = 'compact'", [])?;
        // Give back the write-ahead log the rewrite went through.
        self.conn
            .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))?;
        Ok(())
    }
}

/// A sync that writes this many turns (the first reading, or a rebuild) is followed by a
/// compaction.
const COMPACT_AFTER_ROWS: usize = 20_000;

/// The monthly totals cached for past months no longer hold once a turn in or after the month
/// of `ts` is written. The month is the one the cache put `ts` in, from where its months began
/// (`month_starts`), so this needs no calendar. For an instant before every cached month, or a
/// cache that recorded no starts, it is the UTC month of 14 hours earlier, which is at or before
/// the local month in every time zone.
fn forget_months_from(conn: &Connection, ts: i64) -> rusqlite::Result<()> {
    let month = read_month_starts(conn)?
        .and_then(|starts| starts.iter().rev().find(|(_, s)| *s <= ts).map(|(m, _)| m.clone()))
        .unwrap_or_else(|| utc_month_key(ts.saturating_sub(14 * 3_600_000_000)));
    conn.execute(
        "UPDATE meta SET value = ?1 WHERE key = 'months_cached_before' AND value > ?1",
        [&month],
    )?;
    conn.execute("DELETE FROM month_totals WHERE month >= ?1", [&month])?;
    Ok(())
}

/* --------------------------------------------------------------- reading */

/// Token sums for one group of turns.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Sums {
    turns: u64,
    input: u64,
    output: u64,
    cache_read: u64,
    cache_write: u64,
    /// The one-hour part of cache writes, at most `cache_write` per turn
    cache_write_1h: u64,
    reasoning: u64,
}

impl Sums {
    /// Aggregate columns: turns, input, output, cache read, cache write, 1-hour cache write,
    /// reasoning, starting at column `at`.
    fn from_row(r: &rusqlite::Row, at: usize) -> rusqlite::Result<Sums> {
        let get = |i: usize| -> rusqlite::Result<u64> {
            Ok(uint(r.get::<_, Option<i64>>(at + i)?.unwrap_or(0)))
        };
        Ok(Sums {
            turns: get(0)?,
            input: get(1)?,
            output: get(2)?,
            cache_read: get(3)?,
            cache_write: get(4)?,
            cache_write_1h: get(5)?,
            reasoning: get(6)?,
        })
    }

    /// One turn's columns: input, output, cache read, cache write, 1-hour cache write,
    /// reasoning, starting at column `at`.
    fn turn(r: &rusqlite::Row, at: usize) -> rusqlite::Result<Sums> {
        let get = |i: usize| -> rusqlite::Result<u64> { Ok(uint(r.get::<_, i64>(at + i)?)) };
        let cache_write = get(3)?;
        Ok(Sums {
            turns: 1,
            input: get(0)?,
            output: get(1)?,
            cache_read: get(2)?,
            cache_write,
            cache_write_1h: get(4)?.min(cache_write),
            reasoning: get(5)?,
        })
    }

    fn add(&mut self, o: &Sums) {
        self.turns = self.turns.saturating_add(o.turns);
        self.input = self.input.saturating_add(o.input);
        self.output = self.output.saturating_add(o.output);
        self.cache_read = self.cache_read.saturating_add(o.cache_read);
        self.cache_write = self.cache_write.saturating_add(o.cache_write);
        self.cache_write_1h = self.cache_write_1h.saturating_add(o.cache_write_1h);
        self.reasoning = self.reasoning.saturating_add(o.reasoning);
    }

    fn total(&self) -> u64 {
        self.input
            .saturating_add(self.output)
            .saturating_add(self.cache_read)
            .saturating_add(self.cache_write)
    }

    /// Dollars at API rates, by the same rule as the direct scan: the price table's rates, plus
    /// the extra 0.75x input that a one-hour cache write costs over a five-minute one.
    fn usd(&self, model: &str) -> f64 {
        let price = lookup_price(model);
        price.estimate_usd(self.input, self.output, self.cache_read, self.cache_write)
            + self.cache_write_1h as f64 * price.input_per_mtok * 0.75 / 1_000_000.0
    }

    fn add_to(&self, tm: &mut TokenMetrics, usd: f64) {
        tm.input_tokens = tm.input_tokens.saturating_add(self.input);
        tm.output_tokens = tm.output_tokens.saturating_add(self.output);
        tm.cache_read_tokens = tm.cache_read_tokens.saturating_add(self.cache_read);
        tm.cache_write_tokens = tm.cache_write_tokens.saturating_add(self.cache_write);
        tm.reasoning_tokens = tm.reasoning_tokens.saturating_add(self.reasoning);
        tm.total_tokens = tm.total_tokens.saturating_add(self.total());
        tm.turns = tm.turns.saturating_add(self.turns);
        tm.estimated_api_value_usd += usd;
    }
}

const TURN_COLUMNS: &str = "input, output, cache_read, cache_write, cache_write_1h, reasoning";

pub fn merge_metrics(dst: &mut TokenMetrics, src: &TokenMetrics) {
    dst.input_tokens = dst.input_tokens.saturating_add(src.input_tokens);
    dst.output_tokens = dst.output_tokens.saturating_add(src.output_tokens);
    dst.cache_read_tokens = dst.cache_read_tokens.saturating_add(src.cache_read_tokens);
    dst.cache_write_tokens = dst.cache_write_tokens.saturating_add(src.cache_write_tokens);
    dst.reasoning_tokens = dst.reasoning_tokens.saturating_add(src.reasoning_tokens);
    dst.total_tokens = dst.total_tokens.saturating_add(src.total_tokens);
    dst.turns = dst.turns.saturating_add(src.turns);
    dst.estimated_api_value_usd += src.estimated_api_value_usd;
    crate::model::CostBasis::merge(&mut dst.cost, &src.cost);
}

/// Adds `src` into `dst`, window by window. `dst.source` is left as it is.
pub fn merge_usage(dst: &mut UsageSummary, src: &UsageSummary) {
    merge_metrics(&mut dst.today, &src.today);
    merge_metrics(&mut dst.last_7d, &src.last_7d);
    merge_metrics(&mut dst.month_to_date, &src.month_to_date);
    merge_metrics(&mut dst.last_30d, &src.last_30d);
    for (k, v) in &src.by_model_30d {
        merge_metrics(dst.by_model_30d.entry(k.clone()).or_default(), v);
    }
    for (k, v) in &src.by_day_30d {
        merge_metrics(dst.by_day_30d.entry(k.clone()).or_default(), v);
    }
}

/// Whether a summary holds any turn the direct scan would have read (in the 30-day window or
/// this month).
pub fn has_turns(u: &UsageSummary) -> bool {
    u.last_30d.turns > 0 || u.month_to_date.turns > 0
}

impl Ledger {
    /// The report's usage figures for turns logged under `root` in the given time ranges (all
    /// turns when `ranges` is empty), drawn exactly as the direct scan draws them.
    pub fn usage(
        &self,
        provider: Provider,
        root: &Path,
        ranges: &[TimeRange],
        w: &Window,
    ) -> Result<UsageSummary> {
        let mut summary = UsageSummary::default();
        let Some(root_id) = self.root_id(provider, root)? else {
            return Ok(summary);
        };
        let all = [TimeRange::ALL];
        let ranges = if ranges.is_empty() { &all[..] } else { ranges };
        // The direct Codex scan drops events older than 30 days before it counts month-to-date,
        // so on the 31st of a month its month-to-date starts at the 30-day cutoff. Kept, so the
        // ledger gives the same figures.
        let floor = if provider == Provider::Codex { w.c30 } else { w.lo };
        let cap = as_of().map_or(i64::MAX, |t| t.timestamp_micros().saturating_add(1));
        // (model, local day, in the last 7 days, in the last 30 days)
        let mut groups: HashMap<(i64, i32, bool, bool), Sums> = HashMap::new();
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT model_id, ts, {TURN_COLUMNS} FROM turns
             WHERE root_id = ?1 AND ts >= ?2 AND ts < ?3"
        ))?;
        for r in ranges {
            let lo = r.from.map_or(floor, |f| f.max(floor));
            let hi = r.to.unwrap_or(i64::MAX).min(cap);
            if lo >= hi {
                continue;
            }
            let mut rows = stmt.query(params![root_id, lo, hi])?;
            while let Some(row) = rows.next()? {
                let model: i64 = row.get(0)?;
                let ts: i64 = row.get(1)?;
                let key = (model, w.day_of(ts), ts >= w.c7, ts >= w.c30);
                groups.entry(key).or_default().add(&Sums::turn(row, 2)?);
            }
        }
        if groups.is_empty() {
            return Ok(summary);
        }
        let names = self.model_names()?;
        for ((model_id, day, in7, in30), s) in groups {
            let model = names.get(&model_id).cloned().unwrap_or_default();
            let usd = s.usd(&model);
            if in30 {
                s.add_to(&mut summary.last_30d, usd);
                s.add_to(summary.by_day_30d.entry(calendar::ymd(day)).or_default(), usd);
                s.add_to(summary.by_model_30d.entry(model).or_default(), usd);
            }
            if day >= w.month_first {
                s.add_to(&mut summary.month_to_date, usd);
            }
            if in7 {
                s.add_to(&mut summary.last_7d, usd);
            }
            if day >= w.today {
                s.add_to(&mut summary.today, usd);
            }
        }
        Ok(summary)
    }

    /// The newest rate-limit reading in a Codex log folder, from the files the direct scan
    /// would read (still on disk, changed in the last 31 days).
    fn latest_rate_limits(&self, root: &Path) -> Result<Option<(i64, StoredLimits)>> {
        let Some(root_id) = self.root_id(Provider::Codex, root)? else {
            return Ok(None);
        };
        let row: Option<(i64, String)> = self
            .conn
            .query_row(
                "SELECT rate_limits_ts, rate_limits FROM files
                 WHERE root_id = ?1 AND present = 1 AND mtime_ns >= ?2 AND rate_limits IS NOT NULL
                 ORDER BY rate_limits_ts DESC LIMIT 1",
                params![root_id, ns_since_epoch(recent_cutoff())],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        Ok(row.and_then(|(ts, json)| Some((ts, serde_json::from_str(&json).ok()?))))
    }
}

/* ------------------------------------------------- the providers' entry points */

fn with_ledger<T>(f: impl FnOnce(&mut Ledger) -> Result<T>) -> Option<T> {
    if !enabled() {
        return None;
    }
    let result = Ledger::open().and_then(|mut l| f(&mut l));
    match result {
        Ok(v) => Some(v),
        Err(e) => {
            note_failure(&e);
            None
        }
    }
}

/// One log folder's usage through the ledger: brings it up to date, then reads it. None when
/// the ledger is off or cannot be used; the caller then scans the logs directly.
pub fn root_usage(provider: Provider, root: &Path) -> Option<UsageSummary> {
    with_ledger(|l| {
        let sync = l.sync(provider, root)?;
        let mut usage = l.usage(provider, root, &[], &Window::at(reading_time()))?;
        usage.source = sync.recent.then(|| root.display().to_string());
        Ok(usage)
    })
}

/// A Grok Build sessions folder's usage through the ledger, and how many of its usage files are
/// present and how many of those were not in the form drawdown knows.
pub fn grok_usage(root: &Path) -> Option<(UsageSummary, grok::GrokFiles)> {
    with_ledger(|l| {
        let sync = l.sync(Provider::Grok, root)?;
        let mut usage = l.usage(Provider::Grok, root, &[], &Window::at(reading_time()))?;
        usage.source = sync.recent.then(|| root.display().to_string());
        let files = l.grok_files(root)?;
        Ok((usage, files))
    })
}

/// The newest Codex rate-limit reading from the session logs.
pub struct CodexLogLimits {
    pub buckets: Vec<QuotaBucket>,
    pub credits: Option<CreditBalance>,
    pub at: String,
}

/// A Codex log folder's usage and newest rate-limit reading through the ledger.
pub fn codex_usage(root: &Path) -> Option<(UsageSummary, Option<CodexLogLimits>)> {
    with_ledger(|l| {
        let sync = l.sync(Provider::Codex, root)?;
        let mut usage = l.usage(Provider::Codex, root, &[], &Window::at(reading_time()))?;
        usage.source = sync.recent.then(|| root.display().to_string());
        let limits = l.latest_rate_limits(root)?.map(|(ts, s)| CodexLogLimits {
            buckets: s.buckets,
            credits: s.credits,
            at: from_us(ts).to_rfc3339(),
        });
        Ok((usage, limits))
    })
}

/// A shared log folder split into stretches of time: the usage of each group of stretches,
/// after bringing the folder up to date. Also says whether the folder counts as a usage source.
pub fn split_usage(
    provider: Provider,
    root: &Path,
    groups: &[Vec<TimeRange>],
) -> Option<(Vec<UsageSummary>, bool)> {
    with_ledger(|l| {
        let sync = l.sync(provider, root)?;
        let w = Window::at(reading_time());
        let mut out = Vec::new();
        for ranges in groups {
            if ranges.is_empty() {
                out.push(UsageSummary::default());
            } else {
                out.push(l.usage(provider, root, ranges, &w)?);
            }
        }
        Ok((out, sync.recent))
    })
}

/* ------------------------------------------------------- projects and sessions */

/// Turns under one log folder in one stretch of time, and the account they count for.
#[derive(Debug, Clone)]
pub struct Segment {
    pub provider: Provider,
    pub root: PathBuf,
    pub range: TimeRange,
    pub account_id: String,
    pub account_label: String,
    /// An `api` account's own price, for turns whose log recorded no cost
    pub price: Option<crate::pricing::ModelPrice>,
}

/// Where an account's logs live.
pub fn account_root(a: &AccountConfig) -> PathBuf {
    match a.provider {
        Provider::Claude => claude::resolve_claude_dir(a).join("projects"),
        Provider::Codex => codex::resolve_codex_home(a).join("sessions"),
        Provider::Agy => agy_usage::conversations_dir(a),
        Provider::Grok => grok::sessions_dir(&grok::resolve_grok_home(a)),
        // Not a folder: the turns an `api` or `local` account claims from every raw log source
        // (see `claimed_roots`).
        Provider::Api | Provider::Local => PathBuf::from(format!("#{}", a.id)),
    }
}

fn whole_root(a: &AccountConfig) -> Segment {
    Segment {
        provider: a.provider,
        root: account_root(a),
        range: TimeRange::ALL,
        account_id: a.id.clone(),
        account_label: a.label.clone(),
        price: a.rules.configured_price(),
    }
}

/// A folder claimed by two accounts counts once, for the first.
fn dedupe_segments(segments: Vec<Segment>) -> Vec<Segment> {
    let mut seen = HashSet::new();
    segments
        .into_iter()
        .filter(|s| seen.insert((s.provider, s.root.clone(), s.range)))
        .collect()
}

/// The accounts' log folders, and the shared Claude profile split by login, from a reading.
pub fn segments_for_report(snapshots: &[AccountSnapshot]) -> Vec<Segment> {
    let mut out: Vec<Segment> = snapshots
        .iter()
        .filter(|s| s.account.id != claude::UNASSIGNED_ACCOUNT_ID)
        .map(|s| whole_root(&s.account))
        .collect();
    out.extend(claude::shared_profile_segments(snapshots));
    dedupe_segments(out)
}

/// The same from the config alone, without asking any CLI: what `drawdown projects` and
/// `drawdown sessions` use.
pub fn segments_from_config(accounts: &[AccountConfig]) -> Vec<Segment> {
    let enabled: Vec<&AccountConfig> = accounts.iter().filter(|a| a.enabled).collect();
    let mut out: Vec<Segment> = enabled.iter().map(|a| whole_root(a)).collect();
    out.extend(claude::shared_profile_segments_for_config(&enabled));
    // Turns from raw log sources that no account claims.
    out.push(whole_root(&crate::sources::unassigned_account()));
    dedupe_segments(out)
}

/// The folder a session's usage is grouped under. Rule: the root of the git repository the
/// working directory is in, found from the path and a few `stat` calls, never by running git.
/// - `<repo>/.claude/worktrees/<name>/...` (Claude Code's worktrees) is `<repo>`.
/// - Otherwise each folder from the directory up (stopping below the home folder) is checked
///   for `.git`. A `.git` folder marks the repository root. A `.git` file is a linked worktree
///   or a submodule: a worktree (`gitdir: <repo>/.git/worktrees/<name>`) counts under `<repo>`,
///   a submodule under its own folder.
/// - With no repository found, or a folder that no longer exists, the directory itself.
///
/// The answer for each directory is kept in the ledger, so a worktree deleted later stays
/// grouped with its repository.
pub fn project_group(path: &str, home: &Path) -> String {
    if let Some(i) = path.find("/.claude/worktrees/") {
        if i > 0 {
            return path[..i].to_string();
        }
    }
    let p = Path::new(path);
    for dir in p.ancestors() {
        if dir == home || dir.parent().is_none() || dir.as_os_str().is_empty() {
            break;
        }
        let dotgit = dir.join(".git");
        let Ok(meta) = fs::symlink_metadata(&dotgit) else {
            continue;
        };
        if meta.is_dir() {
            return dir.to_string_lossy().into_owned();
        }
        if meta.is_file() {
            let target = fs::read_to_string(&dotgit)
                .ok()
                .and_then(|s| {
                    s.lines()
                        .next()
                        .and_then(|l| l.strip_prefix("gitdir:"))
                        .map(|t| t.trim().to_string())
                })
                .unwrap_or_default();
            if let Some(i) = target.find("/.git/worktrees/") {
                let repo = &target[..i];
                let repo = if Path::new(repo).is_absolute() {
                    PathBuf::from(repo)
                } else {
                    dir.join(repo)
                };
                return repo.to_string_lossy().into_owned();
            }
            return dir.to_string_lossy().into_owned();
        }
    }
    path.trim_end_matches('/').to_string()
}

/// Short names for project folders: the last path component, with parent folders added until
/// no two are the same. Inside the home folder the name never reaches up to the home folder
/// itself, so it cannot carry the user's login name.
pub fn display_names(paths: &[String], home: &Path) -> HashMap<String, String> {
    let home = home.to_string_lossy();
    let home = home.trim_end_matches('/');
    let parts: Vec<Vec<&str>> = paths
        .iter()
        .map(|p| {
            let inside = p.strip_prefix(home).filter(|rest| !home.is_empty() && rest.starts_with('/'));
            inside.unwrap_or(p).split('/').filter(|s| !s.is_empty()).collect()
        })
        .collect();
    let mut depth: Vec<usize> = vec![1; paths.len()];
    let name = |i: usize, d: usize| -> String {
        let comps = &parts[i];
        if comps.is_empty() {
            return if paths[i].is_empty() {
                UNKNOWN_PROJECT.to_string()
            } else {
                paths[i].clone()
            };
        }
        comps[comps.len().saturating_sub(d)..].join("/")
    };
    loop {
        let mut by_name: HashMap<String, Vec<usize>> = HashMap::new();
        for i in 0..paths.len() {
            by_name.entry(name(i, depth[i])).or_default().push(i);
        }
        let mut grew = false;
        for group in by_name.values().filter(|g| g.len() > 1) {
            for &i in group {
                if depth[i] < parts[i].len() {
                    depth[i] += 1;
                    grew = true;
                }
            }
        }
        if !grew {
            break;
        }
    }
    (0..paths.len())
        .map(|i| (paths[i].clone(), name(i, depth[i])))
        .collect()
}

#[derive(Default)]
struct ProjectAcc {
    sums: Sums,
    usd: f64,
    last: i64,
    by_provider: BTreeMap<Provider, UsageSlice>,
    by_account: BTreeMap<String, UsageSlice>,
}

struct SessionAcc {
    provider: Provider,
    first: i64,
    last: i64,
    sums: Sums,
    usd: f64,
    by_model: HashMap<String, f64>,
    by_account: HashMap<(String, String), f64>,
    by_project: HashMap<String, f64>,
}

#[derive(Default)]
struct Span {
    sums: Sums,
    first: i64,
    last: i64,
    /// Turns from raw log sources: their dollars, summed turn by turn (each turn's figure
    /// depends on what its log recorded). None for the built-in readers' turns, priced by model.
    usd: Option<f64>,
}

impl Span {
    fn dollars(&self, model: &str) -> f64 {
        self.usd.unwrap_or_else(|| self.sums.usd(model))
    }

    fn add(&mut self, s: &Sums, ts: i64) {
        if self.sums.turns == 0 {
            self.first = ts;
            self.last = ts;
        } else {
            self.first = self.first.min(ts);
            self.last = self.last.max(ts);
        }
        self.sums.add(s);
    }
}

fn add_slice(slice: &mut UsageSlice, s: &Sums, usd: f64) {
    slice.total_tokens = slice.total_tokens.saturating_add(s.total());
    slice.turns = slice.turns.saturating_add(s.turns);
    slice.api_rate_usd += usd;
}

fn sorted_slices(map: impl IntoIterator<Item = UsageSlice>) -> Vec<UsageSlice> {
    let mut v: Vec<UsageSlice> = map.into_iter().collect();
    v.sort_by(|a, b| {
        b.api_rate_usd
            .total_cmp(&a.api_rate_usd)
            .then(b.total_tokens.cmp(&a.total_tokens))
            .then(a.id.cmp(&b.id))
    });
    v
}

fn top_key<K: Clone + Ord>(m: &HashMap<K, f64>) -> Option<K> {
    m.iter()
        .max_by(|a, b| a.1.total_cmp(b.1).then(b.0.cmp(a.0)))
        .map(|(k, _)| k.clone())
}

/// What to break down, and over how many days (0 leaves that part out).
#[derive(Debug, Clone)]
pub struct BreakdownQuery<'a> {
    pub project_days: i64,
    pub session_days: i64,
    pub session_project: Option<&'a str>,
    pub session_limit: usize,
}

impl Ledger {
    /// Usage by project folder and by session in the given segments, from one pass over their
    /// turns.
    pub fn breakdown(
        &mut self,
        segments: &[Segment],
        now: DateTime<Utc>,
        q: &BreakdownQuery,
    ) -> Result<(Vec<ProjectUsage>, Vec<SessionUsage>)> {
        let since = |days: i64| (days > 0).then(|| ceil_us(now - ChronoDuration::days(days)));
        let project_lo = since(q.project_days);
        let session_lo = since(q.session_days);
        let Some(lo0) = project_lo.into_iter().chain(session_lo).min() else {
            return Ok((Vec::new(), Vec::new()));
        };
        let cap = as_of().map_or(i64::MAX, |t| t.timestamp_micros().saturating_add(1));

        // (segment, folder, model) and (segment, session, folder, model)
        let mut by_project: HashMap<(usize, Option<i64>, i64), Span> = HashMap::new();
        let mut by_session: HashMap<(usize, i64, Option<i64>, i64), Span> = HashMap::new();
        let models = self.model_names()?;
        {
            let mut stmt = self.conn.prepare_cached(&format!(
                "SELECT ts, model_id, folder_id, session_id, {TURN_COLUMNS} FROM turns
                 WHERE root_id = ?1 AND ts >= ?2 AND ts < ?3"
            ))?;
            for (i, seg) in segments.iter().enumerate() {
                let lo = seg.range.from.map_or(lo0, |f| f.max(lo0));
                let hi = seg.range.to.unwrap_or(i64::MAX).min(cap);
                if lo >= hi {
                    continue;
                }
                if seg.provider.is_metered() {
                    // An `api` or `local` account: its turns from every raw log source, each
                    // priced on its own.
                    let roots = self.claimed_roots(seg.provider, &seg.account_id)?;
                    let charged = seg.provider == Provider::Api
                        && seg.account_id != crate::sources::UNASSIGNED_ID;
                    self.source_rows(&roots, lo, hi, |r| {
                        let usd = if charged {
                            let model = models.get(&r.model_id).map_or("", String::as_str);
                            crate::sources::turn_usd(r.cost, model, &r.sums.counts(), seg.price).0
                        } else {
                            0.0
                        };
                        let put = |span: &mut Span| {
                            span.add(&r.sums, r.ts);
                            *span.usd.get_or_insert(0.0) += usd;
                        };
                        if project_lo.is_some_and(|p| r.ts >= p) {
                            put(by_project.entry((i, r.folder, r.model_id)).or_default());
                        }
                        if let Some(session) = r.session {
                            if session_lo.is_some_and(|p| r.ts >= p) {
                                put(by_session.entry((i, session, r.folder, r.model_id)).or_default());
                            }
                        }
                    })?;
                    continue;
                }
                let Some(root_id) = self.root_id(seg.provider, &seg.root)? else {
                    continue;
                };
                let mut rows = stmt.query(params![root_id, lo, hi])?;
                while let Some(row) = rows.next()? {
                    let ts: i64 = row.get(0)?;
                    let model: i64 = row.get(1)?;
                    let folder: Option<i64> = row.get(2)?;
                    let session: Option<i64> = row.get(3)?;
                    let s = Sums::turn(row, 4)?;
                    if project_lo.is_some_and(|p| ts >= p) {
                        by_project.entry((i, folder, model)).or_default().add(&s, ts);
                    }
                    if let Some(session) = session {
                        if session_lo.is_some_and(|p| ts >= p) {
                            by_session
                                .entry((i, session, folder, model))
                                .or_default()
                                .add(&s, ts);
                        }
                    }
                }
            }
        }

        // Folder to project, and short project names.
        let folders: HashSet<i64> = by_project
            .keys()
            .filter_map(|k| k.1)
            .chain(by_session.keys().filter_map(|k| k.2))
            .collect();
        let groups = self.project_groups(&folders)?;
        let group_of = |f: &Option<i64>| -> String {
            f.and_then(|f| groups.get(&f).cloned()).unwrap_or_default()
        };
        let mut all_groups: Vec<String> = by_project
            .keys()
            .map(|k| group_of(&k.1))
            .chain(by_session.keys().map(|k| group_of(&k.2)))
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        all_groups.sort();
        let short = display_names(&all_groups, &home_dir());
        let name_of = |g: &str| short.get(g).cloned().unwrap_or_else(|| UNKNOWN_PROJECT.to_string());
        let model_of = |m: i64| models.get(&m).cloned().unwrap_or_default();

        // Projects
        let mut projects: HashMap<String, ProjectAcc> = HashMap::new();
        for ((i, folder, model), span) in &by_project {
            let seg = &segments[*i];
            let usd = span.dollars(&model_of(*model));
            let acc = projects.entry(group_of(folder)).or_default();
            acc.sums.add(&span.sums);
            acc.usd += usd;
            acc.last = acc.last.max(span.last);
            let pv = acc.by_provider.entry(seg.provider).or_insert_with(|| UsageSlice {
                id: seg.provider.as_str().to_string(),
                label: crate::insight::provider_name(seg.provider).to_string(),
                ..UsageSlice::default()
            });
            add_slice(pv, &span.sums, usd);
            let ac = acc
                .by_account
                .entry(seg.account_id.clone())
                .or_insert_with(|| UsageSlice {
                    id: seg.account_id.clone(),
                    label: seg.account_label.clone(),
                    ..UsageSlice::default()
                });
            add_slice(ac, &span.sums, usd);
        }
        let total_usd: f64 = projects.values().map(|p| p.usd).sum();
        let mut project_list: Vec<ProjectUsage> = projects
            .into_iter()
            .map(|(path, acc)| ProjectUsage {
                name: name_of(&path),
                path,
                total_tokens: acc.sums.total(),
                input_tokens: acc.sums.input,
                output_tokens: acc.sums.output,
                cache_read_tokens: acc.sums.cache_read,
                cache_write_tokens: acc.sums.cache_write,
                turns: acc.sums.turns,
                api_rate_usd: acc.usd,
                share_pct: if total_usd > 0.0 {
                    acc.usd / total_usd * 100.0
                } else {
                    0.0
                },
                last_active: rfc3339(acc.last),
                by_provider: sorted_slices(acc.by_provider.into_values()),
                by_account: sorted_slices(acc.by_account.into_values()),
            })
            .collect();
        project_list.sort_by(|a, b| {
            b.api_rate_usd
                .total_cmp(&a.api_rate_usd)
                .then(b.total_tokens.cmp(&a.total_tokens))
                .then(a.name.cmp(&b.name))
        });

        // Sessions
        let mut sessions: HashMap<(Provider, i64), SessionAcc> = HashMap::new();
        for ((i, session, folder, model), span) in &by_session {
            let seg = &segments[*i];
            let model = model_of(*model);
            let usd = span.dollars(&model);
            let acc = sessions
                .entry((seg.provider, *session))
                .or_insert_with(|| SessionAcc {
                    provider: seg.provider,
                    first: span.first,
                    last: span.last,
                    sums: Sums::default(),
                    usd: 0.0,
                    by_model: HashMap::new(),
                    by_account: HashMap::new(),
                    by_project: HashMap::new(),
                });
            acc.first = acc.first.min(span.first);
            acc.last = acc.last.max(span.last);
            acc.sums.add(&span.sums);
            acc.usd += usd;
            *acc.by_model.entry(model).or_default() += usd;
            *acc
                .by_account
                .entry((seg.account_id.clone(), seg.account_label.clone()))
                .or_default() += usd;
            *acc.by_project.entry(group_of(folder)).or_default() += usd;
        }
        let wanted = q
            .session_project
            .map(|p| p.trim().trim_end_matches('/').to_string())
            .filter(|p| !p.is_empty());
        let wanted_path = wanted
            .as_deref()
            .map(|w| crate::config::expand_tilde(w).to_string_lossy().into_owned());
        let mut picked: Vec<(i64, SessionUsage)> = sessions
            .into_iter()
            .filter_map(|((_, sid), acc)| {
                let (account_id, account_label) = top_key(&acc.by_account).unwrap_or_default();
                let project_path = top_key(&acc.by_project).unwrap_or_default();
                let project = name_of(&project_path);
                if let (Some(w), Some(wp)) = (&wanted, &wanted_path) {
                    let hit = project.eq_ignore_ascii_case(w)
                        || project_path == *wp
                        || project_path.ends_with(&format!("/{w}"));
                    if !hit {
                        return None;
                    }
                }
                Some((
                    sid,
                    SessionUsage {
                        id: String::new(),
                        provider: acc.provider,
                        account_id,
                        account_label,
                        project,
                        project_path,
                        first_at: rfc3339(acc.first),
                        last_at: rfc3339(acc.last),
                        turns: acc.sums.turns,
                        total_tokens: acc.sums.total(),
                        api_rate_usd: acc.usd,
                        model: top_key(&acc.by_model).unwrap_or_default(),
                    },
                ))
            })
            .collect();
        picked.sort_by(|a, b| {
            b.1.api_rate_usd
                .total_cmp(&a.1.api_rate_usd)
                .then(b.1.last_at.cmp(&a.1.last_at))
                .then(a.0.cmp(&b.0))
        });
        picked.truncate(q.session_limit);
        let mut session_list = Vec::with_capacity(picked.len());
        {
            let mut name = self
                .conn
                .prepare_cached("SELECT name FROM sessions WHERE id = ?1")?;
            for (sid, mut s) in picked {
                s.id = name
                    .query_row([sid], |r| r.get(0))
                    .optional()?
                    .unwrap_or_default();
                session_list.push(s);
            }
        }
        Ok((project_list, session_list))
    }

    /// The project folder for each working directory, from the ledger's own record where it
    /// has one, otherwise worked out now and recorded.
    fn project_groups(&mut self, wanted: &HashSet<i64>) -> Result<HashMap<i64, String>> {
        let mut out: HashMap<i64, String> = HashMap::new();
        let mut missing: Vec<(i64, String)> = Vec::new();
        {
            let mut stmt = self
                .conn
                .prepare_cached("SELECT id, path, project FROM folders")?;
            let rows = stmt.query_map([], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, Option<String>>(2)?))
            })?;
            for row in rows {
                let (id, path, project) = row?;
                if !wanted.contains(&id) {
                    continue;
                }
                match project {
                    Some(p) => {
                        out.insert(id, p);
                    }
                    None => missing.push((id, path)),
                }
            }
        }
        if !missing.is_empty() {
            let home = home_dir();
            let tx = self.conn.transaction()?;
            {
                let mut set = tx.prepare_cached("UPDATE folders SET project = ?1 WHERE id = ?2")?;
                for (id, path) in missing {
                    let g = project_group(&path, &home);
                    set.execute(params![g, id])?;
                    out.insert(id, g);
                }
            }
            tx.commit()?;
        }
        // The same folder reached through a symlink (`~/Dropbox` and where it really lives,
        // `/tmp` and `/private/tmp`) is one project. Resolved on each read, not stored, so a
        // link added later still merges; a folder that is gone keeps the path it was logged with.
        let mut real: HashMap<String, String> = HashMap::new();
        for g in out.values_mut() {
            if g.is_empty() {
                continue;
            }
            let r = real.entry(g.clone()).or_insert_with(|| {
                fs::canonicalize(&*g).map(|p| p.to_string_lossy().into_owned()).unwrap_or_else(|_| g.clone())
            });
            *g = r.clone();
        }
        Ok(out)
    }

    /* history */

    fn roots(&self) -> Result<Vec<(i64, String, String)>> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT id, provider, path FROM roots ORDER BY id")?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Totals over everything in the ledger, by local calendar month. Past months are kept
    /// summed in the ledger; only this month is added up at each reading.
    pub fn totals(&mut self, now: DateTime<Utc>) -> Result<LedgerTotals> {
        self.totals_with(now, &HashMap::new())
    }

    /// The same, pricing `api` turns whose log recorded no cost at their account's own price
    /// (`prices`, by account id) where it has one. Turns from raw log sources are not in the
    /// cached month totals: they are summed at each reading, with the dollars their rules give
    /// (`api`: what they cost; `local` and unassigned: none).
    pub fn totals_with(
        &mut self,
        now: DateTime<Utc>,
        prices: &HashMap<String, crate::pricing::ModelPrice>,
    ) -> Result<LedgerTotals> {
        self.totals_on(calendar::machine(), now, prices)
    }

    /// `totals_with`, with months on the calendar `cal` (tests; readings use the machine's).
    pub fn totals_on<C: Calendar + ?Sized>(
        &mut self,
        cal: &C,
        now: DateTime<Utc>,
        prices: &HashMap<String, crate::pricing::ModelPrice>,
    ) -> Result<LedgerTotals> {
        let mut days = Days::new(cal);
        let this_first = calendar::first_of_month(days.date_at(now));
        let this_month = calendar::month_key(this_first);
        let start = days.month_start(this_first);
        let next = days.month_start(calendar::first_of_next_month(this_first));
        self.cache_months(&mut days, this_first)?;

        // (month, provider, model) sums: past months from the cache, this month (and any turn
        // stamped later, from a clock set wrong) from the turns.
        let mut groups: Vec<(String, String, String, Sums)> = Vec::new();
        {
            let mut stmt = self.conn.prepare_cached(
                "SELECT month, provider, model, turns, input, output, cache_read, cache_write,
                        cache_write_1h, 0
                 FROM month_totals WHERE month < ?1",
            )?;
            let rows = stmt.query_map([&this_month], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, Sums::from_row(r, 3)?))
            })?;
            for row in rows {
                groups.push(row?);
            }
        }
        let names = self.model_names()?;
        let mut first: Option<i64> = None;
        let mut last: Option<i64> = None;
        {
            let mut recent = self.conn.prepare_cached(&format!(
                "SELECT ts, model_id, {TURN_COLUMNS} FROM turns WHERE root_id = ?1 AND ts >= ?2"
            ))?;
            let mut span = self
                .conn
                .prepare_cached("SELECT MIN(ts), MAX(ts) FROM turns WHERE root_id = ?1")?;
            for (root_id, provider, _) in self.roots()? {
                if provider == SOURCE_ROOT {
                    continue;
                }
                let (a, b): (Option<i64>, Option<i64>) =
                    span.query_row([root_id], |r| Ok((r.get(0)?, r.get(1)?)))?;
                first = match (first, a) {
                    (Some(x), Some(y)) => Some(x.min(y)),
                    (x, y) => x.or(y),
                };
                last = match (last, b) {
                    (Some(x), Some(y)) => Some(x.max(y)),
                    (x, y) => x.or(y),
                };
                if is_source_root(&provider) {
                    continue;
                }
                // Keyed by the 1st of the month.
                let mut sums: HashMap<(NaiveDate, i64), Sums> = HashMap::new();
                let mut rows = recent.query(params![root_id, start])?;
                while let Some(row) = rows.next()? {
                    let ts: i64 = row.get(0)?;
                    let month = if ts < next { this_first } else { month_at(&mut days, ts) };
                    sums.entry((month, row.get(1)?))
                        .or_default()
                        .add(&Sums::turn(row, 2)?);
                }
                for ((month, model), s) in sums {
                    let model = names.get(&model).cloned().unwrap_or_default();
                    groups.push((calendar::month_key(month), provider.clone(), model, s));
                }
            }
        }

        // (sums, dollars, by provider, usage charges)
        type MonthAcc = (Sums, f64, BTreeMap<String, UsageSlice>, Option<crate::model::CostBasis>);
        let mut months: BTreeMap<String, MonthAcc> = BTreeMap::new();
        fn slice_for<'a>(m: &'a mut BTreeMap<String, UsageSlice>, provider: &str) -> &'a mut UsageSlice {
            m.entry(provider.to_string()).or_insert_with(|| UsageSlice {
                label: if provider == UNASSIGNED_ROOT {
                    "Unassigned".to_string()
                } else {
                    Provider::from_str_loose(provider)
                        .map(crate::insight::provider_name)
                        .unwrap_or("Other")
                        .to_string()
                },
                id: provider.to_string(),
                ..UsageSlice::default()
            })
        }
        for (month, provider, model, s) in groups {
            let usd = s.usd(&model);
            let entry = months.entry(month).or_default();
            entry.0.add(&s);
            entry.1 += usd;
            add_slice(slice_for(&mut entry.2, &provider), &s, usd);
        }
        for (month, provider, _model, s, usd, basis) in self.source_month_sums(&mut days, prices)? {
            let entry = months.entry(month).or_default();
            entry.0.add(&s);
            entry.1 += usd;
            crate::model::CostBasis::merge(&mut entry.3, &basis);
            add_slice(slice_for(&mut entry.2, &provider), &s, usd);
        }
        let mut out = LedgerTotals {
            first_turn_at: first.map(rfc3339),
            last_turn_at: last.map(rfc3339),
            ..LedgerTotals::default()
        };
        for (month, (s, usd, providers, usage_charges)) in months {
            out.total_tokens = out.total_tokens.saturating_add(s.total());
            out.turns = out.turns.saturating_add(s.turns);
            out.api_rate_usd += usd;
            out.by_month.push(MonthUsage {
                month,
                total_tokens: s.total(),
                turns: s.turns,
                api_rate_usd: usd,
                by_provider: sorted_slices(providers.into_values()),
                usage_charges,
            });
        }
        Ok(out)
    }

    /// Brings the cached month totals up to the month that begins on `this_first`, on the
    /// calendar of `days`. The months are local, so the cache records where each of its months
    /// began (`month_starts` in `meta`). When the calendar now puts any of those starts elsewhere
    /// (the machine moved to another time zone, or the ledger was written before December 2026,
    /// when months were UTC and no starts were recorded), every past month is summed again from
    /// the turns stored here. No log is read again for it.
    fn cache_months<C: Calendar + ?Sized>(&mut self, days: &mut Days<C>, this_first: NaiveDate) -> Result<()> {
        let this_month = calendar::month_key(this_first);
        let (before, moved) = months_cached(&self.conn, days)?;
        if !moved && before >= this_month {
            return Ok(());
        }
        let names = self.model_names()?;
        let roots: Vec<(i64, String)> = self
            .roots()?
            .into_iter()
            .filter(|(_, p, _)| p != SOURCE_ROOT && !is_source_root(p))
            .map(|(id, p, _)| (id, p))
            .collect();
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        // Another reading may have brought it up to date meanwhile.
        let (before, moved) = months_cached(&tx, days)?;
        if !moved && before >= this_month {
            return Ok(());
        }
        let before = if moved { "0000-00".to_string() } else { before };
        let from = calendar::parse_month(&before).map_or(i64::MIN, |f| days.month_start(f));
        let to = days.month_start(this_first);
        // (month, provider, model) sums of the turns from `from` to `to`, by local month.
        let mut by_id: HashMap<(NaiveDate, usize, i64), Sums> = HashMap::new();
        {
            let mut stmt = tx.prepare_cached(&format!(
                "SELECT ts, model_id, {TURN_COLUMNS} FROM turns WHERE root_id = ?1 AND ts >= ?2 AND ts < ?3"
            ))?;
            for (i, (root_id, _)) in roots.iter().enumerate() {
                let mut rows = stmt.query(params![root_id, from, to])?;
                while let Some(row) = rows.next()? {
                    let month = month_at(days, row.get(0)?);
                    by_id.entry((month, i, row.get(1)?)).or_default().add(&Sums::turn(row, 2)?);
                }
            }
        }
        // Two model ids can carry one name (an Antigravity model number and the name learned for it).
        let mut rows: BTreeMap<(String, &str, String), Sums> = BTreeMap::new();
        for ((month, i, model), s) in by_id {
            let name = names.get(&model).cloned().unwrap_or_default();
            rows.entry((calendar::month_key(month), roots[i].1.as_str(), name)).or_default().add(&s);
        }
        if moved {
            tx.execute("DELETE FROM month_totals", [])?;
        } else {
            tx.execute(
                "DELETE FROM month_totals WHERE month >= ?1 AND month < ?2",
                params![before, this_month],
            )?;
        }
        {
            let mut insert = tx.prepare_cached(
                "INSERT INTO month_totals (month, provider, model, turns, input, output, cache_read,
                                           cache_write, cache_write_1h)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            )?;
            for ((month, provider, model), s) in &rows {
                insert.execute(params![
                    month,
                    provider,
                    model,
                    int(s.turns),
                    int(s.input),
                    int(s.output),
                    int(s.cache_read),
                    int(s.cache_write),
                    int(s.cache_write_1h)
                ])?;
            }
        }
        // Where every month the cache spans began, through the one it is summed up to.
        let (lo, hi): (Option<String>, Option<String>) =
            tx.query_row("SELECT MIN(month), MAX(month) FROM month_totals", [], |r| Ok((r.get(0)?, r.get(1)?)))?;
        let mut m = lo.as_deref().and_then(calendar::parse_month).map_or(this_first, |d| d.min(this_first));
        let end = hi
            .as_deref()
            .and_then(calendar::parse_month)
            .map_or(this_first, |d| calendar::first_of_next_month(d).max(this_first));
        let mut starts: Vec<(String, i64)> = Vec::new();
        while m <= end {
            starts.push((calendar::month_key(m), days.month_start(m)));
            m = calendar::first_of_next_month(m);
        }
        for (key, value) in [
            ("months_cached_before", this_month),
            ("month_starts", serde_json::to_string(&starts)?),
        ] {
            tx.execute(
                "INSERT INTO meta (key, value) VALUES (?1, ?2)
                 ON CONFLICT (key) DO UPDATE SET value = excluded.value",
                params![key, value],
            )?;
        }
        tx.commit()?;
        Ok(())
    }
}

/// The 1st of the local month a turn at `ts` falls in (its UTC month for an instant out of the
/// calendar's range).
fn month_at<C: Calendar + ?Sized>(days: &mut Days<C>, ts: i64) -> NaiveDate {
    days.month_of(ts)
        .unwrap_or_else(|| calendar::first_of_month(from_us(ts).date_naive()))
}

/// Where each cached month began, as `Ledger::cache_months` recorded it: ("2026-11", microseconds),
/// oldest first. None for a ledger that recorded none.
fn read_month_starts(conn: &Connection) -> rusqlite::Result<Option<Vec<(String, i64)>>> {
    let v: Option<String> = conn
        .query_row("SELECT value FROM meta WHERE key = 'month_starts'", [], |r| r.get(0))
        .optional()?;
    Ok(v.and_then(|s| serde_json::from_str(&s).ok()))
}

/// The month the cached totals are summed up to ("0000-00" for none), and whether the calendar
/// of `days` puts any cached month's start elsewhere than when it was summed.
fn months_cached<C: Calendar + ?Sized>(conn: &Connection, days: &mut Days<C>) -> rusqlite::Result<(String, bool)> {
    let before: Option<String> = conn
        .query_row("SELECT value FROM meta WHERE key = 'months_cached_before'", [], |r| r.get(0))
        .optional()?;
    let Some(before) = before else {
        return Ok(("0000-00".to_string(), false));
    };
    let moved = match read_month_starts(conn)? {
        Some(starts) => starts
            .iter()
            .any(|(m, s)| calendar::parse_month(m).map(|f| days.month_start(f)) != Some(*s)),
        // Summed before months were local, in UTC.
        None => true,
    };
    Ok((before, moved))
}

/// The report's breakdown, from the segments of this reading. Empty when the ledger is off or
/// cannot be read; the rest of the report does not depend on it.
pub fn report_breakdown(snapshots: &[AccountSnapshot]) -> UsageBreakdown {
    if !enabled() {
        return UsageBreakdown::default();
    }
    let segments = segments_for_report(snapshots);
    let prices = account_prices(snapshots.iter().map(|s| &s.account));
    with_ledger(|l| {
        l.compact_if_due()?;
        let now = reading_time();
        let (projects, sessions) = l.breakdown(
            &segments,
            now,
            &BreakdownQuery {
                project_days: 30,
                session_days: 7,
                session_project: None,
                session_limit: SESSION_LIMIT,
            },
        )?;
        Ok(UsageBreakdown {
            projects,
            sessions,
            ledger: Some(l.totals_with(now, &prices)?),
        })
    })
    .unwrap_or_default()
}

/* ---------------------------------------------- read-only queries for records */
// Used by `src/records.rs`. Nothing in this block writes to the ledger.

/// One turn's figures, as `Ledger::each_turn` hands them out.
#[derive(Debug, Clone, Copy, Default)]
pub struct TurnFigures {
    /// Microseconds since the epoch
    pub ts: i64,
    pub model_id: i64,
    pub session_id: Option<i64>,
    pub input: u64,
    /// Billed output; reasoning and thinking are part of it for every provider the ledger reads
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    /// The one-hour part of `cache_write`, at most `cache_write`
    pub cache_write_1h: u64,
    /// The dollars the log recorded for the turn (raw log sources only), when asked for
    pub cost: Option<f64>,
}

/// Dollars at API rates for these counts of one model, by the ledger's own pricing rule.
pub fn api_rate_usd(model: &str, input: u64, output: u64, cache_read: u64, cache_write: u64, cache_write_1h: u64) -> f64 {
    Sums {
        turns: 0,
        input,
        output,
        cache_read,
        cache_write,
        cache_write_1h: cache_write_1h.min(cache_write),
        reasoning: 0,
    }
    .usd(model)
}

impl Ledger {
    /// Runs `f` inside one read transaction, so every query in it sees the same ledger even
    /// while another process writes to it. Nothing is written.
    pub fn snapshot<T>(&self, f: impl FnOnce(&Ledger) -> Result<T>) -> Result<T> {
        let tx = self.conn.unchecked_transaction()?;
        let out = f(self);
        tx.rollback()?;
        out
    }

    /// When this ledger was created and its schema version. A ledger started afresh has a new pair.
    pub fn identity(&self) -> Result<(String, i64)> {
        let created: Option<String> = self
            .conn
            .query_row("SELECT value FROM meta WHERE key = 'created_at'", [], |r| r.get(0))
            .optional()?;
        let schema: i64 = self.conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        Ok((created.unwrap_or_default(), schema))
    }

    /// Every log folder by id, with its provider id ("claude", "codex", ...).
    pub fn root_providers(&self) -> Result<Vec<(i64, String)>> {
        Ok(self.roots()?.into_iter().map(|(id, p, _)| (id, p)).collect())
    }

    /// Model display names by id.
    pub fn model_names_by_id(&self) -> Result<HashMap<i64, String>> {
        self.model_names()
    }

    /// A check on the turns of one log folder logged before `before` (microseconds): how many
    /// there are, and the sum of each column `each_turn` hands out (times split into seconds and
    /// microseconds so the sums cannot overflow). A change to any one turn changes it.
    pub fn turns_check(&self, root_id: i64, before: i64) -> Result<[i64; 10]> {
        Ok(self
            .conn
            .prepare_cached(
                "SELECT COUNT(*), COALESCE(SUM(output), 0), COALESCE(SUM(input), 0),
                        COALESCE(SUM(cache_read), 0), COALESCE(SUM(cache_write), 0),
                        COALESCE(SUM(cache_write_1h), 0), COALESCE(SUM(model_id), 0),
                        COALESCE(SUM(COALESCE(session_id, 0)), 0), COALESCE(SUM(ts / 1000000), 0),
                        COALESCE(SUM(ts % 1000000), 0)
                 FROM turns WHERE root_id = ?1 AND ts < ?2",
            )?
            .query_row(params![root_id, before], |r| {
                let mut out = [0i64; 10];
                for (i, v) in out.iter_mut().enumerate() {
                    *v = r.get(i)?;
                }
                Ok(out)
            })?)
    }

    /// What `turns_check` leaves out, for a folder whose turns' recorded cost is read too: how
    /// many turns before `before` record a cost, and the sum of their costs in billionths of a
    /// dollar. Not on the index, so only for the few folders that need it.
    pub fn cost_check(&self, root_id: i64, before: i64) -> Result<[i64; 2]> {
        Ok(self
            .conn
            .prepare_cached(
                "SELECT COUNT(cost), COALESCE(SUM(CAST(ROUND(cost * 1e9) AS INTEGER)), 0)
                 FROM turns WHERE root_id = ?1 AND ts < ?2",
            )?
            .query_row(params![root_id, before], |r| Ok([r.get(0)?, r.get(1)?]))?)
    }

    /// Every log folder by id, with its provider id and path (for a raw log source's `api` turns,
    /// `<source key>#<account id>`).
    pub fn root_paths(&self) -> Result<Vec<(i64, String, String)>> {
        self.roots()
    }

    /// Calls `f` with each turn of one log folder at or after `from` and before `to`
    /// (microseconds), oldest first. With `with_cost`, each turn's recorded cost too (which the
    /// index does not hold, so the table is read as well).
    pub fn each_turn(&self, root_id: i64, from: i64, to: i64, with_cost: bool, mut f: impl FnMut(&TurnFigures)) -> Result<()> {
        let cost = if with_cost { "cost" } else { "NULL" };
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT ts, model_id, session_id, {TURN_COLUMNS}, {cost} FROM turns
             WHERE root_id = ?1 AND ts >= ?2 AND ts < ?3 ORDER BY ts"
        ))?;
        let mut rows = stmt.query(params![root_id, from, to])?;
        while let Some(r) = rows.next()? {
            let s = Sums::turn(r, 3)?;
            f(&TurnFigures {
                ts: r.get(0)?,
                model_id: r.get(1)?,
                session_id: r.get(2)?,
                input: s.input,
                output: s.output,
                cache_read: s.cache_read,
                cache_write: s.cache_write,
                cache_write_1h: s.cache_write_1h,
                cost: r.get(9)?,
            });
        }
        Ok(())
    }

    /// How many turns of one log folder fall at or after `from` and before `to` (microseconds).
    pub fn count_turns(&self, provider: Provider, root: &Path, from: i64, to: i64) -> Result<u64> {
        let Some(root_id) = self.root_id(provider, root)? else {
            return Ok(0);
        };
        let n: i64 = self
            .conn
            .prepare_cached("SELECT COUNT(*) FROM turns WHERE root_id = ?1 AND ts >= ?2 AND ts < ?3")?
            .query_row(params![root_id, from, to], |r| r.get(0))?;
        Ok(uint(n))
    }
}

/* ------------------------------------------------------------ raw log sources */

/// The `api` accounts' own prices, by account id.
pub fn account_prices<'a>(
    accounts: impl IntoIterator<Item = &'a AccountConfig>,
) -> HashMap<String, crate::pricing::ModelPrice> {
    accounts
        .into_iter()
        .filter(|a| a.provider == Provider::Api)
        .filter_map(|a| Some((a.id.clone(), a.rules.configured_price()?)))
        .collect()
}

/// The root provider of a raw log source's files (path: the source's key). Its turns hang under
/// `api`, `local` or `unassigned` roots, one per account that claims them (path:
/// `<source key>#<account id>`, or `<source key>#` for unassigned turns).
pub const SOURCE_ROOT: &str = "source";
pub const UNASSIGNED_ROOT: &str = "unassigned";

/// Roots that belong to raw log sources: left out of the cached month totals and summed with
/// the dollars their own rules give.
pub fn is_source_root(provider: &str) -> bool {
    matches!(provider, "source" | "api" | "local" | "unassigned")
}

/// What syncing one raw log source did.
#[derive(Debug, Default, Clone)]
pub struct SourceSync {
    pub files: usize,
    pub read: usize,
    pub bytes: u64,
    /// Turns added or changed
    pub written: usize,
    /// Stored turns moved to another account after the match rules changed
    pub rerouted: usize,
    /// Files with no JSON in them
    pub not_logs: Vec<PathBuf>,
    /// Files another source read first
    pub elsewhere: Vec<PathBuf>,
    /// Files that a built-in reader covers now, whose turns were handed over to it
    pub handed_over: usize,
    /// What was not counted, and why: (times, tokens)
    pub skips: BTreeMap<&'static str, (u64, u64)>,
    pub json_lines: u64,
}

pub const SKIP_BUILTIN: &str = "already counted from a log drawdown reads itself";

const INSERT_SOURCE_TURN: &str = "
INSERT INTO turns (root_id, key, ts, model_id, input, output, cache_read, cache_write,
                   cache_write_1h, reasoning, session_id, folder_id, file_id, cost, dest_id)
VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)";

/// Another copy of a stored turn: the largest count of each kind and the earliest time are
/// kept. Writes only when something grows, so an unchanged copy counts as no change.
const MERGE_SOURCE_TURN: &str = "
UPDATE turns SET input = MAX(input, ?2), output = MAX(output, ?3),
    cache_read = MAX(cache_read, ?4), cache_write = MAX(cache_write, ?5),
    cache_write_1h = MAX(cache_write_1h, ?6), reasoning = MAX(reasoning, ?7), ts = MIN(ts, ?8),
    cost = CASE WHEN ?9 IS NULL THEN cost WHEN cost IS NULL OR cost < ?9 THEN ?9 ELSE cost END
WHERE id = ?1 AND (input < ?2 OR output < ?3 OR cache_read < ?4 OR cache_write < ?5
    OR cache_write_1h < ?6 OR reasoning < ?7 OR ts > ?8
    OR (?9 IS NOT NULL AND (cost IS NULL OR cost < ?9)))";

fn parse_sources(jobs: &[Job], opts: &crate::sources::ReadOpts) -> Vec<Option<crate::sources::FileRead>> {
    let n = jobs.len();
    let parse_one = |job: &Job| {
        let state = job
            .state
            .as_deref()
            .and_then(|s| serde_json::from_str::<crate::sources::FileState>(s).ok());
        crate::sources::read_file(&job.found.path, job.from, state, opts, false).ok()
    };
    let threads = std::thread::available_parallelism()
        .map(|t| t.get())
        .unwrap_or(4)
        .clamp(1, 8)
        .min(n.max(1));
    if threads <= 1 {
        return jobs.iter().map(parse_one).collect();
    }
    let next = AtomicUsize::new(0);
    let mut out: Vec<Option<crate::sources::FileRead>> = (0..n).map(|_| None).collect();
    std::thread::scope(|s| {
        let workers: Vec<_> = (0..threads)
            .map(|_| {
                s.spawn(|| {
                    let mut done = Vec::new();
                    loop {
                        let i = next.fetch_add(1, Ordering::Relaxed);
                        if i >= n {
                            break;
                        }
                        done.push((i, parse_one(&jobs[i])));
                    }
                    done
                })
            })
            .collect();
        for w in workers {
            for (i, p) in w.join().unwrap_or_default() {
                out[i] = p;
            }
        }
    });
    out
}

/// One turn from a raw log source as summed: its counts, its model and what it cost.
struct SourceRow {
    ts: i64,
    model_id: i64,
    sums: Sums,
    cost: Option<f64>,
    folder: Option<i64>,
    session: Option<i64>,
}

impl Ledger {
    fn root_id_raw(&self, provider: &str, path: &str) -> Result<Option<i64>> {
        Ok(self
            .conn
            .prepare_cached("SELECT id FROM roots WHERE provider = ?1 AND path = ?2")?
            .query_row(params![provider, path], |r| r.get(0))
            .optional()?)
    }

    fn ensure_root_raw(&self, provider: &str, path: &str) -> Result<i64> {
        if let Some(id) = self.root_id_raw(provider, path)? {
            return Ok(id);
        }
        self.conn.execute(
            "INSERT OR IGNORE INTO roots (provider, path) VALUES (?1, ?2)",
            params![provider, path],
        )?;
        self.root_id_raw(provider, path)?
            .ok_or_else(|| anyhow!("could not record {path}"))
    }

    /// Whether a file is recorded under another root (another source, or a built-in reader).
    fn file_elsewhere(&self, path: &str, root_id: i64) -> Result<bool> {
        Ok(self
            .conn
            .prepare_cached("SELECT 1 FROM files WHERE path = ?1 AND root_id != ?2")?
            .query_row(params![path, root_id], |_| Ok(()))
            .optional()?
            .is_some())
    }

    /// Brings the ledger up to date with one raw log source, as `sync` does for a built-in log
    /// folder: new files are read whole, grown ones from where the last reading stopped, changed
    /// whole-file JSON again in full. Each turn goes to the account the router picks. A turn
    /// whose key is already stored under another of the sources' roots is merged into it; one
    /// stored under a built-in reader's root is skipped. `excluded` are the folders the built-in
    /// readers cover.
    pub fn sync_source(
        &mut self,
        src: &crate::sources::Source,
        router: &crate::sources::Router,
        excluded: &[PathBuf],
    ) -> Result<SourceSync> {
        let paths = crate::sources::list_files(&src.key, excluded);
        let mut out = SourceSync {
            files: paths.len(),
            ..SourceSync::default()
        };
        let file_root = self.ensure_root_raw(SOURCE_ROOT, &src.key)?;
        let known = self.known_files(file_root)?;
        let mut jobs: Vec<Job> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        let mut back: Vec<i64> = Vec::new();
        for path in paths {
            let Ok(meta) = fs::metadata(&path) else {
                continue;
            };
            let found = Found {
                size: meta.len(),
                mtime_ns: meta.modified().map(ns_since_epoch).unwrap_or(0),
                inode: inode_of(&meta),
                recent: false,
                path,
            };
            let key = root_key(&found.path);
            seen.insert(key.clone());
            match known.get(&key) {
                Some(k) if k.size == found.size && k.mtime_ns == found.mtime_ns && k.inode == found.inode => {
                    if !k.present {
                        back.push(k.id);
                    }
                }
                Some(k) => {
                    let st = k
                        .state
                        .as_deref()
                        .and_then(|s| serde_json::from_str::<crate::sources::FileState>(s).ok());
                    // Grown in place: read on. Whole-file JSON, a file that was not JSON, or a
                    // file that shrank or was replaced: read again from the start.
                    let grown = k.inode == found.inode
                        && found.size >= k.parsed_to
                        && st.as_ref().is_some_and(|s| !s.whole && !s.not_json);
                    jobs.push(Job {
                        from: if grown { k.parsed_to } else { 0 },
                        state: if grown { k.state.clone() } else { None },
                        known: Some(k.clone()),
                        found,
                    });
                }
                None => {
                    if self.file_elsewhere(&key, file_root)? {
                        out.elsewhere.push(found.path);
                        continue;
                    }
                    jobs.push(Job {
                        from: 0,
                        state: None,
                        known: None,
                        found,
                    });
                }
            }
        }
        let mut gone: Vec<i64> = Vec::new();
        let mut handed: Vec<i64> = Vec::new();
        for k in known.values() {
            if seen.contains(&k.path) {
                continue;
            }
            let p = Path::new(&k.path);
            // A file the source no longer lists but that is still there is now in a folder a
            // built-in reader covers: that reader counts it, so the source's copy goes.
            if p.is_file() && excluded.iter().any(|e| p.starts_with(e)) {
                handed.push(k.id);
            } else if k.present {
                gone.push(k.id);
            }
        }
        out.handed_over = handed.len();
        let fingerprint = format!("{}\u{1f}{}", src.name, router.fingerprint());
        let stored_fp: Option<String> = self
            .conn
            .query_row(
                "SELECT value FROM meta WHERE key = ?1",
                [format!("route:{}", src.key)],
                |r| r.get(0),
            )
            .optional()?;
        let reroute = stored_fp.as_deref() != Some(fingerprint.as_str());
        if jobs.is_empty() && gone.is_empty() && back.is_empty() && handed.is_empty() && !reroute {
            return Ok(out);
        }
        // Oldest first: of two copies of a turn, the one first logged keeps its account.
        jobs.sort_by_key(|j| j.found.mtime_ns);
        let parsed = parse_sources(&jobs, &src.opts());
        out.read = parsed.iter().filter(|p| p.is_some()).count();
        out.bytes = jobs
            .iter()
            .zip(&parsed)
            .filter_map(|(j, p)| p.as_ref().map(|p| p.end.saturating_sub(j.from)))
            .sum();
        for (j, p) in jobs.iter().zip(&parsed) {
            if let Some(p) = p {
                out.json_lines += p.json_lines;
                if p.state.not_json {
                    out.not_logs.push(j.found.path.clone());
                }
                for (why, (n, t)) in &p.skips {
                    let e = out.skips.entry(*why).or_default();
                    e.0 += n;
                    e.1 += t;
                }
            }
        }
        self.apply_source(src, router, file_root, &jobs, parsed, &gone, &back, &handed, reroute.then_some(fingerprint.as_str()), &mut out)?;
        Ok(out)
    }

    /// The roots of one source's turns: (id, provider, account id or "" when unassigned).
    fn source_claim_roots(&self, key: &str) -> Result<Vec<(i64, String, String)>> {
        Ok(self
            .roots()?
            .into_iter()
            .filter(|(_, p, _)| p != SOURCE_ROOT && is_source_root(p))
            .filter_map(|(id, p, path)| {
                let (k, acc) = path.rsplit_once('#')?;
                (k == key).then(|| (id, p, acc.to_string()))
            })
            .collect())
    }

    #[allow(clippy::too_many_arguments)]
    fn apply_source(
        &mut self,
        src: &crate::sources::Source,
        router: &crate::sources::Router,
        file_root: i64,
        jobs: &[Job],
        parsed: Vec<Option<crate::sources::FileRead>>,
        gone: &[i64],
        back: &[i64],
        handed: &[i64],
        new_route: Option<&str>,
        out: &mut SourceSync,
    ) -> Result<()> {
        // Every root a turn of this source can go to exists before the key lookup below is
        // prepared, so a key is looked up across all of them.
        let mut targets: HashMap<Option<String>, i64> = HashMap::new();
        for c in &router.accounts {
            let id = self.ensure_root_raw(c.provider.as_str(), &format!("{}#{}", src.key, c.id))?;
            targets.insert(Some(c.id.clone()), id);
        }
        targets.insert(None, self.ensure_root_raw(UNASSIGNED_ROOT, &format!("{}#", src.key))?);
        let roots = self.roots()?;
        let builtin: HashSet<i64> = roots
            .iter()
            .filter(|(_, p, _)| !is_source_root(p))
            .map(|r| r.0)
            .collect();
        let all_ids = roots
            .iter()
            .filter(|(_, p, _)| p != SOURCE_ROOT)
            .map(|r| r.0.to_string())
            .collect::<Vec<_>>()
            .join(",");
        let claim_roots = self.source_claim_roots(&src.key)?;
        let target_of = |d: &crate::sources::Destination| -> i64 {
            let c = router.route(d).map(|c| c.id.clone());
            targets.get(&c).copied().unwrap_or(targets[&None])
        };

        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut written = 0usize;
        {
            // The match rules changed: move every stored turn of this source to the account
            // the rules now pick. Turns are grouped by where they went and their model.
            if let Some(fp) = new_route {
                type Group = (i64, Option<i64>, i64, Option<i64>, String, String, String, Option<String>);
                let mut groups: Vec<Group> = Vec::new();
                {
                    let mut q = tx.prepare_cached(
                        "SELECT t.dest_id, t.model_id, t.file_id, COALESCE(d.provider, ''),
                                COALESCE(d.host, ''), m.raw, f.path
                         FROM (SELECT DISTINCT dest_id, model_id, file_id FROM turns WHERE root_id = ?1) t
                         LEFT JOIN dests d ON d.id = t.dest_id JOIN models m ON m.id = t.model_id
                         LEFT JOIN files f ON f.id = t.file_id",
                    )?;
                    for (rid, _, _) in &claim_roots {
                        let rows = q.query_map([rid], |r| {
                            Ok((*rid, r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?))
                        })?;
                        for row in rows {
                            groups.push(row?);
                        }
                    }
                }
                let mut mv = tx.prepare_cached(
                    "UPDATE turns SET root_id = ?1
                     WHERE root_id = ?2 AND dest_id IS ?3 AND model_id = ?4 AND file_id IS ?5",
                )?;
                for (rid, dest, model, file, provider, host, raw, path) in groups {
                    let to = target_of(&crate::sources::Destination {
                        source: crate::sources::source_name_for(src, path.as_deref().map(Path::new)),
                        provider,
                        host,
                        model: raw,
                    });
                    if to != rid {
                        out.rerouted += mv.execute(params![to, rid, dest, model, file])?;
                    }
                }
                tx.execute(
                    "INSERT INTO meta (key, value) VALUES (?1, ?2)
                     ON CONFLICT (key) DO UPDATE SET value = excluded.value",
                    params![format!("route:{}", src.key), fp],
                )?;
            }

            let mut grown = tx.prepare_cached(
                "UPDATE files SET size = ?1, mtime_ns = ?2, parsed_to = ?3, state = ?4, present = 1
                 WHERE id = ?5 AND parsed_to = ?6 AND size = ?7 AND mtime_ns = ?8 AND inode = ?9",
            )?;
            let mut reread = tx.prepare_cached(
                "UPDATE files SET size = ?1, mtime_ns = ?2, inode = ?3, parsed_to = ?4, state = ?5, present = 1
                 WHERE id = ?6 AND parsed_to = ?7 AND size = ?8 AND mtime_ns = ?9 AND inode = ?10",
            )?;
            let mut insert_file = tx.prepare_cached(
                "INSERT INTO files (root_id, path, size, mtime_ns, inode, parsed_to, state, present)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 1)
                 ON CONFLICT (path) DO NOTHING",
            )?;
            // Turns with no id of their own are keyed by where they were in the file: a file
            // read again from the start replaces them.
            let mut drop_positional =
                tx.prepare_cached("DELETE FROM turns WHERE file_id = ?1 AND key LIKE 'anon:%'")?;
            let mut lookup = tx.prepare(&format!(
                "SELECT id, root_id FROM turns WHERE key = ?1 AND root_id IN ({all_ids})"
            ))?;
            let mut insert = tx.prepare_cached(INSERT_SOURCE_TURN)?;
            let mut merge = tx.prepare_cached(MERGE_SOURCE_TURN)?;
            let mut dest_find = tx.prepare_cached("SELECT id FROM dests WHERE provider = ?1 AND host = ?2")?;
            let mut dest_add = tx.prepare_cached("INSERT INTO dests (provider, host) VALUES (?1, ?2)")?;
            let mut model_ids = HashMap::new();
            let mut folder_ids = HashMap::new();
            let mut session_ids = HashMap::new();
            let mut dest_ids: HashMap<(String, String), i64> = HashMap::new();

            for (job, p) in jobs.iter().zip(parsed.iter()) {
                let Some(p) = p else {
                    continue;
                };
                let f = &job.found;
                let state = serde_json::to_string(&p.state)?;
                let file_id = match &job.known {
                    Some(k) => {
                        let changed = if job.from > 0 {
                            grown.execute(params![
                                int(f.size), f.mtime_ns, int(p.end), state,
                                k.id, int(k.parsed_to), int(k.size), k.mtime_ns, int(k.inode)
                            ])?
                        } else {
                            reread.execute(params![
                                int(f.size), f.mtime_ns, int(f.inode), int(p.end), state,
                                k.id, int(k.parsed_to), int(k.size), k.mtime_ns, int(k.inode)
                            ])?
                        };
                        if changed == 0 {
                            continue;
                        }
                        if job.from == 0 {
                            drop_positional.execute([k.id])?;
                        }
                        k.id
                    }
                    None => {
                        let added = insert_file.execute(params![
                            file_root,
                            f.path.to_string_lossy(),
                            int(f.size),
                            f.mtime_ns,
                            int(f.inode),
                            int(p.end),
                            state
                        ])?;
                        if added == 0 {
                            continue;
                        }
                        tx.last_insert_rowid()
                    }
                };
                for (t, _) in &p.turns {
                    let existing: Option<(i64, i64)> = lookup
                        .query_row([&t.key], |r| Ok((r.get(0)?, r.get(1)?)))
                        .optional()?;
                    let c = [
                        int(t.input),
                        int(t.output),
                        int(t.cache_read),
                        int(t.cache_write),
                        int(t.cache_write_1h),
                        int(t.reasoning),
                    ];
                    match existing {
                        Some((_, root)) if builtin.contains(&root) => {
                            let e = out.skips.entry(SKIP_BUILTIN).or_default();
                            e.0 += 1;
                            e.1 += t.tokens();
                        }
                        Some((id, _)) => {
                            written += merge.execute(params![id, c[0], c[1], c[2], c[3], c[4], c[5], t.ts, t.cost])?;
                        }
                        None => {
                            let model_id = intern(&tx, &mut model_ids, Names::Models, &t.model)?;
                            let session_id = t
                                .session
                                .as_deref()
                                .map(|s| intern(&tx, &mut session_ids, Names::Sessions, s))
                                .transpose()?;
                            let folder_id = t
                                .cwd
                                .as_deref()
                                .map(|s| intern(&tx, &mut folder_ids, Names::Folders, s))
                                .transpose()?;
                            let dk = (t.provider.clone(), t.host.clone());
                            let dest_id = match dest_ids.get(&dk) {
                                Some(id) => *id,
                                None => {
                                    let id = match dest_find
                                        .query_row(params![dk.0, dk.1], |r| r.get(0))
                                        .optional()?
                                    {
                                        Some(id) => id,
                                        None => {
                                            dest_add.execute(params![dk.0, dk.1])?;
                                            tx.last_insert_rowid()
                                        }
                                    };
                                    dest_ids.insert(dk, id);
                                    id
                                }
                            };
                            let root = target_of(&crate::sources::Destination {
                                source: crate::sources::source_name_for(src, Some(&f.path)),
                                provider: t.provider.clone(),
                                host: t.host.clone(),
                                model: t.model.clone(),
                            });
                            written += insert.execute(params![
                                root, t.key, t.ts, model_id, c[0], c[1], c[2], c[3], c[4], c[5],
                                session_id, folder_id, file_id, t.cost, dest_id
                            ])?;
                        }
                    }
                }
            }
            let mut mark = tx.prepare_cached("UPDATE files SET present = ?1 WHERE id = ?2")?;
            for id in gone {
                mark.execute(params![0, id])?;
            }
            for id in back {
                mark.execute(params![1, id])?;
            }
            for id in handed {
                tx.execute("DELETE FROM turns WHERE file_id = ?1", [id])?;
                tx.execute("DELETE FROM files WHERE id = ?1", [id])?;
            }
        }
        if written >= COMPACT_AFTER_ROWS {
            tx.execute(
                "INSERT INTO meta (key, value) VALUES ('compact', '1')
                 ON CONFLICT (key) DO UPDATE SET value = excluded.value",
                [],
            )?;
        }
        tx.commit()?;
        out.written = written;
        Ok(())
    }

    /// Turns from raw log sources whose key a built-in reader has since stored too (a copy of a
    /// Claude Code or Codex log in a source's folder) are dropped, so they count once, under the
    /// built-in reader. Only the turns stored since the last check are compared. The number
    /// dropped.
    pub fn drop_builtin_copies(&mut self) -> Result<usize> {
        let mark: i64 = self
            .conn
            .query_row("SELECT value FROM meta WHERE key = 'source_dedupe_mark'", [], |r| {
                r.get::<_, String>(0)
            })
            .optional()?
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        let top: i64 = self
            .conn
            .query_row("SELECT COALESCE(MAX(id), 0) FROM turns", [], |r| r.get(0))?;
        if top == mark {
            return Ok(0);
        }
        let roots = self.roots()?;
        let builtin: Vec<String> = roots
            .iter()
            .filter(|(_, p, _)| !is_source_root(p))
            .map(|r| r.0.to_string())
            .collect();
        let claimed: Vec<String> = roots
            .iter()
            .filter(|(_, p, _)| p != SOURCE_ROOT && is_source_root(p))
            .map(|r| r.0.to_string())
            .collect();
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut dropped = 0;
        if !builtin.is_empty() && !claimed.is_empty() {
            dropped = tx.execute(
                &format!(
                    "DELETE FROM turns WHERE root_id IN ({}) AND key IN
                     (SELECT key FROM turns WHERE id > ?1 AND root_id IN ({}))",
                    claimed.join(","),
                    builtin.join(",")
                ),
                [mark],
            )?;
        }
        tx.execute(
            "INSERT INTO meta (key, value) VALUES ('source_dedupe_mark', ?1)
             ON CONFLICT (key) DO UPDATE SET value = excluded.value",
            [top.to_string()],
        )?;
        tx.commit()?;
        Ok(dropped)
    }

    /// The roots holding an `api` or `local` account's turns, from every source; for the
    /// unassigned account, every unassigned root.
    fn claimed_roots(&self, provider: Provider, account_id: &str) -> Result<Vec<i64>> {
        let unassigned = account_id == crate::sources::UNASSIGNED_ID;
        Ok(self
            .roots()?
            .into_iter()
            .filter(|(_, p, path)| {
                if unassigned {
                    p == UNASSIGNED_ROOT
                } else {
                    p == provider.as_str() && path.rsplit_once('#').is_some_and(|(_, id)| id == account_id)
                }
            })
            .map(|r| r.0)
            .collect())
    }

    /// The turns of some source roots in `[lo, hi)`, with their cost.
    fn source_rows(&self, roots: &[i64], lo: i64, hi: i64, mut f: impl FnMut(SourceRow)) -> Result<()> {
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT ts, model_id, {TURN_COLUMNS}, cost, folder_id, session_id FROM turns
             WHERE root_id = ?1 AND ts >= ?2 AND ts < ?3"
        ))?;
        for root in roots {
            let mut rows = stmt.query(params![root, lo, hi])?;
            while let Some(r) = rows.next()? {
                f(SourceRow {
                    ts: r.get(0)?,
                    model_id: r.get(1)?,
                    sums: Sums::turn(r, 2)?,
                    cost: r.get(8)?,
                    folder: r.get(9)?,
                    session: r.get(10)?,
                });
            }
        }
        Ok(())
    }

    /// An `api` or `local` account's usage over the report's windows, every turn priced by
    /// `crate::sources::turn_usd`. `price` is the account's own.
    pub fn claimed_usage(
        &self,
        provider: Provider,
        account_id: &str,
        price: Option<crate::pricing::ModelPrice>,
        w: &Window,
    ) -> Result<UsageSummary> {
        let mut summary = UsageSummary::default();
        let roots = self.claimed_roots(provider, account_id)?;
        if roots.is_empty() {
            return Ok(summary);
        }
        let charged = provider == Provider::Api && account_id != crate::sources::UNASSIGNED_ID;
        let cap = as_of().map_or(i64::MAX, |t| t.timestamp_micros().saturating_add(1));
        let names = self.model_names()?;
        let mut rows = Vec::new();
        self.source_rows(&roots, w.lo, cap, |r| rows.push(r))?;
        let add = |tm: &mut TokenMetrics, s: &Sums, usd: f64, basis: &crate::model::CostBasis| {
            s.add_to(tm, usd);
            if charged {
                tm.cost.get_or_insert_with(Default::default).add(basis);
            }
        };
        for r in rows {
            let model = names.get(&r.model_id).cloned().unwrap_or_default();
            let (usd, basis) = if charged {
                crate::sources::turn_usd(r.cost, &model, &r.sums.counts(), price)
            } else {
                (0.0, crate::model::CostBasis::default())
            };
            let day = w.day_of(r.ts);
            if r.ts >= w.c30 {
                add(&mut summary.last_30d, &r.sums, usd, &basis);
                add(summary.by_day_30d.entry(calendar::ymd(day)).or_default(), &r.sums, usd, &basis);
                add(summary.by_model_30d.entry(model.clone()).or_default(), &r.sums, usd, &basis);
            }
            if day >= w.month_first {
                add(&mut summary.month_to_date, &r.sums, usd, &basis);
            }
            if r.ts >= w.c7 {
                add(&mut summary.last_7d, &r.sums, usd, &basis);
            }
            if day >= w.today {
                add(&mut summary.today, &r.sums, usd, &basis);
            }
        }
        Ok(summary)
    }

    /// What an `api` or `local` account's turns add up to at or after `from` and before `to`
    /// (microseconds): token counts, and for an `api` account dollars as `claimed_usage` gives
    /// them (`crate::sources::turn_usd`; `price` is the account's own). For the connectors, which
    /// set these beside what a provider or a model server reports over the same span.
    pub fn claimed_span(
        &self,
        provider: Provider,
        account_id: &str,
        price: Option<crate::pricing::ModelPrice>,
        from: i64,
        to: i64,
    ) -> Result<ClaimedSpan> {
        let mut out = ClaimedSpan::default();
        let roots = self.claimed_roots(provider, account_id)?;
        if roots.is_empty() || to <= from {
            return Ok(out);
        }
        let charged = provider == Provider::Api && account_id != crate::sources::UNASSIGNED_ID;
        let names = self.model_names()?;
        self.source_rows(&roots, from, to, |r| {
            out.turns += 1;
            out.input = out.input.saturating_add(r.sums.input);
            out.output = out.output.saturating_add(r.sums.output);
            out.cache_read = out.cache_read.saturating_add(r.sums.cache_read);
            out.cache_write = out.cache_write.saturating_add(r.sums.cache_write);
            if charged {
                let model = names.get(&r.model_id).map(String::as_str).unwrap_or("");
                let (usd, basis) = crate::sources::turn_usd(r.cost, model, &r.sums.counts(), price);
                out.usd += usd;
                out.unpriced_turns += basis.unpriced_turns;
            }
        })?;
        Ok(out)
    }

    /// Every source turn ever stored, by (local month, root provider, model), with dollars as
    /// `claimed_usage` gives them: for the history, which the cached month totals leave out.
    fn source_month_sums<C: Calendar + ?Sized>(
        &self,
        days: &mut Days<C>,
        prices: &HashMap<String, crate::pricing::ModelPrice>,
    ) -> Result<Vec<(String, String, String, Sums, f64, Option<crate::model::CostBasis>)>> {
        let names = self.model_names()?;
        let mut acc: BTreeMap<(String, String, String), (Sums, f64, Option<crate::model::CostBasis>)> =
            BTreeMap::new();
        for (root_id, provider, path) in self.roots()? {
            if provider == SOURCE_ROOT || !is_source_root(&provider) {
                continue;
            }
            let account = path.rsplit_once('#').map_or("", |(_, a)| a).to_string();
            let charged = provider == Provider::Api.as_str();
            let price = prices.get(&account).copied();
            self.source_rows(&[root_id], i64::MIN, i64::MAX, |r| {
                let model = names.get(&r.model_id).cloned().unwrap_or_default();
                let month = calendar::month_key(month_at(days, r.ts));
                let e = acc.entry((month, provider.clone(), model.clone())).or_default();
                e.0.add(&r.sums);
                if charged {
                    let (usd, basis) = crate::sources::turn_usd(r.cost, &model, &r.sums.counts(), price);
                    e.1 += usd;
                    e.2.get_or_insert_with(Default::default).add(&basis);
                }
            })?;
        }
        Ok(acc
            .into_iter()
            .map(|((m, p, model), (s, usd, b))| (m, p, model, s, usd, b))
            .collect())
    }
}

/// An account's turns over a span of time, as `Ledger::claimed_span` adds them up.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct ClaimedSpan {
    pub turns: u64,
    pub input: u64,
    /// Billed output; reasoning is part of it
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    /// Dollars, for an `api` account: logged cost, else the account's price, else the price table
    pub usd: f64,
    /// Turns with no dollar figure by any of those (left out of `usd`)
    pub unpriced_turns: u64,
}

impl Sums {
    /// input, output, cache read, cache write, one-hour cache write, reasoning
    fn counts(&self) -> [u64; 6] {
        [self.input, self.output, self.cache_read, self.cache_write, self.cache_write_1h, self.reasoning]
    }
}

/* ------------------------------------------------------------------ the CLI */

#[derive(clap::Subcommand, Debug)]
pub enum LedgerAction {
    /// Row counts, date range, files and size of the usage ledger
    Stats,
    /// Read every log again. Turns whose logs have been deleted are kept unless
    /// --discard-history is given.
    Rebuild {
        /// Start from an empty ledger: turns from deleted logs are lost
        #[arg(long)]
        discard_history: bool,
    },
    /// Time the usage scan with and without the ledger
    Bench,
    /// Totals over the whole ledger by month and provider, without reading any log first
    Totals,
}

fn config_accounts(config: Option<&Path>) -> Result<Vec<AccountConfig>> {
    Ok(load_config(config)?.0.accounts)
}

/// Brings every folder in `segments` up to date, and the raw log sources in the config,
/// saying so when the ledger starts empty.
fn sync_segments(ledger: &mut Ledger, segments: &[Segment], config: Option<&Path>) -> Result<()> {
    if ledger.is_empty()? {
        eprintln!(
            "Building the usage ledger from your session logs. This happens once and can take a minute."
        );
    }
    let mut done = HashSet::new();
    for s in segments {
        if !s.provider.is_metered() && done.insert((s.provider, s.root.clone())) {
            ledger.sync(s.provider, &s.root)?;
        }
    }
    let cfg = load_config(config)?.0;
    crate::sources::sync_all(ledger, &cfg.accounts, &cfg.sources)?;
    ledger.compact_if_due()
}

fn open_for_cli() -> Result<Ledger> {
    if !enabled() {
        anyhow::bail!(
            "The usage ledger is turned off (DRAWDOWN_NO_LEDGER is set), and project and session figures come only from it."
        );
    }
    Ledger::open()
}

pub fn run_projects(config: Option<&Path>, days: u32, json: bool) -> Result<()> {
    let days = days.max(1);
    let accounts = config_accounts(config)?;
    let segments = segments_from_config(&accounts);
    let mut ledger = open_for_cli()?;
    sync_segments(&mut ledger, &segments, config)?;
    let (projects, _) = ledger.breakdown(
        &segments,
        Utc::now(),
        &BreakdownQuery {
            project_days: i64::from(days),
            session_days: 0,
            session_project: None,
            session_limit: 0,
        },
    )?;
    if json {
        let out = serde_json::json!({ "days": days, "projects": projects });
        println!("{}", serde_json::to_string_pretty(&out)?);
    } else {
        print!("{}", crate::display::render_projects(&projects, days, use_color()));
    }
    Ok(())
}

pub fn run_sessions(
    config: Option<&Path>,
    days: u32,
    project: Option<&str>,
    limit: usize,
    json: bool,
) -> Result<()> {
    let days = days.max(1);
    let accounts = config_accounts(config)?;
    let segments = segments_from_config(&accounts);
    let mut ledger = open_for_cli()?;
    sync_segments(&mut ledger, &segments, config)?;
    let (_, sessions) = ledger.breakdown(
        &segments,
        Utc::now(),
        &BreakdownQuery {
            project_days: 0,
            session_days: i64::from(days),
            session_project: project,
            session_limit: limit.max(1),
        },
    )?;
    if json {
        let out = serde_json::json!({
            "days": days,
            "project": project,
            "sessions": sessions,
        });
        println!("{}", serde_json::to_string_pretty(&out)?);
    } else {
        print!(
            "{}",
            crate::display::render_sessions(&sessions, days, project, use_color())
        );
    }
    Ok(())
}

fn use_color() -> bool {
    use std::io::IsTerminal;
    std::io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none()
}

#[derive(Debug, Serialize)]
pub struct LedgerStats {
    pub path: String,
    pub size_bytes: u64,
    pub schema: i64,
    pub turns: u64,
    pub first_turn_at: Option<String>,
    pub last_turn_at: Option<String>,
    pub files: u64,
    pub files_on_disk: u64,
    pub roots: Vec<RootStats>,
}

#[derive(Debug, Serialize)]
pub struct RootStats {
    pub provider: String,
    pub root: String,
    pub turns: u64,
    pub first_turn_at: Option<String>,
    pub last_turn_at: Option<String>,
    pub files: u64,
    pub files_on_disk: u64,
}

impl Ledger {
    pub fn stats(&self) -> Result<LedgerStats> {
        let size = |p: &Path| fs::metadata(p).map(|m| m.len()).unwrap_or(0);
        let wal = PathBuf::from(format!("{}-wal", self.path.display()));
        let mut roots = Vec::new();
        {
            let mut turns = self.conn.prepare(
                "SELECT COUNT(*), MIN(ts), MAX(ts) FROM turns WHERE root_id = ?1",
            )?;
            let mut files = self.conn.prepare(
                "SELECT COUNT(*), COALESCE(SUM(present), 0) FROM files WHERE root_id = ?1",
            )?;
            for (id, provider, root) in self.roots()? {
                let (n, a, b): (i64, Option<i64>, Option<i64>) =
                    turns.query_row([id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
                let (f, on_disk): (i64, i64) =
                    files.query_row([id], |r| Ok((r.get(0)?, r.get(1)?)))?;
                roots.push(RootStats {
                    provider,
                    root,
                    turns: uint(n),
                    first_turn_at: a.map(rfc3339),
                    last_turn_at: b.map(rfc3339),
                    files: uint(f),
                    files_on_disk: uint(on_disk),
                });
            }
        }
        let first = roots.iter().filter_map(|r| r.first_turn_at.clone()).min();
        let last = roots.iter().filter_map(|r| r.last_turn_at.clone()).max();
        Ok(LedgerStats {
            path: self.path.display().to_string(),
            size_bytes: size(self.path.as_path()) + size(wal.as_path()),
            schema: SCHEMA_VERSION,
            turns: roots.iter().map(|r| r.turns).sum(),
            first_turn_at: first,
            last_turn_at: last,
            files: roots.iter().map(|r| r.files).sum(),
            files_on_disk: roots.iter().map(|r| r.files_on_disk).sum(),
            roots,
        })
    }

    /// Forgets how far each log under these folders was read, and the turns read from logs
    /// still on disk, so the next sync reads them all again. Turns from deleted logs stay.
    fn reset_roots(&mut self, roots: &[(Provider, PathBuf)]) -> Result<()> {
        let mut ids = Vec::new();
        for (provider, root) in roots {
            if let Some(id) = self.root_id(*provider, root)? {
                let mut found = Vec::new();
                match provider {
                    Provider::Agy => walk_agy(root, UNIX_EPOCH, &mut found),
                    Provider::Grok => walk_grok(root, UNIX_EPOCH, &mut found),
                    Provider::Claude | Provider::Codex | Provider::Api | Provider::Local => {
                        walk_jsonl(root, UNIX_EPOCH, &mut found)
                    }
                }
                let on_disk: HashSet<String> = found
                    .iter()
                    .map(|f| f.path.to_string_lossy().into_owned())
                    .collect();
                ids.push((id, on_disk));
            }
        }
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        for (id, on_disk) in ids {
            let files: Vec<(i64, String)> = {
                let mut stmt = tx.prepare("SELECT id, path FROM files WHERE root_id = ?1")?;
                let rows = stmt.query_map([id], |r| Ok((r.get(0)?, r.get(1)?)))?;
                rows.collect::<rusqlite::Result<_>>()?
            };
            for (file_id, path) in files {
                if on_disk.contains(&path) {
                    tx.execute("DELETE FROM turns WHERE file_id = ?1", [file_id])?;
                    tx.execute("DELETE FROM files WHERE id = ?1", [file_id])?;
                } else {
                    tx.execute("UPDATE files SET present = 0 WHERE id = ?1", [file_id])?;
                }
            }
        }
        tx.execute("UPDATE folders SET project = NULL", [])?;
        tx.execute("DELETE FROM month_totals", [])?;
        tx.execute("DELETE FROM meta WHERE key IN ('months_cached_before', 'month_starts')", [])?;
        tx.commit()?;
        Ok(())
    }

    /// `reset_roots` for raw log sources: their files still on disk are read again whole, and
    /// their turns are routed afresh. Turns from deleted files stay.
    fn reset_sources(&mut self, sources: &[crate::sources::Source]) -> Result<()> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        for s in sources {
            let Some(root) = tx
                .query_row(
                    "SELECT id FROM roots WHERE provider = ?1 AND path = ?2",
                    params![SOURCE_ROOT, s.key],
                    |r| r.get::<_, i64>(0),
                )
                .optional()?
            else {
                continue;
            };
            let files: Vec<(i64, String)> = {
                let mut stmt = tx.prepare("SELECT id, path FROM files WHERE root_id = ?1")?;
                let rows = stmt.query_map([root], |r| Ok((r.get(0)?, r.get(1)?)))?;
                rows.collect::<rusqlite::Result<_>>()?
            };
            for (file_id, path) in files {
                if Path::new(&path).is_file() {
                    tx.execute("DELETE FROM turns WHERE file_id = ?1", [file_id])?;
                    tx.execute("DELETE FROM files WHERE id = ?1", [file_id])?;
                } else {
                    tx.execute("UPDATE files SET present = 0 WHERE id = ?1", [file_id])?;
                }
            }
            tx.execute("DELETE FROM meta WHERE key = ?1", [format!("route:{}", s.key)])?;
        }
        tx.commit()?;
        Ok(())
    }
}

pub fn run_ledger(config: Option<&Path>, action: LedgerAction, json: bool) -> Result<()> {
    match action {
        LedgerAction::Stats => {
            let ledger = Ledger::open()?;
            let s = ledger.stats()?;
            if json {
                println!("{}", serde_json::to_string_pretty(&s)?);
                return Ok(());
            }
            let day = |t: &Option<String>| t.as_deref().map(|t| t.get(..10).unwrap_or(t).to_string());
            println!("Usage ledger   {}", s.path);
            println!(
                "Size           {:.1} MB, schema {}",
                s.size_bytes as f64 / 1_048_576.0,
                s.schema
            );
            println!(
                "Turns          {}{}",
                crate::insight::commas(s.turns),
                match (day(&s.first_turn_at), day(&s.last_turn_at)) {
                    (Some(a), Some(b)) => format!(", {a} to {b}"),
                    _ => String::new(),
                }
            );
            println!(
                "Log files      {} recorded, {} still on disk",
                crate::insight::commas(s.files),
                crate::insight::commas(s.files_on_disk)
            );
            for r in &s.roots {
                println!(
                    "  {:<7} {}  {} turns, {} files ({} on disk)",
                    r.provider,
                    r.root,
                    crate::insight::commas(r.turns),
                    crate::insight::commas(r.files),
                    crate::insight::commas(r.files_on_disk)
                );
            }
            Ok(())
        }
        LedgerAction::Rebuild { discard_history } => {
            let accounts = config_accounts(config)?;
            let segments = segments_from_config(&accounts);
            let start = Instant::now();
            if discard_history {
                let p = path();
                for suffix in ["", "-wal", "-shm"] {
                    let f = PathBuf::from(format!("{}{suffix}", p.display()));
                    if f.exists() {
                        fs::remove_file(&f)
                            .with_context(|| format!("could not remove {}", f.display()))?;
                    }
                }
            }
            let mut ledger = Ledger::open()?;
            let mut roots: Vec<(Provider, PathBuf)> = Vec::new();
            for s in &segments {
                if !s.provider.is_metered() && !roots.iter().any(|(p, r)| *p == s.provider && *r == s.root) {
                    roots.push((s.provider, s.root.clone()));
                }
            }
            ledger.reset_roots(&roots)?;
            for (provider, root) in &roots {
                let st = ledger.sync(*provider, root)?;
                println!(
                    "{:<7} {}  {} files read, {} turns",
                    provider.as_str(),
                    root.display(),
                    crate::insight::commas(st.parsed as u64),
                    crate::insight::commas(st.rows as u64)
                );
            }
            let cfg = load_config(config)?.0;
            let srcs = crate::sources::configured(&cfg.sources);
            ledger.reset_sources(&srcs)?;
            for (src, st) in crate::sources::sync_all(&mut ledger, &cfg.accounts, &cfg.sources)? {
                println!(
                    "{:<7} {}  {} files read, {} turns",
                    "source",
                    src.path,
                    crate::insight::commas(st.read as u64),
                    crate::insight::commas(st.written as u64)
                );
            }
            ledger.compact()?;
            println!("Rebuilt in {:.1}s.", start.elapsed().as_secs_f64());
            Ok(())
        }
        LedgerAction::Bench => run_bench(config, json),
        LedgerAction::Totals => {
            let accounts = config_accounts(config).unwrap_or_default();
            let mut ledger = Ledger::open()?;
            let t = ledger.totals_with(reading_time(), &account_prices(&accounts))?;
            if json {
                println!("{}", serde_json::to_string_pretty(&t)?);
                return Ok(());
            }
            for m in &t.by_month {
                for p in &m.by_provider {
                    println!(
                        "{}  {:<11} {:>9} turns {:>17} tokens  ${:.6}",
                        m.month,
                        p.id,
                        crate::insight::commas(p.turns),
                        crate::insight::commas(p.total_tokens),
                        p.api_rate_usd
                    );
                }
            }
            println!(
                "all          {:>9} turns {:>17} tokens  ${:.6}",
                crate::insight::commas(t.turns),
                crate::insight::commas(t.total_tokens),
                t.api_rate_usd
            );
            Ok(())
        }
    }
}

/// Times the usage scan for every configured log folder: the ledger (bring up to date and
/// read), the per-project breakdown and history, then the direct scan. The ledger goes first so
/// its figures are those of an ordinary reading, before the direct scan has read gigabytes of
/// logs through the page cache.
fn run_bench(config: Option<&Path>, json: bool) -> Result<()> {
    let accounts = config_accounts(config)?;
    let segments = segments_from_config(&accounts);
    let mut roots: Vec<(Provider, PathBuf, Option<&AccountConfig>)> = Vec::new();
    for s in &segments {
        if s.provider.is_metered() || roots.iter().any(|(p, r, _)| *p == s.provider && *r == s.root) {
            continue;
        }
        let acc = accounts.iter().find(|a| a.enabled && account_root(a) == s.root);
        roots.push((s.provider, s.root.clone(), acc));
    }
    let ms = |t: Instant| t.elapsed().as_secs_f64() * 1000.0;
    let mut steps = Vec::new();
    let total = Instant::now();
    let mut ledger = Ledger::open()?;
    let w = Window::at(reading_time());
    for (p, root, _) in &roots {
        let t = Instant::now();
        let st = ledger.sync(*p, root)?;
        let sync_ms = ms(t);
        let t = Instant::now();
        let u = ledger.usage(*p, root, &[], &w)?;
        steps.push(serde_json::json!({"step": "ledger", "provider": p.as_str(), "root": root, "sync_ms": sync_ms, "read_ms": ms(t), "files_read": st.parsed, "bytes_read": st.bytes, "tokens_30d": u.last_30d.total_tokens}));
    }
    let usage_ms = ms(total);
    let t = Instant::now();
    let now = reading_time();
    let (projects, sessions) = ledger.breakdown(
        &segments,
        now,
        &BreakdownQuery {
            project_days: 30,
            session_days: 7,
            session_project: None,
            session_limit: SESSION_LIMIT,
        },
    )?;
    let breakdown_ms = ms(t);
    let t = Instant::now();
    let history = ledger.totals(now)?;
    drop(ledger);
    let history_ms = ms(t);
    let total = Instant::now();
    for (p, root, acc) in &roots {
        let t = Instant::now();
        let tokens = match p {
            Provider::Claude => claude::scan_claude_projects(root).last_30d.total_tokens,
            Provider::Codex => codex::scan_sessions_direct(root).last_30d.total_tokens,
            Provider::Agy => acc
                .map(|a| agy_usage::scan_direct(a).last_30d.total_tokens)
                .unwrap_or(0),
            Provider::Grok => grok::scan_direct(root).0.last_30d.total_tokens,
            // Left out above: raw log sources have no direct scan.
            Provider::Api | Provider::Local => 0,
        };
        steps.push(serde_json::json!({"step": "direct scan", "provider": p.as_str(), "root": root, "ms": ms(t), "tokens_30d": tokens}));
    }
    let direct_ms = ms(total);
    let out = serde_json::json!({
        "direct_scan_ms": direct_ms,
        "ledger_usage_ms": usage_ms,
        "breakdown_ms": breakdown_ms,
        "history_ms": history_ms,
        "projects": projects.len(),
        "sessions": sessions.len(),
        "months": history.by_month.len(),
        "steps": steps,
    });
    if json {
        println!("{}", serde_json::to_string_pretty(&out)?);
    } else {
        for s in &steps {
            println!("{s}");
        }
        println!(
            "Usage scan: direct {direct_ms:.0} ms, ledger {usage_ms:.0} ms. Projects and sessions {breakdown_ms:.0} ms, history {history_ms:.0} ms."
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::calendar::test_zones::{Minus5, NewYork, Plus9};
    use std::io::Write;

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "drawdown-ledger-{name}-{}-{}",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn ago(hours: f64) -> String {
        (Utc::now() - ChronoDuration::milliseconds((hours * 3_600_000.0) as i64))
            .to_rfc3339_opts(SecondsFormat::Millis, true)
    }

    fn claude_line(id: Option<&str>, ts: &str, model: &str, usage: (u64, u64, u64, u64, u64)) -> String {
        let (i, o, cr, cw, cw1h) = usage;
        let mut v = serde_json::json!({
            "type": "assistant",
            "timestamp": ts,
            "sessionId": "s-1",
            "cwd": "/home/u/project",
            "requestId": "req-fallback",
            "message": {
                "model": model,
                "content": [{"type": "text", "text": "not stored"}],
                "usage": {
                    "input_tokens": i, "output_tokens": o,
                    "cache_read_input_tokens": cr, "cache_creation_input_tokens": cw,
                    "cache_creation": {"ephemeral_1h_input_tokens": cw1h}
                }
            }
        });
        if let Some(id) = id {
            v["message"]["id"] = serde_json::json!(id);
        }
        v.to_string()
    }

    fn write(path: &Path, text: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn append(path: &Path, text: &str) {
        let mut f = fs::OpenOptions::new().append(true).open(path).unwrap();
        f.write_all(text.as_bytes()).unwrap();
    }

    fn same(a: &UsageSummary, b: &UsageSummary) {
        let key = |m: &TokenMetrics| {
            (
                m.input_tokens,
                m.output_tokens,
                m.cache_read_tokens,
                m.cache_write_tokens,
                m.reasoning_tokens,
                m.total_tokens,
                m.turns,
            )
        };
        let close = |x: f64, y: f64| (x - y).abs() <= 1e-9 * x.abs().max(1.0);
        for (x, y) in [
            (&a.today, &b.today),
            (&a.last_7d, &b.last_7d),
            (&a.month_to_date, &b.month_to_date),
            (&a.last_30d, &b.last_30d),
        ] {
            assert_eq!(key(x), key(y));
            assert!(close(x.estimated_api_value_usd, y.estimated_api_value_usd));
        }
        let keys = |m: &BTreeMap<String, TokenMetrics>| {
            m.iter().map(|(k, v)| (k.clone(), key(v))).collect::<Vec<_>>()
        };
        assert_eq!(keys(&a.by_model_30d), keys(&b.by_model_30d));
        assert_eq!(keys(&a.by_day_30d), keys(&b.by_day_30d));
    }

    fn read(l: &Ledger, p: Provider, root: &Path) -> UsageSummary {
        l.usage(p, root, &[], &Window::at(Utc::now())).unwrap()
    }

    #[test]
    fn claude_turns_match_the_direct_scan_and_count_once() {
        let dir = temp("claude");
        let root = dir.join("projects");
        let a = root.join("p1").join("a.jsonl");
        let b = root.join("p2").join("b.jsonl");
        let m = "claude-sonnet-4-5";
        let t1 = ago(2.0);
        let t2 = ago(24.0 * 9.0);
        write(
            &a,
            &[
                // one message streamed over three lines: the fullest copy counts
                claude_line(Some("msg_1"), &t1, m, (10, 5, 100, 50, 20)),
                claude_line(Some("msg_1"), &t1, m, (10, 5, 100, 50, 20)),
                claude_line(Some("msg_1"), &ago(1.99), m, (10, 40, 100, 50, 20)),
                // no message id: keyed by its request id
                claude_line(None, &ago(30.0), m, (1, 2, 3, 4, 0)),
                // all zero: not a billed turn
                claude_line(Some("msg_0"), &ago(3.0), m, (0, 0, 0, 0, 0)),
                // outside every window
                claude_line(Some("msg_old"), &ago(24.0 * 45.0), m, (7, 7, 7, 7, 0)),
                claude_line(Some("msg_2"), &t2, "claude-opus-4-1", (3, 300, 0, 9000, 9000)),
                r#"{"type":"user","message":{"role":"user","content":"hi"}}"#.to_string(),
            ]
            .join("\n"),
        );
        // a resumed session repeats msg_2 word for word
        write(
            &b,
            &(claude_line(Some("msg_2"), &t2, "claude-opus-4-1", (3, 300, 0, 9000, 9000)) + "\n"),
        );
        // make the copy's file the newer one, as it is in practice
        let t = File::options().write(true).open(&b).unwrap();
        t.set_modified(SystemTime::now() + Duration::from_secs(5)).unwrap();

        let mut l = Ledger::open_at(&dir.join("ledger.db")).unwrap();
        let st = l.sync(Provider::Claude, &root).unwrap();
        assert_eq!(st.parsed, 2);
        let got = read(&l, Provider::Claude, &root);
        same(&got, &claude::scan_claude_projects(&root));
        assert_eq!(got.last_30d.turns, 3);
        assert_eq!(got.last_30d.output_tokens, 40 + 2 + 300);
        // the ledger keeps the turn older than 30 days
        let n: i64 = l.conn.query_row("SELECT COUNT(*) FROM turns", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 4);
        // the copied turn stays with the session it was first logged in
        let file: String = l
            .conn
            .query_row(
                "SELECT f.path FROM turns t JOIN files f ON f.id = t.file_id WHERE t.key = 'msg_2'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(file.ends_with("a.jsonl"));
        // a second sync reads nothing
        assert_eq!(l.sync(Provider::Claude, &root).unwrap().parsed, 0);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn appended_lines_are_read_from_where_the_last_reading_stopped() {
        let dir = temp("tail");
        let root = dir.join("projects");
        let a = root.join("p").join("a.jsonl");
        let m = "claude-haiku-4-5";
        let first = claude_line(Some("msg_1"), &ago(5.0), m, (1, 10, 0, 0, 0));
        let second = claude_line(Some("msg_2"), &ago(4.0), m, (2, 20, 0, 0, 0));
        let (head, tail) = second.split_at(25);
        write(&a, &format!("{first}\n{head}"));
        let mut l = Ledger::open_at(&dir.join("ledger.db")).unwrap();
        l.sync(Provider::Claude, &root).unwrap();
        assert_eq!(read(&l, Provider::Claude, &root).last_30d.turns, 1, "a half-written line waits");

        // the line is finished, msg_1 streams more output, and a new turn arrives
        append(
            &a,
            &format!(
                "{tail}\n{}\n{}\n",
                claude_line(Some("msg_1"), &ago(4.9), m, (1, 15, 0, 0, 0)),
                claude_line(Some("msg_3"), &ago(1.0), m, (3, 30, 0, 0, 0))
            ),
        );
        let st = l.sync(Provider::Claude, &root).unwrap();
        assert!(st.bytes < fs::metadata(&a).unwrap().len(), "only the tail is read");
        let got = read(&l, Provider::Claude, &root);
        same(&got, &claude::scan_claude_projects(&root));
        assert_eq!(got.last_30d.output_tokens, 15 + 20 + 30);

        // a fresh ledger reading the whole file agrees
        let mut fresh = Ledger::open_at(&dir.join("fresh.db")).unwrap();
        fresh.sync(Provider::Claude, &root).unwrap();
        same(&read(&fresh, Provider::Claude, &root), &got);

        // a deleted log keeps its turns
        fs::remove_file(&a).unwrap();
        l.sync(Provider::Claude, &root).unwrap();
        assert_eq!(read(&l, Provider::Claude, &root).last_30d.turns, 3);
        assert_eq!(l.stats().unwrap().files_on_disk, 0);
        let _ = fs::remove_dir_all(&dir);
    }

    /// A Codex rollout: session and model lines, then two token events, logged per event or
    /// (older Codex) only as running totals.
    fn codex_lines(totals_only: bool) -> Vec<String> {
        let mut out = vec![
            serde_json::json!({"timestamp": ago(6.0), "type": "session_meta",
                "payload": {"type": "session_meta", "id": "sess-9", "cwd": "/home/u/tool"}})
            .to_string(),
            serde_json::json!({"timestamp": ago(6.0), "type": "turn_context",
                "payload": {"type": "turn_context", "model": "gpt-5.1-codex"}})
            .to_string(),
        ];
        let usage = |i: u64, c: u64, o: u64, r: u64| {
            serde_json::json!({"input_tokens": i, "cached_input_tokens": c, "output_tokens": o,
                "reasoning_output_tokens": r, "total_tokens": i + o})
        };
        let event = |h: f64, last: Option<Value>, total: Value, rl: Option<f64>| {
            let mut info = serde_json::json!({"total_token_usage": total});
            if let Some(last) = last {
                info["last_token_usage"] = last;
            }
            let mut payload = serde_json::json!({"type": "token_count", "info": info});
            if let Some(p) = rl {
                payload["rate_limits"] = serde_json::json!({
                    "primary": {"used_percent": p, "window_minutes": 300, "resets_in_seconds": 600}
                });
            }
            serde_json::json!({"timestamp": ago(h), "type": "event_msg", "payload": payload}).to_string()
        };
        if totals_only {
            out.push(event(5.0, None, usage(100, 40, 10, 2), None));
            out.push(event(4.5, None, usage(250, 100, 30, 5), Some(12.0)));
        } else {
            out.push(event(5.0, Some(usage(100, 40, 10, 2)), usage(100, 40, 10, 2), Some(10.0)));
            out.push(event(4.0, Some(usage(150, 60, 20, 3)), usage(250, 100, 30, 5), Some(20.0)));
        }
        out
    }

    #[test]
    fn codex_logs_match_the_direct_scan_read_whole_or_in_parts() {
        let dir = temp("codex");
        let root = dir.join("sessions");
        let a = root.join("2026").join("rollout-a.jsonl");
        let b = root.join("2026").join("rollout-b.jsonl");
        let la = codex_lines(false);
        let lb = codex_lines(true);
        write(&a, &(la[..3].join("\n") + "\n"));
        write(&b, &(lb[..3].join("\n") + "\n"));
        let mut l = Ledger::open_at(&dir.join("ledger.db")).unwrap();
        l.sync(Provider::Codex, &root).unwrap();
        append(&a, &(la[3..].join("\n") + "\n"));
        append(&b, &(lb[3..].join("\n") + "\n"));
        l.sync(Provider::Codex, &root).unwrap();

        let got = read(&l, Provider::Codex, &root);
        same(&got, &codex::scan_sessions_direct(&root));
        // per-event and running-total logs give the same counts, read whole or in two parts
        assert_eq!(got.last_30d.turns, 4);
        assert_eq!(got.last_30d.input_tokens, 2 * (60 + 90));
        assert_eq!(got.by_model_30d.keys().collect::<Vec<_>>(), vec!["gpt-5.1-codex"]);
        let limits = l.latest_rate_limits(&root).unwrap().unwrap().1;
        assert_eq!(limits.buckets[0].remaining_percent, 80.0);

        // An event logged twice in a row is one turn. (The direct scan counts it twice.)
        append(&a, &(la.last().unwrap().clone() + "\n"));
        l.sync(Provider::Codex, &root).unwrap();
        assert_eq!(read(&l, Provider::Codex, &root).last_30d.turns, 4);
        assert_eq!(codex::scan_sessions_direct(&root).last_30d.turns, 5);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_conversation_read_again_writes_only_what_changed() {
        use crate::providers::agy_usage::tests::write_conversation;
        let dir = temp("agy");
        let root = dir.join("conversations");
        fs::create_dir_all(&root).unwrap();
        let conv = root.join("c1.db");
        let now = Utc::now().timestamp() as u64;
        let s1 = (now - 7200, 1532, 100, 20, 0, 5, "r1");
        let s2 = (now - 3600, 1532, 10, 30, 200, 0, "r2");
        let s3 = (now - 60, 1532, 1, 2, 3, 4, "r3");
        write_conversation(&conv, &[s1, s1, s2], (1532, "gemini-4-neon"));
        let mut l = Ledger::open_at(&dir.join("ledger.db")).unwrap();
        let st = l.sync(Provider::Agy, &root).unwrap();
        assert_eq!(st.rows, 2, "a response on two steps is one turn");
        let u = read(&l, Provider::Agy, &root);
        assert_eq!(u.last_30d.turns, 2);
        assert_eq!(u.by_model_30d.keys().collect::<Vec<_>>(), vec!["gemini-4-neon"]);
        assert!(u.source.is_none(), "usage() leaves the source to its callers");

        // The conversation grows by one step: one row is written.
        write_conversation(&conv, &[s1, s1, s2, s3], (1532, "gemini-4-neon"));
        let st = l.sync(Provider::Agy, &root).unwrap();
        assert_eq!((st.parsed, st.rows), (1, 1));
        assert_eq!(read(&l, Provider::Agy, &root).last_30d.turns, 3);

        // A step disappears: its turn goes with it.
        write_conversation(&conv, &[s1, s2], (1532, "gemini-4-neon"));
        l.sync(Provider::Agy, &root).unwrap();
        let u = read(&l, Provider::Agy, &root);
        assert_eq!(u.last_30d.turns, 2);
        assert_eq!(u.last_30d.input_tokens, 110);
        let _ = fs::remove_dir_all(&dir);
    }

    /// A Grok Build usage file: (turn number, end time, model, prompt tokens, cache reads,
    /// output) per turn.
    fn grok_usage_file(session: &str, turns: &[(u32, &str, &str, u64, u64, u64)]) -> String {
        let turns: Vec<serde_json::Value> = turns
            .iter()
            .map(|&(n, at, model, prompt, cached, output)| {
                let usage = serde_json::json!({"inputTokens": prompt, "cachedReadTokens": cached, "outputTokens": output, "totalTokens": prompt + output});
                let mut t = usage.clone();
                t["turnNumber"] = serde_json::json!(n);
                t["endedAt"] = serde_json::json!(at);
                t["primaryModelId"] = serde_json::json!(model);
                t["modelUsage"] = serde_json::json!({ model: usage });
                t
            })
            .collect();
        serde_json::json!({"sessionId": session, "session": {}, "turns": turns}).to_string()
    }

    #[test]
    fn grok_sessions_read_again_replace_their_turns_and_a_bad_file_keeps_its_old_ones() {
        let dir = temp("grok");
        let root = dir.join("sessions");
        let a = root.join("%2Fhome%2Fu%2Fone").join("a").join("usage.json");
        let b = root.join("two-0123456789abcdef").join("b").join("usage.json");
        let (t1, t2, t3) = (ago(3.0), ago(2.0), ago(1.0));
        write(&a, &grok_usage_file("a", &[(1, &t1, "grok-4.7", 1000, 400, 100)]));
        write(&b, &grok_usage_file("b", &[(1, &t2, "grok-4.3", 500, 0, 50)]));
        write(&root.join("two-0123456789abcdef").join(".cwd"), "/home/u/two\n");
        let mut l = Ledger::open_at(&dir.join("ledger.db")).unwrap();
        l.sync(Provider::Grok, &root).unwrap();
        let u = read(&l, Provider::Grok, &root);
        same(&u, &grok::scan_direct(&root).0);
        assert_eq!((u.last_30d.turns, u.last_30d.input_tokens, u.last_30d.cache_read_tokens, u.last_30d.output_tokens), (2, 600 + 500, 400, 150));
        let folders: Vec<String> = l
            .conn
            .prepare("SELECT path FROM folders ORDER BY path")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(folders, ["/home/u/one", "/home/u/two"]);

        // More usage folded into turn 1 (a later end time) and a second turn: the first reading
        // of turn 1 is replaced, not added to.
        write(&a, &grok_usage_file("a", &[(1, &t2, "grok-4.7", 1500, 400, 160), (2, &t3, "grok-4.7", 200, 0, 20)]));
        l.sync(Provider::Grok, &root).unwrap();
        let u = read(&l, Provider::Grok, &root);
        same(&u, &grok::scan_direct(&root).0);
        assert_eq!((u.last_30d.turns, u.last_30d.input_tokens, u.last_30d.output_tokens), (3, 1100 + 200 + 500, 160 + 20 + 50));

        // A copy of a session (Grok Build copies the usage file when it resumes or forks one)
        // adds nothing.
        write(&root.join("%2Fhome%2Fu%2Fone").join("copy").join("usage.json"), &fs::read_to_string(&a).unwrap());
        l.sync(Provider::Grok, &root).unwrap();
        assert_eq!(read(&l, Provider::Grok, &root).last_30d.turns, 3);

        // A file in a form drawdown does not know: noted, and the turns read from it before stay.
        write(&b, r#"{"sessionId": "b", "turns": "rewritten in another form"}"#);
        l.sync(Provider::Grok, &root).unwrap();
        assert_eq!(read(&l, Provider::Grok, &root).last_30d.turns, 3);
        assert_eq!(l.grok_files(&root).unwrap(), grok::GrokFiles { found: 3, unreadable: 1 });
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_damaged_ledger_is_set_aside_and_a_newer_one_left_alone() {
        let dir = temp("damaged");
        let p = dir.join("ledger.db");
        fs::write(&p, "this is not a database ".repeat(200)).unwrap();
        let l = Ledger::open_at(&p).unwrap();
        assert!(l.is_empty().unwrap());
        drop(l);
        let aside = fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .any(|e| e.file_name().to_string_lossy().starts_with("ledger.db.unreadable-"));
        assert!(aside);

        let newer = dir.join("newer.db");
        Connection::open(&newer)
            .unwrap()
            .execute_batch("PRAGMA user_version = 99")
            .unwrap();
        assert!(Ledger::open_at(&newer).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn login_stretches_split_a_folder_without_losing_a_turn() {
        let dir = temp("split");
        let root = dir.join("projects");
        let m = "claude-sonnet-4-5";
        // logs and login marks are stamped to the millisecond
        let at = Utc
            .timestamp_millis_opt((Utc::now() - ChronoDuration::hours(3)).timestamp_millis())
            .unwrap();
        let at_s = at.to_rfc3339_opts(SecondsFormat::Millis, true);
        write(
            &root.join("p").join("a.jsonl"),
            &[
                claude_line(Some("m1"), &ago(5.0), m, (1, 1, 0, 0, 0)),
                claude_line(Some("m2"), &at_s, m, (2, 2, 0, 0, 0)),
                claude_line(Some("m3"), &ago(1.0), m, (4, 4, 0, 0, 0)),
            ]
            .join("\n"),
        );
        let mut l = Ledger::open_at(&dir.join("ledger.db")).unwrap();
        l.sync(Provider::Claude, &root).unwrap();
        let timeline = vec![(at, "a@example.com".to_string())];
        let ranges = login_ranges(&timeline);
        assert_eq!(ranges[0].1, None);
        assert_eq!(ranges[1].1, Some("a@example.com"));
        let w = Window::at(Utc::now());
        let before = l.usage(Provider::Claude, &root, &[ranges[0].0], &w).unwrap();
        let after = l.usage(Provider::Claude, &root, &[ranges[1].0], &w).unwrap();
        assert_eq!(before.last_30d.input_tokens, 1);
        assert_eq!(after.last_30d.input_tokens, 2 + 4, "a turn at the change belongs to the new login");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn projects_group_by_repository_and_sessions_list_the_costliest() {
        let dir = temp("projects");
        let home = dir.join("home");
        let repo = home.join("dev").join("app");
        fs::create_dir_all(repo.join(".git").join("worktrees").join("wt")).unwrap();
        fs::create_dir_all(repo.join("src")).unwrap();
        let wt = home.join("wt");
        fs::create_dir_all(&wt).unwrap();
        fs::write(
            wt.join(".git"),
            format!("gitdir: {}/.git/worktrees/wt\n", repo.display()),
        )
        .unwrap();
        let plain = home.join("notes").join("x");
        fs::create_dir_all(&plain).unwrap();

        let s = |p: &Path| p.to_string_lossy().into_owned();
        assert_eq!(project_group(&s(&repo.join("src")), &home), s(&repo));
        assert_eq!(project_group(&s(&wt), &home), s(&repo));
        assert_eq!(project_group(&s(&plain), &home), s(&plain));
        assert_eq!(
            project_group("/home/u/project/.claude/worktrees/feat/src", &home),
            "/home/u/project"
        );
        assert_eq!(project_group("/gone/folder/", &home), "/gone/folder");

        let names = display_names(
            &[
                "/home/u/a/app".to_string(),
                "/home/u/b/app".to_string(),
                "/home/u/tools".to_string(),
                "/home/u/site".to_string(),
                "/home/u/old/site".to_string(),
                "/srv/site".to_string(),
            ],
            Path::new("/home/u"),
        );
        assert_eq!(names["/home/u/a/app"], "a/app");
        assert_eq!(names["/home/u/b/app"], "b/app");
        assert_eq!(names["/home/u/tools"], "tools");
        // Told apart without reaching the home folder's own name.
        assert_eq!(names["/home/u/site"], "site");
        assert_eq!(names["/home/u/old/site"], "old/site");
        assert_eq!(names["/srv/site"], "srv/site");

        // two sessions in one repository (one in a worktree), one elsewhere
        let root = dir.join("projects");
        let line = |id: &str, session: &str, cwd: &Path, out: u64| {
            let mut v: Value =
                serde_json::from_str(&claude_line(Some(id), &ago(2.0), "claude-sonnet-4-5", (10, out, 0, 0, 0)))
                    .unwrap();
            v["sessionId"] = serde_json::json!(session);
            v["cwd"] = serde_json::json!(s(cwd));
            v.to_string()
        };
        write(
            &root.join("x").join("a.jsonl"),
            &[
                line("m1", "s-a", &repo.join("src"), 1000),
                line("m2", "s-b", &wt, 500),
                line("m3", "s-c", &plain, 10),
            ]
            .join("\n"),
        );
        let mut l = Ledger::open_at(&dir.join("ledger.db")).unwrap();
        l.sync(Provider::Claude, &root).unwrap();
        // group with the test's own home folder
        {
            let wanted: Vec<(i64, String)> = {
                let mut st = l.conn.prepare("SELECT id, path FROM folders").unwrap();
                let rows = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
                rows.map(|r| r.unwrap()).collect()
            };
            for (id, p) in wanted {
                l.conn
                    .execute("UPDATE folders SET project = ?1 WHERE id = ?2", params![project_group(&p, &home), id])
                    .unwrap();
            }
        }
        let seg = Segment {
            provider: Provider::Claude,
            root: root.clone(),
            range: TimeRange::ALL,
            account_id: "claude-a".into(),
            account_label: "Personal".into(),
            price: None,
        };
        let q = BreakdownQuery {
            project_days: 30,
            session_days: 7,
            session_project: None,
            session_limit: 2,
        };
        let (projects, sessions) = l.breakdown(&[seg.clone()], Utc::now(), &q).unwrap();
        assert_eq!(projects.len(), 2);
        assert_eq!(projects[0].name, "app");
        assert_eq!(projects[0].turns, 2);
        assert_eq!(projects[0].by_account[0].label, "Personal");
        assert!((projects.iter().map(|p| p.share_pct).sum::<f64>() - 100.0).abs() < 1e-9);
        assert_eq!(sessions.len(), 2, "the limit applies");
        assert_eq!(sessions[0].id, "s-a");
        assert_eq!(sessions[0].project, "app");
        assert_eq!(sessions[0].model, "claude-sonnet-4-5");

        let only = BreakdownQuery {
            session_project: Some("x"),
            session_limit: 50,
            ..q
        };
        let (_, sessions) = l.breakdown(&[seg], Utc::now(), &only).unwrap();
        assert_eq!(sessions.iter().map(|s| s.id.as_str()).collect::<Vec<_>>(), vec!["s-c"]);

        // whole-ledger totals: one month, all three turns, and the same after compaction
        let t = l.totals(Utc::now()).unwrap();
        assert_eq!(t.turns, 3);
        assert_eq!(t.by_month.last().unwrap().by_provider[0].id, "claude");
        l.compact().unwrap();
        assert_eq!(l.totals(Utc::now()).unwrap().turns, 3);
        let page: i64 = l.conn.query_row("PRAGMA page_size", [], |r| r.get(0)).unwrap();
        assert_eq!(page, 16384);
        let _ = fs::remove_dir_all(&dir);
    }

    /// A version 1 ledger, as an earlier drawdown wrote it, with turns in two months.
    fn v1_ledger(path: &Path) {
        let c = Connection::open(path).unwrap();
        c.execute_batch(SCHEMA_V1).unwrap();
        c.execute_batch(
            "INSERT INTO roots (id, provider, path) VALUES (1, 'claude', '/home/u/.claude/projects'), (2, 'codex', '/home/u/.codex/sessions');
             INSERT INTO models (id, raw) VALUES (1, 'claude-opus-4-8'), (2, 'gpt-5.6-luna');
             INSERT INTO turns (root_id, key, ts, model_id, input, output, cache_read, cache_write, cache_write_1h, reasoning)
             VALUES (1, 'a', 1772000000000000, 1, 10, 200, 3000, 400, 100, 0),
                    (1, 'b', 1775000000000000, 1, 20, 300, 4000, 0, 0, 0),
                    (2, 'c', 1775000000000001, 2, 500, 60, 1000, 0, 0, 30);
             INSERT INTO month_totals VALUES ('2026-02', 'claude', 'claude-opus-4-8', 1, 10, 200, 3000, 400, 100);
             INSERT INTO meta (key, value) VALUES ('months_cached_before', '2026-03');
             PRAGMA user_version = 1;",
        )
        .unwrap();
    }

    #[test]
    fn a_version_1_ledger_is_migrated_in_place_with_every_total_unchanged() {
        let dir = temp("migrate");
        let path = dir.join("ledger.db");
        v1_ledger(&path);
        let sums = |c: &Connection| -> Vec<(String, String, i64, i64)> {
            let mut st = c
                .prepare(
                    "SELECT strftime('%Y-%m', t.ts / 1000000, 'unixepoch'), r.provider, COUNT(*),
                            SUM(input + output + cache_read + cache_write)
                     FROM turns t JOIN roots r ON r.id = t.root_id GROUP BY 1, 2 ORDER BY 1, 2",
                )
                .unwrap();
            st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap()
        };
        let before = sums(&Connection::open(&path).unwrap());
        let mut l = Ledger::open_at(&path).unwrap();
        let version: i64 = l.conn.query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap();
        assert_eq!(version, SCHEMA_VERSION);
        assert_eq!(sums(&l.conn), before);
        // The new columns start empty on every old row; the cached month stays as it was.
        let nulls: i64 = l
            .conn
            .query_row("SELECT COUNT(*) FROM turns WHERE cost IS NULL AND dest_id IS NULL", [], |r| r.get(0))
            .unwrap();
        assert_eq!(nulls, 3);
        let april = Utc.with_ymd_and_hms(2026, 4, 15, 0, 0, 0).unwrap();
        let by_month = |t: &LedgerTotals| -> Vec<(String, u64, u64)> {
            t.by_month
                .iter()
                .flat_map(|m| m.by_provider.iter().map(move |p| (format!("{} {}", m.month, p.id), p.turns, p.total_tokens)))
                .collect()
        };
        // Months in UTC, as that ledger's were: the same totals.
        let t = l.totals_on(&Utc, april, &HashMap::new()).unwrap();
        assert_eq!(
            by_month(&t),
            vec![
                ("2026-02 claude".to_string(), 1, 3610),
                ("2026-03 claude".to_string(), 1, 4320),
                ("2026-03 codex".to_string(), 1, 1560),
            ]
        );
        assert!(t.by_month.iter().all(|m| m.usage_charges.is_none()));
        // Nine hours ahead, the turns at 23:33 UTC on 31 March are in April.
        let t = l.totals_on(&Plus9, april, &HashMap::new()).unwrap();
        assert_eq!(
            by_month(&t),
            vec![
                ("2026-02 claude".to_string(), 1, 3610),
                ("2026-04 claude".to_string(), 1, 4320),
                ("2026-04 codex".to_string(), 1, 1560),
            ]
        );
        drop(l);
        // Opening it again changes nothing.
        let l = Ledger::open_at(&path).unwrap();
        assert_eq!(sums(&l.conn), before);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_migration_that_fails_leaves_the_ledger_where_it_is() {
        let dir = temp("migrate-fail");
        let path = dir.join("ledger.db");
        v1_ledger(&path);
        // A column the migration adds is already there: the migration fails part way.
        Connection::open(&path).unwrap().execute_batch("ALTER TABLE turns ADD COLUMN dest_id INTEGER;").unwrap();
        assert!(Ledger::open_at(&path).is_err());
        let names: Vec<String> = fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert!(names.iter().all(|n| !n.contains("unreadable")), "{names:?}");
        let c = Connection::open(&path).unwrap();
        let (v, n): (i64, i64) = (
            c.query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap(),
            c.query_row("SELECT COUNT(*) FROM turns", [], |r| r.get(0)).unwrap(),
        );
        assert_eq!((v, n), (1, 3), "rolled back whole: still version 1, every turn there");
        let has_cost: i64 = c
            .query_row("SELECT COUNT(*) FROM pragma_table_info('turns') WHERE name = 'cost'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(has_cost, 0);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn window_edges_are_exact_to_the_microsecond() {
        // Days in UTC here: the zone is named, so the test reads the same on every machine.
        let now = Utc.with_ymd_and_hms(2026, 3, 31, 15, 0, 0).unwrap() + ChronoDuration::nanoseconds(1500);
        let w = Window::on(&Utc, now);
        let cutoff = now - ChronoDuration::days(30);
        assert_eq!(w.c30, cutoff.timestamp_micros() + 1);
        // on the 31st the 30-day window starts after the 1st of the month
        assert!(w.lo < w.c30);
        assert_eq!(calendar::ymd(w.month_first), "2026-03-01");
        assert_eq!(calendar::ymd(w.today), "2026-03-31");
        assert_eq!(w.month_start(), Utc.with_ymd_and_hms(2026, 3, 1, 0, 0, 0).unwrap());
        assert_eq!(w.today_start(), Utc.with_ymd_and_hms(2026, 3, 31, 0, 0, 0).unwrap());
        // Five hours behind UTC, the month and the day begin five hours later.
        let w = Window::on(&Minus5, now);
        assert_eq!(w.month_start(), Utc.with_ymd_and_hms(2026, 3, 1, 5, 0, 0).unwrap());
        assert_eq!(w.today_start(), Utc.with_ymd_and_hms(2026, 3, 31, 5, 0, 0).unwrap());
        assert_eq!(w.day_key(w.today_start() - ChronoDuration::microseconds(1)), "2026-03-30");
        assert_eq!(w.day_key(w.today_start()), "2026-03-31");
    }

    /// A ledger with one Claude turn (output 1, nothing else) at each of these times.
    fn ledger_with_turns(name: &str, times: &[&str]) -> (PathBuf, PathBuf, Ledger) {
        let dir = temp(name);
        let root = dir.join("projects");
        let lines: Vec<String> = times
            .iter()
            .enumerate()
            .map(|(i, t)| claude_line(Some(&format!("msg_{i}")), t, "claude-sonnet-4-5", (0, 1, 0, 0, 0)))
            .collect();
        write(&root.join("p").join("a.jsonl"), &lines.join("\n"));
        let mut l = Ledger::open_at(&dir.join("ledger.db")).unwrap();
        l.sync(Provider::Claude, &root).unwrap();
        (dir, root, l)
    }

    fn at(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
    }

    fn days_of(u: &UsageSummary) -> Vec<(String, u64)> {
        u.by_day_30d.iter().map(|(k, v)| (k.clone(), v.turns)).collect()
    }

    #[test]
    fn half_past_midnight_utc_in_new_york_is_still_the_evening_before() {
        let (dir, root, l) = ledger_with_turns(
            "local-today",
            &[
                "2026-12-10T04:30:00Z", // 23:30 on 9 Dec, five hours behind
                "2026-12-10T05:30:00Z", // 00:30 on 10 Dec
                "2026-12-10T23:00:00Z", // 18:00 on 10 Dec
                "2026-12-11T00:10:00Z", // 19:10 on 10 Dec, already 11 Dec in UTC
            ],
        );
        let now = at("2026-12-11T00:30:00Z");
        // Seen from five hours behind UTC (and from New York, in winter): today is 10 Dec.
        for w in [Window::on(&Minus5, now), Window::on(&NewYork, now)] {
            let u = l.usage(Provider::Claude, &root, &[], &w).unwrap();
            assert_eq!(u.today.turns, 3, "the evening before counts in today");
            assert_eq!(u.month_to_date.turns, 4);
            assert_eq!(days_of(&u), vec![("2026-12-09".into(), 1), ("2026-12-10".into(), 3)]);
        }
        // In UTC, today began half an hour ago.
        let u = l.usage(Provider::Claude, &root, &[], &Window::on(&Utc, now)).unwrap();
        assert_eq!(u.today.turns, 1);
        assert_eq!(days_of(&u), vec![("2026-12-10".into(), 3), ("2026-12-11".into(), 1)]);
        // The rolling windows do not move with the zone.
        assert_eq!(u.last_7d.turns, 4);
        assert_eq!(u.last_30d.turns, 4);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn this_month_begins_at_the_local_first() {
        let (dir, root, l) = ledger_with_turns(
            "local-month",
            &[
                "2026-11-01T03:00:00Z", // 31 Oct, 22:00, five hours behind
                "2026-11-01T06:00:00Z", // 1 Nov, 01:00
                "2026-12-01T01:00:00Z", // 30 Nov, 20:00; 1 Dec in UTC
            ],
        );
        let now = at("2026-12-01T03:00:00Z"); // 30 Nov, 22:00
        let u = l.usage(Provider::Claude, &root, &[], &Window::on(&Minus5, now)).unwrap();
        assert_eq!(u.month_to_date.turns, 2, "November, from 1 Nov 05:00 UTC");
        assert_eq!(u.today.turns, 1);
        let u = l.usage(Provider::Claude, &root, &[], &Window::on(&Utc, now)).unwrap();
        assert_eq!(u.month_to_date.turns, 1, "December in UTC");
        // The history by month agrees with month-to-date: the same calendar.
        let mut l = l;
        let t = l.totals_on(&Minus5, now, &HashMap::new()).unwrap();
        let months: Vec<(String, u64)> = t.by_month.iter().map(|m| (m.month.clone(), m.turns)).collect();
        assert_eq!(months, vec![("2026-10".into(), 1), ("2026-11".into(), 2)]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn days_follow_the_clock_change_and_a_summer_evening_stays_on_its_day() {
        let (dir, root, l) = ledger_with_turns(
            "local-dst",
            &[
                "2026-10-31T03:59:00Z", // 23:59 EDT on 30 Oct
                "2026-11-01T04:30:00Z", // 00:30 EDT on 1 Nov
                "2026-11-02T04:30:00Z", // 23:30 EST, still 1 Nov (a 25-hour day)
                "2026-11-02T05:30:00Z", // 00:30 EST on 2 Nov
            ],
        );
        let now = at("2026-11-02T06:00:00Z"); // 01:00 EST on 2 Nov
        let u = l.usage(Provider::Claude, &root, &[], &Window::on(&NewYork, now)).unwrap();
        assert_eq!(u.today.turns, 1);
        // 1 Nov runs 25 hours, from 04:00 UTC to 05:00 UTC the next day.
        assert_eq!(
            days_of(&u),
            vec![("2026-10-30".into(), 1), ("2026-11-01".into(), 2), ("2026-11-02".into(), 1)]
        );
        // On a summer evening at 23:30 EDT the turn is on that day, not the next (as one fixed
        // winter offset would put it).
        let (dir2, root2, l2) = ledger_with_turns("local-summer", &["2026-07-15T03:30:00Z"]);
        let u = l2.usage(Provider::Claude, &root2, &[], &Window::on(&NewYork, at("2026-07-20T12:00:00Z"))).unwrap();
        assert_eq!(days_of(&u), vec![("2026-07-14".into(), 1)]);
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&dir2);
    }

    #[test]
    fn the_month_history_is_summed_again_when_the_time_zone_changes() {
        let (dir, _root, mut l) = ledger_with_turns(
            "local-history",
            &[
                "2026-10-15T12:00:00Z",
                "2026-11-30T23:00:00Z", // 30 Nov in UTC and five hours behind; 1 Dec in Tokyo
                "2026-12-01T03:00:00Z", // 30 Nov five hours behind; 1 Dec in UTC and Tokyo
                "2027-01-10T12:00:00Z",
            ],
        );
        let now = at("2027-01-15T12:00:00Z");
        let months = |l: &mut Ledger, cal: &dyn Calendar| -> Vec<(String, u64)> {
            let t = l.totals_on(cal, now, &HashMap::new()).unwrap();
            assert_eq!(t.turns, 4, "every turn counted once");
            assert_eq!(t.by_month.iter().map(|m| m.turns).sum::<u64>(), t.turns);
            t.by_month.iter().map(|m| (m.month.clone(), m.turns)).collect()
        };
        let utc = vec![("2026-10".into(), 1), ("2026-11".into(), 1), ("2026-12".into(), 1), ("2027-01".into(), 1)];
        assert_eq!(months(&mut l, &Utc), utc);
        let cached = |l: &Ledger| -> i64 { l.conn.query_row("SELECT COUNT(*) FROM month_totals", [], |r| r.get(0)).unwrap() };
        assert_eq!(cached(&l), 3, "the past months are cached");
        assert_eq!(months(&mut l, &Utc), utc, "and read back the same");
        assert_eq!(months(&mut l, &Minus5), vec![("2026-10".into(), 1), ("2026-11".into(), 2), ("2027-01".into(), 1)]);
        assert_eq!(months(&mut l, &Plus9), vec![("2026-10".into(), 1), ("2026-12".into(), 2), ("2027-01".into(), 1)]);
        assert_eq!(months(&mut l, &Utc), utc);
        // A turn written later into a cached month is counted there.
        let starts = read_month_starts(&l.conn).unwrap().unwrap();
        assert_eq!(starts.first().unwrap().0, "2026-10");
        assert_eq!(starts.last().unwrap().0, "2027-01");
        append(
            &dir.join("projects").join("p").join("a.jsonl"),
            &format!("\n{}\n", claude_line(Some("late"), "2026-11-20T12:00:00Z", "claude-sonnet-4-5", (0, 1, 0, 0, 0))),
        );
        l.sync(Provider::Claude, &dir.join("projects")).unwrap();
        let t = l.totals_on(&Utc, now, &HashMap::new()).unwrap();
        assert_eq!(t.by_month.iter().find(|m| m.month == "2026-11").unwrap().turns, 2);
        let _ = fs::remove_dir_all(&dir);
    }
}
