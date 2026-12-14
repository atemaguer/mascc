
CREATE TABLE IF NOT EXISTS meta (
  key   TEXT PRIMARY KEY,
  value TEXT
);
CREATE TABLE IF NOT EXISTS session (
  id            TEXT PRIMARY KEY,
  parent_id     TEXT,
  agent_kind    TEXT NOT NULL DEFAULT 'claude-code',
  agent_type    TEXT,
  label         TEXT,
  worktree_root TEXT,
  branch        TEXT,
  base_commit   TEXT,
  started_at    INTEGER,
  ended_at      INTEGER,
  last_seen_at  INTEGER,
  end_reason    TEXT
);
CREATE TABLE IF NOT EXISTS txn (
  id            INTEGER PRIMARY KEY,
  worktree_root TEXT NOT NULL,
  branch        TEXT,
  base_commit   TEXT,
  status        TEXT NOT NULL DEFAULT 'open',
  began_at      INTEGER,
  ended_at      INTEGER
);
CREATE TABLE IF NOT EXISTS call (
  id             INTEGER PRIMARY KEY,
  call_key       TEXT NOT NULL UNIQUE,
  tool_use_id    TEXT,
  session_id     TEXT,
  txn_id         INTEGER,
  tool_name      TEXT,
  status         TEXT NOT NULL DEFAULT 'pending',
  worktree_root  TEXT,
  branch         TEXT,
  head_commit    TEXT,
  cwd            TEXT,
  ts_pre         INTEGER,
  ts_post        INTEGER,
  duration_ms    INTEGER,
  input_json     TEXT,
  pre_state_json TEXT,
  error          TEXT
);
CREATE TABLE IF NOT EXISTS resource (
  id        INTEGER PRIMARY KEY,
  kind      TEXT NOT NULL,
  scope     TEXT NOT NULL DEFAULT 'repo',
  path      TEXT NOT NULL DEFAULT '',
  symbol    TEXT NOT NULL DEFAULT '',
  facet     TEXT NOT NULL DEFAULT '',
  predicate TEXT NOT NULL DEFAULT '',
  UNIQUE (kind, scope, path, symbol, facet, predicate)
);
CREATE TABLE IF NOT EXISTS access (
  id             INTEGER PRIMARY KEY,
  call_id        INTEGER NOT NULL REFERENCES call(id),
  resource_id    INTEGER REFERENCES resource(id),
  mode           TEXT NOT NULL,
  worktree_root  TEXT,
  line_start     INTEGER,
  line_end       INTEGER,
  old_start      INTEGER,
  old_end        INTEGER,
  version_before TEXT,
  version_after  TEXT,
  detail_json    TEXT
);
CREATE TABLE IF NOT EXISTS lifecycle (
  id          INTEGER PRIMARY KEY,
  session_id  TEXT,
  event       TEXT NOT NULL,
  ts          INTEGER NOT NULL,
  detail_json TEXT
);
CREATE TABLE IF NOT EXISTS raw_payload (
  id         INTEGER PRIMARY KEY,
  call_id    INTEGER,
  session_id TEXT,
  event      TEXT NOT NULL,
  tool_name  TEXT,
  ts         INTEGER NOT NULL,
  json       TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS conflict (
  id          INTEGER PRIMARY KEY,
  kind        TEXT NOT NULL,
  access_a    INTEGER REFERENCES access(id),
  access_b    INTEGER REFERENCES access(id),
  detected_at INTEGER NOT NULL,
  state       TEXT NOT NULL DEFAULT 'open',
  detail_json TEXT
);
CREATE INDEX IF NOT EXISTS call_session_idx  ON call(session_id);
CREATE INDEX IF NOT EXISTS call_ts_idx       ON call(ts_pre);
CREATE INDEX IF NOT EXISTS access_call_idx   ON access(call_id);
CREATE INDEX IF NOT EXISTS access_res_idx    ON access(resource_id);
CREATE INDEX IF NOT EXISTS raw_call_idx      ON raw_payload(call_id);
CREATE INDEX IF NOT EXISTS txn_open_idx      ON txn(worktree_root, branch, status);
