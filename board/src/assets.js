// The page's stylesheet and its two small scripts, served from the Worker with long cache lives.
//
// The palette, type, rules and tables are drawdown's own, taken from src/ui.html: cutting-mat
// green and ivory, Sofia Sans, one heavy rule per section with sparse hairlines, tabular figures.
// The few parts the dashboard has no component for are derived from its nearest one and say so.

const DARK = `
    color-scheme: dark;
    --ground: oklch(0.288 0.05 166);
    --raised: oklch(0.325 0.054 166);
    --sunk: oklch(0.245 0.045 166);
    --ink: oklch(0.955 0.03 104);
    --ink-2: oklch(0.955 0.03 104 / 0.84);
    --ink-3: oklch(0.955 0.03 104 / 0.62);
    --rule: oklch(0.955 0.03 104 / 0.2);
    --rule-2: oklch(0.955 0.03 104 / 0.44);
    --off: oklch(0.955 0.03 104 / 0.2);`;
const LIGHT = `
    color-scheme: light;
    --ground: oklch(0.958 0.022 138);
    --raised: oklch(0.985 0.012 138);
    --sunk: oklch(0.93 0.028 138);
    --ink: oklch(0.265 0.052 166);
    --ink-2: oklch(0.265 0.052 166 / 0.86);
    --ink-3: oklch(0.265 0.052 166 / 0.66);
    --rule: oklch(0.265 0.052 166 / 0.2);
    --rule-2: oklch(0.265 0.052 166 / 0.5);
    --off: oklch(0.265 0.052 166 / 0.2);`;

