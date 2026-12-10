// Every validation rule: the request-level ones (400 naming the field, 413, 415) and the
// per-entry ones (rejected with a reason code).
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { setup, entry, body, freshIp, NOW } from './helpers.js';
import { checkEntry, dayNumber, latestToday } from '../src/validate.js';

async function submit(ctx, b, opts = {}) {
  return ctx.call('POST', '/api/submit', { body: b, ip: freshIp(), ...opts });
}

test('the body is capped at 8 KB, with or without Content-Length', async () => {
  const ctx = setup();
  const big = JSON.stringify(body('quiet-fox', [entry()])) + ' '.repeat(8 * 1024);
  let r = await submit(ctx, big);
  assert.deepEqual([r.status, r.json.error], [413, 'too_large']);
  // A declared length over the cap is refused before anything is read.
  r = await submit(ctx, JSON.stringify(body('quiet-fox', [entry()])), { headers: { 'Content-Length': '9000' } });
  assert.equal(r.status, 413);
  // A stream with no length is cut off as it arrives.
  const stream = new ReadableStream({ start(c) { for (let i = 0; i < 20; i++) c.enqueue(new TextEncoder().encode('x'.repeat(1024))); c.close(); } });
  const res = await ctx.app.fetch(new Request('http://board.test/api/submit', { method: 'POST', headers: { 'Content-Type': 'application/json', 'CF-Connecting-IP': freshIp() }, body: stream, duplex: 'half' }), ctx.env);
  assert.equal(res.status, 413);
  // Just under the cap is fine.
  const pad = JSON.stringify(body('quiet-fox', [entry()]));
  r = await submit(ctx, pad + ' '.repeat(8 * 1024 - pad.length));
  assert.equal(r.status, 200);
});

test('the body must be application/json', async () => {
  const ctx = setup();
  for (const ct of ['text/plain', 'application/x-www-form-urlencoded', 'multipart/form-data; boundary=x', null]) {
    const r = await submit(ctx, body('quiet-fox', [entry()]), { contentType: ct });
    assert.deepEqual([r.status, r.json.error], [415, 'content_type'], String(ct));
  }
  const r = await submit(ctx, body('quiet-fox', [entry()]), { contentType: 'application/json; charset=utf-8' });
  assert.equal(r.status, 200);
});

test('malformed bodies are 400 with error naming the field', async () => {
  const ctx = setup();
  const e = entry();
  const cases = [
    ['{not json', 'body'],
    ['[1,2]', 'body'],
    ['null', 'body'],
    [new Uint8Array([0x7b, 0xff, 0x7d]), 'body'], // not UTF-8
    [{ ...body('quiet-fox', [e]), extra: 1 }, 'extra'],
    [`{"__proto__":{"v":1},${JSON.stringify(body('quiet-fox', [e])).slice(1)}`, '__proto__'],
    [(() => { const b = body('quiet-fox', [e]); delete b.client; return b; })(), 'client'],
    [body('quiet-fox', [e], { v: 2 }), 'v'],
    [body('quiet-fox', [e], { v: '1' }), 'v'],
    [body('quiet-fox', [e], { client: '' }), 'client'],
    [body('quiet-fox', [e], { client: 'x'.repeat(65) }), 'client'],
    [body('quiet-fox', [e], { client: 'drawdown\n0.1' }), 'client'],
    [body('quiet-fox', [e], { client: 7 }), 'client'],
    [body('quiet-fox', {}), 'entries'],
    [body('quiet-fox', []), 'entries'],
    [body('quiet-fox', Array.from({ length: 33 }, () => e)), 'entries'],
    [body('quiet-fox', [7]), 'entries[0]'],
    [body('quiet-fox', [e, [e]]), 'entries[1]'],
    [body('quiet-fox', [{ ...e, project: '/home/u/project' }]), 'entries[0].project'],
    [body('quiet-fox', [(({ turns, ...rest }) => rest)(e)]), 'entries[0].turns'],
    [body('quiet-fox', [{ ...e, event: 7 }]), 'entries[0].event'],
    [body('quiet-fox', [{ ...e, event: 'Output Day' }]), 'entries[0].event'],
    [body('quiet-fox', [{ ...e, value: '18234567' }]), 'entries[0].value'],
    [body('quiet-fox', [{ ...e, value: null }]), 'entries[0].value'],
    [body('quiet-fox', [{ ...e, start: 20261114 }]), 'entries[0].start'],
    [body('quiet-fox', [{ ...e, end: '2026-11-14T00:00:00Z' }]), 'entries[0].end'],
    [body('quiet-fox', [{ ...e, class: 3 }]), 'entries[0].class'],
    [body('quiet-fox', [{ ...e, providers: 'claude' }]), 'entries[0].providers'],
    [body('quiet-fox', [{ ...e, providers: [1] }]), 'entries[0].providers'],
    [body('quiet-fox', [{ ...e, providers: Array(9).fill('claude') }]), 'entries[0].providers'],
    [body('quiet-fox', [{ ...e, turns: 1.5 }]), 'entries[0].turns'],
    [body('quiet-fox', [{ ...e, turns: -1 }]), 'entries[0].turns'],
    [body('quiet-fox', [{ ...e, turns: 1e12 }]), 'entries[0].turns'],
  ];
  for (const [b, field] of cases) {
    const r = await submit(ctx, typeof b === 'string' || b instanceof Uint8Array ? b : JSON.stringify(b));
    assert.equal(r.status, 400, `${field}: ${r.text}`);
    assert.equal(r.json.ok, false);
    assert.equal(r.json.error, field);
    assert.equal(typeof r.json.message, 'string');
  }
});

