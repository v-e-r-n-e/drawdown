//! What the numbers mean: how a limit stands against the clock, which limits need attention, and
//! the one-line verdict. Every surface (terminal dashboard, menu bar, alerts, routing) reads the
//! same rules from here. The web dashboard keeps its own copy in JavaScript (src/ui.html): change
//! the two together.

use crate::model::{AccountSnapshot, AuthStatus, DrawdownReport, Provider, QuotaBucket};
use chrono::{DateTime, Local, TimeZone, Utc};

/// The providers with plan limits, in the order limit surfaces list them.
pub const PROVIDER_ORDER: [Provider; 4] = [Provider::Claude, Provider::Codex, Provider::Agy, Provider::Grok];
/// Every provider, for surfaces about usage and spend: `api` and `local` accounts have usage but
/// no limits.
pub const ALL_PROVIDERS: [Provider; 6] =
    [Provider::Claude, Provider::Codex, Provider::Agy, Provider::Grok, Provider::Api, Provider::Local];

pub fn provider_name(p: Provider) -> &'static str {
    match p {
        Provider::Claude => "Claude",
        Provider::Codex => "Codex",
        Provider::Agy => "Antigravity",
        Provider::Grok => "Grok",
        Provider::Api => "API",
        Provider::Local => "Local",
    }
}


/* ------------------------------------------------------------- domain logic */
// The same rules as the web dashboard (src/ui.html): keep the two in step.

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Status {
    Spent,
    Crit,
    Warn,
    Ok,
}

#[derive(Debug, Clone, Copy)]
pub enum PaceKind {
    Spent,
    Fresh,
    /// On course to run out at `out_at`, `early` milliseconds before the reset.
    Short { out_at: i64, early: i64 },
    /// On course to reach the reset with `spare` percent unused.
    Ok { spare: f64 },
}

/// Where a window stands against the clock. `elapsed` is the share of the window already run.
#[derive(Debug, Clone, Copy)]
pub struct Pace {
    pub elapsed: f64,
    pub reset: i64,
    pub len: i64,
    pub kind: PaceKind,
}

pub struct Limit<'a> {
    pub snap: &'a AccountSnapshot,
    pub b: &'a QuotaBucket,
    pub pace: Option<Pace>,
    pub status: Status,
    pub group: String,
    pub key: String,
}

pub fn now_ms() -> i64 {
    Utc::now().timestamp_millis()
}

pub fn parse_ms(iso: &str) -> Option<i64> {
    DateTime::parse_from_rfc3339(iso).ok().map(|d| d.timestamp_millis())
}

pub fn win_ms(w: &str) -> Option<i64> {
    const HOUR: i64 = 3_600_000;
    const DAY: i64 = 24 * HOUR;
    let w = w.trim().to_ascii_lowercase();
    match w.as_str() {
        "weekly" | "7d" => return Some(7 * DAY),
        "monthly" | "30d" => return Some(30 * DAY),
        "daily" | "24h" => return Some(DAY),
        _ => {}
    }
    let digits: String = w.chars().take_while(|c| c.is_ascii_digit() || *c == '.').collect();
    let n: f64 = digits.parse().ok()?;
    match w[digits.len()..].trim().chars().next()? {
        'h' => Some((n * HOUR as f64) as i64),
        'd' => Some((n * DAY as f64) as i64),
        _ => None,
    }
}

pub fn win_name(w: &str) -> String {
    match w.to_ascii_lowercase().as_str() {
        "5h" => "5-hour".into(),
        "weekly" | "7d" => "Weekly".into(),
        "monthly" => "Monthly".into(),
        "daily" => "Daily".into(),
        _ => w.to_string(),
    }
}

pub fn win_rank(w: &str) -> usize {
    ["5h", "daily", "weekly", "7d", "monthly"]
        .iter()
        .position(|k| *k == w.to_ascii_lowercase())
        .unwrap_or(99)
}

