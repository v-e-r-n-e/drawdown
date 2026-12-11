# drawdown

A single-binary, local-first Rust tool that tracks your AI subscriptions, live OAuth rate-limit quotas, credit balances, token usage, and monthly spend across **AGY / Antigravity**, **OpenAI Codex**, and **Claude** — including multiple personal & work accounts.

## Why `drawdown`?

- **OAuth-first & ToS-clean**: Never asks for passwords, never extracts or reuses consumer OAuth tokens in third-party requests, and never scrapes cookies. Instead, it connects exclusively through each provider's official CLI:
  - **AGY / Antigravity**: Runs `agy usage --json` using your existing Google OAuth session to read 5-hour and weekly quotas across Gemini and 3rd-party model buckets. Token usage is read from the CLI's own conversation records in `~/.gemini/antigravity-cli/conversations/` (SQLite): only the per-response token counts, time and model name, never message text or the sign-in token. The format is unpublished, so an `agy` update may stop this until drawdown is adjusted.
  - **OpenAI Codex**: Queries `codex app-server` JSON-RPC (`account/rateLimits/read` & `account/read`) using your existing `codex login` OAuth session, and parses local `~/.codex/sessions/*.jsonl` for exact token accounting & API-equivalent value.
  - **Claude**: Wires into Claude Code's official `statusLine` JSON hook (`drawdown setup claude --apply`) to capture live 5-hour and 7-day rate limits with zero 429 throttling; for profiles that are idle it asks that profile's own Claude Code for its `/usage` report (`claude -p "/usage"`: a local command, no model turn, nothing billed, at most once every 10 minutes per account); and parses `~/.claude/projects/*.jsonl` (deduplicated by message ID) for exact token & API-equivalent value.
- **API and local models, from their logs**: Point drawdown at the logs of any harness or proxy that records token counts (OpenRouter, Fireworks, Venice, a model server at home) and it reads them by their shape, counts each billed turn once, and puts API usage charges into the month's spend. See [API and local models](#api-and-local-models).
- **Multi-account & card tracking**: Track multiple personal/work subscriptions per provider (`CODEX_HOME`, `CLAUDE_CONFIG_DIR`, custom `HOME`), monthly subscription prices, renewal days, payment cards, and manual credit/gift-card balances.
- **CLI + Local Web Dashboard + JSON/CSV**: One portable binary with ANSI terminal output, `--json` for menu bars/scripts, `watch` mode, and an embedded offline web dashboard (`drawdown serve`).

## Install / Build

Every merge to `main` rebuilds the release tagged `latest`, with one archive per platform:

| Platform | Archive |
| --- | --- |
| macOS, Apple silicon | `drawdown-aarch64-apple-darwin.tar.gz` |
| macOS, Intel | `drawdown-x86_64-apple-darwin.tar.gz` |
| Linux, x86-64 (static) | `drawdown-x86_64-unknown-linux-musl.tar.gz` |

```bash
# Download the build for an Apple-silicon Mac and put it on your PATH
gh release download latest --repo v-e-r-n-e/drawdown --pattern 'drawdown-aarch64-apple-darwin.tar.gz'
tar xzf drawdown-aarch64-apple-darwin.tar.gz
mv drawdown ~/.local/bin/
```

`SHA256SUMS` in the same release lists a checksum for each archive, and the release notes name the commit it was built from.

Or build from source with a stable Rust toolchain:

```bash
git clone https://github.com/v-e-r-n-e/drawdown && cd drawdown
cargo build --release          # the binary is target/release/drawdown
cargo install --path .         # optional: install into ~/.cargo/bin
```

drawdown is developed and used on macOS. The Linux build is compiled and unit-tested on every merge but has not been used day to day; there is no Windows build.

## Quick Start (Including 3+ Claude Accounts)