test('handles follow the rule and the reserved list', async () => {
  const ctx = setup();
  const bad = ['ab', 'a'.repeat(25), 'Quiet-fox', '-fox', '_fox', 'quiet fox', 'quïet', 'fox!', '<script>', 'a/b', '', 'foх',
    'admin', 'api', 'drawdown', 'anonymous', 'root', 'drawdown-team', 'admin_2', 'official-fox'];
  for (const h of bad) {
    const r = await submit(ctx, body(h, [entry()]));
    assert.deepEqual([r.status, r.json.error], [400, 'handle'], h);
  }
  const nonString = await submit(ctx, body(42, [entry()]));
  assert.deepEqual([nonString.status, nonString.json.error], [400, 'handle']);
  for (const h of ['abc', 'a'.repeat(24), '0day', 'oak_and_ash', 'night-owl-42', 'adm']) {
    const r = await submit(ctx, body(h, [entry()]));
    assert.equal(r.status, 200, h);
  }
});

// The per-entry rules, straight against checkEntry. 10 Dec 2026, 12:00 UTC.
const reason = (over, now = NOW) => { const r = checkEntry({ ...entry(), ...over }, now, new Set()); return r.entry ? 'ok' : r.reason; };

test('entries: known events and classes only', () => {
  assert.equal(reason({ event: 'high_jump' }), 'unknown_event');
  assert.equal(reason({ class: 'to-200' }), 'bad_class');
  const rm = { event: 'return_month', value: 17.8, start: '2026-10-01', end: '2026-10-31', providers: ['claude'] };
  assert.equal(reason({ ...rm, class: null }), 'bad_class');
  assert.equal(reason({ ...rm, class: 'to-50' }), 'bad_class');
  for (const c of ['to-20', 'to-100', 'to-200', 'over-200']) assert.equal(reason({ ...rm, class: c }), 'ok');
  const seen = new Set();
  assert.ok(checkEntry(entry(), NOW, seen).entry);
  assert.equal(checkEntry(entry({ value: 9 }), NOW, seen).reason, 'duplicate');
  assert.ok(checkEntry({ ...entry(), ...rm, class: 'to-20' }, NOW, seen).entry);
  assert.ok(checkEntry({ ...entry(), ...rm, class: 'to-100' }, NOW, seen).entry); // another class is another row
});

