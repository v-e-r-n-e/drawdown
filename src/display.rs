use crate::model::{AccountSnapshot, AuthStatus, QuotaBucket, DrawdownReport};
use chrono::{DateTime, Utc};

const RESET: &str = "\x1b[0m";
const BOLD: &str = "\x1b[1m";
const DIM: &str = "\x1b[2m";
const RED: &str = "\x1b[31m";
const GREEN: &str = "\x1b[32m";
const YELLOW: &str = "\x1b[33m";
const BLUE: &str = "\x1b[34m";
const MAGENTA: &str = "\x1b[35m";
const CYAN: &str = "\x1b[36m";

pub fn render_terminal_report(report: &DrawdownReport, use_color: bool) -> String {
    let c = |code: &'static str| if use_color { code } else { "" };
    let mut out = String::new();

    // Header
    out.push_str(&format!(
        "{}{}DRAWDOWN{}  {}AI Subscriptions · Quotas · Credits · Projected Spend{}\n",
        c(BOLD),
        c(CYAN),
        c(RESET),
        c(DIM),
        c(RESET),
    ));
    out.push_str(&format!("{}{}{}\n", c(DIM), "─".repeat(86), c(RESET)));

    // Totals & Spend Projection summary
    let t = &report.totals;
    let p = &t.projection;
    let ts = &t.token_spend;

    let actual_mtok = ts
        .actual_per_mtok_30d_usd
        .map(|v| format!("${v:.3}/M"))
        .unwrap_or_else(|| "—".to_string());
    let api_mtok = ts
        .api_per_mtok_30d_usd
        .map(|v| format!("${v:.3}/M"))
        .unwrap_or_else(|| "—".to_string());
    let discount_str = ts
        .effective_discount_pct
        .map(|d| format!("{d:.1}% off API"))
        .unwrap_or_else(|| {
            if p.projected_monthly_spend_usd > 0.01 {
                "no token logs yet".to_string()
            } else {
                "set monthly costs for ROI".to_string()
            }
        });

    let credits_str = if t.total_usd_credits_remaining > 0.0 && t.total_non_usd_credits_remaining > 0.0
    {
        format!(
            "${:.2} + {:.0} cr",
            t.total_usd_credits_remaining, t.total_non_usd_credits_remaining
        )
    } else if t.total_usd_credits_remaining > 0.0 {
        format!("${:.2}", t.total_usd_credits_remaining)
    } else if t.total_non_usd_credits_remaining > 0.0 {
        format!("{:.0} credits", t.total_non_usd_credits_remaining)
    } else {
        "—".to_string()
    };

    out.push_str(&format!(
        "  {}Projected Spend:{} {}${:.2}/mo{} (${:.0}/yr)  {}[Fixed ${:.2} + Var/Overage ${:.2}]{}\n",
        c(DIM),
        c(RESET),
        c(BOLD),
        p.projected_monthly_spend_usd,
        c(RESET),
        p.projected_annual_spend_usd,
        c(DIM),
        p.fixed_monthly_subscriptions_usd,
        p.projected_variable_overage_usd,
        c(RESET),
    ));
    let sav_col = if ts.savings_30d_usd >= 0.0 {
        c(GREEN)
    } else {
        c(RED)
    };
    out.push_str(&format!(
        "  {}Token Spend 30d:{} Actual {}${:.2}{} ({})  vs  API Rate {}${:.2}{} ({})  ·  Savings {}{:+.2}{} ({})\n",
        c(DIM),
        c(RESET),
        c(BOLD),
        ts.actual_spend_30d_usd,
        c(RESET),
        actual_mtok,
        c(GREEN),
        ts.api_rate_30d_usd,
        c(RESET),
        api_mtok,
        sav_col,
        ts.savings_30d_usd,
        c(RESET),
        discount_str
    ));
    out.push_str(&format!(
        "  {}Tokens & Credits:{} 30d {}{}{} (MTD {} · today {})   {}Credits Avail:{} {}{}{}\n",
        c(DIM),
        c(RESET),
        c(BOLD),
        format_tokens(ts.last_30d.total_tokens),
        c(RESET),
        format_tokens(ts.month_to_date.total_tokens),
        format_tokens(ts.today.total_tokens),
        c(DIM),
        c(RESET),
        c(BOLD),
        credits_str,
        c(RESET),
    ));

    if !t.spend_by_card.is_empty() {
        let cards: Vec<String> = t
            .spend_by_card
            .iter()
            .map(|(card, amt)| format!("{card}: ${amt:.2}/mo"))
            .collect();
        out.push_str(&format!(
            "  {}Cards:{}           {}\n",
            c(DIM),
            c(RESET),
            cards.join("  ·  ")
        ));
    }

    // Combined Provider Rollups (especially helpful when tracking 3+ Claude accounts!)
    if !t.by_provider.is_empty() {
        out.push_str(&format!("\n  {}COMBINED POOLS BY PROVIDER{}\n", c(BOLD), c(RESET)));
        for r in &t.by_provider {
            let avg_5h = r
                .avg_5h_remaining_pct
                .map(|v| format!("5h avg {:>4.0}%", v))
                .unwrap_or_else(|| "5h —".to_string());
            let avg_w = r
                .avg_weekly_remaining_pct
                .map(|v| format!("wk avg {:>4.0}%", v))
                .unwrap_or_else(|| "wk —".to_string());
            let best = match (&r.best_headroom_label, r.best_headroom_remaining_pct) {
                (Some(lbl), Some(pct)) if r.account_count > 1 => {
                    format!("  {}→ Best headroom: {} ({:.0}%){}", c(CYAN), lbl, pct, c(RESET))
                }
                _ => String::new(),
            };
            out.push_str(&format!(
                "  {:<20} ({} acct{})  {:>10}  {:<12}  {:<12}  30d {:>7}{}\n",
                r.display_name,
                r.account_count,
                if r.account_count == 1 { " " } else { "s" },
                format!("${:.2}/mo", r.projected_monthly_spend_usd),
                avg_5h,
                avg_w,
                format_tokens(r.tokens_30d),
                best
            ));
        }
    }

    if !p.upcoming_renewals.is_empty() {
        let next_items: Vec<String> = p
            .upcoming_renewals
            .iter()
            .take(4)
            .map(|r| {
                let when = if r.days_until == 0 {
                    "today".to_string()
                } else {
                    format!("in {}d", r.days_until)
                };
                format!("{} (${:.0} {})", r.label, r.amount_usd, when)
            })
            .collect();
        out.push_str(&format!(
            "\n  {}Next Renewals:{}   {}\n",
            c(DIM),
            c(RESET),
            next_items.join("  ·  ")
        ));
    }

    out.push_str(&format!("{}{}{}\n\n", c(DIM), "─".repeat(86), c(RESET)));

    for snap in &report.accounts {
        render_account(&mut out, snap, use_color);
        out.push('\n');
    }

    out.push_str(&format!(
        "{}Updated {} · Config: {} · `drawdown tui` (terminal UI) or `drawdown serve --open` (web UI){}\n",
        c(DIM),
        report.generated_at,
        report.config_path,
        c(RESET)
    ));

    out
}

