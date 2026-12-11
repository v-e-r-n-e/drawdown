//! The signals layer: what drawdown works out from each reading beyond the reading itself, namely
//! the record of past windows and wasted quota (`windows`), alerts (`alerts`, `notify`) and which
//! account to use next (`route`). `annotate` adds the read-only parts to every report;
//! `record` runs after each recorded reading (from `collect_and_record`). Neither may fail or slow a
//! reading: every step swallows its own errors.

use crate::config::{data_dir, load_config, DrawdownConfig};
use crate::insight::{countdown, local, now_ms, parse_ms, pct, usd};
use crate::model::{BillingCycle, DrawdownReport, Provider};
use crate::{alerts, notify, route, windows};
use anyhow::{anyhow, Result};
use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, IsTerminal};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const HOUR: i64 = 3_600_000;
const DAY: i64 = 24 * HOUR;

#[derive(clap::Subcommand, Debug)]
pub enum AlertsAction {
    /// Send one sample desktop notification, to check that alerts reach you
    Test,
}

/// One drawdown process at a time updates the window record and the alert state, so two of them
/// (the dashboard and a `drawdown watch`, say) cannot raise the same alert twice. A lock older than
/// a minute was left by a process that died.
struct Lock(PathBuf);

impl Lock {
    fn acquire(wait: Duration) -> Option<Lock> {
        let dir = data_dir();
        let _ = fs::create_dir_all(&dir);
        let path = dir.join("signals.lock");
        let start = Instant::now();
        loop {
            match OpenOptions::new().write(true).create_new(true).open(&path) {
                Ok(_) => return Some(Lock(path)),
                Err(e) if e.kind() == ErrorKind::AlreadyExists => {
                    let stale = fs::metadata(&path)
                        .and_then(|m| m.modified())
                        .ok()
                        .and_then(|t| t.elapsed().ok())
                        .is_some_and(|age| age > Duration::from_secs(60));
                    if stale {
                        let _ = fs::remove_file(&path);
                        continue;
                    }
                    if start.elapsed() >= wait {
                        return None;
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
                Err(_) => return None,
            }
        }
    }
}

impl Drop for Lock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// Add routing, the waste summary and the recent alerts to a report. Reads files, writes none.
pub fn annotate(report: &mut DrawdownReport) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        let now = now_ms();
        report.routing = Some(route::plan(report, None, now));
        let mut ws = windows::load_state();
        ws.learn(report);
        report.waste = Some(windows::summarize(&ws, &windows::load_records(), 30, now));
        report.alerts = alerts::recent(50, Some(now - 7 * DAY));
    }));
}

/// After a reading has been appended to history.jsonl: bring the window record up to date, raise
/// and deliver alerts, and refresh the report's waste summary and alert feed.
pub fn record(report: &mut DrawdownReport, config_path: &Path) {
    let _ = catch_unwind(AssertUnwindSafe(|| record_inner(report, config_path)));
}

fn record_inner(report: &mut DrawdownReport, config_path: &Path) {
    // Another drawdown is doing this right now: it has it in hand.
    let Some(_lock) = Lock::acquire(Duration::ZERO) else {
        return;
    };
    let now = now_ms();
    let settings = load_config(Some(config_path)).map(|(c, _, _)| c.alerts).unwrap_or_default();

    let mut ws = windows::load_state();
    ws.learn(report);
    windows::update(&mut ws, now);
    windows::save_state(&ws);

    let mut st = alerts::load_state();
    let raised = alerts::evaluate(report, &settings, &mut st, report.routing.as_ref(), now);
    alerts::save_state(&st);
    if settings.enabled && !raised.is_empty() {
        let delivered = alerts::deliver(raised, &settings, local(now).time(), &mut |t, b| notify::send(t, b));
        alerts::append_feed(&delivered);
    }

    report.waste = Some(windows::summarize(&ws, &windows::load_records(), 30, now));
    report.alerts = alerts::recent(50, Some(now - 7 * DAY));
}

fn use_color() -> bool {
    std::io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none()
}

/* ----------------------------------------------------------- drawdown waste */

/// Labels and prices from the config, for accounts a reading has not described since they changed.
fn learn_from_config(ws: &mut windows::WindowState, cfg: &DrawdownConfig) {
    let mut order = Vec::new();
    for a in cfg.accounts.iter().filter(|a| a.enabled) {
        order.push(a.id.clone());
        let known = ws.accounts.get(&a.id).map(|m| m.monthly_usd).unwrap_or(0.0);
        let monthly = match a.billing_cycle {
            BillingCycle::Free | BillingCycle::PayAsYouGo => 0.0,
            _ if a.monthly_cost_usd > 0.0 => a.monthly_cost_usd,
            // The price a reading detected from the plan.
            _ => known,
        };
        ws.accounts.insert(
            a.id.clone(),
            windows::AccountMeta { label: a.label.clone(), provider: a.provider, monthly_usd: monthly },
        );
    }
    for id in ws.order.drain(..) {
        if !order.contains(&id) {
            order.push(id);
        }
    }
    ws.order = order;
}

