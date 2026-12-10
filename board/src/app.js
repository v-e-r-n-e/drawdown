// The record board: one request handler for the Worker (worker.js) and the local Node server
// (dev/server.js), which hands it node:sqlite in place of D1.

import { EVENTS, EVENT, publicEvent } from './events.js';
import { checkBody, checkEntry, HANDLE_RE, LIMITS } from './validate.js';
import { newToken, sha256Hex, tokenMatches, bearer, isAdmin, adminEnabled } from './auth.js';
import { limiter, utcDay } from './ratelimit.js';
import * as store from './store.js';
import { homePage, eventPage, handlePage, notFoundPage } from './page.js';
import { CSS, THEME_JS, BOARD_JS, VERSION, FONTS } from './assets.js';

const DEFAULTS = { MAX_HANDLES: 20_000, MAX_CLAIMS_PER_DAY: 500 };
const TOP_PAGE = 10, TOP_API = 50;
const READ_TTL = 30; // seconds a public read may be served from cache

const BASE = { 'X-Content-Type-Options': 'nosniff', 'Referrer-Policy': 'no-referrer' };
export const CSP = "default-src 'none'; style-src 'self'; script-src 'self'; font-src 'self'; img-src 'self' data:; connect-src 'self'; base-uri 'none'; form-action 'none'; frame-ancestors 'self'";

const iso = ms => new Date(ms).toISOString().replace(/\.\d{3}Z$/, 'Z');
function cap(env, name) {
  const n = Number.parseInt(env[name], 10);
  return Number.isFinite(n) && n >= 0 ? n : DEFAULTS[name];
}

/* -------------------------------------------------------------- responses */

function json(status, obj, headers = {}) {
  return new Response(JSON.stringify(obj), {
    status,
    headers: { 'Content-Type': 'application/json; charset=utf-8', 'Cache-Control': 'no-store', ...BASE, ...headers },
  });
}
// Public reads: cacheable for a short while, and readable from other sites.
function publicJson(obj) {
  return json(200, obj, { 'Cache-Control': `public, max-age=${READ_TTL}`, 'Access-Control-Allow-Origin': '*' });
}
const err = (status, error, message, extra = {}) => json(status, { ok: false, error, ...(message ? { message } : {}), ...extra });
function tooMany(seconds) {
  return json(429, { ok: false, error: 'rate_limited', message: 'Too many requests from here. Try again later.', retry_after: seconds },
    { 'Retry-After': String(seconds) });
}
function html(status, body) {
  return new Response(body, {
    status,
    headers: {
      'Content-Type': 'text/html; charset=utf-8',
      'Cache-Control': status === 200 ? `public, max-age=${READ_TTL}` : 'no-store',
      'Content-Security-Policy': CSP,
      ...BASE,
    },
  });
}
function asset(body, type, versioned) {
  return new Response(body, {
    headers: {
      'Content-Type': type,
      'Cache-Control': versioned ? 'public, max-age=31536000, immutable' : 'public, max-age=300',
      ...BASE,
    },
  });
}

/* -------------------------------------------------------------- body */

const TOO_LARGE = Symbol('too large');
// The body as text, refusing more than `limit` bytes whether or not Content-Length says so.
// null when it is not valid UTF-8.
export async function readCapped(request, limit) {
  const len = request.headers.get('content-length');
  if (len !== null && (!/^\d+$/.test(len) || Number(len) > limit)) return TOO_LARGE;
  if (!request.body) return '';
  const reader = request.body.getReader();
  const chunks = [];
  let size = 0;
  for (;;) {
    const { done, value } = await reader.read();
    if (done) break;
    size += value.byteLength;
    if (size > limit) { await reader.cancel().catch(() => {}); return TOO_LARGE; }
    chunks.push(value);
  }
  const all = new Uint8Array(size);
  let at = 0;
  for (const c of chunks) { all.set(c, at); at += c.byteLength; }
  try { return new TextDecoder('utf-8', { fatal: true }).decode(all); } catch { return null; }
}

async function readJson(request, limit) {
  const ct = request.headers.get('content-type') || '';
  if (!/^application\/json\s*(;|$)/i.test(ct)) return { res: err(415, 'content_type', 'Send the body as application/json.') };
  const text = await readCapped(request, limit);
  if (text === TOO_LARGE) return { res: err(413, 'too_large', `The body is over ${limit / 1024} KB.`) };
  if (text === null) return { res: err(400, 'body', 'The body is not valid UTF-8.') };
  try { return { value: JSON.parse(text) }; } catch { return { res: err(400, 'body', 'The body is not valid JSON.') }; }
}

