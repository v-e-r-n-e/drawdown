// Validation of what `drawdown share` sends. Two layers:
//
// - checkBody: the shape. Anything wrong here refuses the whole request with 400 and an `error`
//   naming the field (`handle`, `entries[2].value`), so a broken client finds out at once.
// - checkEntry: whether one well-formed entry can be true. A failure here rejects only that entry,
//   reported under `rejected` with a reason code, and the rest still count.

import { EVENT, EARLIEST, PROVIDERS, SUBSCRIPTION, MAX_TURNS, TURNS_PER_DAY } from './events.js';

export const HANDLE_RE = /^[a-z0-9][a-z0-9_-]{2,23}$/;

// Handles nobody may claim: names that would read as the board speaking, or as a role.
export const RESERVED = new Set([
  'admin', 'administrator', 'api', 'drawdown', 'anonymous', 'anon', 'root', 'system', 'sysadmin',
  'null', 'undefined', 'none', 'nobody', 'everyone', 'all', 'board', 'records', 'record',
  'leaderboard', 'help', 'about', 'support', 'contact', 'security', 'abuse', 'mod', 'mods',
  'moderator', 'owner', 'staff', 'team', 'official', 'verified', 'unverified', 'me', 'you',
  'www', 'static', 'fonts', 'assets', 'unknown', 'unassigned',
]);
// Any handle starting with these is reserved too (drawdown-team, admin_2, official-fox).
export const RESERVED_PREFIXES = ['drawdown', 'admin', 'official'];

export const LIMITS = {
  bodyBytes: 8 * 1024,
  entries: 32,
  clientChars: 64,
  providers: 8,
};

const TOP_KEYS = ['v', 'handle', 'client', 'entries'];
const ENTRY_KEYS = ['event', 'value', 'start', 'end', 'class', 'providers', 'turns'];
const ENTRY_REQUIRED = ['event', 'value', 'start', 'end', 'providers', 'turns'];

function fail(error, message) { return { error, message }; }
function shortKey(k) { return String(k).slice(0, 40); }
const isObj = x => x !== null && typeof x === 'object' && !Array.isArray(x);

// null when the handle may be claimed, else a sentence saying why not.
export function handleProblem(h, blocked = false) {
  if (typeof h !== 'string') return 'The handle must be a string.';
  if (!HANDLE_RE.test(h)) return 'A handle is 3 to 24 characters: lowercase letters, digits, - and _, starting with a letter or digit.';
  if (blocked || RESERVED.has(h) || RESERVED_PREFIXES.some(p => h.startsWith(p))) return 'That handle is reserved.';
  return null;
}

