use crate::config::{claude_live_path, data_dir, expand_tilde, home_dir};
use crate::ledger::{Segment, TimeRange};
use crate::model::{
    AccountConfig, AccountSnapshot, AuthStatus, ClaudeSharedProfile, CreditBalance, Provider,
    QuotaBucket, UsageSummary,
};
use crate::pricing::lookup_price;
use crate::providers::resolve_binary;
use anyhow::{Context, Result};
use chrono::{DateTime, Datelike, Duration as ChronoDuration, TimeZone, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};
use tokio::process::Command;

/// Returns the isolated config directory for this Claude account and whether
/// `CLAUDE_CONFIG_DIR` should be explicitly exported when invoking `claude`.
///
/// IMPORTANT (macOS Keychain): For the primary default profile (`profile_dir: None`),
/// `CLAUDE_CONFIG_DIR` MUST remain unset so Claude Code uses its default Keychain slot.
pub fn resolve_claude_profile(account: &AccountConfig) -> (PathBuf, Option<PathBuf>) {
    if let Some(dir) = &account.profile_dir {
        let p = expand_tilde(dir);
        return (p.clone(), Some(p));
    }
    if let Some(dir) = account.env.get("CLAUDE_CONFIG_DIR") {
        let p = expand_tilde(dir);
        return (p.clone(), Some(p));
    }
    (home_dir().join(".claude"), None)
}

