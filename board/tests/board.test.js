// GET /api/board and GET /api/handle/<handle>: shapes, the top 50, ranking and ties.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { setup, entry, body, freshIp } from './helpers.js';
import { EVENTS } from '../src/events.js';
import { ranked } from '../src/store.js';

const CONTRACT_IDS = ['output_day', 'output_week', 'output_month', 'value_day', 'session_output', 'session_turns',
  'streak_days', 'return_month', 'quota_used', 'local_output_day'];

test('GET /api/board lists every event of the contract, with an empty list for each when empty', async () => {
  const { call } = setup();
  const r = await call('GET', '/api/board');
  assert.equal(r.status, 200);
  assert.deepEqual(Object.keys(r.json), ['events', 'records']);
  assert.deepEqual(r.json.events.map(e => e.id), CONTRACT_IDS);
  assert.deepEqual(r.json.events[0], { id: 'output_day', title: 'Most output in a day', unit: 'tokens' });
  assert.deepEqual(r.json.events.find(e => e.id === 'return_month').classes, ['to-20', 'to-100', 'to-200', 'over-200']);
  assert.ok(r.json.events.filter(e => e.id !== 'return_month').every(e => !('classes' in e)));
  assert.deepEqual(Object.keys(r.json.records), CONTRACT_IDS);
  assert.ok(Object.values(r.json.records).every(l => Array.isArray(l) && l.length === 0));
  assert.equal(r.headers.get('access-control-allow-origin'), '*');
  assert.match(r.headers.get('cache-control'), /^public, max-age=\d+$/);
});

test('records carry exactly the contract fields; ranks are 1 + entries strictly better', async () => {
  const { call } = setup();
  const vals = [['ash-grove', 500], ['quiet-fox', 900], ['mat-cutter', 700], ['slow-heron', 700], ['tin-lantern', 100]];
  for (const [h, v] of vals) {
    await call('POST', '/api/submit', { body: body(h, [entry({ event: 'session_turns', value: v, turns: v, start: '2026-11-02', end: '2026-11-02' })]), ip: freshIp() });
  }
  const r = await call('GET', '/api/board?event=session_turns');
  assert.deepEqual(r.json.events.map(e => e.id), ['session_turns']);
  assert.deepEqual(Object.keys(r.json.records), ['session_turns']);
  const list = r.json.records.session_turns;
  assert.deepEqual(Object.keys(list[0]), ['rank', 'handle', 'value', 'start', 'end', 'class', 'submitted_at', 'verified']);
  assert.deepEqual(list.map(x => [x.rank, x.handle, x.value]), [
    [1, 'quiet-fox', 900], [2, 'mat-cutter', 700], [2, 'slow-heron', 700], [4, 'ash-grove', 500], [5, 'tin-lantern', 100],
  ]);
  assert.deepEqual(list[0], { rank: 1, handle: 'quiet-fox', value: 900, start: '2026-11-02', end: '2026-11-02', class: null, submitted_at: '2026-12-10T12:00:00Z', verified: false });
});

test('ties go to the record set first, then to the earlier entry', async () => {
  const ctx = setup();
  const send = (h, end) => ctx.call('POST', '/api/submit', { body: body(h, [entry({ value: 5_000_000, start: end, end })]), ip: freshIp() });
  await send('later-set', '2026-11-20');
  await send('first-set', '2026-11-01');
  ctx.setNow(Date.UTC(2026, 11, 10, 13));
  await send('same-day-late', '2026-11-20');
  const list = (await ctx.call('GET', '/api/board?event=output_day')).json.records.output_day;
  assert.deepEqual(list.map(x => [x.rank, x.handle]), [[1, 'first-set'], [1, 'later-set'], [1, 'same-day-late']]);
});

test('the rank in a submit response counts only better entries', async () => {
  const { call } = setup();
  await call('POST', '/api/submit', { body: body('a-one', [entry({ value: 9_000_000 })]), ip: freshIp() });
  await call('POST', '/api/submit', { body: body('a-two', [entry({ value: 7_000_000 })]), ip: freshIp() });
  const r = await call('POST', '/api/submit', { body: body('a-three', [entry({ value: 7_000_000 })]), ip: freshIp() });
  assert.equal(r.json.accepted[0].rank, 2);
});