pub fn pace_of(b: &QuotaBucket, now: i64) -> Option<Pace> {
    let len = win_ms(&b.window)?;
    let reset = parse_ms(b.resets_at.as_deref()?)?;
    if reset <= now {
        return None;
    }
    let left = ((reset - now) as f64 / len as f64).min(1.0);
    let elapsed = 1.0 - left;
    let kind = if b.remaining_percent <= 0.5 {
        PaceKind::Spent
    } else if elapsed < 0.04 || b.used_percent < 1.0 {
        PaceKind::Fresh
    } else if b.used_percent / elapsed > 100.0 {
        let out_at = now + ((b.remaining_percent / b.used_percent) * elapsed * len as f64) as i64;
        PaceKind::Short { out_at, early: reset - out_at }
    } else {
        PaceKind::Ok { spare: 100.0 - b.used_percent / elapsed }
    };
    Some(Pace { elapsed, reset, len, kind })
}

pub fn status_of(b: &QuotaBucket, p: Option<&Pace>) -> Status {
    let r = b.remaining_percent;
    if r <= 0.5 {
        return Status::Spent;
    }
    if r < 10.0 {
        return Status::Crit;
    }
    if r < 25.0 {
        return Status::Warn;
    }
    if let Some(Pace { kind: PaceKind::Short { early, .. }, len, .. }) = p {
        if b.used_percent > 15.0 && *early as f64 > 0.1 * *len as f64 {
            return Status::Warn;
        }
    }
    Status::Ok
}

pub fn group_label(snap: &AccountSnapshot, b: &QuotaBucket) -> String {
    let g = b.group.trim();
    let lower = g.to_ascii_lowercase();
    if g.is_empty() || lower == "claude" || lower == "codex" || lower == "grok" {
        return String::new();
    }
    if snap.account.provider == Provider::Claude && lower.starts_with("claude ") {
        return format!("{} only", &g[7..]);
    }
    if lower.ends_with(" models") {
        return g[..g.len() - 7].to_string();
    }
    g.to_string()
}

pub fn limit_name(x: &Limit) -> String {
    let w = win_name(&x.b.window).to_lowercase();
    if x.group.is_empty() {
        format!("{} {w}", x.snap.account.label)
    } else {
        format!("{} {w} on {}", x.group.trim_end_matches(" only"), x.snap.account.label)
    }
}

/// The stand-in account that carries shared-profile usage drawdown could not assign to a login.
pub fn is_pool(report: &DrawdownReport, snap: &AccountSnapshot) -> bool {
    report
        .claude_shared_profile
        .as_ref()
        .and_then(|sp| sp.unassigned_account_id.as_deref())
        .is_some_and(|id| id == snap.account.id)
}

pub fn real_accounts<'a>(report: &'a DrawdownReport, filter: Option<Provider>) -> Vec<&'a AccountSnapshot> {
    report
        .accounts
        .iter()
        .filter(|s| !is_pool(report, s))
        .filter(|s| filter.is_none_or(|p| p == s.account.provider))
        .collect()
}

pub fn all_limits<'a>(report: &'a DrawdownReport, filter: Option<Provider>, now: i64) -> Vec<Limit<'a>> {
    let mut out = Vec::new();
    for snap in real_accounts(report, filter) {
        let from = out.len();
        for b in &snap.buckets {
            let pace = pace_of(b, now);
            out.push(Limit {
                snap,
                b,
                status: status_of(b, pace.as_ref()),
                pace,
                group: group_label(snap, b),
                key: format!("{}:{}", snap.account.id, b.id),
            });
        }
        out[from..].sort_by(limit_order);
    }
    out
}

/// One account's limits, in the same order every time and on every account: the limits over all
/// models first, shortest window first, then each model's own, by name. Never by how full they
/// are, or two accounts side by side would list the same limits in different orders.
pub fn limit_order(a: &Limit, b: &Limit) -> std::cmp::Ordering {
    (!a.group.is_empty(), &a.group, win_rank(&a.b.window), &a.b.id).cmp(&(
        !b.group.is_empty(),
        &b.group,
        win_rank(&b.b.window),
        &b.b.id,
    ))
}

