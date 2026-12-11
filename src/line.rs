//! `drawdown line`: one short line for tmux, shell prompts and status bars. It reads the reading
//! the pollers save after every collection (`last_report.json`) and nothing else: it never
//! collects and never starts a provider CLI, so it answers in a few milliseconds.

use crate::config::load_last_report;
use crate::insight::{
    all_limits, countdown, headline_limit, now_ms, pct, provider_name, win_name, Limit, PaceKind, Status,
    PROVIDER_ORDER,
};
use crate::model::{DrawdownReport, Provider};
use anyhow::{anyhow, Result};
use clap::{Args, ValueEnum};
use serde::Serialize;
use std::io::Write;
use std::time::Duration;

/// Exit codes a script can test.
pub const EXIT_NO_READING: i32 = 1;
pub const EXIT_LOW: i32 = 10;
pub const EXIT_SPENT: i32 = 11;
pub const EXIT_STALE: i32 = 12;

#[derive(Args, Debug, Clone)]
pub struct LineArgs {
    /// plain, ansi (terminal colours), tmux (#[fg=...] styles) or json
    #[arg(long, value_enum, default_value_t = LineFormat::Plain)]
    pub format: LineFormat,
    /// Show one provider only: claude, codex, agy or grok
    #[arg(long)]
    pub provider: Option<String>,
    /// Two-letter provider names and no reset times
    #[arg(long)]
    pub compact: bool,
    /// Minutes after which the saved reading is reported as stale instead of shown
    #[arg(long, default_value_t = 15, value_name = "MINUTES")]
    pub stale_after: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum LineFormat {
    Plain,
    Ansi,
    Tmux,
    Json,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LineState {
    /// Every limit shown has room.
    Ok,
    /// A limit is low, or on course to run out before it resets.
    Low,
    /// A limit is used up.
    Spent,
    /// The saved reading is older than `--stale-after`; its numbers are not shown.
    Stale,
    /// The reading has no limits (no accounts, or none has reported one yet).
    NoLimits,
    /// Nothing has saved a reading yet.
    NoReading,
}

impl LineState {
    pub fn exit_code(self) -> i32 {
        match self {
            LineState::Ok | LineState::NoLimits => 0,
            LineState::Low => EXIT_LOW,
            LineState::Spent => EXIT_SPENT,
            LineState::Stale => EXIT_STALE,
            LineState::NoReading => EXIT_NO_READING,
        }
    }
}

/// The limit that speaks for a provider: on the account in use, the tightest one that covers
/// every model.
#[derive(Debug, Clone, Serialize)]
pub struct LineLimit {
    pub provider: Provider,
    pub account_id: String,
    pub account: String,
    /// "5-hour", "Weekly", "Opus weekly", "Gemini 5-hour"
    pub limit: String,
    pub remaining_percent: f64,
    /// ok, warn (low, or on course to run out before the reset), crit (under 10%) or spent
    pub status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resets_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resets_in_seconds: Option<i64>,
    /// An estimate: when it runs out at the current pace, if that comes before the reset.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub runs_out_at: Option<String>,
    #[serde(skip)]
    tone: Status,
}

#[derive(Debug, Clone, Serialize)]
pub struct LineOutput {
    pub state: LineState,
    pub exit_code: i32,
    /// The line as `--format plain` prints it.
    pub text: String,
    /// When the saved reading was taken.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub read_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub age_seconds: Option<u64>,
    /// One limit per provider (see `LineLimit`), in the dashboards' provider order. Present when
    /// stale too.
    pub limits: Vec<LineLimit>,
    #[serde(skip)]
    compact: bool,
}

pub fn run(args: &LineArgs, json: bool) -> Result<i32> {
    let filter = match args.provider.as_deref() {
        Some(p) => Some(
            Provider::from_str_loose(p)
                .ok_or_else(|| anyhow!("Unknown provider `{p}`. Use one of: claude, codex, agy, grok."))?,
        ),
        None => None,
    };
    let format = if json { LineFormat::Json } else { args.format };
    let saved = load_last_report();
    let out = summarize(
        saved.as_ref().map(|s| (&s.report, s.age)),
        filter,
        Duration::from_secs(args.stale_after.saturating_mul(60)),
        args.compact,
        now_ms(),
    );
    let text = match format {
        LineFormat::Json => serde_json::to_string(&out)?,
        f => render(&out, f),
    };
    let mut stdout = std::io::stdout().lock();
    writeln!(stdout, "{text}")?;
    stdout.flush()?;
    if out.state == LineState::NoReading && format != LineFormat::Json {
        eprintln!(
            "drawdown line shows the last reading saved by drawdown serve, menubar, watch or tui. Start one of them."
        );
    }
    Ok(out.exit_code)
}

/// "5-hour", "Weekly", or the model group first: "Opus weekly", "Gemini 5-hour".
pub fn limit_label(x: &Limit) -> String {
    let w = win_name(&x.b.window);
    if x.group.is_empty() {
        w
    } else {
        format!("{} {}", x.group.trim_end_matches(" only"), w.to_lowercase())
    }
}

/// The worst first: spent, then critical, then low, then by what is left. The order the
/// dashboards' headline uses.
pub fn tightest<'a, 'b>(limits: impl IntoIterator<Item = &'b Limit<'a>>) -> Option<&'b Limit<'a>>
where
    'a: 'b,
{
    limits.into_iter().min_by(|a, b| {
        a.status.cmp(&b.status).then(a.b.remaining_percent.total_cmp(&b.b.remaining_percent))
    })
}

pub fn status_word(s: Status) -> &'static str {
    match s {
        Status::Spent => "spent",
        Status::Crit => "crit",
        Status::Warn => "warn",
        Status::Ok => "ok",
    }
}

fn line_limit(x: &Limit, now: i64) -> LineLimit {
    let runs_out_at = match x.pace.map(|p| p.kind) {
        Some(PaceKind::Short { out_at, .. }) if x.status != Status::Ok => {
            chrono::DateTime::from_timestamp_millis(out_at).map(|d| d.to_rfc3339())
        }
        _ => None,
    };
    LineLimit {
        provider: x.snap.account.provider,
        account_id: x.snap.account.id.clone(),
        account: x.snap.account.label.clone(),
        limit: limit_label(x),
        remaining_percent: x.b.remaining_percent,
        status: status_word(x.status),
        resets_at: x.pace.and(x.b.resets_at.clone()),
        resets_in_seconds: x.pace.map(|p| (p.reset - now) / 1000),
        runs_out_at,
        tone: x.status,
    }
}

pub fn summarize(
    saved: Option<(&DrawdownReport, Duration)>,
    filter: Option<Provider>,
    stale_after: Duration,
    compact: bool,
    now: i64,
) -> LineOutput {
    let mut out = LineOutput {
        state: LineState::NoReading,
        exit_code: 0,
        text: String::new(),
        read_at: None,
        age_seconds: None,
        limits: Vec::new(),
        compact,
    };
    if let Some((report, age)) = saved {
        let limits = all_limits(report, filter, now);
        out.limits = PROVIDER_ORDER
            .iter()
            .filter(|p| filter.is_none_or(|f| f == **p))
            .filter_map(|p| headline_limit(report, &limits, *p))
            .map(|x| line_limit(x, now))
            .collect();
        out.read_at = Some(report.generated_at.clone());
        out.age_seconds = Some(age.as_secs());
        out.state = if age > stale_after {
            LineState::Stale
        } else if out.limits.is_empty() {
            LineState::NoLimits
        } else if out.limits.iter().any(|l| l.tone == Status::Spent) {
            LineState::Spent
        } else if out.limits.iter().any(|l| l.tone != Status::Ok) {
            LineState::Low
        } else {
            LineState::Ok
        };
    }
    out.exit_code = out.state.exit_code();
    out.text = render(&out, LineFormat::Plain);
    out
}

fn short_name(p: Provider) -> &'static str {
    match p {
        Provider::Claude => "Cl",
        Provider::Codex => "Cx",
        Provider::Agy => "Ag",
        Provider::Grok => "Gk",
        Provider::Api => "Api",
        Provider::Local => "Lo",
    }
}

