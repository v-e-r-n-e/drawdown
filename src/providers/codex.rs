use crate::config::{expand_tilde, home_dir};
use crate::model::{
    AccountConfig, AccountSnapshot, AuthStatus, CreditBalance, QuotaBucket, UsageSummary,
};
use crate::pricing::lookup_price;
use crate::providers::resolve_binary;
use chrono::{DateTime, Datelike, Duration as ChronoDuration, TimeZone, Utc};
use serde_json::Value;
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, SystemTime};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader as TokioBufReader};
use tokio::process::Command;

pub fn resolve_codex_home(account: &AccountConfig) -> PathBuf {
    if let Some(dir) = &account.profile_dir {
        return expand_tilde(dir);
    }
    if let Some(dir) = account.env.get("CODEX_HOME") {
        return expand_tilde(dir);
    }
    if let Ok(env_home) = std::env::var("CODEX_HOME") {
        if !env_home.trim().is_empty() {
            return expand_tilde(&env_home);
        }
    }
    home_dir().join(".codex")
}

pub async fn collect(account: &AccountConfig) -> AccountSnapshot {
    let now = Utc::now().to_rfc3339();
    let codex_home = resolve_codex_home(account);
    let mut credits: Vec<CreditBalance> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();

    if let Some(mc) = &account.manual_credits {
        credits.push(mc.clone());
    }

    // 1. Count local Codex session JSONL logs (exact tokens & fallback rate_limits) through the
    // usage ledger, or scan them directly when it is off or cannot be opened.
    let sessions_dir = codex_home.join("sessions");
    let local_scan = scan_codex_with_ledger(&sessions_dir)
        .unwrap_or_else(|| scan_codex_sessions(&sessions_dir));

    // 2. Try live OAuth query via official `codex app-server` JSON-RPC
    let bin = resolve_binary("codex", account.cli_path.as_deref());
    let auth_file_exists = codex_home.join("auth.json").exists();

    let mut buckets: Vec<QuotaBucket> = Vec::new();
    let mut detected_plan: Option<String> = None;
    let mut detected_identity: Option<String> = None;
    let mut quota_updated_at: Option<String> = None;
    let mut live_rpc_ok = false;

    if let Some(ref codex_bin) = bin {
        match query_codex_app_server(codex_bin, &codex_home, account).await {
            Ok(rpc) => {
                if !rpc.buckets.is_empty() {
                    buckets = rpc.buckets;
                    live_rpc_ok = true;
                    quota_updated_at = Some(now.clone());
                }
                if let Some(c) = rpc.credits {
                    credits.insert(0, c);
                }
                detected_plan = rpc.plan;
                detected_identity = rpc.identity;
            }
            Err(err) => {
                warnings.push(format!("`codex app-server` RPC unavailable: {err}"));
            }
        }
    }

    // Fallback to latest rate_limits observed in local session logs
    if buckets.is_empty() && !local_scan.latest_buckets.is_empty() {
        buckets = local_scan.latest_buckets;
        quota_updated_at = local_scan.latest_quota_ts;
        if let Some(c) = local_scan.latest_credits {
            if credits.iter().all(|existing| existing.source != "codex-app-server") {
                credits.insert(0, c);
            }
        }
    }

    let has_local_usage = local_scan.usage.last_30d.total_tokens > 0;

    let (auth_status, hint) = if live_rpc_ok {
        (AuthStatus::LiveOauth, None)
    } else if !buckets.is_empty() {
        (
            AuthStatus::LocalAndHook,
            Some("Showing latest rate limits from Codex session logs. Run `codex login` for live RPC polling.".to_string()),
        )
    } else if has_local_usage {
        (
            AuthStatus::LocalOnly,
            Some("Local token logs loaded. Sign in via `codex login` so `drawdown` can query live rate limits via `codex app-server`.".to_string()),
        )
    } else if bin.is_none() && !codex_home.exists() {
        (
            AuthStatus::NotInstalled,
            Some("Install OpenAI Codex CLI (`npm i -g @openai/codex`) and run `codex login` to sign in via OAuth.".to_string()),
        )
    } else if !auth_file_exists {
        let profile_hint = if account.profile_dir.is_some() {
            format!("CODEX_HOME={} codex login", codex_home.display())
        } else {
            "codex login".to_string()
        };
        (
            AuthStatus::NeedsAuth,
            Some(format!("Run `{profile_hint}` to authenticate via OpenAI OAuth.")),
        )
    } else {
        (
            AuthStatus::Error,
            Some("Codex auth exists, but neither `codex app-server` nor recent session logs returned quota data.".to_string()),
        )
    };

    let detected_monthly_cost_usd = detected_plan
        .as_deref()
        .and_then(|p| crate::pricing::infer_monthly_price(crate::model::Provider::Codex, p));

    AccountSnapshot {
        account: account.clone(),
        collected_at: now,
        auth_status,
        detected_plan,
        detected_monthly_cost_usd,
        detected_renewal_day: None,
        effective_monthly_cost_usd: 0.0,
        cost_is_auto: false,
        detected_identity: detected_identity.or_else(|| account.account_identifier.clone()),
        buckets,
        credits,
        usage: local_scan.usage,
        token_spend: Default::default(),
        quota_updated_at,
        hint,
        warnings,
        reported: None,
    }
}

