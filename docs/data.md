# What drawdown reads, sends and keeps

drawdown never asks for passwords, never extracts or reuses consumer OAuth tokens in third-party requests, and never scrapes cookies. It reads each provider through that provider's official CLI and the logs the CLI keeps on disk.

## How each provider is read

- **AGY / Antigravity**: Runs `agy usage --json` using your existing Google OAuth session to read 5-hour and weekly quotas across Gemini and 3rd-party model buckets. Token usage is read from the CLI's own conversation records in `~/.gemini/antigravity-cli/conversations/` (SQLite): only the per-response token counts, time and model name, never message text or the sign-in token. The format is unpublished, so an `agy` update may stop this until drawdown is adjusted.
- **OpenAI Codex**: Queries `codex app-server` JSON-RPC (`account/rateLimits/read` and `account/read`) using your existing `codex login` OAuth session, and parses local `~/.codex/sessions/*.jsonl` for exact token accounting and API-equivalent value.
- **Claude**: Wires into Claude Code's official `statusLine` JSON hook (`drawdown setup claude --apply`) to capture live 5-hour and 7-day rate limits with zero 429 throttling; for profiles that are idle it asks that profile's own Claude Code for its `/usage` report (`claude -p "/usage"`: a local command, no model turn, nothing billed, at most once every 10 minutes per account); and parses `~/.claude/projects/*.jsonl` (deduplicated by message ID) for exact token and API-equivalent value.
- **Grok (Grok Build)**: Read from files only; drawdown never starts `grok` to take a reading. In the account's Grok Build home (`~/.grok`, or the folder `GROK_HOME` or the account's profile folder names) it reads:
  - `sessions/<working folder>/<session id>/usage.json`, which Grok Build rewrites after each prompt: each prompt's token counts by model, and when it ended. Beside it, `summary.json` gives the session's working folder and whether it is a fork or a subagent's session; for a long folder name, the `.cwd` file in the folder gives the path. A subagent's tokens are also counted in its parent's prompt, so its own session is skipped, and so are the prompts a fork copied from its parent.
  - `logs/unified.jsonl`: only the lines Grok Build writes as `billing: fetched credits config`, the plan's billing snapshot, which it fetches each time you use it. The newest gives the limit (the share of the week's or month's included usage left, and when it resets), the plan's name and any prepaid balance. Every other line is skipped unread.

  It never reads `auth.json`, Grok Build's login file: it only checks whether the file is there, to tell a home that is signed in from one that is not. Prompts, replies and tool output are never read. Grok support was written from Grok Build's published 1.x source and its docs on 11 December 2026. If a later Grok Build writes these files in another form, the account says in one sentence that its files are not in the form drawdown knows, and shows no figures from them, until drawdown is updated.
- **API and local models, from their logs**: Point drawdown at the logs of any harness or proxy that records token counts (OpenRouter, Fireworks, Venice, a model server at home) and it reads them by their shape, counts each billed turn once, and puts API usage charges into the month's spend. See [sources.md](sources.md).

## What leaves your machine

drawdown reads your usage through each provider's own CLI, which talks to its provider as it always does, and from the logs those CLIs keep on disk. Apart from that, drawdown's own code opens a connection beyond this machine for two things only, both off until you set them up on an account, and each sent with your system `curl` (its only arguments are `-q -K -`; the address and any key go to it on its standard input, so they never appear in a process list):

1. **A metrics URL** (`metrics_url` on an `api` or `local` account), read at every reading: one GET to the address you gave, with no credentials and no body. The headers are curl's own plus `User-Agent: drawdown/<version>` and `Accept: text/plain`. What comes back is read for its token counters.
2. **A provider's usage endpoint, with a key you name** (`api_key_env` on an `api` account whose `service` is `openrouter`, `fireworks` or `venice`), at most once every 10 minutes per account: GET requests over https to that provider's own documented usage endpoints, carrying the key from the environment variable you named in an `Authorization: Bearer` header, plus `User-Agent: drawdown/<version>` and `Accept: application/json`. The query holds only dates (Fireworks: the first of the month and tomorrow; Venice: the time the usage history was last read up to, a page size, or the continuation cursor Venice gave) and, for Fireworks, the account id you gave. OpenRouter is asked `/api/v1/key` (and `/api/v1/credits` for a management key), Fireworks `/v1/accounts/<id>/billing/summary`, Venice `/api/v1/api_keys/rate_limits` and `/api/v1/billing/usage-history`. Nothing about your usage, projects or other accounts is sent. The key is never written anywhere. Details: [connectors.md](connectors.md).

With neither configured, drawdown's own code makes no network request at all; only the provider CLIs it runs talk to their providers, as they always do. Everything else, your personal records included, is worked out and kept on this machine. There is no telemetry and no update check.

## The dashboard is local, and stays that way

`drawdown serve` listens on `127.0.0.1` only. The dashboard can add and remove accounts and start sign-ins, so the server answers only its own page:

