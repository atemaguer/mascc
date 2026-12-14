
    ALTER TABLE call ADD COLUMN prompt_id TEXT;
    ALTER TABLE txn ADD COLUMN policy TEXT NOT NULL DEFAULT 'branch';
    CREATE TABLE IF NOT EXISTS txn_event (
      id          INTEGER PRIMARY KEY,
      txn_id      INTEGER NOT NULL REFERENCES txn(id),
      kind        TEXT NOT NULL,
      ts          INTEGER NOT NULL,
      detail_json TEXT
    );
    CREATE INDEX IF NOT EXISTS txn_event_txn_idx ON txn_event(txn_id);
    CREATE INDEX IF NOT EXISTS call_prompt_idx ON call(prompt_id);
    CREATE INDEX IF NOT EXISTS call_txn_idx ON call(txn_id);
  