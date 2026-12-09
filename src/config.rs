use crate::model::{AccountConfig, BillingCycle, HistoryPoint, Provider, TallyReport};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TallyConfig {
    #[serde(default = "default_version")]
    pub version: u32,
    #[serde(default = "default_poll_interval")]
    pub poll_interval_seconds: u64,
    #[serde(default = "default_currency")]
    pub currency: String,
    #[serde(default)]
    pub accounts: Vec<AccountConfig>,
}

fn default_version() -> u32 {
    1
}

fn default_poll_interval() -> u64 {
    120
}

fn default_currency() -> String {
    "USD".to_string()
}

impl Default for TallyConfig {
    fn default() -> Self {
        Self {
            version: 1,
            poll_interval_seconds: 120,
            currency: "USD".to_string(),
            accounts: default_accounts(),
        }
    }
}

pub fn default_accounts() -> Vec<AccountConfig> {
    vec![
        AccountConfig {
            id: "agy-default".to_string(),
            provider: Provider::Agy,
            label: "AGY / Antigravity".to_string(),
            account_identifier: None,
            plan: "Google AI".to_string(),
            monthly_cost_usd: 0.0,
            billing_cycle: BillingCycle::Monthly,
            renewal_day: None,
            payment_method: None,
            manual_credits: None,
            cli_path: None,
            profile_dir: None,
            env: BTreeMap::new(),
            enabled: true,
            notes: Some("Uses `agy usage --json` via your existing Google OAuth login".to_string()),
        },
        AccountConfig {
            id: "codex-default".to_string(),
            provider: Provider::Codex,
            label: "OpenAI Codex".to_string(),
            account_identifier: None,
            plan: "ChatGPT Subscription".to_string(),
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
                "Uses `codex app-server` OAuth RPC and ~/.codex/sessions logs".to_string(),
            ),
        },
        AccountConfig {
            id: "claude-default".to_string(),
            provider: Provider::Claude,
            label: "Claude".to_string(),
            account_identifier: None,
            plan: "Claude Subscription".to_string(),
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
                "Uses Claude Code statusLine live quota hook and ~/.claude/projects logs"
                    .to_string(),
            ),
        },
    ]
}

pub fn home_dir() -> PathBuf {
    if let Ok(h) = std::env::var("HOME") {
        if !h.is_empty() {
            return PathBuf::from(h);
        }
    }
    if let Ok(h) = std::env::var("USERPROFILE") {
        if !h.is_empty() {
            return PathBuf::from(h);
        }
    }
    PathBuf::from(".")
}

pub fn expand_tilde(path: &str) -> PathBuf {
    if let Some(rest) = path.strip_prefix("~/") {
        home_dir().join(rest)
    } else if path == "~" {
        home_dir()
    } else {
        PathBuf::from(path)
    }
}

pub fn config_dir() -> PathBuf {
    if let Ok(override_dir) = std::env::var("TALLY_CONFIG_DIR") {
        if !override_dir.trim().is_empty() {
            return expand_tilde(&override_dir);
        }
    }
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
        if !xdg.trim().is_empty() {
            return PathBuf::from(xdg).join("tally");
        }
    }
    home_dir().join(".config").join("tally")
}

pub fn data_dir() -> PathBuf {
    if let Ok(override_dir) = std::env::var("TALLY_DATA_DIR") {
        if !override_dir.trim().is_empty() {
            return expand_tilde(&override_dir);
        }
    }
    if let Ok(xdg) = std::env::var("XDG_DATA_HOME") {
        if !xdg.trim().is_empty() {
            return PathBuf::from(xdg).join("tally");
        }
    }
    home_dir().join(".local").join("share").join("tally")
}

pub fn config_path() -> PathBuf {
    config_dir().join("config.json")
}

pub fn history_path() -> PathBuf {
    data_dir().join("history.jsonl")
}

pub fn claude_live_path(account_id: &str) -> PathBuf {
    let safe: String = account_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    data_dir().join("claude_live").join(format!("{safe}.json"))
}

pub fn load_config(custom_path: Option<&Path>) -> Result<(TallyConfig, PathBuf, bool)> {
    let path = custom_path
        .map(|p| p.to_path_buf())
        .unwrap_or_else(config_path);
    if !path.exists() {
        return Ok((TallyConfig::default(), path, false));
    }
    let raw = fs::read_to_string(&path)
        .with_context(|| format!("Failed to read config at {}", path.display()))?;
    let cfg: TallyConfig = serde_json::from_str(&raw)
        .with_context(|| format!("Failed to parse JSON config at {}", path.display()))?;
    Ok((cfg, path, true))
}

