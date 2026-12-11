//! Raw log sources: token usage read from any harness's logs, worked out from the shape of the
//! data rather than from a reader per tool.
//!
//! A source is a file, a folder or a glob of logs in JSON Lines or whole-file JSON. Every object
//! that carries token counts (under any of the common spellings, on the line, under `usage`,
//! `message.usage`, `response.usage` and so on) is a candidate turn. Its time, model, session,
//! working folder, destination (provider name, base URL host) and turn id are found the same way:
//! on the object, then on the objects around it, then carried from an earlier line of the same
//! file (a session header), with fallbacks (the file's modified time, the file name as session,
//! a hash of file and offset as turn id). `drawdown ingest scan` shows which field each value came
//! from, so a format read wrongly can be seen and fixed with a `map` in the config.
//!
//! The traps, and what is done about each:
//! - The same turn logged more than once (streaming updates, a session copied into another file):
//!   one key per turn; copies are merged keeping the largest count of each kind.
//! - Running totals beside a turn's own counts (`total_token_usage` next to `last_token_usage`):
//!   the total is dropped. Counters named as running totals are turned into differences. A total
//!   over turns logged elsewhere (a `result` line, usage on a tool result) is not a turn.
//! - Usage of zeros (failed and aborted requests), counts that are not whole numbers, files that
//!   are not logs: skipped and counted in the scan.
//!
//! Only counts, times, ids, model and destination names, session ids, working folders and a cost
//! are read out. Message text, prompts and tool output are never stored.

use crate::config::expand_tilde;
use crate::model::{
    AccountConfig, AccountSnapshot, AccountTokenSpend, AuthStatus, BillingCycle, CostBasis,
    Provider, UsageSummary,
};
use crate::pricing::{known_price, ModelPrice};
use anyhow::{bail, Context, Result};
use chrono::{DateTime, Local, NaiveDateTime, TimeZone, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

/* ------------------------------------------------------------------ config */

/// One value or a list of them, in the config.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum OneOrMany<T> {
    One(T),
    Many(Vec<T>),
}

impl<T> OneOrMany<T> {
    pub fn items(&self) -> &[T] {
        match self {
            OneOrMany::One(t) => std::slice::from_ref(t),
            OneOrMany::Many(v) => v,
        }
    }
}

/// Which turns an `api` or `local` account claims. Every field given must match; a field can
/// hold one value or a list of them (any one matches). `model` and `host` take `*` wildcards.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct MatchRule {
    /// The source's name (`name` in `sources`, or `inbox`)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<OneOrMany<String>>,
    /// The provider name the log gave the turn (`"provider": "openrouter"`)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<OneOrMany<String>>,
    /// The host of the base URL the log gave (`openrouter.ai` also matches `api.openrouter.ai`)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<OneOrMany<String>>,
    /// The model id as logged (`accounts/fireworks/models/*`)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<OneOrMany<String>>,
}

impl MatchRule {
    fn is_empty(&self) -> bool {
        self.source.is_none() && self.provider.is_none() && self.host.is_none() && self.model.is_none()
    }

    fn matches(&self, t: &Destination) -> bool {
        if self.is_empty() {
            return false;
        }
        let any = |f: &Option<OneOrMany<String>>, test: &dyn Fn(&str) -> bool| {
            f.as_ref().map_or(true, |v| v.items().iter().any(|p| test(p)))
        };
        any(&self.source, &|p| glob_match(&p.to_ascii_lowercase(), &t.source.to_ascii_lowercase()))
            && any(&self.provider, &|p| glob_match(&p.to_ascii_lowercase(), &t.provider.to_ascii_lowercase()))
            && any(&self.host, &|p| host_match(p, &t.host))
            && any(&self.model, &|p| glob_match(&p.to_ascii_lowercase(), &t.model.to_ascii_lowercase()))
    }
}

/// A price per million tokens, in US dollars, for an account whose logs record no cost.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct PricePerMtok {
    pub input: f64,
    pub output: f64,
    /// Cached input. Left out, it is charged at the input price.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read: Option<f64>,
    /// Cache writes. Left out, they are charged at the input price.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write: Option<f64>,
}

/// The fields an `api` or `local` account adds to its entry in `accounts`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct AccountRules {
    /// The service the account is with: `openrouter`, `fireworks`, `venice`, or any other name.
    /// With no `match`, it also says which turns are the account's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service: Option<String>,
    /// Which turns the account claims (one rule or a list; any rule matches)
    #[serde(default, rename = "match", skip_serializing_if = "Option::is_none")]
    pub match_rule: Option<OneOrMany<MatchRule>>,
    /// The account's price, for turns whose log records no cost
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub price_per_mtok: Option<PricePerMtok>,
    /// Price turns whose log records no cost like this model in drawdown's price table
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub price_like: Option<String>,
}

impl AccountRules {
    /// The rules that decide which turns are the account's: its own `match`, else the ones its
    /// `service` implies, else none.
    pub fn effective_rules(&self) -> Vec<MatchRule> {
        if let Some(m) = &self.match_rule {
            return m.items().to_vec();
        }
        let Some(service) = self.service.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
            return Vec::new();
        };
        let s = service.to_ascii_lowercase();
        let one = |v: &str| Some(OneOrMany::One(v.to_string()));
        let mut rules = vec![MatchRule { provider: one(&s), ..MatchRule::default() }];
        match s.as_str() {
            "openrouter" => rules.push(MatchRule { host: one("openrouter.ai"), ..MatchRule::default() }),
            "fireworks" => {
                rules.push(MatchRule { host: one("fireworks.ai"), ..MatchRule::default() });
                rules.push(MatchRule { model: one("accounts/fireworks/*"), ..MatchRule::default() });
            }
            "venice" => rules.push(MatchRule { host: one("venice.ai"), ..MatchRule::default() }),
            _ => {}
        }
        rules
    }

    /// The account's own price, when it set one that drawdown can use.
    pub fn configured_price(&self) -> Option<ModelPrice> {
        if let Some(p) = self.price_per_mtok {
            return Some(ModelPrice {
                input_per_mtok: p.input,
                output_per_mtok: p.output,
                cache_read_per_mtok: p.cache_read.unwrap_or(p.input),
                cache_write_per_mtok: p.cache_write.unwrap_or(p.input),
            });
        }
        self.price_like.as_deref().and_then(known_price)
    }
}

/// How a source's counters behave.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum Counters {
    /// Worked out from the names: a counter named as a running total is turned into differences
    #[default]
    Auto,
    /// Every usage object is one turn's own counts
    PerTurn,
    /// Every usage object is a running total for its session: the difference from the one
    /// before is the turn
    Cumulative,
}

/// The unit of the cost a source's logs record.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CostUnit {
    Usd,
    Cents,
    Micros,
    /// Do not use the logged cost (for a harness whose own price list is wrong)
    Ignore,
}

/// One entry in `sources`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SourceConfig {
    /// A file, a folder (read for `*.jsonl`, `*.ndjson`, `*.json` and `*.log`) or a glob
    pub path: String,
    /// The name match rules use; by default the folder or file name
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Fields the detector cannot find, as dotted paths from the line (`"input": "stats.in"`)
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub map: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "is_auto")]
    pub counters: Counters,
    /// The unit of a logged cost whose name does not say (`usd` unless set)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_unit: Option<CostUnit>,
    #[serde(default = "yes", skip_serializing_if = "is_true")]
    pub enabled: bool,
}

fn is_auto(c: &Counters) -> bool {
    *c == Counters::Auto
}
fn yes() -> bool {
    true
}
fn is_true(b: &bool) -> bool {
    *b
}

/// The fields a `map` may name.
pub const MAP_FIELDS: &[&str] = &[
    "input", "output", "cache_read", "cache_write", "reasoning", "total", "time", "model", "session",
    "cwd", "id", "cost", "provider", "host",
];

/// The name of the drop-in folder's source.
pub const INBOX: &str = "inbox";

/// A source ready to read: its name, where it is, and how to read it.
#[derive(Debug, Clone)]
pub struct Source {
    pub name: String,
    /// As configured (for display)
    pub path: String,
    /// The key the ledger records it under: the expanded path or pattern
    pub key: String,
    pub map: BTreeMap<String, String>,
    pub counters: Counters,
    pub cost_unit: Option<CostUnit>,
}

impl Source {
    pub fn from_config(c: &SourceConfig) -> Source {
        let key = expand_tilde(c.path.trim()).to_string_lossy().trim_end_matches('/').to_string();
        let name = c
            .name
            .as_deref()
            .map(str::trim)
            .filter(|n| !n.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| default_name(&key));
        Source {
            name,
            path: c.path.clone(),
            key,
            map: c.map.clone(),
            counters: c.counters,
            cost_unit: c.cost_unit,
        }
    }

    pub fn inbox() -> Source {
        let dir = inbox_dir();
        Source {
            name: INBOX.to_string(),
            path: dir.display().to_string(),
            key: dir.to_string_lossy().into_owned(),
            map: BTreeMap::new(),
            counters: Counters::PerTurn,
            cost_unit: None,
        }
    }

    /// Names in `map` that are not fields drawdown reads.
    pub fn unknown_map_fields(&self) -> Vec<String> {
        self.map.keys().filter(|k| !MAP_FIELDS.contains(&k.as_str())).cloned().collect()
    }

    pub fn opts(&self) -> ReadOpts<'_> {
        ReadOpts {
            map: &self.map,
            counters: self.counters,
            cost_unit: self.cost_unit,
        }
    }
}

/// A source's default name: the last path component without wildcards, `.jsonl` and the like.
fn default_name(key: &str) -> String {
    let parts: Vec<&str> = key
        .split('/')
        .filter(|p| !p.is_empty() && !p.contains(['*', '?', '[']))
        .collect();
    let last = parts.last().copied().unwrap_or("logs");
    let last = last.split('.').next().unwrap_or(last);
    // `~/.pi/agent/sessions` reads better as "pi" than "sessions": skip generic folder names.
    const GENERIC: &[&str] = &["sessions", "logs", "log", "agent", "history", "usage", "data"];
    for p in parts.iter().rev() {
        let p = p.trim_start_matches('.');
        let p = p.split('.').next().unwrap_or(p);
        if !p.is_empty() && !GENERIC.contains(&p.to_ascii_lowercase().as_str()) {
            return p.to_string();
        }
    }
    last.trim_start_matches('.').to_string()
}

/// The configured sources that are on, and the drop-in folder.
pub fn configured(sources: &[SourceConfig]) -> Vec<Source> {
    let mut out: Vec<Source> = sources.iter().filter(|s| s.enabled).map(Source::from_config).collect();
    out.push(Source::inbox());
    // Two entries for the same path read it once.
    let mut seen = BTreeSet::new();
    out.retain(|s| seen.insert(s.key.clone()));
    out
}

pub fn inbox_dir() -> PathBuf {
    crate::config::data_dir().join("inbox")
}

/* ----------------------------------------------------------------- matching */

/// `*` matches any run of characters, `?` one. Without either, an exact match.
pub fn glob_match(pat: &str, text: &str) -> bool {
    let p: Vec<char> = pat.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let (mut star, mut mark) = (None::<usize>, 0usize);
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some(pi);
            mark = ti;
            pi += 1;
        } else if let Some(s) = star {
            pi = s + 1;
            mark += 1;
            ti = mark;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

fn host_match(pat: &str, host: &str) -> bool {
    let pat = pat.trim().to_ascii_lowercase();
    let host = host.to_ascii_lowercase();
    if host.is_empty() {
        return false;
    }
    if pat.contains(['*', '?']) {
        return glob_match(&pat, &host);
    }
    let bare = host.split(':').next().unwrap_or(&host);
    host == pat || bare == pat || bare.ends_with(&format!(".{pat}"))
}

/// Where a turn went, as far as its log says.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Destination {
    pub source: String,
    pub provider: String,
    pub host: String,
    pub model: String,
}

/// An account that can claim turns, in config order.
#[derive(Debug, Clone)]
pub struct Claimant {
    pub id: String,
    pub provider: Provider,
    pub rules: Vec<MatchRule>,
}

/// Decides which account each turn belongs to: the first account in config order whose rules
/// match, or none (the turn is unassigned).
#[derive(Debug, Clone, Default)]
pub struct Router {
    pub accounts: Vec<Claimant>,
}

impl Router {
    pub fn new(accounts: &[AccountConfig]) -> Router {
        Router {
            accounts: accounts
                .iter()
                .filter(|a| a.provider.is_metered())
                .map(|a| Claimant {
                    id: a.id.clone(),
                    provider: a.provider,
                    rules: a.rules.effective_rules(),
                })
                .collect(),
        }
    }

    pub fn route(&self, d: &Destination) -> Option<&Claimant> {
        self.accounts.iter().find(|a| a.rules.iter().any(|r| r.matches(d)))
    }

    /// Changes whenever the routing could: kept beside the turns so a config change re-routes them.
    pub fn fingerprint(&self) -> String {
        let mut s = String::new();
        for a in &self.accounts {
            s.push_str(&a.id);
            s.push('\u{1f}');
            s.push_str(a.provider.as_str());
            s.push('\u{1f}');
            s.push_str(&serde_json::to_string(&a.rules).unwrap_or_default());
            s.push('\u{1e}');
        }
        format!("{:016x}", fnv64(&s))
    }
}

