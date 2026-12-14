
    ALTER TABLE txn ADD COLUMN task_key TEXT;
    ALTER TABLE commit_rec ADD COLUMN cause TEXT;
    ALTER TABLE commit_rec ADD COLUMN waits_for_json TEXT;
    CREATE INDEX IF NOT EXISTS txn_task_idx ON txn(task_key);
    CREATE TABLE IF NOT EXISTS reservation (
      id          INTEGER PRIMARY KEY,
      task_key    TEXT NOT NULL,
      txn_id      INTEGER REFERENCES txn(id),
      paths_json  TEXT NOT NULL,
      rejections  INTEGER NOT NULL,
      created_at  INTEGER NOT NULL,
      released_at INTEGER,
      release_reason TEXT
    );
    CREATE INDEX IF NOT EXISTS reservation_active_idx ON reservation(released_at);
  