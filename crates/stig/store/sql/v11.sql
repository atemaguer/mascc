
    UPDATE notification SET detail_json = CASE WHEN json_valid(detail_json) THEN
      CASE WHEN json_extract(detail_json, '$.kind') IS NOT NULL THEN json_set(detail_json, '$.direction', 'incoming', '$.kind', 'write_skew')
      ELSE json_set(detail_json, '$.direction', 'incoming') END
    ELSE detail_json END WHERE kind = 'write_skew';
    UPDATE notification SET detail_json = CASE WHEN json_valid(detail_json) THEN
      CASE WHEN json_extract(detail_json, '$.kind') IS NOT NULL THEN json_set(detail_json, '$.direction', 'outgoing', '$.kind', 'write_skew')
      ELSE json_set(detail_json, '$.direction', 'outgoing') END
    ELSE detail_json END, kind = 'write_skew' WHERE kind = 'breaks_callers';
    UPDATE notification SET
      coalesce_key = replace(coalesce_key, 'live:breaks_callers:', 'live:write_skew_outgoing:'),
      dedupe_key = replace(dedupe_key, 'check:breaks_callers:', 'check:write_skew_outgoing:')
      WHERE coalesce_key LIKE 'live:breaks_callers:%' OR dedupe_key LIKE 'check:breaks_callers:%';
    UPDATE notification SET detail_json = CASE WHEN json_valid(detail_json) AND json_extract(detail_json, '$.kind') IS NOT NULL
      THEN json_set(detail_json, '$.kind', 'read_version_mismatch') ELSE detail_json END, kind = 'read_version_mismatch' WHERE kind = 'resting';
    UPDATE notification SET detail_json = CASE WHEN json_valid(detail_json) THEN
      CASE WHEN json_extract(detail_json, '$.kind') IS NOT NULL THEN json_set(detail_json, '$.violation', CASE kind WHEN 'breach_cross_worktree' THEN 'cross_worktree' ELSE 'shared_worktree' END, '$.kind', 'isolation_violation')
      ELSE json_set(detail_json, '$.violation', CASE kind WHEN 'breach_cross_worktree' THEN 'cross_worktree' ELSE 'shared_worktree' END) END
    ELSE detail_json END,
      kind = 'isolation_violation' WHERE kind IN ('breach_cross_worktree', 'breach_shared_worktree');
  
    UPDATE conflict SET detail_json = CASE WHEN json_valid(detail_json) THEN
      CASE WHEN json_extract(detail_json, '$.kind') IS NOT NULL THEN json_set(detail_json, '$.direction', 'incoming', '$.kind', 'write_skew')
      ELSE json_set(detail_json, '$.direction', 'incoming') END
    ELSE detail_json END WHERE kind = 'write_skew';
    UPDATE conflict SET detail_json = CASE WHEN json_valid(detail_json) THEN
      CASE WHEN json_extract(detail_json, '$.kind') IS NOT NULL THEN json_set(detail_json, '$.direction', 'outgoing', '$.kind', 'write_skew')
      ELSE json_set(detail_json, '$.direction', 'outgoing') END
    ELSE detail_json END, kind = 'write_skew' WHERE kind = 'breaks_callers';
    
    UPDATE conflict SET detail_json = CASE WHEN json_valid(detail_json) AND json_extract(detail_json, '$.kind') IS NOT NULL
      THEN json_set(detail_json, '$.kind', 'read_version_mismatch') ELSE detail_json END, kind = 'read_version_mismatch' WHERE kind = 'resting';
    UPDATE conflict SET detail_json = CASE WHEN json_valid(detail_json) THEN
      CASE WHEN json_extract(detail_json, '$.kind') IS NOT NULL THEN json_set(detail_json, '$.violation', CASE kind WHEN 'breach_cross_worktree' THEN 'cross_worktree' ELSE 'shared_worktree' END, '$.kind', 'isolation_violation')
      ELSE json_set(detail_json, '$.violation', CASE kind WHEN 'breach_cross_worktree' THEN 'cross_worktree' ELSE 'shared_worktree' END) END
    ELSE detail_json END,
      kind = 'isolation_violation' WHERE kind IN ('breach_cross_worktree', 'breach_shared_worktree');
  