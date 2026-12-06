-- Short-circuit full-payload JSON parsing (`json_valid`/`json_extract`) with
-- a substring check so non-matching events avoid JSON parsing on hot inserts
-- while still matching any valid JSON representation (spaced colons, reordered
-- keys, etc.). Also skip indexing null-project sessions in
-- `session_project_last_event` and replace the per-row activity trigger with
-- batched `session.last_event_ts` updates.
DROP INDEX IF EXISTS event_log_session_archive;
CREATE INDEX event_log_session_archive ON event_log(session_id, seq DESC)
WHERE (instr(payload, '"session_archived"') > 0
       OR instr(payload, '"session_unarchived"') > 0)
  AND CASE WHEN json_valid(payload) THEN json_extract(payload, '$.type') END
      IN ('session_archived', 'session_unarchived');

DROP INDEX IF EXISTS session_project_last_event;
CREATE INDEX session_project_last_event ON session(project_id, last_event_ts DESC, id DESC)
WHERE project_id IS NOT NULL AND last_event_ts IS NOT NULL;

DROP TRIGGER IF EXISTS event_log_file_changed;
CREATE TRIGGER event_log_file_changed AFTER INSERT ON event_log
WHEN instr(NEW.payload, '"files_changed"') > 0
 AND CASE WHEN json_valid(NEW.payload) THEN json_extract(NEW.payload, '$.type') END = 'files_changed'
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
