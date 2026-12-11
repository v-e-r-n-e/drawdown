use crate::config::{
    expand_tilde, load_history_thinned, save_config, slugify, DrawdownConfig,
};
use crate::model::{AccountConfig, BillingCycle, Provider, DrawdownReport};
use crate::providers::{claude, codex, collect_all, collect_and_record, resolve_binary};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::RwLock;

const UI_HTML: &str = include_str!("ui.html");

// Typefaces for the dashboard (IBM Plex Mono, IBM Plex Sans and Saira Semi Condensed, all SIL OFL
// 1.1 — see src/fonts/OFL.txt). Embedded so the dashboard stays a single offline binary and never
// calls out to a font CDN.
const FONTS: &[(&str, &[u8])] = &[
    ("plex-mono-400.woff2", include_bytes!("fonts/plex-mono-400.woff2")),
    ("plex-mono-500.woff2", include_bytes!("fonts/plex-mono-500.woff2")),
    ("plex-mono-600.woff2", include_bytes!("fonts/plex-mono-600.woff2")),
    ("plex-sans-400.woff2", include_bytes!("fonts/plex-sans-400.woff2")),
    ("plex-sans-500.woff2", include_bytes!("fonts/plex-sans-500.woff2")),
    ("saira-sc-600.woff2", include_bytes!("fonts/saira-sc-600.woff2")),
    ("saira-sc-700.woff2", include_bytes!("fonts/saira-sc-700.woff2")),
];

#[derive(Debug, Clone, Serialize)]
struct LoginJob {
    account_id: String,
    label: String,
    provider: Provider,
    status: String, // "running" | "succeeded" | "failed"
    message: String,
    /// The sign-in page the CLI printed, while the job runs. The page offers it as a link, for
    /// when the CLI could not open a browser itself. Kept in memory only.
    #[serde(skip_serializing_if = "Option::is_none")]
    url: Option<String>,
    /// Which sign-in this is: one that has been replaced never writes over its successor.
    #[serde(skip)]
    seq: u64,
    /// Stops the sign-in (and, with it, the CLI it started) when another replaces it.
    #[serde(skip)]
    task: Option<tokio::task::AbortHandle>,
}

impl LoginJob {
    fn ended(acc: &AccountConfig, seq: u64, status: &str, message: String) -> LoginJob {
        LoginJob {
            account_id: acc.id.clone(),
            label: acc.label.clone(),
            provider: acc.provider,
            status: status.to_string(),
            message,
            url: None,
            seq,
            task: None,
        }
    }
}

/// How long a browser sign-in may take before the CLI waiting for it is stopped.
const SIGN_IN_SECONDS: u64 = 180;

#[derive(Debug, Deserialize)]
struct ConnectRequest {
    provider: Provider,
    #[serde(default)]
    label: Option<String>,
    #[serde(default)]
    email: Option<String>,
    #[serde(default)]
    monthly_cost_usd: Option<f64>,
    #[serde(default)]
    payment_method: Option<String>,
}

/// The alert settings are edited by hand in the config file while the server runs. Take the
/// file's, so the page shows them as they are and saving an account does not write old ones back.
fn keep_file_alerts(cfg: &mut DrawdownConfig, path: &std::path::Path) {
    if let Ok((on_disk, _, true)) = crate::config::load_config(Some(path)) {
        cfg.alerts = on_disk.alerts;
    }
}

struct ServerState {
    /// True when the server listens on this machine only (the default).
    loopback_only: bool,
    config_path: PathBuf,
    config: RwLock<DrawdownConfig>,
    latest_report: RwLock<DrawdownReport>,
    initial_loading: RwLock<bool>,
    login_jobs: RwLock<HashMap<String, LoginJob>>,
    /// How a reading is taken when a request needs one.
    reader: Reader,
    /// Why the config file could not be read, when it could not: the app then answers with the
    /// default config and refuses to save over the file. Always `None` for `serve`, which does
    /// not start without a config it can read.
    config_error: Option<String>,
}

/// How the routes that need a fresh reading (`/api/refresh`, `/api/report?refresh=1`, and the
/// reading after an account is added, edited, removed or signed in) take one.
enum Reader {
    /// `drawdown serve`: in this process, through `collect_and_record` (or `collect_all` where it
    /// used that before).
    InProcess,
    /// The app: the one reader the menu bar item already runs (a short-lived child process, so
    /// the app stays small) is asked for a reading, and puts what it reads into this state
    /// through `Embedded::set_report` before it answers.
    #[cfg(any(target_os = "macos", test))]
    Shared(Arc<dyn TakeReading>),
}

/// The reader an embedded server asks for a fresh reading.
#[cfg(any(target_os = "macos", test))]
pub trait TakeReading: Send + Sync {
    /// Takes a fresh reading of every account in the config file and blocks until it has been
    /// handed to `Embedded::set_report`. False if it failed; the last reading then stands.
    fn take_reading(&self) -> bool;
}

impl ServerState {
    /// One reading of `accounts`, kept as the latest report and returned. `record` is false only
    /// where `serve` took an unrecorded reading before; the app's reader always records.
    async fn take_reading(&self, accounts: Vec<AccountConfig>, record: bool) -> DrawdownReport {
        let report = match &self.reader {
            Reader::InProcess if record => collect_and_record(&accounts, &self.config_path).await,
            Reader::InProcess => collect_all(&accounts, &self.config_path).await,
            #[cfg(any(target_os = "macos", test))]
            Reader::Shared(reader) => {
                let reader = Arc::clone(reader);
                let _ = tokio::task::spawn_blocking(move || reader.take_reading()).await;
                return self.latest_report.read().await.clone();
            }
        };
        *self.latest_report.write().await = report.clone();
        report
    }
}

/// One answer, the same whether it goes back over a socket (`serve`) or to the app's web view.
pub struct Reply {
    pub status: u16,
    pub content_type: &'static str,
    pub body: std::borrow::Cow<'static, [u8]>,
}

impl Reply {
    fn new(status: u16, content_type: &'static str, body: impl Into<std::borrow::Cow<'static, [u8]>>) -> Reply {
        Reply { status, content_type, body: body.into() }
    }

    fn json(status: u16, body: impl Into<std::borrow::Cow<'static, [u8]>>) -> Reply {
        Reply::new(status, "application/json", body)
    }

    fn not_found() -> Reply {
        Reply::json(404, &br#"{"error":"Not found"}"#[..])
    }

    /// The `Cache-Control` value: the fonts never change within a build, the rest always may.
    pub fn cache_control(&self) -> &'static str {
        if self.content_type == "font/woff2" {
            "public, max-age=86400"
        } else {
            "no-store"
        }
    }
}

