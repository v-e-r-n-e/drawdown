mod calendar;
mod config;
mod connectors;
mod display;
mod insight;
mod line;
mod menubar;
mod ledger;
mod model;
mod pricing;
mod providers;
mod server;
mod tui;
mod alerts;
mod notify;
mod route;
mod signals;
mod sources;
mod windows;
mod records;
// The app's web views (macOS); their rules are tested everywhere.
#[cfg(any(target_os = "macos", test))]
mod webview;

use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use config::{expand_tilde, load_config, save_config, slugify, DrawdownConfig};
use model::{AccountConfig, BillingCycle, CreditBalance, Provider};
use providers::{claude, codex, collect_all, collect_and_record, grok, resolve_binary};
use std::collections::BTreeMap;
use std::fs;
use std::io::{self, IsTerminal, Read};
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

#[derive(Parser, Debug)]
#[command(
    name = "drawdown",
    version,
    about = "Track AI subscriptions, live OAuth quotas, credits, and projected spend across Claude, Codex, AGY and Grok"
)]
struct Cli {
    /// Custom path to config.json (defaults to ~/.config/drawdown/config.json)
    #[arg(long, global = true)]
    config: Option<PathBuf>,

    /// Output JSON instead of human-readable tables (shortcut for `drawdown status --json`)
    #[arg(long, global = true)]
    json: bool,

    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Collect and display live quotas, credits, tokens, and projected monthly spend (default)
    Status {
        /// Skip appending this snapshot to history.jsonl
        #[arg(long)]
        no_history: bool,
    },
    /// Continuously refresh status in the terminal
    Watch {
        /// Refresh interval in seconds
        #[arg(long, default_value_t = 60)]
        interval: u64,
    },
    /// Launch the interactive ratatui terminal UI (for keyboard-driven monitoring)
    Tui {
        /// Auto-refresh interval in seconds
        #[arg(long, default_value_t = 60)]
        interval: u64,
    },
    /// Launch the embedded local web dashboard and background poller
    Serve {
        /// Host address to bind (keep 127.0.0.1 for local-only access)
        #[arg(long, default_value = "127.0.0.1")]
        host: String,
        /// Port to bind
        #[arg(long, default_value_t = 7742)]
        port: u16,
        /// Background polling interval in seconds (0 disables background polling)
        #[arg(long, default_value_t = 120)]
        interval: u64,
        /// Open the dashboard URL in the default browser
        #[arg(long)]
        open: bool,
    },
    /// One short line for tmux, shell prompts and status bars, from the last saved reading
    /// (exit 0 fine, 10 low or running out, 11 spent, 12 stale, 1 no reading yet)
    Line(line::LineArgs),
    /// The macOS menu bar item: limits at a glance, and a poller like `serve`
    Menubar(menubar::MenubarArgs),
    /// Initialize ~/.config/drawdown/config.json with default accounts
    Init {
        /// Overwrite existing config.json
        #[arg(long)]
        force: bool,
        /// Number of Claude accounts to pre-create (e.g. --claude-accounts 3)
        #[arg(long, default_value_t = 1)]
        claude_accounts: usize,
        /// Number of Codex accounts to pre-create
        #[arg(long, default_value_t = 1)]
        codex_accounts: usize,
    },
    /// Manage tracked subscriptions, profiles, cards, and manual credit balances
    Accounts {
        #[command(subcommand)]
        action: AccountAction,
    },
    /// Authenticate an account via its official OAuth CLI with isolated profile storage
    Auth {
        #[command(subcommand)]
        action: AuthAction,
    },
    /// One-step add & browser OAuth login for a new Claude, Codex, or AGY account
    Connect {
        /// Provider to connect: claude, codex, or agy
        #[arg(default_value = "claude")]
        provider: String,
        /// Optional email to pre-fill on the OAuth login page
        #[arg(long)]
        email: Option<String>,
        /// Optional display label (auto-named e.g. "Claude #2" if omitted)
        #[arg(long)]
        label: Option<String>,
        /// Optional monthly cost in USD
        #[arg(long, default_value_t = 0.0)]
        cost: f64,
        /// Optional payment card label
        #[arg(long)]
        card: Option<String>,
    },
    /// Launch a tracked account's CLI (`claude`, `codex`, `agy` or `grok`) with its isolated profile env
    Run {
        /// Account ID from `drawdown accounts list`
        account_id: String,
        /// Arguments forwarded directly to the provider CLI
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Check OAuth login status and optionally configure Claude Code's official statusLine hook
    Setup {
        /// Provider to inspect or configure: all, claude, codex, agy, grok
        #[arg(default_value = "all")]
        provider: String,
        /// Specific Claude account ID (omit to configure ALL Claude accounts)
        #[arg(long)]
        account: Option<String>,
        /// Write Claude Code's official statusLine hook to settings.json
        #[arg(long)]
        apply: bool,
        /// Show what would be written to Claude settings.json without modifying it
        #[arg(long)]
        dry_run: bool,
    },
    /// Token usage from raw logs (scan, usage), and the Claude Code statusLine hook
    Ingest {
        #[command(subcommand)]
        source: IngestSource,
    },
    /// How much of each limit expired unused at its reset, and how long limits sat at zero
    Waste {
        /// How many days back to cover
        #[arg(long, default_value_t = 30)]
        days: u32,
    },
    /// Suggest which account to use next (drawdown never switches accounts for you)
    Next {
        /// Only rank this provider's accounts: claude, codex, agy or grok
        #[arg(long)]
        provider: Option<String>,
    },
    /// Recent alerts; `drawdown alerts test` sends a sample notification
    Alerts {
        #[command(subcommand)]
        action: Option<signals::AlertsAction>,
        /// How many to show
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },
    /// Usage by project folder: tokens, turns and API-rate cost per project
    Projects {
        /// How many days back to count
        #[arg(long, default_value_t = 30)]
        days: u32,
    },
    /// The most expensive sessions: account, project, turns, tokens and API-rate cost
    Sessions {
        /// How many days back to count
        #[arg(long, default_value_t = 7)]
        days: u32,
        /// Only sessions in this project (its short name or its folder)
        #[arg(long)]
        project: Option<String>,
        /// How many sessions to list
        #[arg(long, default_value_t = 50)]
        limit: usize,
    },
    /// Inspect or rebuild the usage ledger
    #[command(hide = true)]
    Ledger {
        #[command(subcommand)]
        action: ledger::LedgerAction,
    },
    /// Your personal records over the whole ledger: biggest day, week, month, session, streak
    Records,
}

#[derive(Subcommand, Debug)]
enum AuthAction {
    /// Run the provider's official OAuth browser login inside this account's isolated profile
    Login {
        /// Account ID (e.g. claude-default, claude-2, codex-work, agy-default)
        account_id: String,
    },
}

#[derive(Subcommand, Debug)]
enum AccountAction {
    /// List configured accounts
    List,
    /// Add or update a subscription/profile
    Add {
        /// Provider: claude, codex, agy, grok, api or local
        #[arg(long)]
        provider: String,
        /// Display name (e.g. "Claude Max #2")
        #[arg(long)]
        label: String,
        /// Optional email, org, or account handle (shown alongside auto-detected identity)
        #[arg(long, alias = "email")]
        identifier: Option<String>,
        /// Optional custom ID slug (auto-generated from provider + label if omitted)
        #[arg(long)]
        id: Option<String>,
        /// Plan tier name (e.g. "Claude Max 20x", "ChatGPT Pro", "Google AI Ultra")
        #[arg(long, default_value = "")]
        plan: String,
        /// Monthly cost in USD (if omitted, inferred from well-known plan names or 0)
        #[arg(long)]
        monthly_cost: Option<f64>,
        /// Billing cycle: monthly, annual, payg, free
        #[arg(long, default_value = "monthly")]
        billing_cycle: String,
        /// Renewal day of month (1-31)
        #[arg(long)]
        renewal_day: Option<u8>,
        /// Payment card or funding label (e.g. "Amex Gold ••1004")
        #[arg(long)]
        card: Option<String>,
        /// Custom profile dir (e.g. ~/.claude-2, ~/.codex-work, or a Grok account's GROK_HOME). Auto-assigned if adding a 2nd/3rd account!
        #[arg(long)]
        profile_dir: Option<String>,
        /// Custom CLI binary path override
        #[arg(long)]
        cli_path: Option<String>,
        /// Optional initial manual credit balance
        #[arg(long)]
        credits: Option<f64>,
        /// Unit for manual credit balance (default: USD)
        #[arg(long, default_value = "USD")]
        credits_unit: String,
    },
    /// Remove an account by ID
    Remove {
        id: String,
    },
    /// Set or update a manually tracked credit/card balance on an account
    SetCredits {
        id: String,
        remaining: f64,
        #[arg(long)]
        total: Option<f64>,
        #[arg(long, default_value = "USD")]
        unit: String,
        #[arg(long)]
        label: Option<String>,
    },
}

#[derive(Subcommand, Debug)]
enum IngestSource {
    /// Read Claude Code's official statusLine JSON from stdin and cache live rate limits
    ClaudeStatusline {
        #[arg(long, default_value = "claude-default")]
        account: String,
        /// Optional previous statusLine command to chain and display its output
        #[arg(long)]
        chain: Option<String>,
    },
    /// Read raw logs and say what they hold, writing nothing: the shapes found and where each
    /// field came from, the turns by destination and account, what was skipped and why, and a
    /// config block to paste
    Scan {
        /// Files, folders or globs
        #[arg(required = true)]
        paths: Vec<String>,
    },
    /// Append token usage lines (one JSON object per line, the drop-in format) from standard
    /// input to the inbox, which every reading reads
    Usage {
        /// The inbox file to append to, and the source name match rules see (default: usage)
        #[arg(long)]
        source: Option<String>,
    },
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    // `line` answers from the saved reading in milliseconds, and `menubar` needs the main thread
    // for its event loop (it starts its own runtime on another), so both skip the async runtime.
    match cli.command {
        Some(Commands::Line(args)) => {
            let code = line::run(&args, cli.json)?;
            std::process::exit(code)
        }
        Some(Commands::Menubar(args)) => menubar::run(cli.config, args, cli.json),
        command => async_main(Cli { command, ..cli }),
    }
}

#[tokio::main]
async fn async_main(cli: Cli) -> Result<()> {
    match cli.command {
        Some(Commands::Line(_) | Commands::Menubar(_)) => unreachable!("handled before the runtime starts"),
        None => run_status(cli.config.as_deref(), cli.json, false).await,
        Some(Commands::Status { no_history }) => {
            run_status(cli.config.as_deref(), cli.json, no_history).await
        }
        Some(Commands::Watch { interval }) => {
            run_watch(cli.config.as_deref(), interval.max(5)).await
        }
        Some(Commands::Tui { interval }) => tui::run_tui(cli.config, interval).await,
        Some(Commands::Serve {
            host,
            port,
            interval,
            open,
        }) => {
            let (cfg, path, exists) = load_config(cli.config.as_deref())?;
            if !exists {
                let _ = save_config(&cfg, &path);
            }
            server::run_server(&host, port, interval, path, cfg, open).await
        }
        Some(Commands::Init {
            force,
            claude_accounts,
            codex_accounts,
        }) => run_init(cli.config.as_deref(), force, claude_accounts, codex_accounts),
        Some(Commands::Accounts { action }) => run_accounts(cli.config.as_deref(), action, cli.json),
        Some(Commands::Auth { action }) => match action {
            AuthAction::Login { account_id } => run_auth_login(cli.config.as_deref(), &account_id),
        },
        Some(Commands::Connect {
            provider,
            email,
            label,
            cost,
            card,
        }) => run_connect(cli.config.as_deref(), &provider, email, label, cost, card),
        Some(Commands::Run { account_id, args }) => {
            run_profile_cli(cli.config.as_deref(), &account_id, &args)
        }
        Some(Commands::Setup {
            provider,
            account,
            apply,
            dry_run,
        }) => run_setup(
            cli.config.as_deref(),
            &provider,
            account.as_deref(),
            apply,
            dry_run,
        ),
        Some(Commands::Ingest { source }) => match source {
            IngestSource::ClaudeStatusline { account, chain } => {
                run_ingest_claude_statusline(&account, chain.as_deref())
            }
            IngestSource::Scan { paths } => sources::run_scan(cli.config.as_deref(), &paths, cli.json),
            IngestSource::Usage { source } => sources::run_usage(source.as_deref(), cli.json),
        },
        Some(Commands::Waste { days }) => signals::run_waste(cli.config.as_deref(), days, cli.json),
        Some(Commands::Next { provider }) => {
            signals::run_next(cli.config.as_deref(), provider.as_deref(), cli.json).await
        }
        Some(Commands::Alerts { action, limit }) => {
            signals::run_alerts(cli.config.as_deref(), action, limit, cli.json)
        }
        Some(Commands::Projects { days }) => {
            ledger::run_projects(cli.config.as_deref(), days, cli.json)
        }
        Some(Commands::Sessions {
            days,
            project,
            limit,
        }) => ledger::run_sessions(cli.config.as_deref(), days, project.as_deref(), limit, cli.json),
        Some(Commands::Ledger { action }) => ledger::run_ledger(cli.config.as_deref(), action, cli.json),
        Some(Commands::Records) => records::run_records(cli.config.as_deref(), cli.json),
    }
}

fn run_init(
    custom_cfg: Option<&std::path::Path>,
    force: bool,
    claude_count: usize,
    codex_count: usize,
) -> Result<()> {
    let (_, path, exists) = load_config(custom_cfg)?;
    if exists && !force {
        println!(
            "Config already exists at {} (pass --force to overwrite).",
            path.display()
        );
        return Ok(());
    }

    let mut cfg = DrawdownConfig::default();
    if claude_count > 1 {
        if let Some(first) = cfg.accounts.iter_mut().find(|a| a.provider == Provider::Claude) {
            first.label = "Claude #1 (Primary)".to_string();
        }
        for i in 2..=claude_count {
            cfg.accounts.push(AccountConfig {
                id: format!("claude-{i}"),
                provider: Provider::Claude,
                label: format!("Claude #{i}"),
                account_identifier: None,
                plan: "Claude Subscription".to_string(),
                monthly_cost_usd: 0.0,
                billing_cycle: BillingCycle::Monthly,
                renewal_day: None,
                payment_method: None,
                manual_credits: None,
                cli_path: None,
                profile_dir: Some(format!("~/.claude-{i}")),
                env: BTreeMap::new(),
                enabled: true,
                notes: Some(format!(
                    "Isolated Claude profile (~/.claude-{i}). Authenticate with `drawdown auth login claude-{i}`."
                )),
                rules: Default::default(),
                connector: Default::default(),
            });
        }
    }

    if codex_count > 1 {
        if let Some(first) = cfg.accounts.iter_mut().find(|a| a.provider == Provider::Codex) {
            first.label = "OpenAI Codex #1 (Primary)".to_string();
        }
        for i in 2..=codex_count {
            cfg.accounts.push(AccountConfig {
                id: format!("codex-{i}"),
                provider: Provider::Codex,
                label: format!("OpenAI Codex #{i}"),
                account_identifier: None,
                plan: "ChatGPT Subscription".to_string(),
                monthly_cost_usd: 0.0,
                billing_cycle: BillingCycle::Monthly,
                renewal_day: None,
                payment_method: None,
                manual_credits: None,
                cli_path: None,
                profile_dir: Some(format!("~/.codex-{i}")),
                env: BTreeMap::new(),
                enabled: true,
                notes: Some(format!(
                    "Isolated Codex profile (~/.codex-{i}). Authenticate with `drawdown auth login codex-{i}`."
                )),
                rules: Default::default(),
                connector: Default::default(),
            });
        }
    }

    save_config(&cfg, &path)?;
    println!("Initialized config at {} with {} accounts.", path.display(), cfg.accounts.len());
    if claude_count > 1 {
        println!("\nNext steps for your {claude_count} Claude accounts:");
        println!("  1. Wire live quota hooks for all profiles:  drawdown setup claude --apply");
        for i in 2..=claude_count {
            println!("  {}. Sign in Claude #{i} via OAuth:           drawdown auth login claude-{i}", i);
        }
    }
    println!("\nSet monthly costs & cards via `drawdown accounts add` or visually in `drawdown serve --open`.");
    Ok(())
}

async fn run_status(
    custom_cfg: Option<&std::path::Path>,
    as_json: bool,
    no_history: bool,
) -> Result<()> {
    let (cfg, path, _) = load_config(custom_cfg)?;
    let report = if no_history {
        collect_all(&cfg.accounts, &path).await
    } else {
        collect_and_record(&cfg.accounts, &path).await
    };
    if as_json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        let use_color = io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none();
        print!("{}", display::render_terminal_report(&report, use_color));
    }
    Ok(())
}

