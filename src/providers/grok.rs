//! Grok Build (xAI's coding CLI), read from the files it keeps in its home folder: `~/.grok`, or
//! the folder `GROK_HOME` names. drawdown never starts the CLI to take a reading, and never opens
//! its login file (`auth.json`): it only checks whether that file is there.
//!
//! Usage. Every session keeps `sessions/<working folder, URL-encoded>/<session id>/usage.json`,
//! rewritten whole after each prompt, with one entry per prompt (a "turn") and the tokens by
//! model inside it. A turn's `inputTokens` is the whole prompt, cache reads and cache writes
//! included, and `reasoningTokens` is a part of `outputTokens`, so drawdown takes the cached parts
//! out of the input and never adds reasoning to the output (see `split`). drawdown counts one turn
//! per prompt and model, whatever number of model calls the prompt made. A subagent runs as a
//! session of its own, but Grok Build also adds its tokens to the parent's prompt, so subagent
//! sessions are skipped. A fork starts with a copy of its parent's turns; those (they ended before
//! the fork) are skipped in the fork.
//!
//! The limit. On every prompt Grok Build fetches the plan's billing snapshot and logs it to
//! `logs/unified.jsonl` as `billing: fetched credits config`. The newest such line gives the one
//! limit (weekly or monthly, by the plan), the plan's name and any prepaid balance. A reading is
//! as fresh as the last Grok session.
//!
//! Written from Grok Build's published 1.x source (github.com/xai-org/grok-build) and its docs on
//! 11 December 2026. If a later Grok Build writes these files differently, the account says so in
//! one sentence and shows no figures from the files it cannot read.

use crate::config::{expand_tilde, home_dir};
use crate::model::{
    AccountConfig, AccountSnapshot, AuthStatus, BillingCycle, CreditBalance, Provider, QuotaBucket,
    UsageSummary,
};
use crate::providers::claude::{summarize_turns, TurnRecord};
use crate::providers::resolve_binary;
use chrono::{DateTime, SecondsFormat, Utc};
use serde::Deserialize;
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// The `source` of the limit and of the prepaid balance read from Grok Build's log.
pub const LOG_SOURCE: &str = "grok-log";
/// The message Grok Build logs with each billing snapshot (`extensions/billing.rs`).
const BILLING_MSG: &str = "billing: fetched credits config";
/// What a session marked as a subagent's starts its `session_kind` with.
const SUBAGENT_KIND: &str = "subagent";
/// The model a turn is counted under when its usage file names none.
const UNNAMED_MODEL: &str = "grok";

/// The account's Grok Build home: its `profile_dir`, else `GROK_HOME` from its own environment
/// settings or drawdown's, else `~/.grok`, as the Codex provider treats `CODEX_HOME`.
pub fn resolve_grok_home(account: &AccountConfig) -> PathBuf {
    if let Some(dir) = account.profile_dir.as_deref().filter(|d| !d.trim().is_empty()) {
        return expand_tilde(dir);
    }
    if let Some(dir) = account.env.get("GROK_HOME").filter(|d| !d.trim().is_empty()) {
        return expand_tilde(dir);
    }
    default_home()
}

/// `GROK_HOME` from drawdown's own environment, else `~/.grok`.
fn default_home() -> PathBuf {
    match std::env::var("GROK_HOME") {
        Ok(dir) if !dir.trim().is_empty() => expand_tilde(&dir),
        _ => home_dir().join(".grok"),
    }
}

pub fn sessions_dir(home: &Path) -> PathBuf {
    home.join("sessions")
}

pub fn log_path(home: &Path) -> PathBuf {
    home.join("logs").join("unified.jsonl")
}

/// The Grok account a first run and `drawdown init` add when this machine has a Grok Build home
/// with a `sessions` folder.
pub fn detected_account() -> Option<AccountConfig> {
    default_account_for(&default_home())
}

fn default_account_for(home: &Path) -> Option<AccountConfig> {
    if !sessions_dir(home).is_dir() {
        return None;
    }
    Some(AccountConfig {
        id: "grok-default".to_string(),
        provider: Provider::Grok,
        label: "Grok".to_string(),
        account_identifier: None,
        plan: String::new(),
        monthly_cost_usd: 0.0,
        billing_cycle: BillingCycle::Monthly,
        renewal_day: None,
        payment_method: None,
        manual_credits: None,
        cli_path: None,
        profile_dir: None,
        env: BTreeMap::new(),
        enabled: true,
        notes: Some(
            "Reads Grok Build's session usage files and the plan readings in its log (~/.grok)".to_string(),
        ),
        rules: Default::default(),
        connector: Default::default(),
    })
}

/* ------------------------------------------------------------- usage files */

/// Token counts as `usage.json` writes them (`UsageSummary` in
/// `xai-grok-shell/src/session/usage_file.rs`). Fields drawdown does not use are ignored.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Counts {
    #[serde(default)]
    input_tokens: u64,
    #[serde(default)]
    output_tokens: u64,
    #[serde(default)]
    cached_read_tokens: u64,
    #[serde(default)]
    cache_creation_tokens: u64,
    #[serde(default)]
    reasoning_tokens: u64,
    #[serde(default)]
    primary_model_id: Option<String>,
    #[serde(default)]
    model_usage: BTreeMap<String, Counts>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct TurnEntry {
    turn_number: u32,
    #[serde(default)]
    ended_at: String,
    #[serde(flatten)]
    usage: Counts,
}

/// `SessionUsageFile`. Grok Build 1.x always writes `turns`, so a file without it is not one.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct UsageFile {
    #[serde(default)]
    session_id: String,
    #[serde(default)]
    updated_at: String,
    turns: Vec<TurnEntry>,
}

/// One prompt's tokens on one model, as drawdown counts them.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct GrokTurn {
    /// The turn's number, end time and model: the same in a copy of the file, so a turn read
    /// twice is one turn, and new when Grok Build folds more usage into a turn.
    pub key: String,
    pub ts: DateTime<Utc>,
    pub model: String,
    /// Prompt tokens not read from or written to the cache
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    /// The part of `output` that was reasoning
    pub reasoning: u64,
}

/// One session's usage file, read.
#[derive(Debug, Default)]
pub(crate) struct GrokSession {
    pub turns: Vec<GrokTurn>,
    pub session: Option<String>,
    /// The working folder the session ran in
    pub project: Option<String>,
}

