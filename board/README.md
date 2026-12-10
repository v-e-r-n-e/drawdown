# drawdown record board

The public record board that `drawdown share` sends personal bests to. It is a Cloudflare Worker
with a D1 database. It has no runtime dependencies and no build step. It serves the JSON API and
the pages, `/`, `/e/<event>` and `/h/<handle>`, which are rendered on the server.

Entries are self-reported. The board refuses values that cannot be true, but it cannot tell a true
value from a false one that looks plausible. The page says so plainly.

```
board/
  worker.js        the Worker entry: createApp() from src/app.js
  wrangler.jsonc   placeholder name, no routes, D1 binding DB, fonts through the ASSETS binding
  schema.sql       the D1 schema (safe to run more than once)
  src/
    app.js         routing, the API, admin actions, caching, response headers
    events.js      the ten events and their bounds
    validate.js    body shape (400s) and per-entry rules (rejections)
    auth.js        tokens: made, hashed, compared in constant time; the admin token
    ratelimit.js   per-client limits keyed by a salted daily hash, never an address
    store.js       every SQL statement
    page.js        the pages
    format.js      how values and dates read, and HTML escaping
    assets.js      the stylesheet and the two small scripts, served from the Worker
  dev/
    server.js      the same handler behind node:http, node:sqlite standing in for D1
    d1.js          the D1 stand-in (prepare/bind/first/all/run/batch)
    seed.js        invented entrants for looking at the page
  tests/           node --test, no network
```

The fonts are not copied into `board/`. They are read from the repository's own `src/fonts/`,
through the Workers static-assets binding locally and on Cloudflare.

## The API

Every response is JSON. Errors have the form `{"ok":false,"error":"<code>","message":"<sentence>"}`.

### `POST /api/submit`

```
curl -X POST https://board.example.com/api/submit \
  -H 'Content-Type: application/json' \
  -d '{"v":1,"handle":"mat-cutter","client":"drawdown/0.1.0","entries":[
        {"event":"output_day","value":18234567,"start":"2026-11-14","end":"2026-11-14",
         "class":null,"providers":["claude","codex"],"turns":5123},
        {"event":"return_month","value":17.84,"start":"2026-10-01","end":"2026-10-31",
         "class":"over-200","providers":["claude"],"turns":3100},
        {"event":"output_week","value":5,"start":"2026-11-08","end":"2026-11-10",
         "class":null,"providers":["claude"],"turns":1}]}'
```

The first submit for a free handle claims it. The response carries the token. This is the only
time the token is ever sent; the board keeps only its SHA-256 hash:

```json
{"ok":true,"handle":"mat-cutter","token":"ddb_2uipn9Lfbjhzmt7wt_RpFgCFDBDb14E-BZYSO8Jppa0",
 "accepted":[{"event":"output_day","class":null,"value":18234567,"best":18234567,"rank":2,"improved":true},
             {"event":"return_month","class":"over-200","value":17.84,"best":17.84,"rank":7,"improved":true}],
 "rejected":[{"event":"output_week","class":null,"reason":"period","message":"A seven-day record ends six days after it starts."}]}
```

Every later submit for the handle needs the token:

```
curl -X POST https://board.example.com/api/submit -H 'Content-Type: application/json' \
  -H 'Authorization: Bearer ddb_…' -d '{"v":1,"handle":"mat-cutter",…}'
```

```json
{"ok":true,"handle":"mat-cutter","accepted":[{"event":"output_day","class":null,"value":19000000,"best":19000000,"rank":1,"improved":true}],"rejected":[]}
```

| Status | `error` | When |
|---|---|---|
| 200 | | At least one entry was accepted. `accepted` and `rejected` list every entry sent. |
| 400 | the field, e.g. `handle`, `v`, `entries`, `entries[2].value`, or an unknown key | The body is malformed. Nothing is stored. |
| 400 | `entries` | Every entry was rejected. The response includes `rejected`; nothing is stored and a free handle stays free. |
| 400 | `body` | The body is not JSON, or not valid UTF-8. |
| 401 | `handle_taken` | The handle is claimed and the request does not carry its token. Also returned when a claim loses a race. |
| 409 | `handle_gone` | The handle was deleted while the request was being written. |
| 413 | `too_large` | The body is over 8 KB. |
| 415 | `content_type` | The body is not sent as `application/json`. |
| 429 | `rate_limited` | Too many requests from this client. Includes `retry_after` and a `Retry-After` header. |
| 503 | `no_new_handles` | The day's or the board's cap on new handles has been reached. Existing handles still submit. |

The fields of an accepted entry:

