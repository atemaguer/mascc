    -- v16: a session's harness as its host names it (spec/hooks.md §12 `harness`: Cursor, OpenCode, …), for a session
    -- of kind `generic`; NULL for every other session and every row of an older version.
    ALTER TABLE session ADD COLUMN harness TEXT;
