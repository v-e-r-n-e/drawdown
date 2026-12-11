pub mod agy;
pub mod agy_usage;
pub mod claude;
pub mod codex;
pub mod grok;

use crate::config::{expand_tilde, home_dir};
use crate::model::{
    AccountConfig, AccountSnapshot, AccountTokenSpend, AuthStatus, BillingCycle, DailyUsagePoint,
    GlobalTokenSpend, ModelSpendRow, Provider, ProviderRollup, RenewalItem, SpendProjection,
    DrawdownReport, TokenMetrics, TotalsSummary,
};
use chrono::{Datelike, Duration as ChronoDuration, NaiveDate, Utc};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use tokio::task::JoinSet;

/// Locate a provider CLI binary using:
/// 1. Explicit `cli_path` override in config
/// 2. `PATH` environment lookup
/// 3. Standard user/homebrew install directories
pub fn resolve_binary(name: &str, override_path: Option<&str>) -> Option<PathBuf> {
    if let Some(p) = override_path {
        let expanded = expand_tilde(p);
        if is_executable(&expanded) {
            return Some(expanded);
        }
    }

    if let Ok(path_env) = std::env::var("PATH") {
        for dir in std::env::split_paths(&path_env) {
            let candidate = dir.join(name);
            if is_executable(&candidate) {
                return Some(candidate);
            }
        }
    }

    let home = home_dir();
    let fallbacks = [
        home.join(".local").join("bin").join(name),
        home.join(".cargo").join("bin").join(name),
        home.join(".npm-global").join("bin").join(name),
        home.join(".bun").join("bin").join(name),
        PathBuf::from("/opt/homebrew/bin").join(name),
        PathBuf::from("/usr/local/bin").join(name),
    ];

    for cand in fallbacks {
        if is_executable(&cand) {
            return Some(cand);
        }
    }
    None
}

fn is_executable(path: &Path) -> bool {
    if let Ok(meta) = std::fs::metadata(path) {
        if !meta.is_file() {
            return false;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            return meta.permissions().mode() & 0o111 != 0;
        }
        #[cfg(not(unix))]
        {
            return true;
        }
    }
    false
}

/// Collect snapshots for all enabled accounts concurrently, preserving config ordering.
/// One reading of every account, recorded. Every surface that polls goes through here, so a step
/// that belongs after each reading (history, alerts, the snapshot other commands read) is added
/// in this one place.
/// Set (to anything) for a reading the user asked for by hand, such as the menu bar's "Read now":
/// providers ask afresh instead of reusing an answer from the last few minutes. Never set for the
/// readings drawdown takes on its own, because the endpoints behind them are rate limited.
pub const FRESH_ENV: &str = "DRAWDOWN_FRESH";

/// Whether this reading was asked for by hand (see `FRESH_ENV`).
pub fn fresh_wanted() -> bool {
    std::env::var_os(FRESH_ENV).is_some()
}

pub async fn collect_and_record(accounts: &[AccountConfig], config_path: &Path) -> DrawdownReport {
    let mut report = collect_all(accounts, config_path).await;
    let _ = crate::config::append_history(&report);
    // Window record, alerts and their feed. Never fails a reading.
    crate::signals::record(&mut report, config_path);
    // The snapshot `drawdown line` and the menu bar read instead of collecting.
    let _ = crate::config::save_last_report(&report);
    report
}

