//! Connectors: what a provider's usage endpoint or a model server's metrics report about an `api`
//! or `local` account, set beside what drawdown's logs account for over the same period, as the
//! account's `reported` figures. `docs/connectors.md` is the specification: every endpoint and
//! field read, the page it is documented on and the date that was checked.
//!
//! Two kinds of request, both made with the system `curl` (found with
//! `providers::resolve_binary`), whose only arguments are `-q -K -`: everything else, the URL and
//! any key included, goes to it on its standard input.
//!
//! - **A provider's usage endpoint** (OpenRouter, Fireworks, Venice), for an `api` account with
//!   that `service` and an `api_key_env`. The key is read from the environment variable
//!   `api_key_env` names at the moment of the request and nowhere else. It goes into curl's
//!   configuration on its standard input and nowhere else: never into a process argument, a file,
//!   an error or the report (curl itself is started without that variable). At most once every 10
//!   minutes per account; in between, the last answer is used again from `connectors.json`.
//! - **A metrics URL** (`metrics_url`, Prometheus text: vLLM, Flare, llama.cpp), once per reading,
//!   with no credentials. Its token counters are sampled into `connectors.json`, so a restart of
//!   the server (its counters back to zero) is noticed and the total keeps accumulating.
//!
//! Neither ever fails a reading: whatever goes wrong becomes `reported.error`, one sentence.

use crate::config::data_dir;
use crate::ledger::{self, ClaimedSpan, Ledger};
use crate::model::{AccountConfig, AccountSnapshot, BillingCycle, Provider, Reported};
use chrono::{DateTime, Datelike, Duration, NaiveDate, SecondsFormat, TimeZone, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// What the connectors keep between readings, in the data folder: the providers' last answers,
/// the metrics samples, and how far Venice's usage history has been read. Never a key.
pub const STATE_FILE: &str = "connectors.json";
const STATE_VERSION: u32 = 1;
/// A provider is asked at most this often per account.
const REFRESH_MS: i64 = 10 * 60 * 1000;
const PROVIDER_SECONDS: u32 = 10;
const METRICS_SECONDS: u32 = 5;
/// Venice's usage history is read at most this many pages (of 1,000 entries) per refresh.
const VENICE_PAGES: usize = 10;
/// A base URL on this machine that every provider request goes to instead of the provider's own,
/// for trying the connectors against a stand-in. Only `http://127.0.0.1`, `localhost` or `[::1]`.
pub const STAND_IN_VAR: &str = "DRAWDOWN_CONNECTOR_STAND_IN";

/* ------------------------------------------------------------------ config */

/// The fields an `api` or `local` account adds to its entry in `accounts` for the connectors.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ConnectorConfig {
    /// The name of the environment variable that holds the provider's API key (never the key)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key_env: Option<String>,
    /// Fireworks only: the account id (slug) its billing summary is asked for
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fireworks_account_id: Option<String>,
    /// A model server's Prometheus metrics, such as `http://my-server:8000/metrics`
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metrics_url: Option<String>,
    /// The counters to read at `metrics_url`, when they are not vLLM's, Flare's or llama.cpp's
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metrics_counters: Option<MetricsCounters>,
    /// Raise a `low_balance` alert once when the provider's reported balance falls below this
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub low_balance_usd: Option<f64>,
}

/// Counter names for a server drawdown does not know. Each list is summed, every label set of
/// every name.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct MetricsCounters {
    #[serde(default)]
    pub prompt: Vec<String>,
    #[serde(default)]
    pub generated: Vec<String>,
    /// Whether the prompt counters include prompt tokens the server took from its cache (then the
    /// logs' cache reads are counted on the other side too)
    #[serde(default)]
    pub prompt_includes_cache_reads: bool,
}

/// The providers drawdown can ask.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Service {
    OpenRouter,
    Fireworks,
    Venice,
}

impl Service {
    pub fn of(account: &AccountConfig) -> Option<Service> {
        if account.provider != Provider::Api {
            return None;
        }
        match account.rules.service.as_deref()?.trim().to_ascii_lowercase().as_str() {
            "openrouter" => Some(Service::OpenRouter),
            "fireworks" => Some(Service::Fireworks),
            "venice" => Some(Service::Venice),
            _ => None,
        }
    }

    /// The id `reported.source` carries
    pub fn id(self) -> &'static str {
        match self {
            Service::OpenRouter => "openrouter",
            Service::Fireworks => "fireworks",
            Service::Venice => "venice",
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Service::OpenRouter => "OpenRouter",
            Service::Fireworks => "Fireworks",
            Service::Venice => "Venice",
        }
    }

    fn base(self) -> &'static str {
        match self {
            Service::OpenRouter => "https://openrouter.ai",
            Service::Fireworks => "https://api.fireworks.ai",
            Service::Venice => "https://api.venice.ai",
        }
    }
}

fn configured(v: &Option<String>) -> Option<&str> {
    v.as_deref().map(str::trim).filter(|s| !s.is_empty())
}

/// The provider an account asks: an `api` account with a service drawdown knows and an
/// `api_key_env`.
pub fn asks_provider(a: &AccountConfig) -> Option<Service> {
    configured(&a.connector.api_key_env)?;
    Service::of(a)
}

/// The metrics URL an `api` or `local` account reads.
pub fn metrics_url(a: &AccountConfig) -> Option<&str> {
    if !a.provider.is_metered() {
        return None;
    }
    configured(&a.connector.metrics_url)
}

/// An environment variable's name: letters, digits and underscores, not starting with a digit.
fn valid_var_name(v: &str) -> bool {
    !v.is_empty()
        && v.len() <= 128
        && !v.as_bytes()[0].is_ascii_digit()
        && v.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
}

/* ------------------------------------------------------------- what is read */

/// What a provider answered, as kept in `connectors.json` and used for up to 10 minutes.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ProviderReading {
    pub source: String,
    /// When it was asked (milliseconds)
    pub fetched_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub balance_usd: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spend_usd: Option<f64>,
    /// "month" or "lifetime"
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spend_period: Option<String>,
    /// The first instant the spend covers (milliseconds; the start of a UTC day), when known
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spend_since_ms: Option<i64>,
    /// A part that could not be read while the rest could, in one sentence
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
}

/// What a metrics URL gave this reading.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MetricsReading {
    pub fetched_ms: i64,
    pub error: Option<String>,
    /// Prompt plus generated tokens the server counted since `since_ms`
    pub served: Option<u64>,
    pub since_ms: Option<i64>,
    /// Whether the server's prompt count includes tokens it took from its cache
    pub prompt_includes_cache_reads: bool,
}

/// One account's connector figures for one reading.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Fetched {
    pub account_id: String,
    pub provider: Option<ProviderReading>,
    pub metrics: Option<MetricsReading>,
}

