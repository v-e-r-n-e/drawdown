# tally

A single-binary, local-first Rust tool that tracks your AI subscriptions, live OAuth rate-limit quotas, credit balances, token usage, and monthly spend across **AGY / Antigravity**, **OpenAI Codex**, and **Claude** — including multiple personal & work accounts.

## Why `tally`?

- **OAuth-first & ToS-clean**: Never asks for passwords, never extracts or reuses consumer OAuth tokens in third-party requests, and never scrapes cookies. Instead, it connects exclusively through each provider's official CLI:
  - **AGY / Antigravity**: Runs `agy usage --json` using your existing Google OAuth session to read 5-hour and weekly quotas across Gemini and 3rd-party model buckets. Token usage is read from the CLI's own conversation records in `~/.gemini/antigravity-cli/conversations/` (SQLite): only the per-response token counts, time and model name, never message text or the sign-in token. The format is unpublished, so an `agy` update may stop this until tally is adjusted.
  - **OpenAI Codex**: Queries `codex app-server` JSON-RPC (`account/rateLimits/read` & `account/read`) using your existing `codex login` OAuth session, and parses local `~/.codex/sessions/*.jsonl` for exact token accounting & API-equivalent value.
  - **Claude**: Wires into Claude Code's official `statusLine` JSON hook (`tally setup claude --apply`) to capture live 5-hour and 7-day rate limits with zero 429 throttling; for profiles that are idle it asks that profile's own Claude Code for its `/usage` report (`claude -p "/usage"`: a local command, no model turn, nothing billed, at most once every 10 minutes per account); and parses `~/.claude/projects/*.jsonl` (deduplicated by message ID) for exact token & API-equivalent value.
- **Multi-account & card tracking**: Track multiple personal/work subscriptions per provider (`CODEX_HOME`, `CLAUDE_CONFIG_DIR`, custom `HOME`), monthly subscription prices, renewal days, payment cards, and manual credit/gift-card balances.
- **CLI + Local Web Dashboard + JSON/CSV**: One portable binary with ANSI terminal output, `--json` for menu bars/scripts, `watch` mode, and an embedded offline web dashboard (`tally serve`).

## Install / Build

Every merge to `main` rebuilds the release tagged `latest`, with one archive per platform:

| Platform | Archive |
| --- | --- |
| macOS, Apple silicon | `tally-aarch64-apple-darwin.tar.gz` |
| macOS, Intel | `tally-x86_64-apple-darwin.tar.gz` |
| Linux, x86-64 (static) | `tally-x86_64-unknown-linux-musl.tar.gz` |

```bash
# Download the build for an Apple-silicon Mac and put it on your PATH
gh release download latest --repo v-e-r-n-e/tally --pattern 'tally-aarch64-apple-darwin.tar.gz'
tar xzf tally-aarch64-apple-darwin.tar.gz
mv tally ~/.local/bin/
```

`SHA256SUMS` in the same release lists a checksum for each archive, and the release notes name the commit it was built from.

Or build from source with a stable Rust toolchain:

```bash
git clone https://github.com/v-e-r-n-e/tally && cd tally
cargo build --release          # the binary is target/release/tally
cargo install --path .         # optional: install into ~/.cargo/bin
```

tally is developed and used on macOS. The Linux build is compiled and unit-tested on every merge but has not been used day to day; there is no Windows build.

## Quick Start (Including 3+ Claude Accounts)

```bash
# 1. Initialize config — pass --claude-accounts 3 to create 3 isolated Claude profiles automatically!
tally init --claude-accounts 3

# 2. Wire Claude Code's official statusLine hook across ALL Claude profiles at once
tally setup claude --apply

# 3. Sign into each profile via official browser OAuth (isolated in macOS Keychain via CLAUDE_CONFIG_DIR)
tally auth login claude-default
tally auth login claude-2
tally auth login claude-3
tally auth login codex-default
tally auth login agy-default

# 4. Launch any specific Claude/Codex profile anytime
tally run claude-2

# 5. View your unified terminal summary (with combined provider pools, best headroom & projected spend)
tally

# 6. Launch the live local web dashboard (http://127.0.0.1:7742)
tally serve --open
```

> **How multi-account OAuth storage works:** `tally` never stores raw OAuth tokens or passwords. On macOS, Claude Code natively isolates each `CLAUDE_CONFIG_DIR` (`~/.claude`, `~/.claude-2`, `~/.claude-3`) into its own macOS Keychain slot, and Codex isolates each `CODEX_HOME` (`~/.codex`, `~/.codex-2`). `tally` leaves your primary Claude profile unset (`~/.claude`) so it never collides with your existing Keychain login.

## Adding Subscriptions, Costs, Cards & Multiple Accounts

