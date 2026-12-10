use crate::config::expand_tilde;
use crate::model::{
    AccountConfig, AccountSnapshot, AuthStatus, CreditBalance, QuotaBucket,
};
use crate::providers::resolve_binary;
use chrono::Utc;
use serde_json::Value;
use std::time::Duration;
use tokio::process::Command;

pub async fn collect(account: &AccountConfig) -> AccountSnapshot {
    let now = Utc::now().to_rfc3339();
    let mut credits: Vec<CreditBalance> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();

    if let Some(mc) = &account.manual_credits {
        credits.push(mc.clone());
    }

    // Token usage comes from agy's local conversation records, whether or not the CLI is
    // signed in right now.
    let usage = {
        let acc = account.clone();
        tokio::task::spawn_blocking(move || crate::providers::agy_usage::scan(&acc))
            .await
            .unwrap_or_default()
    };

    let Some(bin) = resolve_binary("agy", account.cli_path.as_deref()) else {
        return AccountSnapshot {
            account: account.clone(),
            collected_at: now,
            auth_status: AuthStatus::NotInstalled,
            detected_plan: None,
            detected_monthly_cost_usd: None,
            detected_renewal_day: None,
            effective_monthly_cost_usd: 0.0,
            cost_is_auto: false,
            detected_identity: account.account_identifier.clone(),
            buckets: Vec::new(),
            credits,
            usage: usage.clone(),
            token_spend: Default::default(),
            quota_updated_at: None,
            hint: Some(
                "Install the Antigravity CLI (`agy`) and sign in with Google OAuth, then re-run `drawdown`."
                    .to_string(),
            ),
            warnings,
            reported: None,
        };
    };

    let mut cmd = Command::new(&bin);
    cmd.args(["usage", "--json"]);
    if let Some(dir) = &account.profile_dir {
        let expanded = expand_tilde(dir);
        cmd.env("HOME", expanded);
    }
    for (k, v) in &account.env {
        cmd.env(k, v);
    }

    let output = match tokio::time::timeout(Duration::from_secs(15), cmd.output()).await {
        Ok(Ok(out)) => out,
        Ok(Err(err)) => {
            return AccountSnapshot {
                account: account.clone(),
                collected_at: now,
                auth_status: AuthStatus::Error,
                detected_plan: None,
                detected_monthly_cost_usd: None,
                detected_renewal_day: None,
                effective_monthly_cost_usd: 0.0,
                cost_is_auto: false,
                detected_identity: account.account_identifier.clone(),
                buckets: Vec::new(),
                credits,
                usage: usage.clone(),
                token_spend: Default::default(),
                quota_updated_at: None,
                hint: Some(format!("Failed to execute `{}`: {err}", bin.display())),
                warnings,
                reported: None,
            };
        }
        Err(_) => {
            return AccountSnapshot {
                account: account.clone(),
                collected_at: now,
                auth_status: AuthStatus::Error,
                detected_plan: None,
                detected_monthly_cost_usd: None,
                detected_renewal_day: None,
                effective_monthly_cost_usd: 0.0,
                cost_is_auto: false,
                detected_identity: account.account_identifier.clone(),
                buckets: Vec::new(),
                credits,
                usage: usage.clone(),
                token_spend: Default::default(),
                quota_updated_at: None,
                hint: Some("Timed out waiting for `agy usage --json` (15s).".to_string()),
                warnings,
                reported: None,
            };
        }
    };

    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();

    if !output.status.success() {
        let combined = format!("{stderr}\n{stdout}").to_ascii_lowercase();
        let needs_auth = combined.contains("login")
            || combined.contains("auth")
            || combined.contains("unauthenticated")
            || combined.contains("sign in");
        let auth_status = if needs_auth {
            AuthStatus::NeedsAuth
        } else {
            AuthStatus::Error
        };
        let hint = if needs_auth {
            "Run `agy` to authenticate with Google OAuth, then re-run `drawdown`.".to_string()
        } else {
            let brief = stderr
                .lines()
                .rev()
                .find(|l| !l.trim().is_empty())
                .unwrap_or("`agy usage --json` returned a non-zero exit code");
            format!("`agy usage --json` failed: {brief}")
        };

        return AccountSnapshot {
            account: account.clone(),
            collected_at: now,
            auth_status,
            detected_plan: None,
            detected_monthly_cost_usd: None,
            detected_renewal_day: None,
            effective_monthly_cost_usd: 0.0,
            cost_is_auto: false,
            detected_identity: account.account_identifier.clone(),
            buckets: Vec::new(),
            credits,
            usage: usage.clone(),
            token_spend: Default::default(),
            quota_updated_at: None,
            hint: Some(hint),
            warnings,
            reported: None,
        };
    }

    match parse_agy_usage_json(&stdout) {
        Ok(parsed) => {
            if let Some(c) = parsed.credits {
                credits.insert(0, c);
            }
            let auth_status = if !parsed.buckets.is_empty() {
                AuthStatus::LiveOauth
            } else {
                warnings.push("`agy usage --json` succeeded but returned no quota buckets.".into());
                AuthStatus::NeedsAuth
            };
            AccountSnapshot {
                account: account.clone(),
                collected_at: now.clone(),
                auth_status,
                detected_monthly_cost_usd: parsed
                    .plan
                    .as_deref()
                    .and_then(|p| crate::pricing::infer_monthly_price(crate::model::Provider::Agy, p)),
                detected_renewal_day: None,
                effective_monthly_cost_usd: 0.0,
                cost_is_auto: false,
                detected_plan: parsed.plan,
                detected_identity: parsed
                    .identity
                    .or_else(|| account.account_identifier.clone()),
                buckets: parsed.buckets,
                credits,
                usage,
                token_spend: Default::default(),
                quota_updated_at: Some(now),
                hint: None,
                warnings,
                reported: None,
            }
        }
        Err(err) => {
            warnings.push(format!("Could not parse `agy usage --json`: {err}"));
            AccountSnapshot {
                account: account.clone(),
                collected_at: now,
                auth_status: AuthStatus::Error,
                detected_plan: None,
                detected_monthly_cost_usd: None,
                detected_renewal_day: None,
                effective_monthly_cost_usd: 0.0,
                cost_is_auto: false,
                detected_identity: account.account_identifier.clone(),
                buckets: Vec::new(),
                credits,
                usage: usage.clone(),
                token_spend: Default::default(),
                quota_updated_at: None,
                hint: Some(
                    "Ensure `agy` is up to date (`agy update`) and signed in via Google OAuth."
                        .to_string(),
                ),
                warnings,
                reported: None,
            }
        }
    }
}