async fn run_watch(custom_cfg: Option<&std::path::Path>, interval_secs: u64) -> Result<()> {
    let use_color = io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none();
    loop {
        let (cfg, path, _) = load_config(custom_cfg)?;
        let report = collect_and_record(&cfg.accounts, &path).await;
        print!("\x1b[2J\x1b[H");
        print!("{}", display::render_terminal_report(&report, use_color));
        println!("Watching every {interval_secs}s (Ctrl+C to exit)...");
        tokio::time::sleep(Duration::from_secs(interval_secs)).await;
    }
}

fn run_accounts(
    custom_cfg: Option<&std::path::Path>,
    action: AccountAction,
    as_json: bool,
) -> Result<()> {
    let (mut cfg, path, _) = load_config(custom_cfg)?;
    match action {
        AccountAction::List => {
            if as_json {
                println!("{}", serde_json::to_string_pretty(&cfg.accounts)?);
            } else {
                println!(
                    "{:<20} {:<8} {:<24} {:<18} {:>9}  {}",
                    "ID", "PROVIDER", "LABEL", "PLAN", "COST/MO", "CARD / PROFILE"
                );
                println!("{}", "-".repeat(98));
                for a in &cfg.accounts {
                    let extra = match (&a.payment_method, &a.profile_dir) {
                        (Some(c), Some(p)) => format!("{c} · {p}"),
                        (Some(c), None) => c.clone(),
                        (None, Some(p)) => p.clone(),
                        (None, None) => "default".to_string(),
                    };
                    println!(
                        "{:<20} {:<8} {:<24} {:<18} {:>8.2}  {}",
                        a.id,
                        a.provider.as_str(),
                        a.label,
                        if a.plan.is_empty() { "-" } else { &a.plan },
                        a.monthly_cost_usd,
                        extra
                    );
                }
                println!("\nConfig file: {}", path.display());
            }
        }
        AccountAction::Add {
            provider,
            label,
            identifier,
            id,
            plan,
            monthly_cost,
            billing_cycle,
            renewal_day,
            card,
            profile_dir,
            cli_path,
            credits,
            credits_unit,
        } => {
            let Some(prov) = Provider::from_str_loose(&provider) else {
                bail!("Unknown provider `{provider}`. Use one of: claude, codex, agy, grok, api, local.");
            };
            let Some(cycle) = BillingCycle::from_str_loose(&billing_cycle) else {
                bail!("Unknown billing cycle `{billing_cycle}`. Use: monthly, annual, payg, free.");
            };
            let slug = id.unwrap_or_else(|| slugify(&format!("{}-{}", prov.as_str(), label)));
            if slug.is_empty() {
                bail!("Could not derive a valid account ID; pass --id explicitly.");
            }
            let cost = monthly_cost
                .or_else(|| pricing::suggested_monthly_price(&plan))
                .unwrap_or(0.0);

            // Auto-assign isolated profile_dir if adding a second/third Claude, Codex or Grok account
            let already_has_default = cfg
                .accounts
                .iter()
                .any(|a| a.provider == prov && a.id != slug && a.profile_dir.is_none());
            let resolved_profile_dir = match profile_dir {
                Some(p) if !p.trim().is_empty() => Some(p),
                _ if already_has_default && matches!(prov, Provider::Claude | Provider::Codex | Provider::Grok) => {
                    let prefix = match prov {
                        Provider::Claude => "~/.claude",
                        Provider::Codex => "~/.codex",
                        Provider::Grok => "~/.grok",
                        // Not reached: only Claude, Codex and Grok profiles get a folder.
                        Provider::Agy | Provider::Api | Provider::Local => "~/.agy",
                    };
                    let auto_dir = format!("{prefix}-{slug}");
                    println!(
                        "Auto-assigned isolated profile_dir `{auto_dir}` so OAuth login doesn't collide with your primary {} account.",
                        prov.display_name()
                    );
                    Some(auto_dir)
                }
                _ => None,
            };

            let manual_credits = credits.map(|rem| CreditBalance {
                remaining: rem,
                total: None,
                unit: credits_unit,
                unlimited: false,
                source: "manual".to_string(),
                label: Some("Tracked Credits".to_string()),
            });

            let acc = AccountConfig {
                id: slug.clone(),
                provider: prov,
                label,
                account_identifier: identifier,
                plan,
                monthly_cost_usd: cost,
                billing_cycle: cycle,
                renewal_day,
                payment_method: card,
                manual_credits,
                cli_path,
                profile_dir: resolved_profile_dir,
                env: BTreeMap::new(),
                enabled: true,
                notes: None,
                rules: Default::default(),
                connector: Default::default(),
            };

            if let Some(pos) = cfg.accounts.iter().position(|a| a.id == slug) {
                // The match rules, prices and connector settings are set in the config file: keep them.
                let rules = cfg.accounts[pos].rules.clone();
                let connector = cfg.accounts[pos].connector.clone();
                cfg.accounts[pos] = AccountConfig { rules, connector, ..acc };
                save_config(&cfg, &path)?;
                println!("Updated account `{slug}` in {}", path.display());
            } else {
                let metered = acc.provider.is_metered();
                cfg.accounts.push(acc);
                save_config(&cfg, &path)?;
                println!("Added account `{slug}` to {}", path.display());
                if metered {
                    println!("Give it a \"match\" rule or a \"service\" in the config file so it claims turns from your raw log sources (see docs/sources.md).");
                } else if prov == Provider::Grok {
                    println!("Grok Build signs in from its own CLI. If this home has no login yet, run:  drawdown auth login {slug}");
                } else {
                    println!("To sign into this profile via OAuth, run:  drawdown auth login {slug}");
                }
            }
        }
        AccountAction::Remove { id } => {
            let before = cfg.accounts.len();
            cfg.accounts.retain(|a| a.id != id);
            if cfg.accounts.len() == before {
                bail!("Account `{id}` not found in {}", path.display());
            }
            save_config(&cfg, &path)?;
            println!("Removed account `{id}` from {}", path.display());
        }
        AccountAction::SetCredits {
            id,
            remaining,
            total,
            unit,
            label,
        } => {
            let Some(acc) = cfg.accounts.iter_mut().find(|a| a.id == id) else {
                bail!("Account `{id}` not found in {}", path.display());
            };
            acc.manual_credits = Some(CreditBalance {
                remaining,
                total,
                unit,
                unlimited: false,
                source: "manual".to_string(),
                label: label.or_else(|| Some("Tracked Credits".to_string())),
            });
            save_config(&cfg, &path)?;
            println!("Updated credits for `{id}` in {}", path.display());
        }
    }
    Ok(())
}