pub async fn run_server(
    host: &str,
    port: u16,
    poll_interval_secs: u64,
    config_path: PathBuf,
    initial_config: DrawdownConfig,
    open_in_browser: bool,
) -> Result<()> {
    // 1. Bind immediately so the browser never gets "refused to connect"
    let addr = format!("{host}:{port}");
    let listener = TcpListener::bind(&addr).await?;
    let url = format!("http://{addr}");
    eprintln!("drawdown dashboard listening on {url}");
    eprintln!("Collecting live provider quotas & token logs in background...");
    eprintln!("Press Ctrl+C to stop.");

    // Seed with fast empty report so HTTP requests succeed instantaneously while first scan runs
    let placeholder = placeholder_report(&config_path);

    let state = Arc::new(ServerState {
        loopback_only: is_loopback_host(host),
        config_path,
        config: RwLock::new(initial_config),
        latest_report: RwLock::new(placeholder),
        initial_loading: RwLock::new(true),
        login_jobs: RwLock::new(HashMap::new()),
        reader: Reader::InProcess,
        config_error: None,
    });

    // 2. Kick off immediate initial collection + periodic polling in background
    {
        let bg_state = Arc::clone(&state);
        tokio::spawn(async move {
            let accounts = bg_state.config.read().await.accounts.clone();
            let report = collect_and_record(&accounts, &bg_state.config_path).await;
            *bg_state.latest_report.write().await = report;
            *bg_state.initial_loading.write().await = false;

            if poll_interval_secs > 0 {
                let mut ticker = tokio::time::interval(Duration::from_secs(poll_interval_secs));
                ticker.tick().await;
                loop {
                    ticker.tick().await;
                    let accounts = bg_state.config.read().await.accounts.clone();
                    let report = collect_and_record(&accounts, &bg_state.config_path).await;
                    *bg_state.latest_report.write().await = report;
                }
            }
        });
    }

    // 3. Only open browser AFTER TcpListener is bound and listening
    if open_in_browser {
        let _ = open_browser_url(&url);
    }

    loop {
        let (stream, _) = listener.accept().await?;
        let st = Arc::clone(&state);
        tokio::spawn(async move {
            let _ = handle_connection(stream, st).await;
        });
    }
}

/// An empty report, answered until the first reading lands.
fn placeholder_report(config_path: &std::path::Path) -> DrawdownReport {
    DrawdownReport {
        generated_at: chrono::Utc::now().to_rfc3339(),
        config_path: config_path.display().to_string(),
        totals: crate::providers::compute_totals_on_date(&mut [], crate::calendar::local_date(chrono::Utc::now())),
        accounts: Vec::new(),
        claude_shared_profile: None,
        waste: None,
        routing: None,
        alerts: Vec::new(),
        breakdown: Default::default(),
        records: None,
        sources: Vec::new(),
    }
}

fn open_browser_url(url: &str) -> Result<()> {
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("open").arg(url).spawn()?;
    }
    #[cfg(target_os = "linux")]
    {
        let _ = std::process::Command::new("xdg-open").arg(url).spawn()?;
    }
    #[cfg(target_os = "windows")]
    {
        let _ = std::process::Command::new("cmd")
            .args(["/C", "start", url])
            .spawn()?;
    }
    Ok(())
}

fn is_loopback_host(host: &str) -> bool {
    let h = host.trim().trim_start_matches('[').trim_end_matches(']');
    h.eq_ignore_ascii_case("localhost") || h == "::1" || h.starts_with("127.")
}

/// The host part of a `Host` header or an origin's authority, without the port.
fn host_only(authority: &str) -> &str {
    let a = authority.trim();
    if let Some(rest) = a.strip_prefix('[') {
        return rest.split(']').next().unwrap_or(rest);
    }
    a.rsplit_once(':').map_or(a, |(h, port)| if port.chars().all(|c| c.is_ascii_digit()) { h } else { a })
}

/// Whether a request may be served. The dashboard has endpoints that add and remove accounts and
/// start sign-ins, and any web page can make a browser send requests to a local port, so only
/// the dashboard's own page is let through:
/// - on a loopback-only server the `Host` must be a loopback name, which stops a foreign domain
///   that has been re-pointed at 127.0.0.1 (DNS rebinding);
/// - a request with an `Origin` must come from the page this server served;
/// - anything that changes state must carry one, as every browser request of that kind does.
fn request_allowed(method: &str, host: Option<&str>, origin: Option<&str>, loopback_only: bool) -> bool {
    let Some(host) = host else {
        return false;
    };
    if loopback_only && !is_loopback_host(host_only(host)) {
        return false;
    }
    let same_origin = |o: &str| {
        o.strip_prefix("http://")
            .or_else(|| o.strip_prefix("https://"))
            .is_some_and(|authority| authority.eq_ignore_ascii_case(host.trim()))
    };
    match origin {
        Some(o) => same_origin(o),
        None => matches!(method, "GET" | "HEAD"),
    }
}

