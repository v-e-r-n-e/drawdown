//! Which account to use next. drawdown only suggests: it never switches accounts or rotates them
//! by itself, a deliberate product decision.
//!
//! Accounts are ranked by where they will stand at their reset, not by percent left now. For each
//! limit on all models, the pace (`insight::pace_of`) projects how much will still be unused when it
//! resets; spread over the hours until then, that is how fast the account's spare capacity has to
//! be used before it expires. The limit with the least of it binds the account. So an account with
//! 40% left that resets in an hour (spare capacity about to expire) beats one with 60% left that
//! resets in six days and is being burned fast (no spare capacity at all).

use crate::insight::{
    all_limits, countdown, limit_name, pct, provider_name, real_accounts, state_of, tick_time, when,
    win_ms, Limit, PaceKind, Status, PROVIDER_ORDER,
};
use crate::model::{AccountSnapshot, DrawdownReport, Provider};
use chrono::{SecondsFormat, TimeZone, Utc};
use serde::{Deserialize, Serialize};

const HOUR: i64 = 3_600_000;
/// Below this an account is about to be spent.
const NEARLY_SPENT: f64 = 3.0;

/// The limit that binds an account.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Binding {
    pub bucket_id: String,
    pub name: String,
    pub window: String,
    pub remaining_pct: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resets_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hours_to_reset: Option<f64>,
    /// Percent of this limit projected to be left unused at its reset at the current pace.
    /// Negative when it is on course to run out first. Equal to `remaining_pct` when the reset
    /// time is unknown or the window has barely started.
    pub projected_unused_pct: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runs_out_at: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Choice {
    pub account_id: String,
    pub label: String,
    pub provider: Provider,
    /// False when the binding limit is spent, nearly spent, or runs out within the hour.
    pub usable: bool,
    /// Projected unused percent per hour until the binding limit resets: higher means more spare
    /// capacity expiring sooner. Ranks usable accounts.
    pub score: f64,
    pub binding: Binding,
    /// When an unusable account is back.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub back_at: Option<String>,
    /// Model-specific limits that are spent while the account itself has room, and the like.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
    pub command: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Unranked {
    pub account_id: String,
    pub label: String,
    pub provider: Provider,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Routing {
    /// The suggested account, if any account has room.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub best: Option<String>,
    /// The command that starts it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    /// Why, in one sentence.
    pub reason: String,
    /// Every account with a live reading, best first: usable ones by score, then the rest by
    /// when they are back.
    pub ranked: Vec<Choice>,
    /// Accounts with no live reading to rank.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unranked: Vec<Unranked>,
    /// When every account of one provider is on course to run out before it resets and another
    /// provider has room, a sentence that says so.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cross_provider: Vec<String>,
}

fn iso(ms: i64) -> String {
    Utc.timestamp_millis_opt(ms)
        .single()
        .map(|d| d.to_rfc3339_opts(SecondsFormat::Secs, true))
        .unwrap_or_default()
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

/// Where one limit will stand at its reset.
struct Assessment<'a> {
    x: &'a Limit<'a>,
    projected: f64,
    hours: Option<f64>,
    score: f64,
    usable: bool,
    runs_out: Option<i64>,
    reset: Option<i64>,
}

fn assess<'a>(x: &'a Limit<'a>, now: i64) -> Assessment<'a> {
    let rem = x.b.remaining_percent;
    let (projected, hours, runs_out, reset) = match x.pace {
        None => (rem, None, None, None),
        Some(p) => {
            let hours = (p.reset - now) as f64 / HOUR as f64;
            let projected = match p.kind {
                PaceKind::Spent => 0.0,
                PaceKind::Fresh => rem,
                // What `pace_of` computes as spare (or shortfall): 100 - used / elapsed.
                PaceKind::Ok { spare } => spare,
                PaceKind::Short { .. } => 100.0 - x.b.used_percent / p.elapsed.max(1e-6),
            };
            let out = match p.kind {
                PaceKind::Short { out_at, .. } => Some(out_at),
                _ => None,
            };
            (projected, Some(hours), out, Some(p.reset))
        }
    };
    // With no reset known, assume the capacity lasts the window's full length.
    let span = hours.unwrap_or_else(|| win_ms(&x.b.window).unwrap_or(7 * 24 * HOUR) as f64 / HOUR as f64);
    let usable = x.status != Status::Spent
        && rem >= NEARLY_SPENT
        && !runs_out.is_some_and(|o| o - now < HOUR);
    Assessment { x, projected, hours, score: projected / span.max(1.0), usable, runs_out, reset }
}

/// The limit that binds a set of limits: any that blocks use, else the one with the least spare
/// capacity per hour.
fn binding_of<'a>(set: Vec<Assessment<'a>>) -> Option<Assessment<'a>> {
    set.into_iter().min_by(|a, b| {
        a.usable
            .cmp(&b.usable)
            .then(a.score.total_cmp(&b.score))
            .then(a.x.b.remaining_percent.total_cmp(&b.x.b.remaining_percent))
    })
}