/// FNV-1a, 64 bits: a short key that stays the same across builds and platforms.
pub fn fnv64(s: &str) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in s.as_bytes() {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/* ---------------------------------------------------------------- detection */

// Token counts, by meaning. A specific spelling marks an object as usage wherever it is; a
// generic one (`input`, `output`) only inside an object named like usage.
const IN_SPECIFIC: &[&str] = &[
    "input_tokens", "prompt_tokens", "inputTokens", "promptTokens", "promptTokenCount",
    "prompt_eval_count", "input_token_count", "inputTokenCount", "prompt_token_count", "tokens_in",
    "tokensIn", "tokens_prompt",
];
const IN_GENERIC: &[&str] = &["input", "in"];
const OUT_SPECIFIC: &[&str] = &[
    "output_tokens", "completion_tokens", "outputTokens", "completionTokens", "candidatesTokenCount",
    "eval_count", "output_token_count", "outputTokenCount", "completion_token_count", "tokens_out",
    "tokensOut", "generated_tokens", "tokens_completion",
];
const OUT_GENERIC: &[&str] = &["output", "out"];
/// Cache reads counted apart from input (Anthropic's convention, and pi's).
const CACHE_READ_APART: &[&str] =
    &["cache_read_input_tokens", "cache_read_tokens", "cacheRead", "cacheReadTokens", "cacheReadInputTokens"];
/// Cache reads counted inside input (OpenAI's, Gemini's, DeepSeek's).
const CACHE_READ_INSIDE: &[&str] = &[
    "cached_input_tokens", "cachedInputTokens", "cachedContentTokenCount", "prompt_cache_hit_tokens",
    "cache_hit_tokens", "cached_tokens", "cachedTokens", "native_tokens_cached",
];
const CACHE_WRITE: &[&str] = &[
    "cache_creation_input_tokens", "cache_write_tokens", "cacheWrite", "cacheWriteTokens",
    "cacheCreationInputTokens", "cache_creation_tokens", "cacheCreationTokens", "cache_write_input_tokens",
];
/// The one-hour part of cache writes (Anthropic bills it at a higher rate).
const CACHE_WRITE_1H: &[&str] =
    &["cacheWrite1h", "cache_write_1h_tokens", "cache_creation_1h_input_tokens", "ephemeral_1h_input_tokens"];
/// Reasoning counted inside output (OpenAI's convention).
const REASONING_INSIDE: &[&str] = &[
    "reasoning_tokens", "reasoningTokens", "reasoning", "reasoning_output_tokens", "thinking_tokens",
    "thinkingTokens",
];
/// Reasoning counted apart from output (Gemini's thoughts).
const REASONING_APART: &[&str] = &["thoughtsTokenCount"];
const TOTAL: &[&str] = &["total_tokens", "totalTokens", "totalTokenCount", "total_token_count", "total"];
const DETAILS_IN: &[&str] =
    &["prompt_tokens_details", "input_tokens_details", "promptTokensDetails", "inputTokensDetails"];
const DETAILS_OUT: &[&str] = &[
    "completion_tokens_details", "output_tokens_details", "completionTokensDetails", "outputTokensDetails",
];

// The fields around a turn.
const TIME_KEYS: &[&str] = &[
    "timestamp", "time", "ts", "created_at", "createdAt", "created", "createTime", "create_time",
    "date", "datetime", "start_time", "startTime", "end_time", "endTime", "completed_at", "completedAt",
];
const MODEL_KEYS: &[&str] = &["model", "modelId", "model_id", "model_name", "modelName", "modelVersion"];
const PROVIDER_KEYS: &[&str] =
    &["provider", "provider_name", "providerName", "provider_id", "providerId", "vendor"];
const URL_KEYS: &[&str] = &[
    "base_url", "baseUrl", "baseURL", "api_base", "apiBase", "endpoint", "url", "api_url", "apiUrl", "host",
];
const SESSION_KEYS: &[&str] = &[
    "session_id", "sessionId", "session", "conversation_id", "conversationId", "thread_id", "threadId",
    "chat_id", "chatId",
];
const CWD_KEYS: &[&str] = &[
    "cwd", "workdir", "working_dir", "working_directory", "workingDirectory", "project_dir", "projectDir",
    "project_path", "projectPath",
];
const ID_KEYS: &[&str] = &[
    "responseId", "response_id", "generation_id", "generationId", "message_id", "messageId", "requestId",
    "request_id", "turn_id", "turnId", "id",
];
const COST_KEYS: &[&str] = &[
    "cost", "total_cost", "totalCost", "cost_usd", "costUsd", "total_cost_usd", "totalCostUsd",
    "cost_cents", "costCents", "cost_micros", "costMicros",
];
/// Objects beside the ones on the way to a turn that also describe it (a proxy log's request).
const SIDE_KEYS: &[&str] = &["request", "req", "params", "body", "metadata", "meta", "context", "options"];
/// Never searched for usage: message text and tool definitions.
const SKIP_KEYS: &[&str] = &["content", "text", "arguments", "tools", "input_schema", "system", "instructions"];
/// Usage under these is a total of another run (a subagent), not a turn of this one.
const TOOL_KEYS: &[&str] = &[
    "toolUseResult", "tool_use_result", "toolResult", "tool_result", "tool_results", "toolResults",
    "subagent", "subagents",
];
const TOOL_ROLES: &[&str] = &["tool", "toolresult", "tool_result", "function", "user", "system", "developer"];
/// A line of one of these types sums up a run whose turns are logged one by one elsewhere.
const RUN_TOTAL_TYPES: &[&str] = &[
    "result", "summary", "session_summary", "sessionsummary", "session_end", "sessionend", "final",
    "totals", "usage_summary", "run_summary", "stats", "done",
];
/// Every key of these objects is carried to the lines after them (session headers).
const HEADER_KEYS: &[&str] = &["payload", "data", "session", "header", "meta"];

const MAX_DEPTH: usize = 10;
const MAX_ITEMS: usize = 200_000;
/// A single turn over this many tokens of one kind is not believed.
const MAX_TOKENS: u64 = 100_000_000;
/// Whole-file JSON larger than this is not read.
const MAX_WHOLE_BYTES: u64 = 64 * 1024 * 1024;

pub const SKIP_ZERO: &str = "usage of zeros (a failed or aborted request)";
pub const SKIP_TOOL: &str = "usage on a tool result or a user message: another run's total, not a turn";
pub const SKIP_RUN_TOTAL: &str = "a run's total, beside the turns it adds up";
pub const SKIP_SIBLING_TOTAL: &str = "a running total beside the turn's own counts";
pub const SKIP_NESTED_TOTAL: &str = "a total over the turns inside it";
pub const SKIP_BAD: &str = "counts that are not whole numbers";
pub const SKIP_HUGE: &str = "over 100 million tokens of one kind in one turn";
pub const SKIP_NO_CHANGE: &str = "a running total that did not change";
pub const SKIP_DUPLICATE: &str = "the same turn again (merged, keeping the largest counts)";

/// How to read one source.
#[derive(Debug, Clone, Copy)]
pub struct ReadOpts<'a> {
    pub map: &'a BTreeMap<String, String>,
    pub counters: Counters,
    pub cost_unit: Option<CostUnit>,
}

/// One billed turn, as stored in the ledger.
#[derive(Debug, Clone, PartialEq)]
pub struct Turn {
    pub key: String,
    /// Microseconds since 1970, UTC
    pub ts: i64,
    pub model: String,
    /// Input not read from or written to a cache
    pub input: u64,
    /// Billed output, reasoning included
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    /// The one-hour part of `cache_write`
    pub cache_write_1h: u64,
    /// The reasoning part of `output`
    pub reasoning: u64,
    pub session: Option<String>,
    pub cwd: Option<String>,
    /// US dollars the log recorded for this turn (never zero: a logged zero is no figure)
    pub cost: Option<f64>,
    /// The provider name the log gave ("" when none)
    pub provider: String,
    /// The host of the base URL the log gave ("" when none)
    pub host: String,
}

impl Turn {
    pub fn tokens(&self) -> u64 {
        self.input + self.output + self.cache_read + self.cache_write
    }

    /// Folds another copy of the same turn in: the largest count of each kind, the earliest time.
    pub fn merge(&mut self, o: &Turn) {
        self.input = self.input.max(o.input);
        self.output = self.output.max(o.output);
        self.cache_read = self.cache_read.max(o.cache_read);
        self.cache_write = self.cache_write.max(o.cache_write);
        self.cache_write_1h = self.cache_write_1h.max(o.cache_write_1h);
        self.reasoning = self.reasoning.max(o.reasoning);
        self.ts = self.ts.min(o.ts);
        self.cost = match (self.cost, o.cost) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (a, b) => a.or(b),
        };
    }
}

/// Where each value of a turn came from, for `drawdown ingest scan`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Prov {
    /// The type the line gave itself (`type`, `event` or `kind`), if any
    pub line_type: String,
    /// The path of the usage object ("message.usage"), or "the line" for a flat log
    pub shape: String,
    pub fields: BTreeMap<&'static str, String>,
    pub notes: BTreeSet<&'static str>,
}

/// What reading a file carries from one part to the next: the session header, the last model
/// and destination seen, running totals.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct FileState {
    /// Whole-file JSON, read again whole when it changes
    #[serde(default, skip_serializing_if = "is_false")]
    pub whole: bool,
    /// Not JSON: left alone until it is replaced
    #[serde(default, skip_serializing_if = "is_false")]
    pub not_json: bool,
    /// session, cwd, model, provider, host: (value, where it came from)
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub carry: BTreeMap<String, (String, String)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_ts: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_id: Option<String>,
    /// Running totals, per session, of counters read as cumulative
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub prev: BTreeMap<String, [u64; 6]>,
    /// A turn's own counts have been seen in this file (so a run total later is not one)
    #[serde(default, skip_serializing_if = "is_false")]
    pub per_turn_seen: bool,
}

fn is_false(b: &bool) -> bool {
    !*b
}

/// Everything read from one file.
#[derive(Debug, Default)]
pub struct FileRead {
    pub turns: Vec<(Turn, Prov)>,
    /// reason: (times, tokens)
    pub skips: BTreeMap<&'static str, (u64, u64)>,
    /// Byte offset reading reached: a line still being written waits for the next reading
    pub end: u64,
    pub state: FileState,
    pub json_lines: u64,
    pub other_lines: u64,
}

impl FileRead {
    fn skip(&mut self, why: &'static str, tokens: u64) {
        let e = self.skips.entry(why).or_default();
        e.0 += 1;
        e.1 += tokens;
    }

    /// Adds a turn, folding it into an earlier copy with the same key.
    fn push(&mut self, t: Turn, p: Prov, index: &mut HashMap<String, usize>) {
        match index.get(&t.key) {
            Some(&i) => {
                self.turns[i].0.merge(&t);
                self.skip(SKIP_DUPLICATE, 0);
            }
            None => {
                index.insert(t.key.clone(), self.turns.len());
                self.turns.push((t, p));
            }
        }
    }
}

/// The file a value came from, for keys and fallbacks.
struct FileCtx {
    key: String,
    stem: String,
    mtime_us: i64,
}

enum Num {
    Count(u64),
    Bad,
}

fn count(v: &Value) -> Option<Num> {
    match v {
        Value::Number(n) => {
            if let Some(u) = n.as_u64() {
                Some(Num::Count(u))
            } else {
                let f = n.as_f64()?;
                if f.is_finite() && f >= 0.0 && f.fract() == 0.0 && f < 1e15 {
                    Some(Num::Count(f as u64))
                } else {
                    Some(Num::Bad)
                }
            }
        }
        Value::String(s) if !s.is_empty() && s.len() < 16 && s.bytes().all(|b| b.is_ascii_digit()) => {
            s.parse().ok().map(Num::Count)
        }
        _ => None,
    }
}

/// The counts found on one object, with the key each came from.
#[derive(Debug, Clone, Default)]
struct Raw {
    input: Option<(u64, String)>,
    output: Option<(u64, String)>,
    cache_read: Option<(u64, String)>,
    cache_write: Option<(u64, String)>,
    cache_write_1h: Option<(u64, String)>,
    reasoning: Option<(u64, String)>,
    total: Option<(u64, String)>,
    specific: bool,
    /// The spelling says cache reads are inside input
    read_inside: Option<bool>,
    /// Cache writes were found in the input details, so are inside input
    write_inside: bool,
    reasoning_apart: bool,
    bad: bool,
}

impl Raw {
    fn take(&mut self, slot: fn(&mut Raw) -> &mut Option<(u64, String)>, obj: &Map<String, Value>, keys: &[&str], prefix: &str) -> bool {
        if slot(self).is_some() {
            return false;
        }
        for k in keys {
            match obj.get(*k).and_then(count) {
                Some(Num::Count(n)) => {
                    *slot(self) = Some((n, format!("{prefix}{k}")));
                    return true;
                }
                Some(Num::Bad) => self.bad = true,
                None => {}
            }
        }
        false
    }

    fn has_counts(&self) -> bool {
        self.input.is_some() || self.output.is_some()
    }
}

fn usage_named(key: &str) -> bool {
    let l = key.to_ascii_lowercase();
    l.contains("usage") || l == "tokens" || l == "token_counts" || l == "tokencounts" || l == "token_count"
}

/// The token counts on `obj`, when it is a usage object.
fn counts_of(obj: &Map<String, Value>, named: bool) -> Option<Raw> {
    let mut r = Raw::default();
    if r.take(|r| &mut r.input, obj, IN_SPECIFIC, "") {
        r.specific = true;
    } else if named {
        r.take(|r| &mut r.input, obj, IN_GENERIC, "");
    }
    if r.take(|r| &mut r.output, obj, OUT_SPECIFIC, "") {
        r.specific = true;
    } else if named {
        r.take(|r| &mut r.output, obj, OUT_GENERIC, "");
    }
    if !(named || r.specific) || !(r.has_counts() || r.bad) {
        return None;
    }
    if r.take(|r| &mut r.cache_read, obj, CACHE_READ_APART, "") {
        r.read_inside = Some(false);
    } else if r.take(|r| &mut r.cache_read, obj, CACHE_READ_INSIDE, "") {
        r.read_inside = Some(true);
    }
    r.take(|r| &mut r.cache_write, obj, CACHE_WRITE, "");
    r.take(|r| &mut r.cache_write_1h, obj, CACHE_WRITE_1H, "");
    if r.take(|r| &mut r.reasoning, obj, REASONING_APART, "") {
        r.reasoning_apart = true;
    } else {
        r.take(|r| &mut r.reasoning, obj, REASONING_INSIDE, "");
    }
    r.take(|r| &mut r.total, obj, TOTAL, "");
    for d in DETAILS_IN {
        if let Some(Value::Object(dm)) = obj.get(*d) {
            let p = format!("{d}.");
            if r.take(|r| &mut r.cache_read, dm, CACHE_READ_INSIDE, &p) {
                r.read_inside = Some(true);
            }
            if r.take(|r| &mut r.cache_write, dm, CACHE_WRITE, &p) {
                r.write_inside = true;
            }
            r.take(|r| &mut r.cache_write_1h, dm, CACHE_WRITE_1H, &p);
        }
    }
    for d in DETAILS_OUT {
        if let Some(Value::Object(dm)) = obj.get(*d) {
            r.take(|r| &mut r.reasoning, dm, REASONING_INSIDE, &format!("{d}."));
        }
    }
    if let Some(Value::Object(cc)) = obj.get("cache_creation") {
        r.take(|r| &mut r.cache_write_1h, cc, CACHE_WRITE_1H, "cache_creation.");
    }
    Some(r)
}

/// The counts as the ledger keeps them.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
struct Counts {
    input: u64,
    output: u64,
    cache_read: u64,
    cache_write: u64,
    cache_write_1h: u64,
    reasoning: u64,
}

impl Counts {
    fn tokens(&self) -> u64 {
        self.input + self.output + self.cache_read + self.cache_write
    }
    fn arr(&self) -> [u64; 6] {
        [self.input, self.output, self.cache_read, self.cache_write, self.cache_write_1h, self.reasoning]
    }
    fn from_arr(a: [u64; 6]) -> Counts {
        Counts { input: a[0], output: a[1], cache_read: a[2], cache_write: a[3], cache_write_1h: a[4], reasoning: a[5] }
    }
}

const NOTE_READ_INSIDE: &str = "cache reads are inside input and were taken out of it";
const NOTE_READ_APART: &str = "cache reads are counted apart from input";
const NOTE_REASONING_INSIDE: &str = "reasoning is part of output";
const NOTE_REASONING_APART: &str = "reasoning is counted apart from output and was added to it";
const NOTE_TOTAL_AGREES: &str = "the logged total agrees with the counts";
const NOTE_TOTAL_DISAGREES: &str = "the logged total does not add up from the counts";
const NOTE_CUMULATIVE: &str = "counters are running totals: each turn is the difference from the one before";
const NOTE_NAIVE_TIME: &str = "times carry no time zone and were read as local time";

/// Normalises counts to the ledger's convention: input without cache, output with reasoning.
/// The logged total, when there is one, decides what the spelling leaves open.
fn normalize(r: &Raw, notes: &mut BTreeSet<&'static str>) -> Counts {
    let v = |s: &Option<(u64, String)>| s.as_ref().map_or(0, |x| x.0);
    let (i, o, cr, cw, cw1h, rs) =
        (v(&r.input), v(&r.output), v(&r.cache_read), v(&r.cache_write), v(&r.cache_write_1h), v(&r.reasoning));
    let mut read_inside = r.read_inside.unwrap_or(false);
    let mut rs_apart = r.reasoning_apart || rs > o;
    if let Some((t, _)) = r.total {
        let w_apart = if r.write_inside { 0 } else { cw };
        let sum = |ri: bool, ra: bool| {
            i + o + if ra { rs } else { 0 } + if ri { w_apart } else { cr + cw }
        };
        let hits: Vec<(bool, bool)> = [(false, false), (false, true), (true, false), (true, true)]
            .into_iter()
            .filter(|&(ri, ra)| sum(ri, ra) == t)
            .collect();
        if hits.is_empty() {
            notes.insert(NOTE_TOTAL_DISAGREES);
        } else {
            notes.insert(NOTE_TOTAL_AGREES);
            if cr > 0 && hits.iter().all(|h| h.0 == hits[0].0) {
                read_inside = hits[0].0;
            }
            if rs > 0 && hits.iter().all(|h| h.1 == hits[0].1) {
                rs_apart = hits[0].1 || rs > o;
            }
        }
    }
    if cr > 0 {
        notes.insert(if read_inside { NOTE_READ_INSIDE } else { NOTE_READ_APART });
    }
    if rs > 0 {
        notes.insert(if rs_apart { NOTE_REASONING_APART } else { NOTE_REASONING_INSIDE });
    }
    let input = if read_inside {
        i.saturating_sub(cr).saturating_sub(if r.write_inside { cw } else { 0 })
    } else {
        i
    };
    let output = if rs_apart { o + rs } else { o };
    let cache_write = if cw == 0 { cw1h } else { cw };
    Counts {
        input,
        output,
        cache_read: cr,
        cache_write,
        cache_write_1h: cw1h.min(cache_write),
        reasoning: rs.min(output),
    }
}

/// A usage object found in a value, with the objects on the way to it.
struct Holder<'v> {
    /// Path segments from the root to the usage object ("[]" for an array item)
    path: Vec<String>,
    key: Option<&'v str>,
    obj: &'v Map<String, Value>,
    /// The objects above it, nearest first, each with the length of its path
    chain: Vec<(&'v Map<String, Value>, usize)>,
    raw: Raw,
}

impl Holder<'_> {
    fn parent_path(&self) -> String {
        join_path(&self.path[..self.path.len().saturating_sub(1)])
    }
}