/* -------------------------------------------------------------- the API */

async function submit(request, env, nowMs) {
  const db = env.DB;
  const rl = await limiter(env, request, nowMs);
  let wait = await rl.reached('authfail_day');
  if (!wait) wait = (await rl.hit('submit_hour')) || (await rl.hit('submit_day'));
  if (wait) return tooMany(wait);

  const body = await readJson(request, LIMITS.bodyBytes);
  if (body.res) return body.res;
  const shape = checkBody(body.value);
  if (shape.error) return err(400, shape.error, shape.message);
  const { handle, client, entries } = shape.body;
  if (await store.isBlocked(db, handle)) return err(400, 'handle', 'That handle is reserved.');

  // A claimed handle takes entries only with its token. A free one is claimed by this request,
  // whatever Authorization header it carries.
  const existing = await store.getHandle(db, handle);
  if (existing && !(await tokenMatches(bearer(request), existing.token_hash))) {
    await rl.hit('authfail_day');
    return err(401, 'handle_taken', 'That handle is taken. Entries under it need its token.');
  }

  const seen = new Set(), accepted = [], rejected = [];
  for (const e of entries) {
    const r = checkEntry(e, nowMs, seen);
    if (r.entry) accepted.push(r.entry);
    else rejected.push({ event: e.event, class: e.class, reason: r.reason, message: r.message });
  }
  // Nothing to record: refuse, and leave a free handle unclaimed.
  if (!accepted.length) return err(400, 'entries', 'No entry was accepted.', { rejected });

  let token = null, hash = existing?.token_hash;
  if (!existing) {
    wait = await rl.hit('claim_day');
    if (wait) return tooMany(wait);
    if (await store.claimsSince(db, `${utcDay(nowMs)}T00:00:00Z`) >= cap(env, 'MAX_CLAIMS_PER_DAY')
        || (await store.stats(db)).handles >= cap(env, 'MAX_HANDLES')) {
      return err(503, 'no_new_handles', 'The board is not taking new handles today. Try again tomorrow.');
    }
    token = newToken();
    hash = await sha256Hex(token);
  }

  const { claimed, written } = await store.write(db, { handle, hash, claim: !existing, entries: accepted, client, now: iso(nowMs) });
  if (claimed === false) return err(401, 'handle_taken', 'That handle was claimed a moment ago by someone else.');
  const pos = await store.positions(db, handle, accepted);
  if (pos.some(p => !p)) return err(409, 'handle_gone', 'The handle was removed while this was being sent.');

  const out = { ok: true, handle };
  if (token) out.token = token;
  out.accepted = accepted.map((e, i) => ({
    event: e.event, class: e.class, value: e.value, best: pos[i].value, rank: pos[i].rank, improved: written[i],
  }));
  out.rejected = rejected;
  return json(200, out);
}

async function deleteHandle(request, env, nowMs, handle, url) {
  const db = env.DB;
  if (!HANDLE_RE.test(handle)) return err(400, 'handle', 'That is not a handle.');
  if (await isAdmin(request, env)) {
    const block = url.searchParams.get('block') === '1';
    const deleted = await store.removeHandle(db, handle, { block, now: iso(nowMs) });
    if (!deleted && !block) return err(404, 'not_found', 'No such handle.');
    return json(200, { ok: true, handle, deleted, blocked: block });
  }
  const rl = await limiter(env, request, nowMs);
  const wait = (await rl.reached('authfail_day')) || (await rl.hit('delete_day'));
  if (wait) return tooMany(wait);
  const existing = await store.getHandle(db, handle);
  if (!existing) return err(404, 'not_found', 'No such handle.');
  if (!(await tokenMatches(bearer(request), existing.token_hash))) {
    await rl.hit('authfail_day');
    return err(401, 'unauthorized', 'Removing a handle needs its token.');
  }
  const deleted = await store.removeHandle(db, handle, { hash: existing.token_hash, now: iso(nowMs) });
  return json(200, { ok: true, handle, deleted });
}

