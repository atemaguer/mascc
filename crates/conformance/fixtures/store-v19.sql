-- v0.1.0 (72310545), sqlite3 .dump after one Read in a new repository. Paths anonymized.
PRAGMA foreign_keys=OFF;
BEGIN TRANSACTION;
CREATE TABLE meta (
  key   TEXT PRIMARY KEY,
  value TEXT
);
INSERT INTO meta VALUES('host','local');
INSERT INTO meta VALUES('arrival:1','./');
CREATE TABLE session (
  id            TEXT PRIMARY KEY,
  parent_id     TEXT,
  agent_kind    TEXT NOT NULL DEFAULT 'claude-code',
  agent_type    TEXT,
  label         TEXT,
  branch        TEXT,
  base_commit   TEXT,
  started_at    INTEGER,
  ended_at      INTEGER,
  last_seen_at  INTEGER,
  end_reason    TEXT
, model TEXT, started_rev INTEGER, last_seen_rev INTEGER, ended_rev INTEGER, workspace_id TEXT, harness TEXT);
INSERT INTO session VALUES('release-fixture',NULL,'claude-code',NULL,NULL,'main','566c3e90dc8c8827929f4fd390d53865ce01bff2',1797359283753,NULL,1797359283753,NULL,NULL,1,1,NULL,'ws-c8f1aaa8c489a9a7',NULL);
CREATE TABLE txn (
  id            INTEGER PRIMARY KEY,
  branch        TEXT,
  base_commit   TEXT,
  status        TEXT NOT NULL DEFAULT 'open',
  began_at      INTEGER,
  ended_at      INTEGER
, policy TEXT NOT NULL DEFAULT 'branch', task_key TEXT, began_rev INTEGER, ended_rev INTEGER, lease_rev INTEGER, lease_expires_at INTEGER, workspace_id TEXT, host TEXT, host_id INTEGER, content TEXT, current_host TEXT, current_hlc INTEGER);
INSERT INTO txn VALUES(1,'main','566c3e90dc8c8827929f4fd390d53865ce01bff2','open',1797359283753,NULL,'branch',NULL,1,NULL,1,1797361083753,'ws-c8f1aaa8c489a9a7','local',1,NULL,NULL,NULL);
CREATE TABLE call (
  id             INTEGER PRIMARY KEY,
  call_key       TEXT NOT NULL UNIQUE,
  tool_use_id    TEXT,
  session_id     TEXT,
  txn_id         INTEGER,
  tool_name      TEXT,
  status         TEXT NOT NULL DEFAULT 'pending',
  branch         TEXT,
  head_commit    TEXT,
  cwd            TEXT,
  ts_pre         INTEGER,
  ts_post        INTEGER,
  duration_ms    INTEGER,
  input_json     TEXT,
  pre_state_json TEXT,
  error          TEXT
, prompt_id TEXT, rev_pre INTEGER, rev_post INTEGER, workspace_id TEXT);
INSERT INTO call VALUES(1,'fixture','fixture','release-fixture',1,'Read','ok','main','566c3e90dc8c8827929f4fd390d53865ce01bff2','/fixture/repo',NULL,1797359283753,NULL,'{"file_path":"README.md"}',NULL,NULL,NULL,NULL,1,'ws-c8f1aaa8c489a9a7');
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
INSERT INTO resource VALUES(1,'file','repo','README.md','','','');
CREATE TABLE access (
  id             INTEGER PRIMARY KEY,
  call_id        INTEGER NOT NULL REFERENCES call(id),
  resource_id    INTEGER REFERENCES resource(id),
  mode           TEXT NOT NULL,
  line_start     INTEGER,
  line_end       INTEGER,
  old_start      INTEGER,
  old_end        INTEGER,
  version_before TEXT,
  version_after  TEXT,
  detail_json    TEXT
, rev INTEGER, workspace_id TEXT);
INSERT INTO access VALUES(1,1,1,'read',1,1,NULL,NULL,'1549b67ca5936e6893c89221d508697e7e97d42b',NULL,NULL,1,'ws-c8f1aaa8c489a9a7');
CREATE TABLE lifecycle (
  id          INTEGER PRIMARY KEY,
  session_id  TEXT,
  event       TEXT NOT NULL,
  ts          INTEGER NOT NULL,
  detail_json TEXT
, rev INTEGER);
CREATE TABLE raw_payload (
  id         INTEGER PRIMARY KEY,
  call_id    INTEGER,
  session_id TEXT,
  event      TEXT NOT NULL,
  tool_name  TEXT,
  ts         INTEGER NOT NULL,
  json       TEXT NOT NULL
, rev INTEGER);
CREATE TABLE conflict (
  id          INTEGER PRIMARY KEY,
  kind        TEXT NOT NULL,
  access_a    INTEGER REFERENCES access(id),
  access_b    INTEGER REFERENCES access(id),
  detected_at INTEGER NOT NULL,
  state       TEXT NOT NULL DEFAULT 'open',
  detail_json TEXT
, detected_rev INTEGER);
CREATE TABLE txn_event (
      id          INTEGER PRIMARY KEY,
      txn_id      INTEGER NOT NULL REFERENCES txn(id),
      kind        TEXT NOT NULL,
      ts          INTEGER NOT NULL,
      detail_json TEXT
    , rev INTEGER);