```bash
# 1. Initialize config — pass --claude-accounts 3 to create 3 isolated Claude profiles automatically!
drawdown init --claude-accounts 3

# 2. Wire Claude Code's official statusLine hook across ALL Claude profiles at once
drawdown setup claude --apply

# 3. Sign into each profile via official browser OAuth (isolated in macOS Keychain via CLAUDE_CONFIG_DIR)
drawdown auth login claude-default
drawdown auth login claude-2
drawdown auth login claude-3
drawdown auth login codex-default
drawdown auth login agy-default

# 4. Launch any specific Claude/Codex profile anytime
drawdown run claude-2

# 5. View your unified terminal summary (with combined provider pools, best headroom & projected spend)
drawdown

# 6. Launch the live local web dashboard (http://127.0.0.1:7742)
drawdown serve --open
```

> **How multi-account OAuth storage works:** `drawdown` never stores raw OAuth tokens or passwords. On macOS, Claude Code natively isolates each `CLAUDE_CONFIG_DIR` (`~/.claude`, `~/.claude-2`, `~/.claude-3`) into its own macOS Keychain slot, and Codex isolates each `CODEX_HOME` (`~/.codex`, `~/.codex-2`). `drawdown` leaves your primary Claude profile unset (`~/.claude`) so it never collides with your existing Keychain login.

## Adding Subscriptions, Costs, Cards & Multiple Accounts

You can add or edit subscriptions directly in the web dashboard (`drawdown serve`) or from the CLI:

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

## CLI Reference