struct CodexRpcResult {
    buckets: Vec<QuotaBucket>,
    credits: Option<CreditBalance>,
    plan: Option<String>,
    identity: Option<String>,
}

async fn query_codex_app_server(
    bin: &Path,
    codex_home: &Path,
    account: &AccountConfig,
) -> anyhow::Result<CodexRpcResult> {
    let mut cmd = Command::new(bin);
    cmd.arg("app-server")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .env("CODEX_HOME", codex_home);
    for (k, v) in &account.env {
        cmd.env(k, v);
    }

    let mut child = cmd.spawn()?;
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| anyhow::anyhow!("Failed to open stdin for codex app-server"))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| anyhow::anyhow!("Failed to open stdout for codex app-server"))?;

    let requests = concat!(
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"clientInfo":{"name":"drawdown","version":"0.1.0"}}}"#,
        "\n",
        r#"{"jsonrpc":"2.0","method":"initialized","params":{}}"#,
        "\n",
        r#"{"jsonrpc":"2.0","id":2,"method":"account/rateLimits/read","params":{}}"#,
        "\n",
        r#"{"jsonrpc":"2.0","id":3,"method":"account/read","params":{}}"#,
        "\n"
    );

    stdin.write_all(requests.as_bytes()).await?;
    stdin.flush().await?;

    let mut reader = TokioBufReader::new(stdout).lines();
    let mut rate_limits_result: Option<Value> = None;
    let mut account_result: Option<Value> = None;

    let read_fut = async {
        while let Ok(Some(line)) = reader.next_line().await {
            let Ok(msg) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            match msg.get("id").and_then(|v| v.as_i64()) {
                Some(2) => {
                    if let Some(res) = msg.get("result") {
                        rate_limits_result = Some(res.clone());
                    } else if let Some(err) = msg.get("error") {
                        return Err(anyhow::anyhow!("rateLimits error: {err}"));
                    }
                }
                Some(3) => {
                    if let Some(res) = msg.get("result") {
                        account_result = Some(res.clone());
                    }
                    // id=3 is the last request we sent
                    if rate_limits_result.is_some() {
                        break;
                    }
                }
                _ => {}
            }
            if rate_limits_result.is_some() && account_result.is_some() {
                break;
            }
        }
        Ok(())
    };

    let _ = tokio::time::timeout(Duration::from_secs(10), read_fut).await;
    let _ = child.kill().await;
    let _ = child.wait().await;

    let rl = rate_limits_result
        .ok_or_else(|| anyhow::anyhow!("No response to account/rateLimits/read"))?;

    let (buckets, credits, rl_plan) = parse_codex_rate_limits_value(&rl, "codex-app-server");
    let mut plan = rl_plan;
    let mut identity = None;

    if let Some(acc_val) = account_result {
        let acc_node = acc_val.get("account").unwrap_or(&acc_val);
        if plan.is_none() {
            plan = acc_node
                .get("planType")
                .or_else(|| acc_node.get("plan_type"))
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
        }
        identity = acc_node
            .get("email")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());
    }

    Ok(CodexRpcResult {
        buckets,
        credits,
        plan,
        identity,
    })
}