/// One-step helper: adds the next isolated profile and immediately launches browser OAuth.
fn run_connect(
    custom_cfg: Option<&std::path::Path>,
    provider_str: &str,
    email: Option<String>,
    label: Option<String>,
    monthly_cost: f64,
    card: Option<String>,
) -> Result<()> {
    let Some(prov) = Provider::from_str_loose(provider_str) else {
        bail!("Unknown provider `{provider_str}`. Use: claude, codex, or agy.");
    };
    if prov.is_metered() {
        bail!("api and local accounts have no sign-in. Add one with `drawdown accounts add --provider {}` and a match rule in the config (see docs/sources.md).", prov.as_str());
    }
    if prov == Provider::Grok {
        bail!("Grok Build signs in from its own CLI: add the account with `drawdown accounts add --provider grok --label Grok`, then run `drawdown auth login <id>` (or `grok login`) in a terminal.");
    }
    let (mut cfg, path, _) = load_config(custom_cfg)?;
    let count = cfg.accounts.iter().filter(|a| a.provider == prov).count();
    let mut n = count + 1;
    let mut id = format!("{}-{n}", prov.as_str());
    while cfg.accounts.iter().any(|a| a.id == id) {
        n += 1;
        id = format!("{}-{n}", prov.as_str());
    }
    let has_default = cfg
        .accounts
        .iter()
        .any(|a| a.provider == prov && a.profile_dir.is_none());
    let profile_dir = if has_default {
        let prefix = match prov {
            Provider::Claude => "~/.claude",
            Provider::Codex => "~/.codex",
            Provider::Agy => "~/.agy",
            // Turned away above.
            Provider::Grok | Provider::Api | Provider::Local => "",
        };
        Some(format!("{prefix}-{n}"))
    } else {
        None
    };

    let display_label = label.unwrap_or_else(|| format!("{} #{n}", prov.display_name()));
    cfg.accounts.push(AccountConfig {
        id: id.clone(),
        provider: prov,
        label: display_label.clone(),
        account_identifier: email,
        plan: match prov {
            Provider::Claude => "Claude Subscription".to_string(),
            Provider::Codex => "ChatGPT Subscription".to_string(),
            Provider::Agy => "Google AI".to_string(),
            Provider::Grok | Provider::Api | Provider::Local => String::new(),
        },
        monthly_cost_usd: monthly_cost,
        billing_cycle: BillingCycle::Monthly,
        renewal_day: None,
        payment_method: card,
        manual_credits: None,
        cli_path: None,
        profile_dir,
        env: BTreeMap::new(),
        enabled: true,
        notes: None,
        rules: Default::default(),
        connector: Default::default(),
    });
    save_config(&cfg, &path)?;
    println!("Added `{display_label}` (id: {id}) -> launching browser OAuth...");
    run_auth_login(custom_cfg, &id)
}