fn render_account(out: &mut String, snap: &AccountSnapshot, use_color: bool) {
    let c = |code: &'static str| if use_color { code } else { "" };

    let provider_color = match snap.account.provider {
        crate::model::Provider::Agy => c(BLUE),
        crate::model::Provider::Codex => c(GREEN),
        crate::model::Provider::Claude => c(MAGENTA),
        // Every basic terminal colour is taken: Grok's name is printed plain.
        crate::model::Provider::Grok => "",
        crate::model::Provider::Api => c(CYAN),
        crate::model::Provider::Local => c(DIM),
    };

    let (status_color, status_label) = match snap.auth_status {
        // Grok's limit is read from the log Grok Build writes each time it is used: as fresh as
        // the last Grok session, so not called live.
        AuthStatus::LocalAndHook if snap.account.provider == crate::model::Provider::Grok => {
            (c(CYAN), "FROM GROK LOG")
        }
        AuthStatus::LiveOauth => (c(GREEN), "LIVE OAUTH"),
        AuthStatus::LocalAndHook => (c(CYAN), "LIVE HOOK"),
        AuthStatus::LocalOnly => (c(YELLOW), "LOCAL LOGS"),
        AuthStatus::NeedsAuth => (c(YELLOW), "NEEDS AUTH"),
        AuthStatus::NotInstalled => (c(DIM), "NOT INSTALLED"),
        AuthStatus::Error => (c(RED), "ERROR"),
    };

    let plan_display = snap
        .detected_plan
        .as_deref()
        .filter(|s| !s.is_empty())
        .or_else(|| {
            if snap.account.plan.is_empty() {
                None
            } else {
                Some(snap.account.plan.as_str())
            }
        })
        .unwrap_or("Subscription");

    let cost_part = if snap.effective_monthly_cost_usd > 0.0 {
        if snap.cost_is_auto {
            format!("${:.2}/mo (auto)", snap.effective_monthly_cost_usd)
        } else {
            format!("${:.2}/mo", snap.effective_monthly_cost_usd)
        }
    } else {
        "$0/mo".to_string()
    };

    let ident = snap
        .detected_identity
        .as_deref()
        .or(snap.account.account_identifier.as_deref());

    let mut meta_parts = vec![plan_display.to_string(), cost_part];
    if let Some(ref card) = snap.account.payment_method {
        if !card.trim().is_empty() {
            meta_parts.push(card.clone());
        }
    }
    if let Some(day) = snap.account.renewal_day.or(snap.detected_renewal_day) {
        meta_parts.push(format!("renews day {day}"));
    }
    if let Some(ref prof) = snap.account.profile_dir {
        meta_parts.push(prof.clone());
    }

    let ident_str = ident
        .map(|i| format!(" {}<{}>{}", c(CYAN), i, c(RESET)))
        .unwrap_or_default();

    out.push_str(&format!(
        "{}{}[{}]{} {}{}{}{}  {}[{}]{}  {}{}{}\n",
        c(BOLD),
        provider_color,
        snap.account.provider.as_str().to_uppercase(),
        c(RESET),
        c(BOLD),
        snap.account.label,
        c(RESET),
        ident_str,
        status_color,
        status_label,
        c(RESET),
        c(DIM),
        meta_parts.join(" · "),
        c(RESET),
    ));

    if !snap.buckets.is_empty() {
        for b in &snap.buckets {
            render_bucket(out, b, use_color);
        }
    }

    if !snap.credits.is_empty() {
        for cr in &snap.credits {
            let label = cr.label.as_deref().unwrap_or("Credits");
            let val_str = if cr.unlimited {
                "Unlimited".to_string()
            } else if cr.unit.eq_ignore_ascii_case("usd") || cr.unit == "$" {
                if let Some(tot) = cr.total {
                    format!("${:.2} / ${:.2}", cr.remaining, tot)
                } else {
                    format!("${:.2}", cr.remaining)
                }
            } else if let Some(tot) = cr.total {
                format!("{:.1} / {:.1} {}", cr.remaining, tot, cr.unit)
            } else {
                format!("{:.1} {}", cr.remaining, cr.unit)
            };
            out.push_str(&format!(
                "  {}Credits:{} {:<22} {}{}{} {}({}){}\n",
                c(DIM),
                c(RESET),
                label,
                c(BOLD),
                val_str,
                c(RESET),
                c(DIM),
                cr.source,
                c(RESET)
            ));
        }
    }

    if snap.usage.last_30d.total_tokens > 0 || snap.token_spend.actual_spend_30d_usd > 0.0 {
        let s = &snap.token_spend;
        let am = s
            .actual_per_mtok_30d_usd
            .map(|v| format!("${v:.3}/M"))
            .unwrap_or_else(|| "—".into());
        let ap = s
            .api_per_mtok_30d_usd
            .map(|v| format!("${v:.3}/M"))
            .unwrap_or_else(|| "—".into());
        out.push_str(&format!(
            "  {}Tokens:{}  today {} · MTD {} · 30d {}  |  Actual {}${:.2}{} ({}) vs API {}${:.2}{} ({})\n",
            c(DIM),
            c(RESET),
            format_tokens(snap.usage.today.total_tokens),
            format_tokens(snap.usage.month_to_date.total_tokens),
            format_tokens(snap.usage.last_30d.total_tokens),
            c(BOLD),
            s.actual_spend_30d_usd,
            c(RESET),
            am,
            c(GREEN),
            s.api_rate_30d_usd,
            c(RESET),
            ap,
        ));
    }

    if let Some(r) = &snap.reported {
        out.push_str(&format!("  {}Reported:{} {}\n", c(DIM), c(RESET), reported_line(r)));
    }

    if let Some(ref hint) = snap.hint {
        out.push_str(&format!("  {}→ {}{}\n", c(YELLOW), hint, c(RESET)));
    }
    for w in &snap.warnings {
        out.push_str(&format!("  {}! {}{}\n", c(DIM), w, c(RESET)));
    }
}