pub fn resolve_claude_dir(account: &AccountConfig) -> PathBuf {
    resolve_claude_profile(account).0
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClaudeLiveSnapshot {
    pub captured_at: String,
    pub account_id: String,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub session_cost_usd: Option<f64>,
    #[serde(default)]
    pub context_used_percent: Option<f64>,
    #[serde(default)]
    pub buckets: Vec<QuotaBucket>,
    #[serde(default)]
    pub extra_usage: Option<CreditBalance>,
}

#[derive(Debug, Clone, Default)]
pub struct ClaudeAuthProbe {
    pub logged_in: bool,
    pub auth_method: Option<String>,
    pub identity: Option<String>,
    pub plan: Option<String>,
}

pub async fn collect(account: &AccountConfig) -> AccountSnapshot {
    let now = Utc::now().to_rfc3339();
    let (claude_dir, explicit_config_dir) = resolve_claude_profile(account);
    let mut credits: Vec<CreditBalance> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();

    if let Some(mc) = &account.manual_credits {
        credits.push(mc.clone());
    }

    let has_api_key_override = ["ANTHROPIC_API_KEY", "ANTHROPIC_AUTH_TOKEN"]
        .iter()
        .any(|k| std::env::var(k).map(|v| !v.trim().is_empty()).unwrap_or(false));
    if has_api_key_override {
        warnings.push(
            "ANTHROPIC_API_KEY or ANTHROPIC_AUTH_TOKEN is set in your shell, so Claude Code may bill API credits instead of your subscription."
                .to_string(),
        );
    }

    // 1. Count <claude_dir>/projects/**/*.jsonl (deduplicated by message id) through the usage
    // ledger, or scan the logs directly when it is off or cannot be opened.
    let projects_dir = claude_dir.join("projects");
    let usage = crate::ledger::root_usage(Provider::Claude, &projects_dir)
        .unwrap_or_else(|| scan_claude_projects(&projects_dir));

    // 2. Probe `claude auth status` + read non-secret display metadata from .claude.json
    let bin = resolve_binary("claude", account.cli_path.as_deref());
    let auth_probe = if let Some(ref claude_bin) = bin {
        probe_claude_auth_status(claude_bin, explicit_config_dir.as_deref(), account).await
    } else {
        None
    };
    let profile_meta = read_claude_profile_identity(&claude_dir, explicit_config_dir.is_some());

    // 3. Load live rate limits captured via official Claude Code statusLine hook
    let live_path = claude_live_path(&account.id);
    let mut buckets = Vec::new();
    let mut quota_updated_at = None;
    let mut has_live_hook_data = false;

    let mut live_snapshot = fs::read_to_string(&live_path)
        .ok()
        .and_then(|raw| serde_json::from_str::<ClaudeLiveSnapshot>(&raw).ok());

    // 3b. No reading yet, or the last one is old (an idle profile never fires the statusLine
    // hook): ask this profile's own Claude Code for its `/usage` report instead.
    let reading_is_fresh = live_snapshot
        .as_ref()
        .filter(|l| !l.buckets.is_empty())
        .and_then(|l| DateTime::parse_from_rfc3339(&l.captured_at).ok())
        .map(|t| (Utc::now() - t.with_timezone(&Utc)).num_seconds() < usage_probe_ttl_secs())
        .unwrap_or(false);
    let signed_in = auth_probe.as_ref().map(|p| p.logged_in).unwrap_or(false);
    if !reading_is_fresh
        && signed_in
        && account.billing_cycle != crate::model::BillingCycle::PayAsYouGo
    {
        if let Some(ref claude_bin) = bin {
            if usage_probe_due(&live_path) {
                if let Some(snap) =
                    probe_claude_usage(claude_bin, explicit_config_dir.as_deref(), account).await
                {
                    if !snap.buckets.is_empty() {
                        let _ = save_live_snapshot(&snap);
                        live_snapshot = Some(snap);
                    }
                }
            }
        }
    }

    {
        if let Some(live) = live_snapshot {
            if !live.buckets.is_empty() {
                has_live_hook_data = true;
                quota_updated_at = Some(live.captured_at);
                let now_utc = Utc::now();
                for mut b in live.buckets {
                    if let Some(ref ts) = b.resets_at {
                        if let Ok(dt) = DateTime::parse_from_rfc3339(ts) {
                            if dt.with_timezone(&Utc) <= now_utc {
                                b.remaining_percent = 100.0;
                                b.used_percent = 0.0;
                                b.description = Some(
                                    "Window has reset since last captured turn (awaiting next Claude Code turn)"
                                        .to_string(),
                                );
                            }
                        }
                    }
                    buckets.push(b);
                }
            }
            if let Some(extra) = live.extra_usage {
                credits.insert(0, extra);
            }
        }
    }

    let hook_configured = is_statusline_configured(&claude_dir);
    let has_local_usage = usage.last_30d.total_tokens > 0;
    let logged_in = auth_probe.as_ref().map(|p| p.logged_in).unwrap_or(false);
    let detected_identity = auth_probe
        .as_ref()
        .and_then(|p| p.identity.clone())
        .or(profile_meta.identity)
        .or_else(|| account.account_identifier.clone());
    let detected_plan = profile_meta
        .plan
        .or_else(|| {
            auth_probe
                .as_ref()
                .and_then(|p| p.plan.clone().or_else(|| p.auth_method.clone()))
        });
    let detected_monthly_cost_usd = profile_meta.monthly_cost_usd.or_else(|| {
        detected_plan
            .as_deref()
            .and_then(|p| crate::pricing::infer_monthly_price(crate::model::Provider::Claude, p))
    });
    let detected_renewal_day = profile_meta.renewal_day;

    let (auth_status, hint) = if has_live_hook_data {
        (AuthStatus::LocalAndHook, None)
    } else if logged_in && hook_configured {
        (
            AuthStatus::LocalOnly,
            Some(format!(
                "Signed in, but Claude Code has not reported limits for this profile yet. drawdown asks again every 10 minutes, or run a turn with `drawdown run {}`.",
                account.id
            )),
        )
    } else if logged_in {
        (
            AuthStatus::LocalOnly,
            Some(format!(
                "Signed in, but Claude Code has not reported limits for this profile yet. drawdown asks again every 10 minutes. Run `drawdown setup claude --account {} --apply` to also get a reading after every turn.",
                account.id
            )),
        )
    } else if has_local_usage && hook_configured {
        (
            AuthStatus::LocalOnly,
            Some(format!(
                "Session logs found, but drawdown could not confirm this profile is signed in. Run `drawdown auth login {}` if its limits do not appear.",
                account.id
            )),
        )
    } else if has_local_usage {
        (
            AuthStatus::LocalOnly,
            Some(format!(
                "Session logs found, but drawdown could not confirm this profile is signed in. Run `drawdown auth login {}` if its limits do not appear.",
                account.id
            )),
        )
    } else if bin.is_none() && !claude_dir.exists() {
        (
            AuthStatus::NotInstalled,
            Some(
                "Install Claude Code (`claude`), then run `drawdown auth login <id>` to sign in via Anthropic OAuth."
                    .to_string(),
            ),
        )
    } else {
        (
            AuthStatus::NeedsAuth,
            Some(format!(
                "Run `drawdown auth login {}` to sign in. This login is kept in its own profile, and drawdown wires the live limit hook for you.",
                account.id
            )),
        )
    };

    AccountSnapshot {
        account: account.clone(),
        collected_at: now,
        auth_status,
        detected_plan,
        detected_monthly_cost_usd,
        detected_renewal_day,
        effective_monthly_cost_usd: 0.0,
        cost_is_auto: false,
        detected_identity,
        buckets,
        credits,
        usage,
        token_spend: Default::default(),
        quota_updated_at,
        hint,
        warnings,
        reported: None,
    }
}

async fn probe_claude_auth_status(
    bin: &Path,
    explicit_config_dir: Option<&Path>,
    account: &AccountConfig,
) -> Option<ClaudeAuthProbe> {
    let mut cmd = Command::new(bin);
    cmd.args(["auth", "status"]);
    // Inspect the OAuth subscription login even if ANTHROPIC_API_KEY is exported in the shell
    if account.billing_cycle != crate::model::BillingCycle::PayAsYouGo {
        cmd.env_remove("ANTHROPIC_API_KEY")
            .env_remove("ANTHROPIC_AUTH_TOKEN");
    }
    // Keep primary profile unset on macOS Keychain; set explicitly for secondary profiles
    match explicit_config_dir {
        Some(dir) => {
            cmd.env("CLAUDE_CONFIG_DIR", dir);
        }
        None => {
            cmd.env_remove("CLAUDE_CONFIG_DIR");
        }
    }
    for (k, v) in &account.env {
        cmd.env(k, v);
    }

    let out = tokio::time::timeout(Duration::from_secs(6), cmd.output())
        .await
        .ok()?
        .ok()?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    parse_claude_auth_status_json(&stdout)
}

#[derive(Debug, Default)]
struct ClaudeProfileMeta {
    identity: Option<String>,
    plan: Option<String>,
    monthly_cost_usd: Option<f64>,
    renewal_day: Option<u8>,
}

/// Reads display-only account metadata (`oauthAccount.emailAddress`, `planDisplayName`,
/// `organizationRateLimitTier`, `subscriptionCreatedAt`) from `<claude_dir>/.claude.json`
/// (for isolated profiles) or `~/.claude.json` (for the primary profile).
fn read_claude_profile_identity(
    claude_dir: &Path,
    is_isolated_profile: bool,
) -> ClaudeProfileMeta {
    let candidates: Vec<PathBuf> = if is_isolated_profile {
        vec![claude_dir.join(".claude.json")]
    } else {
        vec![home_dir().join(".claude.json"), claude_dir.join(".claude.json")]
    };

    for path in candidates {
        let Ok(raw) = fs::read_to_string(&path) else {
            continue;
        };
        let Ok(v) = serde_json::from_str::<Value>(&raw) else {
            continue;
        };
        let Some(acct) = v.get("oauthAccount") else {
            continue;
        };
        let email = acct
            .get("emailAddress")
            .and_then(|s| s.as_str())
            .filter(|s| !s.trim().is_empty())
            .map(|s| s.to_string());
        let org = acct
            .get("organizationName")
            .and_then(|s| s.as_str())
            .filter(|s| !s.trim().is_empty())
            .map(|s| s.to_string());
        let identity = match (email, org) {
            (Some(e), Some(o))
                if !o.eq_ignore_ascii_case(&e) && !o.to_ascii_lowercase().starts_with(&e.to_ascii_lowercase()) =>
            {
                Some(format!("{e} ({o})"))
            }
            (Some(e), _) => Some(e),
            (None, Some(o)) => Some(o),
            (None, None) => None,
        };

        let plan_display = acct
            .get("planDisplayName")
            .and_then(|s| s.as_str())
            .filter(|s| !s.trim().is_empty());
        let rate_tier = acct
            .get("organizationRateLimitTier")
            .or_else(|| acct.get("userRateLimitTier"))
            .and_then(|s| s.as_str())
            .filter(|s| !s.trim().is_empty());
        let org_type = acct
            .get("organizationType")
            .and_then(|s| s.as_str())
            .filter(|s| !s.trim().is_empty());

        let plan = plan_display
            .map(|p| format!("Claude {p}"))
            .or_else(|| rate_tier.map(|s| s.to_string()))
            .or_else(|| org_type.map(|s| s.to_string()));

        let monthly_cost_usd = rate_tier
            .and_then(|t| crate::pricing::infer_monthly_price(crate::model::Provider::Claude, t))
            .or_else(|| {
                plan_display.and_then(|p| {
                    crate::pricing::infer_monthly_price(crate::model::Provider::Claude, p)
                })
            })
            .or_else(|| {
                org_type.and_then(|t| {
                    crate::pricing::infer_monthly_price(crate::model::Provider::Claude, t)
                })
            });

        let renewal_day = acct
            .get("subscriptionCreatedAt")
            .and_then(|s| s.as_str())
            .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
            .map(|dt| dt.day() as u8);

        if identity.is_some() || plan.is_some() || monthly_cost_usd.is_some() {
            return ClaudeProfileMeta {
                identity,
                plan,
                monthly_cost_usd,
                renewal_day,
            };
        }
    }
    ClaudeProfileMeta::default()
}

pub fn parse_claude_auth_status_json(raw: &str) -> Option<ClaudeAuthProbe> {
    let start = raw.find('{')?;
    let end = raw.rfind('}')?;
    if end < start {
        return None;
    }
    let v: Value = serde_json::from_str(&raw[start..=end]).ok()?;
    let logged_in = v
        .get("loggedIn")
        .or_else(|| v.get("logged_in"))
        .and_then(|b| b.as_bool())
        .unwrap_or(false);
    let auth_method = v
        .get("authMethod")
        .or_else(|| v.get("auth_method"))
        .and_then(|s| s.as_str())
        .map(|s| s.to_string());
    let identity = v
        .get("email")
        .or_else(|| v.get("accountEmail"))
        .or_else(|| v.get("orgName"))
        .and_then(|s| s.as_str())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string());
    let plan = v
        .get("subscriptionType")
        .or_else(|| v.get("plan"))
        .or_else(|| v.get("billingType"))
        .and_then(|s| s.as_str())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string());

    Some(ClaudeAuthProbe {
        logged_in,
        auth_method,
        identity,
        plan,
    })
}