/// Interactively launches the official OAuth login flow for a specific account profile.
fn run_auth_login(custom_cfg: Option<&std::path::Path>, account_id: &str) -> Result<()> {
    let (cfg, _, _) = load_config(custom_cfg)?;
    let Some(acc) = cfg.accounts.iter().find(|a| a.id == account_id) else {
        bail!("Account `{account_id}` not found. Run `drawdown accounts list` to see available IDs.");
    };

    match acc.provider {
        Provider::Claude => {
            let Some(bin) = resolve_binary("claude", acc.cli_path.as_deref()) else {
                bail!("`claude` CLI not found in PATH or ~/.local/bin. Install Claude Code first.");
            };
            let (claude_dir, explicit_dir) = claude::resolve_claude_profile(acc);
            fs::create_dir_all(&claude_dir)?;

            // Auto-wire statusLine hook for this isolated profile so live 5h/7d quotas flow immediately
            let drawdown_bin = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("drawdown"));
            let (settings_path, _) =
                claude::install_statusline_hook(&claude_dir, &acc.id, &drawdown_bin, false)?;
            println!(
                "Wired Claude statusLine hook for `{}` in {}",
                acc.id,
                settings_path.display()
            );

            let mut cmd = std::process::Command::new(&bin);
            cmd.args(["auth", "login", "--claudeai"])
                .env_remove("ANTHROPIC_API_KEY")
                .env_remove("ANTHROPIC_AUTH_TOKEN");
            if let Some(ref ident) = acc.account_identifier {
                if ident.contains('@') && !ident.contains(' ') {
                    cmd.args(["--email", ident]);
                }
            }
            match &explicit_dir {
                Some(dir) => {
                    println!("Launching Anthropic OAuth login with isolated CLAUDE_CONFIG_DIR={}", dir.display());
                    cmd.env("CLAUDE_CONFIG_DIR", dir);
                }
                None => {
                    println!("Launching Anthropic OAuth login for primary Claude profile (~/.claude)...");
                    cmd.env_remove("CLAUDE_CONFIG_DIR");
                }
            }
            for (k, v) in &acc.env {
                cmd.env(k, v);
            }
            let status = cmd.status().context("Failed to launch `claude auth login`")?;
            if !status.success() {
                println!("Note: if `claude auth login` is unavailable in your Claude Code version, run `drawdown run {}` and use `/login` inside Claude Code.", acc.id);
            } else {
                println!("OAuth login complete for `{}`. Launch this profile anytime with `drawdown run {}`.", acc.id, acc.id);
            }
        }
        Provider::Codex => {
            let Some(bin) = resolve_binary("codex", acc.cli_path.as_deref()) else {
                bail!("`codex` CLI not found. Install with `npm i -g @openai/codex`.");
            };
            let codex_home = codex::resolve_codex_home(acc);
            fs::create_dir_all(&codex_home)?;
            println!(
                "Launching OpenAI Codex OAuth login with CODEX_HOME={}...",
                codex_home.display()
            );
            let mut cmd = std::process::Command::new(&bin);
            cmd.arg("login").env("CODEX_HOME", &codex_home);
            for (k, v) in &acc.env {
                cmd.env(k, v);
            }
            let status = cmd.status().context("Failed to launch `codex login`")?;
            if !status.success() {
                bail!("`codex login` exited with status {status}");
            }
        }
        Provider::Agy => {
            let Some(bin) = resolve_binary("agy", acc.cli_path.as_deref()) else {
                bail!("`agy` CLI not found.");
            };
            println!("Launching `agy` for Google OAuth sign-in...");
            let mut cmd = std::process::Command::new(&bin);
            if let Some(dir) = &acc.profile_dir {
                let p = expand_tilde(dir);
                fs::create_dir_all(&p)?;
                cmd.env("HOME", p);
            }
            for (k, v) in &acc.env {
                cmd.env(k, v);
            }
            let status = cmd.status().context("Failed to launch `agy`")?;
            if !status.success() {
                bail!("`agy` exited with status {status}");
            }
        }
        Provider::Grok => {
            let Some(bin) = resolve_binary("grok", acc.cli_path.as_deref()) else {
                bail!("`grok` CLI not found. Install Grok Build first.");
            };
            let grok_home = grok::resolve_grok_home(acc);
            fs::create_dir_all(&grok_home)?;
            println!("Launching `grok login` with GROK_HOME={}...", grok_home.display());
            let mut cmd = std::process::Command::new(&bin);
            cmd.arg("login").env("GROK_HOME", &grok_home);
            for (k, v) in &acc.env {
                cmd.env(k, v);
            }
            let status = cmd.status().context("Failed to launch `grok login`")?;
            if !status.success() {
                bail!("`grok login` exited with status {status}");
            }
        }
        Provider::Api | Provider::Local => {
            bail!("`{account_id}` is an {} account: it has no sign-in, its usage comes from raw log sources.", acc.provider.as_str());
        }
    }
    Ok(())
}