pub async fn collect_all(accounts: &[AccountConfig], config_path: &Path) -> DrawdownReport {
    // What providers and model servers report (network, up to 10 s), alongside everything else.
    let connectors = {
        let accs = accounts.to_vec();
        tokio::task::spawn_blocking(move || crate::connectors::fetch_for_reading(&accs))
    };
    let mut set: JoinSet<(usize, AccountSnapshot)> = JoinSet::new();

    for (idx, account) in accounts.iter().enumerate() {
        // Api and local accounts are read from the raw log sources below, all at once.
        if !account.enabled || account.provider.is_metered() {
            continue;
        }
        let acc = account.clone();
        set.spawn(async move {
            let snap = match acc.provider {
                Provider::Agy => agy::collect(&acc).await,
                Provider::Codex => codex::collect(&acc).await,
                Provider::Claude => claude::collect(&acc).await,
                Provider::Grok => grok::collect(&acc).await,
                Provider::Api | Provider::Local => unreachable!("read from the raw log sources"),
            };
            (idx, snap)
        });
    }

    let mut ordered: Vec<(usize, AccountSnapshot)> = Vec::new();
    while let Some(res) = set.join_next().await {
        if let Ok(pair) = res {
            ordered.push(pair);
        }
    }
    // The raw log sources, after the built-in readers: a turn one of them has counted is then
    // never counted again from a source in the same reading.
    let (metered, sources) = {
        let accs = accounts.to_vec();
        let path = config_path.to_path_buf();
        tokio::task::spawn_blocking(move || crate::sources::collect(&accs, &path))
            .await
            .unwrap_or_default()
    };
    ordered.extend(metered);
    ordered.sort_by_key(|(idx, _)| *idx);
    let mut snapshots: Vec<AccountSnapshot> = ordered.into_iter().map(|(_, s)| s).collect();

    // Claude Code's default profile may be shared by several logins: split its usage between them.
    let claude_shared_profile = claude::attribute_shared_profile(&mut snapshots);

    // The providers' and servers' own figures, beside the logs' (now up to date) over the same spans.
    let fetched = connectors.await.unwrap_or_default();
    crate::connectors::attach(&mut snapshots, &fetched);

    // The local date the usage figures' today and month are drawn on (`crate::calendar`).
    let today = crate::calendar::local_date(crate::ledger::reading_time());
    let totals = compute_totals_on_date(&mut snapshots, today);

    // Usage by project and session, and the ledger's history; empty when the ledger is off.
    let breakdown = crate::ledger::report_breakdown(&snapshots);
    // Personal records over the whole ledger; absent when the ledger is off.
    let records = crate::records::for_report(&snapshots);

    let mut report = DrawdownReport {
        generated_at: Utc::now().to_rfc3339(),
        config_path: config_path.display().to_string(),
        totals,
        accounts: snapshots,
        claude_shared_profile,
        waste: None,
        routing: None,
        alerts: Vec::new(),
        breakdown,
        records,
        sources,
    };
    // Routing, the waste summary and recent alerts (read-only).
    crate::signals::annotate(&mut report);
    report
}

fn merge_token_metrics(dst: &mut TokenMetrics, src: &TokenMetrics) {
    dst.input_tokens = dst.input_tokens.saturating_add(src.input_tokens);
    dst.output_tokens = dst.output_tokens.saturating_add(src.output_tokens);
    dst.cache_read_tokens = dst.cache_read_tokens.saturating_add(src.cache_read_tokens);
    dst.cache_write_tokens = dst
        .cache_write_tokens
        .saturating_add(src.cache_write_tokens);
    dst.reasoning_tokens = dst.reasoning_tokens.saturating_add(src.reasoning_tokens);
    dst.total_tokens = dst.total_tokens.saturating_add(src.total_tokens);
    dst.turns = dst.turns.saturating_add(src.turns);
    dst.estimated_api_value_usd += src.estimated_api_value_usd;
    crate::model::CostBasis::merge(&mut dst.cost, &src.cost);
}

fn per_mtok(usd: f64, tokens: u64) -> Option<f64> {
    if tokens > 0 {
        Some(usd / (tokens as f64 / 1_000_000.0))
    } else {
        None
    }
}

fn discount_pct(actual: f64, api_rate: f64) -> Option<f64> {
    if api_rate > 0.001 {
        Some((1.0 - actual / api_rate) * 100.0)
    } else {
        None
    }
}