pub fn save_config(cfg: &TallyConfig, path: &Path) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("Failed to create config directory {}", parent.display()))?;
    }
    let json = serde_json::to_string_pretty(cfg)?;
    let tmp = path.with_extension("json.tmp");
    fs::write(&tmp, format!("{json}\n"))
        .with_context(|| format!("Failed to write temp config {}", tmp.display()))?;
    fs::rename(&tmp, path)
        .with_context(|| format!("Failed to move config into place at {}", path.display()))?;
    Ok(())
}

pub fn append_history(report: &TallyReport) -> Result<()> {
    let path = history_path();
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }

    let mut bucket_remaining = BTreeMap::new();
    for acc in &report.accounts {
        for b in &acc.buckets {
            bucket_remaining.insert(
                format!("{}:{}", acc.account.id, b.id),
                (b.remaining_percent * 100.0).round() / 100.0,
            );
        }
    }

    let point = HistoryPoint {
        ts: report.generated_at.clone(),
        total_monthly_cost_usd: report.totals.total_monthly_cost_usd,
        projected_monthly_spend_usd: report.totals.projection.projected_monthly_spend_usd,
        tokens_today: report.totals.tokens_today,
        estimated_api_value_30d_usd: report.totals.estimated_api_value_30d_usd,
        bucket_remaining,
    };

    let mut file = OpenOptions::new().create(true).append(true).open(&path)?;
    writeln!(file, "{}", serde_json::to_string(&point)?)?;
    Ok(())
}

/// History for the charts: the last `days` days, thinned so a reading is kept only when some
/// limit has moved by half a point or more, or half an hour has passed since the last one kept.
/// A week of two-minute readings is thousands of lines; the charts need a few hundred.
pub fn load_history_thinned(days: i64) -> Vec<HistoryPoint> {
    let cutoff = chrono::Utc::now() - chrono::Duration::days(days);
    let Ok(file) = fs::File::open(history_path()) else {
        return Vec::new();
    };
    let mut kept: Vec<(chrono::DateTime<chrono::Utc>, HistoryPoint)> = Vec::new();
    let mut latest: Option<(chrono::DateTime<chrono::Utc>, HistoryPoint)> = None;
    for line in BufReader::new(file).lines().map_while(Result::ok) {
        let Ok(pt) = serde_json::from_str::<HistoryPoint>(&line) else {
            continue;
        };
        let Ok(ts) = chrono::DateTime::parse_from_rfc3339(&pt.ts) else {
            continue;
        };
        let ts = ts.with_timezone(&chrono::Utc);
        if ts < cutoff {
            continue;
        }
        let keep = match kept.last() {
            None => true,
            Some((last_ts, last)) => {
                ts - *last_ts >= chrono::Duration::minutes(30)
                    || pt.bucket_remaining.len() != last.bucket_remaining.len()
                    || pt.bucket_remaining.iter().any(|(k, v)| {
                        last.bucket_remaining
                            .get(k)
                            .map_or(true, |old| (old - v).abs() >= 0.5)
                    })
            }
        };
        if keep {
            // Keep the reading just before a change too, so a long flat stretch stays flat
            // right up to the moment it moved.
            if let Some((prev_ts, prev)) = latest.take() {
                if kept.last().map_or(false, |(t, _)| *t < prev_ts) {
                    kept.push((prev_ts, prev));
                }
            }
            kept.push((ts, pt));
        } else {
            latest = Some((ts, pt));
        }
    }
    if let Some(last) = latest {
        kept.push(last);
    }
    kept.into_iter().map(|(_, pt)| pt).collect()
}

pub fn slugify(input: &str) -> String {
    let mut out = String::new();
    let mut prev_dash = false;
    for ch in input.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
    }
    out.trim_end_matches('-').to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slugify_works() {
        assert_eq!(slugify("Claude Max (Work)"), "claude-max-work");
        assert_eq!(slugify("AGY_Personal_1"), "agy-personal-1");
    }

    #[test]
    fn default_config_roundtrips() {
        let cfg = TallyConfig::default();
        let s = serde_json::to_string_pretty(&cfg).unwrap();
        let parsed: TallyConfig = serde_json::from_str(&s).unwrap();
        assert_eq!(parsed.accounts.len(), 3);
    }
}