- `value` is what was sent, rounded to 0.01 for dollars, returns and percentages.
- `best` is the handle's best in that event after this submit.
- `rank` is the standard competition rank of `best`: one more than the number of entries that are strictly better.
- `improved` says whether this value replaced the stored one.

A rejected entry has a `reason`. The reasons are `unknown_event`, `bad_class`, `duplicate`,
`bad_date`, `date_order`, `future_date`, `too_old`, `value`, `period`, `providers` and `turns`.

### `DELETE /api/handle/<handle>`

```
curl -X DELETE https://board.example.com/api/handle/mat-cutter -H 'Authorization: Bearer ddb_…'
```

```json
{"ok":true,"handle":"mat-cutter","deleted":true}
```

This removes the handle and every entry under it, and the handle becomes free to claim again. A
handle that does not exist returns 404 `not_found`. A missing or wrong token returns 401
`unauthorized`.

### `GET /api/board` and `GET /api/board?event=<id>`

Each event lists its top 50. `return_month` lists the top 50 of each class, one class after
another, and each row's `rank` is its rank within its class. An unknown `event` returns 400 `event`.

```json
{"events":[{"id":"output_day","title":"Most output in a day","unit":"tokens"}, …,
           {"id":"return_month","title":"Best return on a plan","unit":"ratio","classes":["to-20","to-100","to-200","over-200"]}, …],
 "records":{"output_day":[{"rank":1,"handle":"mat-cutter","value":19000000,"start":"2026-11-20","end":"2026-11-20",
                           "class":null,"submitted_at":"2026-12-10T19:44:04Z","verified":false}, …], …}}
```

Equal values share a rank, and the page marks them `=4`. The order among equals is:

1. the record whose period ended first;
2. then the entry that was sent first;
3. then the handle, alphabetically.

### `GET /api/handle/<handle>`

```json
{"handle":"mat-cutter","created_at":"2026-12-10T19:44:04Z",
 "entries":[{"event":"output_day","class":null,"value":19000000,"start":"2026-11-20","end":"2026-11-20",
             "providers":["claude"],"turns":6000,"rank":1,"submitted_at":"2026-12-10T19:44:04Z","verified":false}, …]}
```

Public reads (`GET`) are sent with `Cache-Control: public, max-age=30` and
`Access-Control-Allow-Origin: *`. On Cloudflare they are also held in the edge cache for 30
seconds. The cache key is rebuilt from only the parts of the URL that matter, so junk query
strings cannot be used to bypass the cache.

### Events

| id | Value | Period | Providers counted |
|---|---|---|---|
| `output_day` | output tokens, whole | one local day: start = end | claude, codex, agy, api |
| `output_week` | output tokens, whole | seven days: end = start + 6 | claude, codex, agy, api |
| `output_month` | output tokens, whole | one calendar month: starts on the 1st, ends in the same month (a month in progress may give its last day as the end) | claude, codex, agy, api |
| `value_day` | US dollars, to the cent | one local day | claude, codex, agy, api |
| `session_output` | output tokens, whole | one session, at most 366 days | claude, codex, agy, api |
| `session_turns` | turns, whole | one session, at most 366 days | claude, codex, agy, api |
| `streak_days` | days, whole | the streak: end − start + 1 = value | claude, codex, agy, api |
| `return_month` | ratio, to 0.01 | a whole calendar month that has ended; class required | claude, codex, agy |
| `quota_used` | percent, to 0.01 | four closed weekly windows: 20 to 366 days from start to end | claude, codex, agy |
| `local_output_day` | output tokens, whole | one local day | local only |

`return_month` classes are `to-20`, `to-100`, `to-200` and `over-200`: the month's total
subscription spend, in dollars. Every other event takes `"class": null` (or no `class` field).

## Validation

**Shape.** A shape error is a 400 that names the field, and the whole request is refused.

- The body is a JSON object with exactly `v`, `handle`, `client` and `entries`. Any other key is refused by name.
- `v` is 1.
- `handle` matches `^[a-z0-9][a-z0-9_-]{2,23}$`. It is not on the reserved list in `src/validate.js`, which covers names such as `admin`, `drawdown`, `official`, `verified` and `support`. It does not start with `drawdown`, `admin` or `official`, and an admin has not blocked it.
- `client` is 1 to 64 printable ASCII characters. It is stored for moderation and never shown.
- `entries` holds 1 to 32 objects. Each has exactly `event`, `value`, `start`, `end`, `providers` and `turns`, plus an optional `class`, with the right types.

**Each entry.** These rules run in this order, and an entry that fails one is listed in `rejected`:

