# Connectors: what providers and model servers report

drawdown counts an `api` or `local` account's usage from logs (see [sources.md](sources.md)). A
connector sets beside those figures what the other side counted: the credit balance and spend a
provider reports for your API key, or the tokens a model server says it served. The difference is
usage your logs do not account for: a script that does not log, a second machine, a key shared
with someone else.

Each account with a connector gets a `reported` object in the report (below). Nothing is asked
unless you configure it, and connectors are the only requests drawdown's own code sends beyond
this machine (see [What leaves your machine](data.md#what-leaves-your-machine)).

## Config

These fields go on an `api` or `local` account in `config.json`, beside `service`, `match` and
the prices:

| Field | Meaning |
| --- | --- |
| `api_key_env` | The **name** of an environment variable that holds the provider's API key, such as `"OPENROUTER_API_KEY"`. Never the key itself. With `service` set to `openrouter`, `fireworks` or `venice`, drawdown asks that provider for its figures. `api` accounts only. |
| `fireworks_account_id` | Fireworks only: your Fireworks account id, which its billing summary is asked for. |
| `metrics_url` | A model server's Prometheus metrics, such as `http://my-server:8000/metrics` (vLLM, Flare, llama.cpp started with `--metrics`). `api` or `local` accounts. |
| `metrics_counters` | For a server drawdown does not know: `{"prompt": ["my_prompt_tokens_total"], "generated": ["my_generated_tokens_total"], "prompt_includes_cache_reads": false}`. Each list is summed. |
| `low_balance_usd` | Raise a `low_balance` alert once when the provider's reported balance falls below this many dollars. Absent: never. |

```json
{
  "id": "api-openrouter", "provider": "api", "label": "OpenRouter",
  "billing_cycle": "pay_as_you_go", "service": "openrouter",
  "api_key_env": "OPENROUTER_API_KEY", "low_balance_usd": 10
},
{
  "id": "local-rig", "provider": "local", "label": "Rig at home",
  "match": {"provider": "rig"}, "metrics_url": "http://my-server:8000/metrics"
}
```

These fields do not change which turns an account claims, so adding them moves no stored turn.

## The key

- drawdown reads the key from the variable `api_key_env` names, at the moment of the request, and
  from nowhere else. It does not look for keys in files, shell profiles or keychains.
- It gives the key to the system `curl` inside curl's configuration on its standard input
  (`curl -q -K -`). Those three are the only arguments curl gets, so the key is never in a process
  argument that other programs on the machine can list. curl is started without the variable that
  holds the key.
- The key is never written to a file, a log, an error or the report. `connectors.json` keeps the
  variable's name, not its value. An error never repeats what the provider sent back (the one
  exception is a currency code, cut to 8 letters and digits), so a server that echoes the key in
  an error body cannot put it in the report. As a last guard, any error or warning that contains
  the key is replaced with "The request to OpenRouter failed." before it reaches the report.
- If `api_key_env` holds something that is not a variable's name (a key pasted in by mistake), it
  is not looked up, not sent, and left out of the report.
- Requests to providers go over https only, and a redirect is not followed.

## When drawdown asks

- **A provider**: at most once every 10 minutes per account. In between, readings use the last
  answer, kept in `connectors.json` in the data folder, and `fetched_at` says when it was given. A
  new calendar month (UTC), or a change of `service`, `api_key_env` or `fireworks_account_id`,
  asks again at once. Nothing is asked, and nothing is kept, when the variable is not set.
- **A metrics URL**: at every reading.
- Each request has a time limit: 10 seconds for a provider, 5 for a metrics URL. Requests run
  while the subscriptions are being read, so a slow answer adds little to a reading, and nothing
  that goes wrong fails a reading: it becomes `reported.error` (below).

## OpenRouter

Checked against OpenRouter's API documentation on 10 December 2026:

- [Get current API key](https://openrouter.ai/docs/api/api-reference/api-keys/get-current-key):
  `GET https://openrouter.ai/api/v1/key`, bearer key. Under `data`: `usage_monthly`, "OpenRouter
  credit usage (in USD) for the current UTC month"; `usage`, the same "for the API key" over all
  time; `byok_usage_monthly`, "external BYOK usage (in USD) for current UTC month"; `limit` and
  `limit_remaining`, the key's own spending limit in USD; `is_management_key` (and
  `is_provisioning_key`, marked deprecated, with the same description).
- [Get credits](https://openrouter.ai/docs/api/api-reference/credits/get-credits):
  `GET https://openrouter.ai/api/v1/credits`, "total credits purchased and used for the
  authenticated user": `data.total_credits` and `data.total_usage`. It needs a management key;
  any other key gets HTTP 403 "Only management keys can perform this operation".
- [API rate limits](https://openrouter.ai/docs/api/reference/limits): `limit_remaining` is the
  remaining credit "for the key"; the account's balance is "your available credits across the
  account".

What drawdown does:

- **An ordinary key**: `/api/v1/key`, then `/api/v1/credits`. `spend_usd` is `usage_monthly`, with
  `spend_period` `month` from the 1st of this UTC month. The reference says `/credits` needs a
  management key, but on 10 December 2026 it answered an ordinary key with the account's totals,
  so drawdown asks: when it answers, `balance_usd` is `total_credits` minus `total_usage`; when it
  refuses, there is no `balance_usd` and no error. The key's own spending limit
  (`limit_remaining`) is never reported as a balance.
- **A management key** (`is_management_key` or `is_provisioning_key` true): `/api/v1/key`, then
  `/api/v1/credits`. `balance_usd` is `total_credits` minus `total_usage`, and `spend_usd` is
  `total_usage` with `spend_period` `lifetime` and no `spend_since`. A management key cannot run
  models, so its own monthly usage says nothing about the account.
- Not stated, inferred: that the balance is `total_credits` minus `total_usage` (the page defines
  the two totals, "total credits purchased" and "total credits used", only), and that a credit is a
  US dollar on `/credits` (the `/key` reference says its figures are in USD).
- `spend_usd` is what OpenRouter charged in credits for this key. BYOK requests, which your own
  provider key pays for, are in `byok_usage_monthly` and are left out. drawdown's logs count a BYOK
  turn at its whole cost (see sources.md), so with BYOK in use `logs_usd` can exceed `spend_usd`.
- With several OpenRouter keys, an ordinary key reports its own usage only. A management key
  reports the account's.

## Fireworks

Checked against Fireworks' documentation on 10 December 2026:

- [Get billing summary](https://docs.fireworks.ai/api-reference/get-billing-summary):
  `GET https://api.fireworks.ai/v1/accounts/{account_id}/billing/summary?startTime=…&endTime=…`,
  bearer key. "Costs are aggregated daily. Only the date portion (YYYY-MM-DD) is used"; "costs
  for the end date are NOT included". The answer is `lineItems[]`, each with `totalCost` as `{currencyCode, units,
  nanos}` (whole units as an int64 string, and billionths). There is no total field.
- [Exporting usage and costs](https://docs.fireworks.ai/accounts/exporting-usage-and-costs): "Any
  key on the target account works." Responses "are cached for several minutes". "Rated costs …
  can lag live traffic by a day or more." For Enterprise accounts, rated costs "include usage paid
  for with credits";
  "credit grants and purchases are reported separately"; line items "may differ from the final
  invoice once credits or adjustments are applied". The command-line tool's day boundary "defaults
  to UTC".

What drawdown does: one request from the 1st of this UTC month to the start of tomorrow (UTC),
so today is included. `spend_usd` is the sum of the line items' `totalCost`, with `spend_period`
`month`. A cost in another currency is an error, not a conversion.

Not offered: Fireworks documents no way to read a credit balance, so `balance_usd` is always
absent and `low_balance_usd` does nothing on a Fireworks account. The API reference does not say
which time zone the billing summary's days are in; drawdown asks with UTC dates, as the examples
and the command-line tool do.

## Venice

Checked against Venice's documentation on 10 December 2026:

- [Rate limits and balances](https://docs.venice.ai/api-reference/endpoint/api_keys/rate_limits):
  `GET https://api.venice.ai/api/v1/api_keys/rate_limits`, bearer key. `data.balances.USD` ("the
  USD balance of the key"), `data.balances.DIEM`, `data.balances.BUNDLED_CREDITS` ("remaining
  bundled credit balance, denominated in USD").
- [DIEM and VVV](https://docs.venice.ai/overview/vvv-diem): rate limits and balances can be read
  "with any API key, including an Inference key", while the billing balance endpoint "requires an
  Admin API key". A staked DIEM grants "$1 per day of Venice credit", and the allowance "refreshes
  at 00:00 UTC". "Each balance is worth one dollar per unit." Keys spend "DIEM, then earned
  credits, then bundled credits, then USD".
- [Usage history](https://docs.venice.ai/api-reference/endpoint/billing/usage-history):
  `GET https://api.venice.ai/api/v1/billing/usage-history`, in beta. `startTimestamp` (inclusive,
  UTC, first page only), `pageSize` (10 to 1,000), then `cursor`, which "carries the filters of
  the walk it continues, so no filter parameters may be sent alongside it"; `nextCursor` null on
  the last page; entries in "ascending timestamp order". Each entry has `amount`, `apiKeyId` (null
  "when the entry was not charged to an API key": web-app use, and entries such as credit
  purchases), `currency` (`USD`, `DIEM`, `BUNDLED_CREDITS`, `EARNED_CREDITS`), `sku`, `timestamp`,
  `units`, `inferenceDetails`. The page does not say which key types may call it, nor the sign of
  `amount`; its example shows charges as negative amounts.
- The older `GET /billing/usage` answers HTTP 410 and is not used.

What drawdown does:

- `balance_usd` is `USD` plus `BUNDLED_CREDITS`. DIEM is left out: it is a daily allowance that
  resets, not credit left.
- `spend_usd` is this UTC month's charges to API keys from the usage history: every entry with an
  `apiKeyId`, in any currency at a dollar a unit, its `amount` with the sign turned. That is how
  drawdown already reads a logged Venice cost (`usd` plus `diem`), so the two sides compare. Pages
  are read forward from where the last refresh stopped (`connectors.json` keeps the time of the
  last entry read and a fingerprint of the entries at that time, never a key), at most 10 pages of
  1,000 per refresh; until the month is read to its end, spend is left out and a warning says so.
- If the usage history cannot be read (an Inference key it refuses, say), the balance stands,
  spend is left out, and the account's `warnings` say why.
- Inferred: that charges are negative amounts, from the example. If a month's entries add up the
  other way, spend is left out with a warning rather than reported as zero. An entry that Venice
  adds later with a time before the last one read is not counted.

## Model servers

A `metrics_url` is read at every reading: one GET with no credentials, the Prometheus text summed
by counter name over all its label sets.

| Server | Prompt counter | Generated counter | Prompt count includes cache reads |
| --- | --- | --- | --- |
| vLLM | `vllm:prompt_tokens_total` (or `vllm:prompt_tokens`) | `vllm:generation_tokens_total` (or `vllm:generation_tokens`) | yes |
| Flare | `flare_prefill_tokens_total` | `flare_generated_tokens_total` | no |
| llama.cpp | `llamacpp:prompt_tokens_total` | `llamacpp:tokens_predicted_total` | no |

Sources, checked on 10 December 2026:

- vLLM: [metrics](https://docs.vllm.ai/en/latest/usage/metrics.html) and
  [metrics design](https://docs.vllm.ai/en/latest/design/metrics.html) list
  `vllm:prompt_tokens_total`, "Total number of prompt tokens processed", and
  `vllm:generation_tokens_total`; counters "generally reset to zero when the vLLM instance
  restarts". The docs do not say whether the prompt count includes prefix-cache hits; vLLM's
  [`stats.py`](https://github.com/vllm-project/vllm/blob/main/vllm/v1/metrics/stats.py) adds
  each prefill's whole prompt to it, cached tokens included ("computed + local_cache_hit +
  external_kv_transfer = total").
- llama.cpp: the [server README](https://github.com/ggml-org/llama.cpp/blob/master/tools/server/README.md)
  (metrics need `--metrics`; it lists `llamacpp:prompt_tokens_total` as "Number of prompt tokens
  processed"), and the help text in the server's source,
  [`server-context.cpp`](https://github.com/ggml-org/llama.cpp/blob/master/tools/server/server-context.cpp):
  "Number of prompt tokens processed, excluding cached tokens", beside
  `prompt_tokens_cached_total`, "Number of prompt tokens reused from the cache".
- Flare publishes no documentation drawdown could find; its `/metrics` help text says
  `flare_prefill_tokens_total` counts "prompt tokens consumed by successful completed prefill work,
  excluding padding and prefix reuse" and `flare_generated_tokens_total` "committed generated
  tokens, including host-forced tokens, EOS and tokens subsequently withheld by text stops".

**What is compared.** `served_tokens` is prompt plus generated tokens as the server counts them.
`logs_tokens` is the account's turns over the same span counted the same way: input, cache
writes and output, plus cache reads only for a server whose prompt count includes them (vLLM, or
`prompt_includes_cache_reads: true`). A cache read is a prompt token the server did not compute
again, so a server that leaves prefix reuse out of its count is compared with logs that leave
cache reads out. Two differences remain, so expect a small gap even when every request is logged:
a server may count tokens a client never sees (Flare counts EOS and tokens withheld by stop
strings), and it counts failed requests' prefill only if it says so.

**The span.** Counters count from the server's start. When the server says when it started
(`process_start_time_seconds`, the Prometheus convention, or Flare's `flare_uptime_seconds`,
"seconds since the HTTP listener started"), `served_since` is that moment and the whole count is
used. Otherwise `served_since` is drawdown's first reading of the URL and only what is added
from then on counts. `logs_tokens` covers `served_since` to `fetched_at`.

**Restarts.** Each reading's counters are kept in `connectors.json`. A counter lower than at the
last reading, or a start time later than the last reading, means the server restarted: what it had
counted is kept and the new count is added to it, so `served_tokens` keeps growing and
`served_since` stays put. Tokens served between the last reading before a restart and the restart
itself are not seen. A different URL or other counters start the count afresh.

## In the report

On each `api` or `local` account with a provider connector or a metrics URL:

```json
"reported": {
  "source": "openrouter",
  "fetched_at": "2026-12-10T18:00:00Z",
  "balance_usd": 41.27,
  "spend_usd": 58.73,
  "spend_period": "month",
  "spend_since": "2026-12-01",
  "logs_usd": 55.10,
  "unattributed_usd": 3.63
}
```

| Field | Meaning |
| --- | --- |
| `source` | `openrouter`, `fireworks`, `venice`, or `metrics` for an account with only a metrics URL. |
| `fetched_at` | When the provider or the server was asked (UTC, whole seconds). |
| `error` | Why nothing could be read, in one sentence. When present, only `source` and `fetched_at` are beside it. |
| `balance_usd` | Credit left with the provider, when it says. |
| `spend_usd` | What the provider says was spent in the period. |
| `spend_period` | `month` (this calendar month, UTC) or `lifetime`. (`since` is reserved for a figure from a given day.) |
| `spend_since` | The first day the spend covers. Absent for `lifetime`. |
| `logs_usd` | What the account's turns in drawdown's logs add up to over the same period: from `spend_since` (00:00 UTC), or from the first turn for `lifetime`, to `fetched_at`. Dollars as drawdown gives them everywhere: the logged cost, else the account's price, else the price table. Turns with none of these are left out, and a warning says how many. |
| `unattributed_usd` | `spend_usd` minus `logs_usd`, never below zero. |
| `served_tokens`, `served_since` | Metrics: tokens the server counted since that moment. |
| `logs_tokens` | What the logs account for over the same span, counted the way the server counts. |
| `unattributed_tokens` | `served_tokens` minus `logs_tokens`, never below zero. |

Every field but `source` and `fetched_at` is absent when unknown. An account with both a provider
connector and a metrics URL has the provider's `source`, and the metrics fields beside the
provider's; a metrics error on such an account becomes a warning, and while the provider's answer
is an error the metrics fields are left out too (nothing stands beside an error), though the
server's counts are still kept for the next reading. The logs' side is absent when
the ledger is off (`DRAWDOWN_NO_LEDGER`).

Also:

- `totals.projection.usage_charges_reported_usd`: this month's usage charges by the providers' own
  figures: the sum of `spend_usd` over the `api` accounts that ask their provider (and are not on
  a `free` billing cycle), present only when every one of them reported a figure for this calendar
  month (UTC). An OpenRouter management key reports lifetime spend, so with one, it is absent.
  The rest of the projection counts the local month; in the hours where the two months differ
  (just after the 1st begins in one and not the other) the providers' figure is for the UTC one.
- An alert of kind `low_balance` when a reported balance falls below the account's
  `low_balance_usd`: once, and again only after the balance has been at or above the line. A
  balance already below the line when first seen is announced. It can be turned off with
  `"low_balance": false` in the `alerts` section.
- The terminal summary shows a `Reported:` line under the account.

## Errors

Each failure is one of these sentences, with the provider's name, the variable's name, a path
without its query, or curl's own words filled in:

- `api_key_env must be the name of an environment variable (letters, digits and underscores), not a key, so OpenRouter was not asked.`
- `The environment variable OPENROUTER_API_KEY that api_key_env names is not set, so OpenRouter was not asked.`
- `The value of OPENROUTER_API_KEY cannot be sent in an HTTP header (it has a line break or another control character), so OpenRouter was not asked.`
- `Fireworks needs your account id in fireworks_account_id to read its billing summary, so it was not asked.`
- `fireworks_account_id must be a Fireworks account id (letters, digits, hyphens and underscores), so Fireworks was not asked.`
- `Fireworks says the account is suspended (a spending limit reached or an invoice unpaid, it says), so it gave nothing at /v1/accounts/my-account/billing/summary.` (HTTP 412 with the word "suspended" in the answer.)
- `drawdown asks OpenRouter with the system curl, and none was found on PATH.`
- `drawdown could not start curl to ask OpenRouter.`
- `OpenRouter did not answer within 10 seconds.`
- `Could not reach OpenRouter (Could not resolve host: openrouter.ai).`
- `curl could not finish the request to OpenRouter (…).`
- `OpenRouter refused the key in OPENROUTER_API_KEY (HTTP 401) at /api/v1/key.`
- `OpenRouter answered HTTP 500 at /api/v1/key.`
- `OpenRouter's answer from /api/v1/key was not JSON.`
- `OpenRouter's answer from /api/v1/key has no data.usage_monthly.`
- `OpenRouter's answer from /api/v1/credits has no data.total_credits and data.total_usage.`
- `Fireworks' billing summary has costs in EUR, and drawdown reads only US dollars.`
- `Venice's answer from /api/v1/api_keys/rate_limits has no data.balances.USD.`
- `metrics_url must be an http or https address, such as http://my-server:8000/metrics.`
- `The server at my-server:8000 did not answer within 5 seconds.`
- `The server at my-server:8000 answered HTTP 503 instead of its metrics.`
- `The metrics at my-server:8000 have none of the token counters drawdown knows (vLLM's, Flare's or llama.cpp's); name yours in metrics_counters.`
- `The metrics at my-server:8000 have no counter named my_prompt_tokens_total.`

Nothing is kept for 10 minutes unless a request went out, so a variable set after a failed
reading is used at the next one.

## Files

`connectors.json` in the data folder: each provider's last answer (figures or error, and when),
a fingerprint of what was asked (service, variable name, account id), each metrics URL's last
counters and how many tokens earlier runs of the server counted, and how far Venice's usage
history has been read. No key, and no response body. Deleting it makes the next reading ask every
provider again and start every metrics count afresh.

## Trying it without a provider

`DRAWDOWN_CONNECTOR_STAND_IN=http://127.0.0.1:<port>` sends every provider request to a server on
this machine instead, with the same paths, so a connector can be tried against a stand-in that
answers like the documentation's examples. Only `127.0.0.1`, `localhost` and `[::1]` are accepted;
anything else is ignored and requests go to the provider. The tests in `src/connectors.rs` do this,
and check that a planted key reaches the stand-in in the `Authorization` header and appears in no
curl argument, no file drawdown writes, no error and no part of the report.

## What has been tried for real

On 10 December 2026, with one ordinary key for each provider:

- **OpenRouter**: `/api/v1/key` answered as documented. `/api/v1/credits` answered the ordinary
  key too (the reference says it needs a management key). `/api/v1/activity`, which is not used,
  answered HTTP 403: "Only management keys can fetch activity".
- **Fireworks**: the billing summary answered HTTP 412 for a suspended account. A successful
  answer has not been seen, and the time zone of its billing days is still unknown.
- **Venice**: `rate_limits` answered an Inference key with its balances. The usage history
  answered HTTP 401, "Admin API key required", so spend needs an Admin key; a successful history
  answer, and the sign of `amount` in it, have not been seen.
