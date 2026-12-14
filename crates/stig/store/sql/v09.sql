
    CREATE TABLE IF NOT EXISTS peek (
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
    );
    CREATE INDEX IF NOT EXISTS peek_txn_idx ON peek(txn_id);
    CREATE INDEX IF NOT EXISTS peek_call_idx ON peek(call_id);
    CREATE TABLE IF NOT EXISTS peek_dep (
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
    CREATE INDEX IF NOT EXISTS peek_dep_peer_idx ON peek_dep(peer_txn);
  