INSERT INTO txn_event VALUES(1,1,'begin',1797359283753,'{"base_commit":"566c3e90dc8c8827929f4fd390d53865ce01bff2"}',1);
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
    , hook_ms INTEGER, delivered_rev INTEGER, created_rev INTEGER);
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
    , cause TEXT, waits_for_json TEXT, started_rev INTEGER, finished_rev INTEGER);
CREATE TABLE gate_check (
      id           INTEGER PRIMARY KEY,
      command      TEXT NOT NULL,
      added_by_txn INTEGER REFERENCES txn(id),
      added_at     INTEGER NOT NULL,
      active       INTEGER NOT NULL DEFAULT 1
    , added_rev INTEGER);
CREATE TABLE reservation (
      id          INTEGER PRIMARY KEY,
      task_key    TEXT NOT NULL,
      txn_id      INTEGER REFERENCES txn(id),
      paths_json  TEXT NOT NULL,
      rejections  INTEGER NOT NULL,
      created_at  INTEGER NOT NULL,
      released_at INTEGER,
      release_reason TEXT
    , created_rev INTEGER, released_rev INTEGER);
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
    , source TEXT NOT NULL DEFAULT 'command', rev INTEGER);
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
      created_at      INTEGER NOT NULL, created_rev INTEGER,
      UNIQUE (txn_id, peer_txn, path, symbol)
    );
CREATE TABLE revision (
      id     INTEGER PRIMARY KEY CHECK (id = 1),
      rev    INTEGER NOT NULL,
      pinned INTEGER NOT NULL DEFAULT 0  -- 1 inside withTx: its events share the revision it took
    , hlc INTEGER NOT NULL DEFAULT 0);
INSERT INTO revision VALUES(1,1,0,117791738020036609);
CREATE TABLE IF NOT EXISTS "workspace" (
      id           TEXT PRIMARY KEY,
      repository   TEXT NOT NULL,
      kind         TEXT NOT NULL,
      machine      TEXT NOT NULL,
      locator      TEXT NOT NULL,
      owner        TEXT,
      branch       TEXT,
      base_commit  TEXT,
      target       TEXT,
      origin       TEXT NOT NULL,
      name         TEXT,
      task_key     TEXT,
      created_at   INTEGER,
      removed_at   INTEGER,
      created_rev  INTEGER,
      removed_rev  INTEGER
    , user TEXT, forward_seq INTEGER NOT NULL DEFAULT 0);
INSERT INTO workspace VALUES('ws-c8f1aaa8c489a9a7','repo-cdb7f2d14059','git-worktree','local','/fixture/repo',NULL,NULL,NULL,NULL,'seen',NULL,NULL,NULL,NULL,NULL,NULL,NULL,0);
CREATE TABLE event_log (
      host       TEXT NOT NULL,
      seq        INTEGER NOT NULL,
      hlc        INTEGER NOT NULL,
      ts         INTEGER NOT NULL,
      rev        INTEGER,
      kind       TEXT NOT NULL,
      work       TEXT,
      body_json  TEXT NOT NULL,
      PRIMARY KEY (host, seq)
    );
