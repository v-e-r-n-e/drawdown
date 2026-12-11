# Alerts, unused quota, and which account next

Every reading that `drawdown serve`, `tui`, `watch` or `next` takes also does three things, all from data drawdown already has:

- **Alerts.** A desktop notification (macOS: `osascript`; Linux: `notify-send` if installed) when a limit is on course to run out well before it resets (`running_out`), falls below 25% and 10% (`low`), hits zero (`spent`), resets after being low (`refilled`), is a weekly window resetting within a day with much of it unused (`expiring_unused`), may be billing extra usage (`extra_usage`, below), a subscription renews within 3 days (`renewal`), or a provider reports a balance below an account's `low_balance_usd` (`low_balance`, once until the balance is back above it). Each fires once per limit per window. When drawdown first sees a limit it only mentions that it is spent or running out. Every alert is logged to `alerts.jsonl`; `drawdown alerts` lists them.
- **Extra usage.** drawdown cannot see your bill, but it can see the symptom: a limit at zero while the account's token count keeps rising in the same window, or a live credit or extra-usage balance going down. It says the account *may* be billing extra usage. It does not count tokens on other models while only a model-specific limit is spent, readings either side of a change of login in a shared Claude profile, or the one turn in flight when a limit ran out.
- **The window record.** When a limit resets, drawdown records how much of it was left (capacity that expired unused) and how long it sat at zero, in `windows.jsonl`. Windows that had already begun when drawdown first saw them are marked as such, a reset inferred from the readings either side of a refill says how far off it can be, and a figure the readings cannot support is left out. The dollar value of unused capacity is an estimate: the account's monthly price spread over its weeks, times the share of its main weekly limit left at each reset. Model-specific and 5-hour limits are never added to it, and an account without a price gets no dollar figure. `drawdown waste` reports it.

## Which account next

`drawdown next` ranks your accounts by where each will stand at its reset and prints the command that starts the best one (`drawdown run <account_id>`). `--provider claude`, `codex` or `agy` ranks one provider's accounts. It is a suggestion only: drawdown never switches accounts for you. The dashboard's verdict and the menu bar popover make the same suggestion when a limit runs low.

## Settings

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