/// Whether a limit covers every model on its account. A limit for one model family (a premium
/// model's weekly allowance, say) sits inside it and can run out while the account still works.
pub fn covers_all_models(provider: Provider, bucket_id: &str) -> bool {
    match provider {
        Provider::Claude => bucket_id == "claude-5h" || bucket_id == "claude-7d",
        Provider::Codex => true,
        // One limit per model family and none over all of them.
        Provider::Agy => false,
        // One pool for every Grok model the plan includes.
        Provider::Grok => true,
        // No limits.
        Provider::Api | Provider::Local => false,
    }
}

/// The account a provider's work is going to now: the login signed in to the shared Claude
/// profile when that is known, otherwise the account with the most tokens today, and failing
/// that the first one with a live limit.
pub fn account_in_use(report: &DrawdownReport, provider: Provider) -> Option<&AccountSnapshot> {
    let live: Vec<&AccountSnapshot> =
        real_accounts(report, Some(provider)).into_iter().filter(|s| !s.buckets.is_empty()).collect();
    let active = report.claude_shared_profile.as_ref().and_then(|sp| sp.active_account_id.as_deref());
    if let Some(snap) = active.and_then(|id| live.iter().find(|s| s.account.id == id)) {
        return Some(snap);
    }
    let busiest = live.iter().max_by_key(|s| s.usage.today.total_tokens).copied();
    busiest.filter(|s| s.usage.today.total_tokens > 0).or_else(|| live.first().copied())
}

/// The one limit that says how much room a provider has right now: on the account in use, the
/// tightest limit that covers every model (or the tightest of any, where none does). Another
/// account or a single model family running out belongs in the detail, not in a one-glance
/// figure.
pub fn headline_limit<'a, 'b>(
    report: &DrawdownReport,
    limits: &'b [Limit<'a>],
    provider: Provider,
) -> Option<&'b Limit<'a>> {
    let account = account_in_use(report, provider)?;
    let mine: Vec<&Limit> = limits.iter().filter(|x| x.snap.account.id == account.account.id).collect();
    let whole: Vec<&Limit> = mine.iter().copied().filter(|x| covers_all_models(provider, &x.b.id)).collect();
    let pool = if whole.is_empty() { mine } else { whole };
    pool.into_iter()
        .min_by(|a, b| a.status.cmp(&b.status).then(a.b.remaining_percent.total_cmp(&b.b.remaining_percent)))
}

pub fn is_live(snap: &AccountSnapshot) -> bool {
    matches!(snap.auth_status, AuthStatus::LiveOauth | AuthStatus::LocalAndHook)
}

pub fn state_of(snap: &AccountSnapshot) -> (&'static str, Status, String) {
    if snap.account.provider.is_metered() {
        return (
            "From logs",
            Status::Ok,
            "No plan limits: usage comes from the raw log sources in the config.".into(),
        );
    }
    if snap.account.provider == Provider::Grok {
        return grok_state(snap);
    }
    match snap.auth_status {
        AuthStatus::LiveOauth => ("Live", Status::Ok, "Limits are read straight from the provider.".into()),
        AuthStatus::LocalAndHook => (
            "Live",
            Status::Ok,
            "Limits come from this profile's own CLI: after each turn, and on request when it is idle.".into(),
        ),
        AuthStatus::LocalOnly => (
            "Waiting for a reading",
            Status::Ok,
            "Signed in. Limits appear after the first turn runs in this profile.".into(),
        ),
        AuthStatus::NeedsAuth => (
            "Sign-in needed",
            Status::Warn,
            format!("This profile is not signed in. Run: drawdown auth {}", snap.account.id),
        ),
        AuthStatus::NotInstalled => (
            "CLI not found",
            Status::Ok,
            format!("drawdown could not find the {} command.", snap.account.provider.as_str()),
        ),
        AuthStatus::Error => (
            "Could not read",
            Status::Crit,
            "The provider did not answer the last check.".into(),
        ),
    }
}

