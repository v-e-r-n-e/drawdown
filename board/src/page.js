// The record book, rendered on the server so it reads without JavaScript.
// Every value that came from a request or the database passes through esc() on its way out.

import { EVENTS, EVENT, CLASSES, PROVIDERS } from './events.js';
import { esc, valueText, valueHtml, valueExact, when, day, commas } from './format.js';
import { VERSION } from './assets.js';

const LOGO = '<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="square" aria-hidden="true"><path d="M5 3v18M9.7 3v18M14.3 3v18M19 3v18"/><path d="M1.5 17.5 22.5 6.5"/></svg>';
const FAVICON = "data:image/svg+xml,%3Csvg xmlns='http://www.w3.org/2000/svg' viewBox='0 0 32 32'%3E%3Crect width='32' height='32' fill='%230d3b2e'/%3E%3Cg stroke='%23f2efdc' stroke-width='2.6' stroke-linecap='square'%3E%3Cpath d='M8 7v18M13.3 7v18M18.6 7v18M24 7v18'/%3E%3Cpath d='M4 22 28 10'/%3E%3C/g%3E%3C/svg%3E";
const REPO = 'https://github.com/v-e-r-n-e/drawdown';

// The order sections appear in. Paired events sit side by side on a wide screen.
const ORDER = ['output_day', 'output_week', 'output_month', 'session_output', 'session_turns', 'streak_days',
  'value_day', 'quota_used', 'return_month', 'local_output_day'];

const hrefHandle = h => esc(`/h/${encodeURIComponent(h)}`);

function layout({ title, description, current, main }) {
  const nav = (href, label, key) => `<a href="${href}"${current === key ? ' aria-current="page"' : ''}>${label}</a>`;
  return `<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<meta name="color-scheme" content="dark light">
<title>${esc(title)}</title>
<meta name="description" content="${esc(description)}">
<link rel="icon" href="${FAVICON}">
<link rel="preload" href="/fonts/sofia-sans.woff2" as="font" type="font/woff2" crossorigin>
<link rel="preload" href="/fonts/sofia-sans-extra-condensed.woff2" as="font" type="font/woff2" crossorigin>
<link rel="stylesheet" href="/board.css?v=${VERSION}">
<script src="/theme.js?v=${VERSION}"></script>
<script src="/board.js?v=${VERSION}" defer></script>
</head>
<body>
<a class="skip" href="#main">Skip to content</a>
<header class="top">
  <a class="mark" href="/" aria-label="drawdown record board">${LOGO}drawdown</a>
  <nav class="views" aria-label="Board">
    ${nav('/', 'Records', 'records')}
    ${nav('/#enter', 'How to enter', 'enter')}
  </nav>
  <div class="top-side"><button class="btn" id="btn-theme" type="button" hidden>Light</button></div>
</header>
<main id="main" tabindex="-1">
${main}
</main>
<footer>
  <span>Entries are self-reported from each entrant’s own logs and cannot be proven.</span>
  <span class="push"><a href="/api/board">The board as JSON</a></span>
  <span><a href="${REPO}">drawdown</a></span>
  <span>Set in Sofia Sans (<a href="/fonts/OFL.txt">SIL Open Font License</a>)</span>
</footer>
</body>
</html>
`;
}

const mark = r => r.verified
  ? '<span class="mk is-v" title="Checked by hand"></span><span class="sr">checked</span>'
  : '<span class="mk" title="Unverified: self-reported, not checked"></span><span class="sr">unverified</span>';
const rankText = r => (r.tied ? '=' : '') + r.rank;

// The holder of the record and its figure.
function recordBlock(ev, r) {
  return `<div class="record">
      <span class="record-num num" title="${esc(valueExact(ev, r.value, r.turns))}">${valueHtml(ev, r.value)}</span>
      <div class="record-who">
        <a class="who-name" href="${hrefHandle(r.handle)}">${esc(r.handle)}</a>
        <span class="who-meta"><span>${esc(when(ev, r.start_date, r.end_date))}</span><span>${mark(r)} ${r.verified ? 'Checked' : 'Unverified'}</span></span>
      </div>
    </div>`;
}

// Ranks below the record: rank, value, handle (with the date under it on a phone), date, mark.
function listRows(ev, rows, { extra = false } = {}) {
  return rows.map(r => `<tr>
        <td class="rk num">${rankText(r)}</td>
        <td class="v num" title="${esc(valueExact(ev, r.value, r.turns))}">${esc(valueText(ev, r.value))}</td>
        <td class="h"><a href="${hrefHandle(r.handle)}">${esc(r.handle)}</a><small>${esc(when(ev, r.start_date, r.end_date))}</small></td>
        <td class="dt">${esc(when(ev, r.start_date, r.end_date))}</td>${extra ? `
        <td class="n opt dim">${esc(commas(r.turns))}</td>
        <td class="opt dim nw">${esc(providerNames(r.providers))}</td>` : ''}
        <td class="ck">${mark(r)}</td>
      </tr>`).join('');
}
function listTable(ev, rows, { stack = false, head = false, extra = false } = {}) {
  if (!rows.length) return '';
  const thead = `<thead${head ? '' : ' class="sr"'}><tr><th>Rank</th><th class="n">${esc(ev.column)}</th><th>Handle</th><th class="dt-h">Set</th>${extra ? '<th class="n opt">Turns</th><th class="opt">From</th>' : ''}<th><span class="sr">Checked</span></th></tr></thead>`;
  return `<div class="table-wrap"><table class="list${stack ? ' stack' : ''}${extra ? ' wide' : ''}">
      ${thead}
      <tbody>${listRows(ev, rows, { extra })}</tbody>
    </table></div>`;
}
function providerNames(csv) {
  return String(csv || '').split(',').filter(Boolean).map(p => PROVIDERS[p] || p).join(', ');
}

