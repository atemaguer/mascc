    -- v19: one task key is one work across hosts (spec/distributed.md §2 "A work's current host"). A work keeps its
    -- global id (host, host_id) wherever it goes on; `current_host` is the host that continues it now (NULL: its host;
    -- '': none, released by its host for the next to continue), and `current_hlc` the clock of the entry that made it so
    -- (NULL: 0), which orders two hosts' takeovers the same on every host.
    ALTER TABLE txn ADD COLUMN current_host TEXT;
    ALTER TABLE txn ADD COLUMN current_hlc INTEGER;
    DROP VIEW IF EXISTS txn_workspace;
    CREATE VIEW IF NOT EXISTS txn_workspace AS
      SELECT t.*, w.repository AS repository, w.kind AS kind, w.machine AS machine, w.locator AS locator FROM txn t JOIN workspace w ON w.id = t.workspace_id;
