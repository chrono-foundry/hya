-- Cache of each session's projection without its messages, for lists.
-- A row is used only while `last_seq` is the session's last event.
CREATE TABLE session_head (
    session_id      BLOB PRIMARY KEY REFERENCES session(id) ON DELETE CASCADE,
    reducer_version INTEGER NOT NULL,
    last_seq        INTEGER NOT NULL,
    payload         BLOB NOT NULL
);
