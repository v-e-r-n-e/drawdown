// Every D1 query the board makes. The rest of the code never writes SQL.

import { EVENTS, CLASSES } from './events.js';

// Best first; a tie goes to the record set earlier, then to the earlier entry, then by handle.
const ORDER = 'value DESC, end_date ASC, submitted_at ASC, handle ASC';
const ROW = 'handle, event, class, value, start_date, end_date, providers, turns, submitted_at, verified';

export async function getHandle(db, handle) {
  return db.prepare('SELECT handle, token_hash, created_at FROM handles WHERE handle = ?').bind(handle).first();
}
export async function isBlocked(db, handle) {
  return !!(await db.prepare('SELECT 1 AS b FROM blocked WHERE handle = ?').bind(handle).first());
}
export async function claimsSince(db, iso) {
  const r = await db.prepare('SELECT COUNT(*) AS n FROM handles WHERE created_at >= ?').bind(iso).first();
  return r.n;
}
export async function stats(db) {
  const [a, b] = await db.batch([
    db.prepare("SELECT n FROM meta WHERE k = 'handles'"),
    db.prepare('SELECT MAX(last_submit_at) AS at FROM handles'),
  ]);
  return { handles: a.results[0]?.n ?? 0, last_submit_at: b.results[0]?.at ?? null };
}

// Claims the handle when `claim` is set, then writes each entry where it beats the stored value.
// Every entry write is guarded by the token hash inside the same transaction, so if someone else
// claimed the handle a moment earlier nothing is written under it.
// Returns { claimed, written: [bool per entry] }, then the board position of each entry.
export async function write(db, { handle, hash, claim, entries, client, now }) {
  const stmts = [];
  if (claim) {
    // Count the handle only if this request's claim is the one that landed.
    stmts.push(db.prepare("UPDATE meta SET n = n + 1 WHERE k = 'handles' AND NOT EXISTS (SELECT 1 FROM handles WHERE handle = ?)").bind(handle));
    stmts.push(db.prepare('INSERT INTO handles (handle, token_hash, created_at, last_submit_at) VALUES (?, ?, ?, ?) ON CONFLICT (handle) DO NOTHING').bind(handle, hash, now, now));
  }
  for (const e of entries) {
    stmts.push(db.prepare(
      `INSERT INTO entries (handle, event, class, value, start_date, end_date, providers, turns, client, submitted_at, verified)
       SELECT ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 0
       WHERE EXISTS (SELECT 1 FROM handles WHERE handle = ? AND token_hash = ?)
       ON CONFLICT (handle, event, class) DO UPDATE SET
         value = excluded.value, start_date = excluded.start_date, end_date = excluded.end_date,
         providers = excluded.providers, turns = excluded.turns, client = excluded.client,
         submitted_at = excluded.submitted_at, verified = 0
       WHERE excluded.value > entries.value`,
    ).bind(handle, e.event, e.class ?? '', e.value, e.start, e.end, e.providers.join(','), e.turns, client, now, handle, hash));
  }
  stmts.push(db.prepare('UPDATE handles SET last_submit_at = ? WHERE handle = ? AND token_hash = ?').bind(now, handle, hash));
  const res = await db.batch(stmts);
  const claimed = claim ? res[1].meta.changes === 1 : undefined;
  const off = claim ? 2 : 0; // the counter and the claim come first
  const written = entries.map((_, i) => res[off + i].meta.changes > 0);
  return { claimed, written };
}

// Where each of a handle's rows stands: its stored value and its rank (1 + rows strictly above).
export async function positions(db, handle, keys) {
  if (!keys.length) return [];
  const res = await db.batch(keys.map(k => db.prepare(
    `SELECT e.value AS value,
       (SELECT COUNT(*) FROM entries x WHERE x.event = e.event AND x.class = e.class AND x.value > e.value) + 1 AS rank
     FROM entries e WHERE e.handle = ? AND e.event = ? AND e.class = ?`,
  ).bind(handle, k.event, k.class ?? '')));
  return res.map(r => r.results[0] || null);
}