fn binding_json(a: &Assessment) -> Binding {
    Binding {
        bucket_id: a.x.b.id.clone(),
        name: limit_name(a.x),
        window: a.x.b.window.clone(),
        remaining_pct: a.x.b.remaining_percent,
        resets_at: a.reset.map(iso),
        hours_to_reset: a.hours.map(|h| (h * 10.0).round() / 10.0),
        projected_unused_pct: (a.projected * 10.0).round() / 10.0,
        runs_out_at: a.runs_out.map(iso),
    }
}

fn unranked_reason(snap: &AccountSnapshot) -> String {
    let (label, _, _) = state_of(snap);
    if label == "Live" {
        "no limits reported".into()
    } else {
        label.to_lowercase()
    }
}

/// Rank every account. `filter` keeps one provider's accounts in the result; the cross-provider
/// note always looks at all of them.
pub fn plan(report: &DrawdownReport, filter: Option<Provider>, now: i64) -> Routing {
    let limits = all_limits(report, None, now);
    let mut ranked: Vec<Choice> = Vec::new();
    let mut unranked = Vec::new();

    for snap in real_accounts(report, None) {
        let mine: Vec<&Limit> = limits.iter().filter(|x| x.snap.account.id == snap.account.id).collect();
        if mine.is_empty() {
            unranked.push(Unranked {
                account_id: snap.account.id.clone(),
                label: snap.account.label.clone(),
                provider: snap.account.provider,
                reason: unranked_reason(snap),
            });
            continue;
        }
        let main: Vec<&Limit> = mine.iter().copied().filter(|x| x.group.is_empty()).collect();
        let mut notes = Vec::new();
        let chosen = if !main.is_empty() {
            binding_of(main.iter().map(|x| assess(x, now)).collect())
        } else {
            // No limit covers every model (Antigravity has one per model family): the account is
            // as good as its best family.
            let mut groups: Vec<&str> = mine.iter().map(|x| x.group.as_str()).collect();
            groups.sort();
            groups.dedup();
            groups
                .into_iter()
                .filter_map(|g| binding_of(mine.iter().filter(|x| x.group == g).map(|x| assess(x, now)).collect()))
                .max_by(|a, b| a.usable.cmp(&b.usable).then(a.score.total_cmp(&b.score)))
        };
        let Some(bind) = chosen else {
            continue;
        };
        for x in mine.iter().filter(|x| !x.group.is_empty() && x.status == Status::Spent) {
            if !main.is_empty() || x.group != bind.x.group {
                let back = x.pace.map(|p| format!(" It resets {}.", when(p.reset))).unwrap_or_default();
                notes.push(format!("{} is spent; other models still work.{back}", limit_name(x)));
            }
        }
        ranked.push(Choice {
            account_id: snap.account.id.clone(),
            label: snap.account.label.clone(),
            provider: snap.account.provider,
            usable: bind.usable,
            score: round2(bind.score),
            binding: binding_json(&bind),
            back_at: (!bind.usable).then_some(bind.reset).flatten().map(iso),
            notes,
            command: format!("drawdown run {}", snap.account.id),
        });
    }

    ranked.sort_by(|a, b| {
        b.usable.cmp(&a.usable).then_with(|| {
            if a.usable {
                b.score.total_cmp(&a.score)
            } else {
                let back = |c: &Choice| c.back_at.clone().unwrap_or_else(|| "~".into());
                back(a).cmp(&back(b))
            }
        })
    });

    let cross_provider = cross_provider_notes(&ranked);
    if let Some(p) = filter {
        ranked.retain(|c| c.provider == p);
        unranked.retain(|u| u.provider == p);
    }
    let best = ranked.first().filter(|c| c.usable);
    let reason = match best {
        Some(c) => reason_for(c, now),
        None => match ranked.iter().find(|c| c.back_at.is_some()) {
            Some(c) => format!(
                "No account has room right now. {} is back first, {}.",
                c.label,
                c.back_at.as_deref().and_then(crate::insight::parse_ms).map(when).unwrap_or_default()
            ),
            None if ranked.is_empty() => "No account has a live reading to rank yet.".into(),
            None => "No account has room right now.".into(),
        },
    };
    Routing {
        best: best.map(|c| c.account_id.clone()),
        command: best.map(|c| c.command.clone()),
        reason,
        ranked,
        unranked,
        cross_provider,
    }
}