fn join_path(segs: &[String]) -> String {
    let mut s = String::new();
    for seg in segs {
        if seg == "[]" {
            s.push_str("[]");
        } else {
            if !s.is_empty() {
                s.push('.');
            }
            s.push_str(seg);
        }
    }
    s
}

fn field_path(prefix: &[String], key: &str) -> String {
    let p = join_path(prefix);
    if p.is_empty() { key.to_string() } else { format!("{p}.{key}") }
}

fn walk<'v>(
    v: &'v Value,
    key: Option<&'v str>,
    path: &mut Vec<String>,
    chain: &mut Vec<(&'v Map<String, Value>, usize)>,
    depth: usize,
    out: &mut Vec<Holder<'v>>,
) {
    match v {
        Value::Object(map) => {
            if let Some(raw) = counts_of(map, key.is_some_and(usage_named)) {
                out.push(Holder {
                    path: path.clone(),
                    key,
                    obj: map,
                    chain: chain.iter().rev().copied().collect(),
                    raw,
                });
                return;
            }
            if depth >= MAX_DEPTH {
                return;
            }
            chain.push((map, path.len()));
            for (k, child) in map {
                if !(child.is_object() || child.is_array()) || SKIP_KEYS.contains(&k.as_str()) {
                    continue;
                }
                path.push(k.clone());
                walk(child, Some(k), path, chain, depth + 1, out);
                path.pop();
            }
            chain.pop();
        }
        Value::Array(items) => {
            if depth >= MAX_DEPTH {
                return;
            }
            for it in items.iter().take(MAX_ITEMS) {
                if it.is_object() || it.is_array() {
                    path.push("[]".to_string());
                    walk(it, None, path, chain, depth + 1, out);
                    path.pop();
                }
            }
        }
        _ => {}
    }
}

/// A value at a dotted path ("stats.in", "choices.0.usage").
fn get_path<'v>(root: &'v Value, path: &str) -> Option<&'v Value> {
    let mut cur = root;
    for seg in path.split('.').filter(|s| !s.is_empty()) {
        cur = match cur {
            Value::Object(m) => m.get(seg)?,
            Value::Array(a) => a.get(seg.parse::<usize>().ok()?)?,
            _ => return None,
        };
    }
    Some(cur)
}

fn type_of(obj: &Map<String, Value>) -> Option<&str> {
    ["type", "event", "kind"].iter().find_map(|k| obj.get(*k).and_then(Value::as_str))
}

fn text_of(v: &Value) -> Option<String> {
    match v {
        Value::String(s) if !s.trim().is_empty() => Some(s.trim().to_string()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

/// Seconds, milliseconds, microseconds or nanoseconds since 1970, told apart by size, or an
/// RFC 3339 time, or a time with no zone (read as local time). Microseconds, and whether the
/// time had no zone.
fn parse_time(v: &Value) -> Option<(i64, bool)> {
    let from_num = |n: f64| -> Option<i64> {
        let us = if n > 1e17 {
            n / 1000.0
        } else if n > 1e14 {
            n
        } else if n > 1e11 {
            n * 1000.0
        } else if n > 1e8 {
            n * 1_000_000.0
        } else {
            return None;
        };
        Some(us as i64)
    };
    match v {
        Value::Number(n) => from_num(n.as_f64()?).map(|t| (t, false)),
        Value::String(s) => {
            let s = s.trim();
            if let Ok(d) = DateTime::parse_from_rfc3339(s) {
                return Some((d.timestamp_micros(), false));
            }
            if !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit() || b == b'.') {
                return from_num(s.parse().ok()?).map(|t| (t, false));
            }
            for f in ["%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%d %H:%M:%S%.f", "%Y-%m-%dT%H:%M:%S", "%Y-%m-%d %H:%M:%S"] {
                if let Ok(n) = NaiveDateTime::parse_from_str(s, f) {
                    let t = Local.from_local_datetime(&n).earliest()?;
                    return Some((t.timestamp_micros(), true));
                }
            }
            None
        }
        _ => None,
    }
}

/// The host of a URL, or of a bare host name.
fn host_of(s: &str) -> Option<String> {
    let s = s.trim();
    let rest = s.split_once("://").map_or(s, |(_, r)| r);
    let host = rest.split(['/', '?', '#']).next()?.rsplit('@').next()?.to_ascii_lowercase();
    (!host.is_empty() && host.contains(['.', ':']) || host == "localhost").then_some(host)
}

/// A logged cost in US dollars, with where it came from. Its unit comes from its name
/// (`cost_cents`, `cost_micros`), else from the source's `cost_unit`, else US dollars.
fn cost_of(v: &Value, key: &str, unit: Option<CostUnit>) -> Option<(f64, String)> {
    let (amount, inner) = match v {
        Value::Number(n) => (n.as_f64()?, String::new()),
        Value::Object(m) => {
            // Venice: {"diem": ..., "usd": ...}, each worth a dollar.
            if let (Some(u), Some(d)) = (m.get("usd").and_then(Value::as_f64), m.get("diem").and_then(Value::as_f64)) {
                (u + d, ".usd+diem".to_string())
            } else {
                let (k, a) = ["total", "total_cost", "totalCost", "usd", "amount", "value"]
                    .iter()
                    .find_map(|k| m.get(*k).and_then(Value::as_f64).map(|a| (*k, a)))?;
                (a, format!(".{k}"))
            }
        }
        _ => return None,
    };
    let l = key.to_ascii_lowercase();
    let scale = if l.ends_with("cents") {
        0.01
    } else if l.ends_with("micros") {
        1e-6
    } else {
        match unit {
            Some(CostUnit::Cents) => 0.01,
            Some(CostUnit::Micros) => 1e-6,
            _ => 1.0,
        }
    };
    let usd = amount * scale;
    (usd.is_finite() && usd > 0.0).then(|| (usd, format!("{key}{inner}")))
}

fn is_zero_cost(v: &Value) -> bool {
    match v {
        Value::Number(n) => n.as_f64() == Some(0.0),
        Value::Object(m) => ["total", "total_cost", "totalCost", "usd", "amount", "value"]
            .iter()
            .find_map(|k| m.get(*k).and_then(Value::as_f64))
            == Some(0.0),
        _ => false,
    }
}

/// Whether an id names one response everywhere, or only within its file.
fn global_id(s: &str) -> bool {
    ["chatcmpl-", "cmpl-", "msg_", "gen-", "resp_", "req_"].iter().any(|p| s.starts_with(p)) || s.len() >= 16
}

fn named_total(k: &str) -> bool {
    let l = k.to_ascii_lowercase();
    ["total", "cumulative", "running", "accumulated", "session", "aggregate"].iter().any(|w| l.contains(w))
}

fn named_running(k: &str) -> bool {
    let l = k.to_ascii_lowercase();
    ["cumulative", "running", "accumulated"].iter().any(|w| l.contains(w))
        || l == "total_token_usage"
        || l == "session_usage"
        || l == "sessionusage"
}

impl<'v> Holder<'v> {
    /// The first value under one of `names` on the usage object, then on each object above it
    /// (and the request or metadata beside each), nearest first.
    fn find<T>(&self, names: &[&str], f: impl Fn(&'v Value, &str) -> Option<T>) -> Option<(T, String)> {
        let mut levels: Vec<(&'v Map<String, Value>, &[String])> = vec![(self.obj, &self.path[..])];
        levels.extend(self.chain.iter().map(|(m, n)| (*m, &self.path[..*n])));
        for (obj, p) in levels {
            for n in names {
                if let Some(v) = obj.get(*n) {
                    if let Some(t) = f(v, n) {
                        return Some((t, field_path(p, n)));
                    }
                }
            }
            for side in SIDE_KEYS {
                if let Some(Value::Object(s)) = obj.get(*side) {
                    for n in names {
                        if let Some(t) = s.get(*n).and_then(|v| f(v, n)) {
                            return Some((t, field_path(p, &format!("{side}.{n}"))));
                        }
                    }
                }
            }
        }
        None
    }

    /// Usage inside a tool result, a user message or the like: a sub-run's total, unless the
    /// object holding it is itself an assistant message (a sub-run's own turn, logged only there;
    /// any total over such turns is dropped as covering them).
    /// Inside a tool's output: a tool result, or a sub-run's messages carried in one.
    fn in_tool_output(&self) -> bool {
        self.path.iter().any(|s| TOOL_KEYS.contains(&s.as_str()))
            || std::iter::once(self.obj).chain(self.chain.iter().map(|c| c.0)).any(|o| {
                o.get("role")
                    .and_then(Value::as_str)
                    .is_some_and(|r| TOOL_ROLES.contains(&r.to_ascii_lowercase().as_str()))
            })
    }

    /// Counts a tool reports about work it did (a total over a sub-run), as opposed to a
    /// sub-run's own assistant turns carried inside the tool's output, which are counted.
    fn under_tool(&self) -> bool {
        self.in_tool_output() && !self.in_assistant_message()
    }

    fn in_assistant_message(&self) -> bool {
        self.chain.first().is_some_and(|(o, _)| {
            o.get("role")
                .and_then(Value::as_str)
                .is_some_and(|r| matches!(r.to_ascii_lowercase().as_str(), "assistant" | "model"))
        })
    }

    fn in_run_total(&self) -> bool {
        self.chain.iter().any(|(o, _)| {
            ["type", "event", "kind", "subtype"].iter().any(|k| {
                o.get(*k)
                    .and_then(Value::as_str)
                    .is_some_and(|t| RUN_TOTAL_TYPES.contains(&t.to_ascii_lowercase().as_str()))
            })
        })
    }
}

/// Counts named in the source's `map`, read from the line itself.
fn mapped_raw(root: &Value, map: &BTreeMap<String, String>) -> Option<Raw> {
    let mut r = Raw::default();
    let mut any = false;
    for (field, slot) in [
        ("input", (|r: &mut Raw| &mut r.input) as fn(&mut Raw) -> &mut Option<(u64, String)>),
        ("output", |r: &mut Raw| &mut r.output),
        ("cache_read", |r: &mut Raw| &mut r.cache_read),
        ("cache_write", |r: &mut Raw| &mut r.cache_write),
        ("reasoning", |r: &mut Raw| &mut r.reasoning),
        ("total", |r: &mut Raw| &mut r.total),
    ] {
        let Some(path) = map.get(field) else { continue };
        any = true;
        match get_path(root, path).and_then(count) {
            Some(Num::Count(n)) => *slot(&mut r) = Some((n, format!("{path} (from map)"))),
            Some(Num::Bad) => r.bad = true,
            None => {}
        }
    }
    (any && (r.has_counts() || r.bad)).then_some(r)
}

/// Reads one JSON value (a line, or an item of a whole-file array) into turns.
fn detect(root: &Value, at: u64, ctx: &FileCtx, st: &mut FileState, o: &ReadOpts, prov: bool, out: &mut FileRead, index: &mut HashMap<String, usize>) {
    let mapped_counts = o.map.keys().any(|k| ["input", "output", "cache_read", "cache_write", "reasoning", "total"].contains(&k.as_str()));
    let mut holders: Vec<Holder> = Vec::new();
    if mapped_counts {
        if let (Some(raw), Value::Object(obj)) = (mapped_raw(root, o.map), root) {
            holders.push(Holder { path: Vec::new(), key: None, obj, chain: Vec::new(), raw });
        }
    } else {
        walk(root, None, &mut Vec::new(), &mut Vec::new(), 0, &mut holders);
    }

    // Which usage objects are turns.
    let n = holders.len();
    let mut keep = vec![true; n];
    for (i, h) in holders.iter().enumerate() {
        if h.under_tool() {
            keep[i] = false;
            out.skip(SKIP_TOOL, h.raw.input.as_ref().map_or(0, |x| x.0) + h.raw.output.as_ref().map_or(0, |x| x.0));
        }
    }
    // A running total beside a turn's own counts.
    for i in 0..n {
        if !keep[i] || !holders[i].key.is_some_and(named_total) {
            continue;
        }
        let pp = holders[i].parent_path();
        let has_turn_sibling = (0..n).any(|j| {
            j != i && keep[j] && holders[j].parent_path() == pp && !holders[j].key.is_some_and(named_total)
        });
        if has_turn_sibling {
            keep[i] = false;
            out.skip(SKIP_SIBLING_TOTAL, 0);
        }
    }
    // A total over turns logged inside the same object.
    for i in 0..n {
        if !keep[i] {
            continue;
        }
        let pi = &holders[i].path[..holders[i].path.len().saturating_sub(1)];
        let covers = (0..n).any(|j| {
            j != i && keep[j] && {
                let pj = &holders[j].path[..holders[j].path.len().saturating_sub(1)];
                pj.len() > pi.len() && pj.starts_with(pi)
            }
        });
        if covers {
            keep[i] = false;
            out.skip(SKIP_NESTED_TOTAL, 0);
        }
    }
    let survivors: Vec<usize> = (0..n).filter(|&i| keep[i]).collect();
    let line_has_turn = survivors.iter().any(|&i| !holders[i].in_run_total());

    let line_type = match root {
        Value::Object(m) => type_of(m).map(str::to_ascii_lowercase),
        _ => None,
    };
    let mut line_ids: HashMap<String, usize> = HashMap::new();
    for (idx, &i) in survivors.iter().enumerate() {
        let h = &holders[i];
        if h.in_run_total() && (st.per_turn_seen || line_has_turn) {
            out.skip(SKIP_RUN_TOTAL, 0);
            continue;
        }
        let mut p = Prov::default();
        if prov {
            p.shape = if h.path.is_empty() { "the line".to_string() } else { join_path(&h.path) };
            p.line_type = line_type.clone().unwrap_or_default();
        }
        let mut notes = BTreeSet::new();
        if h.raw.bad && !h.raw.has_counts() {
            out.skip(SKIP_BAD, 0);
            continue;
        }
        let mut c = normalize(&h.raw, &mut notes);
        if c.tokens() == 0 {
            out.skip(SKIP_ZERO, 0);
            continue;
        }
        if c.arr().iter().any(|&x| x > MAX_TOKENS) {
            out.skip(SKIP_HUGE, c.tokens());
            continue;
        }

        // Session first: running totals are kept per session.
        let mapped = |field: &str| o.map.get(field).and_then(|p| get_path(root, p).map(|v| (v, format!("{p} (from map)"))));
        let carried = |st: &FileState, field: &str| st.carry.get(field).cloned();
        let (session, session_from) = mapped("session")
            .and_then(|(v, f)| text_of(v).map(|s| (s, f)))
            .or_else(|| h.find(SESSION_KEYS, |v, _| text_of(v)))
            .or_else(|| carried(st, "session"))
            .unwrap_or_else(|| (ctx.stem.clone(), "the file name".to_string()));

        let running = match o.counters {
            Counters::Cumulative => true,
            Counters::PerTurn => false,
            Counters::Auto => h.key.is_some_and(named_running),
        };
        if running {
            notes.insert(NOTE_CUMULATIVE);
            let now = c.arr();
            let prev = st.prev.insert(session.clone(), now).unwrap_or([0; 6]);
            let reset = (0..6).any(|k| now[k] < prev[k]);
            c = if reset { c } else { Counts::from_arr(std::array::from_fn(|k| now[k] - prev[k])) };
            if c.tokens() == 0 {
                out.skip(SKIP_NO_CHANGE, 0);
                continue;
            }
        } else if !h.in_run_total() {
            st.per_turn_seen = true;
        }

        // Time
        let (ts, time_from) = match mapped("time")
            .and_then(|(v, f)| parse_time(v).map(|t| (t, f)))
            .or_else(|| h.find(TIME_KEYS, |v, _| parse_time(v)))
        {
            Some(((t, naive), f)) => {
                if naive {
                    notes.insert(NOTE_NAIVE_TIME);
                }
                st.last_ts = Some(t);
                (t, f)
            }
            None => match st.last_ts {
                Some(t) => (t, "the time of an earlier line".to_string()),
                None => (ctx.mtime_us, "the file's modified time (the log has no time)".to_string()),
            },
        };

        let own_model = mapped("model")
            .and_then(|(v, f)| text_of(v).map(|s| (s, f)))
            .or_else(|| h.find(MODEL_KEYS, |v, _| v.as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string)));
        // A sub-run's turns inside a tool result belong to another run: what they name is not
        // passed on to the session's later lines.
        let sub_run = h.in_tool_output();
        let earlier_model = carried(st, "model");
        let (model, model_from) = match own_model.clone() {
            Some((m, f)) => {
                if !sub_run {
                    st.carry.insert("model".into(), (m.clone(), format!("{f} on an earlier line")));
                }
                (m, f)
            }
            None => earlier_model
                .clone()
                .unwrap_or_else(|| ("unknown".to_string(), "nowhere: no model in the log".to_string())),
        };

        let (id, id_from) = mapped("id")
            .and_then(|(v, f)| text_of(v).map(|s| (s, f)))
            .or_else(|| h.find(ID_KEYS, |v, _| text_of(v)))
            .map_or((None, String::new()), |(s, f)| (Some(s), f));

        // Provider and host name one destination, so they are taken from an earlier line only
        // together, and only for a line that names neither and no model of its own other than
        // the earlier one (a compaction line after the messages it compacts, say). A line that
        // names one of them stands alone: a host from a line about another provider would send
        // the turn to the wrong account.
        let own_provider = mapped("provider")
            .and_then(|(v, f)| text_of(v).map(|s| (s, f)))
            .or_else(|| h.find(PROVIDER_KEYS, |v, _| v.as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string)));
        let own_host = mapped("host")
            .and_then(|(v, f)| v.as_str().and_then(host_of).map(|s| (s, f)))
            .or_else(|| h.find(URL_KEYS, |v, _| v.as_str().and_then(host_of)));
        let same_model = match (&own_model, &earlier_model) {
            (None, _) => true,
            (Some((m, _)), Some((e, _))) => m == e,
            (Some(_), None) => false,
        };
        let ((provider, provider_from), (mut host, mut host_from)) = if own_provider.is_some() || own_host.is_some() {
            for (field, own) in [("provider", &own_provider), ("host", &own_host)].into_iter().filter(|_| !sub_run) {
                match own {
                    Some((v, f)) => st.carry.insert(field.into(), (v.clone(), format!("{f} on an earlier line"))),
                    None => st.carry.remove(field),
                };
            }
            (own_provider.unwrap_or_default(), own_host.unwrap_or_default())
        } else if same_model {
            (carried(st, "provider").unwrap_or_default(), carried(st, "host").unwrap_or_default())
        } else {
            // Another model with no destination named: the earlier destination ends here.
            if !sub_run {
                st.carry.remove("provider");
                st.carry.remove("host");
            }
            Default::default()
        };
        // OpenRouter's generation ids start with "gen-"; its responses name the upstream
        // provider, not OpenRouter, so the id is what says where the turn went.
        if host.is_empty() && id.as_deref().is_some_and(|s| s.starts_with("gen-")) {
            host = "openrouter.ai".to_string();
            host_from = format!("{id_from} (an OpenRouter generation id)");
        }

        let (cwd, cwd_from) = mapped("cwd")
            .and_then(|(v, f)| text_of(v).map(|s| (s, f)))
            .or_else(|| h.find(CWD_KEYS, |v, _| v.as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string)))
            .or_else(|| carried(st, "cwd"))
            .map_or((None, String::new()), |(s, f)| (Some(s), f));

        let (cost, cost_from) = if o.cost_unit == Some(CostUnit::Ignore) {
            (None, String::new())
        } else {
            let found = mapped("cost")
                .and_then(|(v, f)| cost_of(v, "cost", o.cost_unit).map(|(c, _)| (c, f)))
                .or_else(|| h.find(COST_KEYS, |v, k| cost_of(v, k, o.cost_unit)).map(|((c, inner), f)| {
                    let base = f.rsplit_once('.').map_or(String::new(), |(b, _)| format!("{b}."));
                    (c, format!("{base}{inner}"))
                }));
            // OpenRouter with your own key: `cost` is its fee, the provider's bill is upstream.
            let byok = h.obj.get("is_byok").and_then(Value::as_bool) == Some(true);
            let upstream = h
                .obj
                .get("cost_details")
                .and_then(|d| d.get("upstream_inference_cost"))
                .and_then(Value::as_f64)
                .filter(|u| byok && u.is_finite() && *u > 0.0);
            match (found, upstream) {
                (Some((c, f)), Some(u)) => (Some(c + u), format!("{f} + cost_details.upstream_inference_cost (your own key)")),
                (None, Some(u)) => (Some(u), "cost_details.upstream_inference_cost (your own key)".to_string()),
                (Some((c, f)), None) => (Some(c), f),
                // A cost of zero is no figure: harnesses log zero for a model they have no price
                // for, and for one served from your own hardware.
                (None, None) => match h.find(COST_KEYS, |v, _| is_zero_cost(v).then_some(())) {
                    Some(((), f)) if prov => (None, format!("{f} (zero: read as no figure)")),
                    _ => (None, String::new()),
                },
            }
        };

        let key = match &id {
            Some(s) => {
                let base = if global_id(s) { s.clone() } else { format!("f{:016x}:{s}", fnv64(&ctx.key)) };
                st.last_id = Some(base.clone());
                // Two usage objects on one line with the same id are two turns.
                let n = line_ids.entry(base.clone()).or_insert(0usize);
                *n += 1;
                if *n > 1 { format!("{base}#{n}") } else { base }
            }
            None => match (&line_type, &st.last_id) {
                (Some(t), Some(last)) if t.contains("delta") => last.clone(),
                _ => format!("anon:{:016x}", fnv64(&format!("{}|{at}|{idx}", ctx.key))),
            },
        };

        if prov {
            let f = &mut p.fields;
            let mut put = |k: &'static str, v: &Option<(u64, String)>| {
                if let Some((_, from)) = v {
                    f.insert(k, from.clone());
                }
            };
            put("input", &h.raw.input);
            put("output", &h.raw.output);
            put("cache_read", &h.raw.cache_read);
            put("cache_write", &h.raw.cache_write);
            put("cache_write_1h", &h.raw.cache_write_1h);
            put("reasoning", &h.raw.reasoning);
            put("total", &h.raw.total);
            f.insert("time", time_from);
            f.insert("model", model_from);
            f.insert("session", session_from);
            if !provider_from.is_empty() {
                f.insert("provider", provider_from);
            }
            if !host_from.is_empty() {
                f.insert("host", host_from);
            }
            if !cwd_from.is_empty() {
                f.insert("cwd", cwd_from);
            }
            f.insert(
                "id",
                if id_from.is_empty() {
                    "none: a hash of file and position".to_string()
                } else if id.as_deref().is_some_and(global_id) {
                    id_from
                } else {
                    format!("{id_from} (within its file)")
                },
            );
            if !cost_from.is_empty() {
                f.insert("cost", cost_from);
            }
            p.notes = notes;
        }
        out.push(
            Turn {
                key,
                ts,
                model,
                input: c.input,
                output: c.output,
                cache_read: c.cache_read,
                cache_write: c.cache_write,
                cache_write_1h: c.cache_write_1h,
                reasoning: c.reasoning,
                session: Some(session),
                cwd,
                cost,
                provider,
                host,
            },
            p,
            index,
        );
    }
    carry_header(root, st);
}

