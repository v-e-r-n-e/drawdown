# Sharing your records

`drawdown share` sends your personal records ([records.md](records.md)) to a public record board,
where they are listed beside other people's. It is the only thing drawdown sends anywhere, it
sends only when you run it, and it shows you every byte first.

No board is built in. You name one with `--board URL` the first time; drawdown remembers it, and
your handle, in `config.json` under `share`.

```sh
drawdown share --dry-run                               # print what would be sent, send nothing
drawdown share --handle a-name --board https://BOARD   # print it, ask, send, show your ranks
drawdown share --event output_day --event streak_days  # send only these records
drawdown share --delete                                # take your handle and records off the board
```

## What is sent

One request, `POST <board>/api/submit`, with this body. This one was produced by drawdown from a
test ledger; yours has your figures:

```json
{
  "v": 1,
  "handle": "a-tester",
  "client": "drawdown/0.1.0",
  "entries": [
    {
      "event": "output_day",
      "value": 161393,
      "start": "2026-11-29",
      "end": "2026-11-29",
      "class": null,
      "providers": [
        "claude"
      ],
      "turns": 70
    },
    {
      "event": "streak_days",
      "value": 2,
      "start": "2026-11-29",
      "end": "2026-11-30",
      "class": null,
      "providers": [
        "claude"
      ],
      "turns": 85
    }
  ]
}
```

That is all of it: your handle, the drawdown version, and for each record its event, its number,
its first and last local day, its class (`return_month` only), which providers it came from, and
how many turns lie behind it. The turn count is there so a board can tell a plausible figure from
an invented one.

The request also carries the headers curl sends for any request (`Host`, `Content-Length`), a
`User-Agent` of `drawdown/<version>`, `Accept` and `Content-Type` naming JSON, and, once the handle
is yours, `Authorization: Bearer <token>`. Like any server, the board can see the network address
the request comes from.

## What is never sent

No project or folder name, no path, no email address, no account name or label, no session id, no
model name, no machine name, and no token counts or dollar figures other than the record values.
This is not a filter that could miss something: the payload is built from a type that has only the
fields above, and its event ids, classes and provider ids are copied from fixed lists inside
drawdown, never from your data. A test fills a set of records with planted paths, emails, labels,
session ids and model names and checks that none of them reaches the payload and that it has
exactly the keys above.

## Before anything is sent

drawdown prints the payload exactly as it will send it, with its size in bytes, then asks
`Send 7 records to https://BOARD as a-name? [y/N]` (the first time, with "This claims the handle
if it is free." before `[y/N]`). Only `y` or `yes` sends. When the input is
not a terminal (a script, a pipe), it cannot ask, so it refuses unless you pass `--yes`.
`--dry-run` prints and stops; it works with no board configured. `--dry-run --json` prints only
the body.

## How it is sent

With your system's `curl`, found on your `PATH`, started directly (no shell) with three
arguments: `-q -K -`. Everything else, the address, the headers, the token and the body, goes to
curl on its standard input, so none of it shows in the list of running processes, and `-q` keeps
your own `~/.curlrc` out of it. Only `https://` addresses are accepted, apart from `http://` to
this machine (`127.0.0.1`, `localhost`, `[::1]`) for testing; redirects are not followed, and curl
gives up after 20 seconds. drawdown has no HTTP or TLS code of its own.

## Your handle and its token

A handle is 3 to 24 characters: lowercase letters, digits, `-` and `_`, starting with a letter or
digit. A few are kept by the board (`admin`, `api`, `drawdown`, `anonymous`).

The first time you send under a handle no one has, the board gives it to you and answers with a
token, once. drawdown saves it in `share_token.json` in your data folder
(`~/.local/share/drawdown/share_token.json`), readable only by you (mode 0600), and sends it with
every later request. The token is the only proof the handle is yours: keep the file. To send from
a second machine, copy the file to the same place there.

## Taking your records off the board

`drawdown share --delete` asks, then sends `DELETE <board>/api/handle/<handle>` with your token.
The board removes the handle and every record under it, and drawdown removes the token from
`share_token.json` and, if it was the handle remembered in `config.json`, forgets it there (the
board address stays). `--delete --dry-run` shows the request without sending it.

## Entries are self-reported

The board cannot check your figures: they come from your own machine, and anyone can send any
number. Every entry is shown as unverified unless the board's operator marks it otherwise.

## When something goes wrong

Each case ends with one sentence, and drawdown exits with status 1.

| Situation | What drawdown says |
| --- | --- |
| No board configured | No public board is configured. Pass --board URL to send to one (it is remembered), or --dry-run to see what would be sent. |
| No `curl` on the machine | drawdown sends records with the system curl, and none was found on PATH. Install curl, then run this again; nothing was sent. |
| Board unreachable | Could not reach the board at HOST (curl's reason). Nothing was sent; check the address and your connection, then try again. |
| No answer in 20 seconds | The board at HOST did not answer within 20 seconds, so it may or may not have received the request. Running the same command again is safe. |
| Board error (5xx) | The board had an error of its own (HTTP 503) and may not have stored the records. Try again later; sending the same records twice is safe. |
| Too many requests (429) | The board is limiting how often it accepts records from you and stored nothing this time. Try again later. |
| Body refused (400) | The board refused the records (the field it names), and stored nothing. This is a fault in drawdown or the board, not in your data; please report it with the output of --dry-run. |
| Not a board | The answer from BOARD (HTTP 200) is not one drawdown understands. Check that the address is a drawdown record board; it may or may not have stored the records. |
| Handle taken, no token here (or the token was lost) | The handle NAME is taken on this board, and this machine has no token for it. If it is yours, copy share_token.json from the machine that claimed it into DATA FOLDER; otherwise choose another handle with --handle. |
| Token refused | The board did not accept the token stored for NAME in FILE. If the handle was removed from the board, delete that entry from the file and share again to claim it afresh; otherwise choose another handle with --handle. |
| Not a terminal | Not sending: drawdown can only ask before sending on a terminal. Run it again with --yes to send without asking, or with --dry-run to only print what would be sent. |
| `--delete` with no token | There is no token for NAME on BOARD in FILE, so drawdown cannot prove the handle is yours. Copy share_token.json from the machine that claimed it, then run this again. |
| `--delete`, not a terminal | Not removing anything: drawdown can only ask before removing a handle on a terminal. Run it again with --yes to remove it without asking. |
| `--delete`, handle not on the board | NAME is not on BOARD, so there was nothing to remove. Its token is removed from this machine. (Exit status 0.) |

Sending the same records twice changes nothing on the board: it keeps the best value for each
record, and reports a lower or equal one as not improved.
