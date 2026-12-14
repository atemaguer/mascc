-- A mascc store at schema version 10, as `sqlite3 state.db .dump` prints it, plus its user_version (which .dump leaves
-- out). Made with the TypeScript build's migrations 1-10 (src/store.ts MIGRATIONS). Notifications with the finding ids of
-- before 2026-11-17 (resting, breaks_callers, write_skew, breach_*), which version 11 renames.
-- test/conformance/store.test.ts (spec/gaps.md U9).
PRAGMA foreign_keys=OFF;
BEGIN TRANSACTION;
CREATE TABLE meta (
  key   TEXT PRIMARY KEY,
  value TEXT
);
CREATE TABLE session (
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
, model TEXT);
CREATE TABLE txn (
  id            INTEGER PRIMARY KEY,
  worktree_root TEXT NOT NULL,
  branch        TEXT,
  base_commit   TEXT,
  status        TEXT NOT NULL DEFAULT 'open',
  began_at      INTEGER,
  ended_at      INTEGER
, policy TEXT NOT NULL DEFAULT 'branch', task_key TEXT);
CREATE TABLE call (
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
, prompt_id TEXT);
CREATE TABLE resource (
  id        INTEGER PRIMARY KEY,
  kind      TEXT NOT NULL,
  scope     TEXT NOT NULL DEFAULT 'repo',
  path      TEXT NOT NULL DEFAULT '',
  symbol    TEXT NOT NULL DEFAULT '',
  facet     TEXT NOT NULL DEFAULT '',
  predicate TEXT NOT NULL DEFAULT '',
  UNIQUE (kind, scope, path, symbol, facet, predicate)
);
CREATE TABLE access (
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
CREATE TABLE lifecycle (
  id          INTEGER PRIMARY KEY,
  session_id  TEXT,
  event       TEXT NOT NULL,
  ts          INTEGER NOT NULL,
  detail_json TEXT
);
CREATE TABLE raw_payload (
  id         INTEGER PRIMARY KEY,
  call_id    INTEGER,
  session_id TEXT,
  event      TEXT NOT NULL,
  tool_name  TEXT,
  ts         INTEGER NOT NULL,
  json       TEXT NOT NULL
);
CREATE TABLE conflict (
  id          INTEGER PRIMARY KEY,
  kind        TEXT NOT NULL,
  access_a    INTEGER REFERENCES access(id),
  access_b    INTEGER REFERENCES access(id),
  detected_at INTEGER NOT NULL,
  state       TEXT NOT NULL DEFAULT 'open',
  detail_json TEXT
);
CREATE TABLE txn_event (
      id          INTEGER PRIMARY KEY,
      txn_id      INTEGER NOT NULL REFERENCES txn(id),
      kind        TEXT NOT NULL,
      ts          INTEGER NOT NULL,
      detail_json TEXT
    );
CREATE TABLE notification (
      id                INTEGER PRIMARY KEY,
      recipient_session TEXT NOT NULL,
      recipient_txn     INTEGER,
      source_session    TEXT,
      source_txn        INTEGER,
      source_call       INTEGER,
      kind              TEXT NOT NULL,
      severity          TEXT NOT NULL,
      path              TEXT,
      message           TEXT NOT NULL,
      detail_json       TEXT,
      dedupe_key        TEXT NOT NULL UNIQUE,
      coalesce_key      TEXT,
      created_at        INTEGER NOT NULL,
      delivered_at      INTEGER,
      delivered_call    INTEGER
    , hook_ms INTEGER);
INSERT INTO notification VALUES(1,'s',NULL,NULL,NULL,NULL,'resting','high',NULL,'m','{"kind":"resting","severity":"high","txnId":1,"path":"a.py","message":"m"}','k0',NULL,1,NULL,NULL,NULL);
INSERT INTO notification VALUES(2,'s',NULL,NULL,NULL,NULL,'breaks_callers','high',NULL,'m','{"kind":"breaks_callers","severity":"high","txnId":1,"path":"a.py","message":"m","callers":[{"path":"b.py","line":3,"text":"f(1)"}]}','check:breaks_callers:1:a.py:x:s1','live:breaks_callers:s:2:a.py',1,NULL,NULL,NULL);
INSERT INTO notification VALUES(3,'s',NULL,NULL,NULL,NULL,'breaks_callers','high',NULL,'m','{"precision":"symbol","reason":"callers","callers":[]}','check:breaks_callers:1:a.py:x:s2','live:breaks_callers:s:2:a.py',1,NULL,NULL,NULL);
INSERT INTO notification VALUES(4,'s',NULL,NULL,NULL,NULL,'write_skew','high',NULL,'m','{"kind":"write_skew","severity":"high","txnId":1,"path":"a.py","message":"m"}','k3',NULL,1,NULL,NULL,NULL);
INSERT INTO notification VALUES(5,'s',NULL,NULL,NULL,NULL,'breach_cross_worktree','high',NULL,'m','{"kind":"breach_cross_worktree","severity":"high","txnId":1,"path":"a.py","message":"m"}','k4',NULL,1,NULL,NULL,NULL);
INSERT INTO notification VALUES(6,'s',NULL,NULL,NULL,NULL,'breach_shared_worktree','high',NULL,'m','{"worktree":"/w","shared":true}','k5',NULL,1,NULL,NULL,NULL);
INSERT INTO notification VALUES(7,'s',NULL,NULL,NULL,NULL,'stale_read','high',NULL,'m','{"kind":"stale_read","severity":"high","txnId":1,"path":"a.py","message":"m"}','k6',NULL,1,NULL,NULL,NULL);
INSERT INTO notification VALUES(8,'s',NULL,NULL,NULL,NULL,'ww','high',NULL,'m','not json','k7',NULL,1,NULL,NULL,NULL);
INSERT INTO notification VALUES(9,'s',NULL,NULL,NULL,NULL,'dirty_read','high',NULL,'m',NULL,'k8',NULL,1,NULL,NULL,NULL);
CREATE TABLE commit_rec (
      id          INTEGER PRIMARY KEY,
      txn_id      INTEGER NOT NULL REFERENCES txn(id),
      target      TEXT NOT NULL,
      base        TEXT,
      target_tip  TEXT,
      candidate   TEXT,
      result      TEXT NOT NULL,
      reason      TEXT,
      attempts    INTEGER NOT NULL DEFAULT 1,
      checks_json TEXT,
      started_at  INTEGER NOT NULL,
      finished_at INTEGER
    , cause TEXT, waits_for_json TEXT);
CREATE TABLE gate_check (
      id           INTEGER PRIMARY KEY,
      command      TEXT NOT NULL,
      added_by_txn INTEGER REFERENCES txn(id),
      added_at     INTEGER NOT NULL,
      active       INTEGER NOT NULL DEFAULT 1
    );
CREATE TABLE reservation (
      id          INTEGER PRIMARY KEY,
      task_key    TEXT NOT NULL,
      txn_id      INTEGER REFERENCES txn(id),
      paths_json  TEXT NOT NULL,
      rejections  INTEGER NOT NULL,
      created_at  INTEGER NOT NULL,
      released_at INTEGER,
      release_reason TEXT
    );
CREATE TABLE workspace (
      worktree_root TEXT PRIMARY KEY,
      branch        TEXT,
      base_commit   TEXT,
      target        TEXT,
      origin        TEXT NOT NULL,
      name          TEXT,
      session_id    TEXT,
      task_key      TEXT,
      created_at    INTEGER NOT NULL,
      removed_at    INTEGER
    );
CREATE TABLE peek (
      id          INTEGER PRIMARY KEY,
      txn_id      INTEGER NOT NULL REFERENCES txn(id),
      session_id  TEXT,
      call_id     INTEGER,
      access_id   INTEGER,
      peer_txn    INTEGER NOT NULL REFERENCES txn(id),
      path        TEXT NOT NULL,
      symbol      TEXT,
      version     TEXT,
      content     TEXT,
      own_content TEXT,
      symbols_json TEXT,
      ts          INTEGER NOT NULL
    , source TEXT NOT NULL DEFAULT 'command');
CREATE TABLE peek_dep (
      id              INTEGER PRIMARY KEY,
      txn_id          INTEGER NOT NULL REFERENCES txn(id),
      peer_txn        INTEGER NOT NULL REFERENCES txn(id),
      path            TEXT NOT NULL,
      symbol          TEXT NOT NULL,
      peek_id         INTEGER NOT NULL REFERENCES peek(id),
      contract_json   TEXT,
      warned_json     TEXT,
      dropped_warned  INTEGER NOT NULL DEFAULT 0,
      created_at      INTEGER NOT NULL,
      UNIQUE (txn_id, peer_txn, path, symbol)
    );
CREATE INDEX call_session_idx  ON call(session_id);
CREATE INDEX call_ts_idx       ON call(ts_pre);
CREATE INDEX access_call_idx   ON access(call_id);
CREATE INDEX access_res_idx    ON access(resource_id);
CREATE INDEX raw_call_idx      ON raw_payload(call_id);
CREATE INDEX txn_open_idx      ON txn(worktree_root, branch, status);
CREATE INDEX txn_event_txn_idx ON txn_event(txn_id);
CREATE INDEX call_prompt_idx ON call(prompt_id);
CREATE INDEX call_txn_idx ON call(txn_id);
CREATE INDEX notification_pending_idx ON notification(recipient_session, delivered_at);
CREATE INDEX notification_coalesce_idx ON notification(coalesce_key, delivered_at);
CREATE INDEX access_mode_idx ON access(resource_id, mode);
CREATE INDEX commit_rec_txn_idx ON commit_rec(txn_id);
CREATE INDEX txn_task_idx ON txn(task_key);
CREATE INDEX reservation_active_idx ON reservation(released_at);
CREATE INDEX peek_txn_idx ON peek(txn_id);
CREATE INDEX peek_call_idx ON peek(call_id);
CREATE INDEX peek_dep_peer_idx ON peek_dep(peer_txn);
COMMIT;
PRAGMA user_version = 10;
