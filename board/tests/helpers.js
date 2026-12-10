// Shared test setup: the Worker's handler over an in-memory node:sqlite database, a fixed clock,
// and a record of every response body (so a test can check that no token hash ever leaves).

import { createApp } from '../src/app.js';
import { openDb } from '../dev/d1.js';

export const NOW = Date.UTC(2026, 11, 10, 12, 0, 0); // 10 Dec 2026, 12:00 UTC

export function setup({ now = NOW, env = {} } = {}) {
  const db = openDb();
  let t = now;
  const app = createApp({ now: () => t });
  const E = { DB: db, ...env };
  const bodies = [];
  async function call(method, path, { body, token, ip = '203.0.113.7', contentType = 'application/json', headers = {} } = {}) {
    const h = { 'CF-Connecting-IP': ip, ...headers };
    if (body !== undefined && contentType) h['Content-Type'] = contentType;
    if (token) h.Authorization = `Bearer ${token}`;
    const init = { method, headers: h };
    if (body !== undefined) init.body = typeof body === 'string' || body instanceof Uint8Array ? body : JSON.stringify(body);
    const res = await app.fetch(new Request(`http://board.test${path}`, init), E, { waitUntil() {} });
    const text = await res.text();
    bodies.push(text);
    let json = null;
    try { json = JSON.parse(text); } catch { /* not JSON */ }
    return { status: res.status, headers: res.headers, text, json };
  }
  return { db, app, env: E, call, bodies, setNow: v => { t = v; } };
}

export function entry(over = {}) {
  return { event: 'output_day', value: 18_234_567, start: '2026-11-14', end: '2026-11-14', class: null, providers: ['claude', 'codex'], turns: 5123, ...over };
}
export function body(handle, entries, over = {}) {
  return { v: 1, handle, client: 'drawdown/0.1.0', entries, ...over };
}
// Submits as a fresh client (its own address), so rate limits do not get in the way.
let n = 0;
export function freshIp() { n++; return `198.51.${(n >> 8) & 255}.${n & 255}`; }
