
    CREATE TABLE IF NOT EXISTS notification (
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
    );
    CREATE INDEX IF NOT EXISTS notification_pending_idx ON notification(recipient_session, delivered_at);
    CREATE INDEX IF NOT EXISTS notification_coalesce_idx ON notification(coalesce_key, delivered_at);
    CREATE INDEX IF NOT EXISTS access_mode_idx ON access(resource_id, mode);
  