-- Paginated extension-event session lookups filter by (bundle, kind) and order
-- by session_id. Match the predicate in store/mod.rs (EXTENSION_SESSIONS_PAGE).
CREATE INDEX idx_event_log_extension_sessions ON event_log(
    json_extract(payload, '$.bundle'),
    json_extract(payload, '$.kind'),
    session_id
)
WHERE payload GLOB '{"type":"extension",*';
