// The claim-then-token flow, improving and not improving, taken handles, deletion.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { createHash } from 'node:crypto';
import { setup, entry, body, freshIp } from './helpers.js';
import * as store from '../src/store.js';

const sha = s => createHash('sha256').update(s).digest('hex');

test('the first submit claims a free handle and returns its token once', async () => {
  const { call, db } = setup();
  const r = await call('POST', '/api/submit', { body: body('quiet-fox', [entry()]) });
  assert.equal(r.status, 200);
  assert.deepEqual(Object.keys(r.json), ['ok', 'handle', 'token', 'accepted', 'rejected']);
  assert.equal(r.json.ok, true);
  assert.equal(r.json.handle, 'quiet-fox');
  assert.match(r.json.token, /^ddb_[A-Za-z0-9_-]{43}$/);
  assert.deepEqual(r.json.accepted, [{ event: 'output_day', class: null, value: 18_234_567, best: 18_234_567, rank: 1, improved: true }]);
  assert.deepEqual(r.json.rejected, []);
  assert.equal(r.headers.get('cache-control'), 'no-store');

  // Only the hash is stored, and nothing anywhere in the database holds the token itself.
  const row = db.raw.prepare('SELECT token_hash FROM handles WHERE handle = ?').get('quiet-fox');
  assert.equal(row.token_hash, sha(r.json.token));
  const dump = JSON.stringify(db.raw.prepare('SELECT * FROM handles').all()) + JSON.stringify(db.raw.prepare('SELECT * FROM entries').all());
  assert.ok(!dump.includes(r.json.token));

  // Later submits with the token get no token back.
  const again = await call('POST', '/api/submit', { body: body('quiet-fox', [entry({ value: 18_300_000 })]), token: r.json.token });
  assert.equal(again.status, 200);
  assert.ok(!('token' in again.json));
});

test('a taken handle without its token is refused with 401 handle_taken', async () => {
  const { call } = setup();
  const a = await call('POST', '/api/submit', { body: body('quiet-fox', [entry()]) });
  const b = await call('POST', '/api/submit', { body: body('mat-cutter', [entry()]), ip: freshIp() });
  for (const token of [undefined, 'ddb_' + 'x'.repeat(43), b.json.token, 'not-a-token', a.json.token.slice(0, -1) + (a.json.token.endsWith('A') ? 'B' : 'A')]) {
    const r = await call('POST', '/api/submit', { body: body('quiet-fox', [entry({ value: 99_000_000 })]), token, ip: freshIp() });
    assert.equal(r.status, 401, `token ${token}`);
    assert.deepEqual({ ok: r.json.ok, error: r.json.error }, { ok: false, error: 'handle_taken' });
  }
  // Nothing changed.
  const h = await call('GET', '/api/handle/quiet-fox');
  assert.equal(h.json.entries[0].value, 18_234_567);
});

test('the best value wins: higher improves, lower and equal leave the row as it is', async () => {
  const { call } = setup();
  const { json: { token } } = await call('POST', '/api/submit', { body: body('quiet-fox', [entry()]) });
  const send = v => call('POST', '/api/submit', { body: body('quiet-fox', [entry({ value: v, start: '2026-11-20', end: '2026-11-20' })]), token });

  let r = await send(19_000_000);
  assert.deepEqual(r.json.accepted[0], { event: 'output_day', class: null, value: 19_000_000, best: 19_000_000, rank: 1, improved: true });

  r = await send(12_000_000);
  assert.deepEqual(r.json.accepted[0], { event: 'output_day', class: null, value: 12_000_000, best: 19_000_000, rank: 1, improved: false });

  r = await send(19_000_000);
  assert.equal(r.json.accepted[0].improved, false);

  const h = await call('GET', '/api/handle/quiet-fox');
  assert.equal(h.json.entries.length, 1);
  assert.equal(h.json.entries[0].value, 19_000_000);
  assert.equal(h.json.entries[0].start, '2026-11-20'); // from the improving submit, not the later equal one
});

test('a free handle is claimed even when the request carries some other token', async () => {
  const { call } = setup();
  const r = await call('POST', '/api/submit', { body: body('slow-heron', [entry()]), token: 'ddb_' + 'a'.repeat(43) });
  assert.equal(r.status, 200);
  assert.ok(r.json.token);
});

test('a free handle is not claimed when no entry is accepted', async () => {
  const { call } = setup();
  const r = await call('POST', '/api/submit', { body: body('quiet-fox', [entry({ start: '2027-01-01', end: '2027-01-01' })]) });
  assert.equal(r.status, 400);
  assert.equal(r.json.error, 'entries');
  assert.equal(r.json.rejected[0].reason, 'future_date');
  assert.equal((await call('GET', '/api/handle/quiet-fox')).status, 404);
});

test('some entries accepted and some rejected: 200 with both lists', async () => {
  const { call } = setup();
  const r = await call('POST', '/api/submit', {
    body: body('quiet-fox', [entry(), entry({ event: 'output_week', value: 5, start: '2026-11-01', end: '2026-11-03' }), entry({ event: 'high_jump' })]),
  });
  assert.equal(r.status, 200);
  assert.equal(r.json.accepted.length, 1);
  assert.deepEqual(r.json.rejected.map(x => [x.event, x.reason]), [['output_week', 'period'], ['high_jump', 'unknown_event']]);
  assert.equal(typeof r.json.rejected[0].message, 'string');
});