1. The event is known. The class is a known class of `return_month` and null for every other event. No event and class appear twice in one body.
2. `start` and `end` are real dates written `YYYY-MM-DD`. `start` ≤ `end`.
3. No date is in the future. Dates are the entrant's local dates, so "today" is the latest date anywhere on Earth (UTC+14).
4. Nothing starts before 2023-01-01.
5. The value is a whole number where it should be, and within the bounds below.
6. The period fits the event (see the events table).
7. `providers` is non-empty, has no repeats and uses known ids that the event counts.
8. `turns` ≥ 1. The turns fit the period, and the value fits the turns (see below).

A value at or below the stored one changes nothing: `improved` is `false`, and the stored row
keeps its dates. A better value replaces the whole row: value, dates, providers, turns and
`submitted_at`. It also clears an admin's check, because the new value has not been checked.

### Plausibility bounds

The bounds refuse nonsense; they cannot prove honesty. Each one sits far above what one person's
subscriptions, API keys or home hardware can produce, so an honest entry should never reach one.

| Bound | Limit | Why |
|---|---|---|
| `output_day`, `local_output_day` | 1 to 1,000,000,000 tokens | 1B output tokens in a day is 11,500 tokens a second for 24 hours without a pause. That is dozens of agents streaming all day. |
| `output_week` | up to 7,000,000,000 | Seven times the day bound. |
| `output_month` | up to 31,000,000,000 | 31 times the day bound. |
| `session_output` | up to 1,000,000,000 | The day bound. A single conversation that passes it would be a whole day's ceiling in one session. |
| `value_day` | $0.01 to $250,000 | More than the day's output bound would cost at the dearest list price, with input and cache reads on top. |
| `session_turns` | 1 to 1,000,000 | A turn every 2.6 seconds, day and night, for a month. |
| `streak_days` | 1 to 3,000 | More than eight years. A streak must also start on or after 2023-01-01, which is the tighter bound in practice. |
| `return_month` | 0.01× to 1,000× | A $20 plan used for $20,000 of API-priced work in one month. Vendors' usage limits keep real returns far below this. |
| `quota_used` | 0.01% to 100% | A share of a limit cannot pass the whole of it. |
| Output per turn | ≤ 256,000 tokens × turns | Well above the largest per-response output cap of current models. A value its turns could not hold is refused. |
| Dollars per turn | ≤ $500 × turns | A full long-context turn on the dearest model costs well under this at list price. |
| Turns per period | ≤ 2,000,000 × days | 23 billed turns a second for every second of the period. |
| Turns per entry | ≤ 100,000,000 | Keeps the field within safe integers and far past any real count. |
| Turns vs value | `session_turns` and `streak_days` ≤ turns | A session cannot have more turns than it billed, and a streak day needs at least one turn. |
| Entries per body | ≤ 32 | One body needs at most 13 (ten events, with four `return_month` classes); the rest is headroom for future events. |
| Body | ≤ 8 KB, counted in bytes as it arrives | A full body is about 3 KB. The limit is enforced whether or not `Content-Length` is sent, and whether or not it is true. |

## Defences

| Threat | Defence | Test |
|---|---|---|
| Writing under someone else's handle | The first claim returns a 256-bit random token (`ddb_` + 43 base64url characters) once. Only its SHA-256 hash is stored, and the token is compared in constant time. Entry writes and the claim are one D1 batch. Each entry write is guarded by `EXISTS (handle with this hash)`, so a claim that loses a race writes nothing. | `submit.test.js`: taken handle 401; claim race; delete flow; old token worthless after delete |
| Token leaking | No response ever contains a token hash. Errors log only the message, never the request. | `submit.test.js`: no response ever contains a token hash |
| Malformed or oversized bodies | 8 KB byte cap, checked while streaming. `application/json` only, strict UTF-8, exact keys, typed fields. | `validate.test.js`: 8 KB cap (four ways), content type, the table of 400s including `__proto__` and invalid UTF-8 |
| Nonsense values | Per-entry rules and the bounds table above. | `validate.test.js`: events and classes, dates, periods, providers, values, turns |
| Impersonating the board | Reserved handles and prefixes. An admin can block a handle. | `validate.test.js`: handles; `admin.test.js`: block prevents re-claim |
| HTML or script injection | Every value from the database is escaped on output, even values that validation would never let in. Pages send a CSP with no inline script or style (`default-src 'none'`), plus `nosniff`, `Referrer-Policy: no-referrer` and `frame-ancestors 'self'`. | `page.test.js`: escaping (handle and dates inserted straight into the DB), CSP and headers, no inline style or script |
| Floods of writes | Per client: 20 submits an hour and 60 a day, every attempt counted; 3 new handles a day; 10 deletes a day; after 10 wrong tokens, writes stop for the rest of the UTC day. Board-wide: 500 new handles a day and 20,000 in all (both are `vars`). | `ratelimit.test.js` |
| Tracking people through rate limits | A client is `SHA-256(RATE_SALT \| the day's random salt \| address)`, cut to 128 bits. IPv6 counts by its /64. The day's salt and every earlier day's counts are deleted on the first request of a new UTC day. No address is stored. | `ratelimit.test.js`: no address stored, salts rotate; IPv6 /64 |
| Floods of reads | 30-second edge cache with canonical keys. Ranking reads walk one index. | `page.test.js`: cache keyed without junk query strings |
| Admin access | Off unless `ADMIN_TOKEN` is set and at least 32 characters. Compared by hash. Wrong attempts count toward the client's lockout. | `admin.test.js` |
| Path tricks on fonts | Only the four named font files are served; anything else is a 404. | `page.test.js`: fonts |

