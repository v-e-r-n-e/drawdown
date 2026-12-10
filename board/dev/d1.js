// The part of Cloudflare's D1 API the board uses, over node:sqlite, for the local server and tests.
// prepare(sql).bind(...).first() / .all() / .run(), batch([...]) in one transaction, exec(sql).

import { DatabaseSync } from 'node:sqlite';
import { readFileSync } from 'node:fs';
import { fileURLToPath } from 'node:url';

export const SCHEMA = fileURLToPath(new URL('../schema.sql', import.meta.url));

const plain = row => (row ? { ...row } : null);
const isRead = sql => /^\s*(SELECT|WITH)\b/i.test(sql);

class Statement {
  constructor(db, sql, params = []) { this.db = db; this.sql = sql; this.params = params; }
  bind(...params) {
    for (const p of params) {
      if (p === undefined) throw new TypeError('D1_TYPE_ERROR: undefined cannot be bound');
    }
    return new Statement(this.db, this.sql, params);
  }
  exec() {
    const rows = this.db.raw.prepare(this.sql).all(...this.params).map(plain);
    const changes = isRead(this.sql) ? 0 : this.db.raw.prepare('SELECT changes() AS c').get().c;
    return { success: true, results: rows, meta: { changes } };
  }
  async first(col) {
    const r = this.exec().results[0] ?? null;
    return col && r ? r[col] : r;
  }
  async all() { return this.exec(); }
  async run() { return this.exec(); }
}

export class D1 {
  constructor(path = ':memory:') {
    this.raw = new DatabaseSync(path);
    this.raw.exec('PRAGMA foreign_keys = ON');
  }
  prepare(sql) { return new Statement(this, sql); }
  async batch(stmts) {
    this.raw.exec('BEGIN');
    try {
      const out = stmts.map(s => s.exec());
      this.raw.exec('COMMIT');
      return out;
    } catch (e) {
      this.raw.exec('ROLLBACK');
      throw e;
    }
  }
  async exec(sql) { this.raw.exec(sql); return { count: 0 }; }
  applySchema() { this.raw.exec(readFileSync(SCHEMA, 'utf8')); return this; }
  close() { this.raw.close(); }
}

// A fresh database with the board's schema.
export function openDb(path = ':memory:') {
  return new D1(path).applySchema();
}
