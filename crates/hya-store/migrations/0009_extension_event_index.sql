-- Paginated extension-event session lookups filter by (bundle, kind) and order
-- by session_id. Match the predicate in store/mod.rs (EXTENSION_SESSIONS_PAGE).
CREATE INDEX idx_event_log_extension_sessions ON event_log(
    CASE WHEN json_valid(payload) THEN json_extract(payload, '$.bundle') END,
    CASE WHEN json_valid(payload) THEN json_extract(payload, '$.kind') END,
    session_id
)
WHERE payload GLOB '{"type":"extension",*';