test('a claim that loses a race writes nothing under the other person’s handle', async () => {
  const { db } = setup();
  const now = '2026-12-10T12:00:00Z';
  await store.write(db, { handle: 'quiet-fox', hash: 'a'.repeat(64), claim: true, entries: [{ ...entry(), providers: ['claude'] }], client: 'x', now });
  // A second request had looked the handle up while it was still free.
  const late = await store.write(db, { handle: 'quiet-fox', hash: 'b'.repeat(64), claim: true, entries: [{ ...entry(), value: 99_000_000, providers: ['claude'] }], client: 'x', now });
  assert.equal(late.claimed, false);
  assert.deepEqual(late.written, [false]);
  const rows = db.raw.prepare('SELECT value FROM entries').all();
  assert.deepEqual(rows.map(r => r.value), [18_234_567]);
  assert.equal(db.raw.prepare("SELECT n FROM meta WHERE k = 'handles'").get().n, 1);
});

test('DELETE with the token removes the handle and every entry; then the handle is free again', async () => {
  const { call, db } = setup();
  const { json: { token } } = await call('POST', '/api/submit', {
    body: body('quiet-fox', [entry(), entry({ event: 'session_turns', value: 400, start: '2026-11-02', end: '2026-11-03', turns: 400 })]),
  });
  assert.equal((await call('DELETE', '/api/handle/quiet-fox')).status, 401);
  const wrong = await call('DELETE', '/api/handle/quiet-fox', { token: 'ddb_' + 'z'.repeat(43) });
  assert.deepEqual([wrong.status, wrong.json.error], [401, 'unauthorized']);
  assert.equal((await call('DELETE', '/api/handle/no-such-one', { token })).status, 404);
  assert.equal((await call('DELETE', '/api/handle/Bad%20Name', { token })).status, 400);

  const ok = await call('DELETE', '/api/handle/quiet-fox', { token });
  assert.deepEqual(ok.json, { ok: true, handle: 'quiet-fox', deleted: true });
  assert.equal(db.raw.prepare('SELECT COUNT(*) AS n FROM entries').get().n, 0);
  assert.equal(db.raw.prepare("SELECT n FROM meta WHERE k = 'handles'").get().n, 0);
  assert.equal((await call('GET', '/api/handle/quiet-fox')).status, 404);

  // The old token is worthless; a new claim gets a new one.
  const re = await call('POST', '/api/submit', { body: body('quiet-fox', [entry()]), token, ip: freshIp() });
  assert.equal(re.status, 200);
  assert.ok(re.json.token && re.json.token !== token);
});

test('improving an entry that an admin had checked clears the check', async () => {
  const { call, db } = setup();
  const { json: { token } } = await call('POST', '/api/submit', { body: body('quiet-fox', [entry()]) });
  await store.setVerified(db, 'quiet-fox', 'output_day', null, true);
  await call('POST', '/api/submit', { body: body('quiet-fox', [entry({ value: 12 })]), token });
  assert.equal((await call('GET', '/api/handle/quiet-fox')).json.entries[0].verified, true); // a lower value changes nothing
  await call('POST', '/api/submit', { body: body('quiet-fox', [entry({ value: 20_000_000 })]), token });
  assert.equal((await call('GET', '/api/handle/quiet-fox')).json.entries[0].verified, false);
});

test('no response ever contains a token hash', async () => {
  const ADMIN = 'adm_' + 'q'.repeat(40);
  const { call, db, bodies } = setup({ env: { ADMIN_TOKEN: ADMIN } });
  const a = await call('POST', '/api/submit', { body: body('quiet-fox', [entry(), entry({ event: 'return_month', class: 'to-200', value: 17.8, start: '2026-10-01', end: '2026-10-31', providers: ['claude'] })]) });
  await call('POST', '/api/submit', { body: body('mat-cutter', [entry({ value: 10 })]), ip: freshIp() });
  await call('POST', '/api/submit', { body: body('quiet-fox', [entry({ value: 20_000_000 })]), token: a.json.token });
  await call('POST', '/api/submit', { body: body('quiet-fox', [entry()]) }); // 401
  await call('POST', '/api/admin/verify', { body: { handle: 'quiet-fox', event: 'output_day', class: null, verified: true }, token: ADMIN });
  for (const p of ['/', '/api/board', '/api/board?event=return_month', '/api/handle/quiet-fox', '/h/quiet-fox', '/e/output_day', '/e/return_month', '/h/mat-cutter']) {
    assert.equal((await call('GET', p)).status, 200, p);
  }
  const hashes = db.raw.prepare('SELECT token_hash FROM handles').all().map(r => r.token_hash);
  assert.equal(hashes.length, 2);
  await call('DELETE', '/api/handle/quiet-fox', { token: a.json.token });
  for (const text of bodies) {
    for (const h of hashes) assert.ok(!text.includes(h), 'a response contained a token hash');
    assert.ok(!text.includes('token_hash'));
  }
});