export const CSS = `/* drawdown record board. Tokens and components from drawdown's dashboard (src/ui.html). */
  @font-face { font-family: "Sofia Sans"; src: url("/fonts/sofia-sans.woff2") format("woff2"); font-weight: 1 1000; font-display: swap; }
  @font-face { font-family: "Sofia Sans Condensed"; src: url("/fonts/sofia-sans-condensed.woff2") format("woff2"); font-weight: 1 1000; font-display: swap; }
  @font-face { font-family: "Sofia Sans Extra Condensed"; src: url("/fonts/sofia-sans-extra-condensed.woff2") format("woff2"); font-weight: 1 1000; font-display: swap; }

  :root {
    --text: "Sofia Sans", "DIN Alternate", "Helvetica Neue", Arial, sans-serif;
    --cond: "Sofia Sans Condensed", "DIN Condensed", "Arial Narrow", sans-serif;
    --xcond: "Sofia Sans Extra Condensed", "DIN Condensed", "Arial Narrow", sans-serif;
    --code: ui-monospace, "SF Mono", Menlo, Consolas, monospace;
    --pad: clamp(20px, 4.5vw, 64px);
    --gap: clamp(20px, 3.4vw, 56px);
  }
  /* Dark unless the reader's system asks for light; a choice made with the button wins. */
  :root {${DARK}
  }
  @media (prefers-color-scheme: light) {
    html:not([data-theme]) {${LIGHT}
    }
  }
  html[data-theme="dark"] {${DARK}
  }
  html[data-theme="light"] {${LIGHT}
  }

  *, *::before, *::after { box-sizing: border-box; }
  html { -webkit-text-size-adjust: 100%; }
  body {
    margin: 0;
    background: var(--ground);
    color: var(--ink);
    font: 400 16px/1.5 var(--text);
    font-variant-numeric: lining-nums;
    font-kerning: normal;
    -webkit-font-smoothing: antialiased; -moz-osx-font-smoothing: grayscale;
  }
  html[data-theme="light"] body { -webkit-font-smoothing: auto; -moz-osx-font-smoothing: auto; }
  @media (prefers-color-scheme: light) { html:not([data-theme]) body { -webkit-font-smoothing: auto; -moz-osx-font-smoothing: auto; } }
  ::selection { background: var(--ink); color: var(--ground); }
  :focus-visible { outline: 2px solid var(--ink); outline-offset: 3px; }
  a { color: inherit; text-decoration-thickness: 1px; text-underline-offset: 3px; }
  a:hover { text-decoration-thickness: 2px; }
  h1, h2, h3, p { margin: 0; }
  code {
    font: 0.86em/1.3 var(--code);
    background: var(--rule);
    padding: 2px 6px;
    white-space: nowrap;
  }
  code[data-copy] { cursor: copy; }
  code[data-copy]:hover { background: var(--ink); color: var(--ground); }
  .num { font-variant-numeric: tabular-nums lining-nums; }
  .skip { position: absolute; left: -9999px; }
  .skip:focus { left: var(--pad); top: 8px; background: var(--ink); color: var(--ground); padding: 8px 12px; z-index: 10; }
  .sr { position: absolute; width: 1px; height: 1px; overflow: hidden; clip-path: inset(50%); white-space: nowrap; }

  .btn {
    font: 600 14px/1 var(--text);
    padding: 9px 14px 8px;
    border: 1px solid var(--rule-2);
    background: transparent;
    color: var(--ink);
    cursor: pointer;
    white-space: nowrap;
  }
  .btn:hover { background: var(--ink); border-color: var(--ink); color: var(--ground); }

  /* ---------- Top bar (the dashboard's) ---------- */
  .top {
    display: flex; align-items: center; gap: 12px 28px; flex-wrap: wrap;
    padding: 16px var(--pad);
    border-bottom: 1px solid var(--rule);
  }
  .mark {
    display: inline-flex; align-items: center; gap: 10px;
    font: 800 28px/1 var(--xcond); letter-spacing: 0.01em;
    text-decoration: none;
  }
  .mark svg { width: 22px; height: 22px; }
  .views { display: flex; gap: 2px; margin-right: auto; }
  .views a {
    position: relative;
    padding: 8px 12px;
    font: 500 15px/1 var(--text);
    color: var(--ink-2);
    text-decoration: none;
  }
  .views a:hover { color: var(--ink); }
  .views a[aria-current="page"] { color: var(--ink); font-weight: 700; }
  .views a[aria-current="page"]::after {
    content: ""; position: absolute; left: 12px; right: 12px; bottom: -17px; height: 3px; background: var(--ink);
  }
  .top-side { display: flex; align-items: center; gap: 10px; }

  main { max-width: 1320px; margin: 0 auto; padding: 0 var(--pad) 72px; }
  footer {
    max-width: 1320px; margin: 0 auto; padding: 20px var(--pad) 48px;
    display: flex; flex-wrap: wrap; gap: 6px 28px;
    font-size: 14px; color: var(--ink-3);
    border-top: 1px solid var(--rule);
  }
  footer .push { margin-left: auto; }

  /* ---------- Page head (the dashboard's view head) ---------- */
  .view-head { padding: clamp(28px, 3.6vw, 52px) 0 clamp(28px, 3.4vw, 48px); }
  .view-head h1 { font: 700 clamp(40px, 4.4vw, 60px)/0.92 var(--xcond); }
  .view-head p { margin-top: 14px; font-size: 18px; line-height: 1.45; color: var(--ink-2); max-width: 62ch; text-wrap: pretty; }
  .view-head p strong { color: var(--ink); font-weight: 600; }
  .view-head .back { display: inline-block; margin-bottom: 18px; font-size: 15px; font-weight: 600; }
  .legend { display: flex; flex-wrap: wrap; gap: 8px 26px; margin-top: 18px; font-size: 14px; color: var(--ink-2); }
  .legend span { display: inline-flex; align-items: center; gap: 8px; }

  /* The unverified mark: the dashboard's idle state square. Filled once an admin has checked it. */
  .mk { display: inline-block; width: 8px; height: 8px; flex: none; box-shadow: inset 0 0 0 1.5px var(--ink-2); vertical-align: 0.05em; }
  .mk.is-v { background: var(--ink); box-shadow: none; }

  /* ---------- Sections (the dashboard's block: one heavy rule, a heading, a caption) ---------- */
  .block { border-top: 3px solid var(--ink); padding: 18px 0 clamp(40px, 4.8vw, 64px); min-width: 0; }
  .block-head { margin-bottom: 22px; }
  .block-head h2 { font: 700 clamp(30px, 2.7vw, 38px)/0.95 var(--xcond); text-wrap: balance; }
  .block-head p { margin-top: 10px; font-size: 15px; line-height: 1.45; color: var(--ink-2); max-width: 70ch; text-wrap: pretty; }
  /* Two sections to a row on a wide screen. A record section has four parts (head, record, list,
     link) on a subgrid, so the records and lists of a pair line up whatever their captions' length;
     a taller neighbour's extra height goes to the last, flexible row. */
  .row { display: grid; grid-template-columns: repeat(2, minmax(0, 1fr)); grid-template-rows: auto auto auto 1fr; column-gap: var(--gap); }
  .row > * { grid-row: 1 / span 4; }
  .row > .wide { grid-column: 1 / -1; }
  .row > .ev { display: grid; grid-template-rows: subgrid; align-content: start; }
  .empty { padding: 4px 0 0; color: var(--ink-2); font-size: 16px; max-width: 60ch; }
  .note { margin-top: 18px; font-size: 15px; line-height: 1.45; color: var(--ink-2); max-width: 74ch; text-wrap: pretty; }
  .note strong { color: var(--ink); font-weight: 600; }
  .show-more { margin-top: 16px; font-size: 15px; font-weight: 600; }

  /* The record: the one figure with weight in a section. Derived from the dashboard's fact figure. */
  .record {
    display: grid; grid-template-columns: auto minmax(0, 1fr); column-gap: 22px; align-items: end;
    padding-bottom: 16px; border-bottom: 1px solid var(--rule-2);
  }
  .record-num { font: 700 clamp(48px, 4.6vw, 64px)/0.84 var(--xcond); white-space: nowrap; }
  .record-num small { font-size: 0.6em; font-weight: 600; margin-left: 2px; }
  .record-num small:first-child { margin: 0 2px 0 0; }
  .record-who { min-width: 0; padding-bottom: 1px; }
  .who-name { display: block; font-weight: 700; font-size: 20px; line-height: 1.2; text-decoration: none; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
  a.who-name:hover { text-decoration: underline; text-underline-offset: 3px; }
  .who-meta { display: flex; flex-wrap: wrap; align-items: center; gap: 2px 8px; margin-top: 2px; font-size: 14.5px; color: var(--ink-2); }

  /* ---------- Tables (the dashboard's) ---------- */
  .table-wrap { overflow-x: auto; }
  table { width: 100%; border-collapse: collapse; font-size: 15px; font-variant-numeric: tabular-nums lining-nums; }
  th {
    text-align: left; font-weight: 500; font-size: 14px; line-height: 1.25; color: var(--ink-2);
    padding: 0 20px 9px 0; border-bottom: 1px solid var(--rule-2); vertical-align: bottom; white-space: nowrap;
  }
  td { padding: 12px 20px 11px 0; border-bottom: 1px solid var(--rule); vertical-align: baseline; }
  th:last-child, td:last-child { padding-right: 0; }
  th.n, td.n { text-align: right; }
  td small { display: block; font-size: 13.5px; color: var(--ink-2); }
  td.dim { color: var(--ink-2); }
  td.nw { white-space: nowrap; }
  td.strong { font-weight: 600; }

  /* An all-time list, read the way athletics lists read: rank, mark, name, date. */
  .list td.rk { width: 44px; color: var(--ink-2); white-space: nowrap; }
  .list td.v { width: 9.5ch; white-space: nowrap; font-weight: 700; text-align: right; padding-right: 26px; }
  .list td.h { font-weight: 600; min-width: 0; overflow-wrap: anywhere; }
  .list td.h a { text-decoration: none; }
  .list td.h a:hover { text-decoration: underline; }
  .list td.h small { display: none; font-weight: 400; }
  .list td.h small.keep { display: block; }
  .list td.dt { width: 1%; white-space: nowrap; color: var(--ink-2); }
  .list td.ck { width: 1%; text-align: right; }
  .list.stack td.h small { display: block; }
  .list.stack td.dt, .list.stack th.dt-h { display: none; }
  .list.stack td.rk { width: 30px; padding-right: 8px; }
  .list.stack td.v { width: 1%; padding-right: 14px; }
  .list.wide td.v { width: 120px; }

  /* return_month's four classes side by side: the dashboard's trio, one column per class. */
  .classes { display: grid; grid-template-columns: repeat(4, minmax(0, 1fr)); }
  .cls { padding: 0 22px 4px; min-width: 0; }
  .cls:first-child { padding-left: 0; }
  .cls:last-child { padding-right: 0; }
  .cls + .cls { border-left: 1px solid var(--rule); }
  .cls h3 { font: 700 21px/1.15 var(--cond); margin-bottom: 16px; }
  .cls .record { grid-template-columns: 1fr; row-gap: 10px; }
  .cls .record-num { font-size: clamp(44px, 3.6vw, 52px); }
  .cls .empty { font-size: 15px; }

  /* ---------- How to enter (the dashboard's numbered steps) ---------- */
  .steps { counter-reset: step; display: grid; gap: 20px; padding: 0; margin: 0; list-style: none; }
  .steps li { counter-increment: step; display: grid; grid-template-columns: 34px minmax(0, 1fr); }
  .steps li::before { content: counter(step); font: 700 26px/1 var(--xcond); color: var(--ink-2); }
  .steps h3 { font: 700 21px/1.15 var(--cond); }
  .steps p { margin-top: 6px; font-size: 15.5px; line-height: 1.45; color: var(--ink-2); max-width: 60ch; text-wrap: pretty; }
  .steps pre { margin: 10px 0 0; padding: 12px 14px; background: var(--sunk); font: 13.5px/1.55 var(--code); overflow-x: auto; }
  .empty.lead { margin-bottom: clamp(36px, 4vw, 56px); }
  .rules { margin: 28px 0 0; padding: 0; list-style: none; display: grid; gap: 12px; font-size: 15.5px; line-height: 1.45; color: var(--ink-2); max-width: 64ch; }
  .rules li { padding-left: 14px; border-left: 3px solid var(--rule-2); text-wrap: pretty; }
  .rules strong { color: var(--ink); font-weight: 600; }

  @media (max-width: 1080px) {
    .row { grid-template-columns: minmax(0, 1fr); grid-template-rows: none; }
    .row > * { grid-row: auto; }
    .row > .ev { display: block; }
    .classes { grid-template-columns: repeat(2, minmax(0, 1fr)); row-gap: 36px; }
    .cls:nth-child(2) { padding-right: 0; }
    .cls:nth-child(3) { padding-left: 0; border-left: 0; }
  }
  @media (max-width: 900px) {
    .views { order: 3; width: 100%; margin: 0 -12px; overflow-x: auto; }
    .views a[aria-current="page"]::after { bottom: -1px; }
    .top-side { margin-left: auto; }
  }
  @media (max-width: 640px) {
    .list td.h small { display: block; }
    .list td.dt, .list th.dt-h { display: none; }
    .list td.rk { width: 34px; }
    .list td.v { padding-right: 16px; }
    .list.wide td.v { width: auto; }
    .list .opt { display: none; }
    .classes { grid-template-columns: minmax(0, 1fr); }
    .cls, .cls + .cls, .cls:nth-child(n) { padding: 0; border-left: 0; }
    .cls + .cls { padding-top: 40px; }
    .record { grid-template-columns: 1fr; row-gap: 12px; }
    footer .push { margin-left: 0; }
  }
`;