INSERT INTO event_log VALUES('local',1,117791738020036608,1797359283753,1,'txn','local:1','{"event":"begin","detail":{"base_commit":"566c3e90dc8c8827929f4fd390d53865ce01bff2"},"work":{"id":"local:1","branch":"main","baseCommit":"566c3e90dc8c8827929f4fd390d53865ce01bff2","status":"open","beganAt":1797359283753,"endedAt":null,"policy":"branch","taskKey":null,"content":"full","currentHost":"local","workspace":{"id":"ws-c8f1aaa8c489a9a7","kind":"git-worktree","machine":"local","locator":"/fixture/repo","branch":null,"baseCommit":null,"target":null,"origin":"seen","name":null,"taskKey":null,"createdAt":null,"removedAt":null,"user":null}}}');
INSERT INTO event_log VALUES('local',2,117791738020036609,1797359283753,1,'hook','local:1','{"args":["--agent","claude-code"],"input":"{\"session_id\":\"release-fixture\",\"hook_event_name\":\"PostToolUse\",\"tool_name\":\"Read\",\"tool_use_id\":\"fixture\",\"tool_input\":{\"file_path\":\"README.md\"},\"cwd\":\"/fixture/repo\"}","head":"566c3e90dc8c8827929f4fd390d53865ce01bff2","branch":"main","capture":{"accesses":[{"mode":"read","resource":{"kind":"file","scope":"repo","path":"README.md","symbol":"","facet":"","predicate":""},"workspaceId":"ws-c8f1aaa8c489a9a7","lineStart":1,"lineEnd":1,"oldStart":null,"oldEnd":null,"versionBefore":"1549b67ca5936e6893c89221d508697e7e97d42b","versionAfter":null,"detail":null}]},"shown":[],"agentLabel":null,"task":null,"workspace":{"id":"ws-c8f1aaa8c489a9a7","kind":"git-worktree","machine":"local","locator":"/fixture/repo"}}');
CREATE VIEW txn_workspace AS
      SELECT t.*, w.repository AS repository, w.kind AS kind, w.machine AS machine, w.locator AS locator FROM txn t JOIN workspace w ON w.id = t.workspace_id;
CREATE TRIGGER session_started_rev_insert AFTER INSERT ON session WHEN NEW.started_at IS NOT NULL BEGIN
      UPDATE revision SET rev = rev + 1 WHERE pinned = 0;
    UPDATE session SET started_rev = (SELECT rev FROM revision) WHERE rowid = NEW.rowid;
    END;
CREATE TRIGGER session_started_rev_update AFTER UPDATE OF started_at ON session WHEN NEW.started_at IS NOT NULL BEGIN
      UPDATE revision SET rev = rev + 1 WHERE pinned = 0;
    UPDATE session SET started_rev = (SELECT rev FROM revision) WHERE rowid = NEW.rowid;
    END;
CREATE TRIGGER session_started_rev_clear AFTER UPDATE OF started_at ON session WHEN NEW.started_at IS NULL BEGIN
      UPDATE session SET started_rev = NULL WHERE rowid = NEW.rowid;
    END;
CREATE TRIGGER txn_began_rev_insert AFTER INSERT ON txn WHEN NEW.began_at IS NOT NULL BEGIN
      UPDATE revision SET rev = rev + 1 WHERE pinned = 0;
    UPDATE txn SET began_rev = (SELECT rev FROM revision) WHERE rowid = NEW.rowid;
    END;
CREATE TRIGGER txn_began_rev_update AFTER UPDATE OF began_at ON txn WHEN NEW.began_at IS NOT NULL BEGIN
      UPDATE revision SET rev = rev + 1 WHERE pinned = 0;
    UPDATE txn SET began_rev = (SELECT rev FROM revision) WHERE rowid = NEW.rowid;
    END;
CREATE TRIGGER txn_began_rev_clear AFTER UPDATE OF began_at ON txn WHEN NEW.began_at IS NULL BEGIN
      UPDATE txn SET began_rev = NULL WHERE rowid = NEW.rowid;
    END;
CREATE TRIGGER txn_event_rev_insert AFTER INSERT ON txn_event WHEN NEW.ts IS NOT NULL BEGIN
      UPDATE revision SET rev = rev + 1 WHERE pinned = 0;
    UPDATE txn_event SET rev = (SELECT rev FROM revision) WHERE rowid = NEW.rowid;
    END;
CREATE TRIGGER txn_event_rev_update AFTER UPDATE OF ts ON txn_event WHEN NEW.ts IS NOT NULL BEGIN
      UPDATE revision SET rev = rev + 1 WHERE pinned = 0;
    UPDATE txn_event SET rev = (SELECT rev FROM revision) WHERE rowid = NEW.rowid;
    END;