/// What a provider or a model server reported, beside the logs: "OpenRouter: $41.27 left · $58.73
/// spent this month, logs $55.10, $3.63 unattributed".
fn reported_line(r: &crate::model::Reported) -> String {
    let who = match r.source.as_str() {
        "openrouter" => "OpenRouter",
        "fireworks" => "Fireworks",
        "venice" => "Venice",
        "metrics" => "Server metrics",
        other => other,
    };
    if let Some(e) = &r.error {
        return format!("{who}: {e}");
    }
    let mut parts = Vec::new();
    if let Some(b) = r.balance_usd {
        parts.push(format!("${b:.2} left"));
    }
    if let Some(s) = r.spend_usd {
        let period = match (r.spend_period.as_deref(), r.spend_since.as_deref()) {
            (Some("month"), _) => " this month".to_string(),
            (Some("lifetime"), _) => " in all".to_string(),
            (_, Some(since)) => format!(" since {since}"),
            _ => String::new(),
        };
        let mut p = format!("${s:.2} spent{period}");
        if let (Some(l), Some(u)) = (r.logs_usd, r.unattributed_usd) {
            p.push_str(&format!(", logs ${l:.2}, ${u:.2} unattributed"));
        }
        parts.push(p);
    }
    if let Some(t) = r.served_tokens {
        let since = r
            .served_since
            .as_deref()
            .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
            .map(|d| format!(" since {}", d.with_timezone(&chrono::Local).format("%-d %b %H:%M")))
            .unwrap_or_default();
        let mut p = format!("{} tokens served{since}", format_tokens(t));
        if let (Some(l), Some(u)) = (r.logs_tokens, r.unattributed_tokens) {
            p.push_str(&format!(", logs {}, {} unattributed", format_tokens(l), format_tokens(u)));
        }
        parts.push(p);
    }
    if parts.is_empty() {
        parts.push("nothing to report".into());
    }
    format!("{who}: {}", parts.join(" · "))
}

