# Commands

One portable binary with ANSI terminal output, `--json` for menu bars and scripts, a `watch` mode, a terminal dashboard (`drawdown tui`), an embedded offline web dashboard (`drawdown serve`), a macOS menu bar item and a one-line status for tmux or a prompt. Every command takes `--config <path>` to use another `config.json`, and `drawdown <command> --help` lists its options.

| Command | Description |
| --- | --- |
| `drawdown` / `drawdown status` | Print terminal table with quotas, credits, actual vs API-rate token spend, and projected spend |
| `drawdown tui` | The dashboard in the terminal: the same five views as the web one (`1-5` or `Tab`), `↑/↓` to scroll, `f` to show one provider, `r` to read again, `?` for keys |
| `drawdown --json` | Machine-readable JSON report (for SwiftBar, Waybar or scripts) |
| `drawdown watch --interval 60` | Live auto-refreshing terminal dashboard |
| `drawdown serve --port 7742 --open` | Launch embedded local web dashboard and background poller |
| `drawdown line [--format plain\|ansi\|tmux\|json] [--compact]` | One short line for tmux or a shell prompt, from the last saved reading, in a few milliseconds (see [the status line](status-line-and-menu-bar.md#the-status-line)) |
| `drawdown menubar [--dump\|--install\|--uninstall]` | macOS menu bar item: a popover with the compact dashboard on click, every limit in its menu on right click, and the dashboard in its own window; it reads on the same interval as `serve` (see [the menu bar](status-line-and-menu-bar.md#the-menu-bar-macos)) |
| `drawdown init [--claude-accounts N] [--codex-accounts N]` | Write `~/.config/drawdown/config.json` with default accounts ([getting started](getting-started.md)) |
| `drawdown connect [claude\|codex\|agy]` | Add a new account and run its browser sign-in in one step (a Grok account is added with `drawdown accounts add --provider grok`) |
| `drawdown auth login <account_id>` | Run official OAuth login inside that account's isolated profile (for Grok, `grok login` with the account's `GROK_HOME`) |
| `drawdown run <account_id> [args...]` | Launch that account's CLI with its isolated `CLAUDE_CONFIG_DIR` / `CODEX_HOME` / `GROK_HOME` |
| `drawdown setup [all\|agy\|codex\|claude\|grok]` | Check OAuth status and optionally wire Claude `statusLine` (`--apply`, or `--dry-run` to see what would be written); for Grok it reports what is in each account's Grok Build home and changes nothing |
| `drawdown accounts list\|add\|remove\|set-credits` | Manage subscriptions, cards, credits, and multi-account profiles ([accounts](accounts.md)) |
| `drawdown next [--provider claude\|codex\|agy\|grok]` | Suggest which account to use next, ranked by where each will stand at its reset, with the command to start it. A suggestion only: drawdown never switches accounts for you (`--json`) |
| `drawdown waste [--days 30]` | How much of each limit expired unused at its reset, how long limits sat at zero, and an estimated dollar value of unused weekly capacity (`--json`) |
| `drawdown alerts [--limit 20]` / `drawdown alerts test` | Recent alerts (`--json`), or send one sample desktop notification to check they reach you ([alerts](alerts.md)) |
| `drawdown projects [--days 30] [--json]` | Usage by project folder: tokens, turns, estimated cost at API rates, share, last active, and the split by tool and account |
| `drawdown sessions [--days 7] [--project NAME] [--limit 50] [--json]` | The most expensive sessions: tool, account, project, first and last turn, turns, tokens, estimated cost at API rates, main model |
| `drawdown records [--json]` | Your personal records over the whole ledger, with today's figure and where it ranks (see [records.md](records.md)) |
| `drawdown ingest scan <path>... [--json]` | Read token usage logs without recording anything: which fields were read and why, where the turns went, what was not counted, and the config to add (see [sources.md](sources.md)) |
| `drawdown ingest usage [--source NAME] [--json]` | Append token usage lines in the drop-in format from standard input to the inbox, which every reading reads; nothing is written if any line is unusable |

Dollar figures marked "at API rates" are estimates from drawdown's price table; see [dollar figures are estimates](data.md#dollar-figures-are-estimates).