async fn handle_connection(mut stream: TcpStream, state: Arc<ServerState>) -> Result<()> {
    let mut buf = Vec::with_capacity(8192);
    let mut tmp = [0u8; 4096];
    let mut header_end: Option<usize> = None;
    let mut content_length: usize = 0;

    // Read headers + optional body (capped at 1 MiB)
    loop {
        let n = stream.read(&mut tmp).await?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);
        if header_end.is_none() {
            if let Some(pos) = find_double_crlf(&buf) {
                header_end = Some(pos + 4);
                let header_str = String::from_utf8_lossy(&buf[..pos]);
                for line in header_str.lines().skip(1) {
                    if let Some((k, v)) = line.split_once(':') {
                        if k.trim().eq_ignore_ascii_case("content-length") {
                            content_length = v.trim().parse().unwrap_or(0);
                        }
                    }
                }
            }
        }
        if let Some(end) = header_end {
            if buf.len() >= end + content_length {
                break;
            }
        }
        if buf.len() > 1_048_576 {
            write_response(&mut stream, &Reply::json(413, br#"{"error":"Payload too large"}"#.as_slice())).await?;
            return Ok(());
        }
    }

    let Some(end) = header_end else {
        return Ok(());
    };
    let header_text = String::from_utf8_lossy(&buf[..end - 4]);
    let request_line = header_text.lines().next().unwrap_or("");
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("GET");
    let raw_target = parts.next().unwrap_or("/");
    let (path, query) = raw_target.split_once('?').unwrap_or((raw_target, ""));
    let header = |name: &str| {
        header_text.lines().skip(1).find_map(|line| {
            let (k, v) = line.split_once(':')?;
            k.trim().eq_ignore_ascii_case(name).then(|| v.trim().to_string())
        })
    };
    if !request_allowed(
        method,
        header("host").as_deref(),
        header("origin").as_deref(),
        state.loopback_only,
    ) {
        let refused = br#"{"error":"This request did not come from the drawdown dashboard."}"#;
        write_response(&mut stream, &Reply::json(403, refused.as_slice())).await?;
        return Ok(());
    }
    let body = &buf[end..buf.len().min(end + content_length)];
    let reply = respond(&state, method, path, query, body).await?;
    write_response(&mut stream, &reply).await
}

/// Refuses a change to the config file when it could not be read at start (the app only), so a
/// broken file is never replaced by the defaults.
fn config_unwritable(state: &ServerState) -> Option<Reply> {
    let err = state.config_error.as_ref()?;
    let msg = serde_json::json!({ "error": format!("{err} Fix the file, then quit and reopen drawdown.") });
    Some(Reply::json(500, msg.to_string().into_bytes()))
}

/// Every route, the same for `serve`'s socket and the app's web views: the request's method,
/// path, query string (without the `?`) and body in, the answer out. An `Err` is a report that
/// could not be serialised; `serve` then closes the connection without an answer.
async fn respond(state: &Arc<ServerState>, method: &str, path: &str, query: &str, body: &[u8]) -> Result<Reply> {
    let reply = match (method, path) {
        ("GET", "/") | ("GET", "/index.html") => Reply::new(200, "text/html; charset=utf-8", UI_HTML.as_bytes()),
        ("GET", p) if p.starts_with("/fonts/") => {
            let name = p.trim_start_matches("/fonts/");
            match FONTS.iter().find(|(n, _)| *n == name) {
                Some((_, bytes)) => Reply::new(200, "font/woff2", *bytes),
                None => Reply::not_found(),
            }
        }
        ("GET", "/api/report") => {
            if query.contains("refresh=1") {
                let accounts = state.config.read().await.accounts.clone();
                let report = state.take_reading(accounts, true).await;
                *state.initial_loading.write().await = false;
                Reply::json(200, serde_json::to_vec(&report)?)
            } else {
                let loading = *state.initial_loading.read().await;
                let report = state.latest_report.read().await.clone();
                let mut val = serde_json::to_value(&report)?;
                if let Some(obj) = val.as_object_mut() {
                    obj.insert("loading".to_string(), serde_json::Value::Bool(loading));
                    obj.insert(
                        "prices_as_of".to_string(),
                        serde_json::Value::String(crate::pricing::PRICES_AS_OF.to_string()),
                    );
                }
                Reply::json(200, serde_json::to_vec(&val)?)
            }
        }
        ("POST", "/api/refresh") => {
            let accounts = state.config.read().await.accounts.clone();
            let report = state.take_reading(accounts, true).await;
            Reply::json(200, serde_json::to_vec(&report)?)
        }
        ("GET", "/api/history") => {
            let history = load_history_thinned(32);
            Reply::json(200, serde_json::to_vec(&history)?)
        }
        ("GET", "/api/config") => {
            let mut cfg = state.config.read().await.clone();
            keep_file_alerts(&mut cfg, &state.config_path);
            Reply::json(200, serde_json::to_vec(&cfg)?)
        }
        ("POST", "/api/accounts") => {
            match serde_json::from_slice::<AccountConfig>(body) {
                Ok(mut incoming) => {
                    if incoming.id.trim().is_empty() {
                        incoming.id = slugify(&format!(
                            "{}-{}",
                            incoming.provider.as_str(),
                            incoming.label
                        ));
                    }
                    if incoming.id.is_empty() {
                        return Ok(Reply::json(400, br#"{"error":"Account id or label is required"}"#.as_slice()));
                    }
                    if let Some(refused) = config_unwritable(state) {
                        return Ok(refused);
                    }

                    let updated_accounts = {
                        let mut cfg = state.config.write().await;
                        if incoming.profile_dir.is_none()
                            && matches!(
                                incoming.provider,
                                crate::model::Provider::Claude
                                    | crate::model::Provider::Codex
                                    | crate::model::Provider::Grok
                            )
                        {
                            let has_default = cfg.accounts.iter().any(|a| {
                                a.provider == incoming.provider
                                    && a.id != incoming.id
                                    && a.profile_dir.is_none()
                            });
                            if has_default {
                                let prefix = match incoming.provider {
                                    crate::model::Provider::Claude => "~/.claude",
                                    crate::model::Provider::Codex => "~/.codex",
                                    crate::model::Provider::Grok => "~/.grok",
                                    crate::model::Provider::Agy => "~/.agy",
                                    // Not reached: only Claude, Codex and Grok profiles get a folder.
                                    crate::model::Provider::Api | crate::model::Provider::Local => "",
                                };
                                incoming.profile_dir = Some(format!("{prefix}-{}", incoming.id));
                            }
                        }
                        if let Some(pos) = cfg.accounts.iter().position(|a| a.id == incoming.id) {
                            cfg.accounts[pos] = incoming;
                        } else {
                            cfg.accounts.push(incoming);
                        }
                        keep_file_alerts(&mut cfg, &state.config_path);
                        if let Err(err) = save_config(&cfg, &state.config_path) {
                            let msg = serde_json::json!({ "error": err.to_string() }).to_string();
                            return Ok(Reply::json(500, msg.into_bytes()));
                        }
                        cfg.accounts.clone()
                    };

                    let report = state.take_reading(updated_accounts, true).await;
                    Reply::json(200, serde_json::to_vec(&report)?)
                }
                Err(err) => {
                    let msg = serde_json::json!({ "error": format!("Invalid JSON: {err}") }).to_string();
                    Reply::json(400, msg.into_bytes())
                }
            }
        }
        ("GET", "/api/login-status") => {
            let jobs: Vec<LoginJob> = state.login_jobs.read().await.values().cloned().collect();
            Reply::json(200, serde_json::to_vec(&jobs)?)
        }
        ("POST", "/api/connect") => {
            match serde_json::from_slice::<ConnectRequest>(body) {
                Ok(req) if req.provider.is_metered() => {
                    let msg = serde_json::json!({
                        "error": "api and local accounts have no sign-in: add them to the config with a match rule (see docs/sources.md)."
                    })
                    .to_string();
                    Reply::json(400, msg.into_bytes())
                }
                Ok(req) => {
                    if let Some(refused) = config_unwritable(state) {
                        return Ok(refused);
                    }
                    let new_acc = {
                        let mut cfg = state.config.write().await;
                        let count = cfg
                            .accounts
                            .iter()
                            .filter(|a| a.provider == req.provider)
                            .count();
                        let next_num = count + 1;
                        let mut id = format!("{}-{}", req.provider.as_str(), next_num);
                        let mut n = next_num;
                        while cfg.accounts.iter().any(|a| a.id == id) {
                            n += 1;
                            id = format!("{}-{}", req.provider.as_str(), n);
                        }
                        let label = req
                            .label
                            .filter(|s| !s.trim().is_empty())
                            .unwrap_or_else(|| format!("{} #{n}", req.provider.display_name()));

                        let has_default = cfg
                            .accounts
                            .iter()
                            .any(|a| a.provider == req.provider && a.profile_dir.is_none());
                        let profile_dir = if has_default {
                            let prefix = match req.provider {
                                Provider::Claude => "~/.claude",
                                Provider::Codex => "~/.codex",
                                Provider::Agy => "~/.agy",
                                Provider::Grok => "~/.grok",
                                // Turned away above.
                                Provider::Api | Provider::Local => "",
                            };
                            Some(format!("{prefix}-{n}"))
                        } else {
                            None
                        };

                        let acc = AccountConfig {
                            id: id.clone(),
                            provider: req.provider,
                            label,
                            account_identifier: req.email.filter(|s| !s.trim().is_empty()),
                            plan: match req.provider {
                                Provider::Claude => "Claude Subscription".to_string(),
                                Provider::Codex => "ChatGPT Subscription".to_string(),
                                Provider::Agy => "Google AI".to_string(),
                                Provider::Grok | Provider::Api | Provider::Local => String::new(),
                            },
                            monthly_cost_usd: req.monthly_cost_usd.unwrap_or(0.0),
                            billing_cycle: BillingCycle::Monthly,
                            renewal_day: None,
                            payment_method: req.payment_method.filter(|s| !s.trim().is_empty()),
                            manual_credits: None,
                            cli_path: None,
                            profile_dir,
                            env: BTreeMap::new(),
                            enabled: true,
                            notes: None,
                            rules: Default::default(),
                            connector: Default::default(),
                        };
                        cfg.accounts.push(acc.clone());
                        keep_file_alerts(&mut cfg, &state.config_path);
                        if let Err(err) = save_config(&cfg, &state.config_path) {
                            let msg = serde_json::json!({ "error": err.to_string() }).to_string();
                            return Ok(Reply::json(500, msg.into_bytes()));
                        }
                        acc
                    };

                    let job = spawn_browser_oauth_login(Arc::clone(state), new_acc).await;
                    Reply::json(200, serde_json::to_vec(&job)?)
                }
                Err(err) => {
                    let msg = serde_json::json!({ "error": format!("Invalid request: {err}") })
                        .to_string();
                    Reply::json(400, msg.into_bytes())
                }
            }
        }
        ("POST", p) if p.starts_with("/api/accounts/") && p.ends_with("/login") => {
            let id = p
                .trim_start_matches("/api/accounts/")
                .trim_end_matches("/login");
            let found = state
                .config
                .read()
                .await
                .accounts
                .iter()
                .find(|a| a.id == id)
                .cloned();
            match found {
                Some(acc) => {
                    let job = spawn_browser_oauth_login(Arc::clone(state), acc).await;
                    Reply::json(200, serde_json::to_vec(&job)?)
                }
                None => Reply::json(404, br#"{"error":"Account not found"}"#.as_slice()),
            }
        }
        ("DELETE", p) if p.starts_with("/api/accounts/") => {
            let id = p.trim_start_matches("/api/accounts/");
            if let Some(refused) = config_unwritable(state) {
                return Ok(refused);
            }
            let updated_accounts = {
                let mut cfg = state.config.write().await;
                let before = cfg.accounts.len();
                cfg.accounts.retain(|a| a.id != id);
                if cfg.accounts.len() == before {
                    return Ok(Reply::json(404, br#"{"error":"Account not found"}"#.as_slice()));
                }
                keep_file_alerts(&mut cfg, &state.config_path);
                if let Err(err) = save_config(&cfg, &state.config_path) {
                    let msg = serde_json::json!({ "error": err.to_string() }).to_string();
                    return Ok(Reply::json(500, msg.into_bytes()));
                }
                cfg.accounts.clone()
            };
            // `serve` has always taken this one without recording it.
            let report = state.take_reading(updated_accounts, false).await;
            Reply::json(200, serde_json::to_vec(&report)?)
        }
        ("GET", "/api/export.csv") => {
            let report = state.latest_report.read().await.clone();
            let csv = build_csv(&report);
            Reply::new(200, "text/csv; charset=utf-8", csv.into_bytes())
        }
        _ => Reply::not_found(),
    };
    Ok(reply)
}

/* ------------------------------------------------------------ embedded mode */

/// The dashboard's routes without a socket, for the app's web views: a `ServerState` and a small
/// runtime of its own. It never polls. Every reading comes from the menu bar item's one reader,
/// which hands each to `set_report`; a route that needs a fresh one asks that reader for it
/// (`TakeReading`). Nothing listens on a port.
#[cfg(any(target_os = "macos", test))]
pub struct Embedded {
    state: Arc<ServerState>,
    rt: tokio::runtime::Runtime,
}

#[cfg(any(target_os = "macos", test))]
impl Embedded {
    /// `config` as read from `config_path` at start, or the defaults and `config_error` when the
    /// file could not be read; `saved`, the last saved reading, answered until the next one.
    pub fn new(
        config_path: PathBuf,
        config: DrawdownConfig,
        config_error: Option<String>,
        saved: Option<DrawdownReport>,
        reader: Arc<dyn TakeReading>,
    ) -> Result<Embedded> {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .thread_name("drawdown-pages")
            .enable_all()
            .build()?;
        let loading = saved.is_none();
        let state = Arc::new(ServerState {
            loopback_only: true,
            latest_report: RwLock::new(saved.unwrap_or_else(|| placeholder_report(&config_path))),
            config_path,
            config: RwLock::new(config),
            initial_loading: RwLock::new(loading),
            login_jobs: RwLock::new(HashMap::new()),
            reader: Reader::Shared(reader),
            config_error,
        });
        Ok(Embedded { state, rt })
    }

    /// Answers one request on the embedded runtime, then hands the reply to `done` there.
    /// `target` is the path with its query string, as in an HTTP request line.
    pub fn answer_then(
        &self,
        method: String,
        target: String,
        body: Vec<u8>,
        done: impl FnOnce(Reply) + Send + 'static,
    ) {
        let state = Arc::clone(&self.state);
        self.rt.spawn(async move {
            let (path, query) = target.split_once('?').unwrap_or((&target, ""));
            let reply = respond(&state, &method, path, query, &body).await.unwrap_or_else(|e| {
                Reply::json(500, serde_json::json!({ "error": e.to_string() }).to_string().into_bytes())
            });
            done(reply);
        });
    }

    /// Answers one request and waits for it.
    #[cfg(test)]
    pub fn answer(&self, method: &str, target: &str, body: &[u8]) -> Reply {
        let (tx, rx) = std::sync::mpsc::channel();
        self.answer_then(method.into(), target.into(), body.to_vec(), move |r| {
            let _ = tx.send(r);
        });
        rx.recv().expect("the embedded server answers")
    }

    /// A reading has landed: every route answers with it from now on. Called from outside the
    /// runtime (the app's main thread, or the reader while a route waits for it).
    pub fn set_report(&self, report: DrawdownReport) {
        *self.state.latest_report.blocking_write() = report;
        *self.state.initial_loading.blocking_write() = false;
    }
}

/// Starts a browser sign-in for `acc` with its own CLI and returns at once; `/api/login-status`
/// says how it goes. A sign-in already waiting for the same account is stopped first, so asking
/// again always opens the browser again.
async fn spawn_browser_oauth_login(state: Arc<ServerState>, acc: AccountConfig) -> LoginJob {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let seq = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);

    let mut jobs = state.login_jobs.write().await;
    if let Some(task) = jobs.get(&acc.id).and_then(|j| j.task.as_ref()) {
        task.abort();
    }

    let task = tokio::spawn({
        let state = Arc::clone(&state);
        let acc = acc.clone();
        async move {
            let outcome: Result<String> = match acc.provider {
                Provider::Claude => run_claude_oauth_bg(&state, &acc, seq).await,
                Provider::Codex => run_codex_oauth_bg(&state, &acc, seq).await,
                Provider::Agy => Err(anyhow::anyhow!(
                    "Antigravity signs in from its own CLI: run `agy` once in a terminal."
                )),
                Provider::Grok => Err(anyhow::anyhow!(
                    "Grok Build signs in from its own CLI: run `grok login` in a terminal."
                )),
                Provider::Api | Provider::Local => Err(anyhow::anyhow!(
                    "api and local accounts have no sign-in: their usage comes from log sources."
                )),
            };
            let ended = match outcome {
                Ok(msg) => {
                    // Read at once, so the page shows the new login without waiting for the poll.
                    let accounts = state.config.read().await.accounts.clone();
                    state.take_reading(accounts, true).await;
                    LoginJob::ended(&acc, seq, "succeeded", msg)
                }
                Err(err) => LoginJob::ended(&acc, seq, "failed", err.to_string()),
            };
            let mut jobs = state.login_jobs.write().await;
            if jobs.get(&acc.id).is_some_and(|j| j.seq == seq) {
                jobs.insert(acc.id.clone(), ended);
            }
        }
    });

    let initial = LoginJob {
        account_id: acc.id.clone(),
        label: acc.label.clone(),
        provider: acc.provider,
        status: "running".to_string(),
        message: "Waiting for you to approve the sign-in in your browser.".to_string(),
        url: None,
        seq,
        task: Some(task.abort_handle()),
    };
    jobs.insert(acc.id.clone(), initial.clone());
    initial
}

/// The first https address in what a CLI has printed so far, once it is whole (something follows
/// it). CLIs wrap the address in terminal link codes, so it ends at any control character.
fn sign_in_page(printed: &str) -> Option<String> {
    let from = printed.find("https://")?;
    let rest = &printed[from..];
    let end = rest.find(|c: char| c.is_whitespace() || c.is_control())?;
    let url = &rest[..end];
    (url.len() > "https://".len() && url.len() <= 4096).then(|| url.to_string())
}

/// A CLI's last word, for a sign-in that failed: its last line that says anything, without
/// terminal codes, cut to a sentence's length.
fn last_line(printed: &str) -> Option<String> {
    printed.lines().rev().find_map(|l| {
        let clean: String = l.chars().filter(|c| !c.is_control()).collect();
        let clean = clean.trim();
        (!clean.is_empty()).then(|| clean.chars().take(240).collect())
    })
}

/// Reads one of the CLI's streams to its end. The first sign-in page seen is put on the job.
async fn read_sign_in_stream<R: tokio::io::AsyncRead + Unpin>(
    stream: Option<R>,
    state: &ServerState,
    account_id: &str,
    seq: u64,
) -> String {
    let Some(mut stream) = stream else { return String::new() };
    let (mut all, mut chunk, mut found) = (Vec::new(), [0u8; 4096], false);
    while let Ok(n) = stream.read(&mut chunk).await {
        if n == 0 {
            break;
        }
        if all.len() < 256 * 1024 {
            all.extend_from_slice(&chunk[..n]);
        }
        if !found {
            if let Some(url) = sign_in_page(&String::from_utf8_lossy(&all)) {
                found = true;
                if let Some(job) = state.login_jobs.write().await.get_mut(account_id) {
                    if job.seq == seq && job.status == "running" {
                        job.url = Some(url);
                    }
                }
            }
        }
    }
    String::from_utf8_lossy(&all).into_owned()
}

/// Runs a CLI's browser sign-in to its end. `Ok` when the CLI says it signed in; otherwise the
/// reason in one sentence. The CLI is stopped when the time is up or the sign-in is replaced.
async fn run_sign_in(
    mut cmd: tokio::process::Command,
    cli: &str,
    state: &ServerState,
    account_id: &str,
    seq: u64,
) -> Result<()> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = cmd
        .spawn()
        .map_err(|e| anyhow::anyhow!("drawdown could not start {cli} ({e})."))?;
    let (stdout, stderr) = (child.stdout.take(), child.stderr.take());
    let finished = tokio::time::timeout(Duration::from_secs(SIGN_IN_SECONDS), async {
        let (out, err) = tokio::join!(
            read_sign_in_stream(stdout, state, account_id, seq),
            read_sign_in_stream(stderr, state, account_id, seq),
        );
        (child.wait().await, out, err)
    })
    .await;
    match finished {
        Err(_) => Err(anyhow::anyhow!(
            "The sign-in was not finished within {} minutes, so it was stopped.",
            SIGN_IN_SECONDS / 60
        )),
        Ok((Ok(status), _, _)) if status.success() => Ok(()),
        Ok((Ok(_), out, err)) => Err(match last_line(&err).or_else(|| last_line(&out)) {
            Some(said) => anyhow::anyhow!("{cli} did not finish the sign-in. It said: {said}"),
            None => anyhow::anyhow!("{cli} did not finish the sign-in, and did not say why."),
        }),
        Ok((Err(e), _, _)) => Err(anyhow::anyhow!("drawdown lost track of {cli} ({e}).")),
    }
}

async fn run_claude_oauth_bg(state: &ServerState, acc: &AccountConfig, seq: u64) -> Result<String> {
    let bin = resolve_binary("claude", acc.cli_path.as_deref()).ok_or_else(|| {
        anyhow::anyhow!("drawdown could not find the claude command on PATH or in ~/.local/bin.")
    })?;
    let (claude_dir, explicit_dir) = claude::resolve_claude_profile(acc);
    fs::create_dir_all(&claude_dir)?;

    // Automatically wire official statusLine hook so live 5h/7d quotas flow with zero manual setup
    let drawdown_bin = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("drawdown"));
    let _ = claude::install_statusline_hook(&claude_dir, &acc.id, &drawdown_bin, false);

    let mut cmd = tokio::process::Command::new(&bin);
    cmd.args(["auth", "login", "--claudeai"]);
    if let Some(ref ident) = acc.account_identifier {
        if ident.contains('@') && !ident.contains(' ') {
            cmd.args(["--email", ident]);
        }
    }
    cmd.env_remove("ANTHROPIC_API_KEY").env_remove("ANTHROPIC_AUTH_TOKEN");
    match explicit_dir {
        Some(dir) => {
            cmd.env("CLAUDE_CONFIG_DIR", dir);
        }
        None => {
            cmd.env_remove("CLAUDE_CONFIG_DIR");
        }
    }
    for (k, v) in &acc.env {
        cmd.env(k, v);
    }

    run_sign_in(cmd, "Claude Code", state, &acc.id, seq).await?;
    Ok(format!("Signed in to {}.", acc.label))
}

async fn run_codex_oauth_bg(state: &ServerState, acc: &AccountConfig, seq: u64) -> Result<String> {
    let bin = resolve_binary("codex", acc.cli_path.as_deref())
        .ok_or_else(|| anyhow::anyhow!("drawdown could not find the codex command on PATH."))?;
    let codex_home = codex::resolve_codex_home(acc);
    fs::create_dir_all(&codex_home)?;

    let mut cmd = tokio::process::Command::new(&bin);
    cmd.arg("login").env("CODEX_HOME", &codex_home);
    if let Some(dir) = &acc.profile_dir {
        let p = expand_tilde(dir);
        let _ = fs::create_dir_all(&p);
    }
    for (k, v) in &acc.env {
        cmd.env(k, v);
    }

    run_sign_in(cmd, "Codex", state, &acc.id, seq).await?;
    Ok(format!("Signed in to {}.", acc.label))
}

fn build_csv(report: &DrawdownReport) -> String {
    let mut out = String::from(
        "account_id,provider,label,account_identifier,plan,monthly_cost_usd,payment_method,auth_status,credits_remaining,tokens_today,tokens_mtd,tokens_30d,actual_spend_30d_usd,api_rate_30d_usd,savings_30d_usd,actual_per_mtok_usd,api_per_mtok_usd,lowest_bucket_remaining_pct\n",
    );
    for snap in &report.accounts {
        let credits_sum: f64 = snap.credits.iter().map(|c| c.remaining).sum();
        let lowest_pct = snap
            .buckets
            .iter()
            .map(|b| b.remaining_percent)
            .fold(f64::INFINITY, f64::min);
        let lowest_str = if lowest_pct.is_finite() {
            format!("{lowest_pct:.1}")
        } else {
            String::new()
        };
        let plan = snap
            .detected_plan
            .as_deref()
            .unwrap_or(&snap.account.plan);
        let ident = snap
            .detected_identity
            .as_deref()
            .or(snap.account.account_identifier.as_deref())
            .unwrap_or("");
        let card = snap.account.payment_method.as_deref().unwrap_or("");
        let ts = &snap.token_spend;
        let am = ts
            .actual_per_mtok_30d_usd
            .map(|v| format!("{v:.4}"))
            .unwrap_or_default();
        let ap = ts
            .api_per_mtok_30d_usd
            .map(|v| format!("{v:.4}"))
            .unwrap_or_default();
        out.push_str(&format!(
            "{},{},{},{},{},{:.2},{},{:?},{:.2},{},{},{},{:.2},{:.2},{:.2},{},{},{}\n",
            csv_cell(&snap.account.id),
            snap.account.provider.as_str(),
            csv_cell(&snap.account.label),
            csv_cell(ident),
            csv_cell(plan),
            snap.effective_monthly_cost_usd,
            csv_cell(card),
            snap.auth_status,
            credits_sum,
            snap.usage.today.total_tokens,
            snap.usage.month_to_date.total_tokens,
            snap.usage.last_30d.total_tokens,
            ts.actual_spend_30d_usd,
            ts.api_rate_30d_usd,
            ts.savings_30d_usd,
            am,
            ap,
            lowest_str
        ));
    }
    out
}

fn csv_cell(s: &str) -> String {
    if s.contains(',') || s.contains('"') || s.contains('\n') {
        format!("\"{}\"", s.replace('"', "\"\""))
    } else {
        s.to_string()
    }
}

fn find_double_crlf(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

async fn write_response(stream: &mut TcpStream, reply: &Reply) -> Result<()> {
    let status = reply.status;
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        413 => "Payload Too Large",
        _ => "Internal Server Error",
    };
    let header = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {}\r\nContent-Length: {}\r\nCache-Control: {}\r\nConnection: close\r\n\r\n",
        reply.content_type,
        reply.body.len(),
        reply.cache_control()
    );
    stream.write_all(header.as_bytes()).await?;
    stream.write_all(&reply.body).await?;
    stream.flush().await?;
    Ok(())
}

#[cfg(test)]
mod request_guard_tests {
    use super::*;

    #[test]
    fn only_the_dashboards_own_page_gets_through() {
        let host = Some("127.0.0.1:7742");
        // The dashboard reading and writing.
        assert!(request_allowed("GET", host, None, true));
        assert!(request_allowed("POST", host, Some("http://127.0.0.1:7742"), true));
        assert!(request_allowed("DELETE", Some("localhost:7742"), Some("http://localhost:7742"), true));
        // Another site posting to the local port.
        assert!(!request_allowed("POST", host, Some("https://example.com"), true));
        assert!(!request_allowed("GET", host, Some("https://example.com"), true));
        // A change with no origin at all.
        assert!(!request_allowed("POST", host, None, true));
        // A foreign name re-pointed at this machine.
        assert!(!request_allowed("GET", Some("evil.example:7742"), None, true));
        assert!(!request_allowed("POST", Some("evil.example:7742"), Some("http://evil.example:7742"), true));
        // No Host header.
        assert!(!request_allowed("GET", None, None, true));
        // Deliberately shared on the network: the name is the user's, the origin rule still holds.
        assert!(request_allowed("GET", Some("mac.tailnet.ts.net:7742"), None, false));
        assert!(!request_allowed("POST", Some("mac.tailnet.ts.net:7742"), Some("https://example.com"), false));
    }

    #[test]
    fn host_names_are_read_without_the_port() {
        assert_eq!(host_only("127.0.0.1:7742"), "127.0.0.1");
        assert_eq!(host_only("[::1]:7742"), "::1");
        assert_eq!(host_only("localhost"), "localhost");
        assert!(is_loopback_host("127.0.0.1") && is_loopback_host("localhost") && is_loopback_host("::1"));
        assert!(!is_loopback_host("0.0.0.0") && !is_loopback_host("192.168.1.4"));
    }
}

#[cfg(test)]
mod embedded_tests {
    use super::*;
    use crate::line::tests::{account, bucket, mixed, report};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Mutex, Weak};

    /// Stands in for the menu bar item's reader: counts the readings asked for, and hands the
    /// server whatever report it was given for the next one (none: the reading fails).
    #[derive(Default)]
    struct FakeReader {
        server: Mutex<Weak<Embedded>>,
        asked: AtomicUsize,
        next: Mutex<Option<DrawdownReport>>,
    }

    impl TakeReading for FakeReader {
        fn take_reading(&self) -> bool {
            self.asked.fetch_add(1, Ordering::SeqCst);
            let server = self.server.lock().unwrap().upgrade();
            match (server, self.next.lock().unwrap().take()) {
                (Some(server), Some(r)) => {
                    server.set_report(r);
                    true
                }
                _ => false,
            }
        }
    }

    struct Fixture {
        server: Arc<Embedded>,
        reader: Arc<FakeReader>,
        config_path: PathBuf,
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            if let Some(dir) = self.config_path.parent() {
                let _ = fs::remove_dir_all(dir);
            }
        }
    }

    fn fixture(name: &str, config_error: Option<&str>) -> Fixture {
        let dir = std::env::temp_dir().join(format!("drawdown-embedded-{name}-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let config_path = dir.join("config.json");
        let config: DrawdownConfig = serde_json::from_value(serde_json::json!({
            "accounts": [{ "id": "claude-a", "provider": "claude", "label": "Personal" }]
        }))
        .unwrap();
        save_config(&config, &config_path).unwrap();
        let reader = Arc::new(FakeReader::default());
        let server = Arc::new(
            Embedded::new(
                config_path.clone(),
                config,
                config_error.map(str::to_string),
                Some(mixed()),
                reader.clone(),
            )
            .unwrap(),
        );
        *reader.server.lock().unwrap() = Arc::downgrade(&server);
        Fixture { server, reader, config_path }
    }

    fn json(reply: &Reply) -> serde_json::Value {
        assert_eq!(reply.content_type, "application/json");
        serde_json::from_slice(&reply.body).unwrap()
    }

    #[test]
    fn the_embedded_server_answers_every_route_without_a_socket() {
        let f = fixture("routes", None);
        let page = f.server.answer("GET", "/?shell=popover", b"");
        assert_eq!((page.status, page.content_type), (200, "text/html; charset=utf-8"));
        assert!(page.body.starts_with(b"<!DOCTYPE html>") || page.body.starts_with(b"<!doctype html>"));

        let r = f.server.answer("GET", "/api/report", b"");
        assert_eq!(r.status, 200);
        let v = json(&r);
        assert_eq!(v["accounts"].as_array().unwrap().len(), 3);
        assert_eq!(v["loading"], false);
        assert!(v["prices_as_of"].is_string());
        assert_eq!(r.cache_control(), "no-store");

        let h = f.server.answer("GET", "/api/history", b"");
        assert_eq!(h.status, 200);
        assert!(json(&h).is_array());

        let font = f.server.answer("GET", "/fonts/plex-mono-400.woff2", b"");
        assert_eq!((font.status, font.content_type), (200, "font/woff2"));
        assert_eq!(&font.body[..4], b"wOF2");
        assert_eq!(font.cache_control(), "public, max-age=86400");
        assert_eq!(f.server.answer("GET", "/fonts/missing.woff2", b"").status, 404);

        let none = f.server.answer("GET", "/nowhere", b"");
        assert_eq!(none.status, 404);
        assert_eq!(json(&none)["error"], "Not found");
        // Only the method each route takes.
        assert_eq!(f.server.answer("POST", "/api/report", b"").status, 404);
        assert_eq!(f.reader.asked.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn the_sign_in_page_is_read_out_of_what_a_cli_prints() {
        // Claude Code wraps the address in terminal link codes and repeats it as the link's text.
        let printed = "Opening browser to sign in\nIf the browser didn't open, visit:\n\u{1b}]8;;https://claude.ai/oauth/authorize?code=true&state=abc\u{7}https://claude.ai/oauth/authorize?code=true&state=abc\u{1b}]8;;\u{7}\nPaste code here if prompted > ";
        assert_eq!(sign_in_page(printed).as_deref(), Some("https://claude.ai/oauth/authorize?code=true&state=abc"));
        // Half an address is not offered: it may still be arriving.
        assert_eq!(sign_in_page("visit: https://auth.openai.com/oauth/auth"), None);
        assert_eq!(sign_in_page("visit: https://auth.openai.com/oauth/auth\n").as_deref(), Some("https://auth.openai.com/oauth/auth"));
        assert_eq!(sign_in_page("visit http://plain.example/ now"), None);
        assert_eq!(sign_in_page("https:// "), None);

        assert_eq!(last_line("one\n\u{1b}[31mLogin failed\u{1b}[0m \n\n").as_deref(), Some("[31mLogin failed[0m"));
        assert_eq!(last_line(" \n"), None);
    }

    /// A stand-in for a provider's CLI. It prints a sign-in page the way Claude Code does, then
    /// waits for a file named `answer` beside it: "yes" signs in, anything else is refused.
    /// While it waits it keeps adding to a file named after its process id.
    #[cfg(unix)]
    fn stand_in_cli(dir: &std::path::Path) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join("stand-in-cli");
        fs::write(
            &path,
            r#"#!/bin/sh
dir="$(dirname "$0")"
echo "$$" >> "$dir/started"
printf 'Opening browser to sign in\nIf the browser did not open, visit:\n\033]8;;https://sign-in.example/authorize?code=abc\007https://sign-in.example/authorize?code=abc\033]8;;\007\nPaste code here if prompted > '
while [ ! -f "$dir/answer" ]; do echo . >> "$dir/alive-$$"; sleep 0.05; done
if [ "$(cat "$dir/answer")" = yes ]; then exit 0; fi
echo "Login failed: the code was refused" >&2
exit 1
"#,
        )
        .unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    #[cfg(unix)]
    #[test]
    fn a_sign_in_offers_the_page_the_cli_printed_and_asking_again_replaces_it() {
        let f = fixture("sign-in", None);
        let dir = f.config_path.parent().unwrap().to_path_buf();
        let cli = stand_in_cli(&dir);
        let body = serde_json::json!({
            "id": "claude-b", "provider": "claude", "label": "Second",
            "cli_path": cli, "profile_dir": dir.join("profile"),
        });
        assert_eq!(f.server.answer("POST", "/api/accounts", body.to_string().as_bytes()).status, 200);
        let asked_before = f.reader.asked.load(Ordering::SeqCst);

        let job_of = |f: &Fixture| -> serde_json::Value {
            let jobs = json(&f.server.answer("GET", "/api/login-status", b""));
            jobs.as_array().unwrap().iter().find(|j| j["account_id"] == "claude-b").cloned().unwrap()
        };
        let until = |what: &str, done: &dyn Fn() -> bool| {
            for _ in 0..400 {
                if done() {
                    return;
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            panic!("timed out waiting until {what}");
        };
        let started = || fs::read_to_string(dir.join("started")).unwrap_or_default().lines().map(str::to_string).collect::<Vec<_>>();

        // The sign-in starts, and says so at once.
        let first = f.server.answer("POST", "/api/accounts/claude-b/login", b"");
        assert_eq!(first.status, 200);
        let first = json(&first);
        assert_eq!(first["status"], "running");
        assert_eq!(first["message"], "Waiting for you to approve the sign-in in your browser.");
        // The page the CLI printed is offered, without the terminal codes around it.
        until("the sign-in page is offered", &|| job_of(&f)["url"].is_string());
        assert_eq!(job_of(&f)["url"], "https://sign-in.example/authorize?code=abc");

        // Asking again stops the CLI that was waiting and starts another.
        assert_eq!(json(&f.server.answer("POST", "/api/accounts/claude-b/login", b""))["status"], "running");
        until("the second CLI starts", &|| started().len() == 2);
        // Each stand-in adds to a file of its own for as long as it waits.
        let beats = |pid: &str| fs::metadata(dir.join(format!("alive-{pid}"))).map(|m| m.len()).unwrap_or(0);
        let (old, new) = (started()[0].clone(), started()[1].clone());
        until("the first CLI is stopped", &|| {
            let before = beats(&old);
            std::thread::sleep(Duration::from_millis(300));
            beats(&old) == before
        });
        let before = beats(&new);
        until("the second CLI is seen waiting", &|| beats(&new) > before);
        assert_eq!(job_of(&f)["status"], "running");

        // A sign-in the CLI refuses ends with what the CLI said, and no page to open.
        fs::write(dir.join("answer"), "no").unwrap();
        until("the sign-in fails", &|| job_of(&f)["status"] == "failed");
        let failed = job_of(&f);
        assert_eq!(failed["message"], "Claude Code did not finish the sign-in. It said: Login failed: the code was refused");
        assert!(failed.get("url").is_none(), "{failed}");
        assert_eq!(f.reader.asked.load(Ordering::SeqCst), asked_before);

        // One that goes through is followed by a reading.
        fs::write(dir.join("answer"), "yes").unwrap();
        assert_eq!(f.server.answer("POST", "/api/accounts/claude-b/login", b"").status, 200);
        until("the sign-in succeeds", &|| job_of(&f)["status"] == "succeeded");
        assert_eq!(job_of(&f)["message"], "Signed in to Second.");
        assert_eq!(f.reader.asked.load(Ordering::SeqCst), asked_before + 1);
        // Nothing the CLI printed, and no part of the job's bookkeeping, is in the answer.
        let raw = String::from_utf8_lossy(&f.server.answer("GET", "/api/login-status", b"").body).into_owned();
        assert!(!raw.contains("seq") && !raw.contains("task") && !raw.contains("Paste code"), "{raw}");

        assert_eq!(f.server.answer("POST", "/api/accounts/nobody/login", b"").status, 404);
    }

    #[test]
    fn an_account_edit_takes_its_reading_through_the_shared_reader() {
        let f = fixture("edit", None);
        let after = report(vec![
            account("claude-a", "claude", "Personal", vec![bucket("5h", "Claude", "5h", 40.0, Some(60))]),
            account("claude-b", "claude", "Second", vec![]),
        ]);
        *f.reader.next.lock().unwrap() = Some(after);

        let body = br#"{"id":"claude-b","provider":"claude","label":"Second"}"#;
        let r = f.server.answer("POST", "/api/accounts", body);
        assert_eq!(r.status, 200);
        assert_eq!(f.reader.asked.load(Ordering::SeqCst), 1);
        // The answer is the reading the reader handed over, and so is every answer after it.
        let ids = |v: &serde_json::Value| -> Vec<String> {
            v["accounts"].as_array().unwrap().iter().map(|a| a["account"]["id"].as_str().unwrap().to_string()).collect()
        };
        assert_eq!(ids(&json(&r)), ["claude-a", "claude-b"]);
        assert_eq!(ids(&json(&f.server.answer("GET", "/api/report", b""))), ["claude-a", "claude-b"]);
        // The config file was saved before the reading was asked for, so the reader saw it.
        let saved = fs::read_to_string(&f.config_path).unwrap();
        assert!(saved.contains("\"claude-b\"") && saved.contains("~/.claude-claude-b"), "{saved}");

        // Removing an account that is not there reads nothing.
        assert_eq!(f.server.answer("DELETE", "/api/accounts/nobody", b"").status, 404);
        assert_eq!(f.reader.asked.load(Ordering::SeqCst), 1);
        // A reading that fails leaves the last one standing.
        let r = f.server.answer("POST", "/api/refresh", b"");
        assert_eq!(f.reader.asked.load(Ordering::SeqCst), 2);
        assert_eq!(ids(&json(&r)), ["claude-a", "claude-b"]);
        let r = f.server.answer("DELETE", "/api/accounts/claude-b", b"");
        assert_eq!((r.status, f.reader.asked.load(Ordering::SeqCst)), (200, 3));
        assert!(!fs::read_to_string(&f.config_path).unwrap().contains("claude-b"));
    }

    #[test]
    fn a_config_that_could_not_be_read_is_never_written_over() {
        let f = fixture("broken", Some("Failed to parse JSON config."));
        let before = fs::read_to_string(&f.config_path).unwrap();
        let r = f.server.answer("POST", "/api/accounts", br#"{"id":"x","provider":"codex","label":"X"}"#);
        assert_eq!(r.status, 500);
        assert!(json(&r)["error"].as_str().unwrap().starts_with("Failed to parse JSON config. Fix the file"));
        assert_eq!(f.server.answer("DELETE", "/api/accounts/claude-a", b"").status, 500);
        assert_eq!(f.server.answer("POST", "/api/connect", br#"{"provider":"claude"}"#).status, 500);
        assert_eq!(fs::read_to_string(&f.config_path).unwrap(), before);
        assert_eq!(f.reader.asked.load(Ordering::SeqCst), 0);
        // Reading still works.
        assert_eq!(f.server.answer("GET", "/api/report", b"").status, 200);
    }
}