/* ------------------------------------------------------------------- state */

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
struct State {
    #[serde(default)]
    version: u32,
    /// The last answer of each account's provider
    #[serde(default)]
    providers: BTreeMap<String, CachedReading>,
    /// Each account's metrics samples
    #[serde(default)]
    metrics: BTreeMap<String, Samples>,
    /// How far each Venice account's usage history for the month has been read
    #[serde(default)]
    venice: BTreeMap<String, VeniceWalk>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
struct CachedReading {
    /// What was asked: service, variable name, account id and base URL, as a fingerprint
    asked: String,
    reading: ProviderReading,
}

/// A model server's counters as last sampled.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
struct Samples {
    /// The URL and the counters read, as a fingerprint: a change starts the count afresh
    key: String,
    /// The start of the count (milliseconds)
    since_ms: i64,
    /// Tokens counted by earlier runs of the server, before it last restarted
    base: u64,
    /// What the current run had already counted when the count started (when its start is unknown)
    offset: u64,
    last_prompt: u64,
    last_generated: u64,
    last_ms: i64,
    #[serde(default)]
    restarts: u32,
}

impl Samples {
    fn served(&self) -> u64 {
        self.base.saturating_add(self.last_prompt.saturating_add(self.last_generated).saturating_sub(self.offset))
    }
}

/// Venice's usage history for one UTC month, read up to `through_ms`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
struct VeniceWalk {
    /// "2026-12"
    month: String,
    /// What API keys were charged so far, in any of Venice's currencies, each unit a dollar
    /// (Venice writes charges as negative amounts; this is their sum with the sign turned)
    spent: f64,
    /// The timestamp of the last entry read (milliseconds)
    through_ms: Option<i64>,
    /// Fingerprints of the entries read at `through_ms`, so a page that starts there again
    /// does not count them twice
    at_through: Vec<String>,
}

fn read_state(path: &Path) -> State {
    fs::read(path)
        .ok()
        .and_then(|b| serde_json::from_slice::<State>(&b).ok())
        .filter(|s| s.version == STATE_VERSION)
        .unwrap_or(State { version: STATE_VERSION, ..State::default() })
}

fn write_state(path: &Path, state: &State) {
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let tmp = path.with_extension(format!("json.{}.tmp", std::process::id()));
    let Ok(bytes) = serde_json::to_vec(state) else {
        return;
    };
    if fs::write(&tmp, bytes).and_then(|_| fs::rename(&tmp, path)).is_err() {
        let _ = fs::remove_file(&tmp);
    }
}

/* ------------------------------------------------------------------- times */

fn iso(ms: i64) -> String {
    Utc.timestamp_millis_opt(ms)
        .single()
        .map(|d| d.to_rfc3339_opts(SecondsFormat::Secs, true))
        .unwrap_or_default()
}

fn iso_millis(ms: i64) -> String {
    Utc.timestamp_millis_opt(ms)
        .single()
        .map(|d| d.to_rfc3339_opts(SecondsFormat::Millis, true))
        .unwrap_or_default()
}

fn utc_date(ms: i64) -> NaiveDate {
    Utc.timestamp_millis_opt(ms).single().map(|d| d.date_naive()).unwrap_or_default()
}

fn day_ms(d: NaiveDate) -> i64 {
    d.and_hms_opt(0, 0, 0).map(|t| t.and_utc().timestamp_millis()).unwrap_or(0)
}

/// The first instant of the UTC month `ms` falls in.
fn month_start_ms(ms: i64) -> i64 {
    let d = utc_date(ms);
    day_ms(d.with_day(1).unwrap_or(d))
}

fn month_key(ms: i64) -> String {
    utc_date(ms).format("%Y-%m").to_string()
}

fn parse_ms(s: &str) -> Option<i64> {
    DateTime::parse_from_rfc3339(s.trim()).ok().map(|d| d.timestamp_millis())
}

/* -------------------------------------------------------------------- curl */

/// The answer to one GET.
#[derive(Debug)]
struct Answer {
    status: u16,
    body: String,
}

/// A GET that went wrong before an answer came.
#[derive(Debug, PartialEq)]
enum Fail {
    /// curl could not be started
    Start,
    /// No answer within the time allowed
    Timeout,
    /// No connection: curl's own words
    Unreachable(String),
    /// Anything else: curl's own words
    Other(String),
}

/// What curl prints on failure, made safe to quote: "curl: (7) Failed to connect..." becomes
/// "Failed to connect...", without control characters, at most 160 characters.
fn curl_words(stderr: &[u8]) -> String {
    let text = String::from_utf8_lossy(stderr);
    let msg = text.trim().trim_start_matches("curl: ");
    let msg = match msg.strip_prefix('(').and_then(|m| m.split_once(") ")) {
        Some((code, rest)) if code.bytes().all(|c| c.is_ascii_digit()) => rest,
        _ => msg,
    };
    let clean: String = msg.chars().filter(|c| !c.is_control()).collect();
    if clean.chars().count() > 160 {
        clean.chars().take(160).collect::<String>() + "…"
    } else {
        clean
    }
}

/// A value for curl's configuration format: in double quotes, with \\ \" \n \r \t escaped.
fn quoted(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn host_of(url: &str) -> &str {
    let rest = url.split_once("://").map_or(url, |(_, r)| r);
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    // Never show a user name or password written into the URL.
    authority.rsplit_once('@').map_or(authority, |(_, h)| h)
}

fn is_loopback_url(url: &str) -> bool {
    let host = host_of(url);
    let name = if host.starts_with('[') {
        host.split(']').next().map(|h| &h[1..]).unwrap_or("")
    } else {
        host.split(':').next().unwrap_or("")
    };
    matches!(name, "127.0.0.1" | "localhost" | "::1")
}

/// One GET.
struct Get<'a> {
    url: &'a str,
    /// The environment variable the key came from, and the key
    bearer: Option<(&'a str, &'a str)>,
    seconds: u32,
    accept: &'a str,
    /// Protocols allowed: "=https", or "=https,http"
    proto: &'a str,
    max_bytes: u64,
}

/// curl's configuration for one GET, given on its standard input.
fn curl_config(g: &Get) -> String {
    let mut lines = vec![
        "silent".to_string(),
        "show-error".to_string(),
        format!("max-time = {}", g.seconds),
        format!("connect-timeout = {}", g.seconds),
        format!("proto = {}", quoted(g.proto)),
        format!("max-filesize = {}", g.max_bytes),
        format!("url = {}", quoted(g.url)),
        format!("user-agent = {}", quoted(&format!("drawdown/{}", env!("CARGO_PKG_VERSION")))),
        format!("header = {}", quoted(&format!("Accept: {}", g.accept))),
        format!("write-out = {}", quoted("\n%{http_code}")),
    ];
    if is_loopback_url(g.url) {
        // A proxy could not reach this machine's own ports anyway.
        lines.push("noproxy = \"*\"".to_string());
    }
    if let Some((_, key)) = g.bearer {
        lines.push(format!("header = {}", quoted(&format!("Authorization: Bearer {key}"))));
    }
    lines.join("\n") + "\n"
}

/// The only arguments curl is ever given: `-q` (first, so no ~/.curlrc is read) and `-K -` (the
/// configuration, URL and headers included, comes on standard input).
pub const CURL_ARGS: [&str; 3] = ["-q", "-K", "-"];

fn curl_get(curl: &Path, g: &Get) -> Result<Answer, Fail> {
    let mut cmd = Command::new(curl);
    cmd.args(CURL_ARGS).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    if let Some((var, _)) = g.bearer {
        // curl needs nothing from the environment variable that holds the key.
        cmd.env_remove(var);
    }
    let Ok(mut child) = cmd.spawn() else {
        return Err(Fail::Start);
    };
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(curl_config(g).as_bytes());
    }
    let Ok(out) = child.wait_with_output() else {
        return Err(Fail::Other("curl stopped unexpectedly".into()));
    };
    match out.status.code() {
        Some(0) => {}
        Some(28) => return Err(Fail::Timeout),
        Some(5 | 6 | 7 | 35 | 51 | 52 | 53 | 54 | 55 | 56 | 58 | 59 | 60 | 77 | 83 | 90 | 91) => {
            return Err(Fail::Unreachable(curl_words(&out.stderr)))
        }
        _ => return Err(Fail::Other(curl_words(&out.stderr))),
    }
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    let (body, code) = text.rsplit_once('\n').unwrap_or(("", text.as_str()));
    Ok(Answer { status: code.trim().parse().unwrap_or(0), body: body.to_string() })
}

/// The sentence for a failed GET to `who` ("OpenRouter", "the server at my-server:8000").
fn fail_sentence(f: &Fail, who: &str, seconds: u32) -> String {
    let mut w = who.to_string();
    if let Some(first) = w.get(0..1) {
        let upper = first.to_uppercase();
        w.replace_range(0..1, &upper);
    }
    match f {
        Fail::Start => format!("drawdown could not start curl to ask {who}."),
        Fail::Timeout => format!("{w} did not answer within {seconds} seconds."),
        Fail::Unreachable(e) => format!("Could not reach {who} ({e})."),
        Fail::Other(e) => format!("curl could not finish the request to {who} ({e})."),
    }
}

/* ---------------------------------------------------------------- providers */

/// Everything a provider request needs from outside: curl, the keys, the clock.
pub struct Context<'a> {
    pub curl: Option<PathBuf>,
    /// An environment variable's value, looked up when a request is about to go
    pub key: &'a dyn Fn(&str) -> Option<String>,
    /// A base URL on this machine to send provider requests to instead (see `STAND_IN_VAR`)
    pub stand_in: Option<String>,
    pub now_ms: i64,
    pub state_path: PathBuf,
    pub provider_seconds: u32,
    pub metrics_seconds: u32,
}

/// The stand-in base URL from `DRAWDOWN_CONNECTOR_STAND_IN`, if it is on this machine.
fn stand_in_from_env() -> Option<String> {
    let v = std::env::var(STAND_IN_VAR).ok()?;
    let v = v.trim().trim_end_matches('/');
    (v.starts_with("http://") && is_loopback_url(v)).then(|| v.to_string())
}

/// The figures a provider gave.
#[derive(Debug, Default, PartialEq)]
struct Figures {
    balance_usd: Option<f64>,
    spend_usd: Option<f64>,
    spend_period: Option<&'static str>,
    spend_since_ms: Option<i64>,
    warning: Option<String>,
}

/// Asks one provider. The bool is whether a request went out (only then is the answer kept for
/// 10 minutes).
fn ask(a: &AccountConfig, s: Service, cx: &Context, walk: &mut VeniceWalk) -> (ProviderReading, bool) {
    let mut r = ProviderReading { source: s.id().to_string(), fetched_ms: cx.now_ms, ..ProviderReading::default() };
    let name = s.name();
    let var = configured(&a.connector.api_key_env).unwrap_or("");
    let early = |r: &mut ProviderReading, why: String| {
        r.error = Some(why);
    };
    if !valid_var_name(var) {
        early(&mut r, format!("api_key_env must be the name of an environment variable (letters, digits and underscores), not a key, so {name} was not asked."));
        return (r, false);
    }
    let Some(key) = (cx.key)(var).map(|k| k.trim().to_string()).filter(|k| !k.is_empty()) else {
        early(&mut r, format!("The environment variable {var} that api_key_env names is not set, so {name} was not asked."));
        return (r, false);
    };
    if key.chars().any(|c| c.is_control()) || key.len() > 4096 {
        early(&mut r, format!("The value of {var} cannot be sent in an HTTP header (it has a line break or another control character), so {name} was not asked."));
        return (r, false);
    }
    let fireworks_id = configured(&a.connector.fireworks_account_id);
    if s == Service::Fireworks {
        match fireworks_id {
            None => {
                early(&mut r, "Fireworks needs your account id in fireworks_account_id to read its billing summary, so it was not asked.".into());
                return (r, false);
            }
            Some(id) if !id.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_') || id.len() > 128 => {
                early(&mut r, "fireworks_account_id must be a Fireworks account id (letters, digits, hyphens and underscores), so Fireworks was not asked.".into());
                return (r, false);
            }
            Some(_) => {}
        }
    }
    let Some(curl) = cx.curl.as_deref() else {
        early(&mut r, format!("drawdown asks {name} with the system curl, and none was found on PATH."));
        return (r, false);
    };
    let base = cx.stand_in.as_deref().unwrap_or(s.base());
    let proto = if cx.stand_in.is_some() { "=http" } else { "=https" };
    let owner = if name.ends_with('s') { format!("{name}'") } else { format!("{name}'s") };
    let get = |path: &str| -> Result<Value, String> {
        let url = format!("{base}{path}");
        let shown = path.split('?').next().unwrap_or(path);
        let g = Get {
            url: &url,
            bearer: Some((var, &key)),
            seconds: cx.provider_seconds,
            accept: "application/json",
            proto,
            max_bytes: 8 << 20,
        };
        let ans = curl_get(curl, &g).map_err(|f| fail_sentence(&f, name, cx.provider_seconds))?;
        match ans.status {
            200 => serde_json::from_str::<Value>(&ans.body)
                .map_err(|_| format!("{owner} answer from {shown} was not JSON.")),
            401 | 403 => Err(format!("{name} refused the key in {var} (HTTP {}) at {shown}.", ans.status)),
            // Said in drawdown's own words: the provider's text is never repeated (see the key rules).
            412 if ans.body.contains("suspended") => Err(format!(
                "{name} says the account is suspended (a spending limit reached or an invoice unpaid, it says), so it gave nothing at {shown}."
            )),
            0 => Err(format!("{name} gave no HTTP status at {shown}.")),
            code => Err(format!("{name} answered HTTP {code} at {shown}.")),
        }
    };
    let figures = match s {
        Service::OpenRouter => openrouter(&get, cx.now_ms),
        Service::Fireworks => fireworks(&get, fireworks_id.unwrap_or(""), cx.now_ms),
        Service::Venice => venice(&get, walk, cx.now_ms),
    };
    match figures {
        Ok(f) => {
            r.balance_usd = f.balance_usd.map(micro);
            r.spend_usd = f.spend_usd.map(micro);
            r.spend_period = f.spend_period.map(str::to_string);
            r.spend_since_ms = f.spend_since_ms;
            r.warning = f.warning;
        }
        Err(e) => r.error = Some(e),
    }
    // However it came about, no sentence carries the key.
    for t in [&mut r.error, &mut r.warning].into_iter().flatten() {
        if t.contains(key.as_str()) {
            *t = format!("The request to {name} failed.");
        }
    }
    (r, true)
}

/// Dollars to the millionth, so sums of many small amounts do not show float noise.
fn micro(v: f64) -> f64 {
    (v * 1e6).round() / 1e6
}