// Runs before first paint, so a theme chosen earlier does not flash the other one first.
export const THEME_JS = `(function () {
  try { var t = localStorage.getItem('drawdown-theme'); if (t === 'light' || t === 'dark') document.documentElement.dataset.theme = t; } catch (e) {}
})();
`;

// Progressive enhancement only: the theme button and copying a command. The page works without it.
export const BOARD_JS = `(function () {
  'use strict';
  var btn = document.getElementById('btn-theme');
  function current() {
    var t = document.documentElement.dataset.theme;
    if (t === 'light' || t === 'dark') return t;
    return matchMedia('(prefers-color-scheme: light)').matches ? 'light' : 'dark';
  }
  function label() {
    var t = current();
    btn.textContent = t === 'dark' ? 'Light' : 'Dark';
    btn.setAttribute('aria-label', 'Switch to the ' + (t === 'dark' ? 'light' : 'dark') + ' theme');
  }
  if (btn) {
    btn.hidden = false;
    label();
    btn.addEventListener('click', function () {
      var t = current() === 'dark' ? 'light' : 'dark';
      document.documentElement.dataset.theme = t;
      try { localStorage.setItem('drawdown-theme', t); } catch (e) {}
      label();
    });
  }
  document.addEventListener('click', function (e) {
    var c = e.target.closest && e.target.closest('code[data-copy]');
    if (!c || !navigator.clipboard) return;
    navigator.clipboard.writeText(c.getAttribute('data-copy')).then(function () {
      var was = c.textContent; c.textContent = 'Copied';
      setTimeout(function () { c.textContent = was; }, 900);
    }, function () {});
  });
})();
`;

// A short content hash for cache-busting the URLs above.
function fnv(s) {
  let h = 0x811c9dc5;
  for (let i = 0; i < s.length; i++) { h ^= s.charCodeAt(i); h = Math.imul(h, 0x01000193) >>> 0; }
  return h.toString(36);
}
export const VERSION = fnv(CSS + THEME_JS + BOARD_JS);

export const FONTS = ['sofia-sans.woff2', 'sofia-sans-condensed.woff2', 'sofia-sans-extra-condensed.woff2', 'OFL.txt'];