test('the board holds the top 50 of each event, and of each class of return_month', async () => {
  const { db, call } = setup();
  // Straight into the database: 60 handles is more than the claim limits allow one client.
  const ins = db.raw.prepare('INSERT INTO handles VALUES (?, ?, ?, ?)');
  const ent = db.raw.prepare("INSERT INTO entries VALUES (?, ?, ?, ?, ?, ?, 'claude', 10, 't', '2026-12-01T00:00:00Z', 0)");
  for (let i = 0; i < 60; i++) {
    const h = `fill-${String(i).padStart(2, '0')}`;
    ins.run(h, 'f'.repeat(64), '2026-12-01T00:00:00Z', '2026-12-01T00:00:00Z');
    ent.run(h, 'output_day', '', 1000 + i, '2026-11-14', '2026-11-14');
    ent.run(h, 'return_month', i % 2 ? 'to-20' : 'over-200', 2 + i, '2026-10-01', '2026-10-31');
    if (i < 3) ent.run(h, 'return_month', 'to-100', 5, '2026-10-01', '2026-10-31');
  }
  const r = (await call('GET', '/api/board')).json.records;
  assert.equal(r.output_day.length, 50);
  assert.equal(r.output_day[0].handle, 'fill-59');
  assert.equal(r.output_day[49].value, 1010);
  const byClass = c => r.return_month.filter(x => x.class === c);
  assert.equal(byClass('to-20').length, 30);
  assert.equal(byClass('over-200').length, 30);
  assert.deepEqual(byClass('to-100').map(x => x.rank), [1, 1, 1]);
  assert.equal(byClass('to-200').length, 0);
  // Grouped by class, in class order, each ranked within its class.
  assert.deepEqual([...new Set(r.return_month.map(x => x.class))], ['to-20', 'to-100', 'over-200']);
  assert.equal(byClass('over-200')[0].rank, 1);
});

test('GET /api/board?event= with an unknown event is 400 naming the field', async () => {
  const { call } = setup();
  const r = await call('GET', '/api/board?event=pole_vault');
  assert.deepEqual([r.status, r.json.error], [400, 'event']);
});

test('GET /api/handle/<handle> returns that handle’s entries with ranks', async () => {
  const { call } = setup();
  await call('POST', '/api/submit', { body: body('mat-cutter', [entry({ value: 30_000_000, turns: 9000 })]), ip: freshIp() });
  await call('POST', '/api/submit', {
    body: body('quiet-fox', [
      entry({ event: 'return_month', class: 'to-200', value: 17.84, start: '2026-10-01', end: '2026-10-31', providers: ['codex', 'claude'], turns: 40_000 }),
      entry(),
    ]),
    ip: freshIp(),
  });
  const r = await call('GET', '/api/handle/quiet-fox');
  assert.equal(r.status, 200);
  assert.deepEqual(Object.keys(r.json), ['handle', 'created_at', 'entries']);
  assert.deepEqual(r.json.entries.map(e => [e.event, e.class, e.rank]), [['output_day', null, 2], ['return_month', 'to-200', 1]]);
  assert.deepEqual(r.json.entries[1].providers, ['claude', 'codex']);
  assert.equal(r.json.entries[1].value, 17.84);
  assert.equal((await call('GET', '/api/handle/nobody-here')).status, 404);
  assert.equal((await call('GET', '/api/handle/NOT%20A%20HANDLE')).status, 400);
  assert.equal((await call('GET', '/api/handle/%E0%A4%A')).status, 400);
});

test('every event in the table has the fields the page and the API need', () => {
  for (const e of EVENTS) {
    for (const k of ['id', 'title', 'unit', 'value', 'providers', 'period', 'min', 'max', 'caption', 'column']) assert.ok(e[k] !== undefined, `${e.id}.${k}`);
  }
});

test('ranked() shares ranks between equal values and marks ties', () => {
  const out = ranked([{ value: 9 }, { value: 7 }, { value: 7 }, { value: 5 }], { value: 5 });
  assert.deepEqual(out.map(r => [r.rank, r.tied]), [[1, false], [2, true], [2, true], [4, true]]);
});

test('wrong methods and unknown API paths', async () => {
  const { call } = setup();
  assert.equal((await call('GET', '/api/submit')).status, 405);
  assert.equal((await call('POST', '/api/board', { body: {} })).status, 405);
  assert.equal((await call('PUT', '/api/handle/quiet-fox', { body: {} })).status, 405);
  assert.equal((await call('GET', '/api/nothing')).status, 404);
  assert.equal((await call('POST', '/')).status, 405);
});
