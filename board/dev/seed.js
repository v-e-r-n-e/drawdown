// Invented entries for looking at the board locally. Every handle and figure here is made up.
// Entries go in through the board's own submit endpoint, so they pass the same validation.
//
//   full   about sixty handles across every event, a few ties, one entry checked by an admin
//   one    a single handle with a single entry
//   empty  nothing

import { createApp } from '../src/app.js';
import { setVerified } from '../src/store.js';

const HANDLES = [
  'quiet-fox', 'mat-cutter', 'slow-heron', 'tin-lantern', 'oak_and_ash', 'paper-crane', 'night-owl-42',
  'redwood-7', 'bluegill', 'kettle-drum', 'low-tide', 'granite-bay', 'ember_9', 'stray-comet', 'plain-loaf',
  'sea-glass', 'fog-lamp', 'cobalt-moth', 'wren-house', 'dry-creek', 'salt-marsh', 'brass-key',
  'pine-needle', 'hollow-reed', 'iron-gate', 'field-mouse', 'the-very-long-handle-x24', 'copper-kettle',
  'alder', 'quill-and-ink', 'north-ridge', 'glass-harp', 'small-hours', 'ash-grove', 'river-stone',
  'tallow', 'linen-press', 'vane', 'kiln-9', 'marsh-hen', 'slate-roof', 'gull-cry', 'orchard-row',
  'cinder', 'moss-bank', 'tern', 'lath-and-plaster', 'red-kite', 'chalk-line', 'damson', 'weir',
  'hob-nail', 'sand-martin', 'spindle', 'oxbow', 'yew-hedge', 'larch', 'tide-pool', 'wick', 'clay-pit',
];

// A small seeded generator, so a seed looks the same every time.
function rng(seed) {
  return () => {
    seed |= 0; seed = (seed + 0x6d2b79f5) | 0;
    let t = Math.imul(seed ^ (seed >>> 15), 1 | seed);
    t = (t + Math.imul(t ^ (t >>> 7), 61 | t)) ^ t;
    return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
  };
}

const DAY = 86_400_000;
const ymd = ms => new Date(ms).toISOString().slice(0, 10);

function entriesFor(i, r, today) {
  const pick = (lo, hi) => lo + (hi - lo) * r();
  const int = (lo, hi) => Math.floor(pick(lo, hi + 1));
  const base = Math.pow(r(), 1.6) * 0.92 + 0.06; // most people modest, a few heavy
  let skill = base;
  const reroll = () => { skill = Math.min(1, base * pick(0.5, 1.5)); }; // each event its own day
  const daysAgo = n => today - n * DAY;
  const paid = () => {
    const all = ['claude', 'codex', 'agy', 'api'].filter(() => r() < 0.55);
    return all.length ? all : ['claude'];
  };
  const subs = () => {
    const all = ['claude', 'codex', 'agy'].filter(() => r() < 0.5);
    return all.length ? all : ['codex'];
  };
  const out = [];
  const add = (cond, e) => { if (cond) out.push(e); };

  reroll();
  const dayOut = Math.round(21_000_000 * skill * pick(0.7, 1));
  const dayAt = daysAgo(int(1, 110));
  add(true, { event: 'output_day', value: dayOut, start: ymd(dayAt), end: ymd(dayAt), class: null, providers: paid(), turns: Math.round(dayOut / pick(1800, 5200)) });

  reroll();
  const weekOut = Math.round(21_000_000 * skill * pick(3.6, 5.6));
  const weekEnd = daysAgo(int(1, 100));
  add(r() < 0.9, { event: 'output_week', value: weekOut, start: ymd(weekEnd - 6 * DAY), end: ymd(weekEnd), class: null, providers: paid(), turns: Math.round(weekOut / pick(1800, 5200)) });

  const months = ['2026-08', '2026-09', '2026-10', '2026-11'];
  const ends = { '2026-08': '31', '2026-09': '30', '2026-10': '31', '2026-11': '30' };
  const m = months[int(0, 3)];
  reroll();
  const monthOut = Math.round(21_000_000 * skill * pick(11, 19));
  add(r() < 0.85, { event: 'output_month', value: monthOut, start: `${m}-01`, end: `${m}-${ends[m]}`, class: null, providers: paid(), turns: Math.round(monthOut / pick(1800, 5200)) });

  reroll();
  const usdAt = daysAgo(int(1, 110));
  const usd = Math.round(2400 * skill * pick(0.6, 1) * 100) / 100;
  add(r() < 0.92, { event: 'value_day', value: usd, start: ymd(usdAt), end: ymd(usdAt), class: null, providers: paid(), turns: Math.max(1, Math.round(usd * pick(2, 6))) });

  reroll();
  const sesStart = daysAgo(int(2, 90));
  const sesOut = Math.round(3_100_000 * skill * pick(0.5, 1));
  add(r() < 0.8, { event: 'session_output', value: sesOut, start: ymd(sesStart), end: ymd(sesStart + int(0, 2) * DAY), class: null, providers: paid().slice(0, 1), turns: Math.round(sesOut / pick(900, 2600)) });

  reroll();
  const turns = Math.round(3100 * skill * pick(0.5, 1));
  const tStart = daysAgo(int(2, 90));
  add(r() < 0.8, { event: 'session_turns', value: turns, start: ymd(tStart), end: ymd(tStart + int(0, 3) * DAY), class: null, providers: paid().slice(0, 1), turns });

  reroll();
  const streak = Math.max(3, Math.round(240 * skill * pick(0.4, 1)));
  const sEnd = daysAgo(int(0, 20));
  add(r() < 0.85, { event: 'streak_days', value: streak, start: ymd(sEnd - (streak - 1) * DAY), end: ymd(sEnd), class: null, providers: paid(), turns: streak * int(30, 420) });

  const classes = ['to-20', 'to-100', 'to-200', 'over-200'];
  const cls = classes[Math.min(3, Math.floor(Math.pow(r(), 0.8) * 4))];
  const rm = ['2026-09', '2026-10', '2026-11'][int(0, 2)];
  const ret = Math.round((cls === 'to-20' ? pick(3, 46) : cls === 'to-100' ? pick(2, 31) : cls === 'to-200' ? pick(4, 38) : pick(2, 24)) * 100) / 100;
  add(r() < 0.85, { event: 'return_month', value: ret, start: `${rm}-01`, end: `${rm}-${ends[rm]}`, class: cls, providers: subs(), turns: int(800, 60_000) });

  const qEnd = daysAgo(int(1, 30));
  add(r() < 0.75, { event: 'quota_used', value: Math.round(pick(38, 99.6) * 100) / 100, start: ymd(qEnd - 27 * DAY), end: ymd(qEnd), class: null, providers: subs().slice(0, 1), turns: int(1500, 40_000) });

  const lAt = daysAgo(int(1, 80));
  const lOut = Math.round(9_400_000 * Math.pow(r(), 2) + 120_000);
  add(i % 3 === 0, { event: 'local_output_day', value: lOut, start: ymd(lAt), end: ymd(lAt), class: null, providers: ['local'], turns: Math.round(lOut / pick(600, 2400)) });

  return out;
}