// Removes a handle and every entry. With `hash`, only if it matches (the owner deleting);
// without, unconditionally (an admin). `block` also bars the handle from being claimed again.
export async function removeHandle(db, handle, { hash = null, block = false, now } = {}) {
  const guard = hash ? ' AND EXISTS (SELECT 1 FROM handles WHERE handle = ? AND token_hash = ?)' : '';
  const match = hash ? [handle, handle, hash] : [handle];
  const stmts = [
    db.prepare(`DELETE FROM entries WHERE handle = ?${guard}`).bind(...match),
    db.prepare(`UPDATE meta SET n = max(0, n - 1) WHERE k = 'handles' AND EXISTS (SELECT 1 FROM handles WHERE handle = ?${hash ? ' AND token_hash = ?' : ''})`).bind(...(hash ? [handle, hash] : [handle])),
    db.prepare(`DELETE FROM handles WHERE handle = ?${hash ? ' AND token_hash = ?' : ''}`).bind(...(hash ? [handle, hash] : [handle])),
  ];
  if (block) stmts.push(db.prepare('INSERT INTO blocked (handle, blocked_at) VALUES (?, ?) ON CONFLICT (handle) DO NOTHING').bind(handle, now));
  const res = await db.batch(stmts);
  return res[2].meta.changes === 1;
}

export async function setVerified(db, handle, event, cls, verified) {
  const r = await db.prepare('UPDATE entries SET verified = ? WHERE handle = ? AND event = ? AND class = ?')
    .bind(verified ? 1 : 0, handle, event, cls ?? '').run();
  return r.meta.changes === 1;
}
export async function removeEntry(db, handle, event, cls) {
  const r = await db.prepare('DELETE FROM entries WHERE handle = ? AND event = ? AND class = ?').bind(handle, event, cls ?? '').run();
  return r.meta.changes === 1;
}

// Gives each row in a best-first list its rank. Equal values share a rank (1, 2, 2, 4), and
// `tied` marks every row that shares one. `more` is one row past the list, when there is one.
export function ranked(rows, more = null) {
  let rank = 0;
  return rows.map((r, i) => {
    if (i === 0 || r.value !== rows[i - 1].value) rank = i + 1;
    const next = i + 1 < rows.length ? rows[i + 1] : more;
    const tied = (i > 0 && rows[i - 1].value === r.value) || (!!next && next.value === r.value);
    return { ...r, rank, tied };
  });
}

// The top `n` of one event and class, ranked, plus whether more rows exist.
export function topQuery(db, event, cls, n) {
  return db.prepare(`SELECT ${ROW} FROM entries WHERE event = ? AND class = ? ORDER BY ${ORDER} LIMIT ?`).bind(event, cls ?? '', n + 1);
}
function finish(result, n) {
  const rows = result.results;
  return { rows: ranked(rows.slice(0, n), rows[n] || null), more: rows.length > n };
}

// The top `n` of every event (each class of a classed event separately), in one round trip.
// Returns { [event]: { rows, more } | { classes: { [class]: { rows, more } } } }.
export async function tops(db, n, events = EVENTS) {
  const plan = [];
  for (const e of events) {
    if (e.classes) for (const c of e.classes) plan.push([e, c.id]);
    else plan.push([e, null]);
  }
  const res = await db.batch(plan.map(([e, c]) => topQuery(db, e.id, c, n)));
  const out = {};
  plan.forEach(([e, c], i) => {
    const part = finish(res[i], n);
    if (c === null) out[e.id] = part;
    else (out[e.id] ??= { classes: {} }).classes[c] = part;
  });
  return out;
}

// One handle's rows with their ranks, in event order.
export async function handleRows(db, handle) {
  const { results } = await db.prepare(
    `SELECT ${ROW},
       (SELECT COUNT(*) FROM entries x WHERE x.event = e.event AND x.class = e.class AND x.value > e.value) + 1 AS rank
     FROM entries e WHERE handle = ?`,
  ).bind(handle).all();
  const order = Object.fromEntries(EVENTS.map((e, i) => [e.id, i]));
  const cls = Object.fromEntries(CLASSES.map((c, i) => [c.id, i]));
  return results.sort((a, b) => (order[a.event] ?? 99) - (order[b.event] ?? 99) || (cls[a.class] ?? -1) - (cls[b.class] ?? -1));
}
