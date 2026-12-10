// How values and dates read on the page. Plain functions, tested in test/format.test.js.

const SHORT = ['Jan', 'Feb', 'Mar', 'Apr', 'May', 'Jun', 'Jul', 'Aug', 'Sep', 'Oct', 'Nov', 'Dec'];
const LONG = ['January', 'February', 'March', 'April', 'May', 'June', 'July', 'August', 'September', 'October', 'November', 'December'];

export function esc(s) {
  return String(s ?? '').replace(/[&<>"']/g, c => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' }[c]));
}

export function commas(n, digits = 0) {
  return Number(n).toLocaleString('en-US', { minimumFractionDigits: digits, maximumFractionDigits: digits });
}

// 18234567 -> 18.23M, 1204000000 -> 1.20B, 812400 -> 812.4K. The exact figure goes in a title.
export function tokens(n) {
  n = Number(n);
  if (n >= 999_995_000) return (n / 1e9).toFixed(2) + 'B';
  if (n >= 999_950) return (n / 1e6).toFixed(2) + 'M';
  if (n >= 1_000) return (n / 1e3).toFixed(1) + 'K';
  return String(Math.round(n));
}
export const usd = n => '$' + commas(n, 2);
export const ratio = n => Number(n).toFixed(1) + '×';
export const percent = n => Number(n).toFixed(1).replace(/\.0$/, '') + '%';

function parts(s) {
  const [y, m, d] = String(s).split('-').map(Number);
  return { y, m: m - 1, d };
}
// 14 Nov 2026
export function day(s) { const p = parts(s); return `${p.d} ${SHORT[p.m]} ${p.y}`; }
// November 2026
export function month(s) { const p = parts(s); return `${LONG[p.m]} ${p.y}`; }
// 8–14 Nov 2026, 28 Oct – 3 Nov 2026, 28 Dec 2025 – 3 Jan 2026
export function range(a, b) {
  if (a === b) return day(a);
  const x = parts(a), y = parts(b);
  if (x.y === y.y && x.m === y.m) return `${x.d}–${y.d} ${SHORT[y.m]} ${y.y}`;
  if (x.y === y.y) return `${x.d} ${SHORT[x.m]} – ${y.d} ${SHORT[y.m]} ${y.y}`;
  return `${day(a)} – ${day(b)}`;
}
// When a record was set, in the form its period calls for.
export function when(ev, start, end) {
  if ((ev.period === 'month' || ev.period === 'full_month') && start.endsWith('-01') && start.slice(0, 7) === end.slice(0, 7)) return month(start);
  return range(start, end);
}

const UNIT_WORD = { tokens: 'output tokens', turns: 'turns', days: 'days' };

// The value as it reads in a table cell. `unit` adds the word for counts of turns and days, for
// tables whose column heading does not already say it.
export function valueText(ev, v, { unit = false } = {}) {
  switch (ev.unit) {
    case 'tokens': return tokens(v);
    case 'usd': return usd(v);
    case 'ratio': return ratio(v);
    case 'percent': return percent(v);
    case 'turns': case 'days': return commas(v) + (unit ? ` ${v === 1 ? UNIT_WORD[ev.unit].slice(0, -1) : UNIT_WORD[ev.unit]}` : '');
    default: return commas(v);
  }
}
// The value as the large record figure, with its unit set small.
export function valueHtml(ev, v) {
  switch (ev.unit) {
    case 'tokens': { const t = tokens(v); return /[KMB]$/.test(t) ? `${t.slice(0, -1)}<small>${t.slice(-1)}</small>` : t; }
    case 'usd': return `<small>$</small>${commas(v, 2)}`;
    case 'ratio': return `${Number(v).toFixed(1)}<small>×</small>`;
    case 'percent': return `${Number(v).toFixed(1).replace(/\.0$/, '')}<small>%</small>`;
    case 'turns': case 'days': return `${commas(v)}<small> ${v === 1 ? UNIT_WORD[ev.unit].slice(0, -1) : UNIT_WORD[ev.unit]}</small>`;
    default: return commas(v);
  }
}
// The exact figure and what it rests on, for a title attribute.
export function valueExact(ev, v, turns) {
  const from = turns ? `, from ${commas(turns)} ${turns === 1 ? 'turn' : 'turns'}` : '';
  switch (ev.unit) {
    case 'tokens': return `${commas(v)} output tokens${from}`;
    case 'usd': return `${usd(v)} at API rates${from}`;
    case 'ratio': return `${commas(v, 2)} times what the subscriptions cost${from}`;
    case 'percent': return `${commas(v, 2)}% of the weekly limit used, on average${from}`;
    case 'turns': return `${commas(v)} turns`;
    case 'days': return `${commas(v)} days in a row${from}`;
    default: return commas(v);
  }
}