/// Runs a tracked account's CLI with its exact isolated profile environment.
fn run_profile_cli(
    custom_cfg: Option<&std::path::Path>,
    account_id: &str,
    args: &[String],
) -> Result<()> {
    let (cfg, _, _) = load_config(custom_cfg)?;
    let Some(acc) = cfg.accounts.iter().find(|a| a.id == account_id) else {
        bail!("Account `{account_id}` not found. Run `drawdown accounts list` to see available IDs.");
    };

    let (bin_name, bin) = match acc.provider {
        Provider::Claude => ("claude", resolve_binary("claude", acc.cli_path.as_deref())),
        Provider::Codex => ("codex", resolve_binary("codex", acc.cli_path.as_deref())),
        Provider::Agy => ("agy", resolve_binary("agy", acc.cli_path.as_deref())),
        Provider::Grok => ("grok", resolve_binary("grok", acc.cli_path.as_deref())),
        Provider::Api | Provider::Local => {
            bail!("`{account_id}` is an {} account: it has no CLI to run.", acc.provider.as_str())
        }
    };
    let Some(bin_path) = bin else {
        bail!("`{bin_name}` binary not found.");
    };

    let mut cmd = std::process::Command::new(&bin_path);
    cmd.args(args);
    match acc.provider {
        Provider::Claude => {
            let (_, explicit_dir) = claude::resolve_claude_profile(acc);
            match explicit_dir {
                Some(dir) => {
                    fs::create_dir_all(&dir)?;
                    cmd.env("CLAUDE_CONFIG_DIR", dir);
                }
                None => {
                    cmd.env_remove("CLAUDE_CONFIG_DIR");
                }
            }
        }
        Provider::Codex => {
            let codex_home = codex::resolve_codex_home(acc);
            fs::create_dir_all(&codex_home)?;
            cmd.env("CODEX_HOME", codex_home);
        }
        Provider::Agy => {
            if let Some(dir) = &acc.profile_dir {
                let p = expand_tilde(dir);
                fs::create_dir_all(&p)?;
                cmd.env("HOME", p);
            }
        }
        Provider::Grok => {
            let grok_home = grok::resolve_grok_home(acc);
            fs::create_dir_all(&grok_home)?;
            cmd.env("GROK_HOME", grok_home);
        }
        // Turned away above.
        Provider::Api | Provider::Local => {}
    }
    for (k, v) in &acc.env {
        cmd.env(k, v);
    }

    let status = cmd
        .status()
        .with_context(|| format!("Failed to launch {}", bin_path.display()))?;
    if !status.success() {
        std::process::exit(status.code().unwrap_or(1));
    }
    Ok(())
}