CREATE TRIGGER txn_event_rev_clear AFTER UPDATE OF ts ON txn_event WHEN NEW.ts IS NULL BEGIN
      UPDATE txn_event SET rev = NULL WHERE rowid = NEW.rowid;
    END;
CREATE TRIGGER call_rev_pre_insert AFTER INSERT ON call WHEN NEW.ts_pre IS NOT NULL BEGIN
      UPDATE revision SET rev = rev + 1 WHERE pinned = 0;
    UPDATE call SET rev_pre = (SELECT rev FROM revision) WHERE rowid = NEW.rowid;
    END;
CREATE TRIGGER call_rev_pre_update AFTER UPDATE OF ts_pre ON call WHEN NEW.ts_pre IS NOT NULL BEGIN
      UPDATE revision SET rev = rev + 1 WHERE pinned = 0;
    UPDATE call SET rev_pre = (SELECT rev FROM revision) WHERE rowid = NEW.rowid;
    END;
CREATE TRIGGER call_rev_pre_clear AFTER UPDATE OF ts_pre ON call WHEN NEW.ts_pre IS NULL BEGIN
      UPDATE call SET rev_pre = NULL WHERE rowid = NEW.rowid;
    END;
CREATE TRIGGER notification_delivered_rev_insert AFTER INSERT ON notification WHEN NEW.delivered_at IS NOT NULL BEGIN
      UPDATE revision SET rev = rev + 1 WHERE pinned = 0;
    UPDATE notification SET delivered_rev = (SELECT rev FROM revision) WHERE rowid = NEW.rowid;
    END;
CREATE TRIGGER notification_delivered_rev_update AFTER UPDATE OF delivered_at ON notification WHEN NEW.delivered_at IS NOT NULL BEGIN
      UPDATE revision SET rev = rev + 1 WHERE pinned = 0;
    UPDATE notification SET delivered_rev = (SELECT rev FROM revision) WHERE rowid = NEW.rowid;
    END;
CREATE TRIGGER notification_delivered_rev_clear AFTER UPDATE OF delivered_at ON notification WHEN NEW.delivered_at IS NULL BEGIN
      UPDATE notification SET delivered_rev = NULL WHERE rowid = NEW.rowid;
    END;
CREATE TRIGGER peek_rev_insert AFTER INSERT ON peek WHEN NEW.ts IS NOT NULL BEGIN
      UPDATE revision SET rev = rev + 1 WHERE pinned = 0;
    UPDATE peek SET rev = (SELECT rev FROM revision) WHERE rowid = NEW.rowid;
    END;
CREATE TRIGGER peek_rev_update AFTER UPDATE OF ts ON peek WHEN NEW.ts IS NOT NULL BEGIN
      UPDATE revision SET rev = rev + 1 WHERE pinned = 0;
    UPDATE peek SET rev = (SELECT rev FROM revision) WHERE rowid = NEW.rowid;
    END;
CREATE TRIGGER peek_rev_clear AFTER UPDATE OF ts ON peek WHEN NEW.ts IS NULL BEGIN
      UPDATE peek SET rev = NULL WHERE rowid = NEW.rowid;
    END;
CREATE TRIGGER access_rev_insert AFTER INSERT ON access BEGIN
      UPDATE revision SET rev = rev + 1 WHERE pinned = 0;
    UPDATE access SET rev = (SELECT rev FROM revision) WHERE rowid = NEW.rowid;
    END;
CREATE TRIGGER peek_dep_created_rev_insert AFTER INSERT ON peek_dep WHEN NEW.created_at IS NOT NULL BEGIN
      UPDATE revision SET rev = rev + 1 WHERE pinned = 0;
    UPDATE peek_dep SET created_rev = (SELECT rev FROM revision) WHERE rowid = NEW.rowid;
    END;
CREATE TRIGGER peek_dep_created_rev_update AFTER UPDATE OF created_at ON peek_dep WHEN NEW.created_at IS NOT NULL BEGIN
      UPDATE revision SET rev = rev + 1 WHERE pinned = 0;
    UPDATE peek_dep SET created_rev = (SELECT rev FROM revision) WHERE rowid = NEW.rowid;
    END;
CREATE TRIGGER peek_dep_created_rev_clear AFTER UPDATE OF created_at ON peek_dep WHEN NEW.created_at IS NULL BEGIN
      UPDATE peek_dep SET created_rev = NULL WHERE rowid = NEW.rowid;
    END;