fn cents(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

/// OpenRouter: `GET /api/v1/key` for an ordinary key: its credit usage this UTC month. A
/// management key cannot run models, so its own usage says nothing; for one, `GET
/// /api/v1/credits` gives the account's credits and usage over its lifetime, and the balance.
/// The reference says `/credits` needs a management key, but on 10 December 2026 it answered an
/// ordinary key too, so an ordinary key asks as well and takes the balance when it is given; a
/// refusal there is not an error.
fn openrouter(get: &dyn Fn(&str) -> Result<Value, String>, now_ms: i64) -> Result<Figures, String> {
    let key = get("/api/v1/key")?;
    let d = &key["data"];
    let management = d["is_management_key"].as_bool() == Some(true) || d["is_provisioning_key"].as_bool() == Some(true);
    if management {
        let c = get("/api/v1/credits")?;
        let (Some(total), Some(used)) = (c["data"]["total_credits"].as_f64(), c["data"]["total_usage"].as_f64()) else {
            return Err("OpenRouter's answer from /api/v1/credits has no data.total_credits and data.total_usage.".into());
        };
        return Ok(Figures {
            balance_usd: Some(total - used),
            spend_usd: Some(used),
            spend_period: Some("lifetime"),
            spend_since_ms: None,
            warning: None,
        });
    }
    let Some(month) = d["usage_monthly"].as_f64() else {
        return Err("OpenRouter's answer from /api/v1/key has no data.usage_monthly.".into());
    };
    let balance_usd = get("/api/v1/credits").ok().and_then(|c| {
        Some(c["data"]["total_credits"].as_f64()? - c["data"]["total_usage"].as_f64()?)
    });
    Ok(Figures {
        balance_usd,
        spend_usd: Some(month),
        spend_period: Some("month"),
        spend_since_ms: Some(month_start_ms(now_ms)),
        warning: None,
    })
}

/// A `typeMoney` amount: whole `units` (an int64, which JSON carries as a string) and `nanos`.
fn money(m: &Value) -> Option<f64> {
    let units = match &m["units"] {
        Value::String(s) => s.trim().parse::<i64>().ok()?,
        Value::Number(n) => n.as_i64()?,
        Value::Null => 0,
        _ => return None,
    };
    let nanos = match &m["nanos"] {
        Value::Number(n) => n.as_i64()?,
        Value::Null => 0,
        _ => return None,
    };
    Some(units as f64 + nanos as f64 / 1e9)
}

/// Fireworks: `GET /v1/accounts/{id}/billing/summary` from the first of this UTC month to the
/// start of tomorrow (the end date is excluded): the sum of its line items' `totalCost`.
/// Fireworks documents no balance.
fn fireworks(get: &dyn Fn(&str) -> Result<Value, String>, account_id: &str, now_ms: i64) -> Result<Figures, String> {
    let start = month_start_ms(now_ms);
    let end = utc_date(now_ms) + Duration::days(1);
    let path = format!(
        "/v1/accounts/{account_id}/billing/summary?startTime={}T00:00:00Z&endTime={}T00:00:00Z",
        utc_date(start).format("%Y-%m-%d"),
        end.format("%Y-%m-%d")
    );
    let v = get(&path)?;
    if !v.is_object() {
        return Err("Fireworks' billing summary was not the object its documentation describes.".into());
    }
    let items = match &v["lineItems"] {
        Value::Array(a) => a.as_slice(),
        // An empty list is left out of the JSON altogether.
        Value::Null => &[],
        _ => return Err("Fireworks' billing summary has a lineItems that is not a list.".into()),
    };
    let mut total = 0.0;
    for item in items {
        let cost = &item["totalCost"];
        if cost.is_null() {
            continue;
        }
        let Some(amount) = money(cost) else {
            return Err("Fireworks' billing summary has a totalCost drawdown cannot read.".into());
        };
        let currency = cost["currencyCode"].as_str().unwrap_or("");
        if amount != 0.0 && currency != "USD" {
            let shown: String = currency.chars().filter(|c| c.is_ascii_alphanumeric()).take(8).collect();
            return Err(if shown.is_empty() {
                "Fireworks' billing summary has a cost with no currency, and drawdown reads only US dollars.".into()
            } else {
                format!("Fireworks' billing summary has costs in {shown}, and drawdown reads only US dollars.")
            });
        }
        total += amount;
    }
    Ok(Figures {
        balance_usd: None,
        spend_usd: Some(total),
        spend_period: Some("month"),
        spend_since_ms: Some(start),
        warning: None,
    })
}

/// Venice: `GET /api/v1/api_keys/rate_limits` for the balances (USD plus bundled credits, which
/// are in dollars; DIEM is a daily allowance that resets, and is left out), then this UTC month's
/// charges to API keys from `GET /api/v1/billing/usage-history`, read forward from where the last
/// refresh stopped: every currency, each unit worth a dollar as Venice documents, as drawdown
/// already reads a logged Venice cost (`usd` plus `diem`). If the history cannot be read, the
/// balance still stands and the reason is a warning.
fn venice(get: &dyn Fn(&str) -> Result<Value, String>, walk: &mut VeniceWalk, now_ms: i64) -> Result<Figures, String> {
    let rl = get("/api/v1/api_keys/rate_limits")?;
    let b = &rl["data"]["balances"];
    let Some(usd) = b["USD"].as_f64() else {
        return Err("Venice's answer from /api/v1/api_keys/rate_limits has no data.balances.USD.".into());
    };
    let bundled = b["BUNDLED_CREDITS"].as_f64().unwrap_or(0.0);
    let mut f = Figures { balance_usd: Some(usd + bundled), ..Figures::default() };
    match venice_spend(get, walk, now_ms) {
        Ok(Some(spent)) => {
            f.spend_usd = Some(spent);
            f.spend_period = Some("month");
            f.spend_since_ms = Some(month_start_ms(now_ms));
        }
        Ok(None) => {
            f.warning = Some(format!(
                "Venice's usage history this month is longer than drawdown reads in one refresh ({} entries); spend will show once the rest is read at the next refreshes.",
                VENICE_PAGES * 1000
            ))
        }
        Err(e) => f.warning = Some(format!("{e} Spend is left out; the balance stands.")),
    }
    Ok(f)
}

fn valid_cursor(c: &str) -> bool {
    !c.is_empty() && c.len() <= 512 && c.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// This month's charges to API keys. None while pages remain unread.
fn venice_spend(get: &dyn Fn(&str) -> Result<Value, String>, walk: &mut VeniceWalk, now_ms: i64) -> Result<Option<f64>, String> {
    let month = month_key(now_ms);
    if walk.month != month {
        *walk = VeniceWalk { month, ..VeniceWalk::default() };
    }
    let from = walk.through_ms.unwrap_or_else(|| month_start_ms(now_ms));
    let mut path = format!("/api/v1/billing/usage-history?startTimestamp={}&pageSize=1000", iso_millis(from));
    for _ in 0..VENICE_PAGES {
        let v = get(&path)?;
        let Some(entries) = v["data"].as_array() else {
            return Err("Venice's usage history has no data list.".into());
        };
        for e in entries {
            let Some(ts) = e["timestamp"].as_str().and_then(parse_ms) else {
                return Err("Venice's usage history has an entry with no readable timestamp.".into());
            };
            let fp = format!(
                "{:016x}",
                crate::sources::fnv64(&format!(
                    "{}|{}|{}|{}|{}|{}",
                    e["timestamp"], e["sku"], e["amount"], e["currency"], e["apiKeyId"], e["inferenceDetails"]["requestId"]
                ))
            );
            match walk.through_ms {
                Some(t) if ts < t => continue,
                Some(t) if ts == t => {
                    if walk.at_through.contains(&fp) {
                        continue;
                    }
                }
                _ => {
                    walk.through_ms = Some(ts);
                    walk.at_through.clear();
                }
            }
            walk.at_through.push(fp);
            // Web-app use, and entries that are not usage (a credit purchase, say), have no API key.
            if e["apiKeyId"].is_string() {
                walk.spent -= e["amount"].as_f64().unwrap_or(0.0);
            }
        }
        match &v["nextCursor"] {
            Value::Null => {
                if walk.spent < -0.000_001 {
                    return Err("Venice's usage history shows charges as positive amounts, unlike its documented example, so drawdown cannot tell charges from refunds.".into());
                }
                return Ok(Some(walk.spent.max(0.0)));
            }
            Value::String(c) if valid_cursor(c) => path = format!("/api/v1/billing/usage-history?cursor={c}"),
            _ => return Err("Venice's usage history gave a continuation cursor drawdown cannot use.".into()),
        }
    }
    Ok(None)
}

/* ------------------------------------------------------------------ metrics */

/// Token counters of a model server drawdown knows.
struct Family {
    prompt: &'static [&'static str],
    generated: &'static [&'static str],
    prompt_includes_cache_reads: bool,
}

/// vLLM's prompt counter counts every prompt token, those served from its prefix cache included;
/// Flare's prefill counter leaves out prefix reuse, and llama.cpp's leaves out cached tokens.
/// Each list holds alternatives, the first one present is read.
const FAMILIES: [Family; 3] = [
    Family {
        prompt: &["vllm:prompt_tokens_total", "vllm:prompt_tokens"],
        generated: &["vllm:generation_tokens_total", "vllm:generation_tokens"],
        prompt_includes_cache_reads: true,
    },
    Family {
        prompt: &["flare_prefill_tokens_total"],
        generated: &["flare_generated_tokens_total"],
        prompt_includes_cache_reads: false,
    },
    Family {
        prompt: &["llamacpp:prompt_tokens_total"],
        generated: &["llamacpp:tokens_predicted_total"],
        prompt_includes_cache_reads: false,
    },
];

/// The end of a `{...}` label set at the start of `s`: the index of its closing brace, with
/// braces inside quoted label values skipped.
fn labels_end(s: &str) -> Option<usize> {
    let mut quoted = false;
    let mut escaped = false;
    for (i, c) in s.char_indices().skip(1) {
        if escaped {
            escaped = false;
        } else if quoted && c == '\\' {
            escaped = true;
        } else if c == '"' {
            quoted = !quoted;
        } else if c == '}' && !quoted {
            return Some(i);
        }
    }
    None
}

/// Every sample in Prometheus text: (metric name, value). Comments and lines that do not parse
/// are passed over.
fn prom_samples(text: &str) -> Vec<(&str, f64)> {
    let mut out = Vec::new();
    for line in text.lines() {
        let l = line.trim();
        if l.is_empty() || l.starts_with('#') {
            continue;
        }
        let Some(end) = l.find(|c: char| c == '{' || c.is_whitespace()) else {
            continue;
        };
        let (name, mut rest) = l.split_at(end);
        if rest.starts_with('{') {
            let Some(close) = labels_end(rest) else {
                continue;
            };
            rest = &rest[close + 1..];
        }
        let Some(v) = rest.split_whitespace().next().and_then(|v| v.parse::<f64>().ok()) else {
            continue;
        };
        out.push((name, v));
    }
    out
}

