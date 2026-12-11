# Personal records: the rules

A record is a personal best over everything drawdown's usage ledger holds. This file is the
specification: `src/records.rs` computes exactly what is written here, and its tests check the
cases named below. When a rule changes, this file changes with it and `records::VERSION` goes up.

Records appear in two places, always the same figures:

- `drawdown records` (and `--json`), which brings the ledger up to date from the logs first;
- the `records` field of every reading (`drawdown --json`, the dashboard's data).

Records are worked out and kept on this machine only; nothing about them is sent anywhere.

This is version 1.

## In short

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

Output tokens include reasoning. A session is one session id, however many days it spans and under however many accounts it appears. Ties go to the record set first. A record the data cannot support yet, such as the best return on a plan (it needs a finished month with every plan's price known) or the most of a weekly limit used (four weekly windows in a row), is listed as "none yet" with what it needs, never as zero. Models run on your own hardware get a record of their own and never count toward the others. The turns older than two days are summed once and kept in a small cache, so records add about 10 to 15 ms to a reading. Dollar figures are estimates at API list prices ([data.md](data.md#dollar-figures-are-estimates)).

## Words used here

**Turn.** One row in the ledger: one billed model response, as the provider's own log records it
(a Claude Code message, deduplicated by message id; a Codex `token_count` event; an Antigravity
step with usage; for Grok, one prompt's usage on one model, however many model calls the prompt
made, since Grok Build records a prompt's calls summed by model). A turn with no output still
counts as a turn.

**Output tokens.** The ledger's `output` figure for a turn: the tokens the provider bills as
output. Reasoning is part of it for every provider drawdown reads: Claude Code's `output_tokens`
includes thinking, Codex's `output_tokens` includes `reasoning_output_tokens`, Antigravity's
thinking count is a part of its output count, and so is Grok Build's `reasoningTokens`. The ledger also keeps reasoning on its own, as a
part of output; records never add it a second time.

**Local day.** A calendar day in the machine's time zone at the time of the reading. A day runs
from its first instant to the first instant of the next day. Its first instant is local
midnight, or, where the clocks jump forward over midnight, the first local time that exists; where
midnight happens twice, the first of them. So a day on which the clocks change is 23 or 25 hours
long, and every turn falls in exactly one day: the one whose span holds the turn's time. Logs
store times in UTC; only the grouping into days is local. Move to another time zone and every
record is worked out again in the new one. The rest of the report (today, this month, the days of
the usage charts, the history by month) uses the same local days (`src/calendar.rs`), so records'
today and the report's today are always the same date.

**Today.** The local day that holds the moment of the reading. Turns stamped after that moment (a
clock set wrong somewhere) are left out until their time comes.

**Counted providers.** Every event except two counts turns from the subscriptions (`claude`,
`codex`, `agy`, `grok`) and from API services billed per token (`api`), never from models run on your own
hardware (`local`): a rig at home should not swamp records that cost money to set.
`local_output_day` counts `local` only. `return_month` counts the subscriptions only. A turn's
provider is the provider of the log folder it was read from. Turns from any other source are left
out of every record.

**Value at API rates.** What a turn's tokens would cost at the provider's published API prices,
from drawdown's price table (`src/pricing.rs`): input, output, cache reads and cache writes each at
their own rate, the one-hour part of Claude cache writes at its higher rate. It is an estimate.
An `api` turn is valued at what it was charged, in the order the rest of drawdown uses
([sources.md](sources.md), "Dollars"): the cost its log recorded (a logged zero is no figure),
else the account's own price (`price_per_mtok` or `price_like`), else the price table. An `api`
turn with none of these has no value.

**Providers and turns of a record.** Each record lists the counted providers with at least one
turn behind it, as ids in alphabetical order (`agy`, `api`, `claude`, `codex`, `grok`, `local`), and how
many turns lie behind its value, including turns with no output.

**Ties.** When two periods have the same value, the one that ended first holds the record: a
record has to be beaten, not equalled. Days, weeks, months and streaks compare their last day;
sessions compare their last turn, then their first; weekly windows compare their last reset.

**Absent, never zero.** A record needs a value above zero. When nothing in the data can give one,
the event is listed under `absent` with the reason, and it is never shown as zero.

## The events

### `output_day`: Most output in a day

The local day with the most output tokens. Period: that day. Value: whole tokens.

### `output_week`: Most output in seven days

The seven consecutive local days, ending on any day up to today, with the most output tokens.
Days without turns count as zero, so a week may begin before the ledger's first turn. Period:
the first and last of the seven days.

### `output_month`: Most output in a month

The local calendar month with the most output tokens. The month in progress can hold the record;
its period then ends today rather than on the month's last day, and it will usually grow until the
month ends. A finished month's period is its first to its last day, even when the ledger begins
partway through it.

### `value_day`: Biggest day at API rates

The local day with the highest value of its counted turns at API rates, in US dollars rounded to
the cent; days are compared in cents. Turns whose value cannot be known are left out of the day's
value and its turn count (with today's price table every counted turn has one).

### `session_output`: Biggest single session

The session with the most output tokens. A session is every turn that carries one provider's
session id (a Claude Code session, a Codex session, an Antigravity conversation), however many days
it spans and under however many accounts or log folders the same id appears: the same id under two
Claude accounts is one session. Turns without a session id belong to no session. Period: the local
days of its first and last turn.

### `session_turns`: Most turns in a session

The session, as above, with the most turns, counting turns with no output.

### `streak_days`: Longest streak

The longest run of consecutive local days each with at least one counted turn. Value: the number
of days. The streak still running, if there is one, is given as `current`: it is the run that
reaches today, or yesterday while today has no turn yet.

### `return_month`: Best return on a plan

For each finished local calendar month (never the month in progress): the API-rate value of the
month's subscription turns divided by the month's subscription dollars, rounded to two places. A
value of 3.25 means the month's subscription use would have cost 3.25 times the plans' price at API
rates.

The month's subscription dollars come from the readings in `history.jsonl`. From December 2026
each reading records `subscription_usd`: the monthly price of every Claude, Codex, Antigravity and
Grok account drawdown tracks at that moment (the shared Claude profile's unassigned logins excluded),
with free plans as $0 and pay-as-you-go accounts left out. A monthly or annual plan with no price
set or detected makes that reading's figure unknown, written as `null`. A reading taken before
drawdown recorded the field has no `subscription_usd` at all; it says nothing about the price and
is skipped as if it had not been taken. A reading's price holds from that reading to the next
reading with a known price, if that comes within 7 days; readings with an unknown price are passed
over. The month's dollars are the average of the price over every moment of the month,
rounded to the cent, and the month counts only if the price is known for every moment of it.

The value needs every subscription turn of the month to have a known value at API rates.

The class is the month's subscription dollars: `to-20` up to $20.00, `to-100` up to $100.00,
`to-200` up to $200.00, `over-200` above that. There is one record per class, so a month on a
$20 plan and a month on $300 of plans are not compared. A month whose plans cost $0 has no
return.

Absent until there is a finished month with all of the above. The reason says which part is
missing, in this order: the latest reading had a plan with no price (and where to give it one); no
reading records the price yet; the readings that record it began on a given day, so the first
month that can count is the next whole month, once it ends, if a reading comes at least every 7
days; or the last finished month did not count, and why (the price was not known for all of it,
the plans cost $0, or no subscription turn that month has a value).

### `quota_used`: Most of a weekly limit used

From the window record (`windows.jsonl`): for one account, the average share of its main weekly
limit used by the time it reset, over four weekly windows in a row. Value: the percentage, to one
decimal place.

- An account's main weekly limit is the limit that covers all models and lasts 6 to 8 days. An
  account with more than one such limit is left out, as is an account whose provider is not
  counted.
- Its windows are taken in order of reset. Four in a row qualify when each has a known share left
  at its reset (`unused_pct`) and a known start, and the four lie within 29 days from the first
  start to the last reset, so no window is missing between them. Nothing is guessed: a window with
  an unknown share breaks the run rather than being skipped, and a week drawdown did not see breaks
  it too. A window that had begun before drawdown first saw it still counts, because the share
  left at its reset was observed.
- The record is the best such run over all accounts. `current` is the account's last four closed
  windows when they qualify (the most recent across accounts).
- Period: the local day of the first window's start to the local day of the last window's final
  instant before its reset. Providers: the account's provider. Turns: the account's turns in that
  span.

Absent until some account has four such windows.

### `local_output_day`: Most output from your own hardware in a day

As `output_day`, counting `local` turns only.

## Today and the last 30 days

The three day events (`output_day`, `value_day`, `local_output_day`) also carry:

- `today`: today's figure so far (value and turns) and its `rank` among all days since the
  ledger's first turn: 1 plus the number of days with a higher value plus the number of earlier
  days with the same value. `rank` is absent while today's value is zero.
- `best_30d`: the best day among the last 30 local days, today included.

`drawdown records` turns these into a line such as "1,204,551 tokens output, your 9th biggest day;
$96.10 at API rates, your 12th biggest day".

## The `records` field

```json
{
  "version": 1,
  "as_of": "2026-12-10T19:30:00Z",
  "today": "2026-12-10",
  "first_day": "2026-03-03",
  "entries": [
    {
      "event": "output_day",
      "title": "Most output in a day",
      "unit": "tokens",
      "value": 4812300,
      "start": "2026-11-17",
      "end": "2026-11-17",
      "class": null,
      "providers": ["claude", "codex"],
      "turns": 3904,
      "today": { "value": 1204551, "turns": 1187, "rank": 9 },
      "best_30d": { "value": 4812300, "start": "2026-11-17", "end": "2026-11-17", "turns": 3904 }
    },
    {
      "event": "streak_days",
      "title": "Longest streak",
      "unit": "days",
      "value": 26,
      "start": "2026-11-09",
      "end": "2026-12-04",
      "class": null,
      "providers": ["agy", "claude", "codex"],
      "turns": 52317,
      "current": { "value": 1, "start": "2026-12-10", "end": "2026-12-10", "turns": 1187 }
    }
  ],
  "absent": [
    { "event": "quota_used", "reason": "It needs four weekly windows in a row on one account, ..." }
  ]
}
```

- `entries` follow the order of the events above; `return_month` has one entry per class, from
  `to-20` up. `class` is null on every other event.
- `unit` is `tokens`, `usd`, `turns`, `days`, `ratio` or `percent`. `value` is a whole number for
  tokens, turns and days, and a number with up to two decimals otherwise.
- `start` and `end` are local dates (`YYYY-MM-DD`).
- `today` and `best_30d` appear on the day events, `current` on `streak_days` and `quota_used`.
- The field is absent from a reading when the ledger is turned off (`DRAWDOWN_NO_LEDGER`), when
  `DRAWDOWN_NO_RECORDS` is set, or when the ledger cannot be read.

## How the figures stay right and quick

Adding up a few hundred thousand turns at every reading would cost about 40 ms, so the turns
from before the start of the day before yesterday are summed once, by local day and model and by
session, and kept in `records_cache.json` in the data folder. Every reading:

1. checks, in one read transaction with everything below, that the cache still describes the
   ledger: the same ledger (its creation time and schema), the same start instant for every day
   it summed (a new time zone moves them), and for every log folder the same count of turns and
   the same sums of every figure records read (time, model, session, input, output, cache reads
   and writes) over the summed part, and for an `api` folder also how many turns have a recorded
   cost and the sum of those costs (to the billionth of a dollar);
2. sums everything again from scratch if any of that differs, so a stale cache cannot show a
   wrong record;
3. otherwise adds the days that have since become settled to the cache, and reads only the turns
   from its end to the reading time.

Dollar values are worked out when the records are read, from the price table in force, so a new
price table needs no new cache. For `api` turns the cache keeps, per day, folder and model, the
recorded costs summed and the tokens of the turns without one, so a new account price or price
table also needs no new cache. The subscription price history for `return_month` is kept in
`records_prices.json`, read forward from where it stopped in `history.jsonl`, and read again
from the start if that file is replaced. Both files can be deleted at any time; they are rebuilt.

Set `DRAWDOWN_RECORDS_TIMING=1` to print how long the records took to stderr.
