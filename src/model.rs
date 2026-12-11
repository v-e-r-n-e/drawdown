use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Provider {
    Agy,
    Codex,
    Claude,
    /// xAI's Grok Build CLI: a subscription read from its own files on disk (session usage and
    /// the billing snapshot it logs), never by starting the CLI.
    Grok,
    /// Anything billed per token (OpenRouter, Fireworks, Venice, ...), read from raw log sources.
    /// Its dollars are what the usage cost, not an API-rate comparison. No plan limits.
    Api,
    /// Models served from your own hardware, read from raw log sources. Its turns cost nothing;
    /// the account may carry a monthly cost. No plan limits.
    Local,
}

impl Provider {
    pub fn as_str(&self) -> &'static str {
        match self {
            Provider::Agy => "agy",
            Provider::Codex => "codex",
            Provider::Claude => "claude",
            Provider::Grok => "grok",
            Provider::Api => "api",
            Provider::Local => "local",
        }
    }

    pub fn display_name(&self) -> &'static str {
        match self {
            Provider::Agy => "AGY / Antigravity",
            Provider::Codex => "OpenAI Codex",
            Provider::Claude => "Claude",
            Provider::Grok => "Grok",
            Provider::Api => "API",
            Provider::Local => "Local",
        }
    }

    pub fn from_str_loose(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "agy" | "antigravity" | "google" | "gemini" => Some(Provider::Agy),
            "codex" | "openai" | "chatgpt" => Some(Provider::Codex),
            "claude" | "anthropic" | "claude-code" => Some(Provider::Claude),
            "grok" | "xai" | "grok-build" => Some(Provider::Grok),
            "api" | "metered" | "payg" => Some(Provider::Api),
            "local" | "self-hosted" => Some(Provider::Local),
            _ => None,
        }
    }

    /// Api and local accounts: usage from raw log sources, no plan limits and no CLI.
    pub fn is_metered(&self) -> bool {
        matches!(self, Provider::Api | Provider::Local)
    }
}

impl std::fmt::Display for Provider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BillingCycle {
    Monthly,
    Annual,
    PayAsYouGo,
    Free,
}

impl BillingCycle {
    pub fn from_str_loose(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "monthly" | "month" | "mo" => Some(BillingCycle::Monthly),
            "annual" | "yearly" | "year" | "yr" => Some(BillingCycle::Annual),
            "pay_as_you_go" | "payg" | "api" | "usage" => Some(BillingCycle::PayAsYouGo),
            "free" | "none" => Some(BillingCycle::Free),
            _ => None,
        }
    }
}

