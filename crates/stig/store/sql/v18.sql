    -- v18: the content policy of a work (spec/distributed.md §7): NULL or 'full' (its work-in-progress commits travel
    -- to the other hosts), 'metadata' (no file content leaves its host: other hosts see its lines, blob ids and the
    -- symbol lists its host computed). Recorded at attach (`--content`, `MASCC_SYNC_CONTENT`) or when the work begins;
    -- only ever tightened. A work of another host: as its host's log says.
    ALTER TABLE txn ADD COLUMN content TEXT;
    DROP VIEW IF EXISTS txn_workspace;
    CREATE VIEW IF NOT EXISTS txn_workspace AS
      SELECT t.*, w.repository AS repository, w.kind AS kind, w.machine AS machine, w.locator AS locator FROM txn t JOIN workspace w ON w.id = t.workspace_id;
