// The server-rendered pages, their headers, output encoding, fonts and assets.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { setup, entry, body, freshIp } from './helpers.js';
import { fontAssets } from '../dev/server.js';
import { VERSION } from '../src/assets.js';

test('the empty board says so once and lists the events', async () => {
  const { call } = setup();
  const r = await call('GET', '/');
  assert.equal(r.status, 200);
  assert.match(r.headers.get('content-type'), /^text\/html/);
  assert.match(r.text, /No one has entered yet\./);
  assert.match(r.text, /The events/);
  assert.match(r.text, /cannot be proven/);
  assert.match(r.text, /drawdown share --handle your-name --board http:\/\/board\.test/);
  assert.ok(!r.text.includes('class="record"'));
  assert.ok(!r.text.includes('<script>'), 'no inline scripts');
  assert.ok(!/style="/.test(r.text), 'no inline styles, so the CSP can forbid them');
});

test('a one-entry board shows the record and lists the rest as not yet entered', async () => {
  const { call } = setup();
  await call('POST', '/api/submit', { body: body('quiet-fox', [entry()]) });
  const r = await call('GET', '/');
  assert.match(r.text, /One entrant, the latest on 10 Dec 2026/);
  assert.match(r.text, /title="18,234,567 output tokens, from 5,123 turns">18\.23<small>M<\/small>/);
  assert.match(r.text, /href="\/h\/quiet-fox">quiet-fox<\/a>/);
  assert.match(r.text, /14 Nov 2026/);
  assert.match(r.text, /Not yet entered/);
  assert.match(r.text, /Most output in seven days/);
  assert.ok(!r.text.includes('The top 50'), 'no link to a top 50 that has one entry');
});

test('pages set a strict content security policy and other headers', async () => {
  const { call } = setup();
  const r = await call('GET', '/');
  const csp = r.headers.get('content-security-policy');
  assert.match(csp, /default-src 'none'/);
  assert.match(csp, /script-src 'self'/);
  assert.match(csp, /style-src 'self'/);
  assert.ok(!csp.includes('unsafe-inline'));
  assert.equal(r.headers.get('x-content-type-options'), 'nosniff');
  assert.equal(r.headers.get('referrer-policy'), 'no-referrer');
});

test('anything from the database is escaped on the page, even what validation would never let in', async () => {
  const { db, call } = setup();
  // Bypass the API: a handle and dates no submit could store.
  const evil = '<img src=x onerror=alert(1)>"\'&';
  db.raw.prepare('INSERT INTO handles VALUES (?, ?, ?, ?)').run(evil, 'e'.repeat(64), '2026-12-01T00:00:00Z', '2026-12-01T00:00:00Z');
  db.raw.prepare("INSERT INTO entries VALUES (?, 'output_day', '', 5, ?, ?, 'claude', 1, 't', '2026-12-01T00:00:00Z', 0)").run(evil, '2026-11-14', '2026-11-14');
  db.raw.prepare("INSERT INTO entries VALUES (?, 'output_week', '', 5, ?, ?, '<b>', 1, 't', '2026-12-01T00:00:00Z', 0)").run(evil, '<script>x', '</td>');
  for (const p of ['/', '/e/output_day', '/e/output_week']) {
    const r = await call('GET', p);
    assert.ok(!r.text.includes('<img src=x'), p);
    assert.ok(!r.text.includes('<script>x'), p);
    assert.ok(!r.text.includes('<b>'), p);
    assert.ok(r.text.includes('&lt;img src=x onerror=alert(1)&gt;&quot;&#39;&amp;'), p);
  }
  // Its own page is unreachable: the path is not a handle.
  assert.equal((await call('GET', `/h/${encodeURIComponent(evil)}`)).status, 404);
});

test('the handle page, the top 50 pages and the 404 page', async () => {
  const { call } = setup();
  await call('POST', '/api/submit', {
    body: body('quiet-fox', [entry(), entry({ event: 'return_month', class: 'over-200', value: 17.84, start: '2026-10-01', end: '2026-10-31', providers: ['claude'] })]),
  });
  let r = await call('GET', '/h/quiet-fox');
  assert.equal(r.status, 200);
  assert.match(r.text, /<h1>quiet-fox<\/h1>/);
  assert.match(r.text, /Entered since 10 Dec 2026/);
  assert.match(r.text, /17\.8×/);
  assert.match(r.text, /October 2026/);
  assert.match(r.text, /Over \$200 a month/);
  r = await call('GET', '/e/output_day');
  assert.equal(r.status, 200);
  assert.match(r.text, /<th class="n opt">Turns<\/th>/);
  assert.match(r.text, /Claude, Codex/);
  r = await call('GET', '/e/return_month');
  assert.match(r.text, /To \$20 a month/);
  assert.equal((await call('GET', '/e/long_jump')).status, 404);
  assert.equal((await call('GET', '/h/nobody-here')).status, 404);
  assert.equal((await call('GET', '/nowhere')).status, 404);
});

test('the stylesheet and scripts are served with long cache lives only at their current version', async () => {
  const { call } = setup();
  let r = await call('GET', `/board.css?v=${VERSION}`);
  assert.equal(r.status, 200);
  assert.match(r.headers.get('content-type'), /^text\/css/);
  assert.match(r.headers.get('cache-control'), /immutable/);
  assert.match(r.text, /--ground: oklch\(0\.288 0\.05 166\)/); // drawdown's own palette
  r = await call('GET', '/board.css?v=old');
  assert.ok(!r.headers.get('cache-control').includes('immutable'));
  assert.equal((await call('GET', `/theme.js?v=${VERSION}`)).status, 200);
  assert.equal((await call('GET', `/board.js?v=${VERSION}`)).status, 200);
});

test('fonts come from the assets binding, and only the known files', async () => {
  const withFonts = setup({ env: { ASSETS: fontAssets } });
  const r = await withFonts.app.fetch(new Request('http://board.test/fonts/sofia-sans.woff2'), withFonts.env);
  assert.equal(r.status, 200);
  assert.equal(r.headers.get('content-type'), 'font/woff2');
  const bytes = new Uint8Array(await r.arrayBuffer());
  assert.deepEqual([...bytes.slice(0, 4)], [0x77, 0x4f, 0x46, 0x32]); // "wOF2"
  assert.equal((await withFonts.call('GET', '/fonts/OFL.txt')).status, 200);
  assert.equal((await withFonts.call('GET', '/fonts/../worker.js')).status, 404);
  assert.equal((await withFonts.call('GET', '/fonts/ui.html')).status, 404);
  const without = setup();
  assert.equal((await without.call('GET', '/fonts/sofia-sans.woff2')).status, 404);
});

test('HEAD answers with headers and no body', async () => {
  const { app, env } = setup();
  const r = await app.fetch(new Request('http://board.test/', { method: 'HEAD' }), env);
  assert.equal(r.status, 200);
  assert.equal(await r.text(), '');
});

test('BOARD_URL, when set, is the address in the entry command', async () => {
  const { call } = setup({ env: { BOARD_URL: 'https://records.example.com/' } });
  const r = await call('GET', '/');
  assert.match(r.text, /--board https:\/\/records\.example\.com</);
});

test('public reads go through the cache when there is one, keyed without junk query strings', async () => {
  const store = new Map();
  globalThis.caches = { default: {
    async match(req) { const hit = store.get(req.url); return hit ? hit.clone() : undefined; },
    async put(req, res) { store.set(req.url, res); },
  } };
  try {
    const { call } = setup();
    await call('GET', '/?x=1');
    await call('GET', '/?y=2');
    await call('GET', '/api/board?event=output_day&junk=3');
    assert.deepEqual([...store.keys()].sort(), ['http://board.test/', 'http://board.test/api/board?event=output_day']);
    // A write is never cached.
    await call('POST', '/api/submit', { body: body('quiet-fox', [entry()]), ip: freshIp() });
    assert.equal(store.size, 2);
  } finally {
    delete globalThis.caches;
  }
});
