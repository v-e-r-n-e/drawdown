# At a glance: a status line and the menu bar

Every reading that `drawdown serve`, `menubar`, `watch` or `tui` takes is saved whole to `last_report.json`. `drawdown line` prints from that file and nothing else, and the menu bar shows it when another drawdown process is already taking readings.

## The status line

`drawdown line` starts no CLI and reads no session log, so it returns in about 4 ms and is safe to run every few seconds. One of those four has to be running for the line to stay current.

```console
$ drawdown line
Claude 62% (3h10m) · Codex 12%! (2d3h) · Antigravity 100%
$ drawdown line --compact
Cl 62% · Cx 12%! · Ag 100%
```

Each provider shows its tightest limit: the percent left and the time until that limit resets. `!` marks a limit that is low or on course to run out before it resets. `spent` replaces the percent when a limit is used up. `--provider claude` shows one provider. Grok shows as `Grok` (`Gk` with `--compact`), with the percent as of your last Grok session: drawdown reads it from the log Grok Build writes each time you use it. When the saved reading is older than `--stale-after` minutes (15 by default), the line says how old it is (`drawdown: last read 42m ago`) instead of showing old numbers. `--format json` prints the same answer with every field. The exit code lets a script react without parsing:

| Exit | Meaning |
| --- | --- |
| 0 | Fine, or no limits reported |
| 10 | A limit is low or on course to run out |
| 11 | A limit is spent |
| 12 | The saved reading is stale |
| 1 | Nothing has been saved yet |

**tmux.** `--format tmux` colours a spent or nearly spent limit red and a low one yellow with `#[fg=…]` styles, which tmux draws in the status bar:

```tmux
set -g status-interval 30
set -g status-right '#(drawdown line --format tmux) %H:%M '
```

**zsh / bash prompt.** Plain text is the safest choice inside a prompt:

```zsh
# zsh
setopt prompt_subst
RPROMPT='$(drawdown line --compact 2>/dev/null)'
```

```bash
# bash
PS1='$(drawdown line --compact 2>/dev/null) \w \$ '
```

`--format ansi` adds terminal colours. In zsh, wrap its output in `%{ %}` so the prompt keeps its width.

## The menu bar (macOS)

```console
$ drawdown menubar               # runs until you choose Quit drawdown in its menu
$ drawdown menubar --dump        # print what it would show now, from the saved reading
$ drawdown menubar --install     # start it at login
$ drawdown menubar --uninstall   # stop starting it at login
```

The bar shows drawdown's mark, a water-level symbol (a small triangle on a level line), over a baseline. The level stands lower as your tightest limit runs down and lies on the baseline once it is spent, and it turns faint when the reading is more than 15 minutes old. Beside it is `OK` while every limit is fine, the tightest limit's percent left once one needs attention (`12% low`), or `Spent`.

Click the item for a popover with the dashboard's compact view: the verdict, the account to use next, every limit and today's use. It closes when you click the item again, click anywhere else or press Escape. Right-click (or Control-click) the item for its menu: the dashboard's headline, a row for each limit (account, limit, percent left, reset time) with `!` on the ones that are low or on course to run out, then **Read now**, **Open dashboard** and **Quit drawdown**.

**Open dashboard**, a limit row in the menu, or a link in the popover opens the full dashboard in a window of its own (choosing a limit opens its Limits view). While the window is open, drawdown has a Dock icon, a place in the app switcher and a menu bar with Edit and Window menus; closing the window puts it back to being a menu bar item only. The popover and the window draw the same page as `drawdown serve`, with the system's web view, served from inside the app: nothing listens on a port, and nothing but the app can reach it. `drawdown serve` is still there for the dashboard in a browser.

The item reads your accounts every `poll_interval_seconds`, as `serve` does. When another drawdown process is already saving readings, the item shows those and reads again only if they stop arriving. If a reading fails, it keeps the last good one and says when that was taken. Each reading runs in a short-lived helper process, which exits when it is done, so the item itself stays small; the popover and the window take every reading from the item, so the app never reads twice. The popover's page is loaded once at start and the system suspends it while the popover is closed; the window's page exists only while the window is open. Between readings the item wakes at most once a minute. Only one copy runs at a time; a second one exits straight away.

`--install` writes `~/Library/LaunchAgents/sh.drawdown.menubar.plist` and loads it. The agent runs this binary at its current path, with your `--config` and your `PATH` and `DRAWDOWN_*` variables, once at login. It is not restarted after you quit it. Its output goes to `menubar.log` in the data folder. If you move the binary, run `--install` again.