You can add or edit subscriptions directly in the web dashboard (`tally serve`) or from the CLI:

```bash
# Initialize ~/.config/tally/config.json with defaults
tally init

# Update or add accounts with monthly cost, card, renewal day, and profile dir
tally accounts add \
  --provider claude \
  --id claude-default \
  --label "Claude Max (Personal)" \
  --plan "Claude Max 20x" \
  --monthly-cost 200 \
  --renewal-day 1 \
  --card "Amex Gold ••1004"

# Add a second work Codex profile authenticated via CODEX_HOME=~/.codex-work codex login
tally accounts add \
  --provider codex \
  --label "Codex (Work)" \
  --plan "ChatGPT Team" \
  --monthly-cost 30 \
  --card "Company Card" \
  --profile-dir ~/.codex-work

# Track a prepaid credit balance or card on any account
tally accounts set-credits claude-default 85.00 --total 100.00 --unit USD --label "Console Credits"
```

## CLI Reference

| Command | Description |
| --- | --- |
| `tally` / `tally status` | Print terminal table with quotas, credits, actual vs API-rate token spend, and projected spend |
| `tally tui` | The dashboard in the terminal: the same five views as the web one (`1-5` or `Tab`), `↑/↓` to scroll, `f` to show one provider, `r` to read again, `?` for keys |
| `tally --json` | Machine-readable JSON report (great for SwiftBar / Waybar / scripts) |
| `tally watch --interval 60` | Live auto-refreshing terminal dashboard |
| `tally serve --port 7742 --open` | Launch embedded local web dashboard & background poller |
| `tally auth login <account_id>` | Run official OAuth login inside that account's isolated profile |
| `tally run <account_id> [args...]` | Launch that account's CLI with its isolated `CLAUDE_CONFIG_DIR` / `CODEX_HOME` |
| `tally setup [all\|agy\|codex\|claude]` | Check OAuth status and optionally wire Claude `statusLine` (`--apply`) |
| `tally accounts list\|add\|remove\|set-credits` | Manage subscriptions, cards, credits, and multi-account profiles |

## The dashboard is local, and stays that way

`tally serve` listens on `127.0.0.1` only. The dashboard can add and remove accounts and start sign-ins, so the server answers only its own page:

- a request whose `Host` is not this machine is refused, which stops another site that has been re-pointed at `127.0.0.1`;
- a request carrying an `Origin` other than the dashboard's own is refused;
- anything that changes state must carry the dashboard's origin, so a script or another web page cannot post to the port.

If you pass `--host` to listen on another address, the first rule is dropped and anyone who can reach that address can read your usage. tally has no sign-in of its own, so only do that on a network you trust.

## Dollar figures are estimates

"At API rates" figures multiply your token counts by a price table built into tally (`src/pricing.rs`), last checked against the providers' published prices on 9 December 2026; the dashboard shows that date. A model released after it is priced by the nearest rule for its family until the table is updated, and the higher rate some providers charge for very long prompts is not applied. Token counts come straight from each CLI's own logs.

## Data Locations

- **Config**: `~/.config/tally/config.json` (override with `--config` or `TALLY_CONFIG_DIR`)
- **History**: `~/.local/share/tally/history.jsonl` (append-only snapshots for dashboard charts)
- **Claude live hook cache**: `~/.local/share/tally/claude_live/<account_id>.json`

## Roadmap

See [ROADMAP.md](ROADMAP.md) for what is planned (incremental scan cache, `tally next` smart account router, per-repo spend & cache efficiency, right-sizing advisor, menu bar / `tally line`, leak guard alerts, API connectors, activity heatmap, and Homebrew + `tally share`). The pace forecast it lists third is already in both dashboards.

## One Claude profile, several logins

If you log in and out of several Claude subscriptions in the default profile (`~/.claude`), every
session lands in the same `projects/` folder and the logs do not record which subscription a turn
used. When no tracked account points at the default profile, tally handles this as a shared
profile:

- Each time it collects, tally notes which login is signed in to `~/.claude` (the email in
  `~/.claude.json`, never the credential) and appends any change to
  `~/.local/share/tally/claude_default_logins.jsonl`.
- Every turn in `~/.claude/projects` is counted under the tracked account whose login was active
  when it ran, matched by email.
- Turns from before the first note, or run under a login tally does not track, are reported as
  `Unassigned Claude usage` (`claude-unassigned`): included in every total, tied to no account.
- A change of login is noticed at the next collection, so `tally serve` should be running for the
  split to be accurate to within its polling interval.

The report carries this as `claude_shared_profile` (`active_account_id`, `tracking_since`,
`unassigned_account_id`).

## License

MIT

The dashboard's typeface, Sofia Sans, is embedded from `src/fonts/` under the SIL Open Font License 1.1 (`src/fonts/OFL.txt`).