pub struct ParsedAgyUsage {
    pub buckets: Vec<QuotaBucket>,
    pub credits: Option<CreditBalance>,
    pub plan: Option<String>,
    pub identity: Option<String>,
}

/// Parse the JSON payload produced by `agy usage --json`.
/// Tolerates leading log lines before the JSON object.
pub fn parse_agy_usage_json(raw: &str) -> anyhow::Result<ParsedAgyUsage> {
    let json_slice = extract_json_object(raw)
        .ok_or_else(|| anyhow::anyhow!("No JSON object found in `agy usage --json` output"))?;
    let val: Value = serde_json::from_str(json_slice)?;

    let data = val
        .get("command")
        .and_then(|c| c.get("data"))
        .unwrap_or(&val);

    let mut buckets = Vec::new();
    if let Some(groups) = data.get("groups").and_then(|g| g.as_array()) {
        for group in groups {
            let group_name = group
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or("Antigravity")
                .to_string();
            let group_desc = group
                .get("description")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());

            if let Some(raw_buckets) = group.get("buckets").and_then(|b| b.as_array()) {
                for (i, b) in raw_buckets.iter().enumerate() {
                    let id = b
                        .get("id")
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_string())
                        .unwrap_or_else(|| format!("bucket-{i}"));
                    let name = b
                        .get("name")
                        .and_then(|v| v.as_str())
                        .unwrap_or("Quota Remaining")
                        .to_string();
                    let window = b
                        .get("window")
                        .and_then(|v| v.as_str())
                        .unwrap_or("rolling")
                        .to_string();

                    let remaining_pct = if let Some(frac) =
                        b.get("remaining_fraction").and_then(|v| v.as_f64())
                    {
                        (frac * 100.0).clamp(0.0, 100.0)
                    } else if let Some(rem) = b.get("remaining_percent").and_then(|v| v.as_f64()) {
                        rem.clamp(0.0, 100.0)
                    } else if let Some(used) = b.get("used_percent").and_then(|v| v.as_f64()) {
                        (100.0 - used).clamp(0.0, 100.0)
                    } else {
                        continue;
                    };

                    let resets_at = b
                        .get("reset_time")
                        .or_else(|| b.get("resets_at"))
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.is_empty())
                        .map(|s| s.to_string());

                    let description = b
                        .get("description")
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_string())
                        .or_else(|| group_desc.clone());

                    buckets.push(QuotaBucket {
                        id,
                        group: group_name.clone(),
                        name,
                        window,
                        remaining_percent: remaining_pct,
                        used_percent: (100.0 - remaining_pct).clamp(0.0, 100.0),
                        resets_at,
                        description,
                        source: "agy-cli".to_string(),
                    });
                }
            }
        }
    }

    // Extract optional credits if present in CLI payload
    let credits = extract_agy_credits(data).or_else(|| extract_agy_credits(&val));

    let plan = data
        .get("plan")
        .or_else(|| data.get("tier"))
        .or_else(|| data.get("plan_name"))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());

    let identity = data
        .get("email")
        .or_else(|| data.get("account"))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());

    Ok(ParsedAgyUsage {
        buckets,
        credits,
        plan,
        identity,
    })
}