- a request whose `Host` is not this machine is refused, which stops another site that has been re-pointed at `127.0.0.1`;
- a request carrying an `Origin` other than the dashboard's own is refused;
- anything that changes state must carry the dashboard's origin, so a script or another web page cannot post to the port.

If you pass `--host` to listen on another address, the first rule is dropped and anyone who can reach that address can read your usage. drawdown has no sign-in of its own, so only do that on a network you trust.

The menu bar item draws the same page inside the app with no port open; see [the menu bar](status-line-and-menu-bar.md#the-menu-bar-macos).

## Dollar figures are estimates

"At API rates" figures multiply your token counts by a price table built into drawdown (`src/pricing.rs`), last checked against the providers' published prices on 9 December 2026; the dashboard shows that date. A model released after it is priced by the nearest rule for its family until the table is updated, and the higher rate some providers charge for very long prompts is not applied. Grok's prices were read from xAI's published API prices on 11 December 2026; a Grok cache write, which xAI does not price apart, counts at the input rate, and a prompt's tokens are priced at the lower rate even past 200,000, because Grok Build records a prompt's model calls summed together. Token counts come straight from each CLI's own logs. For `api` accounts, a cost the log gives is used before the price table (see [sources.md](sources.md#dollars)).

## Where it keeps things

drawdown was called `tally` until December 2026. If `~/.config/tally` or `~/.local/share/tally` exists and the `drawdown` folder beside it does not, drawdown keeps using the old folder, and the old `TALLY_CONFIG_DIR` / `TALLY_DATA_DIR` variables still work. To move over, rename the folders yourself. Claude profiles wired to the old binary keep reporting until you run `drawdown setup claude --apply`, which points them at the new one.

- **Config**: `~/.config/drawdown/config.json` (override with `--config` or `DRAWDOWN_CONFIG_DIR`)
- **History**: `~/.local/share/drawdown/history.jsonl` (append-only snapshots for dashboard charts; from December 2026 each also records the subscriptions' monthly price, for the best-return record)
- **Records cache**: `~/.local/share/drawdown/records_cache.json` (the ledger's turns older than two days, summed by day and session, with a check that is repeated at every reading) and `records_prices.json` (the subscription price over time, read from the history). Both are rebuilt if deleted.
- **Claude live hook cache**: `~/.local/share/drawdown/claude_live/<account_id>.json`
- **Window record**: `~/.local/share/drawdown/windows.jsonl` (one line per limit window that has reset; `windows_state.json` holds the windows still running)
- **Alerts**: `~/.local/share/drawdown/alerts.jsonl` (every alert raised) and `alerts_state.json` (what has already fired)
- **Connectors**: `~/.local/share/drawdown/connectors.json`, each provider's last answer (kept up to 10 minutes), the last token counts read from each metrics URL, and how far Venice's usage history has been read. Never a key or a response body. Rebuilt if deleted. `DRAWDOWN_CONNECTOR_STAND_IN=http://127.0.0.1:<port>` sends provider requests to a stand-in on this machine instead, for trying a connector without asking the provider (see [connectors.md](connectors.md)).
- **Usage inbox**: `~/.local/share/drawdown/inbox/`, token usage lines in the drop-in format, read at every reading (`drawdown ingest usage` appends to it)
- **Last reading**: `~/.local/share/drawdown/last_report.json` (the latest report, replaced whole after each reading; `drawdown line` and the menu bar read it)
- **Usage ledger**: `~/.local/share/drawdown/ledger.db`, a SQLite file with one row per billed turn: the log folder it came from, a key for the turn, its time, model, token counts, session id and working directory, and for a turn from a raw log source, where it was sent (provider and base URL host) and the cost that log gave, if it gave one. It never holds message text, prompts or tool output. Other dollar amounts are worked out from the price table when the ledger is read. It is also the scan cache: each reading parses only what was added to the logs since the last one. Turns stay in it after Claude Code deletes old session logs, so its history goes back further than the logs do. Today, this month, the day-by-day figures and the history by month are counted in local days and months, in the machine's time zone; the ledger keeps each past month's sums, and when the time zone changes it sums them again from its own turns on the next reading, without reading the logs again. A ledger that cannot be read is renamed `ledger.db.unreadable-<time>` and a new one is built from the logs still on disk. Set `DRAWDOWN_NO_LEDGER=1` to read the logs directly instead; `drawdown projects`, `drawdown sessions` and the report's `projects`, `sessions` and `ledger` fields need the ledger and are empty without it, and raw log sources are not read.

### Projects

`drawdown projects` groups usage by git repository, worked out from folder paths and a few file checks, never by running git. A folder under `<repo>/.claude/worktrees/` counts under `<repo>`. Otherwise the nearest folder above the session's working directory (and below your home folder) that holds `.git` is the project; a linked worktree, whose `.git` file points into `<repo>/.git/worktrees/`, counts under `<repo>`. A folder in no repository, or one that no longer exists, is a project of its own. The answer for each folder is kept in the ledger, so a worktree deleted later stays with its repository. A folder reached through a symlink counts under the folder it points to. Project names are the folder's own name, with parent folders added only to tell two apart, and never your home folder's name.