/// Parses either `codex app-server` camelCase payloads or session-log snake_case payloads.
pub fn parse_codex_rate_limits_value(
    val: &Value,
    source: &str,
) -> (Vec<QuotaBucket>, Option<CreditBalance>, Option<String>) {
    let root = val
        .get("rateLimits")
        .or_else(|| val.get("rate_limits"))
        .or_else(|| val.get("rate_limit"))
        .unwrap_or(val);

    let mut buckets = Vec::new();
    let plan = root
        .get("planType")
        .or_else(|| root.get("plan_type"))
        .or_else(|| val.get("planType"))
        .or_else(|| val.get("plan_type"))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());

    if let Some(primary) = root.get("primary").or_else(|| root.get("primary_window")) {
        if let Some(b) = parse_codex_window(primary, "codex-primary", "Codex", "Primary Limit", source)
        {
            buckets.push(b);
        }
    }
    if let Some(secondary) = root
        .get("secondary")
        .or_else(|| root.get("secondary_window"))
    {
        if let Some(b) =
            parse_codex_window(secondary, "codex-secondary", "Codex", "Weekly Limit", source)
        {
            buckets.push(b);
        }
    }

    // Additional model-specific rate limits (e.g. Codex Spark)
    if let Some(additional) = val
        .get("additionalRateLimits")
        .or_else(|| val.get("additional_rate_limits"))
        .or_else(|| root.get("additionalRateLimits"))
        .and_then(|v| v.as_array())
    {
        for (idx, item) in additional.iter().enumerate() {
            let group = item
                .get("title")
                .or_else(|| item.get("limitName"))
                .or_else(|| item.get("id"))
                .and_then(|v| v.as_str())
                .unwrap_or("Additional Limit")
                .to_string();
            let id_prefix = item
                .get("id")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
                .unwrap_or_else(|| format!("extra-{idx}"));

            if let Some(pw) = item.get("primary").or_else(|| item.get("primary_window")) {
                if let Some(b) = parse_codex_window(
                    pw,
                    &format!("{id_prefix}-primary"),
                    &group,
                    "Primary Limit",
                    source,
                ) {
                    buckets.push(b);
                }
            }
            if let Some(sw) = item.get("secondary").or_else(|| item.get("secondary_window")) {
                if let Some(b) = parse_codex_window(
                    sw,
                    &format!("{id_prefix}-secondary"),
                    &group,
                    "Secondary Limit",
                    source,
                ) {
                    buckets.push(b);
                }
            }
        }
    }

    // Credits object
    let credits = root
        .get("credits")
        .or_else(|| val.get("credits"))
        .and_then(|c| {
            let has_credits = c
                .get("hasCredits")
                .or_else(|| c.get("has_credits"))
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let unlimited = c
                .get("unlimited")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let balance_val = c.get("balance").and_then(|v| {
                v.as_f64()
                    .or_else(|| v.as_str().and_then(|s| s.parse::<f64>().ok()))
            });
            if has_credits || unlimited || balance_val.is_some() {
                Some(CreditBalance {
                    remaining: balance_val.unwrap_or(0.0),
                    total: None,
                    unit: "credits".to_string(),
                    unlimited,
                    source: source.to_string(),
                    label: Some("Codex Credits".to_string()),
                })
            } else {
                None
            }
        });

    (buckets, credits, plan)
}

fn parse_codex_window(
    node: &Value,
    id: &str,
    group: &str,
    default_name: &str,
    source: &str,
) -> Option<QuotaBucket> {
    if node.is_null() {
        return None;
    }
    let used = node
        .get("usedPercent")
        .or_else(|| node.get("used_percent"))
        .and_then(|v| v.as_f64())?;
    let used = used.clamp(0.0, 100.0);
    let remaining = (100.0 - used).clamp(0.0, 100.0);

    let window_mins = node
        .get("windowDurationMins")
        .or_else(|| node.get("window_minutes"))
        .and_then(|v| v.as_i64())
        .or_else(|| {
            node.get("limit_window_seconds")
                .and_then(|v| v.as_i64())
                .map(|s| s / 60)
        });

    let (window, name) = match window_mins {
        Some(m) if m <= 360 => ("5h".to_string(), "5-Hour Window".to_string()),
        Some(m) if m <= 1500 => ("daily".to_string(), "Daily Window".to_string()),
        Some(m) if m >= 9000 => ("weekly".to_string(), "Weekly Window".to_string()),
        Some(m) => (format!("{m}m"), default_name.to_string()),
        None => ("rolling".to_string(), default_name.to_string()),
    };

    let resets_at = parse_timestamp_field(
        node.get("resetsAt")
            .or_else(|| node.get("resets_at"))
            .or_else(|| node.get("reset_at")),
    );

    Some(QuotaBucket {
        id: id.to_string(),
        group: group.to_string(),
        name,
        window,
        remaining_percent: remaining,
        used_percent: used,
        resets_at,
        description: None,
        source: source.to_string(),
    })
}

