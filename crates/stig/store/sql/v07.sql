
    CREATE TABLE IF NOT EXISTS workspace (
      worktree_root TEXT PRIMARY KEY,
      branch        TEXT,
      base_commit   TEXT,
      target        TEXT,
      origin        TEXT NOT NULL,
      name          TEXT,
      session_id    TEXT,
      task_key      TEXT,
      created_at    INTEGER NOT NULL,
      removed_at    INTEGER
    );
  