test('entries: dates parse, are ordered, not in the future, not before 2023', () => {
  assert.equal(reason({ start: '2026-02-30', end: '2026-02-30' }), 'bad_date');
  assert.equal(reason({ start: '2026-13-01', end: '2026-13-01' }), 'bad_date');
  assert.equal(reason({ start: '26-11-14', end: '26-11-14' }), 'bad_date');
  assert.equal(reason({ start: '2026-11-1', end: '2026-11-1' }), 'bad_date');
  assert.equal(reason({ event: 'session_output', value: 10, start: '2026-11-15', end: '2026-11-14' }), 'date_order');
  assert.equal(reason({ start: '2022-12-31', end: '2022-12-31' }), 'too_old');
  assert.equal(reason({ start: '2023-01-01', end: '2023-01-01' }), 'ok');
  // Local dates may run 14 hours ahead of UTC: at 12:00 UTC on the 10th it is already the 11th in
  // Kiribati, never the 12th.
  assert.equal(reason({ start: '2026-12-11', end: '2026-12-11' }), 'ok');
  assert.equal(reason({ start: '2026-12-12', end: '2026-12-12' }), 'future_date');
  assert.equal(reason({ start: '2026-12-11', end: '2026-12-11' }, Date.UTC(2026, 11, 10, 9, 0)), 'future_date');
  assert.equal(latestToday(NOW), dayNumber('2026-12-11'));
});

test('entries: each period has the right length', () => {
  assert.equal(reason({ start: '2026-11-13', end: '2026-11-14' }), 'period'); // a day is one date
  assert.equal(reason({ event: 'local_output_day', providers: ['local'], start: '2026-11-13', end: '2026-11-14' }), 'period');
  const wk = { event: 'output_week', value: 80_000_000 };
  assert.equal(reason({ ...wk, start: '2026-11-08', end: '2026-11-14' }), 'ok');
  assert.equal(reason({ ...wk, start: '2026-11-07', end: '2026-11-14' }), 'period');
  assert.equal(reason({ ...wk, start: '2026-11-09', end: '2026-11-14' }), 'period');
  const mo = { event: 'output_month', value: 300_000_000, turns: 100_000 };
  assert.equal(reason({ ...mo, start: '2026-11-01', end: '2026-11-30' }), 'ok');
  assert.equal(reason({ ...mo, start: '2026-11-02', end: '2026-11-30' }), 'period');
  assert.equal(reason({ ...mo, start: '2026-11-01', end: '2026-12-01' }), 'period');
  assert.equal(reason({ ...mo, start: '2026-12-01', end: '2026-12-31' }), 'ok'); // in progress, given to its last day
  assert.equal(reason({ ...mo, start: '2026-12-01', end: '2026-12-09' }), 'ok');
  assert.equal(reason({ ...mo, start: '2027-01-01', end: '2027-01-31' }), 'future_date');
  const rm = { event: 'return_month', class: 'to-200', value: 17.8, providers: ['claude'] };
  assert.equal(reason({ ...rm, start: '2026-11-01', end: '2026-11-30' }), 'ok');
  assert.equal(reason({ ...rm, start: '2026-11-01', end: '2026-11-29' }), 'period');
  assert.equal(reason({ ...rm, start: '2026-12-01', end: '2026-12-31' }), 'future_date');
  assert.equal(reason({ ...rm, start: '2026-11-01', end: '2026-11-30' }, Date.UTC(2026, 10, 30, 9)), 'period'); // November not over anywhere yet
  const st = { event: 'streak_days', value: 30, turns: 3000 };
  assert.equal(reason({ ...st, start: '2026-11-01', end: '2026-11-30' }), 'ok');
  assert.equal(reason({ ...st, start: '2026-11-01', end: '2026-11-29' }), 'period');
  const q = { event: 'quota_used', value: 97.25, providers: ['claude'], turns: 4000 };
  assert.equal(reason({ ...q, start: '2026-10-20', end: '2026-11-16' }), 'ok');
  assert.equal(reason({ ...q, start: '2026-11-01', end: '2026-11-16' }), 'period');
  const s = { event: 'session_output', value: 2_000_000, turns: 800 };
  assert.equal(reason({ ...s, start: '2026-11-01', end: '2026-11-03' }), 'ok');
  assert.equal(reason({ ...s, start: '2025-01-01', end: '2026-11-03' }), 'period');
});

