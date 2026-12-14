    -- v14: the workspace model (spec/store.md §7). A workspace is a row of `workspace` with an id, its repository, its
    -- kind, its machine and its locator; transactions, sessions, calls and accesses name it by id. Every row of an
    -- older version is a workspace of kind 'git-worktree' whose locator is its worktree root. The id is computed by
    -- mascc_workspace_id(kind, machine, locator) and the repository by mascc_repository(), functions the opening
    -- process defines (spec/store.md §7).
    CREATE TABLE IF NOT EXISTS workspace_v14 (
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
    );
    INSERT OR IGNORE INTO workspace_v14 (id, repository, kind, machine, locator, owner, branch, base_commit, target, origin, name, task_key,
                                         created_at, removed_at, created_rev, removed_rev)
      SELECT mascc_workspace_id('git-worktree', machine, worktree_root), mascc_repository(), 'git-worktree', machine, worktree_root, session_id,
             branch, base_commit, target, origin, name, task_key, created_at, removed_at, created_rev, removed_rev FROM workspace;
    DROP TABLE workspace;
    ALTER TABLE workspace_v14 RENAME TO workspace;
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

    -- Transactions and sessions: their workspace by id; the workspaces only they name are added as 'seen'.
    ALTER TABLE txn ADD COLUMN workspace_id TEXT;
    UPDATE txn SET workspace_id = mascc_workspace_id('git-worktree', machine, worktree_root);
    INSERT OR IGNORE INTO workspace (id, repository, kind, machine, locator, origin)
      SELECT workspace_id, mascc_repository(), 'git-worktree', machine, worktree_root, 'seen' FROM txn;
    ALTER TABLE session ADD COLUMN workspace_id TEXT;
    UPDATE session SET workspace_id = mascc_workspace_id('git-worktree', machine, worktree_root) WHERE worktree_root IS NOT NULL;
    INSERT OR IGNORE INTO workspace (id, repository, kind, machine, locator, origin)
      SELECT workspace_id, mascc_repository(), 'git-worktree', machine, worktree_root, 'seen' FROM session WHERE worktree_root IS NOT NULL;
    -- A call (and its accesses) is on its session's machine; without a session row, 'local'.
    ALTER TABLE call ADD COLUMN workspace_id TEXT;
    UPDATE call SET workspace_id = mascc_workspace_id('git-worktree', COALESCE((SELECT s.machine FROM session s WHERE s.id = call.session_id), 'local'), worktree_root)
      WHERE worktree_root IS NOT NULL;
    INSERT OR IGNORE INTO workspace (id, repository, kind, machine, locator, origin)
      SELECT c.workspace_id, mascc_repository(), 'git-worktree', COALESCE((SELECT s.machine FROM session s WHERE s.id = c.session_id), 'local'), c.worktree_root, 'seen'
        FROM call c WHERE c.worktree_root IS NOT NULL;
    ALTER TABLE access ADD COLUMN workspace_id TEXT;
    UPDATE access SET workspace_id = mascc_workspace_id('git-worktree',
        COALESCE((SELECT s.machine FROM call c JOIN session s ON s.id = c.session_id WHERE c.id = access.call_id), 'local'), worktree_root)
      WHERE worktree_root IS NOT NULL;
    INSERT OR IGNORE INTO workspace (id, repository, kind, machine, locator, origin)
      SELECT a.workspace_id, mascc_repository(), 'git-worktree',
             COALESCE((SELECT s.machine FROM call c JOIN session s ON s.id = c.session_id WHERE c.id = a.call_id), 'local'), a.worktree_root, 'seen'
        FROM access a WHERE a.worktree_root IS NOT NULL;
    -- The columns the workspace replaces.
    DROP INDEX IF EXISTS txn_open_idx;
    ALTER TABLE txn DROP COLUMN worktree_root;
    ALTER TABLE txn DROP COLUMN machine;
    ALTER TABLE session DROP COLUMN worktree_root;
    ALTER TABLE session DROP COLUMN machine;
    ALTER TABLE call DROP COLUMN worktree_root;
    ALTER TABLE access DROP COLUMN worktree_root;
    CREATE INDEX IF NOT EXISTS txn_open_idx ON txn(workspace_id, branch, status);
    CREATE INDEX IF NOT EXISTS call_workspace_idx ON call(workspace_id);
    -- A transaction with its workspace's repository, kind, machine and locator (for readers).
    CREATE VIEW IF NOT EXISTS txn_workspace AS
      SELECT t.*, w.repository AS repository, w.kind AS kind, w.machine AS machine, w.locator AS locator FROM txn t JOIN workspace w ON w.id = t.workspace_id;
    -- Finding ids: the isolation violations name workspaces.
    UPDATE notification SET detail_json = json_set(detail_json, '$.violation', CASE json_extract(detail_json, '$.violation') WHEN 'cross_worktree' THEN 'cross_workspace' ELSE 'shared_workspace' END)
      WHERE detail_json IS NOT NULL AND json_valid(detail_json) AND json_extract(detail_json, '$.violation') IN ('cross_worktree', 'shared_worktree');
    UPDATE conflict SET detail_json = json_set(detail_json, '$.violation', CASE json_extract(detail_json, '$.violation') WHEN 'cross_worktree' THEN 'cross_workspace' ELSE 'shared_workspace' END)
      WHERE detail_json IS NOT NULL AND json_valid(detail_json) AND json_extract(detail_json, '$.violation') IN ('cross_worktree', 'shared_worktree');
