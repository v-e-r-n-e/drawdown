# drawdown Roadmap — Top 10 Hit List

Prioritized feature roadmap for evolving `drawdown` from a local-first subscription & quota tracker into a fast, ambient, shareable control plane for multi-account AI usage.

---

## 1. Incremental Log Index Cache (100× Faster Refreshes)
- **Problem:** Scanning tens of billions of billed tokens across 30 days of local JSONL logs re-reads unchanged files on every poll (~15–35s).
- **Plan:** Persist per-file `(path, mtime_ns, byte_size, parsed_daily_and_model_totals)` in `~/.local/share/drawdown/scan_cache.json`. Only re-parse files whose `mtime` or `size` changed since the last scan.
- **Target:** Sub-200ms refreshes for `drawdown`, `drawdown tui`, and `drawdown serve`.

## 2. Smart Account Router (`drawdown next` / `drawdown run auto`)
- **Problem:** Manually deciding which of 3+ Claude accounts (or multiple Codex accounts) to launch before a coding session creates friction.
- **Plan:** Add `drawdown next <provider>` and `drawdown run auto <provider>` to score all enabled accounts by remaining 5h & weekly headroom (breaking ties by soonest reset) and exec the provider CLI with the winning account's isolated `CLAUDE_CONFIG_DIR` / `CODEX_HOME`.
- **Target:** Zero-thought multi-account rotation in one command.

## 3. Burn-Rate Runway & Linear Pace-to-Reset Forecast (shipped)
- **Status:** In the web dashboard and `drawdown tui` since December 2026: each limit shows when it runs out at the current pace, and the Limits view charts it. Not yet in `drawdown status`.
- **Problem:** A raw percentage (e.g., `42% left`) lacks context without knowing how much time remains in the 5-hour or 7-day window.
- **Plan:** Compare consumed % against elapsed window duration to compute:
  - **Time-to-exhaustion** at current burn rate (e.g., *"Hits 0% in ~1h 20m — 2h 10m before reset"*).
  - **Linear pace status** (`Burning hot` / `On track` / `Under-using — spare capacity expiring`).
- **Target:** Warn before hitting a rate limit mid-task and surface unused weekly capacity before reset.

## 4. Per-Project / Git Repo Spend & Cache-Efficiency Breakdown
- **Problem:** Global token totals don't show *which* codebase or workflow is consuming your quota, or whether prompt caching is working well.
- **Plan:** Extract repo/workspace paths from Claude Code (`~/.claude/projects/<encoded-path>`) and Codex (`cwd` in session logs), plus compute **Cache Hit Rate %** (`cache_read / (input + cache_read + cache_write)`) and **Unique Novel Tokens** vs. **Cache Re-Reads** per repo and per account.
- **Target:** Per-repo spend chart + table in both the web dashboard and TUI, flagging repos with poor cache efficiency.

## 5. Subscription Right-Sizing Advisor ("Am I Overpaying?")
- **Problem:** Across 4–6 subscriptions ($400–$1,000+/mo), it's easy to overpay for an idle tier.
- **Plan:** Run a rolling 30-day audit comparing actual out-of-pocket spend against API-rate value and average weekly quota utilization, surfacing plain-English recommendations with concrete monthly/annual savings (e.g., downgrade an under-used `$200/mo` tier to `$20/mo` Pro or PAYG; keep high-ROI tiers).
- **Target:** Dedicated "Savings & Right-Sizing" panel in CLI, TUI, and Web UI.

## 6. Ambient Surfaces: Menu Bar, Tmux & Shell Prompt (`drawdown line`)
- **Problem:** Checking quotas shouldn't require opening a browser tab or full-screen TUI.
- **Plan:**
  - `drawdown line`: reads cached state in <5ms and outputs a compact status string (`AGY 96% · CDX 100% · CLD 85% · $400/mo`) safe for `tmux`, Starship, or zsh prompts.
  - Plugin generators (`drawdown plugin swiftbar`, `drawdown plugin sketchybar`) and/or a native macOS menu bar mode (`drawdown tray`) with a live dropdown of all accounts & reset countdowns.
- **Target:** Ambient, glanceable quota awareness everywhere.

## 7. Leak Guard & Proactive Desktop Alerts
- **Problem:** Accidendrawdown leaving `ANTHROPIC_API_KEY` or `OPENAI_API_KEY` exported in a shell can silently bill pay-as-you-go API dollars while paying for flat-rate subscriptions; users also miss when rate limits reset.
- **Plan:** Optional background alert rules (macOS native notifications / webhook / Slack) for:
  - Active API-key env overrides on subscription accounts.
  - Low-water quota warnings (e.g., `<15%` remaining).
  - **Window reset alerts** (*"Claude #1 5h window just reset to 100%"*).
  - Upcoming card renewal reminders (e.g., 3 days before billing).
- **Target:** Prevent accidental spend leaks and eliminate manual reset-watching.

## 8. Pay-As-You-Go API & Ecosystem Connectors
- **Problem:** Many developers split spend across CLI subscriptions, raw API console credits, and IDE subscriptions.
- **Plan:** Add optional read-only connectors for:
  - **Anthropic Admin API** (`/v1/organizations/cost_report` & usage)
  - **OpenAI Organization Costs API** (`/v1/organization/costs`)
  - **OpenRouter** (`/api/v1/credits`)
  - **Cursor / GitHub Copilot**
- **Target:** Single unified Actual vs. API ledger across every AI dollar spent.
- **Status:** Built in December 2026 for OpenRouter (`/api/v1/key`, and `/api/v1/credits` with a management key), Fireworks and Venice, and for a model server's metrics URL ([docs/connectors.md](docs/connectors.md)). The Anthropic, OpenAI, Cursor and Copilot connectors are not.

## 9. 24×7 Activity Heatmap & Batch-Window Scheduler
- **Problem:** Daytime sprints collide with 5-hour caps while overnight and weekend windows go unused.
- **Plan:** Render a GitHub-style 24-hour × 7-day usage heatmap in the web dashboard and highlight accounts with expiring weekly headroom to guide scheduling of overnight/background agent runs.
- **Target:** Visual burn rhythm + smarter utilization of existing subscriptions.

## 10. Zero-Friction Sharing: Homebrew / Releases & PII-Scrubbed Share Card (`drawdown share`)
- **Problem:** Sharing a Rust tool requires prebuilt binaries for non-Rust users, and sharing usage stats risks leaking emails, org names, or repo paths.
- **Plan:**
  - GitHub Actions release pipeline publishing prebuilt macOS (`arm64`/`x64`) & Linux binaries plus a Homebrew formula (`brew install <tap>/drawdown`).
  - `drawdown share` (and a **"Copy Share Card"** button in the Web UI) generating a clean, **PII-scrubbed** SVG/PNG/Markdown summary card (no emails, no repo names, no payment card names) showing monthly spend, 30d tokens, effective `$/MTok`, and ROI multiplier.
- **Target:** One-line install for anyone + safe, clean sharing.

---

## Bonus: Local Corpus & Dataset Inspector (Unique vs. Cached Tokens)
- **Context:** Local Claude and Codex JSONL logs contain both billed cache re-reads (often ~95%+ of billed tokens) and genuinely unique conversational/tool-use trajectories (`output_tokens` + `cache_creation_input_tokens` + uncached `input_tokens`).
- **Idea:** Show **Unique Corpus Size** (distinct conversation & code-trajectory tokens across all local logs, all-time vs. 30d) alongside billed tokens, plus an optional PII/secret-scrubbed trajectory exporter (JSONL / ShareGPT format) for personal SFT/LoRA experiments.
