-- The busy tracker seeds archive state from the latest lifecycle event of
-- each session. The guard keeps malformed rows readable by the log decoder.
CREATE INDEX event_log_session_archive ON event_log(session_id, seq DESC)
WHERE CASE WHEN json_valid(payload) THEN json_extract(payload, '$.type') END
    IN ('session_archived', 'session_unarchived');