CREATE TRIGGER notification_created_rev_insert AFTER INSERT ON notification WHEN NEW.created_at IS NOT NULL BEGIN
      UPDATE revision SET rev = rev + 1 WHERE pinned = 0;
    UPDATE notification SET created_rev = (SELECT rev FROM revision) WHERE rowid = NEW.rowid;
    END;
CREATE TRIGGER notification_created_rev_update AFTER UPDATE OF created_at ON notification WHEN NEW.created_at IS NOT NULL BEGIN
      UPDATE revision SET rev = rev + 1 WHERE pinned = 0;
    UPDATE notification SET created_rev = (SELECT rev FROM revision) WHERE rowid = NEW.rowid;
    END;
CREATE TRIGGER notification_created_rev_clear AFTER UPDATE OF created_at ON notification WHEN NEW.created_at IS NULL BEGIN
      UPDATE notification SET created_rev = NULL WHERE rowid = NEW.rowid;
    END;
CREATE TRIGGER call_rev_post_insert AFTER INSERT ON call WHEN NEW.ts_post IS NOT NULL BEGIN
      UPDATE revision SET rev = rev + 1 WHERE pinned = 0;
    UPDATE call SET rev_post = (SELECT rev FROM revision) WHERE rowid = NEW.rowid;
    END;
CREATE TRIGGER call_rev_post_update AFTER UPDATE OF ts_post ON call WHEN NEW.ts_post IS NOT NULL BEGIN
      UPDATE revision SET rev = rev + 1 WHERE pinned = 0;
    UPDATE call SET rev_post = (SELECT rev FROM revision) WHERE rowid = NEW.rowid;
    END;
CREATE TRIGGER call_rev_post_clear AFTER UPDATE OF ts_post ON call WHEN NEW.ts_post IS NULL BEGIN
      UPDATE call SET rev_post = NULL WHERE rowid = NEW.rowid;
    END;
CREATE TRIGGER conflict_detected_rev_insert AFTER INSERT ON conflict WHEN NEW.detected_at IS NOT NULL BEGIN
      UPDATE revision SET rev = rev + 1 WHERE pinned = 0;
    UPDATE conflict SET detected_rev = (SELECT rev FROM revision) WHERE rowid = NEW.rowid;
    END;
CREATE TRIGGER conflict_detected_rev_update AFTER UPDATE OF detected_at ON conflict WHEN NEW.detected_at IS NOT NULL BEGIN
      UPDATE revision SET rev = rev + 1 WHERE pinned = 0;
    UPDATE conflict SET detected_rev = (SELECT rev FROM revision) WHERE rowid = NEW.rowid;
    END;
CREATE TRIGGER conflict_detected_rev_clear AFTER UPDATE OF detected_at ON conflict WHEN NEW.detected_at IS NULL BEGIN
      UPDATE conflict SET detected_rev = NULL WHERE rowid = NEW.rowid;
    END;
CREATE TRIGGER lifecycle_rev_insert AFTER INSERT ON lifecycle WHEN NEW.ts IS NOT NULL BEGIN
      UPDATE revision SET rev = rev + 1 WHERE pinned = 0;
    UPDATE lifecycle SET rev = (SELECT rev FROM revision) WHERE rowid = NEW.rowid;
    END;
CREATE TRIGGER lifecycle_rev_update AFTER UPDATE OF ts ON lifecycle WHEN NEW.ts IS NOT NULL BEGIN
      UPDATE revision SET rev = rev + 1 WHERE pinned = 0;
    UPDATE lifecycle SET rev = (SELECT rev FROM revision) WHERE rowid = NEW.rowid;
    END;
CREATE TRIGGER lifecycle_rev_clear AFTER UPDATE OF ts ON lifecycle WHEN NEW.ts IS NULL BEGIN
      UPDATE lifecycle SET rev = NULL WHERE rowid = NEW.rowid;
    END;
CREATE TRIGGER raw_payload_rev_insert AFTER INSERT ON raw_payload WHEN NEW.ts IS NOT NULL BEGIN
      UPDATE revision SET rev = rev + 1 WHERE pinned = 0;
    UPDATE raw_payload SET rev = (SELECT rev FROM revision) WHERE rowid = NEW.rowid;
    END;