## Schema

`schema.sql` holds the full schema with comments. In short:

- **`handles`** `(handle PK, token_hash, created_at, last_submit_at)`. `token_hash` is 64 hex characters, enforced by a `CHECK`.
- **`entries`** `(handle → handles ON DELETE CASCADE, event, class, value, start_date, end_date, providers, turns, client, submitted_at, verified)`.
  - The primary key is `(handle, event, class)`: one row per handle, event and class.
  - `class` is `''` for events without classes, because SQLite treats NULLs in a key as distinct.
  - The index `entries_rank (event, class, value DESC, end_date, submitted_at, handle)` serves every ranking read.
- **`blocked`** `(handle PK, blocked_at)` lists handles an admin has barred.
- **`meta`** `(k PK, n)` holds counters. `handles` is the number of claimed handles, so the total cap needs no `COUNT(*)`.
- **`salt`** `(day PK, value)` and **`rate`** `(day, client, k, n)` hold rate-limit state. Only the current UTC day is kept.

## Moderation

Moderation needs the `ADMIN_TOKEN` secret, sent as `Authorization: Bearer <ADMIN_TOKEN>`.

```
# Mark one entry as checked by hand (or unmark it with false). class is null except for return_month.
curl -X POST https://board.example.com/api/admin/verify -H "Authorization: Bearer $ADMIN_TOKEN" \
  -H 'Content-Type: application/json' -d '{"handle":"mat-cutter","event":"output_day","class":null,"verified":true}'

# Remove one entry.
curl -X POST https://board.example.com/api/admin/remove-entry -H "Authorization: Bearer $ADMIN_TOKEN" \
  -H 'Content-Type: application/json' -d '{"handle":"mat-cutter","event":"return_month","class":"over-200"}'

# Remove a handle and all its entries. Add ?block=1 to stop anyone claiming it again.
curl -X DELETE 'https://board.example.com/api/handle/rude-name?block=1' -H "Authorization: Bearer $ADMIN_TOKEN"
```

Admin requests do not count against the submit and delete limits. A wrong admin token counts as a
failed attempt, and a client locked out by ten of those is locked out of admin actions too until
the UTC day ends.
Anything else is plain SQL, run against the live database:

```
npx wrangler d1 execute drawdown-board --remote --command \
  "SELECT handle, created_at, last_submit_at FROM handles ORDER BY created_at DESC LIMIT 50"
npx wrangler d1 execute drawdown-board --remote --command \
  "SELECT handle, event, class, value, client, submitted_at FROM entries ORDER BY submitted_at DESC LIMIT 50"
npx wrangler d1 execute drawdown-board --remote --command "DELETE FROM blocked WHERE handle = 'fine-name'"
```

The pages are cached for 30 seconds, so a change can take that long to show.

## Running and testing locally

This needs a Node version with `node:sqlite` available without a flag: 22.13 or later. It was
built and tested on Node 24.

```
cd board
npm test                                  # node --test: every file in tests/, no network
node dev/server.js --seed full            # http://127.0.0.1:7764/ with 60 invented entrants
node dev/server.js --seed one             # one entry
node dev/server.js --seed empty           # nothing yet
node dev/server.js --db board.sqlite      # keep the data in a file (default: in memory)
ADMIN_TOKEN=$(openssl rand -hex 24) node dev/server.js --seed full   # with admin actions on
```

The dev server runs the Worker's own `fetch` handler:

- It uses `node:sqlite` in place of D1, and reads the fonts from `../src/fonts`.
- It listens on 127.0.0.1 only.
- It takes the client address from the socket, as Cloudflare does with `CF-Connecting-IP`.
- It has no edge cache.
- `/__dev/frame?w=390&src=/` exists only in the dev server. It shows a page in a frame of a given width, for narrow screenshots.