#[derive(Debug)]
pub(crate) enum ReadError {
    /// The file could not be read just now (gone, or being replaced): try again next time.
    Io,
    /// The file is not what Grok Build 1.x writes.
    Unexpected,
}

/// What `summary.json` beside the usage file says, read leniently (the file has many fields).
#[derive(Default)]
struct SummaryFacts {
    id: Option<String>,
    cwd: Option<String>,
    kind: Option<String>,
    forked_at: Option<DateTime<Utc>>,
    model: Option<String>,
}

fn read_summary(dir: &Path) -> SummaryFacts {
    let Some(v) = fs::read(dir.join("summary.json"))
        .ok()
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
    else {
        return SummaryFacts::default();
    };
    let text = |x: Option<&Value>| x.and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(String::from);
    SummaryFacts {
        id: text(v.pointer("/info/id")),
        cwd: text(v.pointer("/info/cwd")),
        kind: text(v.get("session_kind")),
        forked_at: text(v.get("forked_at")).and_then(|s| parse_time(&s)),
        model: text(v.get("current_model_id")),
    }
}

fn parse_time(s: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(s.trim()).ok().map(|t| t.with_timezone(&Utc))
}

/// The working folder a sessions folder stands for: its name URL-decoded when that gives an
/// absolute path, else the `.cwd` file Grok Build writes beside a long name's short form
/// (`decode_cwd_from_dirname` in `xai-grok-config/src/paths.rs`).
fn folder_cwd(dir: &Path) -> Option<String> {
    let name = dir.file_name()?.to_str()?;
    if let Some(decoded) = percent_decode(name) {
        if decoded.starts_with('/') || (cfg!(windows) && decoded.chars().nth(1) == Some(':')) {
            return Some(decoded);
        }
    }
    fs::read_to_string(dir.join(".cwd"))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn percent_decode(s: &str) -> Option<String> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' {
            let hex = s.get(i + 1..i + 3)?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// A prompt's tokens split into drawdown's kinds. Grok Build's `inputTokens` is the whole prompt:
/// cache reads and cache writes are parts of it, so they come out of the uncached input.
/// Reasoning is a part of output and stays there.
fn split(c: &Counts) -> [u64; 5] {
    [
        c.input_tokens
            .saturating_sub(c.cached_read_tokens)
            .saturating_sub(c.cache_creation_tokens),
        c.output_tokens,
        c.cached_read_tokens,
        c.cache_creation_tokens,
        c.reasoning_tokens.min(c.output_tokens),
    ]
}

/// One turn's rows: one per model it used. Any tokens of the turn that its models do not
/// account for go to its main model, so the rows always add up to the turn.
fn turn_rows(turn: &TurnEntry, ts: DateTime<Utc>, fallback_model: &str) -> Vec<GrokTurn> {
    let mut by_model: BTreeMap<String, [u64; 4]> = BTreeMap::new();
    let mut add = |model: &str, c: [u64; 4]| {
        let e = by_model.entry(model.to_string()).or_default();
        for k in 0..4 {
            e[k] = e[k].saturating_add(c[k]);
        }
    };
    // Raw counts per model: prompt (whole), output, cache read, cache write.
    let raw = |c: &Counts| [c.input_tokens, c.output_tokens, c.cached_read_tokens, c.cache_creation_tokens];
    let mut reasoning: BTreeMap<String, u64> = BTreeMap::new();
    let mut listed = [0u64; 4];
    let mut listed_reasoning = 0u64;
    for (model, c) in &turn.usage.model_usage {
        let r = raw(c);
        add(model, r);
        for k in 0..4 {
            listed[k] = listed[k].saturating_add(r[k]);
        }
        *reasoning.entry(model.clone()).or_default() += c.reasoning_tokens;
        listed_reasoning = listed_reasoning.saturating_add(c.reasoning_tokens);
    }
    let whole = raw(&turn.usage);
    let rest: [u64; 4] = std::array::from_fn(|k| whole[k].saturating_sub(listed[k]));
    if rest.iter().any(|&n| n > 0) || turn.usage.reasoning_tokens > listed_reasoning {
        let model = turn
            .usage
            .primary_model_id
            .as_deref()
            .filter(|m| !m.trim().is_empty())
            .unwrap_or(fallback_model);
        add(model, rest);
        *reasoning.entry(model.to_string()).or_default() +=
            turn.usage.reasoning_tokens.saturating_sub(listed_reasoning);
    }
    by_model
        .into_iter()
        .filter_map(|(model, c)| {
            let counts = Counts {
                input_tokens: c[0],
                output_tokens: c[1],
                cached_read_tokens: c[2],
                cache_creation_tokens: c[3],
                reasoning_tokens: reasoning.get(&model).copied().unwrap_or(0),
                ..Counts::default()
            };
            let [input, output, cache_read, cache_write, reasoning] = split(&counts);
            if input == 0 && output == 0 && cache_read == 0 && cache_write == 0 {
                return None;
            }
            Some(GrokTurn {
                key: format!("{}@{}#{}", turn.turn_number, turn.ended_at.trim(), model),
                ts,
                model,
                input,
                output,
                cache_read,
                cache_write,
                reasoning,
            })
        })
        .collect()
}

/// Reads one session's `usage.json` (`path`) and the `summary.json` beside it. `mtime` dates a
/// turn whose end time is missing.
pub(crate) fn read_session(path: &Path, mtime: SystemTime) -> Result<GrokSession, ReadError> {
    let bytes = fs::read(path).map_err(|_| ReadError::Io)?;
    let file: UsageFile = serde_json::from_slice(&bytes).map_err(|_| ReadError::Unexpected)?;
    let dir = path.parent().unwrap_or(Path::new(""));
    let summary = read_summary(dir);
    let project = summary.cwd.clone().or_else(|| dir.parent().and_then(folder_cwd));
    let session = Some(file.session_id.trim().to_string())
        .filter(|s| !s.is_empty())
        .or(summary.id.clone())
        .or_else(|| dir.file_name().map(|n| n.to_string_lossy().into_owned()));
    // A subagent's tokens are also in its parent's turns.
    if summary.kind.as_deref().is_some_and(|k| k.starts_with(SUBAGENT_KIND)) {
        return Ok(GrokSession { turns: Vec::new(), session, project });
    }
    let fallback_ts = parse_time(&file.updated_at).unwrap_or_else(|| DateTime::<Utc>::from(mtime));
    let fallback_model = summary.model.as_deref().unwrap_or(UNNAMED_MODEL);
    let mut turns = Vec::new();
    for t in &file.turns {
        let ts = parse_time(&t.ended_at).unwrap_or(fallback_ts);
        // A fork's copy of its parent's turns: counted in the parent.
        if summary.forked_at.is_some_and(|f| ts <= f) {
            continue;
        }
        turns.extend(turn_rows(t, ts, fallback_model));
    }
    Ok(GrokSession { turns, session, project })
}

/// How many usage files a reading found, and how many of those were not what Grok Build 1.x
/// writes.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub struct GrokFiles {
    pub found: usize,
    pub unreadable: usize,
}

