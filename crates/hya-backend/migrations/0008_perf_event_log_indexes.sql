-- Avoid full-payload JSON parsing (`json_valid`/`json_extract`), per-row
-- session table updates on every `event_log` insert, and indexing null-project
-- sessions in `session_project_last_event`.
DROP INDEX IF EXISTS event_log_session_archive;
CREATE INDEX event_log_session_archive ON event_log(session_id, seq DESC)
WHERE payload GLOB '{"type":"session_archived",*'
   OR payload GLOB '{"type":"session_unarchived",*';

DROP INDEX IF EXISTS session_project_last_event;
CREATE INDEX session_project_last_event ON session(project_id, last_event_ts DESC, id DESC)
WHERE project_id IS NOT NULL AND last_event_ts IS NOT NULL;

DROP TRIGGER IF EXISTS event_log_file_changed;
CREATE TRIGGER event_log_file_changed AFTER INSERT ON event_log
WHEN NEW.payload GLOB '{"type":"files_changed",*'
BEGIN
    INSERT INTO session_file_change (session_id, path, ts, seq, created)
    SELECT NEW.session_id, f.value ->> '$.path', NEW.ts, NEW.seq,
           (f.value ->> '$.before.kind') IS 'absent'
    FROM json_each(NEW.payload, '$.files') AS f
    WHERE (f.value ->> '$.path') IS NOT NULL
    ON CONFLICT (session_id, path) DO UPDATE
    SET ts = excluded.ts, seq = excluded.seq, created = excluded.created
    WHERE (excluded.ts, excluded.seq) > (session_file_change.ts, session_file_change.seq);
END;

-- `session.last_event_ts` is updated in a single batched SQL statement per
-- writer group for project-scoped sessions (and on raw/in-memory inserts),
-- avoiding per-event B-tree updates on `session` and `session_project_last_event`.
DROP TRIGGER IF EXISTS event_log_session_activity;