/// How long a limits reading stays fresh before drawdown asks Claude Code again. The endpoint behind
/// `/usage` is itself rate limited, so this stays well above the dashboard's polling interval.
const USAGE_PROBE_TTL_SECS: i64 = 600;

/// A reading asked for by hand asks again once the last answer is this old, so that clicking
/// "Read now" twice in a row does not send two requests.
const USAGE_PROBE_FRESH_TTL_SECS: i64 = 30;

fn usage_probe_ttl_secs() -> i64 {
    if crate::providers::fresh_wanted() { USAGE_PROBE_FRESH_TTL_SECS } else { USAGE_PROBE_TTL_SECS }
}

fn save_live_snapshot(snapshot: &ClaudeLiveSnapshot) -> Result<()> {
    let dest = claude_live_path(&snapshot.account_id);
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = dest.with_extension("json.tmp");
    fs::write(&tmp, serde_json::to_string_pretty(snapshot)?)?;
    fs::rename(&tmp, &dest)?;
    Ok(())
}

/// True at most once per TTL for each account, whether or not the probe then succeeds, so a
/// failing or rate-limited `/usage` is not retried on every poll.
fn usage_probe_due(live_path: &Path) -> bool {
    let marker = live_path.with_extension("probe");
    let recent = fs::metadata(&marker)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| SystemTime::now().duration_since(t).ok())
        .map(|age| age.as_secs() < usage_probe_ttl_secs() as u64)
        .unwrap_or(false);
    if recent {
        return false;
    }
    if let Some(parent) = marker.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let _ = fs::write(&marker, Utc::now().to_rfc3339());
    true
}

/// Runs `claude -p "/usage"` inside this account's profile and reads the structured usage report
/// it prints. `/usage` is a local command: no model turn runs, nothing is billed, and with
/// `--no-session-persistence` nothing is added to the session logs. The OAuth login stays inside
/// Claude Code; drawdown never reads the token or calls Anthropic itself.
async fn probe_claude_usage(
    bin: &Path,
    explicit_config_dir: Option<&Path>,
    account: &AccountConfig,
) -> Option<ClaudeLiveSnapshot> {
    let mut cmd = Command::new(bin);
    cmd.args([
        "-p",
        "/usage",
        "--output-format",
        "stream-json",
        "--verbose",
        "--no-session-persistence",
        "--strict-mcp-config",
        "--mcp-config",
        r#"{"mcpServers":{}}"#,
    ]);
    cmd.env_remove("ANTHROPIC_API_KEY")
        .env_remove("ANTHROPIC_AUTH_TOKEN");
    match explicit_config_dir {
        Some(dir) => {
            cmd.env("CLAUDE_CONFIG_DIR", dir);
        }
        None => {
            cmd.env_remove("CLAUDE_CONFIG_DIR");
        }
    }
    for (k, v) in &account.env {
        cmd.env(k, v);
    }
    // A neutral working directory keeps project instructions and hooks out of the probe.
    cmd.current_dir(std::env::temp_dir())
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);

    let out = tokio::time::timeout(Duration::from_secs(30), cmd.output())
        .await
        .ok()?
        .ok()?;
    parse_usage_report_stream(&account.id, &String::from_utf8_lossy(&out.stdout))
}

/// Finds the `usage_report` Claude Code attaches to its answer to `/usage` and turns its limits
/// into quota buckets. Returns None when the report is absent or carries no limits.
pub fn parse_usage_report_stream(account_id: &str, raw: &str) -> Option<ClaudeLiveSnapshot> {
    let report = raw.lines().find_map(|line| {
        let v: Value = serde_json::from_str(line.trim()).ok()?;
        v.get("usage_report").cloned()
    })?;
    let rate_limits = report.get("rate_limits").filter(|r| !r.is_null())?;

    let mut buckets = Vec::new();
    for limit in rate_limits
        .get("limits")
        .and_then(|l| l.as_array())
        .into_iter()
        .flatten()
    {
        let Some(used) = limit.get("percent").and_then(|v| v.as_f64()) else {
            continue;
        };
        let kind = limit.get("kind").and_then(|v| v.as_str()).unwrap_or("");
        let scope_model = limit
            .get("scope")
            .and_then(|s| s.get("model"))
            .and_then(|m| m.get("display_name").or_else(|| m.get("id")))
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty());
        let (id, group, name, window) = match (kind, scope_model) {
            ("session", _) => (
                "claude-5h".to_string(),
                "Claude".to_string(),
                "5-Hour Window".to_string(),
                "5h",
            ),
            ("weekly_all", _) => (
                "claude-7d".to_string(),
                "Claude".to_string(),
                "7-Day Window".to_string(),
                "weekly",
            ),
            (_, Some(model)) => (
                format!("claude-7d-{}", model.to_ascii_lowercase().replace(' ', "-")),
                format!("Claude {model}"),
                format!("7-Day {model}"),
                "weekly",
            ),
            (other, None) => {
                let window = match limit.get("group").and_then(|v| v.as_str()) {
                    Some("session") => "5h",
                    _ => "weekly",
                };
                (
                    format!("claude-{}", other.replace('_', "-")),
                    "Claude".to_string(),
                    other.replace('_', " "),
                    window,
                )
            }
        };
        let used_pct = used.clamp(0.0, 100.0);
        buckets.push(QuotaBucket {
            id,
            group,
            name,
            window: window.to_string(),
            remaining_percent: 100.0 - used_pct,
            used_percent: used_pct,
            resets_at: parse_ts(limit.get("resets_at")),
            description: None,
            source: "claude-usage-command".to_string(),
        });
    }

    let extra_usage = rate_limits.get("extra_usage").and_then(|e| {
        if !e.get("is_enabled").and_then(|v| v.as_bool()).unwrap_or(false) {
            return None;
        }
        let limit = e.get("monthly_limit").and_then(|v| v.as_f64())?;
        let used = e.get("used_credits").and_then(|v| v.as_f64()).unwrap_or(0.0);
        Some(CreditBalance {
            remaining: (limit - used).max(0.0),
            total: Some(limit),
            unit: "USD".to_string(),
            unlimited: false,
            source: "claude-usage-command".to_string(),
            label: Some("Claude Extra Usage".to_string()),
        })
    });

    Some(ClaudeLiveSnapshot {
        captured_at: Utc::now().to_rfc3339(),
        account_id: account_id.to_string(),
        model: None,
        session_cost_usd: None,
        context_used_percent: None,
        buckets,
        extra_usage,
    })
}