/// Every `<cwd folder>/<session>/usage.json` under a sessions folder, with its time of change.
pub(crate) fn usage_files(sessions: &Path) -> Vec<(PathBuf, fs::Metadata)> {
    let mut out = Vec::new();
    let Ok(folders) = fs::read_dir(sessions) else {
        return out;
    };
    for folder in folders.flatten() {
        let Ok(sessions) = fs::read_dir(folder.path()) else {
            continue;
        };
        for s in sessions.flatten() {
            let path = s.path().join("usage.json");
            if let Ok(meta) = fs::metadata(&path) {
                if meta.is_file() {
                    out.push((path, meta));
                }
            }
        }
    }
    out
}

/// The usage without the ledger: every usage file changed in the last 31 days is read again.
pub(crate) fn scan_direct(sessions: &Path) -> (UsageSummary, GrokFiles) {
    let cutoff = SystemTime::now()
        .checked_sub(Duration::from_secs(31 * 86_400))
        .unwrap_or(SystemTime::UNIX_EPOCH);
    let mut files = GrokFiles::default();
    let mut turns: HashMap<String, TurnRecord> = HashMap::new();
    let mut recent = false;
    for (path, meta) in usage_files(sessions) {
        let mtime = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
        if mtime < cutoff {
            continue;
        }
        recent = true;
        match read_session(&path, mtime) {
            Ok(s) => {
                files.found += 1;
                for t in s.turns {
                    turns.entry(t.key).or_insert(TurnRecord {
                        ts: t.ts,
                        model: t.model,
                        input: t.input,
                        output: t.output,
                        cache_read: t.cache_read,
                        cache_write: t.cache_write,
                        reasoning: t.reasoning,
                        cache_write_1h: 0,
                    });
                }
            }
            Err(ReadError::Unexpected) => {
                files.found += 1;
                files.unreadable += 1;
            }
            Err(ReadError::Io) => {}
        }
    }
    let turns: Vec<TurnRecord> = turns.into_values().collect();
    let mut usage = summarize_turns(&turns);
    usage.source = recent.then(|| sessions.display().to_string());
    (usage, files)
}

/* --------------------------------------------------------------- the limit */

/// The newest billing snapshot in Grok Build's log, as drawdown uses it.
#[derive(Debug, Clone, PartialEq)]
pub struct Billing {
    /// The log line's time: when Grok Build fetched it
    pub at: DateTime<Utc>,
    /// Share of the period's included usage spent, 0 to 100
    pub used_percent: f64,
    /// "weekly", "monthly" or "daily"
    pub window: &'static str,
    /// The end of the period, when the snapshot gives it
    pub resets_at: Option<DateTime<Utc>>,
    /// The plan's name (`subscriptionTier`)
    pub tier: Option<String>,
    /// Prepaid credit left, in dollars, when above zero
    pub prepaid_usd: Option<f64>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum LogRead {
    /// No log file
    Missing,
    /// A log with no billing snapshot in it
    NoSnapshot,
    /// Billing snapshots, none of them in the form drawdown knows
    Unreadable,
    Snapshot(Billing),
}

/// A `Cent` (`{"val": <USD cents>}`) in dollars. Grok Build writes `val` as a number; a string
/// of digits is taken too. proto3 leaves out a zero, so `{}` is $0. None when absent or not a
/// `Cent`.
fn cents_usd(v: Option<&Value>) -> Option<f64> {
    let obj = v?.as_object()?;
    match obj.get("val") {
        None | Some(Value::Null) => Some(0.0),
        Some(Value::Number(n)) => n.as_f64().map(|c| c / 100.0),
        Some(Value::String(s)) => s.trim().parse::<f64>().ok().map(|c| c / 100.0),
        Some(_) => None,
    }
}

fn window_of(period_type: Option<&str>, start: Option<DateTime<Utc>>, end: Option<DateTime<Utc>>) -> Option<&'static str> {
    if let Some(t) = period_type.map(str::to_ascii_uppercase) {
        if t.contains("WEEK") {
            return Some("weekly");
        }
        if t.contains("MONTH") {
            return Some("monthly");
        }
    }
    // Any other period is named by its length.
    let days = (end? - start?).num_hours() as f64 / 24.0;
    if (6.0..=8.0).contains(&days) {
        Some("weekly")
    } else if (27.0..=32.0).contains(&days) {
        Some("monthly")
    } else if (0.9..=1.1).contains(&days) {
        Some("daily")
    } else {
        None
    }
}