fn run_setup(
    custom_cfg: Option<&std::path::Path>,
    provider_filter: &str,
    account_id: Option<&str>,
    apply: bool,
    dry_run: bool,
) -> Result<()> {
    let (cfg, _, _) = load_config(custom_cfg)?;
    let filter = provider_filter.trim().to_ascii_lowercase();

    println!("DRAWDOWN OAuth & Provider Setup\n{}", "─".repeat(64));

    if filter == "all" || filter == "agy" || filter == "antigravity" {
        let bin = resolve_binary("agy", None);
        println!("\n1. AGY / Antigravity (Google OAuth via `agy usage --json`)");
        match bin {
            Some(p) => println!("   Binary:   found at {}", p.display()),
            None => println!("   Binary:   NOT FOUND (install `agy` first)"),
        }
        println!("   Auth:     Run `drawdown auth login agy-default` (or `agy` directly).");
    }

    if filter == "all" || filter == "codex" || filter == "openai" {
        let bin = resolve_binary("codex", None);
        println!("\n2. OpenAI Codex (OAuth via `codex app-server` + local sessions)");
        match bin {
            Some(p) => println!("   Binary:   found at {}", p.display()),
            None => println!("   Binary:   NOT FOUND (install with `npm i -g @openai/codex`)"),
        }
        for acc in cfg.accounts.iter().filter(|a| a.provider == Provider::Codex) {
            let home = codex::resolve_codex_home(acc);
            let auth_ok = home.join("auth.json").exists();
            println!(
                "   Profile:  {:<18} ({}) -> auth.json {}",
                acc.id,
                home.display(),
                if auth_ok { "present" } else { "missing" }
            );
        }
        println!("   Auth:     Run `drawdown auth login <account_id>` for each Codex profile.");
    }

    if filter == "all" || filter == "claude" || filter == "anthropic" {
        let bin = resolve_binary("claude", None);
        println!("\n3. Claude (Isolated OAuth per CLAUDE_CONFIG_DIR + official `statusLine` hook)");
        match bin {
            Some(p) => println!("   Binary:   found at {}", p.display()),
            None => println!("   Binary:   NOT FOUND (install Claude Code first)"),
        }
        let targets: Vec<&AccountConfig> = cfg
            .accounts
            .iter()
            .filter(|a| {
                a.provider == Provider::Claude
                    && account_id.map_or(true, |wanted| a.id == wanted)
            })
            .collect();

        if targets.is_empty() {
            println!("   No matching Claude accounts in config. Add one with `drawdown accounts add --provider claude ...`");
        }

        let drawdown_bin = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("drawdown"));
        for acc in targets {
            let claude_dir = claude::resolve_claude_dir(acc);
            let configured = claude::is_statusline_configured(&claude_dir);
            println!(
                "   Profile:  {:<18} ({}) -> statusLine hook {}",
                acc.id,
                claude_dir.display(),
                if configured { "installed" } else { "not installed" }
            );
            if apply || dry_run {
                let (settings_path, cmd) =
                    claude::install_statusline_hook(&claude_dir, &acc.id, &drawdown_bin, dry_run)?;
                if dry_run {
                    println!("             [dry-run] Would set statusLine in {}:", settings_path.display());
                    println!("             {cmd}");
                } else {
                    println!("             Installed statusLine hook in {}:", settings_path.display());
                    println!("             {cmd}");
                }
            } else if !configured {
                println!(
                    "             Run `drawdown setup claude --account {} --apply` (or omit --account for all).",
                    acc.id
                );
            }
        }
        println!("   Login:    Run `drawdown auth login <account_id>` for each Claude account.");
        println!("   Switch:   Launch any profile with `drawdown run <account_id>` (sets CLAUDE_CONFIG_DIR automatically).");
    }

    if filter == "all" || filter == "grok" || filter == "xai" || filter == "grok-build" {
        let bin = resolve_binary("grok", None);
        println!("\n4. Grok Build (files only: session usage files and the plan readings in its log)");
        match bin {
            Some(p) => println!("   Binary:   found at {}", p.display()),
            None => println!("   Binary:   NOT FOUND (install Grok Build first)"),
        }
        let accounts: Vec<&AccountConfig> = cfg.accounts.iter().filter(|a| a.provider == Provider::Grok).collect();
        if accounts.is_empty() {
            println!("   No Grok accounts in config. Add one with `drawdown accounts add --provider grok --label Grok`.");
        }
        for acc in accounts {
            let home = grok::resolve_grok_home(acc);
            // Looked for, never opened.
            let login = home.join("auth.json").is_file();
            println!(
                "   Profile:  {:<18} ({}) -> sessions {}, log {}, login {}",
                acc.id,
                home.display(),
                if grok::sessions_dir(&home).is_dir() { "present" } else { "missing" },
                if grok::log_path(&home).is_file() { "present" } else { "missing" },
                if login { "present" } else { "missing" }
            );
        }
        println!("   Login:    Run `grok login` in a terminal (or `drawdown auth login <account_id>`, which sets GROK_HOME).");
        println!("   Limits:   Read from the log Grok Build writes each time you use it: as fresh as your last Grok session.");
    }

    Ok(())
}

fn run_ingest_claude_statusline(account_id: &str, chain_cmd: Option<&str>) -> Result<()> {
    let mut raw = String::new();
    io::stdin()
        .read_to_string(&mut raw)
        .context("Failed to read statusLine JSON from stdin")?;

    let rendered = claude::ingest_statusline_json(account_id, &raw).unwrap_or_default();

    if let Some(prev) = chain_cmd {
        if let Ok(mut child) = std::process::Command::new("sh")
            .arg("-c")
            .arg(prev)
            .stdin(Stdio::piped())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .spawn()
        {
            if let Some(mut stdin) = child.stdin.take() {
                use std::io::Write;
                let _ = stdin.write_all(raw.as_bytes());
            }
            let _ = child.wait();
            return Ok(());
        }
    }

    println!("{rendered}");
    Ok(())
}
