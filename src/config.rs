use crate::model::{AccountConfig, BillingCycle, HistoryPoint, Provider, DrawdownReport};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DrawdownConfig {
    #[serde(default = "default_version")]
    pub version: u32,
    #[serde(default = "default_poll_interval")]
    pub poll_interval_seconds: u64,
    #[serde(default = "default_currency")]
    pub currency: String,
    #[serde(default)]
    pub accounts: Vec<AccountConfig>,
    /// Desktop alerts: optional, and left out of the file while it holds the defaults.
    #[serde(default, skip_serializing_if = "crate::alerts::AlertSettings::is_default")]
    pub alerts: crate::alerts::AlertSettings,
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

impl Default for DrawdownConfig {
    fn default() -> Self {
        Self {
            version: 1,
            poll_interval_seconds: 120,
            currency: "USD".to_string(),
            accounts: default_accounts(),
            alerts: Default::default(),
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

/// The tool was called `drawdown` until December 2026. A folder or variable left over from then keeps
/// working, so nobody's accounts or history move or vanish on upgrade: the old folder is used
/// until a `drawdown` one exists beside it.
const LEGACY_NAME: &str = "tally";

fn app_dir(env_var: &str, legacy_env_var: &str, xdg_var: &str, home_default: &[&str]) -> PathBuf {
    for var in [env_var, legacy_env_var] {
        if let Ok(dir) = std::env::var(var) {
            if !dir.trim().is_empty() {
                return expand_tilde(&dir);
            }
        }
    }
    let base = match std::env::var(xdg_var) {
        Ok(xdg) if !xdg.trim().is_empty() => PathBuf::from(xdg),
        _ => home_default.iter().fold(home_dir(), |p, part| p.join(part)),
    };
    pick_dir(&base)
}

fn pick_dir(base: &Path) -> PathBuf {
    let current = base.join("drawdown");
    let legacy = base.join(LEGACY_NAME);
    if !current.exists() && legacy.exists() {
        legacy
    } else {
        current
    }
}

pub fn config_dir() -> PathBuf {
    app_dir("DRAWDOWN_CONFIG_DIR", "TALLY_CONFIG_DIR", "XDG_CONFIG_HOME", &[".config"])
}

pub fn data_dir() -> PathBuf {
    app_dir("DRAWDOWN_DATA_DIR", "TALLY_DATA_DIR", "XDG_DATA_HOME", &[".local", "share"])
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

pub fn load_config(custom_path: Option<&Path>) -> Result<(DrawdownConfig, PathBuf, bool)> {
    let path = custom_path
        .map(|p| p.to_path_buf())
        .unwrap_or_else(config_path);
    if !path.exists() {
        return Ok((DrawdownConfig::default(), path, false));
    }
    let raw = fs::read_to_string(&path)
        .with_context(|| format!("Failed to read config at {}", path.display()))?;
    let cfg: DrawdownConfig = serde_json::from_str(&raw)
        .with_context(|| format!("Failed to parse JSON config at {}", path.display()))?;
    Ok((cfg, path, true))
}

pub fn save_config(cfg: &DrawdownConfig, path: &Path) -> Result<()> {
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

pub fn append_history(report: &DrawdownReport) -> Result<()> {
    let path = history_path();
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }

    let mut bucket_remaining = BTreeMap::new();
    let mut bucket_resets = BTreeMap::new();
    let now = chrono::DateTime::parse_from_rfc3339(&report.generated_at).ok();
    for acc in &report.accounts {
        for b in &acc.buckets {
            let key = format!("{}:{}", acc.account.id, b.id);
            // A reset time already past belongs to a window that has ended: leave it out.
            if let Some(r) = b.resets_at.as_deref() {
                let ahead = match (chrono::DateTime::parse_from_rfc3339(r), now) {
                    (Ok(r), Some(n)) => r > n,
                    _ => false,
                };
                if ahead {
                    bucket_resets.insert(key.clone(), r.to_string());
                }
            }
            bucket_remaining.insert(key, (b.remaining_percent * 100.0).round() / 100.0);
        }
    }

    let point = HistoryPoint {
        ts: report.generated_at.clone(),
        total_monthly_cost_usd: report.totals.total_monthly_cost_usd,
        projected_monthly_spend_usd: report.totals.projection.projected_monthly_spend_usd,
        tokens_today: report.totals.tokens_today,
        estimated_api_value_30d_usd: report.totals.estimated_api_value_30d_usd,
        bucket_remaining,
        bucket_resets,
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
        let cfg = DrawdownConfig::default();
        let s = serde_json::to_string_pretty(&cfg).unwrap();
        let parsed: DrawdownConfig = serde_json::from_str(&s).unwrap();
        assert_eq!(parsed.accounts.len(), 3);
    }
}

#[cfg(test)]
mod dir_tests {
    use super::*;

    #[test]
    fn a_folder_from_before_the_rename_is_kept_until_a_new_one_exists() {
        let base = std::env::temp_dir().join(format!("drawdown-dir-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        // A new install: nothing on disk yet.
        assert_eq!(pick_dir(&base), base.join("drawdown"));
        // An install from before the rename keeps its folder.
        fs::create_dir_all(base.join(LEGACY_NAME)).unwrap();
        assert_eq!(pick_dir(&base), base.join(LEGACY_NAME));
        // Once the new folder exists, it wins.
        fs::create_dir_all(base.join("drawdown")).unwrap();
        assert_eq!(pick_dir(&base), base.join("drawdown"));
        let _ = fs::remove_dir_all(&base);
    }
}