/// One log line's billing snapshot, if it is one drawdown can use. `Err` for a billing line
/// that is not in the form drawdown knows; `Ok(None)` for any other line.
fn billing_line(line: &str) -> Result<Option<Billing>, ()> {
    if !line.contains(BILLING_MSG) {
        return Ok(None);
    }
    let Ok(v) = serde_json::from_str::<Value>(line) else {
        // A line cut off while Grok Build was still writing or trimming the log.
        return Ok(None);
    };
    if v.get("msg").and_then(Value::as_str) != Some(BILLING_MSG) {
        return Ok(None);
    }
    let at = v.get("ts").and_then(Value::as_str).and_then(parse_time).ok_or(())?;
    let ctx = v.get("ctx").ok_or(())?;
    let config = ctx.get("config").and_then(Value::as_object).ok_or(())?;
    let period = config.get("currentPeriod").and_then(Value::as_object);
    let time = |o: Option<&serde_json::Map<String, Value>>, k: &str| {
        o.and_then(|o| o.get(k)).and_then(Value::as_str).and_then(parse_time)
    };
    let (start, end) = (time(period, "start"), time(period, "end"));
    let used_percent = match config.get("creditUsagePercent") {
        Some(Value::Number(n)) => n.as_f64().ok_or(())?,
        Some(Value::Null) | None if period.is_some() => {
            // The credits shape (it has a period) leaves the share out when it is zero, as
            // proto3 leaves out every zero (`Cent` in extensions/billing.rs says the same).
            0.0
        }
        Some(Value::Null) | None => {
            // The older shape: dollars used of a monthly allowance.
            let limit = cents_usd(config.get("monthlyLimit")).filter(|l| *l > 0.0).ok_or(())?;
            // A zero `used` is left out too.
            let used = cents_usd(config.get("used")).unwrap_or(0.0);
            used / limit * 100.0
        }
        Some(_) => return Err(()),
    };
    if !used_percent.is_finite() {
        return Err(());
    }
    let window = match period {
        Some(_) => window_of(period.and_then(|p| p.get("type")).and_then(Value::as_str), start, end).ok_or(())?,
        // The older shape's allowance is monthly.
        None => "monthly",
    };
    let resets_at = end.or_else(|| time(Some(config), "billingPeriodEnd"));
    let tier = ctx
        .get("subscriptionTier")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from);
    let prepaid_usd = cents_usd(config.get("prepaidBalance")).filter(|d| *d > 0.0);
    Ok(Some(Billing {
        at,
        used_percent: used_percent.clamp(0.0, 100.0),
        window,
        resets_at,
        tier,
        prepaid_usd,
    }))
}

/// The newest billing snapshot in Grok Build's log (by the time on its line).
pub fn read_billing_log(path: &Path) -> LogRead {
    let Ok(bytes) = fs::read(path) else {
        return LogRead::Missing;
    };
    let text = String::from_utf8_lossy(&bytes);
    let mut newest: Option<Billing> = None;
    let mut bad = 0usize;
    for line in text.lines() {
        match billing_line(line) {
            Ok(Some(b)) => {
                if newest.as_ref().map_or(true, |n| b.at >= n.at) {
                    newest = Some(b);
                }
            }
            Ok(None) => {}
            Err(()) => bad += 1,
        }
    }
    match newest {
        Some(b) => LogRead::Snapshot(b),
        None if bad > 0 => LogRead::Unreadable,
        None => LogRead::NoSnapshot,
    }
}

fn window_name(window: &str) -> &'static str {
    match window {
        "weekly" => "Weekly",
        "monthly" => "Monthly",
        "daily" => "Daily",
        _ => "Plan usage",
    }
}

/// The limit a snapshot gives at `now`. A period that has ended since Grok Build logged it has
/// reset: shown full, as the Claude provider shows a window that rolled over since its reading.
fn bucket_of(b: &Billing, now: DateTime<Utc>) -> QuotaBucket {
    let mut bucket = QuotaBucket {
        id: format!("grok-{}", b.window),
        // One limit for every model, named for the provider as Codex's is.
        group: "Grok".to_string(),
        name: window_name(b.window).to_string(),
        window: b.window.to_string(),
        remaining_percent: 100.0 - b.used_percent,
        used_percent: b.used_percent,
        resets_at: b.resets_at.map(|t| t.to_rfc3339_opts(SecondsFormat::Secs, true)),
        description: None,
        source: LOG_SOURCE.to_string(),
    };
    if b.resets_at.is_some_and(|r| r <= now) {
        bucket.remaining_percent = 100.0;
        bucket.used_percent = 0.0;
        bucket.description = Some(
            "The period has reset since Grok Build last logged its plan (waiting for the next Grok session)".to_string(),
        );
    }
    bucket
}

/* ------------------------------------------------------------------ reading */

const SESSIONS_UNREADABLE: &str = "Grok Build's session files are not in the form drawdown knows (it reads what Grok Build 1.x writes), so no usage is shown.";
const LOG_UNREADABLE: &str = "Grok Build's log has plan readings drawdown cannot read (it reads what Grok Build 1.x writes), so no limit is shown.";

pub async fn collect(account: &AccountConfig) -> AccountSnapshot {
    let acc = account.clone();
    let now = Utc::now();
    match tokio::task::spawn_blocking(move || read_account(&acc, now)).await {
        Ok(snap) => snap,
        Err(_) => {
            let mut snap = read_nothing(account, now);
            snap.auth_status = AuthStatus::Error;
            snap.hint = Some("drawdown could not read Grok Build's files this time.".to_string());
            snap
        }
    }
}

fn read_nothing(account: &AccountConfig, now: DateTime<Utc>) -> AccountSnapshot {
    AccountSnapshot {
        account: account.clone(),
        collected_at: now.to_rfc3339(),
        auth_status: AuthStatus::NotInstalled,
        detected_plan: None,
        detected_monthly_cost_usd: None,
        detected_renewal_day: None,
        effective_monthly_cost_usd: 0.0,
        cost_is_auto: false,
        detected_identity: account.account_identifier.clone(),
        buckets: Vec::new(),
        credits: account.manual_credits.iter().cloned().collect(),
        usage: UsageSummary::default(),
        token_spend: Default::default(),
        quota_updated_at: None,
        hint: None,
        warnings: Vec::new(),
        reported: None,
    }
}

/// One reading of a Grok account, from its files only. Blocking.
pub(crate) fn read_account(account: &AccountConfig, now: DateTime<Utc>) -> AccountSnapshot {
    let home = resolve_grok_home(account);
    let sessions = sessions_dir(&home);
    let (usage, files) = crate::ledger::grok_usage(&sessions).unwrap_or_else(|| scan_direct(&sessions));
    let log = read_billing_log(&log_path(&home));
    let bin = resolve_binary("grok", account.cli_path.as_deref());
    // Whether there is a login: the file is looked for, never opened.
    let signed_in = home.join("auth.json").is_file();
    assess(account, now, &home, usage, files, log, bin.is_some(), signed_in)
}