/// Ingests JSON piped on stdin by Claude Code's official `statusLine` hook,
/// saves the latest rate limits for `account_id`, and returns a compact status line string.
pub fn ingest_statusline_json(account_id: &str, raw_json: &str) -> Result<String> {
    let val: Value = serde_json::from_str(raw_json)
        .context("Failed to parse Claude Code statusLine JSON from stdin")?;

    let snapshot = parse_statusline_payload(account_id, &val);
    // Claude Code sends the status line before the first API response, when it has no limits
    // yet. Keep the last reading rather than overwrite it with nothing.
    let has_previous_reading = fs::read_to_string(claude_live_path(account_id))
        .ok()
        .and_then(|raw| serde_json::from_str::<ClaudeLiveSnapshot>(&raw).ok())
        .map(|prev| !prev.buckets.is_empty())
        .unwrap_or(false);
    if !snapshot.buckets.is_empty() || !has_previous_reading {
        save_live_snapshot(&snapshot)?;
    }

    Ok(format_compact_statusline(&snapshot))
}

pub fn parse_statusline_payload(account_id: &str, val: &Value) -> ClaudeLiveSnapshot {
    let model = val
        .get("model")
        .and_then(|m| {
            m.get("display_name")
                .or_else(|| m.get("id"))
                .and_then(|v| v.as_str())
                .or_else(|| m.as_str())
        })
        .map(|s| s.to_string());

    let session_cost_usd = val.get("cost").and_then(|c| {
        c.as_f64()
            .or_else(|| c.get("total_cost_usd").and_then(|v| v.as_f64()))
    });

    let context_used_percent = val
        .get("context_window")
        .and_then(|cw| cw.get("used_percentage").and_then(|v| v.as_f64()));

    let mut buckets = Vec::new();
    if let Some(rl) = val.get("rate_limits") {
        let defs = [
            ("five_hour", "claude-5h", "Claude", "5-Hour Window", "5h"),
            ("seven_day", "claude-7d", "Claude", "7-Day Window", "weekly"),
            (
                "seven_day_sonnet",
                "claude-7d-sonnet",
                "Claude Sonnet",
                "7-Day Sonnet",
                "weekly",
            ),
            (
                "seven_day_opus",
                "claude-7d-opus",
                "Claude Opus",
                "7-Day Opus",
                "weekly",
            ),
        ];
        for (key, id, group, name, window) in defs {
            if let Some(node) = rl.get(key) {
                if node.is_null() {
                    continue;
                }
                let used = node
                    .get("used_percentage")
                    .or_else(|| node.get("utilization"))
                    .and_then(|v| v.as_f64());
                if let Some(u) = used {
                    let used_pct = u.clamp(0.0, 100.0);
                    let remaining_pct = (100.0 - used_pct).clamp(0.0, 100.0);
                    let resets_at = parse_ts(node.get("resets_at"));
                    buckets.push(QuotaBucket {
                        id: id.to_string(),
                        group: group.to_string(),
                        name: name.to_string(),
                        window: window.to_string(),
                        remaining_percent: remaining_pct,
                        used_percent: used_pct,
                        resets_at,
                        description: None,
                        source: "claude-statusline".to_string(),
                    });
                }
            }
        }
    }

    let extra_usage = val
        .get("extra_usage")
        .or_else(|| val.get("rate_limits").and_then(|r| r.get("extra_usage")))
        .and_then(|e| {
            let enabled = e.get("is_enabled").and_then(|v| v.as_bool()).unwrap_or(false);
            if !enabled {
                return None;
            }
            let limit = e.get("monthly_limit").and_then(|v| v.as_f64())?;
            let used = e.get("used_credits").and_then(|v| v.as_f64()).unwrap_or(0.0);
            Some(CreditBalance {
                remaining: (limit - used).max(0.0),
                total: Some(limit),
                unit: "USD".to_string(),
                unlimited: false,
                source: "claude-statusline".to_string(),
                label: Some("Claude Extra Usage".to_string()),
            })
        });

    ClaudeLiveSnapshot {
        captured_at: Utc::now().to_rfc3339(),
        account_id: account_id.to_string(),
        model,
        session_cost_usd,
        context_used_percent,
        buckets,
        extra_usage,
    }
}

fn format_compact_statusline(snap: &ClaudeLiveSnapshot) -> String {
    let mut parts = Vec::new();
    if let Some(ref m) = snap.model {
        parts.push(m.clone());
    }
    if let Some(ctx) = snap.context_used_percent {
        parts.push(format!("ctx {:.0}%", ctx));
    }
    for b in &snap.buckets {
        if b.id == "claude-5h" {
            parts.push(format!("5h {:.0}% left", b.remaining_percent));
        } else if b.id == "claude-7d" {
            parts.push(format!("7d {:.0}% left", b.remaining_percent));
        }
    }
    if parts.is_empty() {
        format!("drawdown:{}", snap.account_id)
    } else {
        parts.join(" · ")
    }
}

fn parse_ts(val: Option<&Value>) -> Option<String> {
    let v = val?;
    if let Some(secs) = v.as_i64() {
        let dt = if secs > 10_000_000_000 {
            Utc.timestamp_millis_opt(secs).single()?
        } else {
            Utc.timestamp_opt(secs, 0).single()?
        };
        return Some(dt.to_rfc3339());
    }
    if let Some(s) = v.as_str() {
        if !s.is_empty() {
            return Some(s.to_string());
        }
    }
    None
}

pub fn is_statusline_configured(claude_dir: &Path) -> bool {
    for fname in ["settings.local.json", "settings.json"] {
        let settings_path = claude_dir.join(fname);
        let Ok(raw) = fs::read_to_string(&settings_path) else {
            continue;
        };
        let Ok(val) = serde_json::from_str::<Value>(&raw) else {
            continue;
        };
        if val
            .get("statusLine")
            .and_then(|sl| sl.get("command"))
            .and_then(|c| c.as_str())
            .map_or(false, |cmd| {
                (cmd.contains("drawdown") || cmd.contains("tally")) && cmd.contains("claude-statusline")
            })
        {
            return true;
        }
    }
    false
}