pub fn compute_totals_on_date(snapshots: &mut [AccountSnapshot], today: NaiveDate) -> TotalsSummary {
    let day_of_month = today.day();
    let days_in_month = days_in_calendar_month(today.year(), today.month());
    let elapsed_days = (day_of_month as f64).max(1.0);
    let month_fraction = (elapsed_days / days_in_month as f64).clamp(0.0, 1.0);
    let month_scale = days_in_month as f64 / elapsed_days;

    let mut total_monthly_cost_usd = 0.0;
    let mut projected_variable_overage_usd = 0.0;
    let mut total_usd_credits_remaining = 0.0;
    let mut total_non_usd_credits_remaining = 0.0;
    let mut live_accounts = 0usize;
    let mut spend_by_card: BTreeMap<String, f64> = BTreeMap::new();
    let mut spend_by_provider: BTreeMap<String, f64> = BTreeMap::new();
    let mut upcoming_renewals: Vec<RenewalItem> = Vec::new();
    let mut usage_charges_mtd = 0.0;
    let mut usage_charges_projected = 0.0;
    let mut usage_charges_basis: Option<crate::model::CostBasis> = None;

    let mut global_today = TokenMetrics::default();
    let mut global_7d = TokenMetrics::default();
    let mut global_mtd = TokenMetrics::default();
    let mut global_30d = TokenMetrics::default();
    let mut global_actual_30d = 0.0;
    let mut global_actual_mtd = 0.0;

    // Combined model table across ALL accounts: model -> (TokenMetrics, allocated_actual_usd)
    let mut global_models: BTreeMap<String, (TokenMetrics, f64)> = BTreeMap::new();
    // Combined daily series for last 30 calendar days
    let mut daily_map: BTreeMap<String, DailyUsagePoint> = BTreeMap::new();
    for offset in (0..30).rev() {
        let d = today - ChronoDuration::days(offset);
        let key = d.format("%Y-%m-%d").to_string();
        daily_map.insert(
            key.clone(),
            DailyUsagePoint {
                date: key,
                ..DailyUsagePoint::default()
            },
        );
    }

    struct ProvAcc {
        account_count: usize,
        live_count: usize,
        monthly_cost_usd: f64,
        projected_monthly_spend_usd: f64,
        usd_credits_remaining: f64,
        non_usd_credits_remaining: f64,
        tokens_today: u64,
        tokens_7d: u64,
        tokens_mtd: u64,
        tokens_30d: u64,
        api_equiv_30d_usd: f64,
        api_equiv_mtd_usd: f64,
        actual_spend_30d_usd: f64,
        actual_spend_mtd_usd: f64,
        sum_5h: f64,
        cnt_5h: usize,
        sum_weekly: f64,
        cnt_weekly: usize,
        best_headroom: Option<(String, String, f64)>,
    }
    let mut prov_map: BTreeMap<Provider, ProvAcc> = BTreeMap::new();

    for snap in snapshots.iter_mut() {
        let (fixed_cost, is_auto) = match snap.account.billing_cycle {
            BillingCycle::Free | BillingCycle::PayAsYouGo => (0.0, false),
            BillingCycle::Monthly | BillingCycle::Annual => {
                if snap.account.monthly_cost_usd > 0.0 {
                    (snap.account.monthly_cost_usd, false)
                } else if let Some(det) = snap.detected_monthly_cost_usd {
                    (det.max(0.0), true)
                } else {
                    (0.0, false)
                }
            }
        };
        snap.effective_monthly_cost_usd = fixed_cost;
        snap.cost_is_auto = is_auto;
        total_monthly_cost_usd += fixed_cost;

        // Live subscription overage currently incurred (e.g. Claude extra_usage)
        let mut live_overage_used = 0.0;
        let mut live_overage_projected = 0.0;
        for cr in &snap.credits {
            if cr.source == "claude-statusline" && cr.unit.eq_ignore_ascii_case("usd") {
                if let Some(limit) = cr.total {
                    let used = (limit - cr.remaining).max(0.0);
                    if used > 0.0 {
                        live_overage_used += used;
                        live_overage_projected += (used * month_scale).min(limit);
                    }
                }
            }
        }

        // An `api` account's usage charges: what its turns cost (its usage figures hold exactly
        // that). They are spent money on any billing cycle but Free, on top of a fixed cost.
        // A `local` account's turns add nothing (its usage figures hold no dollars).
        let usage_charged =
            snap.account.provider == Provider::Api && snap.account.billing_cycle != BillingCycle::Free;

        // Variable / PAYG projected spend for current calendar month
        let mut acc_var_projected = live_overage_projected;
        if snap.account.billing_cycle == BillingCycle::PayAsYouGo || usage_charged {
            let projected = if snap.usage.month_to_date.estimated_api_value_usd > 0.0 {
                snap.usage.month_to_date.estimated_api_value_usd * month_scale
            } else if snap.usage.last_7d.estimated_api_value_usd > 0.0 {
                (snap.usage.last_7d.estimated_api_value_usd / 7.0) * (days_in_month as f64)
            } else {
                0.0
            };
            acc_var_projected += projected;
            if usage_charged {
                usage_charges_mtd += snap.usage.month_to_date.estimated_api_value_usd;
                usage_charges_projected += projected;
                crate::model::CostBasis::merge(&mut usage_charges_basis, &snap.usage.month_to_date.cost);
            }
        }
        projected_variable_overage_usd += acc_var_projected;
        let acc_projected_total = fixed_cost + acc_var_projected;

        // Per-account ACTUAL vs API-RATE token spend
        let api_today = snap.usage.today.estimated_api_value_usd;
        let api_7d = snap.usage.last_7d.estimated_api_value_usd;
        let api_mtd = snap.usage.month_to_date.estimated_api_value_usd;
        let api_30d = snap.usage.last_30d.estimated_api_value_usd;
        let (usage_30d, usage_mtd) = if usage_charged { (api_30d, api_mtd) } else { (0.0, 0.0) };

        let actual_30d = match snap.account.billing_cycle {
            BillingCycle::PayAsYouGo => api_30d,
            BillingCycle::Free => 0.0,
            BillingCycle::Monthly | BillingCycle::Annual => fixed_cost + live_overage_used + usage_30d,
        };
        let actual_mtd = match snap.account.billing_cycle {
            BillingCycle::PayAsYouGo => api_mtd,
            BillingCycle::Free => 0.0,
            BillingCycle::Monthly | BillingCycle::Annual => {
                fixed_cost * month_fraction + live_overage_used + usage_mtd
            }
        };

        let acc_tokens_30d = snap.usage.last_30d.total_tokens;
        snap.token_spend = AccountTokenSpend {
            actual_spend_30d_usd: actual_30d,
            actual_spend_mtd_usd: actual_mtd,
            api_rate_today_usd: api_today,
            api_rate_7d_usd: api_7d,
            api_rate_mtd_usd: api_mtd,
            api_rate_30d_usd: api_30d,
            savings_30d_usd: api_30d - actual_30d,
            effective_discount_pct: discount_pct(actual_30d, api_30d),
            actual_per_mtok_30d_usd: per_mtok(actual_30d, acc_tokens_30d),
            api_per_mtok_30d_usd: per_mtok(api_30d, acc_tokens_30d),
        };

        // Accumulate into global token metrics and model table
        merge_token_metrics(&mut global_today, &snap.usage.today);
        merge_token_metrics(&mut global_7d, &snap.usage.last_7d);
        merge_token_metrics(&mut global_mtd, &snap.usage.month_to_date);
        merge_token_metrics(&mut global_30d, &snap.usage.last_30d);
        global_actual_30d += actual_30d;
        global_actual_mtd += actual_mtd;

        let actual_ratio = if api_30d > 0.0001 {
            actual_30d / api_30d
        } else {
            0.0
        };
        for (model_name, tm) in &snap.usage.by_model_30d {
            let entry = global_models
                .entry(model_name.clone())
                .or_insert_with(|| (TokenMetrics::default(), 0.0));
            merge_token_metrics(&mut entry.0, tm);
            entry.1 += tm.estimated_api_value_usd * actual_ratio;
        }
        for (day_key, tm) in &snap.usage.by_day_30d {
            if let Some(dp) = daily_map.get_mut(day_key) {
                dp.total_tokens = dp.total_tokens.saturating_add(tm.total_tokens);
                dp.api_rate_usd += tm.estimated_api_value_usd;
                match snap.account.provider {
                    Provider::Claude => {
                        dp.claude_tokens = dp.claude_tokens.saturating_add(tm.total_tokens);
                        dp.claude_api_usd += tm.estimated_api_value_usd;
                    }
                    Provider::Codex => {
                        dp.codex_tokens = dp.codex_tokens.saturating_add(tm.total_tokens);
                        dp.codex_api_usd += tm.estimated_api_value_usd;
                    }
                    Provider::Agy => {
                        dp.agy_tokens = dp.agy_tokens.saturating_add(tm.total_tokens);
                        dp.agy_api_usd += tm.estimated_api_value_usd;
                    }
                    Provider::Grok => {
                        dp.grok_tokens = dp.grok_tokens.saturating_add(tm.total_tokens);
                        dp.grok_api_usd += tm.estimated_api_value_usd;
                    }
                    Provider::Api => {
                        dp.api_tokens = dp.api_tokens.saturating_add(tm.total_tokens);
                        dp.api_usd += tm.estimated_api_value_usd;
                    }
                    Provider::Local => {
                        dp.local_tokens = dp.local_tokens.saturating_add(tm.total_tokens);
                    }
                }
            }
        }

        let card_key = snap
            .account
            .payment_method
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("Unassigned")
            .to_string();
        if acc_projected_total > 0.0 {
            *spend_by_card.entry(card_key).or_insert(0.0) += acc_projected_total;
            *spend_by_provider
                .entry(snap.account.provider.display_name().to_string())
                .or_insert(0.0) += acc_projected_total;
        }

        if let Some(rday) = snap.account.renewal_day.or(snap.detected_renewal_day) {
            if (1..=31).contains(&rday) && fixed_cost > 0.0 {
                let days_until = days_until_renewal(today, rday);
                upcoming_renewals.push(RenewalItem {
                    account_id: snap.account.id.clone(),
                    label: snap.account.label.clone(),
                    provider: snap.account.provider,
                    renewal_day: rday,
                    days_until,
                    amount_usd: fixed_cost,
                    payment_method: snap.account.payment_method.clone(),
                });
            }
        }

        let mut acc_usd_cr = 0.0;
        let mut acc_non_usd_cr = 0.0;
        for credit in &snap.credits {
            if credit.unit.eq_ignore_ascii_case("usd") || credit.unit == "$" {
                acc_usd_cr += credit.remaining.max(0.0);
            } else {
                acc_non_usd_cr += credit.remaining.max(0.0);
            }
        }
        total_usd_credits_remaining += acc_usd_cr;
        total_non_usd_credits_remaining += acc_non_usd_cr;

        let is_live = matches!(
            snap.auth_status,
            AuthStatus::LiveOauth | AuthStatus::LocalAndHook
        );
        if is_live {
            live_accounts += 1;
        }

        let entry = prov_map.entry(snap.account.provider).or_insert(ProvAcc {
            account_count: 0,
            live_count: 0,
            monthly_cost_usd: 0.0,
            projected_monthly_spend_usd: 0.0,
            usd_credits_remaining: 0.0,
            non_usd_credits_remaining: 0.0,
            tokens_today: 0,
            tokens_7d: 0,
            tokens_mtd: 0,
            tokens_30d: 0,
            api_equiv_30d_usd: 0.0,
            api_equiv_mtd_usd: 0.0,
            actual_spend_30d_usd: 0.0,
            actual_spend_mtd_usd: 0.0,
            sum_5h: 0.0,
            cnt_5h: 0,
            sum_weekly: 0.0,
            cnt_weekly: 0,
            best_headroom: None,
        });
        entry.account_count += 1;
        if is_live {
            entry.live_count += 1;
        }
        entry.monthly_cost_usd += fixed_cost;
        entry.projected_monthly_spend_usd += acc_projected_total;
        entry.usd_credits_remaining += acc_usd_cr;
        entry.non_usd_credits_remaining += acc_non_usd_cr;
        entry.tokens_today = entry
            .tokens_today
            .saturating_add(snap.usage.today.total_tokens);
        entry.tokens_7d = entry
            .tokens_7d
            .saturating_add(snap.usage.last_7d.total_tokens);
        entry.tokens_mtd = entry
            .tokens_mtd
            .saturating_add(snap.usage.month_to_date.total_tokens);
        entry.tokens_30d = entry.tokens_30d.saturating_add(acc_tokens_30d);
        entry.api_equiv_30d_usd += api_30d;
        entry.api_equiv_mtd_usd += api_mtd;
        entry.actual_spend_30d_usd += actual_30d;
        entry.actual_spend_mtd_usd += actual_mtd;

        let mut acc_min_rem: Option<f64> = None;
        for b in &snap.buckets {
            let w = b.window.to_ascii_lowercase();
            if w == "5h" || w.contains("hour") {
                entry.sum_5h += b.remaining_percent;
                entry.cnt_5h += 1;
            } else if w == "weekly" || w.contains("7d") || w.contains("week") {
                entry.sum_weekly += b.remaining_percent;
                entry.cnt_weekly += 1;
            }
            acc_min_rem = Some(match acc_min_rem {
                Some(prev) => prev.min(b.remaining_percent),
                None => b.remaining_percent,
            });
        }
        if let Some(rem) = acc_min_rem {
            let replace = match &entry.best_headroom {
                Some((_, _, best)) => rem > *best,
                None => true,
            };
            if replace {
                entry.best_headroom = Some((
                    snap.account.id.clone(),
                    snap.account.label.clone(),
                    rem,
                ));
            }
        }
    }

    upcoming_renewals.sort_by_key(|r| (r.days_until, r.label.clone()));

    let est_today = global_today.estimated_api_value_usd;
    let est_7d = global_7d.estimated_api_value_usd;
    let est_mtd = global_mtd.estimated_api_value_usd;
    let est_30d = global_30d.estimated_api_value_usd;

    let projected_monthly_spend_usd = total_monthly_cost_usd + projected_variable_overage_usd;
    let daily_api_equiv_pace_usd = est_7d / 7.0;
    let projected_30d_api_equiv_usd = daily_api_equiv_pace_usd * 30.0;

    let value_multiplier_30d = if projected_monthly_spend_usd > 0.01 && est_30d > 0.0 {
        Some(est_30d / projected_monthly_spend_usd)
    } else {
        None
    };

    let projected_roi_multiplier =
        if projected_monthly_spend_usd > 0.01 && projected_30d_api_equiv_usd > 0.0 {
            Some(projected_30d_api_equiv_usd / projected_monthly_spend_usd)
        } else {
            None
        };

    let mut by_model_30d: Vec<ModelSpendRow> = global_models
        .into_iter()
        .map(|(model, (tm, alloc_actual))| ModelSpendRow {
            model,
            total_tokens: tm.total_tokens,
            input_tokens: tm.input_tokens,
            output_tokens: tm.output_tokens,
            cache_read_tokens: tm.cache_read_tokens,
            cache_write_tokens: tm.cache_write_tokens,
            turns: tm.turns,
            api_rate_usd: tm.estimated_api_value_usd,
            allocated_actual_usd: alloc_actual,
            share_of_api_spend_pct: if est_30d > 0.0001 {
                (tm.estimated_api_value_usd / est_30d) * 100.0
            } else {
                0.0
            },
        })
        .collect();
    by_model_30d.sort_by(|a, b| {
        b.api_rate_usd
            .partial_cmp(&a.api_rate_usd)
            .unwrap_or(std::cmp::Ordering::Equal)
    });

    let global_token_spend = GlobalTokenSpend {
        today: global_today.clone(),
        last_7d: global_7d.clone(),
        month_to_date: global_mtd.clone(),
        last_30d: global_30d.clone(),
        actual_spend_30d_usd: global_actual_30d,
        actual_spend_mtd_usd: global_actual_mtd,
        api_rate_today_usd: est_today,
        api_rate_7d_usd: est_7d,
        api_rate_mtd_usd: est_mtd,
        api_rate_30d_usd: est_30d,
        api_rate_projected_30d_usd: projected_30d_api_equiv_usd,
        savings_30d_usd: est_30d - global_actual_30d,
        effective_discount_pct: discount_pct(global_actual_30d, est_30d),
        actual_per_mtok_30d_usd: per_mtok(global_actual_30d, global_30d.total_tokens),
        api_per_mtok_30d_usd: per_mtok(est_30d, global_30d.total_tokens),
        by_model_30d,
        daily_30d: daily_map.into_values().collect(),
    };

    let by_provider: Vec<ProviderRollup> = prov_map
        .into_iter()
        .map(|(provider, p)| {
            let (best_id, best_label, best_pct) = match p.best_headroom {
                Some((id, lbl, pct)) => (Some(id), Some(lbl), Some(pct)),
                None => (None, None, None),
            };
            ProviderRollup {
                provider,
                display_name: provider.display_name().to_string(),
                account_count: p.account_count,
                live_count: p.live_count,
                monthly_cost_usd: p.monthly_cost_usd,
                projected_monthly_spend_usd: p.projected_monthly_spend_usd,
                usd_credits_remaining: p.usd_credits_remaining,
                non_usd_credits_remaining: p.non_usd_credits_remaining,
                tokens_today: p.tokens_today,
                tokens_7d: p.tokens_7d,
                tokens_mtd: p.tokens_mtd,
                tokens_30d: p.tokens_30d,
                api_equiv_30d_usd: p.api_equiv_30d_usd,
                api_equiv_mtd_usd: p.api_equiv_mtd_usd,
                actual_spend_30d_usd: p.actual_spend_30d_usd,
                actual_spend_mtd_usd: p.actual_spend_mtd_usd,
                savings_30d_usd: p.api_equiv_30d_usd - p.actual_spend_30d_usd,
                effective_discount_pct: discount_pct(p.actual_spend_30d_usd, p.api_equiv_30d_usd),
                actual_per_mtok_30d_usd: per_mtok(p.actual_spend_30d_usd, p.tokens_30d),
                api_per_mtok_30d_usd: per_mtok(p.api_equiv_30d_usd, p.tokens_30d),
                avg_5h_remaining_pct: if p.cnt_5h > 0 {
                    Some(p.sum_5h / p.cnt_5h as f64)
                } else {
                    None
                },
                avg_weekly_remaining_pct: if p.cnt_weekly > 0 {
                    Some(p.sum_weekly / p.cnt_weekly as f64)
                } else {
                    None
                },
                best_headroom_account_id: best_id,
                best_headroom_label: best_label,
                best_headroom_remaining_pct: best_pct,
            }
        })
        .collect();

    TotalsSummary {
        total_monthly_cost_usd,
        total_annualized_cost_usd: total_monthly_cost_usd * 12.0,
        total_usd_credits_remaining,
        total_non_usd_credits_remaining,
        tokens_today: global_today.total_tokens,
        tokens_7d: global_7d.total_tokens,
        tokens_mtd: global_mtd.total_tokens,
        tokens_30d: global_30d.total_tokens,
        estimated_api_value_today_usd: est_today,
        estimated_api_value_7d_usd: est_7d,
        estimated_api_value_mtd_usd: est_mtd,
        estimated_api_value_30d_usd: est_30d,
        value_multiplier_30d,
        active_accounts: snapshots.len(),
        live_accounts,
        projection: SpendProjection {
            fixed_monthly_subscriptions_usd: total_monthly_cost_usd,
            projected_variable_overage_usd,
            projected_monthly_spend_usd,
            projected_annual_spend_usd: projected_monthly_spend_usd * 12.0,
            daily_api_equiv_pace_usd,
            projected_30d_api_equiv_usd,
            projected_roi_multiplier,
            day_of_month,
            days_in_month,
            upcoming_renewals,
            usage_charges_mtd_usd: usage_charges_mtd,
            usage_charges_projected_usd: usage_charges_projected,
            usage_charges_basis,
            // The providers report the UTC month, not the local one `today` is in.
            usage_charges_reported_usd: crate::connectors::month_charges(snapshots, Utc::now()),
        },
        token_spend: global_token_spend,
        by_provider,
        spend_by_card,
        spend_by_provider,
    }
}

