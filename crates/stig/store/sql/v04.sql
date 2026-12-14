
    CREATE TABLE IF NOT EXISTS commit_rec (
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
    );
    CREATE INDEX IF NOT EXISTS commit_rec_txn_idx ON commit_rec(txn_id);
    CREATE TABLE IF NOT EXISTS gate_check (
      id           INTEGER PRIMARY KEY,
      command      TEXT NOT NULL,
      added_by_txn INTEGER REFERENCES txn(id),
      added_at     INTEGER NOT NULL,
      active       INTEGER NOT NULL DEFAULT 1
    );
  