    -- v13: a workspace is named by (machine, worktree_root), not by its path alone (spec/store.md "Workspace identity").
    -- On one machine every row is 'local' (MASCC_MACHINE unset): rows of older versions are 'local' too.
    ALTER TABLE txn ADD COLUMN machine TEXT NOT NULL DEFAULT 'local';
    ALTER TABLE session ADD COLUMN machine TEXT NOT NULL DEFAULT 'local';
    DROP INDEX IF EXISTS txn_open_idx;
    CREATE INDEX IF NOT EXISTS txn_open_idx ON txn(machine, worktree_root, branch, status);
    -- workspace's primary key was worktree_root: rebuilt with (machine, worktree_root), its triggers re-created.
    CREATE TABLE IF NOT EXISTS workspace_v13 (
      worktree_root TEXT NOT NULL,
      branch        TEXT,
      base_commit   TEXT,
      target        TEXT,
      origin        TEXT NOT NULL,
      name          TEXT,
      session_id    TEXT,
      task_key      TEXT,
      created_at    INTEGER NOT NULL,
      removed_at    INTEGER,
      created_rev   INTEGER,
      removed_rev   INTEGER,
      machine       TEXT NOT NULL DEFAULT 'local',
      PRIMARY KEY (machine, worktree_root)
    );
    INSERT INTO workspace_v13 (worktree_root, branch, base_commit, target, origin, name, session_id, task_key, created_at, removed_at, created_rev, removed_rev)
      SELECT worktree_root, branch, base_commit, target, origin, name, session_id, task_key, created_at, removed_at, created_rev, removed_rev FROM workspace;
    DROP TABLE workspace;
    ALTER TABLE workspace_v13 RENAME TO workspace;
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