`wrangler dev` was not used to build this and has not been tried. It should run the Worker as
it is, once the D1 id is filled in.

## Deploying (for the owner; nothing here has been run)

Run these from `board/`, logged in to the Cloudflare account that will host the board.

1. Log in, if wrangler is not logged in already: `npx wrangler login`.
2. Create the database:
   ```
   npx wrangler d1 create drawdown-board
   ```
   Copy the `database_id` it prints into `wrangler.jsonc`, in place of the zeros.
3. Set the Worker's name, and its address if it has one, in `wrangler.jsonc`:
   ```jsonc
   "name": "drawdown-board",
   "routes": [{ "pattern": "board.example.com", "custom_domain": true }],
   ```
   Without `routes`, the Worker is reachable at its `workers.dev` address only.
4. Optionally, add `"BOARD_URL": "https://board.example.com"` under `vars`. This is the address the "How to enter" command shows; without it, the page shows the address it was requested at.
5. Create the tables:
   ```
   npx wrangler d1 execute drawdown-board --remote --file schema.sql
   ```
6. Set the secrets. Each command reads its value from the pipe:
   ```
   openssl rand -base64 36 | npx wrangler secret put ADMIN_TOKEN
   openssl rand -base64 36 | npx wrangler secret put RATE_SALT
   ```
   Keep a copy of `ADMIN_TOKEN` somewhere safe; Cloudflare will not show it again. Admin actions stay off until it is set.
7. Deploy:
   ```
   npx wrangler deploy
   ```
8. Check it:
   ```
   curl -s https://board.example.com/api/board | head -c 300
   ```
   Then open `/`. Submit a test entry under a throwaway handle, and delete it with the token it returned.

To redeploy after a change, run `npx wrangler deploy`. `schema.sql` is safe to run again. To deploy
from GitHub Actions instead, run the same `wrangler deploy` with a `CLOUDFLARE_API_TOKEN` secret.

## Decisions the contract left open

- **Extra response fields.** Every field the contract names is present. The responses also carry:
  - `message` on every error;
  - `class` and `best` on each accepted entry;
  - `class` and `message` on each rejected entry.
- **`rank` in a submit response** is the rank of the handle's best after the submit, using standard competition ranking (1, 2, 2, 4). On the page, ties are written `=2`.
- **Tie order** among equal values: the record whose period ended first, then the entry that was sent first, then the handle.
- **Equal values do not improve.** The first to set a value keeps it.
- **A better value replaces the whole row** (dates, providers, turns) and clears `verified`.
- **Nothing is claimed when every entry is rejected.** The response is 400 `entries` with `rejected`, so a typo cannot use up a handle.
- **Mixed bodies** return 200: the accepted entries are stored, and the rejected ones are listed.
- **The taken-handle check comes before per-entry checks,** so a request without the token learns nothing about its entries.
- **A free handle is claimed even when the request carries some other token.** The new token is returned.
- **`class`** may be omitted or `null` for events without classes. It is required for `return_month`.
- **Strict shape.** Unknown keys are refused, and the 400 names them.
- **Whole-number events refuse fractions** rather than rounding them. Dollars, returns and percentages are rounded to 0.01.
- **Dates are local.** "Future" means after the latest date anywhere on Earth (UTC+14).
  - `output_month` may be the month in progress.
  - `return_month` needs a month that has ended.
  - Nothing may start before 2023-01-01.
- **Periods:**
  - A session may span up to 366 days.
  - A streak's dates must span exactly its value.
  - `quota_used`'s four windows must span 20 to 366 days. Windows can reset early and need not be adjacent.
- **`GET /api/board` for `return_month`** is one list: each class's top 50 in class order, ranked within its class.
- **`GET /api/handle/<handle>`** returns `{handle, created_at, entries}`. Each entry also includes `providers`, `turns` and `rank`.
- **`DELETE` frees the handle.** Only an admin delete with `?block=1` bars it.
- **Token format** is `ddb_` followed by 43 base64url characters (32 random bytes).
- **The `verified` mark** reads "Checked by hand" on the page.
- **Admin endpoints** are `POST /api/admin/verify` and `POST /api/admin/remove-entry`, plus admin use of `DELETE /api/handle/<handle>`.
- **Top-50 pages** are at `/e/<event>`.
- **Status codes beyond the contract:**
  - 409 `handle_gone`
  - 413 `too_large`
  - 415 `content_type`
  - 429 `rate_limited`
  - 503 `no_new_handles`
  - 405 `method`
  - 404 `not_found`
  - 500 `internal`