fn reason_for(c: &Choice, now: i64) -> String {
    let b = &c.binding;
    let reset = b.resets_at.as_deref().and_then(crate::insight::parse_ms);
    match reset {
        None => format!(
            "{} has {}% left; the provider has not said when it resets.",
            b.name,
            pct(b.remaining_pct)
        ),
        Some(r) if b.projected_unused_pct > 0.0 => format!(
            "{} is on course to reach its reset {} with about {}% unused, the most spare capacity for the time left.",
            b.name,
            when(r),
            pct(b.projected_unused_pct)
        ),
        Some(r) => {
            let out = b.runs_out_at.as_deref().and_then(crate::insight::parse_ms);
            match out {
                Some(o) => format!(
                    "{} has the most room for the time left, but at this pace it runs out {}, {} before it resets.",
                    b.name,
                    when(o),
                    countdown(r - o)
                ),
                None => format!("{} has the most room for the time left; it resets in {}.", b.name, countdown(r - now)),
            }
        }
    }
}

/// "Every Claude account is on course to run out before it resets. Codex has room: ..."
fn cross_provider_notes(ranked: &[Choice]) -> Vec<String> {
    let mut out = Vec::new();
    for p in PROVIDER_ORDER {
        let mine: Vec<&Choice> = ranked.iter().filter(|c| c.provider == p).collect();
        if mine.is_empty() {
            continue;
        }
        let short = mine.iter().all(|c| !c.usable || c.binding.projected_unused_pct < 0.0);
        if !short {
            continue;
        }
        let Some(other) = ranked
            .iter()
            .find(|c| c.provider != p && c.usable && c.binding.projected_unused_pct > 0.0)
        else {
            continue;
        };
        let lead = if mine.len() == 1 {
            format!("{}, your only {} account, is", mine[0].label, provider_name(p))
        } else {
            format!("Every {} account is", provider_name(p))
        };
        out.push(format!(
            "{lead} on course to run out before it resets. {} has room: {} ({}).",
            provider_name(other.provider),
            other.command,
            other.label
        ));
    }
    out
}

/* --------------------------------------------------------------- terminal */

