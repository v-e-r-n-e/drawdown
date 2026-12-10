// Per-client rate limits that never store an IP address.
//
// A client is the first 128 bits of SHA-256(RATE_SALT | the day's salt | address), where the day's
// salt is 32 random bytes made on the first request of each UTC day and kept in D1 only for that
// day. On the first request of a new day the old salts and every old count are deleted, so a count
// cannot be tied to the same address on another day, and the database never holds the address.
// IPv6 addresses count by their /64 prefix, since one household or server usually holds a /64.

import { sha256Hex } from './auth.js';

export const RATE = {
  submit_hour: { max: 20, window: 'hour' },   // POST /api/submit, every attempt counts
  submit_day: { max: 60, window: 'day' },
  claim_day: { max: 3, window: 'day' },       // new handles claimed
  delete_day: { max: 10, window: 'day' },     // DELETE /api/handle/...
  authfail_day: { max: 10, window: 'day' },   // wrong or missing tokens; past this, writes stop for the day
};

const DAY_MS = 86_400_000, HOUR_MS = 3_600_000;
export function utcDay(nowMs) { return new Date(nowMs).toISOString().slice(0, 10); }

// The part of an address that identifies a client.
export function addressKey(ip) {
  ip = String(ip || '').trim().toLowerCase();
  const mapped = /^::ffff:(\d+\.\d+\.\d+\.\d+)$/.exec(ip);
  if (mapped) return mapped[1];
  if (!ip.includes(':')) return ip || 'unknown';
  // Expand :: and keep the first four groups (the /64).
  const [head, tail] = ip.split('::');
  const h = head ? head.split(':') : [], t = tail !== undefined && tail ? tail.split(':') : [];
  const groups = tail === undefined ? h : [...h, ...Array(Math.max(0, 8 - h.length - t.length)).fill('0'), ...t];
  return groups.slice(0, 4).map(g => g.replace(/^0+(?=.)/, '')).join(':') + '::/64';
}

const salts = new WeakMap(); // per database: { day, value }, so a busy isolate asks D1 once a day

async function dailySalt(db, day) {
  const memo = salts.get(db);
  if (memo && memo.day === day) return memo.value;
  const fresh = btoa(String.fromCharCode(...crypto.getRandomValues(new Uint8Array(32))));
  const [ins, sel] = await db.batch([
    db.prepare('INSERT INTO salt (day, value) VALUES (?, ?) ON CONFLICT(day) DO NOTHING').bind(day, fresh),
    db.prepare('SELECT value FROM salt WHERE day = ?').bind(day),
  ]);
  if (ins.meta.changes) {
    // The first request of a new day: forget every earlier day.
    await db.batch([
      db.prepare('DELETE FROM salt WHERE day < ?').bind(day),
      db.prepare('DELETE FROM rate WHERE day < ?').bind(day),
    ]);
  }
  const value = sel.results[0].value;
  salts.set(db, { day, value });
  return value;
}

export async function clientId(env, request, nowMs) {
  const day = utcDay(nowMs);
  const salt = await dailySalt(env.DB, day);
  const ip = addressKey(request.headers.get('cf-connecting-ip'));
  return (await sha256Hex(`${env.RATE_SALT || ''}|${salt}|${ip}`)).slice(0, 32);
}

// One request's view of its client's counts.
export async function limiter(env, request, nowMs) {
  const db = env.DB, day = utcDay(nowMs), hour = new Date(nowMs).getUTCHours();
  const id = await clientId(env, request, nowMs);
  const key = name => (RATE[name].window === 'hour' ? `${name}@${hour}` : name);
  const wait = name => Math.ceil(((RATE[name].window === 'hour' ? HOUR_MS : DAY_MS) - (nowMs % (RATE[name].window === 'hour' ? HOUR_MS : DAY_MS))) / 1000);
  return {
    id,
    // Counts one more; returns the seconds to wait when this one is over the limit, else 0.
    async hit(name) {
      const row = await db.prepare(
        'INSERT INTO rate (day, client, k, n) VALUES (?, ?, ?, 1) ON CONFLICT(day, client, k) DO UPDATE SET n = n + 1 RETURNING n',
      ).bind(day, id, key(name)).first();
      return row.n > RATE[name].max ? wait(name) : 0;
    },
    // The seconds to wait if the limit is already reached, else 0. Counts nothing.
    async reached(name) {
      const row = await db.prepare('SELECT n FROM rate WHERE day = ? AND client = ? AND k = ?').bind(day, id, key(name)).first();
      return row && row.n >= RATE[name].max ? wait(name) : 0;
    },
  };
}