pub fn run_waste(custom_cfg: Option<&Path>, days: u32, as_json: bool) -> Result<()> {
    let (cfg, _, _) = load_config(custom_cfg)?;
    let now = now_ms();
    let days = days.max(1);
    let mut ws = windows::load_state();
    learn_from_config(&mut ws, &cfg);
    if let Some(_lock) = Lock::acquire(Duration::from_secs(3)) {
        windows::update(&mut ws, now);
        windows::save_state(&ws);
    }
    let summary = windows::summarize(&ws, &windows::load_records(), days, now);
    if as_json {
        println!("{}", serde_json::to_string_pretty(&summary)?);
    } else {
        print!("{}", render_waste(&summary, use_color(), now));
    }
    Ok(())
}

fn hours_text(h: f64, at_least: bool) -> String {
    if h <= 0.0 {
        return "none".into();
    }
    let t = countdown((h * HOUR as f64).round() as i64);
    if at_least {
        format!("at least {t}")
    } else {
        t
    }
}

fn cut(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let mut t: String = s.chars().take(max.saturating_sub(1)).collect();
        t.push('…');
        t
    }
}

pub fn render_waste(s: &windows::WasteSummary, color: bool, now: i64) -> String {
    let c = |code: &'static str| if color { code } else { "" };
    let (bold, dim, reset, yellow) = (c("\x1b[1m"), c("\x1b[2m"), c("\x1b[0m"), c("\x1b[33m"));
    let mut out = format!(
        "{bold}Unused quota and time at zero{reset}  {dim}last {} days, from the windows that have reset{reset}\n\n",
        s.days
    );
    out.push_str(&format!(
        "{dim}  {:<22}{:>8}  {:>9}  {:<18} {:<22} {:>12}{reset}\n",
        "ACCOUNT", "RESETS", "UNUSED", "AT ZERO", "A MODEL LIMIT AT ZERO", "UNUSED VALUE"
    ));
    let row = |out: &mut String, name: &str, t: &windows::WasteTotals, style: &str| {
        let unused = t.avg_unused_weekly_pct.map(|u| format!("{}%", pct(u))).unwrap_or_else(|| "—".into());
        let value = t.est_unused_usd.map(|v| format!("~{}", usd(v))).unwrap_or_else(|| "—".into());
        out.push_str(&format!(
            "  {style}{:<22}{:>8}  {:>9}  {:<18} {:<22} {:>12}{reset}\n",
            cut(name, 21),
            t.weekly_windows,
            unused,
            hours_text(t.hours_at_zero, t.hours_at_zero_at_least && t.hours_at_zero > 0.0),
            hours_text(t.model_hours_at_zero, t.hours_at_zero_at_least && t.model_hours_at_zero > 0.0),
            value
        ));
    };
    for a in &s.accounts {
        row(&mut out, &a.label, &a.totals, "");
    }
    if s.accounts.len() > 1 {
        row(&mut out, "All accounts", &s.overall, bold);
    }
    out.push_str(&format!(
        "\n{dim}RESETS and UNUSED: the main weekly limit (on all models), averaged over its resets.\nAT ZERO: an all-models limit at zero, so the account could not be used.\n{}\n",
        s.method
    ));
    let missing: Vec<String> = s
        .accounts
        .iter()
        .filter_map(|a| a.note.as_ref().map(|n| format!("{}: {}", a.label, n.trim_end_matches('.').to_lowercase())))
        .collect();
    if !missing.is_empty() {
        out.push_str(&format!("No dollar figure for {}.\n", missing.join("; ")));
    }
    out.push_str(reset);

    out.push_str(&format!(
        "\n{bold}Recent windows{reset}  {dim}newest first{reset}\n{dim}  {:<34}{:<24}{:>7}  {:<26} {}{reset}\n",
        "LIMIT", "RESET", "UNUSED", "AT ZERO", "READINGS"
    ));
    let mut any = false;
    for l in &s.limits {
        if let Some(z) = l.at_zero_since.as_deref().and_then(parse_ms) {
            any = true;
            let since = if l.at_zero_before_readings {
                format!("since {} or earlier", local(z).format("%a %H:%M"))
            } else {
                format!("since {} ({})", local(z).format("%a %H:%M"), countdown(now - z))
            };
            out.push_str(&format!(
                "  {:<34}{yellow}{:<24}{reset}{:>7}  {yellow}{:<26}{reset}\n",
                cut(&l.name, 33),
                "not reset yet",
                "0%",
                since
            ));
        }
        for w in &l.windows {
            any = true;
            let reset_ms = parse_ms(&w.reset_at).unwrap_or(0);
            let mut reset_text = local(reset_ms).format("%a %d %b %H:%M").to_string();
            match w.reset_within_min {
                Some(m) if !w.reset_exact => reset_text.push_str(&format!(" ±{}m", m.ceil() as i64)),
                _ => {}
            }
            let unused = w.unused_pct.map(|u| format!("{}%", pct(u))).unwrap_or_else(|| "—".into());
            let dry = match (w.ran_dry, w.hours_at_zero) {
                (Some(true), Some(h)) => {
                    let since = w.zero_at.as_deref().and_then(parse_ms).map(|z| format!(" from {}", local(z).format("%H:%M"))).unwrap_or_default();
                    format!("{}{since}", hours_text(h, w.hours_at_zero_at_least))
                }
                (Some(false), _) => "no".into(),
                _ => "—".into(),
            };
            let mut support = format!("{}", w.readings);
            if let Some(cov) = w.coverage_pct {
                support.push_str(&format!(", {}% of it", if cov > 0.0 && cov < 1.0 { "<1".to_string() } else { pct(cov) }));
            }
            if w.started_mid_window {
                support.push_str(", from mid-window");
            }
            out.push_str(&format!(
                "  {:<34}{:<24}{:>7}  {:<26} {dim}{support}{reset}\n",
                cut(&l.name, 33),
                reset_text,
                unused,
                dry
            ));
        }
    }
    if !any {
        out.push_str(&format!(
            "  {dim}No window has reset since drawdown began recording. Each one is recorded as it resets.{reset}\n"
        ));
    }
    out.push_str(&format!(
        "\n{dim}UNUSED is the share left at the last reading before the reset; it is left out when that reading was\ntoo long before the reset. ±: reset inferred from the readings either side of the refill.{reset}\n"
    ));
    out
}

