# Accounts, plans and cards

drawdown tracks several personal and work subscriptions per provider (`CODEX_HOME`, `CLAUDE_CONFIG_DIR`, custom `HOME`), with each one's monthly price, renewal day, payment card, and manual credit or gift-card balances.

## Adding subscriptions, costs, cards and more accounts

You can add or edit subscriptions directly in the web dashboard (`drawdown serve`, the Accounts view) or from the CLI:

```bash
# Initialize ~/.config/drawdown/config.json with defaults
drawdown init

# Update or add accounts with monthly cost, card, renewal day, and profile dir
drawdown accounts add \
  --provider claude \
  --id claude-default \
  --label "Claude Max (Personal)" \
  --plan "Claude Max 20x" \
  --monthly-cost 200 \
  --renewal-day 1 \
  --card "Amex Gold ••1004"

# Add a second work Codex profile authenticated via CODEX_HOME=~/.codex-work codex login
drawdown accounts add \
  --provider codex \
  --label "Codex (Work)" \
  --plan "ChatGPT Team" \
  --monthly-cost 30 \
  --card "Company Card" \
  --profile-dir ~/.codex-work

# Track a prepaid credit balance or card on any account
drawdown accounts set-credits claude-default 85.00 --total 100.00 --unit USD --label "Console Credits"
```

`drawdown accounts list` shows what is configured and `drawdown accounts remove <id>` takes an account out. `drawdown connect claude` (or `codex`, `agy`) adds a new account and runs its browser sign-in in one step.

For accounts that are not subscriptions, an `api` account for a service that charges per token and a `local` account for a model you run yourself, see [sources.md](sources.md).

## How multi-account sign-in works

`drawdown` never stores raw OAuth tokens or passwords. On macOS, Claude Code natively isolates each `CLAUDE_CONFIG_DIR` (`~/.claude`, `~/.claude-2`, `~/.claude-3`) into its own macOS Keychain slot, and Codex isolates each `CODEX_HOME` (`~/.codex`, `~/.codex-2`). `drawdown` leaves your primary Claude profile unset (`~/.claude`) so it never collides with your existing Keychain login.

`drawdown auth login <account_id>` runs the provider's official browser login inside that account's profile, and `drawdown run <account_id> [args...]` starts that account's CLI with its own `CLAUDE_CONFIG_DIR` or `CODEX_HOME`.

## One Claude profile, several logins

If you log in and out of several Claude subscriptions in the default profile (`~/.claude`), every
session lands in the same `projects/` folder and the logs do not record which subscription a turn
used. When no tracked account points at the default profile, drawdown handles this as a shared
profile:

- Each time it collects, drawdown notes which login is signed in to `~/.claude` (the email in
  `~/.claude.json`, never the credential) and appends any change to
  `~/.local/share/drawdown/claude_default_logins.jsonl`.
- Every turn in `~/.claude/projects` is counted under the tracked account whose login was active
  when it ran, matched by email.
- Turns from before the first note, or run under a login drawdown does not track, are reported as
  `Unassigned Claude usage` (`claude-unassigned`): included in every total, tied to no account.
- A change of login is noticed at the next collection, so `drawdown serve` should be running for the
  split to be accurate to within its polling interval.

The report carries this as `claude_shared_profile` (`active_account_id`, `tracking_since`,
`unassigned_account_id`).