/// Safely wires `drawdown ingest claude-statusline --account <id>` into `<claude_dir>/settings.local.json`
/// (if `settings.json` is symlinked, e.g. dotfiles) or `<claude_dir>/settings.json`,
/// preserving existing settings and optionally chaining any prior statusLine command.
pub fn install_statusline_hook(
    claude_dir: &Path,
    account_id: &str,
    drawdown_bin: &Path,
    dry_run: bool,
) -> Result<(PathBuf, String)> {
    let main_settings = claude_dir.join("settings.json");
    let main_is_symlink = fs::symlink_metadata(&main_settings)
        .map(|m| m.file_type().is_symlink())
        .unwrap_or(false);
    let settings_path = if main_is_symlink {
        claude_dir.join("settings.local.json")
    } else {
        main_settings
    };
    let mut root: Value = if settings_path.exists() {
        let raw = fs::read_to_string(&settings_path)
            .with_context(|| format!("Failed to read {}", settings_path.display()))?;
        serde_json::from_str(&raw)
            .with_context(|| format!("Failed to parse JSON in {}", settings_path.display()))?
    } else {
        serde_json::json!({})
    };

    let existing_cmd = root
        .get("statusLine")
        .and_then(|sl| sl.get("command"))
        .and_then(|c| c.as_str())
        .filter(|c| !((c.contains("drawdown") || c.contains("tally")) && c.contains("claude-statusline")))
        .map(|s| s.to_string());

    let mut command = format!(
        "{} ingest claude-statusline --account {}",
        shell_escape(&drawdown_bin.display().to_string()),
        shell_escape(account_id)
    );
    if let Some(prev) = existing_cmd {
        command.push_str(&format!(" --chain {}", shell_escape(&prev)));
    }

    if let Some(obj) = root.as_object_mut() {
        obj.insert(
            "statusLine".to_string(),
            serde_json::json!({
                "type": "command",
                "command": command
            }),
        );
    }

    if !dry_run {
        fs::create_dir_all(claude_dir)?;
        let tmp = settings_path.with_extension("json.tmp");
        fs::write(&tmp, format!("{}\n", serde_json::to_string_pretty(&root)?))?;
        fs::rename(&tmp, &settings_path)?;
    }

    Ok((settings_path, command))
}

fn shell_escape(s: &str) -> String {
    if s.chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '.' | '-' | '_' | ':'))
    {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', "'\\''"))
    }
}

/// ID of the stand-in account that carries default-profile usage drawdown cannot assign to a login.
pub const UNASSIGNED_ACCOUNT_ID: &str = "claude-unassigned";

/// One observed change of login in the default profile.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct LoginMark {
    ts: String,
    email: String,
}

fn login_timeline_path() -> PathBuf {
    data_dir().join("claude_default_logins.jsonl")
}

/// Email of the login currently signed in to Claude Code's default profile. Display metadata
/// only: this never touches the credential.
fn default_profile_email() -> Option<String> {
    let raw = fs::read_to_string(home_dir().join(".claude.json")).ok()?;
    let v: Value = serde_json::from_str(&raw).ok()?;
    v.get("oauthAccount")?
        .get("emailAddress")?
        .as_str()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
}

/// Appends the current default-profile login to the timeline when it differs from the last one
/// recorded, and returns the whole timeline, oldest first.
fn record_default_login(now: DateTime<Utc>) -> Vec<(DateTime<Utc>, String)> {
    let path = login_timeline_path();
    let mut timeline: Vec<(DateTime<Utc>, String)> = fs::read_to_string(&path)
        .unwrap_or_default()
        .lines()
        .filter_map(|l| serde_json::from_str::<LoginMark>(l).ok())
        .filter_map(|m| {
            let ts = DateTime::parse_from_rfc3339(&m.ts).ok()?.with_timezone(&Utc);
            Some((ts, m.email))
        })
        .collect();
    timeline.sort_by_key(|(ts, _)| *ts);

    if let Some(email) = default_profile_email() {
        if timeline.last().map(|(_, e)| e != &email).unwrap_or(true) {
            let mark = LoginMark {
                ts: now.to_rfc3339(),
                email: email.clone(),
            };
            if let Some(parent) = path.parent() {
                let _ = fs::create_dir_all(parent);
            }
            if let Ok(line) = serde_json::to_string(&mark) {
                use std::io::Write;
                if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(&path) {
                    let _ = writeln!(f, "{line}");
                }
            }
            timeline.push((now, email));
        }
    }
    timeline
}

/// Which login was active at `ts`, according to the timeline. None before the first mark.
fn login_at<'a>(timeline: &'a [(DateTime<Utc>, String)], ts: DateTime<Utc>) -> Option<&'a str> {
    timeline
        .iter()
        .rev()
        .find(|(t, _)| *t <= ts)
        .map(|(_, e)| e.as_str())
}

/// Emails a tracked account answers to: what its own profile reports, and what the user typed.
fn account_emails(snap: &AccountSnapshot) -> Vec<String> {
    emails_of([
        snap.detected_identity.as_deref(),
        snap.account.account_identifier.as_deref(),
    ])
}

fn emails_of<'a>(identities: impl IntoIterator<Item = Option<&'a str>>) -> Vec<String> {
    let mut out = Vec::new();
    for s in identities.into_iter().flatten() {
        // detected identities look like "name@example.com (Org name)"
        let email = s.split(" (").next().unwrap_or(s).trim().to_ascii_lowercase();
        if email.contains('@') && !out.contains(&email) {
            out.push(email);
        }
    }
    out
}