// One event's section on the front page: the record, then ranks 2 to 10.
function eventSection(ev, part) {
  if (ev.classes) {
    const cols = ev.classes.map(c => {
      const p = part.classes[c.id];
      const body = p.rows.length
        ? `${recordBlock(ev, p.rows[0])}${listTable(ev, p.rows.slice(1), { stack: true })}`
        : '<p class="empty">No entries yet.</p>';
      return `<div class="cls"><h3>${esc(c.title)}</h3>${body}</div>`;
    }).join('');
    const more = ev.classes.some(c => part.classes[c.id].more);
    return `<section class="block wide" id="${ev.id}" aria-labelledby="h-${ev.id}">
      <div class="block-head"><h2 id="h-${ev.id}">${esc(ev.title)}</h2><p>${esc(ev.caption)}</p></div>
      <div class="classes">${cols}</div>
      ${more ? `<p class="show-more"><a href="/e/${ev.id}">The top 50 in each class</a></p>` : ''}
    </section>`;
  }
  // Always four parts, so two sections side by side line up part for part (see .row in the CSS).
  return `<section class="block ev" id="${ev.id}" aria-labelledby="h-${ev.id}">
      <div class="block-head"><h2 id="h-${ev.id}">${esc(ev.title)}</h2><p>${esc(ev.caption)}</p></div>
      ${recordBlock(ev, part.rows[0])}
      ${listTable(ev, part.rows.slice(1)) || '<div></div>'}
      ${part.more ? `<p class="show-more"><a href="/e/${ev.id}">The top 50</a></p>` : '<div></div>'}
    </section>`;
}

function hasRows(ev, part) {
  return ev.classes ? ev.classes.some(c => part.classes[c.id].rows.length) : part.rows.length > 0;
}

function openSection(events, empty) {
  return `<section class="block" id="open" aria-labelledby="h-open">
      <div class="block-head"><h2 id="h-open">${empty ? 'The events' : 'Not yet entered'}</h2><p>${empty
    ? 'What each record counts.'
    : 'No one has entered these yet. The first entry sets the record.'}</p></div>
      <div class="table-wrap"><table>
        <thead class="sr"><tr><th>Event</th></tr></thead>
        <tbody>${events.map(ev => `<tr><td><strong>${esc(ev.title)}</strong><small>${esc(ev.caption)}</small></td></tr>`).join('')}</tbody>
      </table></div>
    </section>`;
}

function enterSection(origin) {
  const cmd = `drawdown share --handle your-name --board ${origin}`;
  return `<section class="block" id="enter" aria-labelledby="h-enter">
      <div class="block-head"><h2 id="h-enter">How to enter</h2><p>drawdown works out your records from its own ledger, on your machine. Sharing them is one command.</p></div>
      <ol class="steps">
        <li><div><h3>See what you hold</h3><pre>drawdown records</pre></div></li>
        <li><div><h3>Send them here</h3><pre>${esc(cmd)}</pre>
          <p>It prints exactly what it will send and asks before sending: your handle, and for each record its value, its dates, which providers it came from and how many turns it rests on. Never project names, paths, prompts, model names, accounts or emails.</p>
          <p>The first entry claims the handle. drawdown keeps the key it gets back in <code>share_token.json</code> in its data folder, and only that key can enter under the handle again.</p></div></li>
        <li><div><h3>Take them down</h3><pre>drawdown share --delete</pre><p>Removes your handle and every entry under it.</p></div></li>
      </ol>
      <h3 class="sr">What the board accepts</h3>
      <ul class="rules">
        <li><strong>Handles</strong> are 3 to 24 characters: lowercase letters, digits, - and _.</li>
        <li><strong>Your best stands.</strong> A lower value later leaves your entry as it is.</li>
        <li><strong>Impossible values are refused:</strong> a date in the future, a week that is not seven days, more output than its turns could hold. Values that are merely untrue cannot be caught.</li>
      </ul>
    </section>`;
}

// Lays sections into the two-column book, a row at a time. A wide section has a row to itself and
// waits for the half-width section after it rather than leave half a row empty.
function pack(cells) {
  const rows = [], waiting = [];
  let open = null;
  for (const c of cells) {
    if (c.wide) { if (open) waiting.push(c); else rows.push([c]); continue; }
    if (open) { open.push(c); open = null; rows.push(...waiting.splice(0).map(w => [w])); } else { open = [c]; rows.push(open); }
  }
  rows.push(...waiting.map(w => [w]));
  return rows.map(r => `<div class="row">${r.map(c => c.html).join('\n')}</div>`).join('\n');
}