/// Session, folder, model and destination given on a line, carried to the lines after it.
fn carry_header(root: &Value, st: &mut FileState) {
    let Value::Object(top) = root else { return };
    let mut objs: Vec<(&Map<String, Value>, String)> = vec![(top, String::new())];
    for k in HEADER_KEYS {
        if let Some(Value::Object(m)) = top.get(*k) {
            objs.push((m, format!("{k}.")));
        }
    }
    let ty = type_of(top).map(str::to_ascii_lowercase);
    for (obj, prefix) in objs {
        let at = |k: &str| match &ty {
            Some(t) => format!("{prefix}{k} on an earlier line (type \"{t}\")"),
            None => format!("{prefix}{k} on an earlier line"),
        };
        let mut set = |field: &str, keys: &[&str], f: &dyn Fn(&Value) -> Option<String>| {
            for k in keys {
                if let Some(v) = obj.get(*k).and_then(f) {
                    st.carry.insert(field.to_string(), (v, at(k)));
                    return true;
                }
            }
            false
        };
        let plain = |v: &Value| v.as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
        if !set("session", SESSION_KEYS, &text_of) && ty.as_deref().is_some_and(|t| t.contains("session")) {
            set("session", &["id"], &text_of);
        }
        set("cwd", CWD_KEYS, &plain);
        set("model", MODEL_KEYS, &plain);
        set("provider", PROVIDER_KEYS, &plain);
        set("host", URL_KEYS, &|v| v.as_str().and_then(host_of));
        if let Some((t, _)) = TIME_KEYS.iter().find_map(|k| obj.get(*k).and_then(parse_time)) {
            st.last_ts = Some(t);
        }
    }
}

/* ------------------------------------------------------------- reading files */

const LOG_EXTS: &[&str] = &["jsonl", "ndjson", "json", "log"];

fn ctx_for(path: &Path) -> io::Result<(FileCtx, u64)> {
    let meta = fs::metadata(path)?;
    let mtime_us = meta
        .modified()
        .ok()
        .and_then(|m| m.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_micros().min(i64::MAX as u128) as i64);
    Ok((
        FileCtx {
            key: path.to_string_lossy().into_owned(),
            stem: path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default(),
            mtime_us,
        },
        meta.len(),
    ))
}

/// Whether a file is one JSON document rather than JSON Lines: by its name, else by its start.
fn looks_whole(path: &Path) -> io::Result<bool> {
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
    if ext == "jsonl" || ext == "ndjson" {
        return Ok(false);
    }
    let mut head = Vec::with_capacity(65536);
    File::open(path)?.take(65536).read_to_end(&mut head)?;
    let text = String::from_utf8_lossy(&head);
    let t = text.trim_start();
    if t.starts_with('[') {
        return Ok(true);
    }
    let mut lines = t.lines().filter(|l| !l.trim().is_empty());
    let first_is_doc = lines.next().is_some_and(|l| serde_json::from_str::<Value>(l).is_ok());
    let second_is_doc = lines.next().is_some_and(|l| l.trim_start().starts_with('{'));
    Ok(if first_is_doc && second_is_doc { false } else { ext == "json" })
}

/// One line as JSON: plain, after a `data:` prefix (a stream log), or from its first `{`
/// (a text log with JSON in it).
fn parse_line(line: &str) -> Option<Value> {
    let t = line.trim();
    if t.is_empty() {
        return None;
    }
    if let Ok(v) = serde_json::from_str::<Value>(t) {
        return v.is_object().then_some(v);
    }
    let rest = t.strip_prefix("data:").map(str::trim_start).or_else(|| t.find('{').map(|i| &t[i..]))?;
    serde_json::from_str::<Value>(rest).ok().filter(Value::is_object)
}

/// Reads a log file from byte `from` (0 to read it whole), carrying `state` from where the last
/// reading stopped. `prov` records where each value came from, for the scan.
pub fn read_file(path: &Path, from: u64, state: Option<FileState>, o: &ReadOpts, prov: bool) -> io::Result<FileRead> {
    let (ctx, size) = ctx_for(path)?;
    let mut out = FileRead::default();
    let mut st = if from == 0 { FileState::default() } else { state.unwrap_or_default() };
    if from == 0 {
        st.whole = looks_whole(path)?;
    }
    let mut index = HashMap::new();
    if st.not_json {
        out.end = size;
        out.state = st;
        return Ok(out);
    }
    if st.whole {
        if size > MAX_WHOLE_BYTES {
            out.end = size;
            out.other_lines = 1;
            st.not_json = true;
            out.state = st;
            return Ok(out);
        }
        let text = fs::read(path)?;
        match serde_json::from_slice::<Value>(&text) {
            Ok(Value::Array(items)) => {
                out.json_lines = items.len() as u64;
                for (i, it) in items.iter().enumerate() {
                    detect(it, i as u64, &ctx, &mut st, o, prov, &mut out, &mut index);
                }
            }
            Ok(v) => {
                out.json_lines = 1;
                detect(&v, 0, &ctx, &mut st, o, prov, &mut out, &mut index);
            }
            Err(_) => {
                out.other_lines = 1;
                st.not_json = true;
            }
        }
        out.end = size;
        out.state = st;
        return Ok(out);
    }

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
        let complete = buf.last() == Some(&b'\n');
        let text = String::from_utf8_lossy(&buf);
        let value = parse_line(&text);
        // A last line with no newline yet is taken only once it parses: its writer may be busy.
        if !complete && value.is_none() {
            break;
        }
        let at = pos;
        pos += n as u64;
        match value {
            Some(v) => {
                out.json_lines += 1;
                detect(&v, at, &ctx, &mut st, o, prov, &mut out, &mut index);
            }
            None if !text.trim().is_empty() => {
                out.other_lines += 1;
                // A file whose first 50 lines hold no JSON is not a log.
                if from == 0 && out.json_lines == 0 && out.other_lines >= 50 {
                    st.not_json = true;
                    pos = size.max(pos);
                    break;
                }
            }
            None => {}
        }
    }
    if from == 0 && out.json_lines == 0 && out.other_lines > 0 {
        st.not_json = true;
    }
    out.end = pos;
    out.state = st;
    Ok(out)
}

/* ------------------------------------------------------------ finding files */

/// The files a source covers, leaving out those under `excluded` (folders a built-in reader
/// already reads). Folders are read for log files at any depth; a pattern's `*` stays within a
/// folder and `**` spans any number of them.
pub fn list_files(key: &str, excluded: &[PathBuf]) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let under_excluded = |p: &Path| excluded.iter().any(|e| p.starts_with(e));
    if key.contains(['*', '?']) {
        let comps: Vec<&str> = key.split('/').collect();
        let fixed = comps.iter().take_while(|c| !c.contains(['*', '?'])).count();
        let base = if fixed == 0 { PathBuf::from(".") } else { PathBuf::from(comps[..fixed].join("/")) };
        let base = if key.starts_with('/') && fixed <= 1 { PathBuf::from("/") } else { base };
        let pat: Vec<&str> = comps[fixed..].to_vec();
        let base = fs::canonicalize(&base).unwrap_or(base);
        if !under_excluded(&base) {
            walk_glob(&base, &pat, excluded, 0, &mut out);
        }
    } else {
        let p = PathBuf::from(key);
        let p = fs::canonicalize(&p).unwrap_or(p);
        if p.is_file() {
            if !under_excluded(&p) {
                out.push(p);
            }
        } else if p.is_dir() && !under_excluded(&p) {
            walk_logs(&p, excluded, 0, &mut out);
        }
    }
    out.sort();
    out.dedup();
    out
}