CREATE TRIGGER raw_payload_rev_update AFTER UPDATE OF ts ON raw_payload WHEN NEW.ts IS NOT NULL BEGIN
      UPDATE revision SET rev = rev + 1 WHERE pinned = 0;
    UPDATE raw_payload SET rev = (SELECT rev FROM revision) WHERE rowid = NEW.rowid;
    END;
CREATE TRIGGER raw_payload_rev_clear AFTER UPDATE OF ts ON raw_payload WHEN NEW.ts IS NULL BEGIN
      UPDATE raw_payload SET rev = NULL WHERE rowid = NEW.rowid;
    END;
CREATE TRIGGER session_last_seen_rev_insert AFTER INSERT ON session WHEN NEW.last_seen_at IS NOT NULL BEGIN
      UPDATE revision SET rev = rev + 1 WHERE pinned = 0;
    UPDATE session SET last_seen_rev = (SELECT rev FROM revision) WHERE rowid = NEW.rowid;
    END;
CREATE TRIGGER session_last_seen_rev_update AFTER UPDATE OF last_seen_at ON session WHEN NEW.last_seen_at IS NOT NULL BEGIN
      UPDATE revision SET rev = rev + 1 WHERE pinned = 0;
    UPDATE session SET last_seen_rev = (SELECT rev FROM revision) WHERE rowid = NEW.rowid;
    END;
CREATE TRIGGER session_last_seen_rev_clear AFTER UPDATE OF last_seen_at ON session WHEN NEW.last_seen_at IS NULL BEGIN
      UPDATE session SET last_seen_rev = NULL WHERE rowid = NEW.rowid;
    END;
CREATE TRIGGER commit_rec_started_rev_insert AFTER INSERT ON commit_rec WHEN NEW.started_at IS NOT NULL BEGIN
      UPDATE revision SET rev = rev + 1 WHERE pinned = 0;
    UPDATE commit_rec SET started_rev = (SELECT rev FROM revision) WHERE rowid = NEW.rowid;
    END;
CREATE TRIGGER commit_rec_started_rev_update AFTER UPDATE OF started_at ON commit_rec WHEN NEW.started_at IS NOT NULL BEGIN
      UPDATE revision SET rev = rev + 1 WHERE pinned = 0;
    UPDATE commit_rec SET started_rev = (SELECT rev FROM revision) WHERE rowid = NEW.rowid;
    END;
CREATE TRIGGER commit_rec_started_rev_clear AFTER UPDATE OF started_at ON commit_rec WHEN NEW.started_at IS NULL BEGIN
      UPDATE commit_rec SET started_rev = NULL WHERE rowid = NEW.rowid;
    END;
CREATE TRIGGER commit_rec_finished_rev_insert AFTER INSERT ON commit_rec WHEN NEW.finished_at IS NOT NULL BEGIN
      UPDATE revision SET rev = rev + 1 WHERE pinned = 0;
    UPDATE commit_rec SET finished_rev = (SELECT rev FROM revision) WHERE rowid = NEW.rowid;
    END;
CREATE TRIGGER commit_rec_finished_rev_update AFTER UPDATE OF finished_at ON commit_rec WHEN NEW.finished_at IS NOT NULL BEGIN
      UPDATE revision SET rev = rev + 1 WHERE pinned = 0;
    UPDATE commit_rec SET finished_rev = (SELECT rev FROM revision) WHERE rowid = NEW.rowid;
    END;
CREATE TRIGGER commit_rec_finished_rev_clear AFTER UPDATE OF finished_at ON commit_rec WHEN NEW.finished_at IS NULL BEGIN
      UPDATE commit_rec SET finished_rev = NULL WHERE rowid = NEW.rowid;
    END;
CREATE TRIGGER reservation_created_rev_insert AFTER INSERT ON reservation WHEN NEW.created_at IS NOT NULL BEGIN
      UPDATE revision SET rev = rev + 1 WHERE pinned = 0;
    UPDATE reservation SET created_rev = (SELECT rev FROM revision) WHERE rowid = NEW.rowid;
    END;
CREATE TRIGGER reservation_created_rev_update AFTER UPDATE OF created_at ON reservation WHEN NEW.created_at IS NOT NULL BEGIN
      UPDATE revision SET rev = rev + 1 WHERE pinned = 0;
    UPDATE reservation SET created_rev = (SELECT rev FROM revision) WHERE rowid = NEW.rowid;
    END;
