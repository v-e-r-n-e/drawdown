<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/img/header-dark.png">
    <img src="docs/img/header-light.png" alt="drawdown" width="308">
  </picture>
</p>

<p align="center">See how much is left on every Claude, Codex, Antigravity and Grok plan you pay for, which account to use next, and what your usage would have cost at API prices. One binary that runs on your own machine.</p>

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/img/overview-dark.png">
  <img src="docs/img/overview-light.png" alt="The drawdown dashboard. The headline says Work weekly is down to 18%, resets Sunday at 5:00 pm, and that Personal has at least 58% left. Below, every limit of three providers is drawn as a small chart with the percent left and the time to its reset." width="830">
</picture>

<p align="center"><sub>All screenshots show demo data: the accounts, projects and figures are invented.</sub></p>

## Every limit, at a glance

Each limit is drawn from the start of its window to its reset. When one is on course to run out before it resets, that is the first thing the dashboard tells you, with the day and hour it will reset.

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/img/limits-dark.png">
    <img src="docs/img/limits-light.png" alt="One weekly limit drawn as a chart, labelled: full at the start; drawn down so far; what was left; your pace, carried forward; an even pace." width="614">
  </picture>
</p>

## Which account to use next

When a limit runs low, drawdown names another account on the same provider that still has room, and the command that starts it under that account's own sign-in:

```console
$ drawdown next
$ drawdown run claude-personal
```

`drawdown next` ranks your accounts by where each will stand at its reset. `drawdown run` starts the account's CLI, here Claude Code, in that account's own profile. It only suggests: drawdown never switches accounts for you.

## Whether each plan pays for itself

drawdown counts the tokens in the logs your tools already keep and prices them at each provider's pay-per-token rates, so you can set what each plan costs beside what the same use would have cost through the API.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/img/value-dark.png">
  <img src="docs/img/value-light.png" alt="A table of accounts with what each costs, what its last 30 days of use would be worth at API rates, and the return: 15.4 times for a Claude Max 20x plan, 13.5 times across all accounts." width="830">
</picture>