/// When no tracked Claude account owns the default profile outright, its session logs belong to
/// whichever subscription was logged in at the time. This assigns each turn to the tracked
/// account whose login was active when it ran, and gathers the rest (turns from before drawdown
/// started recording logins, or under a login drawdown does not track) into one stand-in account so
/// that totals stay true.
pub fn attribute_shared_profile(snapshots: &mut Vec<AccountSnapshot>) -> Option<ClaudeSharedProfile> {
    let claude_idx: Vec<usize> = snapshots
        .iter()
        .enumerate()
        .filter(|(_, s)| s.account.provider == Provider::Claude)
        .map(|(i, _)| i)
        .collect();
    if claude_idx.is_empty() {
        return None;
    }
    // An account pointed at the default profile already owns those logs.
    if claude_idx
        .iter()
        .any(|&i| resolve_claude_profile(&snapshots[i].account).1.is_none())
    {
        return None;
    }
    let projects_dir = home_dir().join(".claude").join("projects");
    if !projects_dir.exists() {
        return None;
    }

    let now = Utc::now();
    let timeline = record_default_login(now);
    let owners: Vec<(usize, Vec<String>)> = claude_idx
        .iter()
        .map(|&i| (i, account_emails(&snapshots[i])))
        .collect();
    let owner_of = |email: &str| -> Option<usize> {
        owners
            .iter()
            .find(|(_, emails)| emails.iter().any(|e| e == email))
            .map(|(i, _)| *i)
    };

    let split = split_shared_with_ledger(&projects_dir, &timeline, &owner_of, snapshots)
        .unwrap_or_else(|| split_shared_directly(&projects_dir, &timeline, &owner_of, snapshots));
    for (i, usage) in split.assigned {
        snapshots[i].usage = usage;
    }

    let active_identity = timeline.last().map(|(_, e)| e.clone());
    let active_account_id = active_identity
        .as_deref()
        .and_then(owner_of)
        .map(|i| snapshots[i].account.id.clone());
    let tracking_since = timeline.first().map(|(ts, _)| ts.to_rfc3339());

    let mut unassigned_account_id = None;
    if let Some(usage) = split.unassigned {
        let mut account = snapshots[claude_idx[0]].account.clone();
        account.id = UNASSIGNED_ACCOUNT_ID.to_string();
        account.label = "Unassigned Claude usage".to_string();
        account.account_identifier = None;
        account.plan = String::new();
        account.monthly_cost_usd = 0.0;
        account.renewal_day = None;
        account.payment_method = None;
        account.manual_credits = None;
        account.profile_dir = None;
        account.env.clear();
        let since = tracking_since
            .as_deref()
            .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
            .map(|t| t.format("%b %-d").to_string())
            .unwrap_or_else(|| "now".to_string());
        snapshots.push(AccountSnapshot {
            account,
            collected_at: now.to_rfc3339(),
            auth_status: AuthStatus::LocalOnly,
            detected_plan: None,
            detected_monthly_cost_usd: None,
            detected_renewal_day: None,
            effective_monthly_cost_usd: 0.0,
            cost_is_auto: false,
            detected_identity: None,
            buckets: Vec::new(),
            credits: Vec::new(),
            usage,
            token_spend: Default::default(),
            quota_updated_at: None,
            hint: Some(format!(
                "Sessions in {} from before drawdown began recording which login was active ({since}), or run under a login drawdown does not track. The session logs do not say which subscription they used.",
                projects_dir.display()
            )),
            warnings: Vec::new(),
            reported: None,
        });
        unassigned_account_id = Some(UNASSIGNED_ACCOUNT_ID.to_string());
    }

    Some(ClaudeSharedProfile {
        path: projects_dir.display().to_string(),
        active_account_id,
        active_identity,
        tracking_since,
        unassigned_account_id,
    })
}

/// The shared profile's usage divided between the accounts whose login ran it. `assigned`
/// already includes what each of those accounts logged in its own profile; accounts with no
/// shared turns in the reporting window are left out, as is `unassigned` when it is empty.
struct SharedSplit {
    assigned: Vec<(usize, UsageSummary)>,
    unassigned: Option<UsageSummary>,
}

/// The split without the ledger: every turn in the shared logs is read and assigned one by one.
fn split_shared_directly(
    projects_dir: &Path,
    timeline: &[(DateTime<Utc>, String)],
    owner_of: &dyn Fn(&str) -> Option<usize>,
    snapshots: &[AccountSnapshot],
) -> SharedSplit {
    let (turns, source) = scan_turns(projects_dir);
    let mut assigned: HashMap<usize, Vec<TurnRecord>> = HashMap::new();
    let mut unassigned: Vec<TurnRecord> = Vec::new();
    for turn in turns {
        match login_at(timeline, turn.ts).and_then(owner_of) {
            Some(i) => assigned.entry(i).or_default().push(turn),
            None => unassigned.push(turn),
        }
    }

    let mut out = Vec::new();
    for (i, mut shared_turns) in assigned {
        // Add whatever this account logged in its own isolated profile.
        let own_dir = resolve_claude_dir(&snapshots[i].account).join("projects");
        let (own_turns, own_source) = scan_turns(&own_dir);
        shared_turns.extend(own_turns);
        let mut usage = summarize_turns(&shared_turns);
        usage.source = match own_source {
            Some(own) => Some(format!("{own} and {}", projects_dir.display())),
            None => source.clone(),
        };
        out.push((i, usage));
    }
    let unassigned = (!unassigned.is_empty()).then(|| {
        let mut usage = summarize_turns(&unassigned);
        usage.source = source.clone();
        usage
    });
    SharedSplit {
        assigned: out,
        unassigned,
    }
}

/// The same split read from the ledger: the shared logs are cut at each change of login and
/// each stretch is summed for the account that was signed in. None when the ledger is off or
/// cannot be used.
fn split_shared_with_ledger(
    projects_dir: &Path,
    timeline: &[(DateTime<Utc>, String)],
    owner_of: &dyn Fn(&str) -> Option<usize>,
    snapshots: &[AccountSnapshot],
) -> Option<SharedSplit> {
    if !crate::ledger::enabled() {
        return None;
    }
    let mut owners: Vec<usize> = Vec::new();
    let mut groups: Vec<Vec<TimeRange>> = Vec::new();
    let mut unowned: Vec<TimeRange> = Vec::new();
    for (range, email) in crate::ledger::login_ranges(timeline) {
        match email.and_then(owner_of) {
            Some(i) => {
                let at = match owners.iter().position(|&o| o == i) {
                    Some(at) => at,
                    None => {
                        owners.push(i);
                        groups.push(Vec::new());
                        owners.len() - 1
                    }
                };
                groups[at].push(range);
            }
            None => unowned.push(range),
        }
    }
    groups.push(unowned);
    let (usages, recent) = crate::ledger::split_usage(Provider::Claude, projects_dir, &groups)?;
    let source = recent.then(|| projects_dir.display().to_string());
    let mut usages = usages.into_iter();

    let mut assigned = Vec::new();
    for &i in &owners {
        let mut usage = usages.next()?;
        if !crate::ledger::has_turns(&usage) {
            continue;
        }
        let own_dir = resolve_claude_dir(&snapshots[i].account).join("projects");
        let own = crate::ledger::root_usage(Provider::Claude, &own_dir)?;
        crate::ledger::merge_usage(&mut usage, &own);
        usage.source = match own.source {
            Some(own) => Some(format!("{own} and {}", projects_dir.display())),
            None => source.clone(),
        };
        assigned.push((i, usage));
    }
    let unassigned = usages
        .next()
        .filter(crate::ledger::has_turns)
        .map(|mut usage| {
            usage.source = source.clone();
            usage
        });
    Some(SharedSplit {
        assigned,
        unassigned,
    })
}

/// A tracked Claude account as the shared-profile split sees it.
struct ProfileOwner {
    id: String,
    label: String,
    emails: Vec<String>,
    /// Whether the account points at the default profile itself
    owns_default: bool,
}

/// The default profile's logs cut at each change of login, each stretch tagged with the account
/// that was signed in, for the ledger's per-project and per-session view. The same rule as
/// `attribute_shared_profile`; empty when no profile is shared.
pub(crate) fn shared_profile_segments(snapshots: &[AccountSnapshot]) -> Vec<Segment> {
    let claude: Vec<ProfileOwner> = snapshots
        .iter()
        .filter(|s| s.account.provider == Provider::Claude && s.account.id != UNASSIGNED_ACCOUNT_ID)
        .map(|s| ProfileOwner {
            id: s.account.id.clone(),
            label: s.account.label.clone(),
            emails: account_emails(s),
            owns_default: resolve_claude_profile(&s.account).1.is_none(),
        })
        .collect();
    shared_segments(&claude)
}

