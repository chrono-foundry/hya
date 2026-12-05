ALTER TABLE session ADD COLUMN last_event_ts INTEGER;

UPDATE session AS s
SET last_event_ts = (SELECT MAX(e.ts) FROM event_log AS e WHERE e.session_id = s.id);

CREATE INDEX session_project_last_event ON session(project_id, last_event_ts DESC, id DESC)
WHERE last_event_ts IS NOT NULL;

CREATE TABLE session_file_change (
    session_id BLOB NOT NULL,
    path       TEXT NOT NULL,
    ts         INTEGER NOT NULL,
    seq        INTEGER NOT NULL,
    created    INTEGER NOT NULL CHECK (created IN (0, 1)),
    PRIMARY KEY (session_id, path)
) WITHOUT ROWID;

CREATE INDEX session_file_change_time ON session_file_change(session_id, ts DESC);

INSERT INTO session_file_change (session_id, path, ts, seq, created)
SELECT session_id, path, ts, seq, created
FROM (
    SELECT e.session_id, f.value ->> '$.path' AS path, e.ts, e.seq,
           (f.value ->> '$.before.kind') IS 'absent' AS created,
           ROW_NUMBER() OVER (
               PARTITION BY e.session_id, f.value ->> '$.path'
               ORDER BY e.ts DESC, e.seq DESC, f.key
           ) AS rn
    FROM event_log AS e, json_each(e.payload, '$.files') AS f
    WHERE e.payload ->> '$.type' = 'files_changed'
)
WHERE rn = 1 AND path IS NOT NULL;

-- Also covers optimistic batch inserts and the offline v1 importer.
CREATE TRIGGER event_log_session_activity AFTER INSERT ON event_log
BEGIN
    UPDATE session SET last_event_ts = NEW.ts
    WHERE id = NEW.session_id AND (last_event_ts IS NULL OR last_event_ts < NEW.ts);
END;

CREATE TRIGGER event_log_file_changed AFTER INSERT ON event_log
WHEN NEW.payload ->> '$.type' = 'files_changed'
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