/// The snapshot from what was read: the rules, apart from the file system.
#[allow(clippy::too_many_arguments)]
fn assess(
    account: &AccountConfig,
    now: DateTime<Utc>,
    home: &Path,
    mut usage: UsageSummary,
    files: GrokFiles,
    log: LogRead,
    has_cli: bool,
    signed_in: bool,
) -> AccountSnapshot {
    let mut snap = read_nothing(account, now);
    let sessions_unreadable = files.found > 0 && files.unreadable == files.found;
    if sessions_unreadable {
        usage = UsageSummary::default();
    } else if files.unreadable > 0 {
        snap.warnings.push(format!(
            "{} of {} Grok Build session files are not in the form drawdown knows; their usage is left out.",
            files.unreadable, files.found
        ));
    }
    snap.usage = usage;
    let login = if account.profile_dir.is_some() || account.env.contains_key("GROK_HOME") {
        format!("GROK_HOME={} grok login", home.display())
    } else {
        "grok login".to_string()
    };

    let (status, hint) = match &log {
        LogRead::Snapshot(b) => {
            snap.buckets.push(bucket_of(b, now));
            snap.quota_updated_at = Some(b.at.to_rfc3339());
            snap.detected_plan = b.tier.clone();
            snap.detected_monthly_cost_usd = b
                .tier
                .as_deref()
                .and_then(|t| crate::pricing::infer_monthly_price(Provider::Grok, t));
            if let Some(usd) = b.prepaid_usd {
                snap.credits.insert(
                    0,
                    CreditBalance {
                        remaining: usd,
                        total: None,
                        unit: "USD".to_string(),
                        unlimited: false,
                        source: LOG_SOURCE.to_string(),
                        label: Some("Prepaid credits".to_string()),
                    },
                );
            }
            if sessions_unreadable {
                snap.warnings.push(SESSIONS_UNREADABLE.to_string());
            }
            // Whatever the login now: the reading stands as of the session that logged it.
            (AuthStatus::LocalAndHook, None)
        }
        _ if sessions_unreadable => (AuthStatus::Error, Some(SESSIONS_UNREADABLE.to_string())),
        LogRead::Unreadable => (AuthStatus::Error, Some(LOG_UNREADABLE.to_string())),
        _ if !has_cli && !home.is_dir() => (
            AuthStatus::NotInstalled,
            Some("Install Grok Build (the `grok` command), then run `grok login` in a terminal.".to_string()),
        ),
        _ if signed_in => (
            AuthStatus::LocalOnly,
            Some("Grok Build has not logged a plan reading here yet. It writes one each time you use it, so the limit appears after your next Grok session.".to_string()),
        ),
        _ => (
            AuthStatus::NeedsAuth,
            Some(format!("This Grok Build home has no login. Run `{login}` in a terminal.")),
        ),
    };
    snap.auth_status = status;
    snap.hint = hint;
    snap
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// A Grok Build home under the temp dir, removed when dropped.
    struct Home(PathBuf);
    impl Home {
        fn new(name: &str) -> Home {
            let dir = std::env::temp_dir().join(format!("drawdown-grok-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Home(dir)
        }
        /// Writes `sessions/<folder>/<id>/usage.json` (and `summary.json` when given).
        fn session(&self, folder: &str, id: &str, usage: &Value, summary: Option<Value>) -> PathBuf {
            let dir = self.0.join("sessions").join(folder).join(id);
            fs::create_dir_all(&dir).unwrap();
            if let Some(s) = summary {
                fs::write(dir.join("summary.json"), serde_json::to_vec_pretty(&s).unwrap()).unwrap();
            }
            let path = dir.join("usage.json");
            fs::write(&path, serde_json::to_vec_pretty(usage).unwrap()).unwrap();
            path
        }
        fn log(&self, lines: &[String]) {
            fs::create_dir_all(self.0.join("logs")).unwrap();
            fs::write(log_path(&self.0), lines.join("\n") + "\n").unwrap();
        }
    }
    impl Drop for Home {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn account(home: &Path) -> AccountConfig {
        let mut a = default_account_for(home).unwrap_or_else(|| {
            fs::create_dir_all(sessions_dir(home)).unwrap();
            default_account_for(home).unwrap()
        });
        a.profile_dir = Some(home.display().to_string());
        a
    }

    fn summary(id: &str, cwd: &str, extra: Value) -> Value {
        let mut s = json!({
            "info": {"id": id, "cwd": cwd},
            "session_summary": "",
            "created_at": "2026-12-01T09:00:00Z",
            "updated_at": "2026-12-01T10:00:00Z",
            "num_messages": 4,
            "current_model_id": "grok-4.7"
        });
        for (k, v) in extra.as_object().unwrap() {
            s[k] = v.clone();
        }
        s
    }

    /// Two turns on two models, as `usage_file.rs` writes them.
    fn two_turns() -> Value {
        json!({
            "sessionId": "s-one",
            "updatedAt": "2026-12-09T10:05:00.123456789+00:00",
            "session": {"inputTokens": 1, "outputTokens": 1},
            "turns": [
                {
                    "turnNumber": 1,
                    "endedAt": "2026-12-09T10:00:00.5+00:00",
                    "inputTokens": 50000, "outputTokens": 2000, "cachedReadTokens": 41000,
                    "cacheCreationTokens": 1000, "reasoningTokens": 400, "totalTokens": 52000,
                    "modelCalls": 3, "turnCount": 1, "primaryModelId": "grok-4.7",
                    "modelUsage": {
                        "grok-4.7": {"inputTokens": 45000, "outputTokens": 1800, "cachedReadTokens": 40000,
                                      "cacheCreationTokens": 1000, "reasoningTokens": 400, "totalTokens": 46800, "modelCalls": 2},
                        "grok-4.3": {"inputTokens": 5000, "outputTokens": 200, "cachedReadTokens": 1000,
                                      "totalTokens": 5200, "modelCalls": 1}
                    }
                },
                {
                    "turnNumber": 2,
                    "endedAt": "2026-12-09T10:05:00.123456789+00:00",
                    "inputTokens": 7210, "outputTokens": 1893, "cachedReadTokens": 0,
                    "reasoningTokens": 412, "totalTokens": 9103, "costUsdTicks": 120000000,
                    "usageIsIncomplete": true, "primaryModelId": "grok-4.7",
                    "modelUsage": {"grok-4.7": {"inputTokens": 7210, "outputTokens": 1893, "reasoningTokens": 412}}
                }
            ]
        })
    }

    fn total(turns: &[GrokTurn]) -> u64 {
        turns.iter().map(|t| t.input + t.output + t.cache_read + t.cache_write).sum()
    }

    #[test]
    fn a_turn_is_split_by_model_with_the_cached_parts_taken_out_of_the_input() {
        let home = Home::new("split");
        let path = home.session("%2Fhome%2Fu%2Fproject", "s-one", &two_turns(), None);
        let s = read_session(&path, SystemTime::now()).unwrap();
        // Turn 1, Grok 4.7: 45,000 prompt tokens of which 40,000 cache reads and 1,000 cache
        // writes, so 4,000 uncached. Reasoning 400 stays inside the output of 1,800.
        let t = s.turns.iter().find(|t| t.model == "grok-4.7" && t.key.starts_with("1@")).unwrap();
        assert_eq!((t.input, t.cache_read, t.cache_write, t.output, t.reasoning), (4_000, 40_000, 1_000, 1_800, 400));
        // Grok 4.3 in the same turn: 5,000 prompt, 1,000 of it cached.
        let t = s.turns.iter().find(|t| t.model == "grok-4.3").unwrap();
        assert_eq!((t.input, t.cache_read, t.cache_write, t.output, t.reasoning), (4_000, 1_000, 0, 200, 0));
        // Nothing is counted twice: every turn adds up to its prompt plus its output, which is
        // the file's own totalTokens (input + output), and reasoning is never added on top.
        let turn1: Vec<GrokTurn> = s.turns.iter().filter(|t| t.key.starts_with("1@")).cloned().collect();
        assert_eq!(total(&turn1), 52_000);
        let turn2: Vec<GrokTurn> = s.turns.iter().filter(|t| t.key.starts_with("2@")).cloned().collect();
        assert_eq!(total(&turn2), 9_103);
        assert_eq!(turn2[0].reasoning, 412);
        // A turn flagged incomplete still counts.
        assert_eq!(s.turns.len(), 3);
        assert_eq!(s.session.as_deref(), Some("s-one"));
        // No summary.json: the project is the folder's name, URL-decoded.
        assert_eq!(s.project.as_deref(), Some("/home/u/project"));
        assert_eq!(s.turns[0].ts, parse_time("2026-12-09T10:00:00.5Z").unwrap());
    }

    #[test]
    fn tokens_no_model_accounts_for_go_to_the_turns_main_model() {
        let usage = json!({"sessionId": "s", "turns": [
            {"turnNumber": 1, "endedAt": "2026-12-09T10:00:00Z", "inputTokens": 3000, "outputTokens": 300,
             "cachedReadTokens": 1000, "primaryModelId": "grok-4.6",
             "modelUsage": {"grok-4.3": {"inputTokens": 1000, "outputTokens": 100}}},
            {"turnNumber": 2, "endedAt": "2026-12-09T11:00:00Z", "inputTokens": 500, "outputTokens": 50}
        ]});
        let home = Home::new("rest");
        let path = home.session("%2Fhome%2Fu%2Fp", "s", &usage, Some(summary("s", "/home/u/p", json!({"current_model_id": "grok-4.5"}))));
        let s = read_session(&path, SystemTime::now()).unwrap();
        let by = |key: &str| s.turns.iter().find(|t| t.key == key).cloned().unwrap();
        assert_eq!((by("1@2026-12-09T10:00:00Z#grok-4.3").input, by("1@2026-12-09T10:00:00Z#grok-4.3").output), (1_000, 100));
        // The rest of turn 1: 2,000 prompt tokens, 1,000 of them cached, and 200 output.
        let rest = by("1@2026-12-09T10:00:00Z#grok-4.6");
        assert_eq!((rest.input, rest.cache_read, rest.output), (1_000, 1_000, 200));
        // A turn with no models listed and no main model: the session's current model.
        assert_eq!(by("2@2026-12-09T11:00:00Z#grok-4.5").input, 500);
        assert_eq!(total(&s.turns), 3_300 + 550);
    }

    #[test]
    fn subagent_sessions_are_skipped_and_a_fork_counts_only_its_own_turns() {
        let home = Home::new("forks");
        let sub = home.session("%2Fhome%2Fu%2Fp", "child", &two_turns(), Some(summary("child", "/home/u/p", json!({"session_kind": "subagent"}))));
        assert!(read_session(&sub, SystemTime::now()).unwrap().turns.is_empty());
        // Forked between the two turns: the copy of turn 1 is the parent's.
        let fork = home.session(
            "%2Fhome%2Fu%2Fp",
            "fork",
            &two_turns(),
            Some(summary("fork", "/home/u/p", json!({"session_kind": "fork", "parent_session_id": "s-one", "forked_at": "2026-12-09T10:01:00Z"}))),
        );
        let f = read_session(&fork, SystemTime::now()).unwrap();
        assert_eq!(f.turns.len(), 1);
        assert!(f.turns[0].key.starts_with("2@"));
    }

    #[test]
    fn a_long_folder_name_is_read_from_its_cwd_file() {
        let home = Home::new("cwd");
        let path = home.session("project-0123456789abcdef", "s", &two_turns(), None);
        fs::write(path.parent().unwrap().parent().unwrap().join(".cwd"), "/home/u/a/very/long/project\n").unwrap();
        assert_eq!(read_session(&path, SystemTime::now()).unwrap().project.as_deref(), Some("/home/u/a/very/long/project"));
        // summary.json's cwd wins when it is there.
        let path = home.session("%2Fhome%2Fu%2Fold", "t", &two_turns(), Some(summary("t", "/home/u/new", json!({}))));
        assert_eq!(read_session(&path, SystemTime::now()).unwrap().project.as_deref(), Some("/home/u/new"));
    }

    #[test]
    fn a_usage_file_not_in_grok_build_1x_form_is_unexpected() {
        let home = Home::new("odd");
        for (i, body) in [
            "not json".to_string(),
            json!({"sessionId": "x"}).to_string(),
            json!({"turns": "many"}).to_string(),
            json!({"turns": [{"turnNumber": 1, "inputTokens": "lots"}]}).to_string(),
            json!({"usage": {"input": 1}}).to_string(),
        ]
        .iter()
        .enumerate()
        {
            let dir = home.0.join("sessions").join("f").join(format!("s{i}"));
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("usage.json"), body).unwrap();
            assert!(matches!(read_session(&dir.join("usage.json"), SystemTime::now()), Err(ReadError::Unexpected)), "{body}");
        }
        // An empty session is fine.
        let ok = home.session("f", "empty", &json!({"sessionId": "e", "turns": []}), None);
        assert!(read_session(&ok, SystemTime::now()).unwrap().turns.is_empty());
    }

    fn billing(ts: &str, config: Value, tier: Option<&str>) -> String {
        json!({"ts": ts, "src": "shell", "pid": 4242, "ver": "1.0.0", "lvl": "info", "msg": BILLING_MSG,
               "ctx": {"config": config, "onDemandEnabled": true, "subscriptionTier": tier}})
        .to_string()
    }

    fn weekly(pct: Option<f64>, start: &str, end: &str) -> Value {
        let mut c = json!({
            "currentPeriod": {"type": "USAGE_PERIOD_TYPE_WEEKLY", "start": start, "end": end},
            "onDemandCap": {"val": 5000}, "onDemandUsed": {}, "prepaidBalance": {"val": 1250},
            "isUnifiedBillingUser": true, "historyLen": 3
        });
        if let Some(p) = pct {
            c["creditUsagePercent"] = json!(p);
        }
        c
    }

    #[test]
    fn the_newest_billing_snapshot_gives_the_limit_the_plan_and_the_prepaid_balance() {
        let home = Home::new("log");
        home.log(&[
            json!({"ts": "2026-12-09T08:00:00.000Z", "src": "shell", "lvl": "info", "msg": "session started"}).to_string(),
            billing("2026-12-09T09:00:00.000Z", weekly(Some(10.0), "2026-12-07T00:00:00Z", "2026-12-14T00:00:00Z"), Some("SuperGrok")),
            billing("2026-12-10T15:30:00.000Z", weekly(Some(42.5), "2026-12-07T00:00:00Z", "2026-12-14T00:00:00Z"), Some("SuperGrok Heavy")),
            json!({"ts": "2026-12-10T15:31:00.000Z", "src": "grok-pager", "lvl": "warn", "msg": "billing: upstream error", "ctx": {"status": 503}}).to_string(),
            // Logged earlier, written later: the time on the line decides.
            billing("2026-12-08T09:00:00.000Z", weekly(Some(90.0), "2026-12-07T00:00:00Z", "2026-12-14T00:00:00Z"), None),
            "{\"ts\": \"2026-12-10T16:00:00.000Z\", \"msg\": \"billing: fetched cre".to_string(),
        ]);
        let LogRead::Snapshot(b) = read_billing_log(&log_path(&home.0)) else { panic!("no snapshot") };
        assert_eq!(b.at, parse_time("2026-12-10T15:30:00Z").unwrap());
        assert_eq!((b.used_percent, b.window, b.tier.as_deref(), b.prepaid_usd), (42.5, "weekly", Some("SuperGrok Heavy"), Some(12.5)));
        assert_eq!(b.resets_at, parse_time("2026-12-14T00:00:00Z"));

        let now = parse_time("2026-12-11T12:00:00Z").unwrap();
        let snap = assess(&account(&home.0), now, &home.0, UsageSummary::default(), GrokFiles::default(), LogRead::Snapshot(b.clone()), false, true);
        assert_eq!(snap.auth_status, AuthStatus::LocalAndHook);
        let k = &snap.buckets[0];
        assert_eq!((k.id.as_str(), k.name.as_str(), k.window.as_str(), k.remaining_percent, k.used_percent), ("grok-weekly", "Weekly", "weekly", 57.5, 42.5));
        assert_eq!(k.resets_at.as_deref(), Some("2026-12-14T00:00:00Z"));
        assert_eq!(snap.quota_updated_at.as_deref(), Some("2026-12-10T15:30:00+00:00"));
        assert_eq!(snap.detected_plan.as_deref(), Some("SuperGrok Heavy"));
        // The plan's price is not guessed from its name.
        assert_eq!(snap.detected_monthly_cost_usd, None);
        assert_eq!((snap.credits[0].remaining, snap.credits[0].source.as_str()), (12.5, LOG_SOURCE));
        assert!(crate::insight::covers_all_models(Provider::Grok, &k.id));
        // Named for the provider, as Codex's is, so no model family is shown with it.
        assert_eq!((k.group.as_str(), crate::insight::group_label(&snap, k).as_str()), ("Grok", ""));
        let (label, _, why) = crate::insight::state_of(&snap);
        assert_eq!(label, "As of last use");
        assert!(why.contains("read from the log Grok Build writes each time you use it"), "{why}");
    }

    #[test]
    fn a_period_that_ended_since_the_snapshot_has_reset() {
        let b = Billing {
            at: parse_time("2026-12-05T09:00:00Z").unwrap(),
            used_percent: 80.0,
            window: "weekly",
            resets_at: parse_time("2026-12-07T00:00:00Z"),
            tier: None,
            prepaid_usd: None,
        };
        let k = bucket_of(&b, parse_time("2026-12-08T00:00:00Z").unwrap());
        assert_eq!((k.remaining_percent, k.used_percent), (100.0, 0.0));
        assert!(k.description.as_deref().unwrap().contains("reset"));
        assert_eq!(k.resets_at.as_deref(), Some("2026-12-07T00:00:00Z"));
        // Before the end it stands as logged.
        let k = bucket_of(&b, parse_time("2026-12-06T00:00:00Z").unwrap());
        assert_eq!(k.remaining_percent, 20.0);
    }

    #[test]
    fn other_snapshot_shapes_are_read_as_their_source_says() {
        // A zero share is left out, as proto3 leaves out zeros; a monthly period.
        let line = billing("2026-12-01T00:00:01.000Z", json!({"currentPeriod": {"type": "USAGE_PERIOD_TYPE_MONTHLY", "start": "2026-12-01T00:00:00Z", "end": "2027-01-01T00:00:00Z"}}), None);
        let b = billing_line(&line).unwrap().unwrap();
        assert_eq!((b.used_percent, b.window, b.prepaid_usd), (0.0, "monthly", None));
        // The older shape: dollars used of a monthly allowance, amounts as numbers or digits.
        let line = billing("2026-12-02T00:00:00.000Z", json!({"monthlyLimit": {"val": 5000}, "used": {"val": "1250"}, "billingPeriodEnd": "2026-12-31T00:00:00Z"}), None);
        let b = billing_line(&line).unwrap().unwrap();
        assert_eq!((b.used_percent, b.window), (25.0, "monthly"));
        assert_eq!(b.resets_at, parse_time("2026-12-31T00:00:00Z"));
        // A period type drawdown does not know is named by its length.
        let line = billing("2026-12-02T00:00:00.000Z", json!({"creditUsagePercent": 5, "currentPeriod": {"type": "USAGE_PERIOD_TYPE_SEVEN_DAY", "start": "2026-12-01T00:00:00Z", "end": "2026-12-08T00:00:00Z"}}), None);
        assert_eq!(billing_line(&line).unwrap().unwrap().window, "weekly");
        // Not in a form drawdown knows: no config, a share that is not a number, no period length.
        for config in [Value::Null, json!({"creditUsagePercent": "half", "currentPeriod": {}}), json!({"creditUsagePercent": 5, "currentPeriod": {"type": "X"}})] {
            assert!(billing_line(&billing("2026-12-02T00:00:00.000Z", config.clone(), None)).is_err(), "{config}");
        }
        let home = Home::new("badlog");
        home.log(&[billing("2026-12-02T00:00:00.000Z", Value::Null, None)]);
        assert_eq!(read_billing_log(&log_path(&home.0)), LogRead::Unreadable);
        home.log(&[json!({"ts": "2026-12-02T00:00:00.000Z", "msg": "hello"}).to_string()]);
        assert_eq!(read_billing_log(&log_path(&home.0)), LogRead::NoSnapshot);
        assert_eq!(read_billing_log(&home.0.join("nothing.jsonl")), LogRead::Missing);
    }

    #[test]
    fn each_state_has_its_own_sentence() {
        let home = Home::new("states");
        let now = parse_time("2026-12-11T12:00:00Z").unwrap();
        let a = account(&home.0);
        let used = |n: u64| {
            let mut u = UsageSummary::default();
            u.last_30d.total_tokens = n;
            u
        };
        let files = |found, unreadable| GrokFiles { found, unreadable };
        // Sessions and a login, no snapshot yet: waiting for a reading.
        let s = assess(&a, now, &home.0, used(10), files(2, 0), LogRead::Missing, false, true);
        assert_eq!(s.auth_status, AuthStatus::LocalOnly);
        assert!(s.hint.as_deref().unwrap().contains("after your next Grok session"));
        assert_eq!(s.usage.last_30d.total_tokens, 10);
        // No login: run grok login, with this home's GROK_HOME.
        let s = assess(&a, now, &home.0, used(10), files(2, 0), LogRead::NoSnapshot, true, false);
        assert_eq!(s.auth_status, AuthStatus::NeedsAuth);
        assert!(s.hint.as_deref().unwrap().contains(&format!("GROK_HOME={} grok login", home.0.display())));
        // Neither the command nor the home.
        let gone = home.0.join("missing");
        let s = assess(&a, now, &gone, UsageSummary::default(), files(0, 0), LogRead::Missing, false, false);
        assert_eq!(s.auth_status, AuthStatus::NotInstalled);
        assert_eq!(crate::insight::state_of(&s).0, "CLI not found");
        // Every usage file in another form: one sentence, and no numbers.
        let s = assess(&a, now, &home.0, used(10), files(3, 3), LogRead::NoSnapshot, true, true);
        assert_eq!(s.auth_status, AuthStatus::Error);
        assert_eq!(s.usage.last_30d.total_tokens, 0);
        assert_eq!(crate::insight::state_of(&s).2, SESSIONS_UNREADABLE);
        // Some of them: the rest still count, with a warning.
        let s = assess(&a, now, &home.0, used(10), files(3, 1), LogRead::NoSnapshot, true, true);
        assert_eq!((s.auth_status, s.usage.last_30d.total_tokens, s.warnings.len()), (AuthStatus::LocalOnly, 10, 1));
        // A log whose plan readings are in another form.
        let s = assess(&a, now, &home.0, used(10), files(1, 0), LogRead::Unreadable, true, true);
        assert_eq!((s.auth_status, s.hint.as_deref()), (AuthStatus::Error, Some(LOG_UNREADABLE)));
    }

    #[test]
    fn a_reading_never_opens_the_login_file() {
        // A login file that would break any parser that read it, in a home with two sessions in
        // two folders and a log. The reading uses it only to know there is a login.
        let home = Home::new("auth");
        fs::write(home.0.join("auth.json"), b"\xff\xfe not json, and not to be read {{{").unwrap();
        home.session("%2Fhome%2Fu%2Fone", "s1", &two_turns(), Some(summary("s1", "/home/u/one", json!({}))));
        let mut other = two_turns();
        other["sessionId"] = json!("s2");
        home.session("two-0123456789abcdef", "s2", &other, None);
        fs::write(home.0.join("sessions").join("two-0123456789abcdef").join(".cwd"), "/home/u/two").unwrap();
        home.log(&[billing("2026-12-10T15:30:00.000Z", weekly(Some(20.0), "2026-12-07T00:00:00Z", "2026-12-14T00:00:00Z"), Some("Premium"))]);
        let (usage, files) = scan_direct(&sessions_dir(&home.0));
        assert_eq!(files, GrokFiles { found: 2, unreadable: 0 });
        let snap = assess(
            &account(&home.0),
            parse_time("2026-12-11T12:00:00Z").unwrap(),
            &home.0,
            usage,
            files,
            read_billing_log(&log_path(&home.0)),
            false,
            home.0.join("auth.json").is_file(),
        );
        assert_eq!(snap.auth_status, AuthStatus::LocalAndHook);
        assert_eq!(snap.buckets[0].remaining_percent, 80.0);
        // By construction too: outside comments, the reader names the login file once, to see
        // whether it is there.
        let src = include_str!("grok.rs");
        let code = &src[..src.find("#[cfg(test)]").unwrap()];
        let uses: Vec<&str> = code.lines().map(str::trim).filter(|l| !l.starts_with("//") && l.contains("auth.json")).collect();
        assert_eq!(uses, vec!["let signed_in = home.join(\"auth.json\").is_file();"]);
    }

    #[test]
    fn a_home_with_sessions_is_found_on_a_first_run() {
        let home = Home::new("detect");
        assert!(default_account_for(&home.0).is_none());
        fs::create_dir_all(sessions_dir(&home.0)).unwrap();
        let a = default_account_for(&home.0).unwrap();
        assert_eq!((a.id.as_str(), a.provider, a.profile_dir.as_deref()), ("grok-default", Provider::Grok, None));
    }

    #[test]
    fn the_home_follows_the_profile_folder_then_grok_home() {
        let home = Home::new("resolve");
        let mut a = account(&home.0);
        a.profile_dir = Some("/home/u/.grok-work".into());
        assert_eq!(resolve_grok_home(&a), PathBuf::from("/home/u/.grok-work"));
        a.profile_dir = None;
        a.env.insert("GROK_HOME".into(), "/home/u/.grok-env".into());
        assert_eq!(resolve_grok_home(&a), PathBuf::from("/home/u/.grok-env"));
    }
}