/* ------------------------------------------------------------ drawdown next */

pub async fn run_next(custom_cfg: Option<&Path>, provider: Option<&str>, as_json: bool) -> Result<()> {
    let filter = match provider {
        Some(p) => Some(
            Provider::from_str_loose(p).ok_or_else(|| anyhow!("Unknown provider `{p}`. Use claude, codex, agy or grok."))?,
        ),
        None => None,
    };
    let (cfg, path, _) = load_config(custom_cfg)?;
    let report = crate::providers::collect_and_record(&cfg.accounts, &path).await;
    let now = now_ms();
    let plan = route::plan(&report, filter, now);
    if as_json {
        println!("{}", serde_json::to_string_pretty(&plan)?);
    } else {
        print!("{}", route::render(&plan, use_color(), now));
    }
    Ok(())
}

/* ---------------------------------------------------------- drawdown alerts */

pub fn run_alerts(custom_cfg: Option<&Path>, action: Option<AlertsAction>, limit: usize, as_json: bool) -> Result<()> {
    match action {
        Some(AlertsAction::Test) => run_alerts_test(custom_cfg),
        None => {
            let feed = alerts::recent(limit.max(1), None);
            if as_json {
                println!("{}", serde_json::to_string_pretty(&feed)?);
            } else {
                print!("{}", alerts::render_feed(&feed, use_color()));
            }
            Ok(())
        }
    }
}

fn run_alerts_test(custom_cfg: Option<&Path>) -> Result<()> {
    let (cfg, _, _) = load_config(custom_cfg)?;
    let s = &cfg.alerts;
    let title = "drawdown alerts reach you";
    let body = "This is a test. A real alert names the limit, where it stands and when it resets.";
    match notify::send_and_wait(title, body) {
        Ok(program) => {
            println!("Sent a test notification with {program}.");
            if std::env::consts::OS == "macos" {
                println!(
                    "If none appeared, allow notifications from Script Editor in System Settings > Notifications: macOS lists osascript's notifications under that name."
                );
            }
        }
        Err(e) => println!("Could not show a notification: {e}. Alerts are still logged: drawdown alerts"),
    }
    if !s.enabled {
        println!("Alerts are switched off in config.json (\"alerts\": {{\"enabled\": false}}), so none are raised.");
    } else if !s.desktop {
        println!("Desktop notifications are off (\"alerts\": {{\"desktop\": false}}), so alerts are only logged.");
    } else if let Some(q) = &s.quiet_hours {
        let now_quiet = alerts::in_quiet_hours(q, local(now_ms()).time());
        println!(
            "Quiet hours run {} to {}{}: alerts then are logged, not shown.",
            q.start,
            q.end,
            if now_quiet { " (now)" } else { "" }
        );
    }
    Ok(())
}
