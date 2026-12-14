
    CREATE TABLE revision (
      id     INTEGER PRIMARY KEY CHECK (id = 1),
      rev    INTEGER NOT NULL,
      pinned INTEGER NOT NULL DEFAULT 0  -- 1 inside withTx: its events share the revision it took
    );
    ALTER TABLE workspace ADD COLUMN created_rev INTEGER;
    ALTER TABLE session ADD COLUMN started_rev INTEGER;
    ALTER TABLE txn ADD COLUMN began_rev INTEGER;
    ALTER TABLE txn_event ADD COLUMN rev INTEGER;
    ALTER TABLE call ADD COLUMN rev_pre INTEGER;
    ALTER TABLE notification ADD COLUMN delivered_rev INTEGER;
    ALTER TABLE peek ADD COLUMN rev INTEGER;
    ALTER TABLE access ADD COLUMN rev INTEGER;
    ALTER TABLE peek_dep ADD COLUMN created_rev INTEGER;
    ALTER TABLE notification ADD COLUMN created_rev INTEGER;
    ALTER TABLE call ADD COLUMN rev_post INTEGER;
    ALTER TABLE conflict ADD COLUMN detected_rev INTEGER;
    ALTER TABLE lifecycle ADD COLUMN rev INTEGER;
    ALTER TABLE raw_payload ADD COLUMN rev INTEGER;
    ALTER TABLE session ADD COLUMN last_seen_rev INTEGER;
    ALTER TABLE commit_rec ADD COLUMN started_rev INTEGER;
    ALTER TABLE commit_rec ADD COLUMN finished_rev INTEGER;
    ALTER TABLE reservation ADD COLUMN created_rev INTEGER;
    ALTER TABLE reservation ADD COLUMN released_rev INTEGER;
    ALTER TABLE gate_check ADD COLUMN added_rev INTEGER;
    ALTER TABLE txn ADD COLUMN ended_rev INTEGER;
    ALTER TABLE session ADD COLUMN ended_rev INTEGER;
    ALTER TABLE workspace ADD COLUMN removed_rev INTEGER;
    ALTER TABLE txn ADD COLUMN lease_rev INTEGER;
    ALTER TABLE txn ADD COLUMN lease_expires_at INTEGER;
    CREATE TEMP TABLE revision_backfill (tbl TEXT NOT NULL, col TEXT NOT NULL, rid INTEGER NOT NULL, ts INTEGER NOT NULL);
    INSERT INTO revision_backfill SELECT 'workspace', 'created_rev', rowid, created_at FROM workspace WHERE created_at IS NOT NULL;
    INSERT INTO revision_backfill SELECT 'session', 'started_rev', rowid, started_at FROM session WHERE started_at IS NOT NULL;
    INSERT INTO revision_backfill SELECT 'txn', 'began_rev', rowid, began_at FROM txn WHERE began_at IS NOT NULL;
    INSERT INTO revision_backfill SELECT 'txn_event', 'rev', rowid, ts FROM txn_event WHERE ts IS NOT NULL;
    INSERT INTO revision_backfill SELECT 'call', 'rev_pre', rowid, ts_pre FROM call WHERE ts_pre IS NOT NULL;
    INSERT INTO revision_backfill SELECT 'notification', 'delivered_rev', rowid, delivered_at FROM notification WHERE delivered_at IS NOT NULL;
    INSERT INTO revision_backfill SELECT 'peek', 'rev', rowid, ts FROM peek WHERE ts IS NOT NULL;
    INSERT INTO revision_backfill SELECT 'access', 'rev', a.rowid, COALESCE(c.ts_post, c.ts_pre, 0) FROM access a LEFT JOIN call c ON c.id = a.call_id;
    INSERT INTO revision_backfill SELECT 'peek_dep', 'created_rev', rowid, created_at FROM peek_dep WHERE created_at IS NOT NULL;
    INSERT INTO revision_backfill SELECT 'notification', 'created_rev', rowid, created_at FROM notification WHERE created_at IS NOT NULL;
    INSERT INTO revision_backfill SELECT 'call', 'rev_post', rowid, ts_post FROM call WHERE ts_post IS NOT NULL;
    INSERT INTO revision_backfill SELECT 'conflict', 'detected_rev', rowid, detected_at FROM conflict WHERE detected_at IS NOT NULL;
    INSERT INTO revision_backfill SELECT 'lifecycle', 'rev', rowid, ts FROM lifecycle WHERE ts IS NOT NULL;
    INSERT INTO revision_backfill SELECT 'raw_payload', 'rev', rowid, ts FROM raw_payload WHERE ts IS NOT NULL;
    INSERT INTO revision_backfill SELECT 'session', 'last_seen_rev', rowid, last_seen_at FROM session WHERE last_seen_at IS NOT NULL;
    INSERT INTO revision_backfill SELECT 'commit_rec', 'started_rev', rowid, started_at FROM commit_rec WHERE started_at IS NOT NULL;
    INSERT INTO revision_backfill SELECT 'commit_rec', 'finished_rev', rowid, finished_at FROM commit_rec WHERE finished_at IS NOT NULL;
    INSERT INTO revision_backfill SELECT 'reservation', 'created_rev', rowid, created_at FROM reservation WHERE created_at IS NOT NULL;
    INSERT INTO revision_backfill SELECT 'reservation', 'released_rev', rowid, released_at FROM reservation WHERE released_at IS NOT NULL;
    INSERT INTO revision_backfill SELECT 'gate_check', 'added_rev', rowid, added_at FROM gate_check WHERE added_at IS NOT NULL;
    INSERT INTO revision_backfill SELECT 'txn', 'ended_rev', rowid, ended_at FROM txn WHERE ended_at IS NOT NULL;
    INSERT INTO revision_backfill SELECT 'session', 'ended_rev', rowid, ended_at FROM session WHERE ended_at IS NOT NULL;
    INSERT INTO revision_backfill SELECT 'workspace', 'removed_rev', rowid, removed_at FROM workspace WHERE removed_at IS NOT NULL;
    INSERT INTO revision_backfill SELECT 'txn', 'lease_rev', rowid, lease_expires_at FROM txn WHERE lease_expires_at IS NOT NULL;
    CREATE TEMP TABLE revision_numbered (tbl TEXT NOT NULL, col TEXT NOT NULL, rid INTEGER NOT NULL, rev INTEGER NOT NULL, PRIMARY KEY (tbl, col, rid)) WITHOUT ROWID;
    INSERT INTO revision_numbered SELECT tbl, col, rid, DENSE_RANK() OVER (ORDER BY ts) FROM revision_backfill;
    UPDATE workspace SET created_rev = (SELECT n.rev FROM revision_numbered n WHERE n.tbl = 'workspace' AND n.col = 'created_rev' AND n.rid = workspace.rowid);
    UPDATE session SET started_rev = (SELECT n.rev FROM revision_numbered n WHERE n.tbl = 'session' AND n.col = 'started_rev' AND n.rid = session.rowid);
    UPDATE txn SET began_rev = (SELECT n.rev FROM revision_numbered n WHERE n.tbl = 'txn' AND n.col = 'began_rev' AND n.rid = txn.rowid);
    UPDATE txn_event SET rev = (SELECT n.rev FROM revision_numbered n WHERE n.tbl = 'txn_event' AND n.col = 'rev' AND n.rid = txn_event.rowid);
    UPDATE call SET rev_pre = (SELECT n.rev FROM revision_numbered n WHERE n.tbl = 'call' AND n.col = 'rev_pre' AND n.rid = call.rowid);
    UPDATE notification SET delivered_rev = (SELECT n.rev FROM revision_numbered n WHERE n.tbl = 'notification' AND n.col = 'delivered_rev' AND n.rid = notification.rowid);
    UPDATE peek SET rev = (SELECT n.rev FROM revision_numbered n WHERE n.tbl = 'peek' AND n.col = 'rev' AND n.rid = peek.rowid);
    UPDATE access SET rev = (SELECT n.rev FROM revision_numbered n WHERE n.tbl = 'access' AND n.col = 'rev' AND n.rid = access.rowid);
    UPDATE peek_dep SET created_rev = (SELECT n.rev FROM revision_numbered n WHERE n.tbl = 'peek_dep' AND n.col = 'created_rev' AND n.rid = peek_dep.rowid);
    UPDATE notification SET created_rev = (SELECT n.rev FROM revision_numbered n WHERE n.tbl = 'notification' AND n.col = 'created_rev' AND n.rid = notification.rowid);
    UPDATE call SET rev_post = (SELECT n.rev FROM revision_numbered n WHERE n.tbl = 'call' AND n.col = 'rev_post' AND n.rid = call.rowid);
    UPDATE conflict SET detected_rev = (SELECT n.rev FROM revision_numbered n WHERE n.tbl = 'conflict' AND n.col = 'detected_rev' AND n.rid = conflict.rowid);
    UPDATE lifecycle SET rev = (SELECT n.rev FROM revision_numbered n WHERE n.tbl = 'lifecycle' AND n.col = 'rev' AND n.rid = lifecycle.rowid);
    UPDATE raw_payload SET rev = (SELECT n.rev FROM revision_numbered n WHERE n.tbl = 'raw_payload' AND n.col = 'rev' AND n.rid = raw_payload.rowid);
    UPDATE session SET last_seen_rev = (SELECT n.rev FROM revision_numbered n WHERE n.tbl = 'session' AND n.col = 'last_seen_rev' AND n.rid = session.rowid);
    UPDATE commit_rec SET started_rev = (SELECT n.rev FROM revision_numbered n WHERE n.tbl = 'commit_rec' AND n.col = 'started_rev' AND n.rid = commit_rec.rowid);
    UPDATE commit_rec SET finished_rev = (SELECT n.rev FROM revision_numbered n WHERE n.tbl = 'commit_rec' AND n.col = 'finished_rev' AND n.rid = commit_rec.rowid);
    UPDATE reservation SET created_rev = (SELECT n.rev FROM revision_numbered n WHERE n.tbl = 'reservation' AND n.col = 'created_rev' AND n.rid = reservation.rowid);
    UPDATE reservation SET released_rev = (SELECT n.rev FROM revision_numbered n WHERE n.tbl = 'reservation' AND n.col = 'released_rev' AND n.rid = reservation.rowid);
    UPDATE gate_check SET added_rev = (SELECT n.rev FROM revision_numbered n WHERE n.tbl = 'gate_check' AND n.col = 'added_rev' AND n.rid = gate_check.rowid);
    UPDATE txn SET ended_rev = (SELECT n.rev FROM revision_numbered n WHERE n.tbl = 'txn' AND n.col = 'ended_rev' AND n.rid = txn.rowid);
    UPDATE session SET ended_rev = (SELECT n.rev FROM revision_numbered n WHERE n.tbl = 'session' AND n.col = 'ended_rev' AND n.rid = session.rowid);
    UPDATE workspace SET removed_rev = (SELECT n.rev FROM revision_numbered n WHERE n.tbl = 'workspace' AND n.col = 'removed_rev' AND n.rid = workspace.rowid);
    UPDATE txn SET lease_rev = (SELECT n.rev FROM revision_numbered n WHERE n.tbl = 'txn' AND n.col = 'lease_rev' AND n.rid = txn.rowid);
    INSERT INTO revision (id, rev) VALUES (1, COALESCE((SELECT MAX(rev) FROM revision_numbered), 0));
    DROP TABLE revision_backfill;
    DROP TABLE revision_numbered;
    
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
    CREATE TRIGGER session_started_rev_insert AFTER INSERT ON session WHEN NEW.started_at IS NOT NULL BEGIN
      UPDATE revision SET rev = rev + 1 WHERE pinned = 0;
    UPDATE session SET started_rev = (SELECT rev FROM revision) WHERE rowid = NEW.rowid;
    END;
    CREATE TRIGGER session_started_rev_update AFTER UPDATE OF started_at ON session WHEN NEW.started_at IS NOT NULL BEGIN
      UPDATE revision SET rev = rev + 1 WHERE pinned = 0;
    UPDATE session SET started_rev = (SELECT rev FROM revision) WHERE rowid = NEW.rowid;
    END;
    CREATE TRIGGER session_started_rev_clear AFTER UPDATE OF started_at ON session WHEN NEW.started_at IS NULL BEGIN
      UPDATE session SET started_rev = NULL WHERE rowid = NEW.rowid;
    END;
    CREATE TRIGGER txn_began_rev_insert AFTER INSERT ON txn WHEN NEW.began_at IS NOT NULL BEGIN
      UPDATE revision SET rev = rev + 1 WHERE pinned = 0;
    UPDATE txn SET began_rev = (SELECT rev FROM revision) WHERE rowid = NEW.rowid;
    END;
    CREATE TRIGGER txn_began_rev_update AFTER UPDATE OF began_at ON txn WHEN NEW.began_at IS NOT NULL BEGIN
      UPDATE revision SET rev = rev + 1 WHERE pinned = 0;
    UPDATE txn SET began_rev = (SELECT rev FROM revision) WHERE rowid = NEW.rowid;
    END;
    CREATE TRIGGER txn_began_rev_clear AFTER UPDATE OF began_at ON txn WHEN NEW.began_at IS NULL BEGIN
      UPDATE txn SET began_rev = NULL WHERE rowid = NEW.rowid;
    END;
    CREATE TRIGGER txn_event_rev_insert AFTER INSERT ON txn_event WHEN NEW.ts IS NOT NULL BEGIN
      UPDATE revision SET rev = rev + 1 WHERE pinned = 0;
    UPDATE txn_event SET rev = (SELECT rev FROM revision) WHERE rowid = NEW.rowid;
    END;
    CREATE TRIGGER txn_event_rev_update AFTER UPDATE OF ts ON txn_event WHEN NEW.ts IS NOT NULL BEGIN
      UPDATE revision SET rev = rev + 1 WHERE pinned = 0;
    UPDATE txn_event SET rev = (SELECT rev FROM revision) WHERE rowid = NEW.rowid;
    END;
    CREATE TRIGGER txn_event_rev_clear AFTER UPDATE OF ts ON txn_event WHEN NEW.ts IS NULL BEGIN
      UPDATE txn_event SET rev = NULL WHERE rowid = NEW.rowid;
    END;
    CREATE TRIGGER call_rev_pre_insert AFTER INSERT ON call WHEN NEW.ts_pre IS NOT NULL BEGIN
      UPDATE revision SET rev = rev + 1 WHERE pinned = 0;
    UPDATE call SET rev_pre = (SELECT rev FROM revision) WHERE rowid = NEW.rowid;
    END;
    CREATE TRIGGER call_rev_pre_update AFTER UPDATE OF ts_pre ON call WHEN NEW.ts_pre IS NOT NULL BEGIN
      UPDATE revision SET rev = rev + 1 WHERE pinned = 0;
    UPDATE call SET rev_pre = (SELECT rev FROM revision) WHERE rowid = NEW.rowid;
    END;
    CREATE TRIGGER call_rev_pre_clear AFTER UPDATE OF ts_pre ON call WHEN NEW.ts_pre IS NULL BEGIN
      UPDATE call SET rev_pre = NULL WHERE rowid = NEW.rowid;
    END;
    CREATE TRIGGER notification_delivered_rev_insert AFTER INSERT ON notification WHEN NEW.delivered_at IS NOT NULL BEGIN
      UPDATE revision SET rev = rev + 1 WHERE pinned = 0;
    UPDATE notification SET delivered_rev = (SELECT rev FROM revision) WHERE rowid = NEW.rowid;
    END;
    CREATE TRIGGER notification_delivered_rev_update AFTER UPDATE OF delivered_at ON notification WHEN NEW.delivered_at IS NOT NULL BEGIN
      UPDATE revision SET rev = rev + 1 WHERE pinned = 0;
    UPDATE notification SET delivered_rev = (SELECT rev FROM revision) WHERE rowid = NEW.rowid;
    END;
    CREATE TRIGGER notification_delivered_rev_clear AFTER UPDATE OF delivered_at ON notification WHEN NEW.delivered_at IS NULL BEGIN
      UPDATE notification SET delivered_rev = NULL WHERE rowid = NEW.rowid;
    END;
    CREATE TRIGGER peek_rev_insert AFTER INSERT ON peek WHEN NEW.ts IS NOT NULL BEGIN
      UPDATE revision SET rev = rev + 1 WHERE pinned = 0;
    UPDATE peek SET rev = (SELECT rev FROM revision) WHERE rowid = NEW.rowid;
    END;
    CREATE TRIGGER peek_rev_update AFTER UPDATE OF ts ON peek WHEN NEW.ts IS NOT NULL BEGIN
      UPDATE revision SET rev = rev + 1 WHERE pinned = 0;
    UPDATE peek SET rev = (SELECT rev FROM revision) WHERE rowid = NEW.rowid;
    END;
    CREATE TRIGGER peek_rev_clear AFTER UPDATE OF ts ON peek WHEN NEW.ts IS NULL BEGIN
      UPDATE peek SET rev = NULL WHERE rowid = NEW.rowid;
    END;
    CREATE TRIGGER access_rev_insert AFTER INSERT ON access BEGIN
      UPDATE revision SET rev = rev + 1 WHERE pinned = 0;
    UPDATE access SET rev = (SELECT rev FROM revision) WHERE rowid = NEW.rowid;
    END;
    CREATE TRIGGER peek_dep_created_rev_insert AFTER INSERT ON peek_dep WHEN NEW.created_at IS NOT NULL BEGIN
      UPDATE revision SET rev = rev + 1 WHERE pinned = 0;
    UPDATE peek_dep SET created_rev = (SELECT rev FROM revision) WHERE rowid = NEW.rowid;
    END;
    CREATE TRIGGER peek_dep_created_rev_update AFTER UPDATE OF created_at ON peek_dep WHEN NEW.created_at IS NOT NULL BEGIN
      UPDATE revision SET rev = rev + 1 WHERE pinned = 0;
    UPDATE peek_dep SET created_rev = (SELECT rev FROM revision) WHERE rowid = NEW.rowid;
    END;
    CREATE TRIGGER peek_dep_created_rev_clear AFTER UPDATE OF created_at ON peek_dep WHEN NEW.created_at IS NULL BEGIN
      UPDATE peek_dep SET created_rev = NULL WHERE rowid = NEW.rowid;
    END;
    CREATE TRIGGER notification_created_rev_insert AFTER INSERT ON notification WHEN NEW.created_at IS NOT NULL BEGIN
      UPDATE revision SET rev = rev + 1 WHERE pinned = 0;
    UPDATE notification SET created_rev = (SELECT rev FROM revision) WHERE rowid = NEW.rowid;
    END;
    CREATE TRIGGER notification_created_rev_update AFTER UPDATE OF created_at ON notification WHEN NEW.created_at IS NOT NULL BEGIN
      UPDATE revision SET rev = rev + 1 WHERE pinned = 0;
    UPDATE notification SET created_rev = (SELECT rev FROM revision) WHERE rowid = NEW.rowid;
    END;
    CREATE TRIGGER notification_created_rev_clear AFTER UPDATE OF created_at ON notification WHEN NEW.created_at IS NULL BEGIN
      UPDATE notification SET created_rev = NULL WHERE rowid = NEW.rowid;
    END;
    CREATE TRIGGER call_rev_post_insert AFTER INSERT ON call WHEN NEW.ts_post IS NOT NULL BEGIN
      UPDATE revision SET rev = rev + 1 WHERE pinned = 0;
    UPDATE call SET rev_post = (SELECT rev FROM revision) WHERE rowid = NEW.rowid;
    END;
    CREATE TRIGGER call_rev_post_update AFTER UPDATE OF ts_post ON call WHEN NEW.ts_post IS NOT NULL BEGIN
      UPDATE revision SET rev = rev + 1 WHERE pinned = 0;
    UPDATE call SET rev_post = (SELECT rev FROM revision) WHERE rowid = NEW.rowid;
    END;
    CREATE TRIGGER call_rev_post_clear AFTER UPDATE OF ts_post ON call WHEN NEW.ts_post IS NULL BEGIN
      UPDATE call SET rev_post = NULL WHERE rowid = NEW.rowid;
    END;
    CREATE TRIGGER conflict_detected_rev_insert AFTER INSERT ON conflict WHEN NEW.detected_at IS NOT NULL BEGIN
      UPDATE revision SET rev = rev + 1 WHERE pinned = 0;
    UPDATE conflict SET detected_rev = (SELECT rev FROM revision) WHERE rowid = NEW.rowid;
    END;
    CREATE TRIGGER conflict_detected_rev_update AFTER UPDATE OF detected_at ON conflict WHEN NEW.detected_at IS NOT NULL BEGIN
      UPDATE revision SET rev = rev + 1 WHERE pinned = 0;
    UPDATE conflict SET detected_rev = (SELECT rev FROM revision) WHERE rowid = NEW.rowid;
    END;
    CREATE TRIGGER conflict_detected_rev_clear AFTER UPDATE OF detected_at ON conflict WHEN NEW.detected_at IS NULL BEGIN
      UPDATE conflict SET detected_rev = NULL WHERE rowid = NEW.rowid;
    END;
    CREATE TRIGGER lifecycle_rev_insert AFTER INSERT ON lifecycle WHEN NEW.ts IS NOT NULL BEGIN
      UPDATE revision SET rev = rev + 1 WHERE pinned = 0;
    UPDATE lifecycle SET rev = (SELECT rev FROM revision) WHERE rowid = NEW.rowid;
    END;
    CREATE TRIGGER lifecycle_rev_update AFTER UPDATE OF ts ON lifecycle WHEN NEW.ts IS NOT NULL BEGIN
      UPDATE revision SET rev = rev + 1 WHERE pinned = 0;
    UPDATE lifecycle SET rev = (SELECT rev FROM revision) WHERE rowid = NEW.rowid;
    END;
    CREATE TRIGGER lifecycle_rev_clear AFTER UPDATE OF ts ON lifecycle WHEN NEW.ts IS NULL BEGIN
      UPDATE lifecycle SET rev = NULL WHERE rowid = NEW.rowid;
    END;
    CREATE TRIGGER raw_payload_rev_insert AFTER INSERT ON raw_payload WHEN NEW.ts IS NOT NULL BEGIN
      UPDATE revision SET rev = rev + 1 WHERE pinned = 0;
    UPDATE raw_payload SET rev = (SELECT rev FROM revision) WHERE rowid = NEW.rowid;
    END;
    CREATE TRIGGER raw_payload_rev_update AFTER UPDATE OF ts ON raw_payload WHEN NEW.ts IS NOT NULL BEGIN
      UPDATE revision SET rev = rev + 1 WHERE pinned = 0;
    UPDATE raw_payload SET rev = (SELECT rev FROM revision) WHERE rowid = NEW.rowid;
    END;
    CREATE TRIGGER raw_payload_rev_clear AFTER UPDATE OF ts ON raw_payload WHEN NEW.ts IS NULL BEGIN
      UPDATE raw_payload SET rev = NULL WHERE rowid = NEW.rowid;
    END;
    CREATE TRIGGER session_last_seen_rev_insert AFTER INSERT ON session WHEN NEW.last_seen_at IS NOT NULL BEGIN
      UPDATE revision SET rev = rev + 1 WHERE pinned = 0;
    UPDATE session SET last_seen_rev = (SELECT rev FROM revision) WHERE rowid = NEW.rowid;
    END;
    CREATE TRIGGER session_last_seen_rev_update AFTER UPDATE OF last_seen_at ON session WHEN NEW.last_seen_at IS NOT NULL BEGIN
      UPDATE revision SET rev = rev + 1 WHERE pinned = 0;
    UPDATE session SET last_seen_rev = (SELECT rev FROM revision) WHERE rowid = NEW.rowid;
    END;
    CREATE TRIGGER session_last_seen_rev_clear AFTER UPDATE OF last_seen_at ON session WHEN NEW.last_seen_at IS NULL BEGIN
      UPDATE session SET last_seen_rev = NULL WHERE rowid = NEW.rowid;
    END;
    CREATE TRIGGER commit_rec_started_rev_insert AFTER INSERT ON commit_rec WHEN NEW.started_at IS NOT NULL BEGIN
      UPDATE revision SET rev = rev + 1 WHERE pinned = 0;
    UPDATE commit_rec SET started_rev = (SELECT rev FROM revision) WHERE rowid = NEW.rowid;
    END;
    CREATE TRIGGER commit_rec_started_rev_update AFTER UPDATE OF started_at ON commit_rec WHEN NEW.started_at IS NOT NULL BEGIN
      UPDATE revision SET rev = rev + 1 WHERE pinned = 0;
    UPDATE commit_rec SET started_rev = (SELECT rev FROM revision) WHERE rowid = NEW.rowid;
    END;
    CREATE TRIGGER commit_rec_started_rev_clear AFTER UPDATE OF started_at ON commit_rec WHEN NEW.started_at IS NULL BEGIN
      UPDATE commit_rec SET started_rev = NULL WHERE rowid = NEW.rowid;
    END;
    CREATE TRIGGER commit_rec_finished_rev_insert AFTER INSERT ON commit_rec WHEN NEW.finished_at IS NOT NULL BEGIN
      UPDATE revision SET rev = rev + 1 WHERE pinned = 0;
    UPDATE commit_rec SET finished_rev = (SELECT rev FROM revision) WHERE rowid = NEW.rowid;
    END;
    CREATE TRIGGER commit_rec_finished_rev_update AFTER UPDATE OF finished_at ON commit_rec WHEN NEW.finished_at IS NOT NULL BEGIN
      UPDATE revision SET rev = rev + 1 WHERE pinned = 0;
    UPDATE commit_rec SET finished_rev = (SELECT rev FROM revision) WHERE rowid = NEW.rowid;
    END;
    CREATE TRIGGER commit_rec_finished_rev_clear AFTER UPDATE OF finished_at ON commit_rec WHEN NEW.finished_at IS NULL BEGIN
      UPDATE commit_rec SET finished_rev = NULL WHERE rowid = NEW.rowid;
    END;
    CREATE TRIGGER reservation_created_rev_insert AFTER INSERT ON reservation WHEN NEW.created_at IS NOT NULL BEGIN
      UPDATE revision SET rev = rev + 1 WHERE pinned = 0;
    UPDATE reservation SET created_rev = (SELECT rev FROM revision) WHERE rowid = NEW.rowid;
    END;
    CREATE TRIGGER reservation_created_rev_update AFTER UPDATE OF created_at ON reservation WHEN NEW.created_at IS NOT NULL BEGIN
      UPDATE revision SET rev = rev + 1 WHERE pinned = 0;
    UPDATE reservation SET created_rev = (SELECT rev FROM revision) WHERE rowid = NEW.rowid;
    END;
    CREATE TRIGGER reservation_created_rev_clear AFTER UPDATE OF created_at ON reservation WHEN NEW.created_at IS NULL BEGIN
      UPDATE reservation SET created_rev = NULL WHERE rowid = NEW.rowid;
    END;
    CREATE TRIGGER reservation_released_rev_insert AFTER INSERT ON reservation WHEN NEW.released_at IS NOT NULL BEGIN
      UPDATE revision SET rev = rev + 1 WHERE pinned = 0;
    UPDATE reservation SET released_rev = (SELECT rev FROM revision) WHERE rowid = NEW.rowid;
    END;
    CREATE TRIGGER reservation_released_rev_update AFTER UPDATE OF released_at ON reservation WHEN NEW.released_at IS NOT NULL BEGIN
      UPDATE revision SET rev = rev + 1 WHERE pinned = 0;
    UPDATE reservation SET released_rev = (SELECT rev FROM revision) WHERE rowid = NEW.rowid;
    END;
    CREATE TRIGGER reservation_released_rev_clear AFTER UPDATE OF released_at ON reservation WHEN NEW.released_at IS NULL BEGIN
      UPDATE reservation SET released_rev = NULL WHERE rowid = NEW.rowid;
    END;
    CREATE TRIGGER gate_check_added_rev_insert AFTER INSERT ON gate_check WHEN NEW.added_at IS NOT NULL BEGIN
      UPDATE revision SET rev = rev + 1 WHERE pinned = 0;
    UPDATE gate_check SET added_rev = (SELECT rev FROM revision) WHERE rowid = NEW.rowid;
    END;
    CREATE TRIGGER gate_check_added_rev_update AFTER UPDATE OF added_at ON gate_check WHEN NEW.added_at IS NOT NULL BEGIN
      UPDATE revision SET rev = rev + 1 WHERE pinned = 0;
    UPDATE gate_check SET added_rev = (SELECT rev FROM revision) WHERE rowid = NEW.rowid;
    END;
    CREATE TRIGGER gate_check_added_rev_clear AFTER UPDATE OF added_at ON gate_check WHEN NEW.added_at IS NULL BEGIN
      UPDATE gate_check SET added_rev = NULL WHERE rowid = NEW.rowid;
    END;
    CREATE TRIGGER txn_ended_rev_insert AFTER INSERT ON txn WHEN NEW.ended_at IS NOT NULL BEGIN
      UPDATE revision SET rev = rev + 1 WHERE pinned = 0;
    UPDATE txn SET ended_rev = (SELECT rev FROM revision) WHERE rowid = NEW.rowid;
    END;
    CREATE TRIGGER txn_ended_rev_update AFTER UPDATE OF ended_at ON txn WHEN NEW.ended_at IS NOT NULL BEGIN
      UPDATE revision SET rev = rev + 1 WHERE pinned = 0;
    UPDATE txn SET ended_rev = (SELECT rev FROM revision) WHERE rowid = NEW.rowid;
    END;
    CREATE TRIGGER txn_ended_rev_clear AFTER UPDATE OF ended_at ON txn WHEN NEW.ended_at IS NULL BEGIN
      UPDATE txn SET ended_rev = NULL WHERE rowid = NEW.rowid;
    END;
    CREATE TRIGGER session_ended_rev_insert AFTER INSERT ON session WHEN NEW.ended_at IS NOT NULL BEGIN
      UPDATE revision SET rev = rev + 1 WHERE pinned = 0;
    UPDATE session SET ended_rev = (SELECT rev FROM revision) WHERE rowid = NEW.rowid;
    END;
    CREATE TRIGGER session_ended_rev_update AFTER UPDATE OF ended_at ON session WHEN NEW.ended_at IS NOT NULL BEGIN
      UPDATE revision SET rev = rev + 1 WHERE pinned = 0;
    UPDATE session SET ended_rev = (SELECT rev FROM revision) WHERE rowid = NEW.rowid;
    END;
    CREATE TRIGGER session_ended_rev_clear AFTER UPDATE OF ended_at ON session WHEN NEW.ended_at IS NULL BEGIN
      UPDATE session SET ended_rev = NULL WHERE rowid = NEW.rowid;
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
    CREATE TRIGGER txn_lease_rev_insert AFTER INSERT ON txn WHEN NEW.lease_expires_at IS NOT NULL BEGIN
      UPDATE revision SET rev = rev + 1 WHERE pinned = 0;
    UPDATE txn SET lease_rev = (SELECT rev FROM revision) WHERE rowid = NEW.rowid;
    END;
    CREATE TRIGGER txn_lease_rev_update AFTER UPDATE OF lease_expires_at ON txn WHEN NEW.lease_expires_at IS NOT NULL BEGIN
      UPDATE revision SET rev = rev + 1 WHERE pinned = 0;
    UPDATE txn SET lease_rev = (SELECT rev FROM revision) WHERE rowid = NEW.rowid;
    END;
    CREATE TRIGGER txn_lease_rev_clear AFTER UPDATE OF lease_expires_at ON txn WHEN NEW.lease_expires_at IS NULL BEGIN
      UPDATE txn SET lease_rev = NULL WHERE rowid = NEW.rowid;
    END;
    CREATE INDEX IF NOT EXISTS txn_lease_idx ON txn(status, lease_expires_at);
