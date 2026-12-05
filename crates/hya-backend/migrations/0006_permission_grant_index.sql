-- Recovery enumerates only temporary grant issuances and probes the owning
-- session's terminal records. Match the predicates in recovery.rs.
CREATE INDEX idx_event_log_temporary_grant_issue ON event_log(seq, session_id)
WHERE payload GLOB '{"type":"permission_grant_issued",*'
  AND json_extract(payload, '$.grant.scope') IN ('call', 'step', 'turn');

CREATE INDEX idx_event_log_permission_grant_end ON event_log(session_id, seq)
WHERE (payload GLOB '{"type":"message_finished",*' AND json_extract(payload, '$.role') = 'assistant')
   OR payload GLOB '{"type":"permission_grant_revoked",*';