/// Grok's limit is not asked for: it is read from the billing snapshot Grok Build writes to its
/// log each time it is used, so it is only as fresh as the last Grok session. The web dashboard's
/// `stateOf` says the same.
fn grok_state(snap: &AccountSnapshot) -> (&'static str, Status, String) {
    match snap.auth_status {
        AuthStatus::LiveOauth | AuthStatus::LocalAndHook => (
            "As of last use",
            Status::Ok,
            "The limit is read from the log Grok Build writes each time you use it, so it is as fresh as your last Grok session.".into(),
        ),
        AuthStatus::LocalOnly => (
            "Waiting for a reading",
            Status::Ok,
            "Signed in. The limit appears after your next Grok session: it is read from the log Grok Build writes each time you use it.".into(),
        ),
        AuthStatus::NeedsAuth => (
            "Sign-in needed",
            Status::Warn,
            "This Grok Build home has no login. Run grok login in a terminal.".into(),
        ),
        AuthStatus::NotInstalled => (
            "CLI not found",
            Status::Ok,
            "drawdown could not find the grok command or a Grok Build home folder.".into(),
        ),
        AuthStatus::Error => (
            "Could not read",
            Status::Crit,
            snap.hint.clone().unwrap_or_else(|| "Grok Build's files are not in the form drawdown knows.".into()),
        ),
    }
}

pub fn plan_of(snap: &AccountSnapshot) -> String {
    let p = snap.detected_plan.as_deref().unwrap_or(&snap.account.plan).trim();
    let mut c = p.chars();
    match c.next() {
        Some(f) => f.to_uppercase().collect::<String>() + c.as_str(),
        None => String::new(),
    }
}

pub fn ident_of(snap: &AccountSnapshot) -> String {
    if let Some(id) = snap.detected_identity.as_ref().or(snap.account.account_identifier.as_ref()) {
        return id.clone();
    }
    match (snap.account.provider, is_live(snap)) {
        (Provider::Agy, true) => "Signed in with Google".into(),
        (Provider::Agy, false) => "Not signed in".into(),
        // drawdown never opens Grok Build's login file, so it knows no email.
        (Provider::Grok, _) if matches!(snap.auth_status, AuthStatus::LocalAndHook | AuthStatus::LocalOnly) => {
            "Signed in to Grok Build".into()
        }
        (Provider::Grok, _) => "Not signed in".into(),
        (Provider::Api | Provider::Local, _) => snap
            .account
            .rules
            .service
            .clone()
            .unwrap_or_else(|| "Raw log sources".into()),
        _ => "No email detected".into(),
    }
}

/* --------------------------------------------------------------- formatting */

pub fn commas(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    out
}

pub fn usd(v: f64) -> String {
    let sign = if v < 0.0 { "-" } else { "" };
    let a = v.abs();
    if a >= 100.0 || (a - a.round()).abs() < 0.005 {
        format!("{sign}${}", commas(a.round() as u64))
    } else {
        format!("{sign}${a:.2}")
    }
}

pub fn pct(v: f64) -> String {
    format!("{:.0}", v.clamp(0.0, 100.0))
}

pub fn times(x: f64) -> String {
    if x >= 10.0 {
        format!("{x:.0}×")
    } else {
        format!("{x:.1}×")
    }
}

pub fn countdown(ms: i64) -> String {
    let mins = (ms.max(0) / 60_000).max(0);
    let (d, h, m) = (mins / 1440, (mins % 1440) / 60, mins % 60);
    if d > 0 {
        format!("{d}d {h}h")
    } else if h > 0 {
        format!("{h}h {m:02}m")
    } else {
        format!("{m}m")
    }
}

pub fn local(ms: i64) -> DateTime<Local> {
    Local.timestamp_millis_opt(ms).single().unwrap_or_else(Local::now)
}