fn extract_agy_credits(node: &Value) -> Option<CreditBalance> {
    if let Some(c) = node.get("credits") {
        if let Some(num) = c.as_f64() {
            return Some(CreditBalance {
                remaining: num,
                total: None,
                unit: "credits".to_string(),
                unlimited: false,
                source: "agy-cli".to_string(),
                label: Some("Google AI Credits".to_string()),
            });
        }
        if let Some(obj) = c.as_object() {
            let remaining = obj
                .get("remaining")
                .or_else(|| obj.get("balance"))
                .or_else(|| obj.get("available"))
                .and_then(|v| v.as_f64())?;
            let total = obj
                .get("total")
                .or_else(|| obj.get("monthly_allotment"))
                .and_then(|v| v.as_f64());
            let unit = obj
                .get("unit")
                .and_then(|v| v.as_str())
                .unwrap_or("credits")
                .to_string();
            return Some(CreditBalance {
                remaining,
                total,
                unit,
                unlimited: obj
                    .get("unlimited")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false),
                source: "agy-cli".to_string(),
                label: Some("Google AI Credits".to_string()),
            });
        }
    }
    if let Some(num) = node.get("available_credits").and_then(|v| v.as_f64()) {
        return Some(CreditBalance {
            remaining: num,
            total: None,
            unit: "credits".to_string(),
            unlimited: false,
            source: "agy-cli".to_string(),
            label: Some("Google AI Credits".to_string()),
        });
    }
    None
}

fn extract_json_object(raw: &str) -> Option<&str> {
    let start = raw.find('{')?;
    let end = raw.rfind('}')?;
    if end >= start {
        Some(&raw[start..=end])
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_real_agy_usage_json() {
        let sample = r#"{"conversation_id":"","status":"SUCCESS","command":{"name":"usage","data":{"groups":[{"name":"Gemini Models","description":"Models within this group: Gemini 4 Neon","buckets":[{"id":"gemini-weekly","name":"Weekly Limit Remaining","description":"You have used some of your weekly limit","window":"weekly","remaining_fraction":0.9294018149375916,"reset_time":"2026-12-12T21:51:48Z"},{"id":"gemini-5h","name":"Five Hour Limit Remaining","window":"5h","remaining_fraction":0.9787078499794006,"reset_time":"2026-12-09T19:54:06Z"}]},{"name":"Claude and GPT models","buckets":[{"id":"3p-weekly","name":"Weekly Limit Remaining","window":"weekly","remaining_fraction":1},{"id":"3p-5h","name":"Five Hour Limit Remaining","window":"5h","remaining_fraction":1}]}]}}}"#;
        let parsed = parse_agy_usage_json(sample).unwrap();
        assert_eq!(parsed.buckets.len(), 4);
        assert_eq!(parsed.buckets[0].id, "gemini-weekly");
        assert_eq!(parsed.buckets[0].group, "Gemini Models");
        assert!((parsed.buckets[0].remaining_percent - 92.94018).abs() < 0.01);
        assert_eq!(
            parsed.buckets[0].resets_at.as_deref(),
            Some("2026-12-12T21:51:48Z")
        );
        assert_eq!(parsed.buckets[2].id, "3p-weekly");
        assert!((parsed.buckets[2].remaining_percent - 100.0).abs() < 0.001);
    }
}