/// The same from the config alone: each account's email comes from its profile's
/// `.claude.json` (display metadata, never the credential) and what the user typed.
pub(crate) fn shared_profile_segments_for_config(accounts: &[&AccountConfig]) -> Vec<Segment> {
    let claude: Vec<ProfileOwner> = accounts
        .iter()
        .filter(|a| a.provider == Provider::Claude)
        .map(|a| {
            let (dir, explicit) = resolve_claude_profile(a);
            let meta = read_claude_profile_identity(&dir, explicit.is_some());
            ProfileOwner {
                id: a.id.clone(),
                label: a.label.clone(),
                emails: emails_of([meta.identity.as_deref(), a.account_identifier.as_deref()]),
                owns_default: explicit.is_none(),
            }
        })
        .collect();
    shared_segments(&claude)
}

fn shared_segments(claude: &[ProfileOwner]) -> Vec<Segment> {
    if claude.is_empty() || claude.iter().any(|c| c.owns_default) {
        return Vec::new();
    }
    let projects_dir = home_dir().join(".claude").join("projects");
    if !projects_dir.exists() {
        return Vec::new();
    }
    let timeline = record_default_login(Utc::now());
    crate::ledger::login_ranges(&timeline)
        .into_iter()
        .map(|(range, email)| {
            let owner = email.and_then(|e| claude.iter().find(|c| c.emails.iter().any(|x| x == e)));
            Segment {
                provider: Provider::Claude,
                root: projects_dir.clone(),
                range,
                account_id: owner.map_or_else(|| UNASSIGNED_ACCOUNT_ID.to_string(), |o| o.id.clone()),
                account_label: owner
                    .map_or_else(|| "Unassigned Claude usage".to_string(), |o| o.label.clone()),
                price: None,
            }
        })
        .collect()
}

pub(crate) struct TurnRecord {
    pub ts: DateTime<Utc>,
    pub model: String,
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    /// Thinking tokens, already counted inside `output`.
    pub reasoning: u64,
    /// The part of `cache_write` written with a one-hour lifetime, which costs 2x input
    /// rather than the 1.25x of a five-minute write.
    pub cache_write_1h: u64,
}

/// Scans `<claude_dir>/projects/**/*.jsonl` (modified in last 31 days), deduplicating
/// streamed assistant chunks by message ID so token counts are accurate. The direct scan, used
/// when the usage ledger is off; the ledger reads lines by the same rules.
pub(crate) fn scan_claude_projects(projects_dir: &Path) -> UsageSummary {
    let (turns, source) = scan_turns(projects_dir);
    let mut summary = summarize_turns(&turns);
    summary.source = source;
    summary
}

/// Reads every assistant turn logged under `projects_dir` in the reporting window, deduplicated
/// by message ID. Also returns the directory as a source label when any log file was found.
fn scan_turns(projects_dir: &Path) -> (Vec<TurnRecord>, Option<String>) {
    if !projects_dir.exists() {
        return (Vec::new(), None);
    }

    let now = crate::ledger::reading_time();
    let cutoff_30d = now - ChronoDuration::days(30);
    let month_start = now
        .date_naive()
        .with_day(1)
        .and_then(|d| d.and_hms_opt(0, 0, 0))
        .map(|d| d.and_utc())
        .unwrap_or(cutoff_30d);
    let mtime_cutoff = SystemTime::now()
        .checked_sub(Duration::from_secs(31 * 86_400))
        .unwrap_or(SystemTime::UNIX_EPOCH);

    let mut files = Vec::new();
    collect_jsonl_files(projects_dir, mtime_cutoff, &mut files);
    let source = if files.is_empty() {
        None
    } else {
        Some(projects_dir.display().to_string())
    };

    let mut dedup: HashMap<String, TurnRecord> = HashMap::new();
    let mut fallback_idx = 0usize;

    for path in files {
        let Ok(file) = File::open(&path) else {
            continue;
        };
        let reader = BufReader::new(file);
        for line in reader.lines().map_while(Result::ok) {
            if !line.contains("\"usage\"") {
                continue;
            }
            let Ok(v) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            let Some(msg) = v.get("message") else {
                continue;
            };
            let Some(usage) = msg.get("usage") else {
                continue;
            };
            let Some(ts) = v
                .get("timestamp")
                .and_then(|t| t.as_str())
                .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
                .map(|dt| dt.with_timezone(&Utc))
            else {
                continue;
            };
            if ts < cutoff_30d && ts < month_start {
                continue;
            }

            let input = usage
                .get("input_tokens")
                .and_then(|x| x.as_u64())
                .unwrap_or(0);
            let output = usage
                .get("output_tokens")
                .and_then(|x| x.as_u64())
                .unwrap_or(0);
            let cache_read = usage
                .get("cache_read_input_tokens")
                .and_then(|x| x.as_u64())
                .unwrap_or(0);
            let cache_write = usage
                .get("cache_creation_input_tokens")
                .and_then(|x| x.as_u64())
                .unwrap_or(0);
            let cache_write_1h = usage
                .get("cache_creation")
                .and_then(|c| c.get("ephemeral_1h_input_tokens"))
                .and_then(|x| x.as_u64())
                .unwrap_or(0);

            if input == 0 && output == 0 && cache_read == 0 && cache_write == 0 {
                continue;
            }

            let model = msg
                .get("model")
                .and_then(|m| m.as_str())
                .unwrap_or("claude-sonnet")
                .to_string();

            let key = msg
                .get("id")
                .and_then(|id| id.as_str())
                .or_else(|| v.get("requestId").and_then(|id| id.as_str()))
                .map(|s| s.to_string())
                .unwrap_or_else(|| {
                    fallback_idx += 1;
                    format!("anon-{fallback_idx}")
                });

            let rec = TurnRecord {
                ts,
                model,
                input,
                output,
                cache_read,
                cache_write,
                reasoning: 0,
                cache_write_1h,
            };

            dedup
                .entry(key)
                .and_modify(|existing| {
                    if rec.output >= existing.output {
                        *existing = TurnRecord {
                            ts: rec.ts,
                            model: rec.model.clone(),
                            input: rec.input,
                            output: rec.output,
                            cache_read: rec.cache_read,
                            cache_write: rec.cache_write,
                            reasoning: rec.reasoning,
                            cache_write_1h: rec.cache_write_1h,
                        };
                    }
                })
                .or_insert(rec);
        }
    }

    (dedup.into_values().collect(), source)
}

