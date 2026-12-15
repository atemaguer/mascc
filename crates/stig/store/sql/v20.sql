-- Preserve sequence numbers, revision links and all event data. Older builds
-- must refuse this schema before reading the placeholder of a packed row.
ALTER TABLE event_log ADD COLUMN body_zlib BLOB CHECK (body_zlib IS NULL OR body_json = 'null');