CREATE TRIGGER reservation_created_rev_clear AFTER UPDATE OF created_at ON reservation WHEN NEW.created_at IS NULL BEGIN
      UPDATE reservation SET created_rev = NULL WHERE rowid = NEW.rowid;
    END;
CREATE TRIGGER reservation_released_rev_insert AFTER INSERT ON reservation WHEN NEW.released_at IS NOT NULL BEGIN
      UPDATE revision SET rev = rev + 1 WHERE pinned = 0;
    UPDATE reservation SET released_rev = (SELECT rev FROM revision) WHERE rowid = NEW.rowid;
    END;
CREATE TRIGGER reservation_released_rev_update AFTER UPDATE OF released_at ON reservation WHEN NEW.released_at IS NOT NULL BEGIN
      UPDATE revision SET rev = rev + 1 WHERE pinned = 0;
    UPDATE reservation SET released_rev = (SELECT rev FROM revision) WHERE rowid = NEW.rowid;
    END;
CREATE TRIGGER reservation_released_rev_clear AFTER UPDATE OF released_at ON reservation WHEN NEW.released_at IS NULL BEGIN
      UPDATE reservation SET released_rev = NULL WHERE rowid = NEW.rowid;
    END;
CREATE TRIGGER gate_check_added_rev_insert AFTER INSERT ON gate_check WHEN NEW.added_at IS NOT NULL BEGIN
      UPDATE revision SET rev = rev + 1 WHERE pinned = 0;
    UPDATE gate_check SET added_rev = (SELECT rev FROM revision) WHERE rowid = NEW.rowid;
    END;
CREATE TRIGGER gate_check_added_rev_update AFTER UPDATE OF added_at ON gate_check WHEN NEW.added_at IS NOT NULL BEGIN
      UPDATE revision SET rev = rev + 1 WHERE pinned = 0;
    UPDATE gate_check SET added_rev = (SELECT rev FROM revision) WHERE rowid = NEW.rowid;
    END;
CREATE TRIGGER gate_check_added_rev_clear AFTER UPDATE OF added_at ON gate_check WHEN NEW.added_at IS NULL BEGIN
      UPDATE gate_check SET added_rev = NULL WHERE rowid = NEW.rowid;
    END;
CREATE TRIGGER txn_ended_rev_insert AFTER INSERT ON txn WHEN NEW.ended_at IS NOT NULL BEGIN
      UPDATE revision SET rev = rev + 1 WHERE pinned = 0;
    UPDATE txn SET ended_rev = (SELECT rev FROM revision) WHERE rowid = NEW.rowid;
    END;
CREATE TRIGGER txn_ended_rev_update AFTER UPDATE OF ended_at ON txn WHEN NEW.ended_at IS NOT NULL BEGIN
      UPDATE revision SET rev = rev + 1 WHERE pinned = 0;
    UPDATE txn SET ended_rev = (SELECT rev FROM revision) WHERE rowid = NEW.rowid;
    END;
CREATE TRIGGER txn_ended_rev_clear AFTER UPDATE OF ended_at ON txn WHEN NEW.ended_at IS NULL BEGIN
      UPDATE txn SET ended_rev = NULL WHERE rowid = NEW.rowid;
    END;
CREATE TRIGGER session_ended_rev_insert AFTER INSERT ON session WHEN NEW.ended_at IS NOT NULL BEGIN
      UPDATE revision SET rev = rev + 1 WHERE pinned = 0;
    UPDATE session SET ended_rev = (SELECT rev FROM revision) WHERE rowid = NEW.rowid;
    END;
CREATE TRIGGER session_ended_rev_update AFTER UPDATE OF ended_at ON session WHEN NEW.ended_at IS NOT NULL BEGIN
      UPDATE revision SET rev = rev + 1 WHERE pinned = 0;
    UPDATE session SET ended_rev = (SELECT rev FROM revision) WHERE rowid = NEW.rowid;
    END;
CREATE TRIGGER session_ended_rev_clear AFTER UPDATE OF ended_at ON session WHEN NEW.ended_at IS NULL BEGIN
      UPDATE session SET ended_rev = NULL WHERE rowid = NEW.rowid;
    END;
