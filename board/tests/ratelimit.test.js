// Rate limits per client, global caps on new handles, and that no address is ever stored.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { setup, entry, body, freshIp, NOW } from './helpers.js';
import { addressKey, RATE } from '../src/ratelimit.js';

test('submits are limited per client per hour, and one client does not slow another', async () => {
  const { call } = setup();
  const ip = '203.0.113.50';
  const { json: { token } } = await call('POST', '/api/submit', { body: body('quiet-fox', [entry()]), ip });
  for (let i = 1; i < RATE.submit_hour.max; i++) {
    const r = await call('POST', '/api/submit', { body: body('quiet-fox', [entry()]), ip, token });
    assert.equal(r.status, 200, `submit ${i + 1}`);
  }
  const over = await call('POST', '/api/submit', { body: body('quiet-fox', [entry()]), ip, token });
  assert.equal(over.status, 429);
  assert.equal(over.json.error, 'rate_limited');
  const wait = Number(over.headers.get('retry-after'));
  assert.ok(wait > 0 && wait <= 3600 && wait === over.json.retry_after);
  // Garbage counts too, so a flood of bad bodies is limited the same way.
  const bad = await call('POST', '/api/submit', { body: '{', ip });
  assert.equal(bad.status, 429);
  // Someone else is unaffected.
  assert.equal((await call('POST', '/api/submit', { body: body('mat-cutter', [entry()]), ip: '203.0.113.51' })).status, 200);
});

test('each client can claim only a few handles a day', async () => {
  const { call } = setup();
  const ip = '203.0.113.60';
  for (let i = 0; i < RATE.claim_day.max; i++) {
    assert.equal((await call('POST', '/api/submit', { body: body(`squat-${i}`, [entry()]), ip })).status, 200);
  }
  const r = await call('POST', '/api/submit', { body: body('squat-9', [entry()]), ip });
  assert.equal(r.status, 429);
  assert.equal((await call('GET', '/api/handle/squat-9')).status, 404);
});

test('after repeated wrong tokens, writes from that client stop for the day', async () => {
  const { call } = setup();
  const { json: { token } } = await call('POST', '/api/submit', { body: body('quiet-fox', [entry()]), ip: freshIp() });
  const ip = '203.0.113.70';
  for (let i = 0; i < RATE.authfail_day.max; i++) {
    assert.equal((await call('POST', '/api/submit', { body: body('quiet-fox', [entry()]), ip, token: 'ddb_' + String(i).padStart(43, 'x') })).status, 401);
  }
  // Now even the right token from that client waits.
  assert.equal((await call('POST', '/api/submit', { body: body('quiet-fox', [entry()]), ip, token })).status, 429);
  assert.equal((await call('DELETE', '/api/handle/quiet-fox', { ip, token })).status, 429);
  // From elsewhere the owner is fine.
  assert.equal((await call('POST', '/api/submit', { body: body('quiet-fox', [entry()]), ip: freshIp(), token })).status, 200);
});

test('deletes are limited per client per day', async () => {
  const { call } = setup();
  const ip = '203.0.113.80';
  for (let i = 0; i < RATE.delete_day.max; i++) await call('DELETE', `/api/handle/nobody-${i}`, { ip });
  assert.equal((await call('DELETE', '/api/handle/nobody-x', { ip })).status, 429);
});

test('the board stops taking new handles at its daily and total caps', async () => {
  let ctx = setup({ env: { MAX_CLAIMS_PER_DAY: '2' } });
  assert.equal((await ctx.call('POST', '/api/submit', { body: body('one-a', [entry()]), ip: freshIp() })).status, 200);
  assert.equal((await ctx.call('POST', '/api/submit', { body: body('one-b', [entry()]), ip: freshIp() })).status, 200);
  let r = await ctx.call('POST', '/api/submit', { body: body('one-c', [entry()]), ip: freshIp() });
  assert.deepEqual([r.status, r.json.error], [503, 'no_new_handles']);
  // The next UTC day it opens again.
  ctx.setNow(NOW + 86_400_000);
  assert.equal((await ctx.call('POST', '/api/submit', { body: body('one-c', [entry()]), ip: freshIp() })).status, 200);

  ctx = setup({ env: { MAX_HANDLES: '1' } });
  const first = await ctx.call('POST', '/api/submit', { body: body('two-a', [entry()]), ip: freshIp() });
  r = await ctx.call('POST', '/api/submit', { body: body('two-b', [entry()]), ip: freshIp() });
  assert.equal(r.status, 503);
  // Existing handles still take entries.
  assert.equal((await ctx.call('POST', '/api/submit', { body: body('two-a', [entry({ value: 20_000_000 })]), ip: freshIp(), token: first.json.token })).status, 200);
});

test('no address is stored; client ids are salted per day and old days are forgotten', async () => {
  const ctx = setup();
  const ip = '203.0.113.99';
  const v6 = '2001:db8:85a3:1:abcd:ef01:2345:6789';
  await ctx.call('POST', '/api/submit', { body: body('quiet-fox', [entry()]), ip });
  await ctx.call('POST', '/api/submit', { body: body('mat-cutter', [entry()]), ip: v6 });
  const dump = () => JSON.stringify(['handles', 'entries', 'rate', 'salt', 'meta', 'blocked'].map(t => ctx.db.raw.prepare(`SELECT * FROM ${t}`).all()));
  let all = dump();
  for (const s of [ip, v6, '2001:db8:85a3:1', '203.0.113']) assert.ok(!all.includes(s), s);
  const day1 = ctx.db.raw.prepare('SELECT DISTINCT client FROM rate').all().map(r => r.client);
  assert.equal(day1.length, 2);
  assert.ok(day1.every(c => /^[0-9a-f]{32}$/.test(c)));

  // A day later the same address is a different client, and the first day's rows are gone.
  ctx.setNow(NOW + 86_400_000);
  await ctx.call('POST', '/api/submit', { body: body('slow-heron', [entry()]), ip });
  const rows = ctx.db.raw.prepare('SELECT day, client FROM rate').all();
  assert.ok(rows.every(r => r.day === '2026-12-11'));
  assert.ok(!day1.includes(rows[0].client));
  assert.equal(ctx.db.raw.prepare('SELECT COUNT(*) AS n FROM salt').get().n, 1);
});

test('IPv6 addresses count by their /64', () => {
  assert.equal(addressKey('2001:db8:85a3:1:abcd:ef01:2345:6789'), '2001:db8:85a3:1::/64');
  assert.equal(addressKey('2001:db8:85a3:1::1'), '2001:db8:85a3:1::/64');
  assert.equal(addressKey('2001:db8::1'), '2001:db8:0:0::/64');
  assert.equal(addressKey('::ffff:192.0.2.1'), '192.0.2.1');
  assert.equal(addressKey('192.0.2.1'), '192.0.2.1');
  assert.equal(addressKey(null), 'unknown');
});