async function send(app, env, i, handle, entries) {
  const res = await app.fetch(new Request('http://127.0.0.1/api/submit', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json', 'CF-Connecting-IP': `10.77.${i >> 8}.${i & 255}` },
    body: JSON.stringify({ v: 1, handle, client: 'drawdown/0.1.0', entries }),
  }), env);
  const out = await res.json();
  if (res.status !== 200 || out.rejected.length) {
    throw new Error(`seed: ${handle} got ${res.status} ${JSON.stringify(out.rejected ?? out)}`);
  }
  return out;
}

export async function seed(db, kind, { now = Date.now() } = {}) {
  const app = createApp({ now: () => now });
  const env = { DB: db };
  if (kind === 'empty') return 0;
  if (kind === 'one') {
    await send(app, env, 1, 'quiet-fox', [
      { event: 'output_day', value: 18_234_567, start: '2026-11-14', end: '2026-11-14', class: null, providers: ['claude', 'codex'], turns: 5123 },
    ]);
    return 1;
  }
  const r = rng(20261210);
  const today = Date.UTC(...ymd(now).split('-').map((x, k) => (k === 1 ? Number(x) - 1 : Number(x))));
  for (let i = 0; i < HANDLES.length; i++) {
    const entries = entriesFor(i, r, today);
    // Two shared marks, so ties show: a shared streak and a shared session.
    if (HANDLES[i] === 'tern' || HANDLES[i] === 'weir') {
      const s = entries.find(e => e.event === 'streak_days');
      if (s) { s.value = 61; s.start = ymd(Date.parse(s.end) - 60 * DAY); }
    }
    if (HANDLES[i] === 'fog-lamp' || HANDLES[i] === 'cinder') {
      const at = HANDLES[i] === 'fog-lamp' ? '2026-11-02' : '2026-11-19';
      const rest = entries.filter(e => e.event !== 'session_turns');
      rest.push({ event: 'session_turns', value: 2453, start: at, end: at, class: null, providers: ['claude'], turns: 2453 });
      entries.splice(0, entries.length, ...rest);
    }
    await send(app, env, i + 1, HANDLES[i], entries);
  }
  await setVerified(db, 'mat-cutter', 'output_day', null, true);
  return HANDLES.length;
}