/// "at 14:30" today, "on Sat at 14:30" otherwise.
pub fn when(ms: i64) -> String {
    let d = local(ms);
    if d.date_naive() == Local::now().date_naive() {
        format!("at {}", d.format("%H:%M"))
    } else {
        format!("on {}", d.format("%a at %H:%M"))
    }
}

pub fn tick_time(ms: i64, len: i64) -> String {
    let d = local(ms);
    if len <= 86_400_000 {
        d.format("%H:%M").to_string()
    } else {
        d.format("%a %H:%M").to_string()
    }
}

pub fn ordinal(n: u8) -> String {
    let suffix = match (n % 10, n % 100) {
        (1, 11) | (2, 12) | (3, 13) => "th",
        (1, _) => "st",
        (2, _) => "nd",
        (3, _) => "rd",
        _ => "th",
    };
    format!("{n}{suffix}")
}

pub fn plural(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

/* ----------------------------------------------------------------- headline */

pub struct Verdict {
    pub head: String,
    pub sub: String,
    pub aside: Option<String>,
    pub tone: Status,
}

pub fn verdict(report: Option<&DrawdownReport>, filter: Option<Provider>, now: i64) -> Verdict {
    let plain = |head: &str, sub: String| Verdict { head: head.into(), sub, aside: None, tone: Status::Ok };
    let Some(report) = report else {
        return plain(
            "Reading your accounts.",
            "Checking live limits and scanning session logs. The first pass can take a few seconds.".into(),
        );
    };
    if report.accounts.is_empty() {
        return plain(
            "Nothing to track yet.",
            "Connect an account and drawdown starts tracking its limits, usage and cost. Run: drawdown connect".into(),
        );
    }
    let accounts = real_accounts(report, filter);
    let limits = all_limits(report, filter, now);
    if limits.is_empty() {
        return plain(
            "No live limits yet.",
            format!(
                "{} set up, but none has reported a limit. The Accounts view says what each one needs.",
                plural(accounts.len(), "account is", "accounts are")
            ),
        );
    }
    // `api` and `local` accounts have no limits to read, so they are never "silent".
    let silent = accounts.iter().filter(|s| !s.account.provider.is_metered() && s.buckets.is_empty()).count();
    let aside = (silent > 0).then(|| {
        format!(
            "{} no live reading, so {} not counted here.",
            plural(silent, "account has", "accounts have"),
            if silent == 1 { "it is" } else { "they are" }
        )
    });

    let mut sorted: Vec<&Limit> = limits.iter().collect();
    sorted.sort_by(|a, b| {
        a.status.cmp(&b.status).then(a.b.remaining_percent.total_cmp(&b.b.remaining_percent))
    });
    let worst = sorted[0];
    let spent = limits.iter().filter(|x| x.status == Status::Spent).count();
    let low = limits.iter().filter(|x| matches!(x.status, Status::Crit | Status::Warn)).count();
    let resets = |x: &Limit| {
        x.pace
            .map(|p| format!("It resets {}, in {}.", when(p.reset), countdown(p.reset - now)))
            .unwrap_or_default()
    };

    if worst.status == Status::Ok {
        return Verdict {
            head: "Plenty of room.".into(),
            sub: format!(
                "The tightest limit is {} at {}%. {}",
                limit_name(worst),
                pct(worst.b.remaining_percent),
                resets(worst)
            ),
            aside,
            tone: Status::Ok,
        };
    }

    // Another account on the same provider with room to spare.
    let swap = accounts
        .iter()
        .filter(|s| {
            s.account.provider == worst.snap.account.provider
                && s.account.id != worst.snap.account.id
                && !s.buckets.is_empty()
        })
        .map(|s| (s, s.buckets.iter().map(|b| b.remaining_percent).fold(100.0, f64::min)))
        .max_by(|a, b| a.1.total_cmp(&b.1))
        .filter(|(_, room)| *room >= 25.0)
        .map(|(s, room)| {
            format!(" {} has at least {}% left: drawdown run {}", s.account.label, pct(room), s.account.id)
        })
        .unwrap_or_default();

    let tone = if spent > 0 || limits.iter().any(|x| x.status == Status::Crit) {
        Status::Crit
    } else {
        Status::Warn
    };
    if spent + low == 1 {
        let head = if worst.status == Status::Spent {
            format!("{} is spent.", limit_name(worst))
        } else {
            format!("{} is down to {}%.", limit_name(worst), pct(worst.b.remaining_percent))
        };
        return Verdict { head, sub: format!("{}{swap}", resets(worst)), aside, tone };
    }
    let mut parts = Vec::new();
    if spent > 0 {
        parts.push(format!("{} spent", plural(spent, "limit", "limits")));
    }
    if low > 0 {
        parts.push(format!("{low} running low"));
    }
    let mut head = parts.join(", ") + ".";
    if let Some(first) = head.get(0..1) {
        head = first.to_uppercase() + &head[1..];
    }
    let lead = if worst.status == Status::Spent {
        format!("{} is used up. {}", limit_name(worst), resets(worst))
    } else {
        format!(
            "Lowest is {} at {}%. {}",
            limit_name(worst),
            pct(worst.b.remaining_percent),
            resets(worst)
        )
    };
    Verdict { head, sub: format!("{lead}{swap}"), aside, tone }
}

pub fn pace_sentence(x: &Limit, now: i64) -> String {
    let Some(p) = x.pace else {
        return if x.b.remaining_percent >= 99.5 {
            "Untouched. The window starts when you next use it.".into()
        } else {
            "The provider has not said when this resets.".into()
        };
    };
    match p.kind {
        PaceKind::Spent => format!("Used up. It refills {}.", when(p.reset)),
        PaceKind::Fresh => format!("Barely touched, with {} still to run.", countdown(p.reset - now)),
        PaceKind::Short { out_at, early } => format!(
            "At this pace it runs out {}, {} before it resets.",
            when(out_at),
            countdown(early)
        ),
        PaceKind::Ok { spare } if spare >= 8.0 => {
            format!("On pace to reach the reset with about {}% unused.", pct(spare))
        }
        PaceKind::Ok { .. } => "On pace to last until the reset, with little to spare.".into(),
    }
}

pub fn reset_text(x: &Limit, now: i64) -> String {
    let spent = x.b.remaining_percent < 0.5;
    let reset = x.b.resets_at.as_deref().and_then(parse_ms).filter(|r| *r > now);
    match (spent, reset) {
        (true, Some(r)) => format!("used up, back in {}", countdown(r - now)),
        (true, None) => "used up".into(),
        (false, Some(r)) => format!("resets in {}", countdown(r - now)),
        (false, None) if x.b.remaining_percent >= 99.5 => "untouched".into(),
        (false, None) => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::line::tests::{account, bucket, report, NOW};

    #[test]
    fn an_accounts_limits_keep_one_order_however_full_they_are_and_however_they_were_reported() {
        let r = report(vec![
            // Reported with the model's own limit first, and it is the emptier one.
            account("a", "claude", "First", vec![
                bucket("claude-7d-fable", "Claude Fable", "weekly", 0.0, Some(600)),
                bucket("claude-7d", "Claude", "weekly", 34.0, Some(600)),
                bucket("claude-5h", "Claude", "5h", 80.0, Some(60)),
            ]),
            // Reported the other way round, and here the limit over all models is the emptier.
            account("b", "claude", "Second", vec![
                bucket("claude-5h", "Claude", "5h", 90.0, Some(60)),
                bucket("claude-7d", "Claude", "weekly", 0.0, Some(900)),
                bucket("claude-7d-fable", "Claude Fable", "weekly", 41.0, Some(900)),
            ]),
        ]);
        let ids = |account: &str| -> Vec<String> {
            all_limits(&r, None, NOW).iter().filter(|x| x.snap.account.id == account).map(|x| x.b.id.clone()).collect()
        };
        assert_eq!(ids("a"), ["claude-5h", "claude-7d", "claude-7d-fable"]);
        assert_eq!(ids("b"), ids("a"));
    }
}
