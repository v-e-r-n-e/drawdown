-- drawdown record board, D1 (SQLite) schema. Safe to run more than once.

-- One row per claimed handle. The token itself is never stored, only its SHA-256 hash.
CREATE TABLE IF NOT EXISTS handles (
  handle         TEXT PRIMARY KEY,
  token_hash     TEXT NOT NULL CHECK (length(token_hash) = 64),
  created_at     TEXT NOT NULL,            -- UTC, 2026-11-14T09:12:00Z
  last_submit_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS handles_created ON handles (created_at);
CREATE INDEX IF NOT EXISTS handles_last_submit ON handles (last_submit_at);

-- A handle's best value in each event (and class, for return_month).
-- `class` is '' for events without classes: SQLite treats NULLs as distinct in a key, so NULL
-- would let one handle hold two rows for the same event.
CREATE TABLE IF NOT EXISTS entries (
  handle       TEXT NOT NULL REFERENCES handles (handle) ON DELETE CASCADE,
  event        TEXT NOT NULL,
  class        TEXT NOT NULL DEFAULT '',
  value        REAL NOT NULL CHECK (value > 0),
  start_date   TEXT NOT NULL,              -- the entrant's local dates, YYYY-MM-DD
  end_date     TEXT NOT NULL,
  providers    TEXT NOT NULL,              -- comma-separated provider ids
  turns        INTEGER NOT NULL CHECK (turns >= 1),
  client       TEXT NOT NULL,              -- e.g. drawdown/0.1.0, kept for moderation, never shown
  submitted_at TEXT NOT NULL,              -- UTC, when this value was sent
  verified     INTEGER NOT NULL DEFAULT 0, -- 1 only when an admin has checked it
  PRIMARY KEY (handle, event, class)
);
-- Ranking reads walk this index: best value first, then the earlier record, then the earlier entry.
CREATE INDEX IF NOT EXISTS entries_rank ON entries (event, class, value DESC, end_date, submitted_at, handle);

-- Handles an admin has removed and barred from being claimed again.
CREATE TABLE IF NOT EXISTS blocked (
  handle     TEXT PRIMARY KEY,
  blocked_at TEXT NOT NULL
);

-- Small counters. `handles` is the number of claimed handles.
CREATE TABLE IF NOT EXISTS meta (
  k TEXT PRIMARY KEY,
  n INTEGER NOT NULL DEFAULT 0
);
INSERT INTO meta (k, n) VALUES ('handles', 0) ON CONFLICT (k) DO NOTHING;

-- Rate limiting. `client` is a truncated salted hash, never an address; `salt` holds one random
-- value per UTC day. Rows from earlier days are deleted on the first request of each new day.
CREATE TABLE IF NOT EXISTS salt (
  day   TEXT PRIMARY KEY,
  value TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS rate (
  day    TEXT NOT NULL,
  client TEXT NOT NULL,
  k      TEXT NOT NULL,                    -- what is counted, e.g. submit_hour@13 or claim_day
  n      INTEGER NOT NULL,
  PRIMARY KEY (day, client, k)
);