// The shape of the whole body. Returns { error, message } or { body }.
export function checkBody(b) {
  if (!isObj(b)) return fail('body', 'The body must be a JSON object.');
  for (const k of Object.keys(b)) if (!TOP_KEYS.includes(k)) return fail(shortKey(k), `Unknown field ${shortKey(k)}.`);
  for (const k of TOP_KEYS) if (!Object.hasOwn(b, k)) return fail(k, `The field ${k} is missing.`);
  if (b.v !== 1) return fail('v', 'This board takes version 1 of the share format.');
  const hp = handleProblem(b.handle);
  if (hp) return fail('handle', hp);
  if (typeof b.client !== 'string' || !/^[\x20-\x7e]{1,64}$/.test(b.client)) {
    return fail('client', `The client must be 1 to ${LIMITS.clientChars} printable ASCII characters.`);
  }
  if (!Array.isArray(b.entries)) return fail('entries', 'entries must be an array.');
  if (b.entries.length === 0) return fail('entries', 'There are no entries.');
  if (b.entries.length > LIMITS.entries) return fail('entries', `At most ${LIMITS.entries} entries at a time.`);
  const entries = [];
  for (let i = 0; i < b.entries.length; i++) {
    const e = b.entries[i], at = `entries[${i}]`;
    if (!isObj(e)) return fail(at, `${at} must be an object.`);
    for (const k of Object.keys(e)) if (!ENTRY_KEYS.includes(k)) return fail(`${at}.${shortKey(k)}`, `Unknown field ${shortKey(k)} in ${at}.`);
    for (const k of ENTRY_REQUIRED) if (!Object.hasOwn(e, k)) return fail(`${at}.${k}`, `${at} has no ${k}.`);
    if (typeof e.event !== 'string' || !/^[a-z][a-z0-9_]{0,39}$/.test(e.event)) return fail(`${at}.event`, 'The event must be an event id such as output_day.');
    if (typeof e.value !== 'number' || !Number.isFinite(e.value)) return fail(`${at}.value`, 'The value must be a number.');
    if (typeof e.start !== 'string' || e.start.length > 10) return fail(`${at}.start`, 'start must be a date written YYYY-MM-DD.');
    if (typeof e.end !== 'string' || e.end.length > 10) return fail(`${at}.end`, 'end must be a date written YYYY-MM-DD.');
    const cls = Object.hasOwn(e, 'class') ? e.class : null;
    if (cls !== null && (typeof cls !== 'string' || cls.length > 16)) return fail(`${at}.class`, 'class must be null or a class id such as to-200.');
    if (!Array.isArray(e.providers) || e.providers.length > LIMITS.providers
        || e.providers.some(p => typeof p !== 'string' || p.length > 16)) {
      return fail(`${at}.providers`, 'providers must be a list of provider ids such as claude.');
    }
    if (!Number.isSafeInteger(e.turns) || e.turns < 0 || e.turns > MAX_TURNS) return fail(`${at}.turns`, 'turns must be a whole number of billed turns.');
    entries.push({ event: e.event, value: e.value, start: e.start, end: e.end, class: cls, providers: e.providers, turns: e.turns });
  }
  return { body: { handle: b.handle, client: b.client, entries } };
}

/* ------------------------------------------------------------------ dates */

const DATE_RE = /^(\d{4})-(\d{2})-(\d{2})$/;
// Days since 1970-01-01 for a real calendar date written YYYY-MM-DD, else null.
export function dayNumber(s) {
  const m = DATE_RE.exec(s);
  if (!m) return null;
  const y = +m[1], mo = +m[2], d = +m[3];
  const t = Date.UTC(y, mo - 1, d), back = new Date(t);
  if (back.getUTCFullYear() !== y || back.getUTCMonth() !== mo - 1 || back.getUTCDate() !== d) return null;
  return t / 86_400_000;
}
export function dateOf(day) { return new Date(day * 86_400_000).toISOString().slice(0, 10); }
// The latest calendar date anywhere on Earth at this instant (UTC+14), as a day number. Dates in
// an entry are the entrant's local dates, which can run up to 14 hours ahead of UTC.
export function latestToday(nowMs) { return Math.floor((nowMs + 14 * 3_600_000) / 86_400_000); }
function monthOf(day) { const d = new Date(day * 86_400_000); return [d.getUTCFullYear(), d.getUTCMonth()]; }
function lastOfMonth(y, m) { return Date.UTC(y, m + 1, 0) / 86_400_000; }

function reject(reason, message) { return { reason, message }; }

// How start and end must relate for each kind of period. Returns null or a rejection.
function checkPeriod(ev, s, e, value, today) {
  const span = e - s; // 0 for a single day
  switch (ev.period) {
    case 'day':
      if (span !== 0) return reject('period', 'A one-day record starts and ends on the same date.');
      break;
    case 'week':
      if (span !== 6) return reject('period', 'A seven-day record ends six days after it starts.');
      break;
    case 'month': {
      const [y, m] = monthOf(s);
      if (Date.UTC(y, m, 1) / 86_400_000 !== s) return reject('period', 'A month record starts on the first of the month.');
      if (e > lastOfMonth(y, m)) return reject('period', 'A month record ends in the month it starts.');
      break;
    }
    case 'full_month': {
      const [y, m] = monthOf(s);
      if (Date.UTC(y, m, 1) / 86_400_000 !== s || e !== lastOfMonth(y, m)) {
        return reject('period', 'This record covers one whole calendar month, from the first to its last day.');
      }
      if (e >= today) return reject('period', 'This record needs a month that has ended.');
      break;
    }
    case 'session':
      if (span > 366) return reject('period', 'A session longer than a year is not accepted.');
      break;
    case 'streak':
      if (span + 1 !== value) return reject('period', 'A streak’s dates must span exactly its number of days.');
      break;
    case 'windows':
      if (span < 20 || span > 366) return reject('period', 'Four weekly windows span at least 20 days and at most a year.');
      break;
  }
  return null;
}