test('entries: providers must fit the event', () => {
  assert.equal(reason({ providers: [] }), 'providers');
  assert.equal(reason({ providers: ['claude', 'claude'] }), 'providers');
  assert.equal(reason({ providers: ['openai'] }), 'providers');
  assert.equal(reason({ providers: ['claude', 'local'] }), 'providers');
  assert.equal(reason({ providers: ['api'] }), 'ok');
  assert.equal(reason({ event: 'local_output_day', providers: ['local'] }), 'ok');
  assert.equal(reason({ event: 'local_output_day', providers: ['local', 'api'] }), 'providers');
  const rm = { event: 'return_month', class: 'to-20', value: 4, start: '2026-11-01', end: '2026-11-30' };
  assert.equal(reason({ ...rm, providers: ['codex', 'agy'] }), 'ok');
  assert.equal(reason({ ...rm, providers: ['codex', 'api'] }), 'providers');
  assert.equal(reason({ event: 'quota_used', value: 90, start: '2026-10-20', end: '2026-11-16', providers: ['api'] }), 'providers');
});

test('entries: values within bounds, whole where they should be', () => {
  assert.equal(reason({ value: 0 }), 'value');
  assert.equal(reason({ value: -5 }), 'value');
  assert.equal(reason({ value: 1.5 }), 'value');
  assert.equal(reason({ value: 1e9 + 1, turns: 1_000_000 }), 'value');
  assert.equal(reason({ value: 1e9, turns: 1_000_000 }), 'ok');
  assert.equal(reason({ event: 'value_day', value: 0.004 }), 'value'); // rounds to $0.00
  assert.equal(reason({ event: 'value_day', value: 250_001, turns: 1_000_000 }), 'value');
  assert.equal(checkEntry({ ...entry(), event: 'value_day', value: 1234.567 }, NOW, new Set()).entry.value, 1234.57);
  assert.equal(reason({ event: 'quota_used', value: 100.5, start: '2026-10-20', end: '2026-11-16', providers: ['claude'] }), 'value');
  assert.equal(reason({ event: 'return_month', class: 'to-20', value: 1001, start: '2026-11-01', end: '2026-11-30', providers: ['claude'] }), 'value');
  assert.equal(reason({ event: 'streak_days', value: 3001, start: '2023-01-01', end: '2026-11-30' }), 'value');
});

test('entries: the turns behind a value must be able to hold it', () => {
  assert.equal(reason({ turns: 0 }), 'turns');
  assert.equal(reason({ value: 18_234_567, turns: 50 }), 'turns'); // 364,691 output tokens a turn
  assert.equal(reason({ value: 2_560_000, turns: 10 }), 'ok'); // 256,000 a turn is the limit
  assert.equal(reason({ turns: 2_000_001 }), 'turns'); // more than a day can hold
  assert.equal(reason({ event: 'value_day', value: 5001, turns: 10 }), 'turns'); // over $500 a turn
  assert.equal(reason({ event: 'session_turns', value: 500, turns: 499, start: '2026-11-01', end: '2026-11-01' }), 'turns');
  assert.equal(reason({ event: 'streak_days', value: 30, turns: 29, start: '2026-11-01', end: '2026-11-30' }), 'turns');
});

test('a body whose every entry is rejected lists why, and stores nothing', async () => {
  const ctx = setup();
  const r = await submit(ctx, body('quiet-fox', [entry({ value: 0 }), entry({ event: 'nope' })]));
  assert.equal(r.status, 400);
  assert.equal(r.json.error, 'entries');
  assert.deepEqual(r.json.rejected.map(x => x.reason), ['value', 'unknown_event']);
  assert.equal(ctx.db.raw.prepare('SELECT COUNT(*) AS n FROM handles').get().n, 0);
});
