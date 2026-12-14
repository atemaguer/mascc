    -- v17: distributed coordination's log (spec/distributed.md, spec/store.md §9). A store belongs to one host: its
    -- `meta.host`, $MASCC_MACHINE of the process that made or migrated it (mascc_machine(), a function the opening
    -- process defines). A work is (host, local id): the host whose log recorded it and its id there. Every row of an
    -- older version is a work of this store's host with its own id.
    INSERT OR IGNORE INTO meta (key, value) VALUES ('host', mascc_machine());
    ALTER TABLE txn ADD COLUMN host TEXT;
    ALTER TABLE txn ADD COLUMN host_id INTEGER;
    UPDATE txn SET host = (SELECT value FROM meta WHERE key = 'host'), host_id = id;
    CREATE UNIQUE INDEX IF NOT EXISTS txn_host_idx ON txn (host, host_id);
    -- A work made here (by mascc, or a row a test seeds) without a host is this store's host's, with its own id. A
    -- work made for another host's entry has that host, and its id there once its work entry names it.
    CREATE TRIGGER IF NOT EXISTS txn_host_insert AFTER INSERT ON txn WHEN NEW.host IS NULL BEGIN
      UPDATE txn SET host = COALESCE(NEW.host, (SELECT value FROM meta WHERE key = 'host')), host_id = COALESCE(NEW.host_id, NEW.id) WHERE rowid = NEW.rowid;
    END;
    DROP VIEW IF EXISTS txn_workspace;
    CREATE VIEW IF NOT EXISTS txn_workspace AS
      SELECT t.*, w.repository AS repository, w.kind AS kind, w.machine AS machine, w.locator AS locator FROM txn t JOIN workspace w ON w.id = t.workspace_id;
    -- The store's hybrid logical clock: (wall ms << 16) + a counter, never less than any event recorded or applied.
    ALTER TABLE revision ADD COLUMN hlc INTEGER NOT NULL DEFAULT 0;
    -- The log: this host's events (seq 1, 2, 3, … in the order recorded) and the events applied from other hosts'
    -- logs, each with its host's sequence number and hybrid logical clock.
    CREATE TABLE IF NOT EXISTS event_log (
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
    CREATE INDEX IF NOT EXISTS event_log_rev_idx ON event_log (rev);
    CREATE TRIGGER IF NOT EXISTS event_log_rev_insert AFTER INSERT ON event_log WHEN NEW.ts IS NOT NULL BEGIN
      UPDATE revision SET rev = rev + 1 WHERE pinned = 0;
    UPDATE event_log SET rev = (SELECT rev FROM revision) WHERE rowid = NEW.rowid;
    END;
    -- The warnings one store transaction delivered (a hook event's `shown`, logged with it).
    CREATE INDEX IF NOT EXISTS notification_delivered_rev_idx ON notification (delivered_rev);