| Command | Description |
| --- | --- |
| `drawdown` / `drawdown status` | Print terminal table with quotas, credits, actual vs API-rate token spend, and projected spend |
| `drawdown tui` | The dashboard in the terminal: the same five views as the web one (`1-5` or `Tab`), `↑/↓` to scroll, `f` to show one provider, `r` to read again, `?` for keys |
| `drawdown --json` | Machine-readable JSON report (great for SwiftBar / Waybar / scripts) |
| `drawdown watch --interval 60` | Live auto-refreshing terminal dashboard |
| `drawdown serve --port 7742 --open` | Launch embedded local web dashboard & background poller |
| `drawdown line [--format plain\|ansi\|tmux\|json] [--compact]` | One short line for tmux or a shell prompt, from the last saved reading, in a few milliseconds (see [At a glance](#at-a-glance-a-status-line-and-the-menu-bar)) |
| `drawdown menubar [--dump\|--install\|--uninstall]` | macOS menu bar item: a popover with the compact dashboard on click, every limit in its menu on right click, and the dashboard in its own window; it reads on the same interval as `serve` |
| `drawdown auth login <account_id>` | Run official OAuth login inside that account's isolated profile |
| `drawdown run <account_id> [args...]` | Launch that account's CLI with its isolated `CLAUDE_CONFIG_DIR` / `CODEX_HOME` |
| `drawdown setup [all\|agy\|codex\|claude]` | Check OAuth status and optionally wire Claude `statusLine` (`--apply`) |
| `drawdown accounts list\|add\|remove\|set-credits` | Manage subscriptions, cards, credits, and multi-account profiles |
| `drawdown next [--provider claude\|codex\|agy]` | Suggest which account to use next, ranked by where each will stand at its reset, with the command to start it. A suggestion only: drawdown never switches accounts for you (`--json`) |
| `drawdown waste [--days 30]` | How much of each limit expired unused at its reset, how long limits sat at zero, and an estimated dollar value of unused weekly capacity (`--json`) |
| `drawdown alerts [--limit 20]` / `drawdown alerts test` | Recent alerts (`--json`), or send one sample desktop notification to check they reach you |
| `drawdown projects [--days 30] [--json]` | Usage by project folder: tokens, turns, estimated cost at API rates, share, last active, and the split by tool and account |
| `drawdown sessions [--days 7] [--project NAME] [--limit 50] [--json]` | The most expensive sessions: tool, account, project, first and last turn, turns, tokens, estimated cost at API rates, main model |
| `drawdown records [--json]` | Your personal records over the whole ledger, with today's figure and where it ranks (see [Personal records](#personal-records)) |
| `drawdown ingest scan <path>... [--json]` | Read token usage logs without recording anything: which fields were read and why, where the turns went, what was not counted, and the config to add (see [docs/sources.md](docs/sources.md)) |
| `drawdown ingest usage [--source NAME] [--json]` | Append token usage lines in the drop-in format from standard input to the inbox, which every reading reads; nothing is written if any line is unusable |

## The dashboard is local, and stays that way

`drawdown serve` listens on `127.0.0.1` only. The dashboard can add and remove accounts and start sign-ins, so the server answers only its own page:

- a request whose `Host` is not this machine is refused, which stops another site that has been re-pointed at `127.0.0.1`;
- a request carrying an `Origin` other than the dashboard's own is refused;
- anything that changes state must carry the dashboard's origin, so a script or another web page cannot post to the port.

If you pass `--host` to listen on another address, the first rule is dropped and anyone who can reach that address can read your usage. drawdown has no sign-in of its own, so only do that on a network you trust.

## What leaves your machine

drawdown reads your usage through each provider's own CLI, which talks to its provider as it always does, and from the logs those CLIs keep on disk. Apart from that, drawdown's own code opens a connection beyond this machine for two things only, both off until you set them up on an account, and each sent with your system `curl` (its only arguments are `-q -K -`; the address and any key go to it on its standard input, so they never appear in a process list):

1. **A metrics URL** (`metrics_url` on an `api` or `local` account), read at every reading: one GET to the address you gave, with no credentials and no body. The headers are curl's own plus `User-Agent: drawdown/<version>` and `Accept: text/plain`. What comes back is read for its token counters.
2. **A provider's usage endpoint, with a key you name** (`api_key_env` on an `api` account whose `service` is `openrouter`, `fireworks` or `venice`), at most once every 10 minutes per account: GET requests over https to that provider's own documented usage endpoints, carrying the key from the environment variable you named in an `Authorization: Bearer` header, plus `User-Agent: drawdown/<version>` and `Accept: application/json`. The query holds only dates (Fireworks: the first of the month and tomorrow; Venice: the time the usage history was last read up to, a page size, or the continuation cursor Venice gave) and, for Fireworks, the account id you gave. OpenRouter is asked `/api/v1/key` (and `/api/v1/credits` for a management key), Fireworks `/v1/accounts/<id>/billing/summary`, Venice `/api/v1/api_keys/rate_limits` and `/api/v1/billing/usage-history`. Nothing about your usage, projects or other accounts is sent. The key is never written anywhere. Details: [docs/connectors.md](docs/connectors.md).

With neither configured, drawdown's own code makes no network request at all; only the provider CLIs it runs talk to their providers, as they always do. Everything else, your personal records included, is worked out and kept on this machine. There is no telemetry and no update check.

## Personal records

`drawdown records` lists your personal bests over everything in the usage ledger, in local days:

```
Personal records  local days, from the ledger's first turn on 3 Mar 2026

  Most output in a day                                  4,812,300 tokens   Tue 17 Nov 2026            Claude, Codex · 3,904 turns
  Most output in seven days                            21,450,118 tokens   12–18 Nov 2026             Claude, Codex · 15,220 turns
  Most output in a month                               58,003,442 tokens   November 2026              Antigravity, Claude, Codex · 41,876 turns
  Biggest day at API rates                                       $412.37   Tue 17 Nov 2026            Claude, Codex · 3,904 turns
  Biggest single session                                3,120,954 tokens   15–16 Nov 2026             Claude · 2,511 turns
  Most turns in a session                                    2,980 turns   2–3 Dec 2026               Codex
  Longest streak                                                 26 days   9 Nov – 4 Dec 2026         Antigravity, Claude, Codex · 52,317 turns
  Best return on a plan                                         none yet
    It needs a finished calendar month in which drawdown knew every subscription's price throughout: ...

Today so far  1,204,551 tokens output, your 9th biggest day; $96.10 at API rates, your 12th biggest day; a streak of 1 day
```

Output tokens include reasoning. A session is one session id, however many days it spans and under however many accounts it appears. Ties go to the record set first. A record the data cannot support yet, such as the best return on a plan (it needs a finished month with every plan's price known) or the most of a weekly limit used (four weekly windows in a row), is listed as "none yet" with what it needs, never as zero. Models run on your own hardware get a record of their own and never count toward the others. Every rule is in [docs/records.md](docs/records.md); the same figures are in each reading's `records` field. The turns older than two days are summed once and kept in a small cache, so records add about 10 to 15 ms to a reading.

## API and local models

drawdown can count usage it has no built-in reader for: a coding harness's session logs, a proxy's request log, anything that writes token counts to a file. Add the files as `sources`, and add an `api` account for each service that charges per token and a `local` account for each model you run yourself:

```json
{
  "sources": [{ "path": "~/.pi/agent/sessions" }],
  "accounts": [
    { "id": "rig", "provider": "local", "label": "Rig at home", "match": { "provider": "home-server" } },
    { "id": "openrouter", "provider": "api", "label": "OpenRouter", "service": "openrouter", "billing_cycle": "pay_as_you_go" }
  ]
}
```

`drawdown ingest scan <path>` shows what drawdown makes of a log before you add it, and suggests the accounts. Each turn is stored once in the usage ledger, however many files or sources hold it, and never when a built-in reader already counts it. An `api` turn's dollars come from the cost the log gives, then the account's own price, then drawdown's price table, and the report says how many came from each. Those dollars go into the month's actual and projected spend as usage charges. A `local` turn adds tokens and nothing else. Turns no account claims are shown as Unassigned usage. Programs can also report usage directly with `drawdown ingest usage`. [docs/sources.md](docs/sources.md) has the details: match rules, prices, the drop-in format, and how each kind of log is read.

### What the provider or the server says

Logs count only what was logged. To see what they miss, an account can also ask the other side, and the report sets its answer beside the logs over the same period, in the account's `reported` field (terminal: a `Reported:` line):

```json
{ "id": "openrouter", "provider": "api", "service": "openrouter", "api_key_env": "OPENROUTER_API_KEY", "low_balance_usd": 10 },
{ "id": "rig", "provider": "local", "match": { "provider": "home-server" }, "metrics_url": "http://my-server:8000/metrics" }
```

| Field | Meaning |
| --- | --- |
| `api_key_env` | The name of the environment variable holding the provider's API key (never the key). OpenRouter, Fireworks and Venice are asked for their spend this month, and for the credit left where they say: OpenRouter only for a management key, Venice always, Fireworks never. |
| `fireworks_account_id` | Your Fireworks account id, which Fireworks needs to give its billing summary. |
| `metrics_url` | A model server's Prometheus metrics (vLLM, Flare, llama.cpp with `--metrics`): the tokens it served, beside the tokens the logs account for. |
| `metrics_counters` | `{"prompt": [...], "generated": [...], "prompt_includes_cache_reads": false}` to name another server's token counters. |
| `low_balance_usd` | Raise a `low_balance` alert when the provider's reported balance falls below this. |

`unattributed_usd` and `unattributed_tokens` are what the provider or server counted that the logs do not. `totals.projection.usage_charges_reported_usd` is this month's usage charges by the providers' own figures, when every connected `api` account reported one. A failure never fails a reading: it becomes one sentence in `reported.error`. [docs/connectors.md](docs/connectors.md) has every endpoint and field, the documentation each comes from, and what each provider does not offer.

## Dollar figures are estimates

"At API rates" figures multiply your token counts by a price table built into drawdown (`src/pricing.rs`), last checked against the providers' published prices on 9 December 2026; the dashboard shows that date. A model released after it is priced by the nearest rule for its family until the table is updated, and the higher rate some providers charge for very long prompts is not applied. Token counts come straight from each CLI's own logs. For `api` accounts, a cost the log gives is used before the price table (see [API and local models](#api-and-local-models)).

## Alerts, unused quota, and which account next

Every reading that `drawdown serve`, `tui`, `watch` or `next` takes also does three things, all from data drawdown already has:

- **Alerts.** A desktop notification (macOS: `osascript`; Linux: `notify-send` if installed) when a limit is on course to run out well before it resets (`running_out`), falls below 25% and 10% (`low`), hits zero (`spent`), resets after being low (`refilled`), is a weekly window resetting within a day with much of it unused (`expiring_unused`), may be billing extra usage (`extra_usage`, below), a subscription renews within 3 days (`renewal`), or a provider reports a balance below an account's `low_balance_usd` (`low_balance`, once until the balance is back above it). Each fires once per limit per window. When drawdown first sees a limit it only mentions that it is spent or running out. Every alert is logged to `alerts.jsonl`; `drawdown alerts` lists them.
- **Extra usage.** drawdown cannot see your bill, but it can see the symptom: a limit at zero while the account's token count keeps rising in the same window, or a live credit or extra-usage balance going down. It says the account *may* be billing extra usage. It does not count tokens on other models while only a model-specific limit is spent, readings either side of a change of login in a shared Claude profile, or the one turn in flight when a limit ran out.
- **The window record.** When a limit resets, drawdown records how much of it was left (capacity that expired unused) and how long it sat at zero, in `windows.jsonl`. Windows that had already begun when drawdown first saw them are marked as such, a reset inferred from the readings either side of a refill says how far off it can be, and a figure the readings cannot support is left out. The dollar value of unused capacity is an estimate: the account's monthly price spread over its weeks, times the share of its main weekly limit left at each reset. Model-specific and 5-hour limits are never added to it, and an account without a price gets no dollar figure.

Alerts are on by default. To change them, add an `alerts` section to `config.json` (every field is optional):

```json
"alerts": {
  "enabled": true,
  "desktop": true,
  "quiet_hours": { "start": "22:00", "end": "08:00" },
  "low": true, "spent": true, "running_out": true, "refilled": true,
  "expiring_unused": true, "extra_usage": true, "renewal": true, "low_balance": true,
  "low_at": [25, 10],
  "running_out_early_pct": 10,
  "expiring_within_hours": 24,
  "expiring_min_left_pct": 40,
  "renewal_days": 3,
  "extra_usage_min_turns": 2
}
```

Alerts raised in quiet hours (local time) are logged but not shown. On macOS, notifications sent through `osascript` are listed under Script Editor in System Settings > Notifications; run `drawdown alerts test` to check they appear.

## At a glance: a status line and the menu bar

Every reading that `drawdown serve`, `menubar`, `watch` or `tui` takes is saved whole to `last_report.json`. `drawdown line` prints from that file and nothing else. It starts no CLI and reads no session log, so it returns in about 4 ms and is safe to run every few seconds. One of those four has to be running for the line to stay current.

```console
$ drawdown line
Claude 62% (3h10m) · Codex 12%! (2d3h) · Antigravity 100%
$ drawdown line --compact
Cl 62% · Cx 12%! · Ag 100%
```

Each provider shows its tightest limit: the percent left and the time until that limit resets. `!` marks a limit that is low or on course to run out before it resets. `spent` replaces the percent when a limit is used up. `--provider claude` shows one provider. When the saved reading is older than `--stale-after` minutes (15 by default), the line says how old it is (`drawdown: last read 42m ago`) instead of showing old numbers. `--format json` prints the same answer with every field. The exit code lets a script react without parsing:

| Exit | Meaning |
| --- | --- |
| 0 | Fine, or no limits reported |
| 10 | A limit is low or on course to run out |
| 11 | A limit is spent |
| 12 | The saved reading is stale |
| 1 | Nothing has been saved yet |

**tmux.** `--format tmux` colours a spent or nearly spent limit red and a low one yellow with `#[fg=…]` styles, which tmux draws in the status bar:

```tmux
set -g status-interval 30
set -g status-right '#(drawdown line --format tmux) %H:%M '
```

**zsh / bash prompt.** Plain text is the safest choice inside a prompt:

```zsh
# zsh
setopt prompt_subst
RPROMPT='$(drawdown line --compact 2>/dev/null)'
```

```bash
# bash
PS1='$(drawdown line --compact 2>/dev/null) \w \$ '
```

`--format ansi` adds terminal colours. In zsh, wrap its output in `%{ %}` so the prompt keeps its width.

### The menu bar (macOS)

```console
$ drawdown menubar               # runs until you choose Quit drawdown in its menu
$ drawdown menubar --dump        # print what it would show now, from the saved reading
$ drawdown menubar --install     # start it at login
$ drawdown menubar --uninstall   # stop starting it at login
```

The bar shows drawdown's mark, a water-level symbol (a small triangle on a level line), over a baseline. The level stands lower as your tightest limit runs down and lies on the baseline once it is spent, and it turns faint when the reading is more than 15 minutes old. Beside it is `OK` while every limit is fine, the tightest limit's percent left once one needs attention (`12% low`), or `Spent`.

Click the item for a popover with the dashboard's compact view: the verdict, the account to use next, every limit and today's use. It closes when you click the item again, click anywhere else or press Escape. Right-click (or Control-click) the item for its menu: the dashboard's headline, a row for each limit (account, limit, percent left, reset time) with `!` on the ones that are low or on course to run out, then **Read now**, **Open dashboard** and **Quit drawdown**.

**Open dashboard**, a limit row in the menu, or a link in the popover opens the full dashboard in a window of its own (choosing a limit opens its Limits view). While the window is open, drawdown has a Dock icon, a place in the app switcher and a menu bar with Edit and Window menus; closing the window puts it back to being a menu bar item only. The popover and the window draw the same page as `drawdown serve`, with the system's web view, served from inside the app: nothing listens on a port, and nothing but the app can reach it. `drawdown serve` is still there for the dashboard in a browser.

The item reads your accounts every `poll_interval_seconds`, as `serve` does. When another drawdown process is already saving readings, the item shows those and reads again only if they stop arriving. If a reading fails, it keeps the last good one and says when that was taken. Each reading runs in a short-lived helper process, which exits when it is done, so the item itself stays small; the popover and the window take every reading from the item, so the app never reads twice. The popover's page is loaded once at start and the system suspends it while the popover is closed; the window's page exists only while the window is open. Between readings the item wakes at most once a minute. Only one copy runs at a time; a second one exits straight away.

`--install` writes `~/Library/LaunchAgents/sh.drawdown.menubar.plist` and loads it. The agent runs this binary at its current path, with your `--config` and your `PATH` and `DRAWDOWN_*` variables, once at login. It is not restarted after you quit it. Its output goes to `menubar.log` in the data folder. If you move the binary, run `--install` again.

## Data Locations

drawdown was called `tally` until December 2026. If `~/.config/tally` or `~/.local/share/tally` exists and the `drawdown` folder beside it does not, drawdown keeps using the old folder, and the old `TALLY_CONFIG_DIR` / `TALLY_DATA_DIR` variables still work. To move over, rename the folders yourself. Claude profiles wired to the old binary keep reporting until you run `drawdown setup claude --apply`, which points them at the new one.

- **Config**: `~/.config/drawdown/config.json` (override with `--config` or `DRAWDOWN_CONFIG_DIR`)
- **History**: `~/.local/share/drawdown/history.jsonl` (append-only snapshots for dashboard charts; from December 2026 each also records the subscriptions' monthly price, for the best-return record)
- **Records cache**: `~/.local/share/drawdown/records_cache.json` (the ledger's turns older than two days, summed by day and session, with a check that is repeated at every reading) and `records_prices.json` (the subscription price over time, read from the history). Both are rebuilt if deleted.
- **Claude live hook cache**: `~/.local/share/drawdown/claude_live/<account_id>.json`
- **Window record**: `~/.local/share/drawdown/windows.jsonl` (one line per limit window that has reset; `windows_state.json` holds the windows still running)
- **Alerts**: `~/.local/share/drawdown/alerts.jsonl` (every alert raised) and `alerts_state.json` (what has already fired)
- **Connectors**: `~/.local/share/drawdown/connectors.json`, each provider's last answer (kept up to 10 minutes), the last token counts read from each metrics URL, and how far Venice's usage history has been read. Never a key or a response body. Rebuilt if deleted. `DRAWDOWN_CONNECTOR_STAND_IN=http://127.0.0.1:<port>` sends provider requests to a stand-in on this machine instead, for trying a connector without asking the provider (see [docs/connectors.md](docs/connectors.md)).
- **Usage inbox**: `~/.local/share/drawdown/inbox/`, token usage lines in the drop-in format, read at every reading (`drawdown ingest usage` appends to it)
- **Last reading**: `~/.local/share/drawdown/last_report.json` (the latest report, replaced whole after each reading; `drawdown line` and the menu bar read it)
- **Usage ledger**: `~/.local/share/drawdown/ledger.db`, a SQLite file with one row per billed turn: the log folder it came from, a key for the turn, its time, model, token counts, session id and working directory, and for a turn from a raw log source, where it was sent (provider and base URL host) and the cost that log gave, if it gave one. It never holds message text, prompts or tool output. Other dollar amounts are worked out from the price table when the ledger is read. It is also the scan cache: each reading parses only what was added to the logs since the last one. Turns stay in it after Claude Code deletes old session logs, so its history goes back further than the logs do. Today, this month, the day-by-day figures and the history by month are counted in local days and months, in the machine's time zone; the ledger keeps each past month's sums, and when the time zone changes it sums them again from its own turns on the next reading, without reading the logs again. A ledger that cannot be read is renamed `ledger.db.unreadable-<time>` and a new one is built from the logs still on disk. Set `DRAWDOWN_NO_LEDGER=1` to read the logs directly instead; `drawdown projects`, `drawdown sessions` and the report's `projects`, `sessions` and `ledger` fields need the ledger and are empty without it, and raw log sources are not read.

`drawdown projects` groups usage by git repository, worked out from folder paths and a few file checks, never by running git. A folder under `<repo>/.claude/worktrees/` counts under `<repo>`. Otherwise the nearest folder above the session's working directory (and below your home folder) that holds `.git` is the project; a linked worktree, whose `.git` file points into `<repo>/.git/worktrees/`, counts under `<repo>`. A folder in no repository, or one that no longer exists, is a project of its own. The answer for each folder is kept in the ledger, so a worktree deleted later stays with its repository. A folder reached through a symlink counts under the folder it points to. Project names are the folder's own name, with parent folders added only to tell two apart, and never your home folder's name.

## Roadmap

See [ROADMAP.md](ROADMAP.md) for what is planned (right-sizing advisor, leak guard alerts, API connectors, activity heatmap, and Homebrew). The scan cache, `drawdown next`, the pace forecast, per-project spend, the menu bar, `drawdown line` and the OpenRouter, Fireworks, Venice and metrics connectors that it lists are already built.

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

## License

MIT

The dashboard's typefaces, IBM Plex Mono, IBM Plex Sans and Saira Semi Condensed, are embedded from `src/fonts/` under the SIL Open Font License 1.1 (`src/fonts/OFL.txt`).