/// Rolls turns up into the today / 7-day / month-to-date / 30-day figures the report carries.
pub(crate) fn summarize_turns(turns: &[TurnRecord]) -> UsageSummary {
    let mut summary = UsageSummary::default();
    let as_of = crate::ledger::as_of();
    let now = as_of.unwrap_or_else(Utc::now);
    let cutoff_30d = now - ChronoDuration::days(30);
    let cutoff_7d = now - ChronoDuration::days(7);
    let today_start = now
        .date_naive()
        .and_hms_opt(0, 0, 0)
        .map(|d| d.and_utc())
        .unwrap_or(cutoff_7d);
    let month_start = now
        .date_naive()
        .with_day(1)
        .and_then(|d| d.and_hms_opt(0, 0, 0))
        .map(|d| d.and_utc())
        .unwrap_or(cutoff_30d);

    for rec in turns {
        if as_of.is_some_and(|t| rec.ts > t) {
            continue;
        }
        let price = lookup_price(&rec.model);
        let usd = price.estimate_usd(rec.input, rec.output, rec.cache_read, rec.cache_write)
            + rec.cache_write_1h.min(rec.cache_write) as f64 * price.input_per_mtok * 0.75
                / 1_000_000.0;
        if rec.ts >= cutoff_30d {
            summary
                .last_30d
                .add_turn(rec.input, rec.output, rec.cache_read, rec.cache_write, rec.reasoning, usd);
            summary
                .by_model_30d
                .entry(rec.model.clone())
                .or_default()
                .add_turn(rec.input, rec.output, rec.cache_read, rec.cache_write, rec.reasoning, usd);
            let day_key = rec.ts.format("%Y-%m-%d").to_string();
            summary
                .by_day_30d
                .entry(day_key)
                .or_default()
                .add_turn(rec.input, rec.output, rec.cache_read, rec.cache_write, rec.reasoning, usd);
        }
        if rec.ts >= month_start {
            summary
                .month_to_date
                .add_turn(rec.input, rec.output, rec.cache_read, rec.cache_write, rec.reasoning, usd);
        }
        if rec.ts >= cutoff_7d {
            summary
                .last_7d
                .add_turn(rec.input, rec.output, rec.cache_read, rec.cache_write, rec.reasoning, usd);
        }
        if rec.ts >= today_start {
            summary
                .today
                .add_turn(rec.input, rec.output, rec.cache_read, rec.cache_write, rec.reasoning, usd);
        }
    }

    summary
}

fn collect_jsonl_files(dir: &Path, mtime_cutoff: SystemTime, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_jsonl_files(&path, mtime_cutoff, out);
        } else if path.extension().and_then(|s| s.to_str()) == Some("jsonl") {
            let keep = entry
                .metadata()
                .ok()
                .and_then(|m| m.modified().ok())
                .map_or(true, |mt| mt >= mtime_cutoff);
            if keep {
                out.push(path);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_usage_report_from_print_mode_stream() {
        let stream = r#"{"type":"system","subtype":"init"}
{"type":"assistant","usage_report":{"rate_limits":{"limits":[{"kind":"session","group":"session","percent":42,"resets_at":"2026-12-09T21:00:00+00:00","scope":null,"severity":"normal","is_active":true},{"kind":"weekly_all","group":"weekly","percent":5,"resets_at":"2026-12-15T19:00:00.170147+00:00","scope":null,"severity":"normal","is_active":false},{"kind":"weekly_scoped","group":"weekly","percent":9,"resets_at":"2026-12-15T19:00:00.170303+00:00","scope":{"model":{"display_name":"Fable"},"surface":null},"severity":"normal","is_active":true}],"extra_usage":{"is_enabled":false,"monthly_limit":null,"used_credits":null,"utilization":null,"currency":null}},"session":{}}}
{"type":"result","subtype":"success","num_turns":0}"#;
        let snap = parse_usage_report_stream("claude-2", stream).expect("usage report");
        assert_eq!(snap.buckets.len(), 3);
        assert_eq!(snap.buckets[0].id, "claude-5h");
        assert_eq!(snap.buckets[0].window, "5h");
        assert!((snap.buckets[0].remaining_percent - 58.0).abs() < 1e-9);
        assert_eq!(snap.buckets[1].id, "claude-7d");
        assert!((snap.buckets[1].used_percent - 5.0).abs() < 1e-9);
        assert_eq!(snap.buckets[2].id, "claude-7d-fable");
        assert_eq!(snap.buckets[2].group, "Claude Fable");
        assert_eq!(snap.buckets[2].window, "weekly");
        assert!(snap.extra_usage.is_none());
    }

    #[test]
    fn assigns_turns_to_the_login_active_at_the_time() {
        let t = |h: u32| Utc.with_ymd_and_hms(2026, 12, 9, h, 0, 0).unwrap();
        let timeline = vec![
            (t(10), "a@example.com".to_string()),
            (t(14), "b@example.com".to_string()),
        ];
        assert_eq!(login_at(&timeline, t(9)), None);
        assert_eq!(login_at(&timeline, t(10)), Some("a@example.com"));
        assert_eq!(login_at(&timeline, t(13)), Some("a@example.com"));
        assert_eq!(login_at(&timeline, t(20)), Some("b@example.com"));
    }

    #[test]
    fn usage_report_without_limits_is_none() {
        let stream = r#"{"type":"assistant","usage_report":{"rate_limits":null,"session":{}}}"#;
        assert!(parse_usage_report_stream("claude-2", stream).is_none());
        assert!(parse_usage_report_stream("claude-2", "not json").is_none());
    }

    #[test]
    fn parses_claude_statusline_payload() {
        let payload: Value = serde_json::from_str(
            r#"{
              "model": { "display_name": "Claude Opus 4.6" },
              "context_window": { "used_percentage": 18.4 },
              "cost": 0.14,
              "rate_limits": {
                "five_hour": { "used_percentage": 23.5, "resets_at": 1796850000 },
                "seven_day": { "used_percentage": 41.2, "resets_at": 1797200000 }
              }
            }"#,
        )
        .unwrap();

        let snap = parse_statusline_payload("claude-default", &payload);
        assert_eq!(snap.model.as_deref(), Some("Claude Opus 4.6"));
        assert_eq!(snap.buckets.len(), 2);
        assert!((snap.buckets[0].remaining_percent - 76.5).abs() < 0.01);
        assert!((snap.buckets[1].remaining_percent - 58.8).abs() < 0.01);
        let line = format_compact_statusline(&snap);
        assert!(line.contains("5h 76% left") || line.contains("5h 77% left"));
    }

    #[test]
    fn parses_claude_auth_status_json() {
        let raw = r#"{"authMethod":"claude.ai","configDirectory":"/Users/u/.claude-work","loggedIn":true,"email":"work@example.com","subscriptionType":"max"}"#;
        let probe = parse_claude_auth_status_json(raw).unwrap();
        assert!(probe.logged_in);
        assert_eq!(probe.identity.as_deref(), Some("work@example.com"));
        assert_eq!(probe.plan.as_deref(), Some("max"));
    }
}
