// Admin actions: off without ADMIN_TOKEN; remove and block a handle; check or remove one entry.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { setup, entry, body, freshIp } from './helpers.js';

const ADMIN = 'adm-' + 'k'.repeat(40);

test('admin actions are off unless ADMIN_TOKEN is at least 32 characters', async () => {
  for (const env of [{}, { ADMIN_TOKEN: '' }, { ADMIN_TOKEN: 'short-token' }]) {
    const { call } = setup({ env });
    const r = await call('POST', '/api/admin/verify', { body: { handle: 'quiet-fox', event: 'output_day', verified: true }, token: env.ADMIN_TOKEN || 'x' });
    assert.deepEqual([r.status, r.json.error], [403, 'admin_disabled']);
  }
});

test('a wrong admin token is refused and counts against the client', async () => {
  const { call } = setup({ env: { ADMIN_TOKEN: ADMIN } });
  const ip = '203.0.113.20';
  for (let i = 0; i < 10; i++) {
    const r = await call('POST', '/api/admin/verify', { body: { handle: 'quiet-fox', event: 'output_day', verified: true }, token: ADMIN + 'x', ip });
    assert.equal(r.status, 401);
  }
  const r = await call('POST', '/api/admin/verify', { body: { handle: 'quiet-fox', event: 'output_day', verified: true }, token: ADMIN, ip });
  assert.equal(r.status, 429);
});

test('an admin can check an entry, and the page and API show it', async () => {
  const { call } = setup({ env: { ADMIN_TOKEN: ADMIN } });
  await call('POST', '/api/submit', { body: body('quiet-fox', [entry()]) });
  let r = await call('POST', '/api/admin/verify', { body: { handle: 'quiet-fox', event: 'output_day', class: null, verified: true }, token: ADMIN });
  assert.deepEqual([r.status, r.json], [200, { ok: true }]);
  assert.equal((await call('GET', '/api/board')).json.records.output_day[0].verified, true);
  assert.match((await call('GET', '/')).text, /mk is-v/);
  r = await call('POST', '/api/admin/verify', { body: { handle: 'quiet-fox', event: 'output_week', verified: true }, token: ADMIN });
  assert.equal(r.status, 404);
  r = await call('POST', '/api/admin/verify', { body: { handle: 'quiet-fox', event: 'return_month', class: 'to-5', verified: true }, token: ADMIN });
  assert.deepEqual([r.status, r.json.error], [400, 'class']);
});

test('an admin can remove one entry', async () => {
  const { call } = setup({ env: { ADMIN_TOKEN: ADMIN } });
  await call('POST', '/api/submit', { body: body('quiet-fox', [entry(), entry({ event: 'session_turns', value: 300, turns: 300 })]) });
  const r = await call('POST', '/api/admin/remove-entry', { body: { handle: 'quiet-fox', event: 'output_day' }, token: ADMIN });
  assert.equal(r.status, 200);
  assert.deepEqual((await call('GET', '/api/handle/quiet-fox')).json.entries.map(e => e.event), ['session_turns']);
});

test('an admin can remove a handle and bar it from being claimed again', async () => {
  const { call } = setup({ env: { ADMIN_TOKEN: ADMIN } });
  const { json: { token } } = await call('POST', '/api/submit', { body: body('rude-name', [entry()]) });
  const r = await call('DELETE', '/api/handle/rude-name?block=1', { token: ADMIN });
  assert.deepEqual(r.json, { ok: true, handle: 'rude-name', deleted: true, blocked: true });
  assert.equal((await call('GET', '/api/handle/rude-name')).status, 404);
  for (const t of [undefined, token]) {
    const again = await call('POST', '/api/submit', { body: body('rude-name', [entry()]), token: t, ip: freshIp() });
    assert.deepEqual([again.status, again.json.error], [400, 'handle']);
  }
  // Without block=1 the handle is free again.
  await call('POST', '/api/submit', { body: body('fine-name', [entry()]), ip: freshIp() });
  await call('DELETE', '/api/handle/fine-name', { token: ADMIN });
  assert.equal((await call('POST', '/api/submit', { body: body('fine-name', [entry()]), ip: freshIp() })).status, 200);
});