function roundValue(ev, v) {
  if (ev.value === 'int') return v;
  return Math.round(v * 100) / 100;
}

// Whether one well-formed entry can be true. Returns { entry } (normalized) or { reason, message }.
// `seen` collects event/class keys already accepted in this body.
export function checkEntry(raw, nowMs, seen) {
  const ev = EVENT[raw.event];
  if (!ev) return reject('unknown_event', `This board does not have an event called ${raw.event}.`);

  // Class: required and known for classed events, absent for the rest.
  let cls = raw.class;
  if (ev.classes) {
    if (cls === null || !ev.classes.some(c => c.id === cls)) {
      return reject('bad_class', `${ev.id} needs a class: ${ev.classes.map(c => c.id).join(', ')}.`);
    }
  } else if (cls !== null) {
    return reject('bad_class', `${ev.id} has no classes; send class as null.`);
  }
  const key = `${ev.id}/${cls ?? ''}`;
  if (seen.has(key)) return reject('duplicate', 'The same event and class appear twice in one body.');

  // Dates.
  const s = dayNumber(raw.start), e = dayNumber(raw.end);
  if (s === null || e === null) return reject('bad_date', 'start and end must be real dates written YYYY-MM-DD.');
  if (e < s) return reject('date_order', 'The end date is before the start date.');
  const today = latestToday(nowMs);
  // A month in progress may give its last day as the end; every other end must have happened.
  const endsInFuture = ev.period === 'month' ? s > today : e > today;
  if (endsInFuture) return reject('future_date', 'The dates are in the future.');
  if (s < dayNumber(EARLIEST)) return reject('too_old', `Entries start on or after ${EARLIEST}.`);

  // Value.
  const value = roundValue(ev, raw.value);
  if (ev.value === 'int' && !Number.isInteger(raw.value)) return reject('value', `${ev.id} is a whole number.`);
  if (!(value >= ev.min) || value > ev.max) return reject('value', `${ev.id} must be between ${ev.min} and ${ev.max.toLocaleString('en-US')}.`);

  const periodProblem = checkPeriod(ev, s, e, value, today);
  if (periodProblem) return periodProblem;

  // Providers.
  const ps = raw.providers;
  if (ps.length === 0) return reject('providers', 'Name at least one provider that contributed.');
  if (new Set(ps).size !== ps.length) return reject('providers', 'A provider is listed twice.');
  const unknown = ps.find(p => !Object.hasOwn(PROVIDERS, p));
  if (unknown !== undefined) return reject('providers', `Unknown provider ${unknown}.`);
  if (ev.providers === 'local' && ps.some(p => p !== 'local')) return reject('providers', `${ev.id} counts local models only.`);
  if (ev.providers === 'paid' && ps.includes('local')) return reject('providers', `${ev.id} does not count local models; they have their own record.`);
  if (ev.providers === 'subscription' && ps.some(p => !SUBSCRIPTION.includes(p))) return reject('providers', `${ev.id} counts subscriptions only.`);

  // Turns: the evidence the value rests on.
  const t = raw.turns, days = e - s + 1;
  if (t < 1) return reject('turns', 'A record rests on at least one billed turn.');
  if (t > TURNS_PER_DAY * days) return reject('turns', 'More turns than the period could hold.');
  if (ev.perTurn && value > t * ev.perTurn) return reject('turns', 'The value is more than its turns could hold.');
  if (ev.turnsAtLeastValue && t < value) return reject('turns', `${ev.id} cannot be larger than the turns behind it.`);

  seen.add(key);
  return {
    entry: {
      event: ev.id, class: cls, value, start: raw.start, end: raw.end,
      providers: [...ps].sort(), turns: t,
    },
  };
}