/// "3h10m", "2d4h", "45m": the dashboards' countdown without its spaces.
fn tight(ms: i64) -> String {
    countdown(ms).replace(' ', "")
}

pub fn render(out: &LineOutput, format: LineFormat) -> String {
    let (dim, red, yellow, reset) = match format {
        LineFormat::Ansi => ("\x1b[2m", "\x1b[31m", "\x1b[33m", "\x1b[0m"),
        LineFormat::Tmux => ("#[dim]", "#[fg=red]", "#[fg=yellow]", "#[default]"),
        _ => ("", "", "", ""),
    };
    let quiet = |s: String| if dim.is_empty() { s } else { format!("{dim}{s}{reset}") };
    match out.state {
        LineState::NoReading => {
            return quiet(if out.compact { "drawdown: no reading" } else { "drawdown: no reading yet" }.into())
        }
        LineState::Stale => {
            let age = tight(out.age_seconds.unwrap_or(0) as i64 * 1000);
            return quiet(if out.compact { format!("stale {age}") } else { format!("drawdown: last read {age} ago") });
        }
        LineState::NoLimits => return quiet("drawdown: no live limits".into()),
        _ => {}
    }
    let parts: Vec<String> = out
        .limits
        .iter()
        .map(|l| {
            let name = if out.compact { short_name(l.provider) } else { provider_name(l.provider) };
            let (value, colour) = match l.tone {
                Status::Spent => ("spent".to_string(), red),
                Status::Crit => (format!("{}%!", pct(l.remaining_percent)), red),
                Status::Warn => (format!("{}%!", pct(l.remaining_percent)), yellow),
                Status::Ok => (format!("{}%", pct(l.remaining_percent)), ""),
            };
            let value = if colour.is_empty() { value } else { format!("{colour}{value}{reset}") };
            match l.resets_in_seconds.filter(|_| !out.compact) {
                Some(secs) => format!("{name} {value} {}", quiet(format!("({})", tight(secs * 1000)))),
                None => format!("{name} {value}"),
            }
        })
        .collect();
    parts.join(" · ")
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::model::AccountSnapshot;
    use serde_json::json;

    pub const NOW: i64 = 1_796_000_000_000; // 2026-11-30, a fixed clock for the fixtures

    pub fn iso(ms: i64) -> String {
        chrono::DateTime::from_timestamp_millis(ms).unwrap().to_rfc3339()
    }

    /// A bucket: `window` like "5h" or "weekly", `left` percent remaining, `reset_in_min` from NOW.
    pub fn bucket(id: &str, group: &str, window: &str, left: f64, reset_in_min: Option<i64>) -> serde_json::Value {
        json!({
            "id": id, "group": group, "name": id, "window": window,
            "remaining_percent": left, "used_percent": 100.0 - left,
            "resets_at": reset_in_min.map(|m| iso(NOW + m * 60_000)),
            "source": "test",
        })
    }

    pub fn account(id: &str, provider: &str, label: &str, buckets: Vec<serde_json::Value>) -> serde_json::Value {
        json!({
            "account": { "id": id, "provider": provider, "label": label },
            "collected_at": iso(NOW),
            "auth_status": if buckets.is_empty() { "local_only" } else { "live_oauth" },
            "buckets": buckets, "credits": [],
            "usage": { "today": tm(), "last_7d": tm(), "last_30d": tm() },
        })
    }

    fn tm() -> serde_json::Value {
        json!({ "input_tokens": 0, "output_tokens": 0, "cache_read_tokens": 0, "cache_write_tokens": 0,
                "reasoning_tokens": 0, "total_tokens": 0, "turns": 0, "estimated_api_value_usd": 0.0 })
    }

    /// Built from JSON, so fields added to the report later take their defaults here.
    pub fn report(accounts: Vec<serde_json::Value>) -> DrawdownReport {
        let accounts: Vec<AccountSnapshot> =
            accounts.into_iter().map(|a| serde_json::from_value(a).unwrap()).collect();
        let totals = crate::providers::compute_totals_on_date(
            &mut accounts.clone(),
            chrono::NaiveDate::from_ymd_opt(2026, 11, 30).unwrap(),
        );
        serde_json::from_value(json!({
            "generated_at": iso(NOW), "config_path": "/home/u/.config/drawdown/config.json",
            "totals": totals, "accounts": accounts,
        }))
        .unwrap()
    }

    /// Three providers: Claude fine (62% of the 5-hour window, 3h10m to go), Codex low on its
    /// weekly window, Antigravity untouched.
    pub fn mixed() -> DrawdownReport {
        report(vec![
            account("claude-a", "claude", "Personal", vec![
                bucket("5h", "Claude", "5h", 62.0, Some(190)),
                bucket("7d", "Claude", "weekly", 80.0, Some(3 * 1440)),
            ]),
            account("codex-a", "codex", "Work", vec![
                bucket("5h", "Codex", "5h", 90.0, Some(60)),
                bucket("7d", "Codex", "weekly", 12.0, Some(2 * 1440 + 180)),
            ]),
            account("agy-a", "agy", "Google", vec![bucket("g5", "Gemini models", "5h", 100.0, None)]),
        ])
    }

    fn fresh() -> Duration {
        Duration::from_secs(30)
    }

    fn fifteen() -> Duration {
        Duration::from_secs(15 * 60)
    }

    #[test]
    fn each_provider_shows_its_tightest_limit_with_a_mark_when_low() {
        let r = mixed();
        let out = summarize(Some((&r, fresh())), None, fifteen(), false, NOW);
        assert_eq!(out.text, "Claude 62% (3h10m) · Codex 12%! (2d3h) · Antigravity 100%");
        assert_eq!(out.state, LineState::Low);
        assert_eq!(out.exit_code, 10);
        assert_eq!(out.limits[1].limit, "Weekly");
        assert_eq!(out.limits[1].status, "warn");
        assert_eq!(out.limits[2].limit, "Gemini 5-hour");
    }

    #[test]
    fn a_spent_limit_says_spent_and_exits_eleven() {
        let r = report(vec![account("claude-a", "claude", "Personal", vec![
            bucket("5h", "Claude", "5h", 0.0, Some(65)),
            bucket("7d", "Claude", "weekly", 40.0, Some(3 * 1440)),
        ])]);
        let out = summarize(Some((&r, fresh())), None, fifteen(), false, NOW);
        assert_eq!(out.text, "Claude spent (1h05m)");
        assert_eq!(out.exit_code, EXIT_SPENT);
    }

    #[test]
    fn on_course_to_run_out_is_marked_even_with_room_left() {
        // 60% used with only a fifth of the week gone: on pace to run out days before the reset.
        let r = report(vec![account("claude-a", "claude", "Personal", vec![
            bucket("7d", "Claude", "weekly", 40.0, Some(5 * 1440 + 14 * 60)),
        ])]);
        let out = summarize(Some((&r, fresh())), None, fifteen(), false, NOW);
        assert_eq!(out.text, "Claude 40%! (5d14h)");
        assert_eq!(out.exit_code, EXIT_LOW);
        assert!(out.limits[0].runs_out_at.is_some());
    }

    #[test]
    fn everything_fine_exits_zero() {
        let r = report(vec![account("claude-a", "claude", "Personal", vec![
            bucket("5h", "Claude", "5h", 95.0, Some(290)),
        ])]);
        let out = summarize(Some((&r, fresh())), None, fifteen(), false, NOW);
        assert_eq!((out.state, out.exit_code), (LineState::Ok, 0));
    }

    #[test]
    fn a_stale_reading_shows_its_age_not_its_numbers() {
        let r = mixed();
        let out = summarize(Some((&r, Duration::from_secs(42 * 60))), None, fifteen(), false, NOW);
        assert_eq!(out.text, "drawdown: last read 42m ago");
        assert_eq!(out.exit_code, EXIT_STALE);
        let compact = summarize(Some((&r, Duration::from_secs(42 * 60))), None, fifteen(), true, NOW);
        assert_eq!(compact.text, "stale 42m");
    }

    #[test]
    fn no_reading_and_no_limits() {
        let out = summarize(None, None, fifteen(), false, NOW);
        assert_eq!((out.text.as_str(), out.exit_code), ("drawdown: no reading yet", 1));
        let r = report(vec![account("claude-a", "claude", "Personal", vec![])]);
        let out = summarize(Some((&r, fresh())), None, fifteen(), false, NOW);
        assert_eq!((out.text.as_str(), out.exit_code), ("drawdown: no live limits", 0));
    }

    #[test]
    fn compact_and_one_provider() {
        let r = mixed();
        let out = summarize(Some((&r, fresh())), None, fifteen(), true, NOW);
        assert_eq!(out.text, "Cl 62% · Cx 12%! · Ag 100%");
        let out = summarize(Some((&r, fresh())), Some(Provider::Claude), fifteen(), false, NOW);
        assert_eq!(out.text, "Claude 62% (3h10m)");
        assert_eq!(out.exit_code, 0);
    }

    #[test]
    fn tmux_and_ansi_colour_only_what_needs_attention() {
        let r = mixed();
        let out = summarize(Some((&r, fresh())), None, fifteen(), false, NOW);
        assert_eq!(
            render(&out, LineFormat::Tmux),
            "Claude 62% #[dim](3h10m)#[default] · Codex #[fg=yellow]12%!#[default] #[dim](2d3h)#[default] · Antigravity 100%"
        );
        assert_eq!(
            render(&out, LineFormat::Ansi),
            "Claude 62% \x1b[2m(3h10m)\x1b[0m · Codex \x1b[33m12%!\x1b[0m \x1b[2m(2d3h)\x1b[0m · Antigravity 100%"
        );
    }

    #[test]
    fn json_carries_the_state_the_text_and_each_limit() {
        let r = mixed();
        let out = summarize(Some((&r, fresh())), None, fifteen(), false, NOW);
        let v = serde_json::to_value(&out).unwrap();
        assert_eq!(v["state"], "low");
        assert_eq!(v["exit_code"], 10);
        assert_eq!(v["age_seconds"], 30);
        assert_eq!(v["limits"][0]["provider"], "claude");
        assert_eq!(v["limits"][0]["resets_in_seconds"], 190 * 60);
        assert_eq!(v["limits"][1]["remaining_percent"], 12.0);
        assert!(v["limits"][2].get("resets_at").is_none());
    }
}