CREATE TRIGGER txn_lease_rev_insert AFTER INSERT ON txn WHEN NEW.lease_expires_at IS NOT NULL BEGIN
      UPDATE revision SET rev = rev + 1 WHERE pinned = 0;
    UPDATE txn SET lease_rev = (SELECT rev FROM revision) WHERE rowid = NEW.rowid;
    END;
CREATE TRIGGER txn_lease_rev_update AFTER UPDATE OF lease_expires_at ON txn WHEN NEW.lease_expires_at IS NOT NULL BEGIN
      UPDATE revision SET rev = rev + 1 WHERE pinned = 0;
    UPDATE txn SET lease_rev = (SELECT rev FROM revision) WHERE rowid = NEW.rowid;
    END;
CREATE TRIGGER txn_lease_rev_clear AFTER UPDATE OF lease_expires_at ON txn WHEN NEW.lease_expires_at IS NULL BEGIN
      UPDATE txn SET lease_rev = NULL WHERE rowid = NEW.rowid;
    END;
CREATE TRIGGER workspace_created_rev_insert AFTER INSERT ON workspace WHEN NEW.created_at IS NOT NULL BEGIN
      UPDATE revision SET rev = rev + 1 WHERE pinned = 0;
    UPDATE workspace SET created_rev = (SELECT rev FROM revision) WHERE rowid = NEW.rowid;
    END;
CREATE TRIGGER workspace_created_rev_update AFTER UPDATE OF created_at ON workspace WHEN NEW.created_at IS NOT NULL BEGIN
      UPDATE revision SET rev = rev + 1 WHERE pinned = 0;
    UPDATE workspace SET created_rev = (SELECT rev FROM revision) WHERE rowid = NEW.rowid;
    END;
CREATE TRIGGER workspace_created_rev_clear AFTER UPDATE OF created_at ON workspace WHEN NEW.created_at IS NULL BEGIN
      UPDATE workspace SET created_rev = NULL WHERE rowid = NEW.rowid;
    END;
CREATE TRIGGER workspace_removed_rev_insert AFTER INSERT ON workspace WHEN NEW.removed_at IS NOT NULL BEGIN
      UPDATE revision SET rev = rev + 1 WHERE pinned = 0;
    UPDATE workspace SET removed_rev = (SELECT rev FROM revision) WHERE rowid = NEW.rowid;
    END;
CREATE TRIGGER workspace_removed_rev_update AFTER UPDATE OF removed_at ON workspace WHEN NEW.removed_at IS NOT NULL BEGIN
      UPDATE revision SET rev = rev + 1 WHERE pinned = 0;
    UPDATE workspace SET removed_rev = (SELECT rev FROM revision) WHERE rowid = NEW.rowid;
    END;
CREATE TRIGGER workspace_removed_rev_clear AFTER UPDATE OF removed_at ON workspace WHEN NEW.removed_at IS NULL BEGIN
      UPDATE workspace SET removed_rev = NULL WHERE rowid = NEW.rowid;
    END;
CREATE TRIGGER txn_host_insert AFTER INSERT ON txn WHEN NEW.host IS NULL BEGIN
      UPDATE txn SET host = COALESCE(NEW.host, (SELECT value FROM meta WHERE key = 'host')), host_id = COALESCE(NEW.host_id, NEW.id) WHERE rowid = NEW.rowid;
    END;
CREATE TRIGGER event_log_rev_insert AFTER INSERT ON event_log WHEN NEW.ts IS NOT NULL BEGIN
      UPDATE revision SET rev = rev + 1 WHERE pinned = 0;
    UPDATE event_log SET rev = (SELECT rev FROM revision) WHERE rowid = NEW.rowid;
    END;
CREATE INDEX call_session_idx  ON call(session_id);
CREATE INDEX call_ts_idx       ON call(ts_pre);
CREATE INDEX access_call_idx   ON access(call_id);
CREATE INDEX access_res_idx    ON access(resource_id);
CREATE INDEX raw_call_idx      ON raw_payload(call_id);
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
CREATE INDEX txn_lease_idx ON txn(status, lease_expires_at);
CREATE INDEX txn_open_idx ON txn(workspace_id, branch, status);
CREATE INDEX call_workspace_idx ON call(workspace_id);
CREATE UNIQUE INDEX txn_host_idx ON txn (host, host_id);
CREATE INDEX event_log_rev_idx ON event_log (rev);
CREATE INDEX notification_delivered_rev_idx ON notification (delivered_rev);
COMMIT;
PRAGMA user_version=19;
