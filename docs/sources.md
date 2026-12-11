# Raw log sources: API and local model usage

drawdown reads the logs of Claude Code, Codex, Antigravity and Grok Build by itself. Anything else that writes token counts to a file can be read too: a coding harness sending requests to OpenRouter, Fireworks or Venice, a proxy in front of an OpenAI-compatible server, or a model server on a machine at home. Point drawdown at the files, and it finds the token counts by their shape, stores one row per billed turn in the usage ledger, and counts those turns under `api` and `local` accounts.

- An **`api` account** is a service that charges per token. Its turns are spent money: they go into the month's actual and projected spend, labelled usage charges.
- A **`local` account** is a model you run yourself. Its turns are counted as tokens and add nothing to spend beyond the monthly cost you give the account (power, hardware, rent).

Neither kind has plan limits, so the limits views, `drawdown line`, `drawdown next` and the menu bar leave them out. Usage, budget, projects, sessions and the month-by-month history include them.

## Start with a scan

```console
$ drawdown ingest scan /home/u/harness/sessions
```

`drawdown ingest scan <path>...` reads the files the way a reading would and writes nothing. It prints:

- how many files it found and read, and how many lines were JSON;
- each **shape**: where the token counts sit in a line (`message.usage on "message" lines`), which field was read for each count and for the time, model, session, folder, id, cost, provider and host, and notes on how the counts were read (`cache reads are inside input and were taken out of it`);
- **where the turns went**: one entry per provider, host and model, with turns, tokens by kind, the cost the log gave, the price-table figure, the dates, and the account that claims them now;
- what was **not counted** and why (usage of zeros, a tool's total over a sub-run, running totals);
- files it did not read and why, and anything worth checking;
- a **suggested config**: a source entry, and an account for each destination no account claims yet.

`--json` prints the same as one object:

```json
{
  "paths": ["/home/u/harness/sessions"],
  "files_found": 12, "files_read": 12, "files_with_turns": 11,
  "json_lines": 4210, "other_lines": 0,
  "turns": 1830, "total_tokens": 91234567,
  "shapes": [{
    "line_type": "message",
    "usage_at": "message.usage",
    "fields": { "input": "input", "output": "output", "cache_read": "cacheRead", "time": "message.timestamp", "model": "message.model", "provider": "message.provider", "id": "message.responseId", "session": "id on an earlier line (type \"session\")" },
    "notes": ["cache reads are counted apart from input", "the logged total agrees with the counts"],
    "turns": 1790, "files": 11
  }],
  "destinations": [{
    "source": "harness", "provider": "openrouter", "host": "openrouter.ai", "model": "vendor/model-x",
    "turns": 40, "total_tokens": 812345, "input_tokens": 700000, "output_tokens": 12345, "cache_read_tokens": 100000, "cache_write_tokens": 0,
    "logged_cost_turns": 40, "logged_cost_usd": 0.42, "zero_cost_turns": 0, "list_price_usd": null,
    "account": "openrouter", "first_at": "2026-12-01T09:12:44Z", "last_at": "2026-12-09T17:40:02Z"
  }],
  "skipped": [{ "reason": "usage of zeros (a failed or aborted request)", "count": 12, "tokens": 0 }],
  "files_skipped": [{ "path": "/home/u/harness/sessions/notes.json", "reason": "JSON with no token counts found in it" }],
  "files_skipped_count": 1,
  "warnings": [],
  "suggested_config": { "sources": [{ "path": "/home/u/harness/sessions" }], "accounts": [] }
}
```

## Config

Sources and the accounts that claim their turns go in `config.json`:

```json
{
  "sources": [
    { "path": "~/.pi/agent/sessions", "name": "pi" }
  ],
  "accounts": [
    {
      "id": "rig",
      "provider": "local",
      "label": "Rig at home",
      "monthly_cost_usd": 25,
      "match": { "source": "pi", "provider": "home-server" }
    },
    {
      "id": "openrouter",
      "provider": "api",
      "label": "OpenRouter",
      "service": "openrouter",
      "billing_cycle": "pay_as_you_go"
    }
  ]
}
```

Here every turn in the pi logs whose provider field says `home-server` is counted under the rig, at no cost per turn. Every turn sent to `openrouter.ai`, or logged with provider `openrouter`, is counted under OpenRouter at the cost the log gives. Anything else in those logs is counted under **Unassigned usage** until an account claims it.

### A source

| Field | Meaning |
| --- | --- |
| `path` | A file, a folder (read recursively: `.jsonl`, `.ndjson`, `.json` and `.log` files), or a glob with `*` and `**`. `~` is your home folder. Required. |
| `name` | What `match.source` compares against. Defaults to the folder's own name, skipping generic names such as `sessions`, `logs`, `agent` or `history`: `~/.pi/agent/sessions` is named `pi`. |
| `counters` | `auto` (the default), `per_turn` or `cumulative`. See [Running totals](#running-totals). |
| `cost_unit` | The unit of a bare `cost` field when its name does not say: `usd` (the default), `cents`, `micros`, or `ignore` to never read a cost from this source. |
| `map` | Dotted paths for fields the detector cannot find. See [Naming fields by hand](#naming-fields-by-hand). |
| `enabled` | `false` stops reading the source. Turns already read stay. |

Files under a folder a built-in reader covers are never read by a source: `~/.claude/projects`, `~/.codex/sessions`, Antigravity's conversations folder, `~/.grok/sessions`, and the profile folders of your Claude, Codex and Grok accounts. Neither are drawdown's own config and data folders, apart from the inbox.

### An `api` or `local` account

| Field | Meaning |
| --- | --- |
| `provider` | `api` or `local`. |
| `service` | A service name: `openrouter`, `fireworks` and `venice` come with match rules (below); any other name matches turns whose provider field is that name. |
| `match` | One rule, or a list of rules. A turn is claimed when any rule matches. Replaces the service's rules. |
| `price_per_mtok` | `{"input": 0.6, "output": 2.2, "cache_read": 0.11, "cache_write": 0.6}`, US dollars per million tokens, used when a turn has no logged cost. A missing cache price is charged at the input price. `api` only. |
| `price_like` | A model name from drawdown's price table (`"claude-sonnet-4-5"`), used the same way. `api` only. |
| `billing_cycle` | `pay_as_you_go` for usage only; `monthly` or `annual` with `monthly_cost_usd` for a fee plus usage; `free` to show the usage without counting it as spent. |
| `monthly_cost_usd` | A fixed monthly cost. For a `local` account this is the only money it adds. |
| `api_key_env`, `fireworks_account_id`, `metrics_url`, `metrics_counters`, `low_balance_usd` | Ask the provider or the model server what it counted, and set that beside the logs. They change no turn's account. See [connectors.md](connectors.md). |

A rule has up to four fields, all of which must match:

| Field | Matches |
| --- | --- |
| `source` | The source's name (the inbox file's name for drop-in lines). Glob patterns with `*` and `?`. |
| `provider` | The provider field the log gives (`message.provider`, `provider`, `provider_name`, `vendor`, ...). Glob patterns. |
| `host` | The host of the base URL the log gives. `openrouter.ai` also matches `eu.openrouter.ai`; a port is ignored. |
| `model` | The model name. Glob patterns: `"accounts/fireworks/*"`, `"deepseek-*"`. |

Each field takes one string or a list. Matching ignores case. A rule with no fields matches nothing.

A turn goes to the first account in the config whose rules match it. The built-in service rules are:

| `service` | Matches |
| --- | --- |
| `openrouter` | provider `openrouter`, or host `openrouter.ai` |
| `fireworks` | provider `fireworks`, host `fireworks.ai`, or a model under `accounts/fireworks/` |
| `venice` | provider `venice`, or host `venice.ai` |

A turn no account claims is counted under **Unassigned usage** (`unassigned-usage`), which is shown while it has turns in the last 30 days and has no dollar figure. A disabled account still claims its turns; it is just not shown.

Turns stay in the ledger when you change the rules. The next reading moves them to the account the new rules give them, so an account added later picks up the history it matches.

## Dollars

Each turn of an `api` account gets one dollar figure. drawdown uses the first of these it has:

1. **The cost the log gives.** OpenRouter's `usage.cost`, pi's `usage.cost.total`, a proxy's `cost_usd`. A logged cost of zero is read as no figure: harnesses write zero for models they have no price for.
2. **The account's own price**: `price_per_mtok`, or `price_like`.
3. **drawdown's price table**, by model name (`src/pricing.rs`).
4. **No figure.** The turn is counted in tokens and adds no dollars.

The report says which: every usage figure of an `api` account carries a `cost` object with the dollars and turns from each step:

```json
"cost": {
  "logged_usd": 4.12, "logged_turns": 310,
  "configured_usd": 0.0, "configured_turns": 0,
  "list_usd": 0.37, "list_turns": 12,
  "unpriced_turns": 3
}
```

The same object is the projection's `usage_charges_basis` and each history month's `usage_charges`. A total that mixes logged costs with price-table figures says so in these counts.

A logged cost is read in US dollars unless its name says otherwise (`cost_cents`, `cost_micros`) or the source sets `cost_unit`. Venice's `cost: {"usd": ..., "diem": ...}` is read as the sum of the two. When an OpenRouter line has `is_byok: true`, the cost is `usage.cost` plus `cost_details.upstream_inference_cost` (what the upstream provider charged your own key).

`local` turns and unassigned turns never get a dollar figure. A local turn is your own hardware; an unassigned turn has no account to say what it costs.

### In the totals

- **Projected spend.** An `api` account's turns this month, scaled to the whole month, are added to the projected spend as usage charges (`projection.usage_charges_mtd_usd`, `usage_charges_projected_usd`), on top of any monthly fee. `billing_cycle: "free"` leaves them out.
- **Actual against API rates.** An `api` account's usage charges count as what you paid and as what the usage is worth at API rates, so they appear on both sides of that comparison.
- **History.** Each month of the ledger history has rows for `api`, `local` and `unassigned` beside the built-in providers. A month's `usage_charges` gives the basis for its `api` dollars.

## How a log is read

drawdown looks for the token counts by their shape, not by which tool wrote the log. A line is a JSON object (or a JSON array of them, or a whole JSON file); a line that starts with `data:`, or has text before its JSON, is read from the JSON on. Message text, tool definitions and arguments are never searched.

### Token counts

An object counts as usage when it holds an input count and an output count under names like these:

| Count | Names read |
| --- | --- |
| Input | `input_tokens`, `prompt_tokens`, `inputTokens`, `promptTokens`, `promptTokenCount`, `prompt_eval_count`, `tokens_in`, and `input` or `in` inside an object named for usage |
| Output | `output_tokens`, `completion_tokens`, `outputTokens`, `completionTokens`, `candidatesTokenCount`, `eval_count`, `tokens_out`, and `output` or `out` inside an object named for usage |
| Cache reads | `cache_read_input_tokens`, `cacheRead`, `cache_read_tokens`, `cached_tokens`, `cachedContentTokenCount`, `cached_input_tokens`, `prompt_cache_hit_tokens` |
| Cache writes | `cache_creation_input_tokens`, `cacheWrite`, `cache_write_tokens`, `cache_creation.ephemeral_5m_input_tokens` and `ephemeral_1h_input_tokens` |
| Reasoning | `reasoning_tokens`, `reasoning_output_tokens`, `thinking_tokens`, `thoughtsTokenCount`, `reasoning` |
| Total | `total_tokens`, `totalTokens`, `totalTokenCount` |

Counts nested one level down are read too: `prompt_tokens_details.cached_tokens`, `completion_tokens_details.reasoning_tokens`, `input_tokens_details`, `output_tokens_details`.

The ledger stores input without cache reads, and output with reasoning. Logs differ on both, so drawdown works out which convention a log uses:

- **Cache reads.** OpenAI-style counts (`prompt_tokens` with `cached_tokens`) include cache reads in the prompt count, as does Gemini's `promptTokenCount`; they are taken out. Anthropic-style counts (`input_tokens` beside `cache_read_input_tokens`) and pi's `input` beside `cacheRead` keep them apart.
- **Reasoning.** `reasoning_tokens` under `completion_tokens_details` is part of the completion count. Gemini's `thoughtsTokenCount` is apart from `candidatesTokenCount` and is added to output.
- **The logged total settles it.** When a line gives a total, drawdown checks which reading adds up to it and uses that one. The scan notes whether the total agrees.

### Time, model and the rest

Each of these is read from the usage object, then from the objects around it, then from a request object beside them (`request`, `params`, `metadata`):

| Field | Read from | When missing |
| --- | --- | --- |
| Time | `timestamp`, `time`, `ts`, `created_at`, `created`, `createTime`, ... (RFC 3339, or seconds or milliseconds since 1970) | the time of an earlier line, then the file's modified time |
| Model | `model`, `modelId`, `modelVersion`, `model_name`, ... | the model of the session's last counted turn, then `unknown` |
| Provider | `provider`, `provider_name`, `provider_id`, `vendor`, ... | the session's last destination (see below) |
| Host | `base_url`, `baseURL`, `url`, `endpoint`, `api_base`, ... | the session's last destination; an id starting `gen-` means OpenRouter |
| Session | `session_id`, `sessionId`, `conversation_id`, ... | the `id` of a session header line, then the file's name |
| Folder | `cwd`, `workdir`, `working_directory`, `project_path`, ... | the header line's folder |
| Id | `responseId`, `response_id`, `generation_id`, `message_id`, `request_id`, `id`, ... | a hash of the file and the line's position |
| Cost | `cost`, `total_cost`, `cost_usd`, `cost_cents`, `cost_micros`, ... | no logged cost |

Provider and host describe one destination, so they are only taken from an earlier line together, and only for a line that names neither of them and no model of its own other than the earlier one: a compaction request after the messages it compacts, say. A line that names one of them is read as it stands. A sub-run's turns carried inside a tool result belong to another run: what they name is not passed on to later lines.

### Running totals

Some logs write the session's running total instead of each turn's own counts. drawdown reads an object whose name says it is a running total (one containing `cumulative`, `running` or `accumulated`, or `total_token_usage` or `session_usage`) as one, and records each turn as the difference from the previous total in the same session. A total that goes down starts again from zero. A source's `counters` setting overrides the names: `per_turn` reads every usage object as one turn's counts, and `cumulative` reads every one as a running total.

### What is not counted

| Case | Why |
| --- | --- |
| Usage of zeros | A failed or aborted request. |
| Usage on a tool result or a user message | A tool's total over work it did. A sub-run's own assistant turns inside the tool result are counted, and the tool's total over them is not. |
| A running total beside the turn's own counts | Codex's `total_token_usage` next to `last_token_usage`: the turn's own counts are kept. |
| A total over the turns inside it | An object whose counts are the sum of usage objects nested inside it. |
| A run's total, beside the turns it adds up | A `result` or `summary` line at the end of a run. Kept when the log has no per-turn counts. |
| The same turn again | A streamed response logged in parts or repeated: merged under its id, keeping the largest counts. |
| Counts that are not whole numbers, or over 100 million tokens of one kind | Not usage. |

### Naming fields by hand

When the detector cannot find a count, or finds the wrong one, a source's `map` names it with a dotted path from the top of the line (a number steps into a list: `choices.0.usage.prompt_tokens`):

```json
{
  "path": "/home/u/proxy/requests.jsonl",
  "map": {
    "input": "stats.in",
    "output": "stats.out",
    "time": "when",
    "model": "engine",
    "host": "upstream"
  }
}
```

The fields are `input`, `output`, `cache_read`, `cache_write`, `reasoning`, `total`, `time`, `model`, `session`, `cwd`, `id`, `cost`, `provider` and `host`. Counts named in a map are read as given: input without cache reads, output with reasoning. The scan marks each mapped field `(from map)`, and an unknown field name is reported as a warning.

## Counting each turn once

| Risk | How drawdown prevents it | Test |
| --- | --- | --- |
| The same turn logged twice in one file (streaming chunks, retries) | Merged under its id, keeping the largest count of each kind. | `openai_chat_completions_with_cache_reasoning_and_streaming_copies` |
| The same turn in two files or two sources | An id that names one response everywhere (`chatcmpl-`, `msg_`, `gen-`, `resp_`, `req_`, or 16 characters or more) is one key across every source. | `the_ledger_counts_each_turn_once_and_routes_it` |
| Running totals summed as if they were turns | Differences per session, or the total dropped when the turn's own counts are beside it. | `running_totals_are_dropped_or_turned_into_differences` |
| A tool's total counted beside the sub-run turns it adds up | Usage under a tool result is skipped unless it is an assistant message's own. | `a_session_log_with_headers_tool_results_and_compactions` |
| A log that a built-in reader also covers | Source files under a built-in folder are never listed. A turn whose key a built-in reader has already stored is skipped; one stored by a source first is removed when a built-in reader stores it later. | `a_turn_a_built_in_reader_counts_is_not_counted_again` |
| A file read again from the start | Each file's offset and state are kept; a file that shrank or was replaced is read again, and the turns read from it before are replaced, not added. | `a_file_read_in_parts_gives_what_it_gives_read_whole` |
| Turns counted under two accounts | Each turn has one destination, and the first matching account claims it. Changing the rules moves stored turns. | `routing_by_service_match_rules_and_config_order` |

An id shorter than 16 characters with no known prefix (`"req-1"`, a node id) names a turn only within its file, since such ids repeat across logs. A copy of a log under another name counts those turns again; turns with long ids are still counted once.

## Dropping usage in by hand

Any program can report usage without writing its own log format: append lines in the drop-in format to a file in the inbox, `~/.local/share/drawdown/inbox/`. Every reading reads every file there, with no config entry. The source name match rules see is the file's name without `.jsonl`.

```json
{"time":"2026-12-10T10:00:00Z","model":"vendor/model-x","input_tokens":1000,"output_tokens":200,"cache_read_tokens":4000,"cost_usd":0.0123,"base_url":"https://openrouter.ai/api/v1","id":"gen-1765000000-abcdefghij"}
```

| Field | Meaning |
| --- | --- |
| `time` | RFC 3339, or seconds or milliseconds since 1970. Required. |
| `model` | Required. |
| `input_tokens` | Input **not** read from cache. Required. |
| `output_tokens` | Output, reasoning included. Required. |
| `cache_read_tokens`, `cache_write_tokens` | Optional. |
| `reasoning_tokens` | Optional; part of `output_tokens`, so never more than it. |
| `cost_usd` | What the turn cost in US dollars, if known. |
| `provider`, `base_url` | Where the turn went, for match rules. |
| `session`, `cwd` | For sessions and projects. |
| `id` | A key that names the turn, so a line sent twice counts once. |

`drawdown ingest usage [--source NAME]` reads such lines from standard input, checks every one, and appends them to `inbox/NAME.jsonl` (`inbox/usage.jsonl` by default). If any line is unusable, nothing is written and each problem is listed by line number. Fields outside the format, such as a prompt, are dropped and named in the output. `--json` prints:

```json
{ "added": 2, "file": "/home/u/.local/share/drawdown/inbox/usage.jsonl", "ignored_fields": ["prompt"] }
```

## In the report

- `sources`: one entry per source read: `name`, `path`, `files`, `files_read` and `turns_added` at this reading, and when there are any, `turns_rerouted`, `files_not_logs`, `files_read_by_another_source`, `skipped` (reason to count) and `warnings`.
- Each `api` or `local` account appears in `accounts` with `auth_status: "local_only"`, its usage, and the `cost` basis on each `api` usage figure.
- `totals.token_spend.daily_30d[]` has `api_tokens`, `api_usd` and `local_tokens` beside the built-in providers.
- `totals.projection` has `usage_charges_mtd_usd`, `usage_charges_projected_usd` and `usage_charges_basis`.
- `ledger.by_month[].by_provider[]` has `api`, `local` and `unassigned` rows; `ledger.by_month[].usage_charges` is the basis of that month's `api` dollars.

## What is stored

For each turn the ledger stores what it stores for the built-in providers: a key, the time, model, token counts, session id and working directory. From a raw source it also stores the cost the log gave, if any, and the turn's destination (provider and host). It never stores message text, prompts, tool output or anything else on the line. Raw sources are read through the ledger only: with `DRAWDOWN_NO_LEDGER=1`, they are not read and their accounts say so.

drawdown makes no network request for any of this. A source is a file on this machine. The connectors in [connectors.md](connectors.md), which you set up per account, are the only requests: they ask a provider or a model server for its own figures and claim no turns.

## What the services document

Checked against each service's public API documentation on 10 December 2026.

**OpenRouter.**
- Confirmed in the docs:
  - The base URL is `https://openrouter.ai/api/v1`.
  - Model ids are `author/slug`, with variants such as `:free` and `:nitro`, and router ids such as `openrouter/auto`. The response's `model` is the model that served the request.
  - Every response carries `usage` with `prompt_tokens`, `completion_tokens`, `total_tokens`, `cost`, `is_byok`, `prompt_tokens_details` (`cached_tokens`, `cache_write_tokens`, `audio_tokens`), `completion_tokens_details.reasoning_tokens` and `cost_details.upstream_inference_cost`.
  - Reasoning tokens are part of `completion_tokens`.
  - A streamed response sends usage once, in its last chunk.
  - Generation ids start with `gen-`.
- Not stated, inferred:
  - `cost` is in credits; the docs give US dollars as the base currency but do not say one credit is one dollar.
  - `cached_tokens` are inside `prompt_tokens`. drawdown checks this against the total on each line.
  - With your own key, `cost` holds OpenRouter's fee and `upstream_inference_cost` the provider's charge, so drawdown adds them.

**Fireworks.**
- Confirmed in the docs:
  - The base URL is `https://api.fireworks.ai/inference/v1`.
  - Model ids are `accounts/<account>/models/<model>`, and deployments are `accounts/<account>/deployments/<id>`.
  - `usage` has `prompt_tokens`, `completion_tokens`, `total_tokens`, `prompt_tokens_details.cached_tokens` and `completion_tokens_details.reasoning_tokens`.
  - Responses carry no cost, in the body or the headers.
  - Prices are US dollars per million tokens.
- Not stated: whether cached tokens are inside `prompt_tokens`, and whether reasoning is inside `completion_tokens`. drawdown reads them like OpenAI's and checks against the total. Set `price_per_mtok` on a Fireworks account to get dollars for models drawdown's price table does not know.

**Venice.**
- Confirmed in the docs:
  - The base URL is `https://api.venice.ai/api/v1`.
  - Model ids are slugs such as `zai-org-glm-5-1`.
  - `usage` has `prompt_tokens`, `completion_tokens`, `total_tokens`, `prompt_tokens_details` (`cached_tokens`, `cache_creation_input_tokens`, `cache_write_tokens`) and `completion_tokens_details.reasoning_tokens`.
  - Responses carry a `cost` object with `usd` and `diem` beside `usage`.
- Not stated, inferred:
  - The turn's cost is `usd` plus `diem`, a diem being worth a dollar.
  - Whether cached and cache-write tokens are inside `prompt_tokens`, and whether reasoning is inside output.

## Not yet

Turns come only from log files. The connectors ([connectors.md](connectors.md)) report a provider's or a server's totals beside the logs, but they add no turns: a provider's usage API that listed requests one by one could fill the ledger for usage that was never logged, and none of the three is read that way.