fn walk_logs(dir: &Path, excluded: &[PathBuf], depth: usize, out: &mut Vec<PathBuf>) {
    if depth > 12 {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else { return };
    for e in entries.flatten() {
        let path = e.path();
        let name = e.file_name().to_string_lossy().into_owned();
        let Ok(ft) = e.file_type() else { continue };
        if ft.is_dir() {
            if name == ".git" || name == "node_modules" || excluded.iter().any(|x| path.starts_with(x)) {
                continue;
            }
            walk_logs(&path, excluded, depth + 1, out);
        } else if ft.is_file() || ft.is_symlink() {
            let ext = path.extension().and_then(|x| x.to_str()).unwrap_or("").to_ascii_lowercase();
            if LOG_EXTS.contains(&ext.as_str()) && path.is_file() {
                out.push(path);
            }
        }
    }
}

fn walk_glob(dir: &Path, pat: &[&str], excluded: &[PathBuf], depth: usize, out: &mut Vec<PathBuf>) {
    if depth > 16 {
        return;
    }
    let Some((first, rest)) = pat.split_first() else {
        if dir.is_file() {
            out.push(dir.to_path_buf());
        }
        return;
    };
    if *first == "**" {
        walk_glob(dir, rest, excluded, depth + 1, out);
        let Ok(entries) = fs::read_dir(dir) else { return };
        for e in entries.flatten() {
            let p = e.path();
            if p.is_dir() && !excluded.iter().any(|x| p.starts_with(x)) {
                walk_glob(&p, pat, excluded, depth + 1, out);
            }
        }
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else { return };
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if !glob_match(first, &name) {
            continue;
        }
        let p = e.path();
        if excluded.iter().any(|x| p.starts_with(x)) {
            continue;
        }
        if rest.is_empty() {
            if p.is_file() {
                out.push(p);
            }
        } else if p.is_dir() {
            walk_glob(&p, rest, excluded, depth + 1, out);
        }
    }
}

/// Folders a built-in reader covers, so no source reads them twice: every configured Claude,
/// Codex, Antigravity and Grok account's log folder and the default ones, as real paths.
pub fn builtin_roots(accounts: &[AccountConfig]) -> Vec<PathBuf> {
    let home = crate::config::home_dir();
    let mut roots: Vec<PathBuf> = vec![
        home.join(".claude").join("projects"),
        home.join(".codex").join("sessions"),
        home.join(".gemini").join("antigravity-cli").join("conversations"),
        home.join(".grok").join("sessions"),
    ];
    roots.extend(accounts.iter().filter(|a| !a.provider.is_metered()).map(crate::ledger::account_root));
    let mut out: Vec<PathBuf> = roots.into_iter().map(|r| fs::canonicalize(&r).unwrap_or(r)).collect();
    out.sort();
    out.dedup();
    out
}

/* ------------------------------------------------------------------ pricing */

/// What one turn from a raw log source cost, and which figure that is, in this order: the cost
/// its log recorded; else the account's own price (`price_per_mtok` or `price_like`); else
/// drawdown's price table, when it names the model; else no figure. `counts` are input, output,
/// cache read, cache write, the one-hour part of cache writes, and reasoning (inside output).
pub fn turn_usd(cost: Option<f64>, model: &str, counts: &[u64; 6], price: Option<ModelPrice>) -> (f64, CostBasis) {
    let mut b = CostBasis::default();
    let [input, output, cache_read, cache_write, cache_write_1h, _] = *counts;
    if let Some(usd) = cost.filter(|c| c.is_finite() && *c > 0.0) {
        b.logged_usd = usd;
        b.logged_turns = 1;
    } else if let Some(p) = price {
        b.configured_usd = p.estimate_usd(input, output, cache_read, cache_write);
        b.configured_turns = 1;
    } else if let Some(p) = known_price(model) {
        // As for subscription turns: a one-hour cache write costs 0.75x input more.
        b.list_usd = p.estimate_usd(input, output, cache_read, cache_write)
            + cache_write_1h as f64 * p.input_per_mtok * 0.75 / 1_000_000.0;
        b.list_turns = 1;
    } else {
        b.unpriced_turns = 1;
    }
    (b.total_usd(), b)
}

/* ---------------------------------------------------------------- accounts */

/// The account the turns no account claims are shown under.
pub const UNASSIGNED_ID: &str = "unassigned-usage";

pub fn unassigned_account() -> AccountConfig {
    AccountConfig {
        id: UNASSIGNED_ID.to_string(),
        provider: Provider::Api,
        label: "Unassigned usage".to_string(),
        account_identifier: None,
        plan: "Raw log sources".to_string(),
        monthly_cost_usd: 0.0,
        billing_cycle: BillingCycle::Free,
        renewal_day: None,
        payment_method: None,
        manual_credits: None,
        cli_path: None,
        profile_dir: None,
        env: BTreeMap::new(),
        enabled: true,
        notes: None,
        rules: AccountRules::default(),
        connector: Default::default(),
    }
}

/// What one raw log source held at this reading.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SourceStatus {
    pub name: String,
    /// As configured
    pub path: String,
    /// Log files found
    pub files: usize,
    /// Files read (in whole or from where the last reading stopped) at this reading
    pub files_read: usize,
    /// Turns added or changed at this reading
    pub turns_added: usize,
    /// Stored turns moved to another account because the match rules changed
    #[serde(default, skip_serializing_if = "is_zero")]
    pub turns_rerouted: usize,
    /// Files with no JSON in them, found at this reading
    #[serde(default, skip_serializing_if = "is_zero")]
    pub files_not_logs: usize,
    /// Files another source reads
    #[serde(default, skip_serializing_if = "is_zero")]
    pub files_read_by_another_source: usize,
    /// What this reading did not count, and why (times)
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub skipped: BTreeMap<String, u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

fn is_zero(n: &usize) -> bool {
    *n == 0
}

/// Folders a source must not read: the built-in readers' folders and drawdown's own data and
/// config (its history holds token counts too). The drop-in folder is read only as `inbox`.
fn excluded_for(src: &Source, builtin: &[PathBuf]) -> Vec<PathBuf> {
    let mut ex = builtin.to_vec();
    if src.name != INBOX || src.key != inbox_dir().to_string_lossy() {
        for d in [crate::config::data_dir(), crate::config::config_dir()] {
            ex.push(fs::canonicalize(&d).unwrap_or(d));
        }
    }
    ex
}

/// Brings the ledger up to date with every configured source and the drop-in folder.
pub fn sync_all(
    ledger: &mut crate::ledger::Ledger,
    accounts: &[AccountConfig],
    sources: &[SourceConfig],
) -> Result<Vec<(Source, crate::ledger::SourceSync)>> {
    let router = Router::new(accounts);
    let builtin = builtin_roots(accounts);
    let mut out = Vec::new();
    for src in configured(sources) {
        let st = ledger.sync_source(&src, &router, &excluded_for(&src, &builtin))?;
        out.push((src, st));
    }
    ledger.drop_builtin_copies()?;
    Ok(out)
}

fn status_of(src: &Source, st: &crate::ledger::SourceSync) -> SourceStatus {
    SourceStatus {
        name: src.name.clone(),
        path: src.path.clone(),
        files: st.files,
        files_read: st.read,
        turns_added: st.written,
        turns_rerouted: st.rerouted,
        files_not_logs: st.not_logs.len(),
        files_read_by_another_source: st.elsewhere.len(),
        skipped: st.skips.iter().map(|(k, v)| (k.to_string(), v.0)).collect(),
        warnings: map_warning(src).into_iter().collect(),
    }
}

fn map_warning(src: &Source) -> Option<String> {
    let bad = src.unknown_map_fields();
    (!bad.is_empty()).then(|| {
        format!(
            "{}: \"map\" names fields drawdown does not read ({}). It reads: {}.",
            src.name,
            bad.join(", "),
            MAP_FIELDS.join(", ")
        )
    })
}

fn snapshot(account: &AccountConfig, usage: UsageSummary, warnings: Vec<String>) -> AccountSnapshot {
    let has = crate::ledger::has_turns(&usage);
    let hint = if account.id == UNASSIGNED_ID {
        Some("Turns from raw log sources that no api or local account claims. `drawdown ingest scan <path>` shows where they went and the account to add.".to_string())
    } else if !has {
        Some("No turn from the raw log sources matches this account in the last 30 days. `drawdown ingest scan <path>` shows where a log's turns go.".to_string())
    } else {
        None
    };
    AccountSnapshot {
        account: account.clone(),
        collected_at: Utc::now().to_rfc3339(),
        auth_status: AuthStatus::LocalOnly,
        detected_plan: Some(match (account.provider, account.rules.service.as_deref()) {
            (Provider::Local, _) => "Local models".to_string(),
            (_, Some(service)) => format!("API usage ({service})"),
            _ => "API usage".to_string(),
        }),
        detected_monthly_cost_usd: None,
        detected_renewal_day: None,
        effective_monthly_cost_usd: 0.0,
        cost_is_auto: false,
        detected_identity: None,
        buckets: Vec::new(),
        credits: account.manual_credits.iter().cloned().collect(),
        usage,
        token_spend: AccountTokenSpend::default(),
        quota_updated_at: None,
        hint,
        warnings,
        reported: None,
    }
}

/// One reading of the raw log sources: brings the ledger up to date with them, then the
/// snapshot of every enabled `api` and `local` account (by its index in `accounts`), the
/// unassigned turns as one more account when there are any in the last 30 days, and what each
/// source held. Never fails: a problem becomes a warning on the accounts.
pub fn collect(accounts: &[AccountConfig], config_path: &Path) -> (Vec<(usize, AccountSnapshot)>, Vec<SourceStatus>) {
    let metered: Vec<(usize, &AccountConfig)> = accounts
        .iter()
        .enumerate()
        .filter(|(_, a)| a.enabled && a.provider.is_metered())
        .collect();
    let configs = crate::config::load_config(Some(config_path))
        .map(|c| c.0.sources)
        .unwrap_or_default();
    let has_inbox = fs::read_dir(inbox_dir()).is_ok_and(|mut d| d.next().is_some());
    if metered.is_empty() && configs.is_empty() && !has_inbox {
        return (Vec::new(), Vec::new());
    }
    let fail = |why: String| {
        let snaps = metered
            .iter()
            .map(|(i, a)| (*i, snapshot(a, UsageSummary::default(), vec![why.clone()])))
            .collect();
        (snaps, Vec::new())
    };
    if !crate::ledger::enabled() {
        return fail("Raw log sources are read only through the usage ledger, which DRAWDOWN_NO_LEDGER turns off.".into());
    }
    let result = (|| -> Result<(Vec<(usize, AccountSnapshot)>, Vec<SourceStatus>)> {
        let mut ledger = crate::ledger::Ledger::open()?;
        let synced = sync_all(&mut ledger, accounts, &configs)?;
        let statuses: Vec<SourceStatus> = synced.iter().map(|(s, st)| status_of(s, st)).collect();
        let w = crate::ledger::Window::at(crate::ledger::reading_time());
        let mut snaps = Vec::new();
        for (i, a) in &metered {
            let price = if a.provider == Provider::Api { a.rules.configured_price() } else { None };
            let mut warnings = Vec::new();
            if a.provider == Provider::Api && a.rules.price_like.as_deref().is_some_and(|m| known_price(m).is_none()) {
                warnings.push(format!(
                    "price_like names a model drawdown's price table does not know ({}), so it is not used.",
                    a.rules.price_like.as_deref().unwrap_or_default()
                ));
            }
            if a.rules.effective_rules().is_empty() {
                warnings.push("This account has no `match` and no `service`, so it claims no turns.".into());
            }
            let usage = ledger.claimed_usage(a.provider, &a.id, price, &w)?;
            snaps.push((*i, snapshot(a, usage, warnings)));
        }
        let un = unassigned_account();
        let usage = ledger.claimed_usage(Provider::Api, UNASSIGNED_ID, None, &w)?;
        if usage.last_30d.turns > 0 {
            snaps.push((usize::MAX, snapshot(&un, usage, Vec::new())));
        }
        Ok((snaps, statuses))
    })();
    result.unwrap_or_else(|e| fail(format!("Raw log sources could not be read: {e:#}")))
}

/// The source name match rules see for a turn from `file`: the source's name, or for the
/// drop-in folder the file's name (`drawdown ingest usage --source NAME` writes `NAME.jsonl`).
pub fn source_name_for(src: &Source, file: Option<&Path>) -> String {
    if src.name == INBOX && Path::new(&src.key) == inbox_dir() {
        if let Some(stem) = file.and_then(Path::file_stem) {
            return stem.to_string_lossy().into_owned();
        }
    }
    src.name.clone()
}

/* --------------------------------------------------------------------- scan */

/// One way turns were found in the files scanned: where the counts sat and where every other
/// value came from.
#[derive(Debug, Clone, Serialize)]
pub struct ScanShape {
    /// The type the lines gave themselves (`type`, `event` or `kind`), if any
    #[serde(skip_serializing_if = "String::is_empty")]
    pub line_type: String,
    /// Where the usage object was, as a dotted path from the line ("message.usage")
    pub usage_at: String,
    /// Field: where its value came from
    pub fields: BTreeMap<String, String>,
    /// How the counts were read (cache inside or apart from input, reasoning, totals)
    pub notes: Vec<String>,
    pub turns: u64,
    pub files: usize,
}

/// Turns that went to one destination.
#[derive(Debug, Clone, Serialize)]
pub struct ScanDestination {
    pub source: String,
    pub provider: String,
    pub host: String,
    pub model: String,
    pub turns: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub reasoning_tokens: u64,
    pub total_tokens: u64,
    /// Turns whose log recorded a cost above zero, and its sum in US dollars
    pub logged_cost_turns: u64,
    pub logged_cost_usd: f64,
    /// Turns whose log recorded a cost of exactly zero (read as no figure)
    pub zero_cost_turns: u64,
    /// What drawdown's price table gives for the same turns, when it names the model
    #[serde(skip_serializing_if = "Option::is_none")]
    pub list_price_usd: Option<f64>,
    /// The account the current config sends these turns to, or none (unassigned)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    pub first_at: String,
    pub last_at: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ScanSkip {
    pub reason: String,
    pub times: u64,
    /// Tokens the skipped objects held, where that is known (0 otherwise)
    pub tokens: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct ScanFileNote {
    pub path: String,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ScanReport {
    pub paths: Vec<String>,
    pub files_found: usize,
    pub files_read: usize,
    pub files_with_turns: usize,
    pub json_lines: u64,
    pub other_lines: u64,
    pub turns: u64,
    pub total_tokens: u64,
    pub shapes: Vec<ScanShape>,
    pub destinations: Vec<ScanDestination>,
    pub skipped: Vec<ScanSkip>,
    /// Files not read, and why (at most 20 listed)
    pub files_skipped: Vec<ScanFileNote>,
    pub files_skipped_count: usize,
    pub warnings: Vec<String>,
    /// A config block to paste into the config file: the sources and an account per destination
    pub suggested_config: Value,
}

fn is_private_host(host: &str) -> bool {
    let h = host.split(':').next().unwrap_or(host).trim_matches(['[', ']']);
    if h == "localhost" || h.ends_with(".local") || h.ends_with(".lan") || h.ends_with(".internal") || h.ends_with(".ts.net") {
        return true;
    }
    if let Ok(ip) = h.parse::<std::net::IpAddr>() {
        return match ip {
            std::net::IpAddr::V4(v) => v.is_loopback() || v.is_private() || v.is_link_local() || (v.octets()[0] == 100 && (64..128).contains(&v.octets()[1])),
            std::net::IpAddr::V6(v) => v.is_loopback() || (v.segments()[0] & 0xfe00) == 0xfc00,
        };
    }
    // A bare host name with no dot is on the local network.
    !h.contains('.')
}

fn known_service(provider: &str, host: &str, model: &str) -> Option<&'static str> {
    let p = provider.to_ascii_lowercase();
    let h = host.to_ascii_lowercase();
    if p.contains("openrouter") || h.ends_with("openrouter.ai") {
        Some("openrouter")
    } else if p.contains("fireworks") || h.ends_with("fireworks.ai") || model.starts_with("accounts/fireworks/") {
        Some("fireworks")
    } else if p.contains("venice") || h.ends_with("venice.ai") {
        Some("venice")
    } else {
        None
    }
}

/// Reads logs without writing anything and says what they hold: the shapes found and where each
/// field came from, the turns by destination and the account each goes to, what was skipped and
/// why, and a config block to paste.
pub fn scan(paths: &[String], accounts: &[AccountConfig], sources: &[SourceConfig]) -> ScanReport {
    let router = Router::new(accounts);
    let builtin = builtin_roots(accounts);
    let mut files_found = 0usize;
    let mut files_read = 0usize;
    let mut files_with_turns = 0usize;
    let mut json_lines = 0u64;
    let mut other_lines = 0u64;
    let mut skipped: BTreeMap<&'static str, (u64, u64)> = BTreeMap::new();
    let mut file_notes: Vec<ScanFileNote> = Vec::new();
    type ShapeKey = (String, String, Vec<(String, String)>);
    let mut shapes: BTreeMap<ShapeKey, (BTreeSet<&'static str>, u64, BTreeSet<usize>)> = BTreeMap::new();
    struct DestAcc {
        c: [u64; 6],
        turns: u64,
        cost_turns: u64,
        zero_cost: u64,
        cost: f64,
        list: Option<f64>,
        first: i64,
        last: i64,
    }
    let mut dests: BTreeMap<Destination, DestAcc> = BTreeMap::new();
    let mut seen_keys: HashMap<String, ()> = HashMap::new();
    let mut warnings: BTreeSet<String> = BTreeSet::new();
    let mut source_entries: Vec<Value> = Vec::new();
    let mut file_no = 0usize;

    for raw in paths {
        let cfg = sources
            .iter()
            .find(|s| expand_tilde(s.path.trim()) == expand_tilde(raw.trim()))
            .cloned()
            .unwrap_or_else(|| SourceConfig {
                path: raw.clone(),
                name: None,
                map: BTreeMap::new(),
                counters: Counters::Auto,
                cost_unit: None,
                enabled: true,
            });
        let src = Source::from_config(&cfg);
        if let Some(w) = map_warning(&src) {
            warnings.insert(w);
        }
        source_entries.push(serde_json::to_value(&cfg).unwrap_or(Value::Null));
        let excluded = excluded_for(&src, &[]);
        let all = list_files(&src.key, &excluded);
        if all.is_empty() {
            warnings.insert(format!("{raw}: no log file found (read: files, folders of *.jsonl, *.ndjson, *.json, *.log, and globs)"));
        }
        for path in all {
            files_found += 1;
            if builtin.iter().any(|b| path.starts_with(b)) {
                file_notes.push(ScanFileNote {
                    path: path.display().to_string(),
                    reason: "in a folder drawdown reads itself (Claude Code, Codex, Antigravity or Grok Build): not read again".into(),
                });
                continue;
            }
            let read = match read_file(&path, 0, None, &src.opts(), true) {
                Ok(r) => r,
                Err(e) => {
                    file_notes.push(ScanFileNote { path: path.display().to_string(), reason: format!("could not be read: {e}") });
                    continue;
                }
            };
            files_read += 1;
            file_no += 1;
            json_lines += read.json_lines;
            other_lines += read.other_lines;
            if read.state.not_json {
                file_notes.push(ScanFileNote {
                    path: path.display().to_string(),
                    reason: if read.state.whole {
                        "not JSON, or over 64 MB as one JSON document".into()
                    } else {
                        "no JSON lines: not a log".into()
                    },
                });
                continue;
            }
            if read.turns.is_empty() && read.json_lines > 0 && read.skips.is_empty() {
                file_notes.push(ScanFileNote {
                    path: path.display().to_string(),
                    reason: "JSON with no token counts found in it".into(),
                });
            }
            if !read.turns.is_empty() {
                files_with_turns += 1;
            }
            for (why, (n, t)) in &read.skips {
                let e = skipped.entry(why).or_default();
                e.0 += n;
                e.1 += t;
            }
            let sname = source_name_for(&src, Some(&path));
            for (t, p) in &read.turns {
                if seen_keys.insert(t.key.clone(), ()).is_some() {
                    let e = skipped.entry("the same turn in another file (counted once)").or_default();
                    e.0 += 1;
                    continue;
                }
                let fields: Vec<(String, String)> = p.fields.iter().map(|(k, v)| (k.to_string(), v.clone())).collect();
                let s = shapes.entry((p.line_type.clone(), p.shape.clone(), fields)).or_default();
                s.0.extend(p.notes.iter().copied());
                s.1 += 1;
                s.2.insert(file_no);
                for n in &p.notes {
                    if *n == NOTE_NAIVE_TIME || *n == NOTE_TOTAL_DISAGREES {
                        warnings.insert(format!("{}: {n}", p.shape));
                    }
                }
                if p.fields.get("model").is_some_and(|m| m.starts_with("nowhere")) {
                    warnings.insert("Some turns name no model: they are listed as \"unknown\" and get no price from the table. Add \"model\" to the source's map if the log has it under another name.".into());
                }
                if p.fields.get("time").is_some_and(|m| m.contains("modified time")) {
                    warnings.insert("Some turns have no time in the log: they take the file's modified time. Add \"time\" to the source's map if the log has it under another name.".into());
                }
                let d = Destination { source: sname.clone(), provider: t.provider.clone(), host: t.host.clone(), model: t.model.clone() };
                let a = dests.entry(d).or_insert(DestAcc { c: [0; 6], turns: 0, cost_turns: 0, zero_cost: 0, cost: 0.0, list: Some(0.0), first: t.ts, last: t.ts });
                if p.fields.get("cost").is_some_and(|f| f.ends_with("(zero: read as no figure)")) {
                    a.zero_cost += 1;
                }
                let c = [t.input, t.output, t.cache_read, t.cache_write, t.cache_write_1h, t.reasoning];
                for k in 0..6 {
                    a.c[k] += c[k];
                }
                a.turns += 1;
                if let Some(cost) = t.cost {
                    a.cost_turns += 1;
                    a.cost += cost;
                }
                let (_, b) = turn_usd(None, &t.model, &c, None);
                a.list = if b.list_turns == 1 { a.list.map(|x| x + b.list_usd) } else { None };
                a.first = a.first.min(t.ts);
                a.last = a.last.max(t.ts);
            }
        }
    }

    let iso = |us: i64| {
        Utc.timestamp_micros(us)
            .single()
            .map(|d| d.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
            .unwrap_or_default()
    };
    let mut destinations: Vec<ScanDestination> = dests
        .into_iter()
        .map(|(d, a)| ScanDestination {
            account: router.route(&d).map(|c| c.id.clone()),
            source: d.source,
            provider: d.provider,
            host: d.host,
            model: d.model,
            turns: a.turns,
            input_tokens: a.c[0],
            output_tokens: a.c[1],
            cache_read_tokens: a.c[2],
            cache_write_tokens: a.c[3],
            reasoning_tokens: a.c[5],
            total_tokens: a.c[0] + a.c[1] + a.c[2] + a.c[3],
            logged_cost_turns: a.cost_turns,
            logged_cost_usd: a.cost,
            zero_cost_turns: a.zero_cost,
            list_price_usd: a.list,
            first_at: iso(a.first),
            last_at: iso(a.last),
        })
        .collect();
    destinations.sort_by(|a, b| b.total_tokens.cmp(&a.total_tokens).then(a.model.cmp(&b.model)));

    let mut shape_list: Vec<ScanShape> = shapes
        .into_iter()
        .map(|((line_type, usage_at, fields), (notes, turns, files))| ScanShape {
            line_type,
            usage_at,
            fields: fields.into_iter().collect(),
            notes: notes.into_iter().map(str::to_string).collect(),
            turns,
            files: files.len(),
        })
        .collect();
    shape_list.sort_by(|a, b| b.turns.cmp(&a.turns));

    // A suggested account per destination group no account claims: local for a host on this
    // machine or the local network, else api (with its service when the host or provider says).
    let mut suggested_accounts: Vec<Value> = Vec::new();
    // (cost logged, service, host on this machine or network, every turn logged a zero cost)
    let mut groups: BTreeMap<(String, String), (bool, Option<&'static str>, bool, bool)> = BTreeMap::new();
    for d in destinations.iter().filter(|d| d.account.is_none()) {
        let g = groups.entry((d.provider.clone(), d.host.clone())).or_insert((false, None, true, true));
        g.0 |= d.logged_cost_turns > 0;
        g.1 = g.1.or(known_service(&d.provider, &d.host, &d.model));
        g.2 &= !d.host.is_empty() && is_private_host(&d.host);
        g.3 &= d.zero_cost_turns == d.turns;
    }
    let mut ids = BTreeSet::new();
    for ((provider, host), (logged, service, private, all_zero)) in groups {
        let by_zero = !private && host.is_empty() && all_zero && !logged && service.is_none();
        let local = (private || by_zero) && service.is_none();
        if by_zero {
            warnings.insert(format!(
                "{}: every turn logs a cost of zero and no host, so it is suggested as a local account. If it is a paid service, make it an api account with \"price_per_mtok\" or \"price_like\".",
                if provider.is_empty() { "Turns with no provider" } else { provider.as_str() }
            ));
        }
        let base = service
            .map(str::to_string)
            .or_else(|| (!provider.is_empty()).then(|| crate::config::slugify(&provider)))
            .or_else(|| (!host.is_empty()).then(|| crate::config::slugify(host.split(':').next().unwrap_or(&host))))
            .unwrap_or_else(|| "logs".to_string());
        let mut id = format!("{}-{base}", if local { "local" } else { "api" });
        let mut n = 2;
        while !ids.insert(id.clone()) {
            id = format!("{}-{base}-{n}", if local { "local" } else { "api" });
            n += 1;
        }
        let mut m = Map::new();
        if !provider.is_empty() {
            m.insert("provider".into(), Value::String(provider.clone()));
        } else if !host.is_empty() {
            m.insert("host".into(), Value::String(host.clone()));
        } else {
            m.insert("model".into(), Value::String("*".into()));
        }
        let mut acc = serde_json::json!({
            "id": id,
            "provider": if local { "local" } else { "api" },
            "label": service.map_or_else(|| if provider.is_empty() { base.clone() } else { provider.clone() }, |s| s.to_string()),
        });
        if let Some(s) = service {
            acc["service"] = Value::String(s.into());
        } else {
            acc["match"] = Value::Object(m);
        }
        if local {
            acc["monthly_cost_usd"] = serde_json::json!(0);
        } else {
            acc["billing_cycle"] = Value::String("pay_as_you_go".into());
            if !logged {
                warnings.insert(format!(
                    "No cost is logged for {}: give its account \"price_per_mtok\" or \"price_like\", or it is priced from drawdown's table where the model is known.",
                    if provider.is_empty() { &host } else { &provider }
                ));
            }
        }
        suggested_accounts.push(acc);
    }
    for (why, _) in &skipped {
        if *why == SKIP_RUN_TOTAL || *why == SKIP_SIBLING_TOTAL {
            warnings.insert(format!("Some usage objects were running totals and were not counted ({why})."));
        }
    }
    let total_tokens = destinations.iter().map(|d| d.total_tokens).sum();
    let turns = destinations.iter().map(|d| d.turns).sum();
    let files_skipped_count = file_notes.len();
    file_notes.truncate(20);
    ScanReport {
        paths: paths.to_vec(),
        files_found,
        files_read,
        files_with_turns,
        json_lines,
        other_lines,
        turns,
        total_tokens,
        shapes: shape_list,
        destinations,
        skipped: skipped
            .into_iter()
            .map(|(r, (n, t))| ScanSkip { reason: r.to_string(), times: n, tokens: t })
            .collect(),
        files_skipped: file_notes,
        files_skipped_count,
        warnings: warnings.into_iter().collect(),
        suggested_config: serde_json::json!({ "sources": source_entries, "accounts": suggested_accounts }),
    }
}

/// "1 turn", "2,048 turns".
fn counted(n: u64, one: &str, many: &str) -> String {
    format!("{} {}", crate::insight::commas(n), if n == 1 { one } else { many })
}

fn usd(x: f64) -> String {
    if x == 0.0 {
        "$0".into()
    } else if x < 0.01 {
        format!("${x:.6}")
    } else {
        format!("${x:.2}")
    }
}

pub fn render_scan(r: &ScanReport) -> String {
    use std::fmt::Write as _;
    let c = crate::insight::commas;
    let mut s = String::new();
    let _ = writeln!(s, "Scanned {}", r.paths.join(", "));
    let _ = writeln!(
        s,
        "Files     {} found, {} read, {} with turns. {} JSON lines, {} other lines.",
        c(r.files_found as u64),
        c(r.files_read as u64),
        c(r.files_with_turns as u64),
        c(r.json_lines),
        c(r.other_lines)
    );
    let _ = writeln!(s, "Turns     {}, {}. Nothing was written.", counted(r.turns, "turn", "turns"), counted(r.total_tokens, "token", "tokens"));
    for (i, sh) in r.shapes.iter().enumerate() {
        let kind = if sh.line_type.is_empty() { String::new() } else { format!(" on \"{}\" lines", sh.line_type) };
        let _ = writeln!(
            s,
            "\nShape {}: usage at {}{kind}  ({} in {})",
            i + 1,
            sh.usage_at,
            counted(sh.turns, "turn", "turns"),
            counted(sh.files as u64, "file", "files")
        );
        for (k, v) in &sh.fields {
            let _ = writeln!(s, "  {k:<15} {v}");
        }
        for n in &sh.notes {
            let _ = writeln!(s, "  - {n}");
        }
    }
    if !r.destinations.is_empty() {
        let _ = writeln!(s, "\nWhere the turns went");
        for d in &r.destinations {
            let place = match (d.provider.is_empty(), d.host.is_empty()) {
                (false, false) => format!("{} ({})", d.provider, d.host),
                (false, true) => d.provider.clone(),
                (true, false) => d.host.clone(),
                (true, true) => "no provider or host logged".into(),
            };
            let cost = if d.logged_cost_turns > 0 {
                format!("logged cost {} on {}", usd(d.logged_cost_usd), counted(d.logged_cost_turns, "turn", "turns"))
            } else if d.zero_cost_turns > 0 {
                format!("cost logged as zero on {} (read as no figure)", counted(d.zero_cost_turns, "turn", "turns"))
            } else {
                "no cost logged".into()
            };
            let list = d.list_price_usd.map_or_else(|| "model not in drawdown's price table".to_string(), |x| format!("price table {}", usd(x)));
            let _ = writeln!(
                s,
                "  {place}  {}\n    {}, {} (in {}, out {}, cache read {}, cache write {}), {} to {}\n    {cost}; {list}\n    account: {}",
                d.model,
                counted(d.turns, "turn", "turns"),
                counted(d.total_tokens, "token", "tokens"),
                c(d.input_tokens),
                c(d.output_tokens),
                c(d.cache_read_tokens),
                c(d.cache_write_tokens),
                d.first_at.get(..10).unwrap_or(&d.first_at),
                d.last_at.get(..10).unwrap_or(&d.last_at),
                d.account.as_deref().unwrap_or("none (unassigned)")
            );
        }
    }
    if !r.skipped.is_empty() {
        let _ = writeln!(s, "\nNot counted");
        for k in &r.skipped {
            let tokens = if k.tokens > 0 { format!(", {} tokens", c(k.tokens)) } else { String::new() };
            let _ = writeln!(s, "  {:>8}  {}{tokens}", c(k.times), k.reason);
        }
    }
    if r.files_skipped_count > 0 {
        let _ = writeln!(s, "\nFiles not read ({})", c(r.files_skipped_count as u64));
        for f in &r.files_skipped {
            let _ = writeln!(s, "  {}: {}", f.path, f.reason);
        }
    }
    if !r.warnings.is_empty() {
        let _ = writeln!(s, "\nCheck");
        for w in &r.warnings {
            let _ = writeln!(s, "  - {w}");
        }
    }
    let _ = writeln!(s, "\nTo read these logs at every reading, add to the config file:");
    let _ = writeln!(s, "{}", serde_json::to_string_pretty(&r.suggested_config).unwrap_or_default());
    s
}

pub fn run_scan(config: Option<&Path>, paths: &[String], json: bool) -> Result<()> {
    if paths.is_empty() {
        bail!("Give at least one file, folder or glob to scan.");
    }
    let cfg = crate::config::load_config(config)?.0;
    let report = scan(paths, &cfg.accounts, &cfg.sources);
    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        print!("{}", render_scan(&report));
    }
    Ok(())
}

/* ---------------------------------------------------------------- drop-in */

/// The fields of the drop-in line format, in the order they are written.
pub const CANONICAL_FIELDS: &[&str] = &[
    "time", "model", "input_tokens", "output_tokens", "cache_read_tokens", "cache_write_tokens",
    "reasoning_tokens", "cost_usd", "provider", "base_url", "session", "cwd", "id",
];

/// Checks one drop-in line and rewrites it with only the known fields. Message text and any
/// other field are left out, never stored.
pub fn canonical_line(line: &str) -> std::result::Result<(String, Vec<String>), String> {
    let v: Value = serde_json::from_str(line).map_err(|e| format!("not JSON: {e}"))?;
    let Value::Object(obj) = v else {
        return Err("not a JSON object".into());
    };
    let mut out = Map::new();
    let time = obj.get("time").ok_or("no \"time\"")?;
    if parse_time(time).is_none() {
        return Err("\"time\" is not an RFC 3339 time or a number of seconds or milliseconds since 1970".into());
    }
    out.insert("time".into(), time.clone());
    let model = obj
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|m| !m.is_empty())
        .ok_or("no \"model\" (a string)")?;
    out.insert("model".into(), Value::String(model.into()));
    let mut total = 0u64;
    for (k, required) in [
        ("input_tokens", true),
        ("output_tokens", true),
        ("cache_read_tokens", false),
        ("cache_write_tokens", false),
        ("reasoning_tokens", false),
    ] {
        match obj.get(k) {
            None if required => return Err(format!("no \"{k}\"")),
            None => {}
            Some(v) => {
                let n = v.as_u64().ok_or_else(|| format!("\"{k}\" is not a whole number of zero or more"))?;
                if n > MAX_TOKENS {
                    return Err(format!("\"{k}\" is over 100 million"));
                }
                if k != "reasoning_tokens" {
                    total += n;
                }
                out.insert(k.into(), Value::from(n));
            }
        }
    }
    if total == 0 {
        return Err("all token counts are zero".into());
    }
    if let Some(r) = obj.get("reasoning_tokens").and_then(Value::as_u64) {
        if r > obj.get("output_tokens").and_then(Value::as_u64).unwrap_or(0) {
            return Err("\"reasoning_tokens\" is more than \"output_tokens\" (reasoning is part of output)".into());
        }
    }
    if let Some(c) = obj.get("cost_usd") {
        let x = c.as_f64().filter(|x| x.is_finite() && *x >= 0.0).ok_or("\"cost_usd\" is not a number of zero or more")?;
        out.insert("cost_usd".into(), Value::from(x));
    }
    for k in ["provider", "base_url", "session", "cwd", "id"] {
        if let Some(v) = obj.get(k) {
            let s = v.as_str().ok_or_else(|| format!("\"{k}\" is not a string"))?;
            if s.len() > 1024 {
                return Err(format!("\"{k}\" is over 1024 characters"));
            }
            out.insert(k.into(), Value::String(s.into()));
        }
    }
    let ignored: Vec<String> = obj.keys().filter(|k| !CANONICAL_FIELDS.contains(&k.as_str())).cloned().collect();
    Ok((serde_json::to_string(&Value::Object(out)).map_err(|e| e.to_string())?, ignored))
}

/// `drawdown ingest usage`: reads drop-in lines on standard input and appends them, checked
/// and rewritten, to `<data dir>/inbox/<name>.jsonl`. All or nothing: one bad line and none is
/// written.
pub fn run_usage(source: Option<&str>, json: bool) -> Result<()> {
    let name = source.map(str::trim).filter(|s| !s.is_empty()).unwrap_or("usage");
    if !name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')) || name.starts_with('.') {
        bail!("--source takes letters, digits, '-', '_' and '.' only (it names the file in the inbox).");
    }
    let mut input = String::new();
    io::stdin().read_to_string(&mut input).context("could not read standard input")?;
    let mut lines = Vec::new();
    let mut ignored = BTreeSet::new();
    let mut errors = Vec::new();
    for (i, line) in input.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        match canonical_line(line) {
            Ok((l, ig)) => {
                lines.push(l);
                ignored.extend(ig);
            }
            Err(e) => errors.push(format!("line {}: {e}", i + 1)),
        }
    }
    if !errors.is_empty() {
        let shown: Vec<&String> = errors.iter().take(10).collect();
        bail!(
            "Nothing was written: {} not usable.\n{}",
            if errors.len() == 1 { "1 line is".to_string() } else { format!("{} lines are", errors.len()) },
            shown.iter().map(|s| s.as_str()).collect::<Vec<_>>().join("\n")
        );
    }
    let dir = inbox_dir();
    let file = dir.join(format!("{name}.jsonl"));
    if !lines.is_empty() {
        fs::create_dir_all(&dir).with_context(|| format!("could not create {}", dir.display()))?;
        let mut text = lines.join("\n");
        text.push('\n');
        let mut f = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&file)
            .with_context(|| format!("could not open {}", file.display()))?;
        f.write_all(text.as_bytes())?;
    }
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "added": lines.len(),
                "file": file.display().to_string(),
                "ignored_fields": ignored,
            }))?
        );
    } else {
        println!("Added {} to {}.", counted(lines.len() as u64, "turn", "turns"), file.display());
        if !ignored.is_empty() {
            println!(
                "Left out fields drawdown does not keep: {}.",
                ignored.into_iter().collect::<Vec<_>>().join(", ")
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ledger::{Ledger, Window};
    use chrono::Duration as ChronoDuration;
    use serde_json::json;

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "drawdown-sources-{name}-{}-{}",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn ago(hours: f64) -> DateTime<Utc> {
        Utc::now() - ChronoDuration::milliseconds((hours * 3_600_000.0) as i64)
    }

    fn iso(hours: f64) -> String {
        ago(hours).to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
    }

    fn lines(v: &[Value]) -> String {
        v.iter().map(|x| x.to_string() + "\n").collect()
    }

    fn opts(map: &BTreeMap<String, String>) -> ReadOpts<'_> {
        ReadOpts { map, counters: Counters::Auto, cost_unit: None }
    }

    fn read(path: &Path) -> FileRead {
        let map = BTreeMap::new();
        read_file(path, 0, None, &opts(&map), true).unwrap()
    }

    fn account(v: Value) -> AccountConfig {
        serde_json::from_value(v).unwrap()
    }

    /// A harness log in pi's shape: a session header, then messages with camelCase counts, a
    /// failed request with zero usage, a tool result carrying a sub-run's own turns and the
    /// totals over them, and a compaction request.
    fn pi_log() -> String {
        let ms = |h: f64| ago(h).timestamp_millis();
        lines(&[
            json!({"type":"session","version":3,"id":"sess-a","timestamp":iso(5.0),"cwd":"/home/u/project"}),
            json!({"type":"message","id":"n1","parentId":null,"timestamp":iso(4.9),"message":{"role":"user",
                "content":[{"type":"text","text":"hello","usage":{"input_tokens":5,"output_tokens":1}}]}}),
            json!({"type":"message","id":"n2","parentId":"n1","timestamp":iso(4.8),"message":{"role":"assistant",
                "provider":"rig","model":"m-local","responseId":"resp-000000000001","timestamp":ms(4.8),
                "usage":{"input":100,"output":20,"cacheRead":300,"cacheWrite":0,"reasoning":5,"totalTokens":420,
                    "cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0,"total":0}}}}),
            json!({"type":"message","id":"n3","parentId":"n2","timestamp":iso(4.7),"message":{"role":"assistant",
                "provider":"openrouter","model":"vendor/model-x","responseId":"gen-1234567890-abcdefghij",
                "timestamp":ms(4.7),"usage":{"input":10,"output":5,"cacheRead":0,"cacheWrite":50,"totalTokens":65,
                    "cost":{"total":0.0123}}}}),
            json!({"type":"message","id":"n4","parentId":"n3","timestamp":iso(4.6),"message":{"role":"assistant",
                "provider":"rig","model":"m-local","responseId":"resp-000000000002","stopReason":"error",
                "usage":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0,"totalTokens":0}}}),
            json!({"type":"message","id":"n5","parentId":"n4","timestamp":iso(4.5),"message":{"role":"toolResult",
                "toolName":"subagent","usage":{"input":70,"output":9},
                "details":{"results":[{"usage":{"input":70,"output":9,"turns":2},"messages":[
                    {"role":"assistant","model":"m-local","provider":"rig","responseId":"resp-sub-0000000001",
                        "timestamp":ms(4.55),"usage":{"input":30,"output":4}},
                    {"role":"assistant","model":"m-local","provider":"rig","responseId":"resp-sub-0000000002",
                        "timestamp":ms(4.52),"usage":{"input":40,"output":5}}]}]}}}),
            json!({"type":"compaction","id":"n6","parentId":"n5","timestamp":iso(4.4),"summary":"short",
                "usage":{"input":500,"output":50,"cacheRead":0,"cacheWrite":0,"totalTokens":550}}),
        ])
    }

    #[test]
    fn a_session_log_with_headers_tool_results_and_compactions() {
        let dir = temp("pi");
        let f = dir.join("s1.jsonl");
        fs::write(&f, pi_log()).unwrap();
        let r = read(&f);
        let t: Vec<&Turn> = r.turns.iter().map(|x| &x.0).collect();
        assert_eq!(t.len(), 5, "{:#?}", r.turns);
        // n2: cache reads apart from input, reasoning part of output; a logged zero is no cost.
        assert_eq!((t[0].input, t[0].output, t[0].cache_read, t[0].reasoning), (100, 20, 300, 5));
        assert_eq!(t[0].cost, None);
        assert_eq!(t[0].key, "resp-000000000001");
        assert_eq!(t[0].session.as_deref(), Some("sess-a"));
        assert_eq!(t[0].cwd.as_deref(), Some("/home/u/project"));
        assert_eq!((t[0].provider.as_str(), t[0].model.as_str()), ("rig", "m-local"));
        // n3: an OpenRouter generation id names the host; its cost is in dollars.
        assert_eq!((t[1].input, t[1].output, t[1].cache_write), (10, 5, 50));
        assert_eq!(t[1].cost, Some(0.0123));
        assert_eq!(t[1].host, "openrouter.ai");
        // The sub-run's own turns count; the totals over them do not.
        assert_eq!((t[2].input, t[2].output, t[2].key.as_str()), (30, 4, "resp-sub-0000000001"));
        assert_eq!((t[3].input, t[3].output), (40, 5));
        // The compaction request takes the model and destination of the session's last counted
        // turn, not the sub-run's; its short id is scoped to the file.
        assert_eq!((t[4].input, t[4].output), (500, 50));
        assert_eq!((t[4].model.as_str(), t[4].provider.as_str()), ("vendor/model-x", "openrouter"));
        assert_eq!(t[4].host, "", "the generation id that named the host was the earlier line's own");
        assert!(t[4].key.starts_with('f') && t[4].key.ends_with(":n6"), "{}", t[4].key);
        assert_eq!(r.skips.get(SKIP_ZERO).map(|x| x.0), Some(1));
        assert_eq!(r.skips.get(SKIP_TOOL).map(|x| x.0), Some(2));
        // Usage inside message content is never read.
        assert!(t.iter().all(|x| x.input != 5));
        let p = &r.turns[0].1;
        assert_eq!(p.shape, "message.usage");
        assert_eq!(p.fields["cache_read"], "cacheRead");
        assert_eq!(p.fields["session"], "id on an earlier line (type \"session\")");
        assert!(p.notes.contains(NOTE_READ_APART) && p.notes.contains(NOTE_TOTAL_AGREES));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn openai_chat_completions_with_cache_reasoning_and_streaming_copies() {
        let dir = temp("openai");
        let f = dir.join("openai.jsonl");
        let secs = ago(2.0).timestamp();
        fs::write(
            &f,
            lines(&[
                json!({"id":"chatcmpl-aaa111","object":"chat.completion","created":secs,"model":"test-mini",
                    "usage":{"prompt_tokens":1000,"completion_tokens":300,"total_tokens":1300,
                        "prompt_tokens_details":{"cached_tokens":800},"completion_tokens_details":{"reasoning_tokens":200}}}),
                json!({"id":"chatcmpl-bbb222","object":"chat.completion.chunk","created":secs,"model":"test-mini",
                    "choices":[{"delta":{"content":"hi"}}]}),
                json!({"id":"chatcmpl-bbb222","object":"chat.completion.chunk","created":secs,"model":"test-mini",
                    "choices":[],"usage":{"prompt_tokens":50,"completion_tokens":10,"total_tokens":60}}),
                json!({"id":"chatcmpl-bbb222","object":"chat.completion.chunk","created":secs,"model":"test-mini",
                    "choices":[],"usage":{"prompt_tokens":50,"completion_tokens":10,"total_tokens":60}}),
            ]),
        )
        .unwrap();
        let r = read(&f);
        assert_eq!(r.turns.len(), 2);
        let a = &r.turns[0].0;
        // Cached tokens are inside prompt_tokens: taken out. Reasoning is inside completion_tokens.
        assert_eq!((a.input, a.cache_read, a.output, a.reasoning), (200, 800, 300, 200));
        assert_eq!(a.ts, secs * 1_000_000);
        assert!(r.turns[0].1.notes.contains(NOTE_READ_INSIDE));
        let b = &r.turns[1].0;
        assert_eq!((b.input, b.output), (50, 10));
        assert_eq!(r.skips.get(SKIP_DUPLICATE).map(|x| x.0), Some(1));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn anthropic_messages_inside_a_proxy_record() {
        let dir = temp("anthropic");
        let f = dir.join("anthropic.jsonl");
        fs::write(
            &f,
            lines(&[json!({"timestamp":iso(1.0),"request":{"model":"claude-test-model","base_url":"https://api.anthropic.com/v1"},
                "response":{"id":"msg_01ABCDEFGHIJKLMN","type":"message","role":"assistant","model":"claude-test-model",
                    "usage":{"input_tokens":12,"output_tokens":340,"cache_read_input_tokens":5000,
                        "cache_creation_input_tokens":2000,
                        "cache_creation":{"ephemeral_5m_input_tokens":1500,"ephemeral_1h_input_tokens":500}}}})]),
        )
        .unwrap();
        let r = read(&f);
        assert_eq!(r.turns.len(), 1);
        let t = &r.turns[0].0;
        assert_eq!((t.input, t.output, t.cache_read, t.cache_write, t.cache_write_1h), (12, 340, 5000, 2000, 500));
        assert_eq!(t.key, "msg_01ABCDEFGHIJKLMN");
        assert_eq!(t.host, "api.anthropic.com");
        let p = &r.turns[0].1;
        assert_eq!(p.shape, "response.usage");
        assert_eq!(p.fields["host"], "request.base_url");
        assert_eq!(p.fields["time"], "timestamp");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_flat_proxy_log_with_cost_in_cents() {
        let dir = temp("proxy");
        let f = dir.join("proxy.log");
        let ms = ago(3.0).timestamp_millis();
        fs::write(
            &f,
            lines(&[
                json!({"ts":ms,"provider":"fireworks","base_url":"https://api.fireworks.ai/inference/v1",
                    "model":"accounts/fireworks/models/test-model","prompt_tokens":1200,"completion_tokens":80,
                    "cost_cents":0.5,"request_id":"req-1"}),
                json!({"ts":ms,"provider":"fireworks","model":"accounts/fireworks/models/test-model",
                    "prompt_tokens":0,"completion_tokens":0,"request_id":"req-2"}),
            ]),
        )
        .unwrap();
        let r = read(&f);
        assert_eq!(r.turns.len(), 1);
        let t = &r.turns[0].0;
        assert_eq!((t.input, t.output), (1200, 80));
        assert!((t.cost.unwrap() - 0.005).abs() < 1e-12);
        assert_eq!(t.ts, ms * 1000);
        assert_eq!((t.provider.as_str(), t.host.as_str()), ("fireworks", "api.fireworks.ai"));
        assert!(t.key.ends_with(":req-1"), "a short id is scoped to its file: {}", t.key);
        assert_eq!(r.turns[0].1.shape, "the line");
        assert_eq!(r.skips.get(SKIP_ZERO).map(|x| x.0), Some(1));

        // A line that names its own provider does not take the host of the line before it.
        let g = dir.join("mixed.jsonl");
        fs::write(
            &g,
            lines(&[
                json!({"ts":ms,"base_url":"https://openrouter.ai/api/v1","model":"a/b","prompt_tokens":10,"completion_tokens":1}),
                json!({"ts":ms,"provider":"fireworks","model":"a/b","prompt_tokens":20,"completion_tokens":2}),
                json!({"ts":ms,"model":"c/d","prompt_tokens":30,"completion_tokens":3}),
                json!({"ts":ms,"prompt_tokens":40,"completion_tokens":4}),
            ]),
        )
        .unwrap();
        let r = read(&g);
        let got: Vec<(&str, &str)> = r.turns.iter().map(|x| (x.0.provider.as_str(), x.0.host.as_str())).collect();
        assert_eq!(got, vec![("", "openrouter.ai"), ("fireworks", ""), ("", ""), ("", "")]);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn gemini_usage_metadata_in_a_whole_file_json_array() {
        let dir = temp("gemini");
        let f = dir.join("gemini.json");
        let doc = json!([{"createTime":iso(6.0),"modelVersion":"gemini-test","responseId":"gem-resp-0000000001",
            "usageMetadata":{"promptTokenCount":1000,"candidatesTokenCount":100,"thoughtsTokenCount":50,
                "cachedContentTokenCount":600,"totalTokenCount":1150}}]);
        fs::write(&f, serde_json::to_string_pretty(&doc).unwrap()).unwrap();
        let r = read(&f);
        assert!(r.state.whole);
        assert_eq!(r.turns.len(), 1);
        let t = &r.turns[0].0;
        // Cached content is inside the prompt count; thoughts are apart from candidates.
        assert_eq!((t.input, t.cache_read, t.output, t.reasoning), (400, 600, 150, 50));
        assert_eq!(t.model, "gemini-test");
        assert!(r.turns[0].1.notes.contains(NOTE_REASONING_APART));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn running_totals_are_dropped_or_turned_into_differences() {
        let dir = temp("cumulative");
        // A running total beside the turn's own counts (Codex's shape): the total is dropped.
        let f = dir.join("beside.jsonl");
        fs::write(
            &f,
            lines(&[json!({"timestamp":iso(1.0),"type":"event_msg","payload":{"type":"token_count","info":{
                "total_token_usage":{"input_tokens":1000,"cached_input_tokens":200,"output_tokens":100,
                    "reasoning_output_tokens":30,"total_tokens":1100},
                "last_token_usage":{"input_tokens":400,"cached_input_tokens":100,"output_tokens":40,
                    "reasoning_output_tokens":10,"total_tokens":440}}}})]),
        )
        .unwrap();
        let r = read(&f);
        assert_eq!(r.turns.len(), 1);
        let t = &r.turns[0].0;
        assert_eq!((t.input, t.cache_read, t.output, t.reasoning), (300, 100, 40, 10));
        assert_eq!(t.session.as_deref(), Some("beside"), "no session id: the file name");
        assert_eq!(r.skips.get(SKIP_SIBLING_TOTAL).map(|x| x.0), Some(1));

        // Only running totals, per session: each turn is the difference from the one before.
        let g = dir.join("running.jsonl");
        fs::write(
            &g,
            lines(&[
                json!({"time":iso(4.0),"session_id":"s1","cumulative_usage":{"input_tokens":100,"output_tokens":10}}),
                json!({"time":iso(3.0),"session_id":"s1","cumulative_usage":{"input_tokens":250,"output_tokens":30}}),
                json!({"time":iso(2.0),"session_id":"s1","cumulative_usage":{"input_tokens":250,"output_tokens":30}}),
                json!({"time":iso(1.0),"session_id":"s2","cumulative_usage":{"input_tokens":40,"output_tokens":4}}),
            ]),
        )
        .unwrap();
        let r = read(&g);
        let got: Vec<(u64, u64)> = r.turns.iter().map(|x| (x.0.input, x.0.output)).collect();
        assert_eq!(got, vec![(100, 10), (150, 20), (40, 4)]);
        assert_eq!(r.skips.get(SKIP_NO_CHANGE).map(|x| x.0), Some(1));
        assert!(r.turns[1].1.notes.contains(NOTE_CUMULATIVE));

        // A run's total after the turns it adds up.
        let h = dir.join("result.jsonl");
        fs::write(
            &h,
            lines(&[
                json!({"type":"assistant","timestamp":iso(1.0),"message":{"id":"msg_turn_000000000001","model":"m",
                    "usage":{"input_tokens":10,"output_tokens":5}}}),
                json!({"type":"result","timestamp":iso(0.9),"usage":{"input_tokens":10,"output_tokens":5},"total_cost_usd":0.5}),
            ]),
        )
        .unwrap();
        let r = read(&h);
        assert_eq!(r.turns.len(), 1);
        assert_eq!(r.skips.get(SKIP_RUN_TOTAL).map(|x| x.0), Some(1));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn files_that_are_not_logs_and_a_map_for_unknown_names() {
        let dir = temp("other");
        let notes = dir.join("notes.log");
        fs::write(&notes, "started\nnothing to see\n").unwrap();
        let r = read(&notes);
        assert!(r.state.not_json && r.turns.is_empty());
        let doc = dir.join("settings.json");
        fs::write(&doc, r#"{"theme":"dark","input":3,"output":4}"#).unwrap();
        assert!(read(&doc).turns.is_empty(), "generic names count only inside a usage object");

        let f = dir.join("custom.jsonl");
        fs::write(&f, lines(&[json!({"when":iso(2.0),"engine":"x-model","stats":{"in":7,"out":3}})])).unwrap();
        assert!(read(&f).turns.is_empty());
        let map: BTreeMap<String, String> = [("input", "stats.in"), ("output", "stats.out"), ("time", "when"), ("model", "engine")]
            .into_iter()
            .map(|(a, b)| (a.to_string(), b.to_string()))
            .collect();
        let r = read_file(&f, 0, None, &opts(&map), true).unwrap();
        assert_eq!(r.turns.len(), 1);
        let t = &r.turns[0].0;
        assert_eq!((t.input, t.output, t.model.as_str()), (7, 3, "x-model"));
        assert_eq!(r.turns[0].1.fields["input"], "stats.in (from map)");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_file_read_in_parts_gives_what_it_gives_read_whole() {
        let dir = temp("parts");
        let all = pi_log();
        let f = dir.join("s.jsonl");
        let cut = all.match_indices('\n').nth(2).unwrap().0 + 1;
        // Half a line at the end waits for the rest.
        fs::write(&f, &all[..cut + 10]).unwrap();
        let map = BTreeMap::new();
        let first = read_file(&f, 0, None, &opts(&map), false).unwrap();
        assert_eq!(first.end as usize, cut);
        fs::write(&f, &all).unwrap();
        let state: FileState = serde_json::from_str(&serde_json::to_string(&first.state).unwrap()).unwrap();
        let rest = read_file(&f, first.end, Some(state), &opts(&map), false).unwrap();
        let whole = read_file(&f, 0, None, &opts(&map), false).unwrap();
        let parts: Vec<Turn> = first.turns.into_iter().chain(rest.turns).map(|x| x.0).collect();
        let whole: Vec<Turn> = whole.turns.into_iter().map(|x| x.0).collect();
        assert_eq!(parts, whole);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn routing_by_service_match_rules_and_config_order() {
        let accounts = vec![
            account(json!({"id":"claude-1","provider":"claude","label":"Claude"})),
            account(json!({"id":"rig","provider":"local","label":"Rig","match":{"provider":["rig","home-server"]}})),
            account(json!({"id":"or","provider":"api","label":"OpenRouter","service":"openrouter"})),
            account(json!({"id":"fw","provider":"api","label":"Fireworks","service":"fireworks",
                "price_per_mtok":{"input":1.0,"output":2.0}})),
            account(json!({"id":"any","provider":"api","label":"Rest","match":[{"model":"test-*"},{"host":"example.net"}]})),
        ];
        let r = Router::new(&accounts);
        let d = |provider: &str, host: &str, model: &str| Destination {
            source: "pi".into(),
            provider: provider.into(),
            host: host.into(),
            model: model.into(),
        };
        let to = |x: Destination| r.route(&x).map(|c| c.id.clone());
        assert_eq!(to(d("rig", "", "m")), Some("rig".into()));
        assert_eq!(to(d("HOME-SERVER", "", "m")), Some("rig".into()));
        assert_eq!(to(d("", "openrouter.ai", "m")), Some("or".into()));
        assert_eq!(to(d("OpenRouter", "", "m")), Some("or".into()));
        assert_eq!(to(d("", "", "accounts/fireworks/models/x")), Some("fw".into()));
        assert_eq!(to(d("", "api.fireworks.ai", "m")), Some("fw".into()));
        assert_eq!(to(d("", "", "test-mini")), Some("any".into()));
        assert_eq!(to(d("", "eu.example.net:8443", "m")), Some("any".into()));
        assert_eq!(to(d("", "notexample.net", "m")), None);
        assert_eq!(to(d("anthropic", "", "claude-x")), None);
        // A change to any rule changes the fingerprint, so stored turns are routed again.
        let mut changed = accounts.clone();
        changed[2].rules.service = Some("venice".into());
        assert_ne!(Router::new(&changed).fingerprint(), r.fingerprint());
        let p = accounts[3].rules.configured_price().unwrap();
        assert_eq!((p.cache_read_per_mtok, p.cache_write_per_mtok), (1.0, 1.0));
    }

    #[test]
    fn dollars_come_from_the_log_then_the_account_then_the_table() {
        let c = [1_000_000, 1_000_000, 0, 0, 0, 0];
        let own = ModelPrice { input_per_mtok: 1.0, output_per_mtok: 2.0, cache_read_per_mtok: 0.1, cache_write_per_mtok: 1.0 };
        let (usd, b) = turn_usd(Some(0.5), "claude-opus-4-8", &c, Some(own));
        assert_eq!((usd, b.logged_turns), (0.5, 1));
        let (usd, b) = turn_usd(Some(0.0), "claude-opus-4-8", &c, Some(own));
        assert_eq!((usd, b.configured_turns), (3.0, 1));
        let (usd, b) = turn_usd(None, "claude-opus-4-8", &c, None);
        assert_eq!((usd, b.list_turns), (30.0, 1));
        let (usd, b) = turn_usd(None, "some-unknown-model", &c, None);
        assert_eq!((usd, b.unpriced_turns), (0.0, 1));
    }

    #[test]
    fn drop_in_lines_are_checked_and_keep_only_known_fields() {
        let (line, ignored) = canonical_line(
            r#"{"time":"2026-12-01T10:00:00Z","model":"m","input_tokens":10,"output_tokens":2,"cache_read_tokens":5,"prompt":"secret text","session":"s"}"#,
        )
        .unwrap();
        assert!(!line.contains("secret"));
        assert_eq!(ignored, vec!["prompt".to_string()]);
        let v: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(v["cache_read_tokens"], 5);
        for bad in [
            r#"{"model":"m","input_tokens":1,"output_tokens":1}"#,
            r#"{"time":"yesterday","model":"m","input_tokens":1,"output_tokens":1}"#,
            r#"{"time":1765000000,"model":"m","input_tokens":-1,"output_tokens":1}"#,
            r#"{"time":1765000000,"model":"m","input_tokens":0,"output_tokens":0}"#,
            r#"{"time":1765000000,"model":"m","input_tokens":1,"output_tokens":1,"reasoning_tokens":5}"#,
            r#"[1,2]"#,
        ] {
            assert!(canonical_line(bad).is_err(), "{bad}");
        }
        // The detector reads the drop-in format as written: cache reads apart from input.
        let dir = temp("dropin");
        let f = dir.join("usage.jsonl");
        fs::write(&f, format!("{line}\n")).unwrap();
        let r = read(&f);
        assert_eq!((r.turns[0].0.input, r.turns[0].0.cache_read, r.turns[0].0.output), (10, 5, 2));
        let _ = fs::remove_dir_all(dir);
    }

    fn source_at(dir: &Path, name: &str) -> Source {
        Source::from_config(&SourceConfig {
            path: dir.display().to_string(),
            name: Some(name.into()),
            map: BTreeMap::new(),
            counters: Counters::Auto,
            cost_unit: None,
            enabled: true,
        })
    }

    #[test]
    fn the_ledger_counts_each_turn_once_and_routes_it() {
        let dir = temp("ledger");
        let logs = dir.join("logs");
        fs::create_dir_all(logs.join("a")).unwrap();
        fs::write(logs.join("a").join("s1.jsonl"), pi_log()).unwrap();
        // The same session copied into a second file: counted once.
        fs::write(logs.join("copy.jsonl"), pi_log()).unwrap();
        let src = source_at(&logs, "pi");
        let mut l = Ledger::open_at(&dir.join("ledger.db")).unwrap();
        let accounts = vec![
            account(json!({"id":"rig","provider":"local","label":"Rig","match":{"provider":"rig"}})),
            account(json!({"id":"or","provider":"api","label":"OpenRouter","service":"openrouter"})),
        ];
        let router = Router::new(&accounts);
        let st = l.sync_source(&src, &router, &[]).unwrap();
        assert_eq!((st.files, st.read), (2, 2));
        let w = Window::at(Utc::now());
        let rig = l.claimed_usage(Provider::Local, "rig", None, &w).unwrap();
        // n2 (420) and the sub-run's two turns (34, 45), once each.
        assert_eq!(rig.last_30d.turns, 3);
        assert_eq!(rig.last_30d.total_tokens, 420 + 34 + 45);
        assert_eq!(rig.last_30d.estimated_api_value_usd, 0.0, "local turns cost nothing");
        // n3 (65), and the compaction: its short id is scoped to its file, so its copy counts too.
        let or = l.claimed_usage(Provider::Api, "or", None, &w).unwrap();
        assert_eq!((or.last_30d.turns, or.last_30d.total_tokens), (3, 65 + 550 * 2));
        assert!((or.last_30d.estimated_api_value_usd - 0.0123).abs() < 1e-12);
        let basis = or.last_30d.cost.unwrap();
        assert_eq!((basis.logged_turns, basis.unpriced_turns), (1, 2), "no price for a made-up model");

        // Read again with nothing changed: nothing written.
        let again = l.sync_source(&src, &router, &[]).unwrap();
        assert_eq!((again.read, again.written), (0, 0));

        // Appended lines are read from where the last reading stopped.
        let mut f = fs::OpenOptions::new().append(true).open(logs.join("a").join("s1.jsonl")).unwrap();
        f.write_all(
            lines(&[json!({"type":"message","id":"n7","timestamp":iso(1.0),"message":{"role":"assistant","provider":"rig",
                "model":"m-local","responseId":"resp-000000000007","usage":{"input":1,"output":1}}})])
            .as_bytes(),
        )
        .unwrap();
        let st = l.sync_source(&src, &router, &[]).unwrap();
        assert_eq!((st.read, st.written), (1, 1));
        assert_eq!(l.claimed_usage(Provider::Local, "rig", None, &w).unwrap().last_30d.turns, 4);

        // The rules change: stored turns move. With no account for the rig, they are unassigned.
        let fewer = Router::new(&accounts[1..]);
        let st = l.sync_source(&src, &fewer, &[]).unwrap();
        assert_eq!(st.rerouted, 4);
        assert_eq!(l.claimed_usage(Provider::Local, "rig", None, &w).unwrap().last_30d.turns, 0);
        let un = l.claimed_usage(Provider::Api, UNASSIGNED_ID, None, &w).unwrap();
        assert_eq!(un.last_30d.turns, 4);
        assert_eq!(un.last_30d.estimated_api_value_usd, 0.0, "unassigned turns carry no dollars");

        // The history: api dollars with their basis, the rest tokens only, none of it cached.
        let t = l.totals_with(Utc::now(), &HashMap::new()).unwrap();
        let month = t.by_month.last().unwrap();
        let ids: Vec<&str> = month.by_provider.iter().map(|s| s.id.as_str()).collect();
        assert!(ids.contains(&"api") && ids.contains(&"unassigned"), "{ids:?}");
        assert_eq!(month.usage_charges.unwrap().logged_turns, 1);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_turn_a_built_in_reader_counts_is_not_counted_again() {
        let dir = temp("builtin");
        let logs = dir.join("logs");
        let claude_root = dir.join("claude-projects");
        fs::create_dir_all(&logs).unwrap();
        fs::create_dir_all(claude_root.join("p")).unwrap();
        // A Claude Code line, as the built-in reader stores it.
        let line = json!({"type":"assistant","timestamp":iso(2.0),"sessionId":"s","cwd":"/home/u/project",
            "message":{"id":"msg_shared_000000000001","model":"claude-sonnet-test","role":"assistant",
                "usage":{"input_tokens":10,"output_tokens":20,"cache_read_input_tokens":0,"cache_creation_input_tokens":0}}});
        fs::write(claude_root.join("p").join("x.jsonl"), lines(&[line.clone()])).unwrap();
        let mut l = Ledger::open_at(&dir.join("ledger.db")).unwrap();
        l.sync(Provider::Claude, &claude_root).unwrap();
        // A copy of the same log in a raw source folder.
        fs::write(logs.join("copy.jsonl"), lines(&[line.clone()])).unwrap();
        let src = source_at(&logs, "copies");
        let router = Router::default();
        let st = l.sync_source(&src, &router, &[]).unwrap();
        assert_eq!(st.written, 0);
        assert_eq!(st.skips.get(crate::ledger::SKIP_BUILTIN).map(|x| x.0), Some(1));

        // The other order: the source first, the built-in reader later.
        let dir2 = temp("builtin2");
        let logs2 = dir2.join("logs");
        let root2 = dir2.join("claude-projects");
        fs::create_dir_all(&logs2).unwrap();
        fs::create_dir_all(root2.join("p")).unwrap();
        fs::write(logs2.join("copy.jsonl"), lines(&[line.clone()])).unwrap();
        let mut l2 = Ledger::open_at(&dir2.join("ledger.db")).unwrap();
        let st = l2.sync_source(&source_at(&logs2, "copies"), &router, &[]).unwrap();
        assert_eq!(st.written, 1);
        fs::write(root2.join("p").join("x.jsonl"), lines(&[line])).unwrap();
        l2.sync(Provider::Claude, &root2).unwrap();
        assert_eq!(l2.drop_builtin_copies().unwrap(), 1);
        let w = Window::at(Utc::now());
        assert_eq!(l2.claimed_usage(Provider::Api, UNASSIGNED_ID, None, &w).unwrap().last_30d.turns, 0);

        // A source never lists files in a folder a built-in reader covers.
        assert!(list_files(&dir.to_string_lossy(), &[fs::canonicalize(&claude_root).unwrap()])
            .iter()
            .all(|p| !p.starts_with(fs::canonicalize(&claude_root).unwrap())));
        let _ = fs::remove_dir_all(dir);
        let _ = fs::remove_dir_all(dir2);
    }

    #[test]
    fn the_scan_says_where_turns_go_and_suggests_accounts() {
        let dir = temp("scan");
        fs::write(dir.join("s1.jsonl"), pi_log()).unwrap();
        let accounts = vec![account(json!({"id":"or","provider":"api","label":"OpenRouter","service":"openrouter"}))];
        let r = scan(&[dir.display().to_string()], &accounts, &[]);
        assert_eq!(r.turns, 5);
        let or = r.destinations.iter().find(|d| d.provider == "openrouter").unwrap();
        assert_eq!(or.account.as_deref(), Some("or"));
        let rig = r.destinations.iter().find(|d| d.provider == "rig").unwrap();
        assert_eq!((rig.account.as_deref(), rig.zero_cost_turns), (None, 1));
        let suggested = r.suggested_config["accounts"].as_array().unwrap();
        assert_eq!(suggested.len(), 1);
        assert_eq!(suggested[0]["match"]["provider"], "rig");
        assert!(render_scan(&r).contains("message.usage"));
        let _ = fs::remove_dir_all(dir);
    }
}