// POST /api/admin/verify {handle, event, class?, verified} and POST /api/admin/remove-entry {handle, event, class?}
async function admin(request, env, nowMs, action) {
  if (!adminEnabled(env)) return err(403, 'admin_disabled', 'Admin actions are off: ADMIN_TOKEN is not set.');
  const rl = await limiter(env, request, nowMs);
  const wait = await rl.reached('authfail_day');
  if (wait) return tooMany(wait);
  if (!(await isAdmin(request, env))) {
    await rl.hit('authfail_day');
    return err(401, 'unauthorized', 'This needs the admin token.');
  }
  const body = await readJson(request, 1024);
  if (body.res) return body.res;
  const b = body.value;
  if (!b || typeof b !== 'object' || Array.isArray(b)) return err(400, 'body', 'The body must be a JSON object.');
  if (typeof b.handle !== 'string' || !HANDLE_RE.test(b.handle)) return err(400, 'handle', 'That is not a handle.');
  const ev = EVENT[b.event];
  if (!ev) return err(400, 'event', 'Unknown event.');
  const cls = b.class ?? null;
  if (ev.classes ? !ev.classes.some(c => c.id === cls) : cls !== null) return err(400, 'class', 'Wrong class for this event.');
  let done;
  if (action === 'verify') {
    if (typeof b.verified !== 'boolean') return err(400, 'verified', 'verified must be true or false.');
    done = await store.setVerified(env.DB, b.handle, ev.id, cls, b.verified);
  } else {
    done = await store.removeEntry(env.DB, b.handle, ev.id, cls);
  }
  if (!done) return err(404, 'not_found', 'No such entry.');
  return json(200, { ok: true });
}

function apiRow(r) {
  return {
    rank: r.rank, handle: r.handle, value: r.value, start: r.start_date, end: r.end_date,
    class: r.class || null, submitted_at: r.submitted_at, verified: !!r.verified,
  };
}

async function boardJson(env, events) {
  const t = await store.tops(env.DB, TOP_API, events);
  const records = {};
  for (const e of events) {
    const part = t[e.id];
    records[e.id] = e.classes
      ? e.classes.flatMap(c => part.classes[c.id].rows.map(apiRow))
      : part.rows.map(apiRow);
  }
  return { events: events.map(publicEvent), records };
}

async function handleJson(env, handle) {
  const h = await store.getHandle(env.DB, handle);
  if (!h) return null;
  const rows = await store.handleRows(env.DB, handle);
  return {
    handle: h.handle,
    created_at: h.created_at,
    entries: rows.map(r => ({
      event: r.event, class: r.class || null, value: r.value, start: r.start_date, end: r.end_date,
      providers: r.providers ? r.providers.split(',') : [], turns: r.turns, rank: r.rank,
      submitted_at: r.submitted_at, verified: !!r.verified,
    })),
  };
}

/* -------------------------------------------------------------- reads, cached */

// Public reads are cached for READ_TTL seconds where a cache exists (on Cloudflare, the Cache API;
// the Node server has none). The key is rebuilt from the parts of the URL the page depends on, so
// junk query strings cannot be used to skip the cache and run the queries again.
export function cacheKey(url, route) {
  return `${url.origin}${route}`;
}
async function cached(key, ctx, make) {
  const cache = globalThis.caches?.default;
  if (!cache) return make();
  const req = new Request(key);
  const hit = await cache.match(req);
  if (hit) return hit;
  const res = await make();
  if (res.status === 200) {
    const put = cache.put(req, res.clone());
    if (ctx?.waitUntil) ctx.waitUntil(put); else await put;
  }
  return res;
}

async function font(env, url, name) {
  if (!FONTS.includes(name) || !env.ASSETS) return null;
  const res = await env.ASSETS.fetch(new Request(new URL(`/${name}`, url)));
  if (!res.ok) return null;
  const type = name.endsWith('.woff2') ? 'font/woff2' : 'text/plain; charset=utf-8';
  return new Response(res.body, { headers: { 'Content-Type': type, 'Cache-Control': 'public, max-age=2592000', ...BASE } });
}

/* -------------------------------------------------------------- routing */

function decodeSegment(s) {
  try { return decodeURIComponent(s); } catch { return null; }
}