pub fn render(r: &Routing, color: bool, now: i64) -> String {
    let c = |code: &'static str| if color { code } else { "" };
    let (bold, dim, reset, green, yellow, red) =
        (c("\x1b[1m"), c("\x1b[2m"), c("\x1b[0m"), c("\x1b[32m"), c("\x1b[33m"), c("\x1b[31m"));
    let mut out = String::new();
    match (&r.best, &r.command) {
        (Some(_), Some(cmd)) => {
            let c0 = &r.ranked[0];
            out.push_str(&format!(
                "{bold}Use {} next ({}):{reset}  {cmd}\n",
                c0.label,
                provider_name(c0.provider)
            ));
        }
        _ => out.push_str(&format!("{bold}No account to suggest.{reset}\n")),
    }
    out.push_str(&format!("{}\n", r.reason));
    for note in &r.cross_provider {
        out.push_str(&format!("{yellow}{note}{reset}\n"));
    }
    if !r.ranked.is_empty() {
        out.push_str(&format!(
            "\n{dim}  {:<3}{:<22}{:<13}{:<26}{:>5}  {:<20} {}{reset}\n",
            "#", "ACCOUNT", "PROVIDER", "LIMIT THAT BINDS", "LEFT", "RESETS", "AT RESET"
        ));
        for (i, ch) in r.ranked.iter().enumerate() {
            let b = &ch.binding;
            let reset_at = b.resets_at.as_deref().and_then(crate::insight::parse_ms);
            let len = win_ms(&b.window).unwrap_or(0);
            let resets = reset_at
                .map(|t| format!("{} ({})", tick_time(t, len), countdown(t - now)))
                .unwrap_or_else(|| "not reported".into());
            let at_reset = if !ch.usable {
                match ch.back_at.as_deref().and_then(crate::insight::parse_ms) {
                    Some(t) if b.remaining_pct <= 0.5 => format!("{red}spent, back {}{reset}", when(t)),
                    Some(t) => format!("{red}nearly spent, back {}{reset}", when(t)),
                    None => format!("{red}spent{reset}"),
                }
            } else if let Some(o) = b.runs_out_at.as_deref().and_then(crate::insight::parse_ms) {
                format!("{yellow}runs out {}{reset}", when(o))
            } else if reset_at.is_some() {
                format!("{green}~{}% unused{reset}", pct(b.projected_unused_pct))
            } else {
                String::new()
            };
            let what = if b.name.starts_with(&ch.label) {
                b.name[ch.label.len()..].trim().to_string()
            } else {
                b.name.clone()
            };
            let row_style = if i == 0 && ch.usable { bold } else { "" };
            out.push_str(&format!(
                "  {row_style}{:<3}{:<22}{:<13}{:<26}{:>4}%{reset}  {:<20} {}\n",
                i + 1,
                truncate(&ch.label, 21),
                provider_name(ch.provider),
                truncate(&what, 25),
                pct(b.remaining_pct),
                resets,
                at_reset
            ));
            for n in &ch.notes {
                out.push_str(&format!("     {dim}{n}{reset}\n"));
            }
        }
    }
    if !r.unranked.is_empty() {
        let names: Vec<String> = r.unranked.iter().map(|u| format!("{} ({})", u.label, u.reason)).collect();
        out.push_str(&format!("\n{dim}Not ranked: {}{reset}\n", names.join(", ")));
    }
    out.push_str(&format!("\n{dim}A suggestion only: drawdown never switches accounts for you.{reset}\n"));
    out
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let mut t: String = s.chars().take(max.saturating_sub(1)).collect();
        t.push('…');
        t
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::model::{
        AccountConfig, AccountTokenSpend, AuthStatus, BillingCycle, QuotaBucket, TotalsSummary, UsageSummary,
    };
    use std::collections::BTreeMap;

    pub const NOW: i64 = 1_796_000_000_000;
    pub const H: i64 = HOUR;

    pub fn bucket(id: &str, group: &str, window: &str, left: f64, reset_in: Option<i64>) -> QuotaBucket {
        QuotaBucket {
            id: id.into(),
            group: group.into(),
            name: id.into(),
            window: window.into(),
            remaining_percent: left,
            used_percent: 100.0 - left,
            resets_at: reset_in.map(|d| iso(NOW + d)),
            description: None,
            source: "test".into(),
        }
    }

    pub fn account(id: &str, provider: Provider, buckets: Vec<QuotaBucket>) -> AccountSnapshot {
        AccountSnapshot {
            account: AccountConfig {
                id: id.into(),
                provider,
                label: id.to_uppercase(),
                account_identifier: None,
                plan: String::new(),
                monthly_cost_usd: 0.0,
                billing_cycle: BillingCycle::Monthly,
                renewal_day: None,
                payment_method: None,
                manual_credits: None,
                cli_path: None,
                profile_dir: None,
                env: BTreeMap::new(),
                enabled: true,
                notes: None,
                rules: Default::default(),
                connector: Default::default(),
            },
            collected_at: iso(NOW),
            auth_status: AuthStatus::LocalAndHook,
            detected_plan: None,
            detected_monthly_cost_usd: None,
            detected_renewal_day: None,
            effective_monthly_cost_usd: 0.0,
            cost_is_auto: false,
            detected_identity: None,
            buckets,
            credits: vec![],
            usage: UsageSummary::default(),
            token_spend: AccountTokenSpend::default(),
            quota_updated_at: None,
            hint: None,
            warnings: vec![],
            reported: None,
        }
    }

    pub fn report(accounts: Vec<AccountSnapshot>) -> DrawdownReport {
        let totals: TotalsSummary = crate::providers::compute_totals_on_date(
            &mut [],
            chrono::NaiveDate::from_ymd_opt(2026, 12, 10).unwrap(),
        );
        DrawdownReport {
            generated_at: iso(NOW),
            config_path: "/home/u/.config/drawdown/config.json".into(),
            totals,
            accounts,
            claude_shared_profile: None,
            waste: None,
            routing: None,
            alerts: Vec::new(),
            breakdown: Default::default(),
            records: None,
            sources: Vec::new(),
        }
    }

    const WEEK: i64 = 7 * 24 * H;

    #[test]
    fn spare_capacity_about_to_expire_beats_more_left_that_is_being_burned() {
        // A: 40% left, resets in an hour (window almost over, so the pace is gentle).
        // B: 60% left, resets in six days, but 40% went in the first day: on course to run short.
        let r = report(vec![
            account("b", Provider::Claude, vec![bucket("claude-7d", "Claude", "weekly", 60.0, Some(6 * 24 * H))]),
            account("a", Provider::Claude, vec![bucket("claude-7d", "Claude", "weekly", 40.0, Some(H))]),
        ]);
        let plan = plan(&r, None, NOW);
        let order: Vec<&str> = plan.ranked.iter().map(|c| c.account_id.as_str()).collect();
        assert_eq!(order, vec!["a", "b"]);
        assert_eq!(plan.best.as_deref(), Some("a"));
        assert_eq!(plan.command.as_deref(), Some("drawdown run a"));
        assert!(plan.ranked[1].binding.projected_unused_pct < 0.0);
        assert!(plan.reason.starts_with("A weekly is on course to reach its reset"));
    }

    #[test]
    fn the_tightest_all_models_window_binds_and_spent_accounts_go_last() {
        let r = report(vec![
            // 5-hour window healthy, weekly nearly gone and burning: the weekly binds.
            account(
                "x",
                Provider::Claude,
                vec![
                    bucket("claude-5h", "Claude", "5h", 90.0, Some(4 * H)),
                    bucket("claude-7d", "Claude", "weekly", 20.0, Some(5 * 24 * H)),
                ],
            ),
            // Spent, back in two hours.
            account("y", Provider::Claude, vec![bucket("claude-5h", "Claude", "5h", 0.0, Some(2 * H))]),
            // Untouched all week.
            account("z", Provider::Claude, vec![bucket("claude-7d", "Claude", "weekly", 100.0, Some(WEEK - H))]),
        ]);
        let plan = plan(&r, None, NOW);
        let order: Vec<&str> = plan.ranked.iter().map(|c| c.account_id.as_str()).collect();
        assert_eq!(order, vec!["z", "x", "y"]);
        assert_eq!(plan.ranked[1].binding.bucket_id, "claude-7d");
        assert!(!plan.ranked[2].usable);
        assert_eq!(plan.ranked[2].back_at, Some(iso(NOW + 2 * H)));
    }

    #[test]
    fn a_spent_model_limit_is_a_note_not_a_block() {
        let r = report(vec![account(
            "p",
            Provider::Claude,
            vec![
                bucket("claude-7d", "Claude", "weekly", 60.0, Some(3 * 24 * H)),
                bucket("claude-7d-fable", "Claude Fable", "weekly", 0.0, Some(3 * 24 * H)),
            ],
        )]);
        let plan = plan(&r, None, NOW);
        assert!(plan.ranked[0].usable);
        assert_eq!(plan.ranked[0].binding.bucket_id, "claude-7d");
        assert!(plan.ranked[0].notes[0].starts_with("Fable weekly on P is spent; other models still work. It resets on "));
    }

    #[test]
    fn says_so_when_one_provider_is_short_and_another_has_room() {
        let r = report(vec![
            account("c1", Provider::Claude, vec![bucket("claude-7d", "Claude", "weekly", 10.0, Some(5 * 24 * H))]),
            account("c2", Provider::Claude, vec![bucket("claude-7d", "Claude", "weekly", 0.0, Some(3 * 24 * H))]),
            account("x1", Provider::Codex, vec![bucket("codex-primary", "Codex", "weekly", 90.0, Some(3 * 24 * H))]),
            account("g1", Provider::Agy, vec![]),
        ]);
        let plan = plan(&r, None, NOW);
        assert_eq!(plan.best.as_deref(), Some("x1"));
        assert_eq!(plan.cross_provider.len(), 1);
        assert!(plan.cross_provider[0].starts_with("Every Claude account is on course to run out"));
        assert!(plan.cross_provider[0].contains("drawdown run x1"));
        assert_eq!(plan.unranked[0].account_id, "g1");
        // Asking for Claude only: the best of a short lot, said plainly, and the note still points
        // elsewhere.
        let only = super::plan(&r, Some(Provider::Claude), NOW);
        assert_eq!(only.best.as_deref(), Some("c1"));
        assert_eq!(only.ranked.len(), 2);
        assert!(only.reason.starts_with("C1 weekly has the most room for the time left, but at this pace it runs out"));
        assert_eq!(only.cross_provider.len(), 1);
        // Nothing usable at all.
        let r = report(vec![account(
            "c2",
            Provider::Claude,
            vec![bucket("claude-7d", "Claude", "weekly", 0.0, Some(3 * 24 * H))],
        )]);
        let none = super::plan(&r, None, NOW);
        assert_eq!(none.best, None);
        assert!(none.reason.starts_with("No account has room right now. C2 is back first"));
    }

    #[test]
    fn a_family_limited_account_is_as_good_as_its_best_family() {
        let r = report(vec![account(
            "g",
            Provider::Agy,
            vec![
                bucket("gemini-weekly", "Gemini Models", "weekly", 80.0, Some(3 * 24 * H)),
                bucket("3p-weekly", "Claude and GPT models", "weekly", 0.0, Some(3 * 24 * H)),
            ],
        )]);
        let plan = plan(&r, None, NOW);
        assert!(plan.ranked[0].usable);
        assert_eq!(plan.ranked[0].binding.bucket_id, "gemini-weekly");
        assert_eq!(plan.ranked[0].notes.len(), 1);
    }
}