export function homePage({ tops, stats, origin }) {
  const evs = ORDER.map(id => EVENT[id]);
  const filled = evs.filter(ev => hasRows(ev, tops[ev.id]));
  const open = evs.filter(ev => !hasRows(ev, tops[ev.id]));
  const empty = filled.length === 0;
  const people = stats.handles;
  const count = empty ? '' : `<span>${people === 1 ? 'One entrant' : `${commas(people)} entrants`}${stats.last_submit_at ? `, the latest on ${esc(day(stats.last_submit_at.slice(0, 10)))}` : ''}</span>`;
  const head = `<div class="view-head">
      <h1>Records</h1>
      <p>Personal bests from drawdown’s usage ledger, entered by the people who set them. <strong>Every entry is self-reported from the entrant’s own logs and cannot be proven.</strong></p>
      ${empty ? '' : `<div class="legend"><span><span class="mk"></span>Unverified</span><span><span class="mk is-v"></span>Checked by hand</span>${count}</div>`}
    </div>`;
  const cells = filled.map(ev => ({ wide: !!ev.classes, html: eventSection(ev, tops[ev.id]) }));
  if (open.length) cells.push({ wide: false, html: openSection(open, empty) });
  cells.push({ wide: false, html: enterSection(origin) });
  const lead = empty ? '<p class="empty lead">No one has entered yet. The first entry in each event sets its record.</p>' : '';
  return layout({
    title: 'Records · drawdown',
    description: 'Personal bests from drawdown’s usage ledger, self-reported by the people who set them.',
    current: 'records',
    main: `${head}${lead}<div class="book">\n${pack(cells)}\n</div>`,
  });
}

// One event's top 50 (in each class for return_month).
export function eventPage({ ev, part }) {
  const back = '<a class="back" href="/">All records</a>';
  let body;
  if (ev.classes) {
    body = `<div class="classes">${ev.classes.map(c => {
      const p = part.classes[c.id];
      return `<div class="cls"><h3>${esc(c.title)}</h3>${p.rows.length ? listTable(ev, p.rows, { stack: true }) : '<p class="empty">No entries yet.</p>'}</div>`;
    }).join('')}</div>`;
  } else {
    body = part.rows.length ? listTable(ev, part.rows, { head: true, extra: true }) : '<p class="empty">No entries yet. The first entry sets the record.</p>';
  }
  return layout({
    title: `${ev.title} · drawdown records`,
    description: ev.caption,
    current: '',
    main: `<div class="view-head">${back}<h1>${esc(ev.title)}</h1><p>${esc(ev.caption)} The top 50${ev.classes ? ' in each class' : ''}, self-reported and unverified unless marked.</p></div>
    <section class="block" aria-label="${esc(ev.title)}">${body}</section>`,
  });
}

// One handle's entries.
export function handlePage({ handle, created_at, rows }) {
  const lines = rows.map(r => {
    const ev = EVENT[r.event];
    if (!ev) return '';
    const cls = r.class ? CLASSES.find(c => c.id === r.class) : null;
    const set = esc(when(ev, r.start_date, r.end_date));
    return `<tr>
        <td class="h"><a href="/#${ev.id}">${esc(ev.title)}</a>${cls ? `<small class="keep">${esc(cls.title)}</small>` : ''}<small>${set}</small></td>
        <td class="v num" title="${esc(valueExact(ev, r.value, r.turns))}">${esc(valueText(ev, r.value, { unit: true }))}</td>
        <td class="n">${r.rank === 1 ? '<strong>Record</strong>' : esc(String(r.rank))}</td>
        <td class="dt">${set}</td>
        <td class="ck">${mark(r)}</td>
      </tr>`;
  }).join('');
  const table = rows.length ? `<div class="table-wrap"><table class="list">
      <thead><tr><th>Event</th><th class="n">Value</th><th class="n">Rank</th><th class="dt-h">Set</th><th><span class="sr">Checked</span></th></tr></thead>
      <tbody>${lines}</tbody></table></div>` : '<p class="empty">No entries under this handle.</p>';
  return layout({
    title: `${handle} · drawdown records`,
    description: `Records entered by ${handle}.`,
    current: '',
    main: `<div class="view-head"><a class="back" href="/">All records</a><h1>${esc(handle)}</h1>
      <p>Entered since ${esc(day(created_at.slice(0, 10)))}. Every entry is self-reported from ${esc(handle)}’s own logs and cannot be proven.</p></div>
    <section class="block" aria-label="Entries">${table}</section>`,
  });
}

export function notFoundPage(what) {
  return layout({
    title: 'Not found · drawdown records',
    description: 'Not found.',
    current: '',
    main: `<div class="view-head"><a class="back" href="/">All records</a><h1>Not found</h1><p>${esc(what)}</p></div>`,
  });
}