fn days_in_calendar_month(year: i32, month: u32) -> u32 {
    let (next_y, next_m) = if month == 12 {
        (year + 1, 1)
    } else {
        (year, month + 1)
    };
    let start = NaiveDate::from_ymd_opt(year, month, 1).unwrap();
    let end = NaiveDate::from_ymd_opt(next_y, next_m, 1).unwrap();
    (end - start).num_days() as u32
}

fn days_until_renewal(today: NaiveDate, renewal_day: u8) -> i64 {
    let cur_max = days_in_calendar_month(today.year(), today.month());
    let clamped_this = (renewal_day as u32).min(cur_max);
    let this_month_date =
        NaiveDate::from_ymd_opt(today.year(), today.month(), clamped_this).unwrap();
    if this_month_date >= today {
        return (this_month_date - today).num_days();
    }
    let (next_y, next_m) = if today.month() == 12 {
        (today.year() + 1, 1)
    } else {
        (today.year(), today.month() + 1)
    };
    let next_max = days_in_calendar_month(next_y, next_m);
    let clamped_next = (renewal_day as u32).min(next_max);
    let next_date = NaiveDate::from_ymd_opt(next_y, next_m, clamped_next).unwrap();
    (next_date - today).num_days()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{QuotaBucket, UsageSummary};

    fn dummy_claude(id: &str, label: &str, cost: f64, rem_5h: f64, rem_7d: f64) -> AccountSnapshot {
        let mut by_model = BTreeMap::new();
        by_model.insert(
            "claude-opus-4-6".to_string(),
            TokenMetrics {
                input_tokens: 1_000_000,
                output_tokens: 2_000_000,
                total_tokens: 3_000_000,
                turns: 50,
                estimated_api_value_usd: 250.0,
                ..TokenMetrics::default()
            },
        );
        AccountSnapshot {
            account: AccountConfig {
                id: id.into(),
                provider: Provider::Claude,
                label: label.into(),
                account_identifier: Some(format!("{id}@example.com")),
                plan: "Claude Max".into(),
                monthly_cost_usd: cost,
                billing_cycle: BillingCycle::Monthly,
                renewal_day: Some(15),
                payment_method: Some("Amex".into()),
                manual_credits: None,
                cli_path: None,
                profile_dir: None,
                env: BTreeMap::new(),
                enabled: true,
                notes: None,
                rules: Default::default(),
                connector: Default::default(),
            },
            collected_at: "2026-12-09T15:00:00Z".into(),
            auth_status: AuthStatus::LocalAndHook,
            detected_plan: None,
            detected_monthly_cost_usd: None,
            detected_renewal_day: None,
            effective_monthly_cost_usd: 0.0,
            cost_is_auto: false,
            detected_identity: None,
            buckets: vec![
                QuotaBucket {
                    id: "claude-5h".into(),
                    group: "Claude".into(),
                    name: "5-Hour Window".into(),
                    window: "5h".into(),
                    remaining_percent: rem_5h,
                    used_percent: 100.0 - rem_5h,
                    resets_at: None,
                    description: None,
                    source: "claude-statusline".into(),
                },
                QuotaBucket {
                    id: "claude-7d".into(),
                    group: "Claude".into(),
                    name: "7-Day Window".into(),
                    window: "weekly".into(),
                    remaining_percent: rem_7d,
                    used_percent: 100.0 - rem_7d,
                    resets_at: None,
                    description: None,
                    source: "claude-statusline".into(),
                },
            ],
            credits: vec![],
            usage: UsageSummary {
                today: TokenMetrics::default(),
                last_7d: TokenMetrics {
                    total_tokens: 1_000_000,
                    estimated_api_value_usd: 70.0,
                    ..TokenMetrics::default()
                },
                month_to_date: TokenMetrics {
                    total_tokens: 1_200_000,
                    estimated_api_value_usd: 90.0,
                    ..TokenMetrics::default()
                },
                last_30d: TokenMetrics {
                    total_tokens: 3_000_000,
                    estimated_api_value_usd: 250.0,
                    ..TokenMetrics::default()
                },
                by_model_30d: by_model,
                by_day_30d: BTreeMap::new(),
                source: None,
            },
            token_spend: AccountTokenSpend::default(),
            quota_updated_at: None,
            hint: None,
            warnings: vec![],
            reported: None,
        }
    }

    #[test]
    fn rolls_up_three_claude_accounts_actual_vs_api_spend() {
        let mut snaps = vec![
            dummy_claude("claude-1", "Claude #1", 200.0, 20.0, 45.0),
            dummy_claude("claude-2", "Claude #2", 200.0, 92.0, 88.0),
            dummy_claude("claude-3", "Claude #3", 100.0, 60.0, 70.0),
        ];
        let today = NaiveDate::from_ymd_opt(2026, 12, 9).unwrap();
        let totals = compute_totals_on_date(&mut snaps, today);

        assert!((totals.total_monthly_cost_usd - 500.0).abs() < 0.01);
        assert!((totals.token_spend.actual_spend_30d_usd - 500.0).abs() < 0.01);
        assert!((totals.token_spend.api_rate_30d_usd - 750.0).abs() < 0.01);
        assert!((totals.token_spend.savings_30d_usd - 250.0).abs() < 0.01);
        assert!((totals.token_spend.effective_discount_pct.unwrap() - 33.333).abs() < 0.1);
        assert_eq!(totals.token_spend.by_model_30d.len(), 1);
        assert!((totals.token_spend.by_model_30d[0].allocated_actual_usd - 500.0).abs() < 0.01);
        assert_eq!(
            totals.by_provider[0].best_headroom_account_id.as_deref(),
            Some("claude-2")
        );
    }

    #[test]
    fn api_usage_is_spent_money_and_local_usage_adds_nothing() {
        let metered = |id: &str, provider: Provider, cycle: BillingCycle, cost: f64, mtd: f64, d30: f64| {
            let mut s = dummy_claude(id, id, cost, 100.0, 100.0);
            s.account.provider = provider;
            s.account.billing_cycle = cycle;
            s.account.renewal_day = None;
            s.buckets.clear();
            s.usage.by_model_30d.clear();
            s.usage.last_7d.estimated_api_value_usd = mtd / 2.0;
            s.usage.month_to_date.estimated_api_value_usd = mtd;
            s.usage.last_30d.estimated_api_value_usd = d30;
            s
        };
        let mut snaps = vec![
            // Metered only: what its turns cost is all it costs.
            metered("payg", Provider::Api, BillingCycle::PayAsYouGo, 0.0, 9.0, 25.0),
            // A plan with a monthly fee, and usage charged on top.
            metered("plan", Provider::Api, BillingCycle::Monthly, 10.0, 3.0, 4.0),
            // Free credits: the usage is shown, never counted as spent.
            metered("free", Provider::Api, BillingCycle::Free, 0.0, 5.0, 6.0),
            // A rig at home: its monthly cost, and nothing per turn.
            metered("rig", Provider::Local, BillingCycle::Monthly, 30.0, 0.0, 0.0),
        ];
        let today = NaiveDate::from_ymd_opt(2026, 12, 9).unwrap();
        let t = compute_totals_on_date(&mut snaps, today);
        let near = |a: f64, b: f64| (a - b).abs() < 1e-9;
        assert!(near(t.total_monthly_cost_usd, 40.0));
        assert!(near(t.token_spend.actual_spend_30d_usd, 25.0 + 10.0 + 4.0 + 30.0));
        let p = &t.projection;
        assert!(near(p.usage_charges_mtd_usd, 12.0), "the free account's usage is not a charge");
        assert!(p.usage_charges_projected_usd > 12.0);
        assert!(near(p.usage_charges_projected_usd, p.projected_variable_overage_usd));
        assert!(near(p.projected_monthly_spend_usd, 40.0 + p.usage_charges_projected_usd));
        let by = |id: &str| snaps.iter().find(|s| s.account.id == id).unwrap().token_spend.clone();
        assert!(near(by("payg").actual_spend_30d_usd, 25.0));
        assert!(near(by("plan").actual_spend_30d_usd, 14.0));
        assert!(near(by("free").actual_spend_30d_usd, 0.0));
        assert!(near(by("rig").actual_spend_30d_usd, 30.0));
        assert!(near(by("rig").api_rate_30d_usd, 0.0));
    }
}