fn render_bucket(out: &mut String, b: &QuotaBucket, use_color: bool) {
    let c = |code: &'static str| if use_color { code } else { "" };
    let bar_width = 22usize;
    let filled = ((b.remaining_percent / 100.0) * bar_width as f64).round() as usize;
    let filled = filled.min(bar_width);
    let empty = bar_width - filled;

    let bar_color = if b.remaining_percent >= 50.0 {
        c(GREEN)
    } else if b.remaining_percent >= 20.0 {
        c(YELLOW)
    } else {
        c(RED)
    };

    let reset_str = b
        .resets_at
        .as_deref()
        .map(format_countdown)
        .unwrap_or_else(|| "—".to_string());

    let label = format!("{} · {}", b.group, b.window);
    out.push_str(&format!(
        "  {:<28} {}{}{}{}{}{} {:>5.1}% left  {}resets {}{}\n",
        truncate(&label, 28),
        bar_color,
        "█".repeat(filled),
        c(DIM),
        "░".repeat(empty),
        c(RESET),
        "",
        b.remaining_percent,
        c(DIM),
        reset_str,
        c(RESET)
    ));
}

pub fn format_tokens(n: u64) -> String {
    if n >= 1_000_000_000 {
        format!("{:.2}B", n as f64 / 1_000_000_000.0)
    } else if n >= 1_000_000 {
        format!("{:.2}M", n as f64 / 1_000_000.0)
    } else if n >= 1_000 {
        format!("{:.1}K", n as f64 / 1_000.0)
    } else {
        n.to_string()
    }
}

pub fn format_countdown(iso: &str) -> String {
    let Ok(dt) = DateTime::parse_from_rfc3339(iso) else {
        return iso.to_string();
    };
    let delta = dt.with_timezone(&Utc) - Utc::now();
    let secs = delta.num_seconds();
    if secs <= 0 {
        return "now".to_string();
    }
    let days = secs / 86_400;
    let hours = (secs % 86_400) / 3_600;
    let mins = (secs % 3_600) / 60;
    if days > 0 {
        format!("in {days}d {hours}h")
    } else if hours > 0 {
        format!("in {hours}h {mins}m")
    } else {
        format!("in {mins}m")
    }
}

