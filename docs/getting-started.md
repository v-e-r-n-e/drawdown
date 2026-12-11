# Getting started

## Install

Every merge to `main` rebuilds the release tagged `latest`, with one archive per platform:

| Platform | Archive |
| --- | --- |
| macOS, Apple silicon | `drawdown-aarch64-apple-darwin.tar.gz` |
| macOS, Intel | `drawdown-x86_64-apple-darwin.tar.gz` |
| Linux, x86-64 (static) | `drawdown-x86_64-unknown-linux-musl.tar.gz` |

```bash
# Download the build for an Apple-silicon Mac and put it on your PATH
curl -LO https://github.com/v-e-r-n-e/drawdown/releases/download/latest/drawdown-aarch64-apple-darwin.tar.gz
tar xzf drawdown-aarch64-apple-darwin.tar.gz
mkdir -p ~/.local/bin && mv drawdown ~/.local/bin/    # or any other folder on your PATH
```

With the GitHub CLI, `gh release download latest --repo v-e-r-n-e/drawdown --pattern 'drawdown-aarch64-apple-darwin.tar.gz'` does the same download.

`SHA256SUMS` in the same release lists a checksum for each archive, and the release notes name the commit it was built from. Download it beside the archive and check with `shasum -a 256 --ignore-missing -c SHA256SUMS` (on Linux, `sha256sum --ignore-missing -c SHA256SUMS`).

The binary is not signed. macOS quarantines a copy downloaded in a browser and refuses to run it; `xattr -d com.apple.quarantine drawdown` clears that. A copy fetched with `curl` is not quarantined.

Or build from source with a stable Rust toolchain:

```bash
git clone https://github.com/v-e-r-n-e/drawdown && cd drawdown
cargo build --release          # the binary is target/release/drawdown
cargo install --path .         # optional: install into ~/.cargo/bin
```

drawdown is developed and used on macOS. The Linux build is compiled and unit-tested on every merge but has not been used day to day; there is no Windows build.

## Quick start, including three Claude accounts

```bash
# 1. Initialize config. --claude-accounts 3 creates 3 isolated Claude profiles.
drawdown init --claude-accounts 3

# 2. Wire Claude Code's official statusLine hook across all Claude profiles at once
drawdown setup claude --apply

# 3. Sign into each profile via official browser OAuth (isolated in macOS Keychain via CLAUDE_CONFIG_DIR)
drawdown auth login claude-default
drawdown auth login claude-2
drawdown auth login claude-3
drawdown auth login codex-default
drawdown auth login agy-default

# 4. Launch any specific Claude or Codex profile at any time
drawdown run claude-2

# 5. View your unified terminal summary (with combined provider pools, best headroom and projected spend)
drawdown

# 6. Launch the live local web dashboard (http://127.0.0.1:7742)
drawdown serve --open
```

To add one more login later, `drawdown connect claude` (or `codex`, `agy`) adds the account and opens its browser sign-in in one step; `--label`, `--cost` and `--card` fill in the rest.

If you use Grok Build, `drawdown init` adds a `grok-default` account when it finds `~/.grok/sessions`. Grok Build signs in from its own CLI (`grok login`), and drawdown reads its limit from the log Grok Build writes each time you use it, so a new Grok account shows `Waiting for a reading` until your next Grok session. Set its monthly price yourself (`drawdown accounts add --provider grok --id grok-default --label Grok --monthly-cost 30`). See [accounts](accounts.md#grok).

> **How multi-account OAuth storage works:** `drawdown` never stores raw OAuth tokens or passwords. On macOS, Claude Code natively isolates each `CLAUDE_CONFIG_DIR` (`~/.claude`, `~/.claude-2`, `~/.claude-3`) into its own macOS Keychain slot, and Codex isolates each `CODEX_HOME` (`~/.codex`, `~/.codex-2`). `drawdown` leaves your primary Claude profile unset (`~/.claude`) so it never collides with your existing Keychain login.

Next: [accounts, plans and cards](accounts.md), the [command reference](cli.md), and [what drawdown reads, sends and keeps](data.md).