fn parse_timestamp_field(val: Option<&Value>) -> Option<String> {
    let v = val?;
    if let Some(secs) = v.as_i64() {
        // Handle milliseconds vs seconds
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

struct CodexLocalScan {
    usage: UsageSummary,
    latest_buckets: Vec<QuotaBucket>,
    latest_credits: Option<CreditBalance>,
    latest_quota_ts: Option<String>,
}

fn scan_codex_with_ledger(sessions_dir: &Path) -> Option<CodexLocalScan> {
    let (usage, limits) = crate::ledger::codex_usage(sessions_dir)?;
    let (latest_buckets, latest_credits, latest_quota_ts) = match limits {
        Some(l) => (l.buckets, l.credits, Some(l.at)),
        None => (Vec::new(), None, None),
    };
    Some(CodexLocalScan {
        usage,
        latest_buckets,
        latest_credits,
        latest_quota_ts,
    })
}

/// The direct scan's usage alone, for timing it against the ledger.
pub(crate) fn scan_sessions_direct(sessions_dir: &Path) -> UsageSummary {
    scan_codex_sessions(sessions_dir).usage
}

/// The direct scan, used when the usage ledger is off; the ledger reads lines by the same rules.
fn scan_codex_sessions(sessions_dir: &Path) -> CodexLocalScan {
    let mut out = CodexLocalScan {
        usage: UsageSummary::default(),
        latest_buckets: Vec::new(),
        latest_credits: None,
        latest_quota_ts: None,
    };

    if !sessions_dir.exists() {
        return out;
    }

    let as_of = crate::ledger::as_of();
    let now = as_of.unwrap_or_else(Utc::now);
    let cutoff_30d = now - ChronoDuration::days(30);
    let cutoff_7d = now - ChronoDuration::days(7);
    let today_start = now.date_naive().and_hms_opt(0, 0, 0).map(|d| d.and_utc()).unwrap_or(cutoff_7d);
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
    collect_jsonl_files(sessions_dir, mtime_cutoff, &mut files);

    if !files.is_empty() {
        out.usage.source = Some(sessions_dir.display().to_string());
    }

    let mut freshest_rl_ts: Option<DateTime<Utc>> = None;

    for path in files {
        let Ok(file) = File::open(&path) else {
            continue;
        };
        let reader = BufReader::new(file);
        let mut current_model = "gpt-5-codex".to_string();
        let mut prev_total_in = 0u64;
        let mut prev_total_cached = 0u64;
        let mut prev_total_out = 0u64;
        let mut prev_total_reasoning = 0u64;

        for line in reader.lines().map_while(Result::ok) {
            if !line.contains("token_count")
                && !line.contains("rate_limits")
                && !line.contains("turn_context")
                && !line.contains("session_meta")
            {
                continue;
            }
            let Ok(v) = serde_json::from_str::<Value>(&line) else {
                continue;
            };

            let ts = v
                .get("timestamp")
                .and_then(|t| t.as_str())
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
                        current_model = m.to_string();
                    }
                }
            }

            // Capture latest rate_limits snapshot from session logs
            if let Some(rl) = payload.get("rate_limits").or_else(|| v.get("rate_limits")) {
                if !rl.is_null() {
                    let event_ts = ts.unwrap_or(now);
                    if freshest_rl_ts.map_or(true, |prev| event_ts >= prev) {
                        let (buckets, credits, _) =
                            parse_codex_rate_limits_value(rl, "codex-session-log");
                        if !buckets.is_empty() {
                            freshest_rl_ts = Some(event_ts);
                            out.latest_buckets = buckets;
                            out.latest_credits = credits;
                            out.latest_quota_ts = Some(event_ts.to_rfc3339());
                        }
                    }
                }
            }

            // Capture token usage
            if event_type == "token_count" {
                let Some(event_ts) = ts else {
                    continue;
                };
                if event_ts < cutoff_30d || as_of.is_some_and(|t| event_ts > t) {
                    continue;
                }
                let info = payload.get("info").unwrap_or(payload);
                let (inp, cached, out_tok, reasoning) = if let Some(last) =
                    info.get("last_token_usage")
                {
                    let total_in = last.get("input_tokens").and_then(|x| x.as_u64()).unwrap_or(0);
                    let cached_in = last
                        .get("cached_input_tokens")
                        .and_then(|x| x.as_u64())
                        .unwrap_or(0);
                    let non_cached = total_in.saturating_sub(cached_in);
                    let o = last.get("output_tokens").and_then(|x| x.as_u64()).unwrap_or(0);
                    let r = last
                        .get("reasoning_output_tokens")
                        .and_then(|x| x.as_u64())
                        .unwrap_or(0);
                    (non_cached, cached_in, o, r)
                } else if let Some(tot) = info.get("total_token_usage") {
                    let ti = tot.get("input_tokens").and_then(|x| x.as_u64()).unwrap_or(0);
                    let tc = tot
                        .get("cached_input_tokens")
                        .and_then(|x| x.as_u64())
                        .unwrap_or(0);
                    let to = tot.get("output_tokens").and_then(|x| x.as_u64()).unwrap_or(0);
                    let tr = tot
                        .get("reasoning_output_tokens")
                        .and_then(|x| x.as_u64())
                        .unwrap_or(0);
                    let di = ti.saturating_sub(prev_total_in);
                    let dc = tc.saturating_sub(prev_total_cached);
                    let do_ = to.saturating_sub(prev_total_out);
                    let dr = tr.saturating_sub(prev_total_reasoning);
                    prev_total_in = ti;
                    prev_total_cached = tc;
                    prev_total_out = to;
                    prev_total_reasoning = tr;
                    (di.saturating_sub(dc), dc, do_, dr)
                } else {
                    continue;
                };

                if inp == 0 && cached == 0 && out_tok == 0 {
                    continue;
                }

                let price = lookup_price(&current_model);
                let usd = price.estimate_usd(inp, out_tok, cached, 0);

                out.usage
                    .last_30d
                    .add_turn(inp, out_tok, cached, 0, reasoning, usd);
                out.usage
                    .by_model_30d
                    .entry(current_model.clone())
                    .or_default()
                    .add_turn(inp, out_tok, cached, 0, reasoning, usd);
                let day_key = event_ts.format("%Y-%m-%d").to_string();
                out.usage
                    .by_day_30d
                    .entry(day_key)
                    .or_default()
                    .add_turn(inp, out_tok, cached, 0, reasoning, usd);
                if event_ts >= month_start {
                    out.usage
                        .month_to_date
                        .add_turn(inp, out_tok, cached, 0, reasoning, usd);
                }
                if event_ts >= cutoff_7d {
                    out.usage
                        .last_7d
                        .add_turn(inp, out_tok, cached, 0, reasoning, usd);
                }
                if event_ts >= today_start {
                    out.usage
                        .today
                        .add_turn(inp, out_tok, cached, 0, reasoning, usd);
                }
            }
        }
    }

    out
}