fn truncate(s: &str, max_chars: usize) -> String {
    let count = s.chars().count();
    if count <= max_chars {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max_chars.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}

/* ------------------------------------------------ projects and sessions (usage ledger) */

fn ledger_when(iso: &str) -> String {
    crate::insight::parse_ms(iso)
        .map(crate::insight::when)
        .unwrap_or_else(|| iso.to_string())
}

fn estimate_footer(c: &dyn Fn(&'static str) -> &'static str) -> String {
    format!(
        "{}Dollars are estimates at API list prices ({}), not what a subscription charges.{}\n",
        c(DIM),
        crate::pricing::PRICES_AS_OF,
        c(RESET)
    )
}

/// `drawdown projects`: usage by project folder over the last `days` days, most expensive first.
pub fn render_projects(projects: &[crate::model::ProjectUsage], days: u32, use_color: bool) -> String {
    let c = |code: &'static str| if use_color { code } else { "" };
    let mut out = format!(
        "{}Usage by project, last {}{}\n\n",
        c(BOLD),
        crate::insight::plural(days as usize, "day", "days"),
        c(RESET)
    );
    if projects.is_empty() {
        out.push_str("No turns recorded in this period.\n");
        return out;
    }
    out.push_str(&format!(
        "{}  {:<26} {:>9} {:>7} {:>10} {:>6}  {:<18} {}{}\n",
        c(DIM),
        "Project",
        "Tokens",
        "Turns",
        "API rate",
        "Share",
        "Last active",
        "Split",
        c(RESET)
    ));
    for p in projects {
        let split = if p.by_account.len() > 1 {
            let mut parts: Vec<String> = p
                .by_account
                .iter()
                .take(3)
                .map(|s| format!("{} {}", s.label, crate::insight::usd(s.api_rate_usd)))
                .collect();
            if p.by_account.len() > 3 {
                parts.push(format!("{} more", p.by_account.len() - 3));
            }
            parts.join(", ")
        } else {
            p.by_provider
                .iter()
                .map(|s| s.label.clone())
                .collect::<Vec<_>>()
                .join(", ")
        };
        out.push_str(&format!(
            "  {}{:<26}{} {:>9} {:>7} {:>10} {:>5}%  {:<18} {}{}{}\n",
            c(CYAN),
            truncate(&p.name, 26),
            c(RESET),
            format_tokens(p.total_tokens),
            crate::insight::commas(p.turns),
            crate::insight::usd(p.api_rate_usd),
            crate::insight::pct(p.share_pct),
            truncate(&ledger_when(&p.last_active), 18),
            c(DIM),
            split,
            c(RESET)
        ));
    }
    out.push('\n');
    out.push_str(&estimate_footer(&c));
    out
}

/// `drawdown sessions`: the most expensive sessions over the last `days` days.
pub fn render_sessions(
    sessions: &[crate::model::SessionUsage],
    days: u32,
    project: Option<&str>,
    use_color: bool,
) -> String {
    let c = |code: &'static str| if use_color { code } else { "" };
    let scope = project.map(|p| format!(" in {p}")).unwrap_or_default();
    let mut out = format!(
        "{}Sessions{scope}, last {}, most expensive first{}\n\n",
        c(BOLD),
        crate::insight::plural(days as usize, "day", "days"),
        c(RESET)
    );
    if sessions.is_empty() {
        out.push_str("No sessions recorded in this period.\n");
        return out;
    }
    out.push_str(&format!(
        "{}  {:<10} {:<7} {:<20} {:<18} {:<18} {:>6} {:>9} {:>10}  {}{}\n",
        c(DIM),
        "Session",
        "Tool",
        "Project",
        "Account",
        "Last turn",
        "Turns",
        "Tokens",
        "API rate",
        "Model",
        c(RESET)
    ));
    for s in sessions {
        out.push_str(&format!(
            "  {:<10} {:<7} {}{:<20}{} {:<18} {:<18} {:>6} {:>9} {:>10}  {}{}{}\n",
            truncate(&s.id, 10),
            crate::insight::provider_name(s.provider),
            c(CYAN),
            truncate(&s.project, 20),
            c(RESET),
            truncate(&s.account_label, 18),
            truncate(&ledger_when(&s.last_at), 18),
            crate::insight::commas(s.turns),
            format_tokens(s.total_tokens),
            crate::insight::usd(s.api_rate_usd),
            c(DIM),
            s.model,
            c(RESET)
        ));
    }
    out.push('\n');
    out.push_str(&estimate_footer(&c));
    out
}