async function route(request, env, ctx, nowMs) {
  const url = new URL(request.url);
  const path = url.pathname;
  const method = request.method;
  const read = method === 'GET' || method === 'HEAD';

  if (path.startsWith('/api/')) {
    if (path === '/api/submit') {
      return method === 'POST' ? submit(request, env, nowMs) : err(405, 'method', 'Use POST.');
    }
    if (path === '/api/board') {
      if (!read) return err(405, 'method', 'Use GET.');
      const id = url.searchParams.get('event');
      if (id !== null && !EVENT[id]) return err(400, 'event', 'Unknown event.');
      return cached(cacheKey(url, id ? `/api/board?event=${id}` : '/api/board'), ctx,
        async () => publicJson(await boardJson(env, id ? [EVENT[id]] : EVENTS)));
    }
    if (path.startsWith('/api/handle/')) {
      const handle = decodeSegment(path.slice('/api/handle/'.length));
      if (method === 'DELETE') return deleteHandle(request, env, nowMs, handle ?? '', url);
      if (!read) return err(405, 'method', 'Use GET or DELETE.');
      if (handle === null || !HANDLE_RE.test(handle)) return err(400, 'handle', 'That is not a handle.');
      return cached(cacheKey(url, `/api/handle/${handle}`), ctx, async () => {
        const out = await handleJson(env, handle);
        return out ? publicJson(out) : err(404, 'not_found', 'No such handle.');
      });
    }
    if (path === '/api/admin/verify' || path === '/api/admin/remove-entry') {
      if (method !== 'POST') return err(405, 'method', 'Use POST.');
      return admin(request, env, nowMs, path.endsWith('verify') ? 'verify' : 'remove');
    }
    return err(404, 'not_found', 'No such endpoint.');
  }

  if (!read) return new Response('Method not allowed', { status: 405, headers: { Allow: 'GET, HEAD', ...BASE } });

  if (path === '/board.css') return asset(CSS, 'text/css; charset=utf-8', url.searchParams.get('v') === VERSION);
  if (path === '/theme.js') return asset(THEME_JS, 'text/javascript; charset=utf-8', url.searchParams.get('v') === VERSION);
  if (path === '/board.js') return asset(BOARD_JS, 'text/javascript; charset=utf-8', url.searchParams.get('v') === VERSION);
  if (path.startsWith('/fonts/')) {
    return (await font(env, url, path.slice('/fonts/'.length))) || new Response('Not found', { status: 404, headers: BASE });
  }

  const origin = typeof env.BOARD_URL === 'string' && /^https?:\/\/[^\s"<>]+$/.test(env.BOARD_URL) ? env.BOARD_URL.replace(/\/$/, '') : url.origin;
  if (path === '/') {
    return cached(cacheKey(url, '/'), ctx, async () => {
      const [tops, stats] = await Promise.all([store.tops(env.DB, TOP_PAGE), store.stats(env.DB)]);
      return html(200, homePage({ tops, stats, origin }));
    });
  }
  if (path.startsWith('/e/')) {
    const ev = EVENT[path.slice(3)];
    if (!ev) return html(404, notFoundPage('There is no event by that name.'));
    return cached(cacheKey(url, `/e/${ev.id}`), ctx, async () => {
      const tops = await store.tops(env.DB, TOP_API, [ev]);
      return html(200, eventPage({ ev, part: tops[ev.id] }));
    });
  }
  if (path.startsWith('/h/')) {
    const handle = decodeSegment(path.slice(3));
    if (handle === null || !HANDLE_RE.test(handle)) return html(404, notFoundPage('No one has entered under that name.'));
    return cached(cacheKey(url, `/h/${handle}`), ctx, async () => {
      const h = await store.getHandle(env.DB, handle);
      if (!h) return html(404, notFoundPage('No one has entered under that name.'));
      return html(200, handlePage({ handle: h.handle, created_at: h.created_at, rows: await store.handleRows(env.DB, handle) }));
    });
  }
  return html(404, notFoundPage('There is no page here.'));
}

export function createApp({ now = () => Date.now() } = {}) {
  return {
    async fetch(request, env, ctx) {
      let res;
      try {
        res = await route(request, env, ctx, now());
      } catch (e) {
        // The message only: never the request, its headers or its address.
        console.error('board: internal error:', e && e.message);
        res = err(500, 'internal', 'Something went wrong on the board.');
      }
      if (request.method === 'HEAD') return new Response(null, { status: res.status, headers: res.headers });
      return res;
    },
  };
}