fn sum_of(samples: &[(&str, f64)], name: &str) -> Option<f64> {
    let mut found = false;
    let mut total = 0.0;
    for (n, v) in samples {
        if *n == name && v.is_finite() && *v >= 0.0 {
            found = true;
            total += v;
        }
    }
    found.then_some(total)
}

/// The one sample of a metric, when there is exactly one.
fn single(samples: &[(&str, f64)], name: &str) -> Option<f64> {
    let mut it = samples.iter().filter(|(n, v)| *n == name && v.is_finite());
    let first = it.next()?.1;
    it.next().is_none().then_some(first)
}

/// What one scrape gives: prompt and generated tokens counted, when the server started (if it
/// says), and whether its prompt count includes cache reads.
#[derive(Debug, PartialEq)]
struct Counted {
    prompt: u64,
    generated: u64,
    started_ms: Option<i64>,
    prompt_includes_cache_reads: bool,
    /// The counters read, for the fingerprint
    names: String,
}

fn read_counters(text: &str, custom: Option<&MetricsCounters>, fetched_ms: i64, host: &str) -> Result<Counted, String> {
    let samples = prom_samples(text);
    let first_of = |names: &[&'static str]| names.iter().find_map(|n| sum_of(&samples, n).map(|v| (*n, v)));
    let (prompt, generated, includes, names) = match custom.filter(|c| !c.prompt.is_empty() && !c.generated.is_empty()) {
        Some(c) => {
            let total = |names: &[String]| -> Result<f64, String> {
                let mut t = 0.0;
                for n in names {
                    t += sum_of(&samples, n).ok_or_else(|| {
                        let shown: String = n.chars().filter(|c| !c.is_control()).take(80).collect();
                        format!("The metrics at {host} have no counter named {shown}.")
                    })?;
                }
                Ok(t)
            };
            (total(&c.prompt)?, total(&c.generated)?, c.prompt_includes_cache_reads, format!("{:?}|{:?}", c.prompt, c.generated))
        }
        None => {
            let Some((f, (pn, p), (gn, g))) = FAMILIES
                .iter()
                .find_map(|f| Some((f, first_of(f.prompt)?, first_of(f.generated)?)))
            else {
                return Err(format!(
                    "The metrics at {host} have none of the token counters drawdown knows (vLLM's, Flare's or llama.cpp's); name yours in metrics_counters."
                ));
            };
            (p, g, f.prompt_includes_cache_reads, format!("{pn}|{gn}"))
        }
    };
    // When the server started: a process start time if it gives one, else Flare's uptime.
    let started_ms = single(&samples, "process_start_time_seconds")
        .filter(|s| *s > 0.0)
        .map(|s| (s * 1000.0).round() as i64)
        .or_else(|| single(&samples, "flare_uptime_seconds").filter(|u| *u >= 0.0).map(|u| fetched_ms - (u * 1000.0).round() as i64))
        .filter(|t| *t <= fetched_ms);
    Ok(Counted {
        prompt: prompt.round() as u64,
        generated: generated.round() as u64,
        started_ms,
        prompt_includes_cache_reads: includes,
        names,
    })
}

/// The samples after one more scrape. A counter that went down, or a server that says it started
/// after the last sample, has restarted: what it had counted until then is kept in `base`, and the
/// count goes on from zero. Tokens served between the last sample and the restart are not seen.
fn advance(prev: Option<Samples>, key: &str, c: &Counted, now_ms: i64) -> Samples {
    match prev.filter(|s| s.key == key && now_ms >= s.last_ms) {
        Some(mut s) => {
            let restarted = c.prompt < s.last_prompt
                || c.generated < s.last_generated
                || c.started_ms.is_some_and(|t| t > s.last_ms);
            if restarted {
                s.base = s.served();
                s.offset = 0;
                s.restarts += 1;
            }
            s.last_prompt = c.prompt;
            s.last_generated = c.generated;
            s.last_ms = now_ms;
            s
        }
        // The first sample: from the server's start when it says (counters start at zero then),
        // else from now, counting only what is added from here on.
        None => Samples {
            key: key.to_string(),
            since_ms: c.started_ms.unwrap_or(now_ms),
            base: 0,
            offset: if c.started_ms.is_some() { 0 } else { c.prompt.saturating_add(c.generated) },
            last_prompt: c.prompt,
            last_generated: c.generated,
            last_ms: now_ms,
            restarts: 0,
        },
    }
}

fn read_metrics(a: &AccountConfig, url: &str, cx: &Context, state: &mut State) -> MetricsReading {
    let mut r = MetricsReading { fetched_ms: cx.now_ms, ..MetricsReading::default() };
    let host = host_of(url).chars().filter(|c| !c.is_control()).take(120).collect::<String>();
    let who = format!("the server at {host}");
    if !(url.starts_with("http://") || url.starts_with("https://")) || host.is_empty() {
        r.error = Some("metrics_url must be an http or https address, such as http://my-server:8000/metrics.".into());
        return r;
    }
    let Some(curl) = cx.curl.as_deref() else {
        r.error = Some("drawdown reads metrics_url with the system curl, and none was found on PATH.".into());
        return r;
    };
    let g = Get {
        url,
        bearer: None,
        seconds: cx.metrics_seconds,
        accept: "text/plain",
        proto: "=https,http",
        max_bytes: 16 << 20,
    };
    let ans = match curl_get(curl, &g) {
        Ok(a) => a,
        Err(f) => {
            r.error = Some(fail_sentence(&f, &who, cx.metrics_seconds));
            return r;
        }
    };
    if ans.status != 200 {
        r.error = Some(format!("The server at {host} answered HTTP {} instead of its metrics.", ans.status));
        return r;
    }
    let c = match read_counters(&ans.body, a.connector.metrics_counters.as_ref(), cx.now_ms, &host) {
        Ok(c) => c,
        Err(e) => {
            r.error = Some(e);
            return r;
        }
    };
    let key = format!("{:016x}", crate::sources::fnv64(&format!("{url}|{}", c.names)));
    let s = advance(state.metrics.remove(&a.id), &key, &c, cx.now_ms);
    r.served = Some(s.served());
    r.since_ms = Some(s.since_ms);
    r.prompt_includes_cache_reads = c.prompt_includes_cache_reads;
    state.metrics.insert(a.id.clone(), s);
    r
}

/* -------------------------------------------------------------- a reading */

/// Every enabled account's connector figures for one reading: the provider's (asked, or its
/// answer from the last 10 minutes) and the metrics URL's (read now). Blocking.
pub fn fetch(accounts: &[AccountConfig], cx: &Context) -> Vec<Fetched> {
    let wanted: Vec<&AccountConfig> = accounts
        .iter()
        .filter(|a| a.enabled && (asks_provider(a).is_some() || metrics_url(a).is_some()))
        .collect();
    if wanted.is_empty() {
        return Vec::new();
    }
    let mut state = read_state(&cx.state_path);
    let before = state.clone();
    let mut out = Vec::new();
    for a in wanted {
        let mut f = Fetched { account_id: a.id.clone(), ..Fetched::default() };
        if let Some(s) = asks_provider(a) {
            let asked = format!(
                "{:016x}",
                crate::sources::fnv64(&format!(
                    "{}|{}|{}|{}",
                    s.id(),
                    configured(&a.connector.api_key_env).unwrap_or(""),
                    configured(&a.connector.fireworks_account_id).unwrap_or(""),
                    cx.stand_in.as_deref().unwrap_or("")
                ))
            );
            let fresh = state.providers.get(&a.id).filter(|c| {
                c.asked == asked
                    && cx.now_ms >= c.reading.fetched_ms
                    // A reading asked for by hand asks again after half a minute.
                    && cx.now_ms - c.reading.fetched_ms < if crate::providers::fresh_wanted() { 30_000 } else { REFRESH_MS }
                    && month_key(c.reading.fetched_ms) == month_key(cx.now_ms)
            });
            f.provider = Some(match fresh {
                Some(c) => c.reading.clone(),
                None => {
                    let mut walk = state.venice.remove(&a.id).unwrap_or_default();
                    let (reading, went) = ask(a, s, cx, &mut walk);
                    if s == Service::Venice && went {
                        state.venice.insert(a.id.clone(), walk);
                    }
                    if went {
                        state.providers.insert(a.id.clone(), CachedReading { asked, reading: reading.clone() });
                    } else {
                        state.providers.remove(&a.id);
                    }
                    reading
                }
            });
        }
        if let Some(url) = metrics_url(a) {
            f.metrics = Some(read_metrics(a, url, cx, &mut state));
        }
        out.push(f);
    }
    // Forget accounts that no longer have a connector.
    state.providers.retain(|id, _| accounts.iter().any(|a| &a.id == id && asks_provider(a).is_some()));
    state.venice.retain(|id, _| accounts.iter().any(|a| &a.id == id && asks_provider(a) == Some(Service::Venice)));
    state.metrics.retain(|id, _| accounts.iter().any(|a| &a.id == id && metrics_url(a).is_some()));
    if state != before {
        write_state(&cx.state_path, &state);
    }
    out
}

/// `fetch` for a reading: curl from PATH, keys from the environment, now.
pub fn fetch_for_reading(accounts: &[AccountConfig]) -> Vec<Fetched> {
    if !accounts.iter().any(|a| a.enabled && (asks_provider(a).is_some() || metrics_url(a).is_some())) {
        return Vec::new();
    }
    let key = |var: &str| std::env::var(var).ok();
    let cx = Context {
        curl: crate::providers::resolve_binary("curl", None),
        key: &key,
        stand_in: stand_in_from_env(),
        now_ms: Utc::now().timestamp_millis(),
        state_path: data_dir().join(STATE_FILE),
        provider_seconds: PROVIDER_SECONDS,
        metrics_seconds: METRICS_SECONDS,
    };
    fetch(accounts, &cx)
}

/// The logs' side over a span of time: dollars and tokens the account's turns add up to.
pub type Logs<'a> = dyn Fn(&AccountConfig, i64, i64) -> Option<ClaimedSpan> + 'a;

/// The reported figures of one account, from what was fetched and the logs over the same spans.
fn reported_of(a: &AccountConfig, f: &Fetched, logs: &Logs, warnings: &mut Vec<String>) -> Option<Reported> {
    let mut rep = match &f.provider {
        Some(p) => {
            let mut rep = Reported { source: p.source.clone(), fetched_at: iso(p.fetched_ms), ..Reported::default() };
            if let Some(e) = &p.error {
                rep.error = Some(e.clone());
            } else {
                rep.balance_usd = p.balance_usd;
                rep.spend_usd = p.spend_usd;
                rep.spend_period = p.spend_period.clone();
                rep.spend_since = p.spend_since_ms.map(|ms| utc_date(ms).format("%Y-%m-%d").to_string());
                if let Some(spend) = p.spend_usd {
                    // The same span as the provider's figure: from its first day to when it was asked.
                    let from = p.spend_since_ms.map_or(i64::MIN, |ms| ms.saturating_mul(1000));
                    if let Some(l) = logs(a, from, p.fetched_ms.saturating_add(1).saturating_mul(1000)) {
                        rep.logs_usd = Some(cents(l.usd));
                        rep.unattributed_usd = Some(cents((spend - l.usd).max(0.0)));
                        if l.unpriced_turns > 0 {
                            warnings.push(format!(
                                "{} of this account's turns in that period have no price, so logs_usd leaves them out.",
                                l.unpriced_turns
                            ));
                        }
                    }
                }
            }
            if let Some(w) = &p.warning {
                warnings.push(w.clone());
            }
            rep
        }
        None => Reported { source: "metrics".into(), ..Reported::default() },
    };
    if let Some(m) = &f.metrics {
        if f.provider.is_none() {
            rep.fetched_at = iso(m.fetched_ms);
            rep.error = m.error.clone();
        } else if let Some(e) = &m.error {
            warnings.push(e.clone());
        }
        if rep.error.is_none() {
            if let (Some(served), Some(since)) = (m.served, m.since_ms) {
                rep.served_tokens = Some(served);
                rep.served_since = Some(iso(since));
                if let Some(l) = logs(a, since.saturating_mul(1000), m.fetched_ms.saturating_add(1).saturating_mul(1000)) {
                    let counted = logged_tokens(&l, m.prompt_includes_cache_reads);
                    rep.logs_tokens = Some(counted);
                    rep.unattributed_tokens = Some(served.saturating_sub(counted));
                }
            }
        }
    }
    Some(rep)
}

/// The logs' tokens counted the way the server counts: prompt tokens it computed (input and cache
/// writes; cache reads too when its prompt count includes them) and generated (output) tokens.
pub fn logged_tokens(l: &ClaimedSpan, prompt_includes_cache_reads: bool) -> u64 {
    let mut t = l.input.saturating_add(l.cache_write).saturating_add(l.output);
    if prompt_includes_cache_reads {
        t = t.saturating_add(l.cache_read);
    }
    t
}

/// Sets each account's `reported` from what `fetch` brought back, with the logs' figures over the
/// same spans read from the ledger (absent when it is off or cannot be read).
pub fn attach(snapshots: &mut [AccountSnapshot], fetched: &[Fetched]) {
    for snap in snapshots.iter_mut() {
        let a = &snap.account;
        if configured(&a.connector.api_key_env).is_some() && asks_provider(a).is_none() && a.provider == Provider::Api {
            snap.warnings.push(
                "api_key_env is set, but drawdown can ask only OpenRouter, Fireworks and Venice for spend, and this account's service is none of them.".into(),
            );
        }
        // A key pasted where its variable's name belongs stays out of the report.
        if configured(&a.connector.api_key_env).is_some_and(|v| !valid_var_name(v)) {
            snap.account.connector.api_key_env = None;
        }
    }
    if fetched.is_empty() {
        return;
    }
    let ledger = if ledger::enabled() { Ledger::open().ok() } else { None };
    let logs = |a: &AccountConfig, from: i64, to: i64| -> Option<ClaimedSpan> {
        let price = if a.provider == Provider::Api { a.rules.configured_price() } else { None };
        ledger.as_ref()?.claimed_span(a.provider, &a.id, price, from, to).ok()
    };
    attach_with(snapshots, fetched, &logs);
}

fn attach_with(snapshots: &mut [AccountSnapshot], fetched: &[Fetched], logs: &Logs) {
    for f in fetched {
        let Some(snap) = snapshots.iter_mut().find(|s| s.account.id == f.account_id) else {
            continue;
        };
        let mut warnings = Vec::new();
        snap.reported = reported_of(&snap.account, f, logs, &mut warnings);
        snap.warnings.extend(warnings);
    }
}

/// This month's usage charges by the providers' own figures: the sum of `spend_usd` over the
/// `api` accounts billed for usage that ask their provider, when every one of them reported a
/// figure for the calendar month (UTC) that holds `now`. None when there are none, or any one did
/// not. An instant, not a date, so the local date the rest of the report uses cannot slip in.
pub fn month_charges(snapshots: &[AccountSnapshot], now: DateTime<Utc>) -> Option<f64> {
    let first = utc_date(now.timestamp_millis()).with_day(1)?.format("%Y-%m-%d").to_string();
    let mut total = 0.0;
    let mut any = false;
    for s in snapshots {
        if s.account.billing_cycle == BillingCycle::Free || asks_provider(&s.account).is_none() {
            continue;
        }
        any = true;
        let r = s.reported.as_ref()?;
        if r.spend_period.as_deref() != Some("month") || r.spend_since.as_deref() != Some(first.as_str()) {
            return None;
        }
        total += r.spend_usd?;
    }
    any.then(|| cents(total))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use std::net::TcpListener;
    use std::sync::Mutex;

    const FAKE_KEY: &str = "sk-dd-FAKE-0123456789-leakcheck-ZXQW";

    fn temp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("drawdown-connectors-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn ms(s: &str) -> i64 {
        parse_ms(s).unwrap()
    }

    fn account(v: Value) -> AccountConfig {
        serde_json::from_value(v).unwrap()
    }

    fn no_logs(_: &AccountConfig, _: i64, _: i64) -> Option<ClaimedSpan> {
        None
    }

    fn unset(_: &str) -> Option<String> {
        None
    }

    fn with_key(_: &str) -> Option<String> {
        Some(FAKE_KEY.to_string())
    }

    fn context<'a>(
        key: &'a dyn Fn(&str) -> Option<String>,
        curl: Option<PathBuf>,
        stand_in: Option<String>,
        state_dir: &Path,
        now_ms: i64,
        seconds: u32,
    ) -> Context<'a> {
        Context {
            curl,
            key,
            stand_in,
            now_ms,
            state_path: state_dir.join(STATE_FILE),
            provider_seconds: seconds,
            metrics_seconds: seconds,
        }
    }

    /* ------------------------------------------------------------- config */

    #[test]
    fn connector_fields_load_beside_the_routing_rules_and_leave_routing_alone() {
        let a = account(serde_json::json!({
            "id": "api-or", "provider": "api", "label": "OpenRouter", "service": "openrouter",
            "api_key_env": "OPENROUTER_API_KEY", "low_balance_usd": 5.0,
            "metrics_url": "http://my-server:8000/metrics",
            "metrics_counters": {"prompt": ["a_total"], "generated": ["b_total"]}
        }));
        assert_eq!(asks_provider(&a), Some(Service::OpenRouter));
        assert_eq!(metrics_url(&a), Some("http://my-server:8000/metrics"));
        assert_eq!(a.connector.low_balance_usd, Some(5.0));
        // The routing fingerprint serializes only the rules: connector fields are not in them.
        let rules = serde_json::to_value(&a.rules).unwrap();
        assert_eq!(rules, serde_json::json!({"service": "openrouter"}));
        // And they are written back.
        let back = serde_json::to_value(&a).unwrap();
        assert_eq!(back["api_key_env"], "OPENROUTER_API_KEY");
        assert_eq!(back["metrics_counters"]["prompt"][0], "a_total");
        // No variable named, or a service drawdown cannot ask: no connector.
        let plain = account(serde_json::json!({"id": "x", "provider": "api", "label": "x", "service": "openrouter"}));
        assert_eq!(asks_provider(&plain), None);
        let other = account(serde_json::json!({"id": "y", "provider": "api", "label": "y", "service": "anthropic", "api_key_env": "K"}));
        assert_eq!(asks_provider(&other), None);
        // Subscriptions never read a metrics URL.
        let sub = account(serde_json::json!({"id": "c", "provider": "claude", "label": "c", "metrics_url": "http://my-server:8000/metrics"}));
        assert_eq!(metrics_url(&sub), None);
    }

    #[test]
    fn variable_names_are_checked_so_a_pasted_key_is_never_looked_up_or_shown() {
        assert!(valid_var_name("OPENROUTER_API_KEY"));
        assert!(valid_var_name("_k2"));
        assert!(!valid_var_name("2KEY"));
        assert!(!valid_var_name(FAKE_KEY));
        assert!(!valid_var_name(""));
    }

    /* --------------------------------------------------------- the parsers */

    fn answers(map: Vec<(&'static str, Result<Value, String>)>) -> impl Fn(&str) -> Result<Value, String> {
        let seen = Mutex::new(Vec::<String>::new());
        move |path: &str| {
            seen.lock().unwrap().push(path.to_string());
            map.iter()
                .find(|(p, _)| path.starts_with(p))
                .map(|(_, v)| v.clone())
                .unwrap_or_else(|| Err(format!("no answer for {path}")))
        }
    }

    /// The fields of OpenRouter's documented `GET /api/v1/key` response that drawdown reads, with
    /// the example's values (docs: openrouter.ai/docs/api/api-reference/api-keys/get-current-key).
    fn openrouter_key(management: bool) -> Value {
        serde_json::json!({"data": {
            "label": "sk-or-v1-au7...890", "limit": 100, "limit_remaining": 74.5, "limit_reset": "monthly",
            "include_byok_in_limit": false, "usage": 25.5, "usage_daily": 25.5, "usage_weekly": 25.5,
            "usage_monthly": 25.5, "byok_usage": 17.38, "byok_usage_daily": 17.38, "byok_usage_weekly": 17.38,
            "byok_usage_monthly": 17.38, "is_free_tier": false, "is_management_key": management,
            "is_provisioning_key": management, "expires_at": "2027-12-31T23:59:59Z"
        }})
    }

    #[test]
    fn openrouter_an_ordinary_key_gives_its_spend_this_month_and_no_balance() {
        let now = ms("2026-12-10T18:00:00Z");
        let get = answers(vec![("/api/v1/key", Ok(openrouter_key(false)))]);
        let f = openrouter(&get, now).unwrap();
        assert_eq!(f.spend_usd, Some(25.5));
        assert_eq!(f.spend_period, Some("month"));
        assert_eq!(f.spend_since_ms, Some(ms("2026-12-01T00:00:00Z")));
        // `limit_remaining` is the key's own spending limit, not credit with OpenRouter.
        assert_eq!(f.balance_usd, None);
    }

    #[test]
    fn openrouter_an_ordinary_key_takes_the_balance_when_credits_answers_it() {
        let now = ms("2026-12-10T18:00:00Z");
        let get = answers(vec![
            ("/api/v1/key", Ok(openrouter_key(false))),
            ("/api/v1/credits", Ok(serde_json::json!({"data": {"total_credits": 10, "total_usage": 2.5}}))),
        ]);
        let f = openrouter(&get, now).unwrap();
        assert_eq!((f.balance_usd, f.spend_usd, f.spend_period), (Some(7.5), Some(25.5), Some("month")));
        // A refusal at /credits leaves the month's spend standing, with no balance and no error.
        let refused = answers(vec![
            ("/api/v1/key", Ok(openrouter_key(false))),
            ("/api/v1/credits", Err("OpenRouter refused the key in K (HTTP 403) at /api/v1/credits.".into())),
        ]);
        let f = openrouter(&refused, now).unwrap();
        assert_eq!((f.balance_usd, f.spend_usd), (None, Some(25.5)));
    }

    #[test]
    fn openrouter_a_management_key_gives_the_balance_and_lifetime_spend() {
        let now = ms("2026-12-10T18:00:00Z");
        let get = answers(vec![
            ("/api/v1/key", Ok(openrouter_key(true))),
            ("/api/v1/credits", Ok(serde_json::json!({"data": {"total_credits": 100.5, "total_usage": 25.75}}))),
        ]);
        let f = openrouter(&get, now).unwrap();
        assert_eq!((f.balance_usd, f.spend_usd, f.spend_period, f.spend_since_ms), (Some(74.75), Some(25.75), Some("lifetime"), None));
        let broken = answers(vec![("/api/v1/key", Ok(serde_json::json!({"data": {}})))]);
        assert_eq!(openrouter(&broken, now).unwrap_err(), "OpenRouter's answer from /api/v1/key has no data.usage_monthly.");
    }

    #[test]
    fn fireworks_sums_the_billing_summary_from_the_first_of_the_month_to_tomorrow() {
        let now = ms("2026-12-31T23:30:00Z");
        let seen = Mutex::new(String::new());
        let get = |path: &str| -> Result<Value, String> {
            *seen.lock().unwrap() = path.to_string();
            Ok(serde_json::json!({"lineItems": [
                {"category": "Text Completion", "totalCost": {"currencyCode": "USD", "units": "12", "nanos": 340000000}},
                {"category": "Audio Transcription", "totalCost": {"currencyCode": "USD", "units": "0", "nanos": 660000000}},
                {"category": "Text Completion", "totalCost": {"currencyCode": "USD", "units": "3"}}
            ]}))
        };
        let f = fireworks(&get, "my-account", now).unwrap();
        assert_eq!(
            seen.lock().unwrap().as_str(),
            "/v1/accounts/my-account/billing/summary?startTime=2026-12-01T00:00:00Z&endTime=2027-01-01T00:00:00Z"
        );
        assert_eq!(f.spend_usd.map(micro), Some(16.0));
        assert_eq!((f.spend_period, f.spend_since_ms, f.balance_usd), (Some("month"), Some(ms("2026-12-01T00:00:00Z")), None));
        // No line items: nothing spent. Another currency: refused, not converted.
        let empty = |_: &str| -> Result<Value, String> { Ok(serde_json::json!({})) };
        assert_eq!(fireworks(&empty, "a", now).unwrap().spend_usd, Some(0.0));
        let euros = |_: &str| -> Result<Value, String> {
            Ok(serde_json::json!({"lineItems": [{"totalCost": {"currencyCode": "EUR", "units": "1"}}]}))
        };
        assert_eq!(fireworks(&euros, "a", now).unwrap_err(), "Fireworks' billing summary has costs in EUR, and drawdown reads only US dollars.");
        // Negative amounts keep their sign: units and nanos share it.
        assert_eq!(money(&serde_json::json!({"units": "-1", "nanos": -750000000})), Some(-1.75));
    }

    fn venice_balances() -> Value {
        serde_json::json!({"data": {"accessPermitted": true, "apiTier": {"id": "paid", "isCharged": true},
            "balances": {"USD": 50.23, "DIEM": 100.023, "BUNDLED_CREDITS": 25}, "rateLimits": []}})
    }

    fn venice_entry(ts: &str, amount: f64, currency: &str, key: Option<&str>, request: &str) -> Value {
        serde_json::json!({"amount": amount, "apiKeyId": key, "currency": currency,
            "inferenceDetails": {"completionTokens": 227, "inferenceExecutionTime": 2964, "promptTokens": 339, "requestId": request},
            "notes": "API Inference", "pricePerUnitUsd": 2.8, "sku": "zai-org-glm-5-1-llm-output-mtoken",
            "timestamp": ts, "units": 0.000227})
    }

    #[test]
    fn venice_gives_dollar_balances_and_this_months_charges_read_forward_page_by_page() {
        let k = Some("e28e82dc-9df2-4b47-b726-d0a222ef2ab5");
        let now = ms("2026-12-10T18:00:00Z");
        let page1 = serde_json::json!({"data": [
            venice_entry("2026-12-01T00:00:01.000Z", -0.5, "USD", k, "r1"),
            venice_entry("2026-12-02T10:00:00.000Z", -0.1, "DIEM", k, "r2"),
            venice_entry("2026-12-02T11:00:00.000Z", 20.0, "USD", None, "")
        ], "nextCursor": "AZq3fK9tXhIVDm2j4vN8cQwYt1sB6uEoLxRgPzKaJdHfM5nC7yW0K3w"});
        let page2 = serde_json::json!({"data": [
            venice_entry("2026-12-03T09:00:00.250Z", -0.06356, "BUNDLED_CREDITS", k, "r3")
        ], "nextCursor": null});
        let seen = Mutex::new(Vec::<String>::new());
        let get = |path: &str| -> Result<Value, String> {
            seen.lock().unwrap().push(path.to_string());
            if path.starts_with("/api/v1/api_keys/rate_limits") {
                Ok(venice_balances())
            } else if path.contains("cursor=") {
                Ok(page2.clone())
            } else {
                Ok(page1.clone())
            }
        };
        let mut walk = VeniceWalk::default();
        let f = venice(&get, &mut walk, now).unwrap();
        // USD and bundled credits; DIEM resets daily and is not dollars.
        assert_eq!(f.balance_usd.map(micro), Some(75.23));
        // Charges to API keys, DIEM included at a dollar a unit; a purchase (no key) is not one.
        assert_eq!(f.spend_usd.map(micro), Some(0.66356));
        assert_eq!((f.spend_period, f.spend_since_ms), (Some("month"), Some(ms("2026-12-01T00:00:00Z"))));
        assert_eq!(
            seen.lock().unwrap()[1],
            "/api/v1/billing/usage-history?startTimestamp=2026-12-01T00:00:00.000Z&pageSize=1000"
        );
        assert!(seen.lock().unwrap()[2].ends_with("?cursor=AZq3fK9tXhIVDm2j4vN8cQwYt1sB6uEoLxRgPzKaJdHfM5nC7yW0K3w"));
        // The next refresh starts at the last entry read and does not count it twice.
        seen.lock().unwrap().clear();
        let f = venice(&get, &mut walk, now + REFRESH_MS).unwrap();
        assert_eq!(f.spend_usd.map(micro), Some(0.66356));
        assert_eq!(
            seen.lock().unwrap()[1],
            "/api/v1/billing/usage-history?startTimestamp=2026-12-03T09:00:00.250Z&pageSize=1000"
        );
        // A new month starts from nothing.
        let mut walk2 = walk.clone();
        let _ = venice(&get, &mut walk2, ms("2027-01-02T00:00:00Z"));
        assert_eq!(walk2.month, "2027-01");
    }

    #[test]
    fn venice_keeps_the_balance_when_the_usage_history_refuses_the_key() {
        let get = |path: &str| -> Result<Value, String> {
            if path.starts_with("/api/v1/api_keys/rate_limits") {
                Ok(venice_balances())
            } else {
                Err("Venice refused the key in VENICE_API_KEY (HTTP 401) at /api/v1/billing/usage-history.".into())
            }
        };
        let f = venice(&get, &mut VeniceWalk::default(), ms("2026-12-10T18:00:00Z")).unwrap();
        assert_eq!((f.balance_usd.map(micro), f.spend_usd), (Some(75.23), None));
        assert_eq!(
            f.warning.as_deref(),
            Some("Venice refused the key in VENICE_API_KEY (HTTP 401) at /api/v1/billing/usage-history. Spend is left out; the balance stands.")
        );
    }

    /* ------------------------------------------------------------ metrics */

    const VLLM: &str = r#"# HELP vllm:prompt_tokens_total Number of prefill tokens processed.
# TYPE vllm:prompt_tokens_total counter
vllm:prompt_tokens_total{engine="0",model_name="m-a"} 1200.0
vllm:prompt_tokens_total{engine="1",model_name="m-b"} 800.0
vllm:prompt_tokens_created{engine="0",model_name="m-a"} 1.7650e+09
# HELP vllm:generation_tokens_total Number of generation tokens processed.
# TYPE vllm:generation_tokens_total counter
vllm:generation_tokens_total{engine="0",model_name="m-a"} 300.0
vllm:generation_tokens_total{engine="1",model_name="m-b"} 2.0e2
process_start_time_seconds 1.7653e+09
"#;

    const FLARE: &str = "# HELP flare_prefill_tokens_total Prompt tokens consumed by successful completed prefill work, excluding padding and prefix reuse.\n\
# TYPE flare_prefill_tokens_total counter\n\
flare_prefill_tokens_total 5000\n\
# TYPE flare_generated_tokens_total counter\n\
flare_generated_tokens_total 1500\n\
flare_cache_reused_tokens_total 90000\n\
# TYPE flare_uptime_seconds gauge\n\
flare_uptime_seconds 3600\n";

    const LLAMA: &str = "# HELP llamacpp:prompt_tokens_total Number of prompt tokens processed, excluding cached tokens\n\
llamacpp:prompt_tokens_total 700\n\
llamacpp:prompt_tokens_cached_total 4000\n\
llamacpp:tokens_predicted_total 90\n";

    #[test]
    fn the_token_counters_of_vllm_flare_and_llama_cpp_are_summed_over_their_label_sets() {
        let now = ms("2026-12-10T18:00:00Z");
        let v = read_counters(VLLM, None, now, "h").unwrap();
        assert_eq!((v.prompt, v.generated, v.prompt_includes_cache_reads), (2000, 500, true));
        assert_eq!(v.started_ms, Some(1_765_300_000_000));
        let f = read_counters(FLARE, None, now, "h").unwrap();
        assert_eq!((f.prompt, f.generated, f.prompt_includes_cache_reads), (5000, 1500, false));
        assert_eq!(f.started_ms, Some(now - 3_600_000));
        let l = read_counters(LLAMA, None, now, "h").unwrap();
        assert_eq!((l.prompt, l.generated, l.prompt_includes_cache_reads, l.started_ms), (700, 90, false, None));
        // A label value with a brace and an escaped quote in it.
        let tricky = "my_prompt{path=\"/a}b\",q=\"x\\\"}\"} 7\nmy_gen 3 1765300000000\n";
        let custom = MetricsCounters { prompt: vec!["my_prompt".into()], generated: vec!["my_gen".into()], prompt_includes_cache_reads: true };
        let c = read_counters(tricky, Some(&custom), now, "h").unwrap();
        assert_eq!((c.prompt, c.generated, c.prompt_includes_cache_reads), (7, 3, true));
        assert_eq!(
            read_counters("up 1\n", None, now, "my-server:8000").unwrap_err(),
            "The metrics at my-server:8000 have none of the token counters drawdown knows (vLLM's, Flare's or llama.cpp's); name yours in metrics_counters."
        );
        let missing = MetricsCounters { prompt: vec!["nope_total".into()], generated: vec!["my_gen".into()], prompt_includes_cache_reads: false };
        assert_eq!(read_counters(tricky, Some(&missing), now, "h").unwrap_err(), "The metrics at h have no counter named nope_total.");
    }

    fn counted(prompt: u64, generated: u64, started_ms: Option<i64>) -> Counted {
        Counted { prompt, generated, started_ms, prompt_includes_cache_reads: false, names: String::new() }
    }

    #[test]
    fn samples_keep_accumulating_across_a_restart_of_the_server() {
        let t0 = ms("2026-12-10T12:00:00Z");
        // Start unknown: counted from the first sample on, what was there already left out.
        let s = advance(None, "k", &counted(1000, 200, None), t0);
        assert_eq!((s.served(), s.since_ms), (0, t0));
        let s = advance(Some(s), "k", &counted(1500, 300, None), t0 + 60_000);
        assert_eq!(s.served(), 600);
        // The counters went down: a restart. The 600 stay, and the new run counts from zero.
        let s = advance(Some(s), "k", &counted(100, 50, None), t0 + 120_000);
        assert_eq!((s.served(), s.restarts, s.since_ms), (750, 1, t0));
        let s = advance(Some(s), "k", &counted(400, 60, None), t0 + 180_000);
        assert_eq!(s.served(), 1060);
        // Start known: everything since the start counts.
        let start = t0 - 3_600_000;
        let s = advance(None, "k", &counted(1000, 200, Some(start)), t0);
        assert_eq!((s.served(), s.since_ms), (1200, start));
        // A start after the last sample is a restart even when the counters have grown past it.
        let s = advance(Some(s), "k", &counted(5000, 900, Some(t0 + 30_000)), t0 + 60_000);
        assert_eq!((s.served(), s.restarts), (1200 + 5900, 1));
        // Another URL or other counters start afresh.
        let s = advance(Some(s), "other", &counted(10, 10, None), t0 + 90_000);
        assert_eq!((s.served(), s.since_ms), (0, t0 + 90_000));
    }

    #[test]
    fn the_logs_are_counted_the_way_the_server_counts() {
        let l = ClaimedSpan { turns: 3, input: 100, output: 50, cache_read: 1000, cache_write: 20, usd: 0.0, unpriced_turns: 0 };
        assert_eq!(logged_tokens(&l, false), 170);
        assert_eq!(logged_tokens(&l, true), 1170);
    }

    /* ------------------------------------------------- the report's figures */

    fn reading(spend: Option<f64>, period: &str, since: Option<&str>) -> ProviderReading {
        ProviderReading {
            source: "openrouter".into(),
            fetched_ms: ms("2026-12-10T18:00:00Z"),
            balance_usd: Some(41.27),
            spend_usd: spend,
            spend_period: Some(period.into()),
            spend_since_ms: since.map(ms),
            ..ProviderReading::default()
        }
    }

    #[test]
    fn reported_sets_the_logs_beside_the_provider_over_the_same_span() {
        let a = account(serde_json::json!({"id": "api-or", "provider": "api", "label": "OR", "service": "openrouter", "api_key_env": "K"}));
        let asked = Mutex::new(Vec::new());
        let logs = |_: &AccountConfig, from: i64, to: i64| {
            asked.lock().unwrap().push((from, to));
            Some(ClaimedSpan { usd: 55.1, unpriced_turns: 2, ..ClaimedSpan::default() })
        };
        let f = Fetched { account_id: a.id.clone(), provider: Some(reading(Some(58.73), "month", Some("2026-12-01T00:00:00Z"))), metrics: None };
        let mut w = Vec::new();
        let r = reported_of(&a, &f, &logs, &mut w).unwrap();
        assert_eq!(
            serde_json::to_value(&r).unwrap(),
            serde_json::json!({"source": "openrouter", "fetched_at": "2026-12-10T18:00:00Z", "balance_usd": 41.27,
                "spend_usd": 58.73, "spend_period": "month", "spend_since": "2026-12-01", "logs_usd": 55.1, "unattributed_usd": 3.63})
        );
        assert_eq!(asked.lock().unwrap()[0], (ms("2026-12-01T00:00:00Z") * 1000, (ms("2026-12-10T18:00:00Z") + 1) * 1000));
        assert_eq!(w, vec!["2 of this account's turns in that period have no price, so logs_usd leaves them out.".to_string()]);
        // More in the logs than the provider says: nothing unattributed, never negative.
        let f = Fetched { provider: Some(reading(Some(50.0), "month", Some("2026-12-01T00:00:00Z"))), ..f };
        assert_eq!(reported_of(&a, &f, &logs, &mut Vec::new()).unwrap().unattributed_usd, Some(0.0));
        // An error leaves every other field out.
        let mut bad = reading(None, "month", None);
        bad.error = Some("OpenRouter did not answer within 10 seconds.".into());
        let f = Fetched { provider: Some(bad), ..f };
        assert_eq!(
            serde_json::to_value(reported_of(&a, &f, &logs, &mut Vec::new()).unwrap()).unwrap(),
            serde_json::json!({"source": "openrouter", "fetched_at": "2026-12-10T18:00:00Z", "error": "OpenRouter did not answer within 10 seconds."})
        );
        // No ledger: the provider's figures alone.
        let f = Fetched { provider: Some(reading(Some(58.73), "lifetime", None)), ..f };
        let r = reported_of(&a, &f, &no_logs, &mut Vec::new()).unwrap();
        assert_eq!((r.spend_since, r.logs_usd, r.unattributed_usd), (None, None, None));
    }

    #[test]
    fn reported_for_a_metrics_url_counts_the_logs_from_the_same_moment() {
        let a = account(serde_json::json!({"id": "local-hub", "provider": "local", "label": "hub", "metrics_url": "http://my-server:8000/metrics"}));
        let since = ms("2026-12-07T09:00:00Z");
        let at = ms("2026-12-10T18:00:00Z");
        let logs = |_: &AccountConfig, from: i64, to: i64| {
            assert_eq!((from, to), (since * 1000, (at + 1) * 1000));
            Some(ClaimedSpan { turns: 9, input: 600_000, output: 400_000, cache_read: 5_000_000, cache_write: 100_000, ..ClaimedSpan::default() })
        };
        let m = MetricsReading { fetched_ms: at, error: None, served: Some(1_250_000), since_ms: Some(since), prompt_includes_cache_reads: false };
        let f = Fetched { account_id: a.id.clone(), provider: None, metrics: Some(m) };
        let r = reported_of(&a, &f, &logs, &mut Vec::new()).unwrap();
        assert_eq!(
            serde_json::to_value(&r).unwrap(),
            serde_json::json!({"source": "metrics", "fetched_at": "2026-12-10T18:00:00Z", "served_tokens": 1250000,
                "served_since": "2026-12-07T09:00:00Z", "logs_tokens": 1100000, "unattributed_tokens": 150000})
        );
    }

    fn snap_with(a: AccountConfig, reported: Option<Reported>) -> AccountSnapshot {
        let mut s = crate::route::tests::account(&a.id, a.provider, Vec::new());
        s.account = a;
        s.reported = reported;
        s
    }

    #[test]
    fn the_months_reported_usage_charges_need_every_connected_account_to_report_this_month() {
        let today = Utc.with_ymd_and_hms(2026, 12, 10, 12, 0, 0).unwrap();
        let or = account(serde_json::json!({"id": "or", "provider": "api", "label": "OR", "service": "openrouter", "api_key_env": "K", "billing_cycle": "pay_as_you_go"}));
        let fw = account(serde_json::json!({"id": "fw", "provider": "api", "label": "FW", "service": "fireworks", "api_key_env": "K2", "billing_cycle": "pay_as_you_go"}));
        let plain = account(serde_json::json!({"id": "an", "provider": "api", "label": "AN", "service": "anthropic", "billing_cycle": "pay_as_you_go"}));
        let month = |spend: f64| Some(Reported { source: "x".into(), spend_usd: Some(spend), spend_period: Some("month".into()), spend_since: Some("2026-12-01".into()), ..Reported::default() });
        let snaps = vec![snap_with(or.clone(), month(58.73)), snap_with(fw.clone(), month(10.004)), snap_with(plain.clone(), None)];
        assert_eq!(month_charges(&snaps, today), Some(68.73));
        // One connected account with only a lifetime figure, or an error: absent.
        let lifetime = Some(Reported { spend_period: Some("lifetime".into()), ..month(5.0).unwrap() });
        let snaps2 = vec![snap_with(or.clone(), month(58.73)), snap_with(fw.clone(), lifetime)];
        assert_eq!(month_charges(&snaps2, today), None);
        // Last month's figure is not this month's.
        let old = Some(Reported { spend_since: Some("2026-11-01".into()), ..month(5.0).unwrap() });
        assert_eq!(month_charges(&[snap_with(or.clone(), old)], today), None);
        // No connected account: absent.
        assert_eq!(month_charges(&[snap_with(plain, None)], today), None);
        // The providers' month is UTC: at 01:00 UTC on 1 December (still 30 November west of
        // Greenwich) December's figure is this month's, and November's is not.
        let dec1 = Utc.with_ymd_and_hms(2026, 12, 1, 1, 0, 0).unwrap();
        assert_eq!(month_charges(&[snap_with(or.clone(), month(58.73))], dec1), Some(58.73));
        let nov = Some(Reported { spend_since: Some("2026-11-01".into()), ..month(5.0).unwrap() });
        assert_eq!(month_charges(&[snap_with(or, nov)], dec1), None);
    }

    /* ------------------------------------------- end to end, on this machine */

    /// A stand-in provider on 127.0.0.1 that answers each request with the next canned answer
    /// (status, body, seconds to wait first) and hands back the requests it got.
    fn stand_in(port: u16, answers: Vec<(u16, String, u64)>) -> Option<(std::thread::JoinHandle<Vec<String>>, String)> {
        let listener = TcpListener::bind(("127.0.0.1", port)).ok()?;
        let handle = std::thread::spawn(move || {
            let mut seen = Vec::new();
            for (status, body, wait) in answers {
                let Ok((mut s, _)) = listener.accept() else {
                    break;
                };
                s.set_read_timeout(Some(std::time::Duration::from_secs(5))).ok();
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                loop {
                    let n = s.read(&mut chunk).unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                    if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                }
                seen.push(String::from_utf8_lossy(&buf).into_owned());
                std::thread::sleep(std::time::Duration::from_secs(wait));
                let reply = format!(
                    "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = s.write_all(reply.as_bytes());
            }
            seen
        });
        Some((handle, format!("http://127.0.0.1:{port}")))
    }

    fn files_under(dir: &Path) -> Vec<PathBuf> {
        let mut out = Vec::new();
        for e in fs::read_dir(dir).into_iter().flatten().flatten() {
            let p = e.path();
            if p.is_dir() {
                out.extend(files_under(&p));
            } else {
                out.push(p);
            }
        }
        out
    }

    /// A curl that records its arguments and then runs the real one with the same arguments and
    /// standard input: the arguments curl gets are then on record, and they never hold the key.
    #[cfg(unix)]
    fn recording_curl(dir: &Path, real: &Path) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let script = dir.join("curl");
        let log = dir.join("curl-args.log");
        fs::write(
            &script,
            format!("#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nexec '{}' \"$@\"\n", log.display(), real.display()),
        )
        .unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        script
    }

    #[test]
    #[cfg(unix)]
    fn a_planted_key_goes_only_into_the_request_header_and_appears_nowhere_else() {
        let Some(real) = crate::providers::resolve_binary("curl", None) else {
            eprintln!("no curl here; the end-to-end test is not run");
            return;
        };
        let dir = temp("leak");
        let curl = recording_curl(&dir, &real);
        let data = dir.join("data");
        let now = ms("2026-12-10T18:00:00Z");
        let a = account(serde_json::json!({"id": "api-or", "provider": "api", "label": "OR", "service": "openrouter",
            "api_key_env": "DD_TEST_OPENROUTER_KEY", "billing_cycle": "pay_as_you_go", "low_balance_usd": 50.0}));
        // The answers: the key (management), the credits; then a refusal whose body echoes the key.
        let Some((server, base)) = stand_in(
            7771,
            vec![
                (200, openrouter_key(true).to_string(), 0),
                (200, "{\"data\":{\"total_credits\":100,\"total_usage\":58.73}}".into(), 0),
                (401, format!("{{\"error\":{{\"code\":401,\"message\":\"Invalid key {FAKE_KEY}\"}}}}"), 0),
            ],
        ) else {
            eprintln!("port 7771 is busy; the end-to-end test is not run");
            return;
        };
        let key = |var: &str| (var == "DD_TEST_OPENROUTER_KEY").then(|| FAKE_KEY.to_string());
        let at = |t: i64| fetch(std::slice::from_ref(&a), &context(&key, Some(curl.clone()), Some(base.clone()), &data, t, 5));
        let first = at(now);
        let p = first[0].provider.clone().unwrap();
        assert_eq!((p.error.as_deref(), p.balance_usd, p.spend_usd), (None, Some(41.27), Some(58.73)));
        // Within 10 minutes the answer is used again without a request.
        let again = at(now + 9 * 60_000);
        assert_eq!(again[0].provider, first[0].provider);
        // After 10 minutes it is asked again: refused, and the body that echoed the key is not repeated.
        let later = at(now + REFRESH_MS);
        let err = later[0].provider.clone().unwrap().error.unwrap();
        assert_eq!(err, "OpenRouter refused the key in DD_TEST_OPENROUTER_KEY (HTTP 401) at /api/v1/key.");
        let seen = server.join().unwrap();
        assert_eq!(seen.len(), 3);
        // The key went in the header of each request, and only there.
        for req in &seen {
            assert!(req.contains(&format!("Authorization: Bearer {FAKE_KEY}\r\n")), "{req}");
            assert!(!req.split("\r\n").next().unwrap().contains(FAKE_KEY));
        }
        assert!(seen[0].starts_with("GET /api/v1/key HTTP/1.1\r\n"));
        assert!(seen[1].starts_with("GET /api/v1/credits HTTP/1.1\r\n"));
        // The report built from these.
        let mut snaps = vec![snap_with(a.clone(), None)];
        attach_with(&mut snaps, &first, &no_logs);
        let mut late = vec![snap_with(a.clone(), None)];
        attach_with(&mut late, &later, &no_logs);
        let report = serde_json::to_string(&(&snaps, &late)).unwrap();
        assert!(report.contains("\"balance_usd\":41.27"));
        // Nowhere: the arguments curl was given, any file written, any error, the report.
        let args = fs::read_to_string(dir.join("curl-args.log")).unwrap();
        assert_eq!(args.lines().collect::<Vec<_>>(), vec!["-q -K -"; 3]);
        assert!(!args.contains(FAKE_KEY));
        let files = files_under(&dir);
        assert!(files.iter().any(|f| f.ends_with(STATE_FILE)));
        for f in files {
            let bytes = fs::read(&f).unwrap();
            assert!(!String::from_utf8_lossy(&bytes).contains(FAKE_KEY), "{} holds the key", f.display());
        }
        assert!(!err.contains(FAKE_KEY));
        assert!(!report.contains(FAKE_KEY));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn failures_become_one_sentence_and_never_a_request_without_what_it_needs() {
        let dir = temp("fail");
        let now = ms("2026-12-10T18:00:00Z");
        let cx = |key: &'static dyn Fn(&str) -> Option<String>, curl: Option<PathBuf>| {
            context(key, curl, Some("http://127.0.0.1:9".into()), &dir, now, 2)
        };
        let or = account(serde_json::json!({"id": "or", "provider": "api", "label": "OR", "service": "openrouter", "api_key_env": "DD_UNSET_VAR"}));
        let one = |a: &AccountConfig, c: &Context| fetch(std::slice::from_ref(a), c)[0].provider.clone().unwrap();
        let p = one(&or, &cx(&unset, Some(PathBuf::from("/bin/false"))));
        assert_eq!(p.error.as_deref(), Some("The environment variable DD_UNSET_VAR that api_key_env names is not set, so OpenRouter was not asked."));
        let pasted = account(serde_json::json!({"id": "or", "provider": "api", "label": "OR", "service": "openrouter", "api_key_env": FAKE_KEY}));
        let p = one(&pasted, &cx(&with_key, None));
        assert_eq!(
            p.error.as_deref(),
            Some("api_key_env must be the name of an environment variable (letters, digits and underscores), not a key, so OpenRouter was not asked.")
        );
        let p = one(&or, &cx(&with_key, None));
        assert_eq!(p.error.as_deref(), Some("drawdown asks OpenRouter with the system curl, and none was found on PATH."));
        let fw = account(serde_json::json!({"id": "fw", "provider": "api", "label": "FW", "service": "fireworks", "api_key_env": "K"}));
        let p = one(&fw, &cx(&with_key, None));
        assert_eq!(p.error.as_deref(), Some("Fireworks needs your account id in fireworks_account_id to read its billing summary, so it was not asked."));
        // Nothing was asked, so nothing is kept: the next reading looks again.
        assert!(!dir.join(STATE_FILE).exists() || !fs::read_to_string(dir.join(STATE_FILE)).unwrap().contains("\"providers\":{\"or\""));
        // A key pasted into api_key_env stays out of the report.
        let mut snaps = vec![snap_with(pasted, None)];
        attach(&mut snaps, &[]);
        assert_eq!(snaps[0].account.connector.api_key_env, None);
        assert!(!serde_json::to_string(&snaps).unwrap().contains(FAKE_KEY));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_provider_that_does_not_answer_in_time_is_a_timeout_sentence() {
        let Some(curl) = crate::providers::resolve_binary("curl", None) else {
            return;
        };
        let Some((server, base)) = stand_in(7773, vec![(200, "{}".into(), 4)]) else {
            return;
        };
        let dir = temp("timeout");
        let cx = context(&with_key, Some(curl), Some(base), &dir, ms("2026-12-10T18:00:00Z"), 2);
        let a = account(serde_json::json!({"id": "v", "provider": "api", "label": "V", "service": "venice", "api_key_env": "K"}));
        let p = fetch(std::slice::from_ref(&a), &cx)[0].provider.clone().unwrap();
        assert_eq!(p.error.as_deref(), Some("Venice did not answer within 2 seconds."));
        let _ = server.join();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_metrics_url_is_read_every_reading_and_its_samples_kept() {
        let Some(curl) = crate::providers::resolve_binary("curl", None) else {
            return;
        };
        let restarted = FLARE.replace("5000", "40").replace("1500", "10").replace("3600", "5");
        let Some((server, base)) = stand_in(
            7772,
            vec![(200, FLARE.into(), 0), (200, FLARE.replace("5000", "6000"), 0), (200, restarted, 0), (503, "busy".into(), 0)],
        ) else {
            return;
        };
        let dir = temp("metrics");
        let a = account(serde_json::json!({"id": "local-hub", "provider": "local", "label": "hub", "metrics_url": format!("{base}/metrics")}));
        let t0 = ms("2026-12-10T18:00:00Z");
        let m = |at: i64| fetch(std::slice::from_ref(&a), &context(&unset, Some(curl.clone()), None, &dir, at, 5))[0].metrics.clone().unwrap();
        let r1 = m(t0);
        assert_eq!((r1.served, r1.since_ms, r1.prompt_includes_cache_reads), (Some(6500), Some(t0 - 3_600_000), false));
        assert_eq!(m(t0 + 60_000).served, Some(7500));
        // Restarted 5 seconds before this sample: 7,500 kept, 50 more.
        let r3 = m(t0 + 120_000);
        assert_eq!((r3.served, r3.since_ms), (Some(7550), Some(t0 - 3_600_000)));
        let r4 = m(t0 + 180_000);
        assert_eq!(r4.error.as_deref(), Some(format!("The server at {} answered HTTP 503 instead of its metrics.", &base[7..]).as_str()));
        let seen = server.join().unwrap();
        assert!(seen.iter().all(|r| r.starts_with("GET /metrics HTTP/1.1\r\n") && !r.contains("Authorization")));
        let _ = fs::remove_dir_all(&dir);
    }
}