Dollar figures are estimates at API list prices, last checked on 9 December 2026. [How they are worked out](docs/data.md#dollar-figures-are-estimates).

## Nothing to sign up for

There is no account to create, no telemetry and no update check. drawdown reads your usage through each provider's own CLI and the logs it keeps on disk, and works everything out on your machine. It never asks for a password and never touches the sign-in tokens your CLIs hold. [What leaves your machine](#what-leaves-your-machine) lists the two exceptions, both off until you turn them on.

## Install

```bash
release=https://github.com/v-e-r-n-e/drawdown/releases/download/latest
curl -LO $release/drawdown-aarch64-apple-darwin.tar.gz
tar xzf drawdown-aarch64-apple-darwin.tar.gz
mkdir -p ~/.local/bin && mv drawdown ~/.local/bin/
```

That is the build for Apple silicon, and any folder on your `PATH` will do in place of `~/.local/bin`. Use `drawdown-x86_64-apple-darwin.tar.gz` for an Intel Mac, or `drawdown-x86_64-unknown-linux-musl.tar.gz` for Linux (built and tested on every merge, but not used day to day). `SHA256SUMS` in the [same release](https://github.com/v-e-r-n-e/drawdown/releases/tag/latest) has a checksum for each.

The binary is not signed, so a copy downloaded in a browser needs `xattr -d com.apple.quarantine drawdown` before macOS will run it. To build from source instead, run `cargo build --release`.

Then, with Claude Code, Codex, Antigravity or Grok Build already signed in:

```bash
drawdown init                    # write ~/.config/drawdown/config.json, one account per provider
drawdown setup claude --apply    # add drawdown's statusLine hook to Claude Code, for live limits
drawdown serve --open            # open the dashboard at http://127.0.0.1:7742
```

To track more logins, plans, prices and cards, see [getting started](docs/getting-started.md) and [accounts](docs/accounts.md).

## Where it lives

One reading, wherever you look:

- **Menu bar.** On macOS, `drawdown menubar --install` starts it at login. Click it for the popover below, right-click it for every limit, or open the full dashboard in a window of its own. No port is opened.
- **Browser.** `drawdown serve` answers on `127.0.0.1:7742`, and only to its own page.
- **Terminal.** `drawdown` prints a summary table, and `drawdown tui` is the whole dashboard, driven from the keyboard.
- **Status line.** `drawdown line` prints the tightest limit of each provider for tmux or a shell prompt, from the last saved reading, in about 4 ms. Its exit code says whether anything needs attention.

```console
$ drawdown line
Claude 18%! (2d2h) · Codex 72% (1h04m) · Antigravity 64% (1d7h)
```

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/img/popover-dark.png">
    <img src="docs/img/popover-light.png" alt="The menu bar popover: the same headline, then each account's limits as small charts." width="400">
  </picture>
</p>

<p align="center">
  <img src="docs/img/terminal.png" alt="drawdown tui in a terminal: the same headline, a bar for every limit, recent alerts, and this month's spend, value and tokens." width="817">
</p>

## What it reads, and what it never does

drawdown never asks for a password, never extracts or reuses the sign-in tokens your CLIs hold, and never scrapes cookies. It reads each provider through that provider's own CLI, and token counts from the logs the CLI keeps:

| Provider | What drawdown reads |
| :--- | :--- |
| Claude | 5-hour and weekly limits through Claude Code's `statusLine` hook; tokens from `~/.claude/projects` |
| OpenAI Codex | 5-hour and weekly limits from `codex app-server`; tokens from `~/.codex/sessions` |
| Antigravity | 5-hour and weekly limits for each model group from `agy usage`; tokens from its conversation records, never message text |
| Grok | the weekly or monthly limit, plan and prepaid balance from the reading Grok Build writes to `~/.grok/logs/unified.jsonl` each time you use it, so as fresh as your last Grok session; tokens from the usage file of each session in `~/.grok/sessions`. drawdown never starts `grok` for this. New, and written from Grok Build's published source: not yet checked against a real install, so [tell us](https://github.com/v-e-r-n-e/drawdown/issues) what you see |
| OpenRouter, Fireworks, Venice | tokens from the logs of the harness or proxy you use; this month's spend, and the balance where the provider gives it, if you name a key |
| Models you run yourself | tokens from the logs of the harness or server; the tokens it served, if you give a metrics URL |

For a Claude profile that sits idle, it asks that profile's Claude Code for its `/usage` report: a local command, with no model turn and nothing billed. More in [API and local models](docs/sources.md) and [what drawdown reads, sends and keeps](docs/data.md).

### What leaves your machine

Nothing, unless you ask. drawdown's own code opens a connection beyond your machine for two things only, both off until you set them up on an account:

1. **A metrics URL** on an `api` or `local` account: one GET to the address you gave, with no credentials.
2. **A provider's usage endpoint** for OpenRouter, Fireworks or Venice, with a key you name by its environment variable. Nothing about your usage or projects is sent, and the key is never written anywhere.

The provider CLIs it runs talk to their providers as they always do. There is no telemetry and no update check. Every header and endpoint is listed in [docs/data.md](docs/data.md#what-leaves-your-machine).

## Documentation

- [Getting started](docs/getting-started.md): install, checksums, first run, several Claude logins
- [Accounts, plans and cards](docs/accounts.md)
- [Commands](docs/cli.md)
- [Status line and menu bar](docs/status-line-and-menu-bar.md)
- [Alerts, unused quota and which account next](docs/alerts.md)
- [What drawdown reads, sends and keeps](docs/data.md): network, the local dashboard, prices, files
- [API and local models](docs/sources.md), and [what providers report](docs/connectors.md)
- [Personal records](docs/records.md)
- [Roadmap](ROADMAP.md)

## Licence

MIT. The dashboard's typefaces, IBM Plex Mono, IBM Plex Sans and Saira Semi Condensed, are embedded from `src/fonts/` under the SIL Open Font License 1.1 (`src/fonts/OFL.txt`).