impl Default for BillingCycle {
    fn default() -> Self {
        BillingCycle::Monthly
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AccountConfig {
    /// Unique slug identifier (e.g. "agy-default", "claude-1", "claude-2", "codex-work")
    pub id: String,
    pub provider: Provider,
    /// Human-friendly display label
    pub label: String,
    /// Optional explicit email, org, or account handle (shown alongside auto-detected identity)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_identifier: Option<String>,
    /// Plan tier label (e.g. "Google AI Ultra", "ChatGPT Pro", "Claude Max 20x")
    #[serde(default)]
    pub plan: String,
    /// Effective monthly subscription cost in USD (if annual, store monthly equivalent)
    #[serde(default)]
    pub monthly_cost_usd: f64,
    #[serde(default)]
    pub billing_cycle: BillingCycle,
    /// Day of month subscription renews (1-31)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub renewal_day: Option<u8>,
    /// Optional payment card / funding source label (e.g. "Amex Gold ••1004", "Work Card")
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payment_method: Option<String>,
    /// Optional manually tracked prepaid credit / card balance (USD or provider credit units)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manual_credits: Option<CreditBalance>,
    /// Optional custom CLI binary path
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cli_path: Option<String>,
    /// Optional isolated profile directory (e.g. ~/.claude-2, ~/.codex-work, or a Grok account's
    /// GROK_HOME such as ~/.grok-work).
    /// Leave None for the primary default profile (important for macOS Keychain on Claude!).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile_dir: Option<String>,
    /// Optional extra environment variables for invoking this profile's CLI
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    /// Whether this account is active in polling & spend totals
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Optional notes
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notes: Option<String>,
    /// Api and local accounts: which turns from the raw log sources this account claims, and
    /// how to price them (`service`, `match`, `price_per_mtok`, `price_like`; see docs/sources.md).
    #[serde(flatten)]
    pub rules: crate::sources::AccountRules,
    /// Api and local accounts: what to ask the provider or the model server, and the balance to
    /// warn below (`api_key_env`, `fireworks_account_id`, `metrics_url`, `metrics_counters`,
    /// `low_balance_usd`; see docs/connectors.md). Kept apart from `rules`, which decide routing.
    #[serde(flatten, default)]
    pub connector: crate::connectors::ConnectorConfig,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreditBalance {
    /// Numeric balance remaining (USD or credit units)
    pub remaining: f64,
    /// Optional total/grant amount for progress bar display
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total: Option<f64>,
    /// Unit label, e.g. "USD" or "credits"
    #[serde(default = "default_usd")]
    pub unit: String,
    /// Whether the provider reports unlimited credits
    #[serde(default)]
    pub unlimited: bool,
    /// Whether this came from a live provider query or user config
    #[serde(default = "default_source_manual")]
    pub source: String,
    /// Optional description (e.g. "Google AI Credits", "Prepaid card", "Bonus grant")
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

fn default_usd() -> String {
    "USD".to_string()
}

fn default_source_manual() -> String {
    "manual".to_string()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthStatus {
    /// Authenticated via official CLI OAuth and returning live quota
    LiveOauth,
    /// Authenticated locally; live quota received via hook or recent session log
    LocalAndHook,
    /// Authenticated via OAuth / local session logs readable, live quota not yet triggered
    LocalOnly,
    /// CLI installed, needs user OAuth login
    NeedsAuth,
    /// Provider CLI not found and no local profile data found
    NotInstalled,
    /// Transient error querying provider
    Error,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QuotaBucket {
    pub id: String,
    pub group: String,
    pub name: String,
    /// Window label such as "5h", "weekly", "monthly"
    pub window: String,
    /// 0.0..=100.0 percentage remaining
    pub remaining_percent: f64,
    /// 0.0..=100.0 percentage used
    pub used_percent: f64,
    /// ISO-8601 UTC timestamp when this bucket resets, if known
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resets_at: Option<String>,
    /// Optional human description from provider
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Data source tag ("agy-cli", "codex-app-server", "codex-session-log", "claude-statusline")
    pub source: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TokenMetrics {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub reasoning_tokens: u64,
    pub total_tokens: u64,
    pub turns: u64,
    /// Estimated pay-as-you-go API dollar value for these tokens. On an `api` account, what the
    /// usage cost, priced as `cost` says; on a `local` account, nothing.
    pub estimated_api_value_usd: f64,
    /// `api` accounts only: which figure each turn's dollars came from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost: Option<CostBasis>,
}

/// Where the dollars of metered usage came from, turn by turn, in this order: the cost the log
/// recorded, else the account's own price, else drawdown's price table by model, else none.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct CostBasis {
    /// Dollars recorded in the logs (what the provider charged, or the harness's own estimate)
    pub logged_usd: f64,
    pub logged_turns: u64,
    /// Dollars at the account's `price_per_mtok` or `price_like`
    pub configured_usd: f64,
    pub configured_turns: u64,
    /// Dollars at drawdown's price table (list prices)
    pub list_usd: f64,
    pub list_turns: u64,
    /// Turns with no figure: nothing logged, no account price, model not in the table
    pub unpriced_turns: u64,
}

impl CostBasis {
    pub fn add(&mut self, o: &CostBasis) {
        self.logged_usd += o.logged_usd;
        self.logged_turns = self.logged_turns.saturating_add(o.logged_turns);
        self.configured_usd += o.configured_usd;
        self.configured_turns = self.configured_turns.saturating_add(o.configured_turns);
        self.list_usd += o.list_usd;
        self.list_turns = self.list_turns.saturating_add(o.list_turns);
        self.unpriced_turns = self.unpriced_turns.saturating_add(o.unpriced_turns);
    }

    pub fn total_usd(&self) -> f64 {
        self.logged_usd + self.configured_usd + self.list_usd
    }

    /// Adds `src` into `dst`, keeping `None` when neither has a basis.
    pub fn merge(dst: &mut Option<CostBasis>, src: &Option<CostBasis>) {
        if let Some(s) = src {
            dst.get_or_insert_with(CostBasis::default).add(s);
        }
    }
}

impl TokenMetrics {
    pub fn add_turn(
        &mut self,
        input: u64,
        output: u64,
        cache_read: u64,
        cache_write: u64,
        reasoning: u64,
        est_usd: f64,
    ) {
        self.input_tokens = self.input_tokens.saturating_add(input);
        self.output_tokens = self.output_tokens.saturating_add(output);
        self.cache_read_tokens = self.cache_read_tokens.saturating_add(cache_read);
        self.cache_write_tokens = self.cache_write_tokens.saturating_add(cache_write);
        self.reasoning_tokens = self.reasoning_tokens.saturating_add(reasoning);
        self.total_tokens = self.total_tokens.saturating_add(
            input
                .saturating_add(output)
                .saturating_add(cache_read)
                .saturating_add(cache_write),
        );
        self.turns = self.turns.saturating_add(1);
        self.estimated_api_value_usd += est_usd;
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UsageSummary {
    pub today: TokenMetrics,
    pub last_7d: TokenMetrics,
    #[serde(default)]
    pub month_to_date: TokenMetrics,
    pub last_30d: TokenMetrics,
    /// 30-day breakdown by model name
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub by_model_30d: BTreeMap<String, TokenMetrics>,
    /// Daily totals over the last 30 days keyed by YYYY-MM-DD, local days (`crate::calendar`)
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub by_day_30d: BTreeMap<String, TokenMetrics>,
    /// Source description ("~/.claude/projects", "~/.codex/sessions", etc.)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AccountTokenSpend {
    /// Actual out-of-pocket 30d spend (subscription cost + live overage, or API spend for PAYG)
    pub actual_spend_30d_usd: f64,
    /// Prorated/actual month-to-date out-of-pocket spend
    pub actual_spend_mtd_usd: f64,
    /// Token spend valued at standard pay-as-you-go API rates
    pub api_rate_today_usd: f64,
    pub api_rate_7d_usd: f64,
    pub api_rate_mtd_usd: f64,
    pub api_rate_30d_usd: f64,
    /// Net savings vs. paying raw API rates (api_rate_30d - actual_spend_30d)
    pub savings_30d_usd: f64,
    /// Effective discount vs. API rates: (1 - actual / api_rate) * 100
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effective_discount_pct: Option<f64>,
    /// Blended actual dollars paid per million tokens (30d)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actual_per_mtok_30d_usd: Option<f64>,
    /// Blended API-rate dollars per million tokens (30d)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_per_mtok_30d_usd: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelSpendRow {
    pub model: String,
    pub total_tokens: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub turns: u64,
    pub api_rate_usd: f64,
    pub allocated_actual_usd: f64,
    pub share_of_api_spend_pct: f64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DailyUsagePoint {
    pub date: String,
    pub total_tokens: u64,
    pub api_rate_usd: f64,
    pub claude_tokens: u64,
    pub codex_tokens: u64,
    pub agy_tokens: u64,
    pub claude_api_usd: f64,
    pub codex_api_usd: f64,
    pub agy_api_usd: f64,
    /// Grok accounts: tokens, and their value at API rates
    #[serde(default)]
    pub grok_tokens: u64,
    #[serde(default)]
    pub grok_api_usd: f64,
    /// Api accounts: tokens, and what they cost
    #[serde(default)]
    pub api_tokens: u64,
    #[serde(default)]
    pub api_usd: f64,
    /// Local accounts: tokens (they cost nothing per turn)
    #[serde(default)]
    pub local_tokens: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct GlobalTokenSpend {
    pub today: TokenMetrics,
    pub last_7d: TokenMetrics,
    pub month_to_date: TokenMetrics,
    pub last_30d: TokenMetrics,
    pub actual_spend_30d_usd: f64,
    pub actual_spend_mtd_usd: f64,
    pub api_rate_today_usd: f64,
    pub api_rate_7d_usd: f64,
    pub api_rate_mtd_usd: f64,
    pub api_rate_30d_usd: f64,
    pub api_rate_projected_30d_usd: f64,
    pub savings_30d_usd: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effective_discount_pct: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actual_per_mtok_30d_usd: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_per_mtok_30d_usd: Option<f64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub by_model_30d: Vec<ModelSpendRow>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub daily_30d: Vec<DailyUsagePoint>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AccountSnapshot {
    pub account: AccountConfig,
    pub collected_at: String,
    pub auth_status: AuthStatus,
    /// Detected plan from provider if available (e.g. "Ultra", "pro", "team", "max")
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detected_plan: Option<String>,
    /// Auto-inferred monthly subscription cost (USD) from detected provider plan
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detected_monthly_cost_usd: Option<f64>,
    /// Auto-detected renewal day of month (1-31) if reported (e.g. from subscriptionCreatedAt)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detected_renewal_day: Option<u8>,
    /// Effective monthly cost used in totals (user override if > 0, else detected_monthly_cost_usd)
    #[serde(default)]
    pub effective_monthly_cost_usd: f64,
    /// True when effective_monthly_cost_usd was auto-inferred from provider plan metadata
    #[serde(default)]
    pub cost_is_auto: bool,
    /// Detected email or user handle if reported by official CLI
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detected_identity: Option<String>,
    /// Live or cached quota windows (5h, weekly, model groups)
    pub buckets: Vec<QuotaBucket>,
    /// Live provider-reported credit balances + any user-configured cards/credits
    pub credits: Vec<CreditBalance>,
    /// Local token & estimated API value accounting
    pub usage: UsageSummary,
    /// Actual out-of-pocket spend vs. API-rate token spend economics
    #[serde(default)]
    pub token_spend: AccountTokenSpend,
    /// Timestamp of the freshest live quota sample (if from hook/session cache)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quota_updated_at: Option<String>,
    /// Human-readable status note or setup hint
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
    /// Non-fatal warnings encountered while collecting
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
    /// What the provider or the model server itself reports, beside what the logs account for.
    /// Present only for an `api` or `local` account with a connector or a metrics URL.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reported: Option<Reported>,
}

/// What a provider's usage endpoint or a model server's metrics report about an account, set
/// beside what drawdown's logs account for over the same period (docs/connectors.md). Every field
/// but `source` and `fetched_at` is absent when unknown; when `error` is present, so are only those.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Reported {
    /// "openrouter", "fireworks", "venice" or "metrics"
    pub source: String,
    /// When the provider or the server was last asked (RFC 3339, UTC, whole seconds)
    pub fetched_at: String,
    /// Why nothing could be read, in one sentence
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Credit left with the provider, if it says
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub balance_usd: Option<f64>,
    /// What the provider says was spent in the period below
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spend_usd: Option<f64>,
    /// "month" (this calendar month, UTC), "lifetime" or "since"
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spend_period: Option<String>,
    /// First day the spend figure covers (YYYY-MM-DD, UTC)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spend_since: Option<String>,
    /// What drawdown's logs account for over the same period
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub logs_usd: Option<f64>,
    /// spend_usd - logs_usd, never negative; absent if either is
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unattributed_usd: Option<f64>,
    /// Metrics: tokens the server counted since `served_since`
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub served_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub served_since: Option<String>,
    /// What the logs account for over the same span, counted the way the server counts
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub logs_tokens: Option<u64>,
    /// served_tokens - logs_tokens, never negative; absent if either is
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unattributed_tokens: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RenewalItem {
    pub account_id: String,
    pub label: String,
    pub provider: Provider,
    pub renewal_day: u8,
    pub days_until: i64,
    pub amount_usd: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payment_method: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpendProjection {
    /// Fixed recurring subscription spend per month (USD)
    pub fixed_monthly_subscriptions_usd: f64,
    /// Projected variable PAYG & subscription overage spend for the current calendar month (USD)
    pub projected_variable_overage_usd: f64,
    /// Total projected spend this month = fixed + projected variable/overage
    pub projected_monthly_spend_usd: f64,
    /// Annualized projected spend = projected_monthly_spend_usd * 12
    pub projected_annual_spend_usd: f64,
    /// Current 7-day rolling API-equivalent usage burn rate ($/day)
    pub daily_api_equiv_pace_usd: f64,
    /// Projected 30-day API-equivalent value at current 7-day pace
    pub projected_30d_api_equiv_usd: f64,
    /// Projected ROI = projected_30d_api_equiv_usd / projected_monthly_spend_usd
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub projected_roi_multiplier: Option<f64>,
    /// Progress through current calendar month (day / days_in_month)
    pub day_of_month: u32,
    pub days_in_month: u32,
    /// Upcoming subscription renewals sorted soonest-first
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub upcoming_renewals: Vec<RenewalItem>,
    /// Usage charges of `api` accounts (billed per token) this calendar month so far. Already part
    /// of `projected_variable_overage_usd` and the projected spend.
    #[serde(default)]
    pub usage_charges_mtd_usd: f64,
    /// The same, projected to the end of the month at this month's pace
    #[serde(default)]
    pub usage_charges_projected_usd: f64,
    /// How this month's usage charges were priced; absent when there are none
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage_charges_basis: Option<CostBasis>,
    /// This month's usage charges by the providers' own figures: the sum of `reported.spend_usd`
    /// over the `api` accounts with a provider connector, present only when every one of them
    /// reported a figure for this calendar month
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage_charges_reported_usd: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProviderRollup {
    pub provider: Provider,
    pub display_name: String,
    pub account_count: usize,
    pub live_count: usize,
    pub monthly_cost_usd: f64,
    pub projected_monthly_spend_usd: f64,
    pub usd_credits_remaining: f64,
    pub non_usd_credits_remaining: f64,
    pub tokens_today: u64,
    pub tokens_7d: u64,
    pub tokens_mtd: u64,
    pub tokens_30d: u64,
    pub api_equiv_30d_usd: f64,
    pub api_equiv_mtd_usd: f64,
    #[serde(default)]
    pub actual_spend_30d_usd: f64,
    #[serde(default)]
    pub actual_spend_mtd_usd: f64,
    #[serde(default)]
    pub savings_30d_usd: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effective_discount_pct: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actual_per_mtok_30d_usd: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_per_mtok_30d_usd: Option<f64>,
    /// Average remaining % across 5-hour buckets for accounts of this provider
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avg_5h_remaining_pct: Option<f64>,
    /// Average remaining % across weekly buckets for accounts of this provider
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avg_weekly_remaining_pct: Option<f64>,
    /// Which account of this provider currently has the most remaining headroom
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub best_headroom_account_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub best_headroom_label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub best_headroom_remaining_pct: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TotalsSummary {
    pub total_monthly_cost_usd: f64,
    pub total_annualized_cost_usd: f64,
    pub total_usd_credits_remaining: f64,
    pub total_non_usd_credits_remaining: f64,
    pub tokens_today: u64,
    pub tokens_7d: u64,
    pub tokens_mtd: u64,
    pub tokens_30d: u64,
    pub estimated_api_value_today_usd: f64,
    pub estimated_api_value_7d_usd: f64,
    pub estimated_api_value_mtd_usd: f64,
    pub estimated_api_value_30d_usd: f64,
    /// 30d estimated API value / monthly subscription cost (None if cost == 0)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value_multiplier_30d: Option<f64>,
    pub active_accounts: usize,
    pub live_accounts: usize,
    pub projection: SpendProjection,
    pub token_spend: GlobalTokenSpend,
    pub by_provider: Vec<ProviderRollup>,
    /// Spend grouped by payment_method label
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub spend_by_card: BTreeMap<String, f64>,
    /// Spend grouped by provider display name
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub spend_by_provider: BTreeMap<String, f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DrawdownReport {
    pub generated_at: String,
    pub config_path: String,
    pub totals: TotalsSummary,
    pub accounts: Vec<AccountSnapshot>,
    /// Present when Claude Code's default profile (`~/.claude`) is shared by several logins.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claude_shared_profile: Option<ClaudeSharedProfile>,
    /// Closed limit windows and how much of each expired unused (`drawdown waste`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waste: Option<crate::windows::WasteSummary>,
    /// Which account to use next (`drawdown next`). A suggestion only: drawdown never switches.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub routing: Option<crate::route::Routing>,
    /// Recent alerts, newest first (`drawdown alerts`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub alerts: Vec<crate::alerts::AlertRecord>,
    /// Usage by project and by session, and the ledger's history. Serialized as the top-level
    /// keys `projects`, `sessions` and `ledger`; all three are absent when the ledger is off.
    #[serde(flatten)]
    pub breakdown: UsageBreakdown,
    /// Personal records over the whole ledger (`drawdown records`, rules in docs/records.md).
    /// Absent when the ledger is off or cannot be read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub records: Option<crate::records::Records>,
    /// The raw log sources read for `api` and `local` accounts, and what each held.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sources: Vec<crate::sources::SourceStatus>,
}

/// Usage the totals do not break down, read from the usage ledger (`src/ledger.rs`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UsageBreakdown {
    /// Every project folder with usage in the last 30 days, most expensive at API rates first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub projects: Vec<ProjectUsage>,
    /// The most expensive sessions of the last 7 days at API rates, at most 50.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sessions: Vec<SessionUsage>,
    /// Totals over everything the ledger holds, which reaches back past what the logs keep.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ledger: Option<LedgerTotals>,
}

/// One part of a total: a provider (`id` "claude") or an account (`id` "claude-2").
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UsageSlice {
    pub id: String,
    pub label: String,
    pub total_tokens: u64,
    pub turns: u64,
    pub api_rate_usd: f64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ProjectUsage {
    /// The folder's last path component, with parent folders added when two projects share it
    pub name: String,
    /// The git repository root the sessions ran in, or the working directory itself when it is
    /// not inside a repository drawdown can find. Empty when the logs recorded no directory.
    pub path: String,
    pub total_tokens: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub turns: u64,
    pub api_rate_usd: f64,
    /// This project's part of the API-rate dollars of all projects in the window
    pub share_pct: f64,
    /// Time of the last turn in the window (RFC 3339, UTC)
    pub last_active: String,
    pub by_provider: Vec<UsageSlice>,
    pub by_account: Vec<UsageSlice>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionUsage {
    /// The session id the CLI logged (Antigravity: the conversation id)
    pub id: String,
    pub provider: Provider,
    /// The account that ran most of the session's API-rate dollars
    pub account_id: String,
    pub account_label: String,
    /// Display name and folder of the session's project, as in `projects`
    pub project: String,
    pub project_path: String,
    /// First and last turn inside the window (RFC 3339, UTC)
    pub first_at: String,
    pub last_at: String,
    pub turns: u64,
    pub total_tokens: u64,
    pub api_rate_usd: f64,
    /// The model that ran most of the session's API-rate dollars
    pub model: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LedgerTotals {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_turn_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_turn_at: Option<String>,
    pub total_tokens: u64,
    pub turns: u64,
    pub api_rate_usd: f64,
    /// Calendar months on the local calendar (`crate::calendar`), oldest first
    pub by_month: Vec<MonthUsage>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MonthUsage {
    /// "YYYY-MM", a local month
    pub month: String,
    pub total_tokens: u64,
    pub turns: u64,
    /// Subscription turns at API rates, plus what `api` turns cost (see `usage_charges`).
    /// `local` turns add nothing.
    pub api_rate_usd: f64,
    pub by_provider: Vec<UsageSlice>,
    /// The `api` part of `api_rate_usd` and how it was priced; absent when the month has none
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage_charges: Option<CostBasis>,
}

/// Claude Code's default profile, when no tracked account owns it outright. People who log in and
/// out of several subscriptions there produce one pile of session logs; drawdown splits that pile by
/// which login was active when each turn ran.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ClaudeSharedProfile {
    /// Where the shared session logs live
    pub path: String,
    /// Tracked account currently signed in there, if it is one drawdown knows
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_account_id: Option<String>,
    /// Email of the login currently signed in there
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_identity: Option<String>,
    /// When drawdown first recorded which login was active; usage before this cannot be assigned
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tracking_since: Option<String>,
    /// ID of the stand-in account that carries usage drawdown could not assign to a login
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unassigned_account_id: Option<String>,
}

/// Compact record appended to history.jsonl for trend charts
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HistoryPoint {
    pub ts: String,
    pub total_monthly_cost_usd: f64,
    #[serde(default)]
    pub projected_monthly_spend_usd: f64,
    pub tokens_today: u64,
    pub estimated_api_value_30d_usd: f64,
    /// Map of "<account_id>:<bucket_id>" -> remaining_percent
    pub bucket_remaining: BTreeMap<String, f64>,
    /// Map of "<account_id>:<bucket_id>" -> when that limit resets (RFC 3339), for the limits whose
    /// provider said, so past windows are exact rather than inferred. Absent before December 2026.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub bucket_resets: BTreeMap<String, String>,
    /// Monthly price of the Claude, Codex, Antigravity and Grok subscriptions at this reading (the
    /// `return_month` record needs it): a number when every one of them has a known price, `null`
    /// when one has none. Absent from readings taken before drawdown recorded it, which is how the
    /// two are told apart: `Some(None)` is null, `None` is absent.
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "present")]
    pub subscription_usd: Option<Option<f64>>,
}

/// A field that may be absent, null or a value: absent stays `None` (through `default`), and
/// anything present, null included, becomes `Some`.
fn present<'de, D, T>(d: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(d).map(Some)
}