fn collect_jsonl_files(dir: &Path, mtime_cutoff: SystemTime, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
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
    fn parses_codex_app_server_rate_limits() {
        let sample: Value = serde_json::from_str(
            r#"{
              "rateLimits": {
                "planType": "pro",
                "primary": {
                  "usedPercent": 24,
                  "windowDurationMins": 300,
                  "resetsAt": 1796850000
                },
                "secondary": {
                  "usedPercent": 11,
                  "windowDurationMins": 10080,
                  "resetsAt": 1797200000
                },
                "credits": {
                  "hasCredits": true,
                  "unlimited": false,
                  "balance": 42.5
                }
              }
            }"#,
        )
        .unwrap();

        let (buckets, credits, plan) = parse_codex_rate_limits_value(&sample, "codex-app-server");
        assert_eq!(plan.as_deref(), Some("pro"));
        assert_eq!(buckets.len(), 2);
        assert_eq!(buckets[0].window, "5h");
        assert!((buckets[0].remaining_percent - 76.0).abs() < 0.01);
        assert_eq!(buckets[1].window, "weekly");
        assert!((buckets[1].remaining_percent - 89.0).abs() < 0.01);
        let c = credits.unwrap();
        assert!((c.remaining - 42.5).abs() < 0.01);
    }
}
