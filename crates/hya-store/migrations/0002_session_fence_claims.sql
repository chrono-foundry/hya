-- Session fences moved out of the `hya/multi-agent` claim namespace into the
-- host's `hya/session-fence` namespace (hya_proto::SESSION_FENCE_CLAIMS).
-- Scope strictly to session fence rows (carrying `root_session_id` metadata)
-- that do not collide with an existing destination key.
UPDATE bundle_claim
SET bundle = 'hya/session-fence'
WHERE bundle = 'hya/multi-agent'
  AND json_valid(metadata)
  AND json_extract(metadata, '$.root_session_id') IS NOT NULL
  AND NOT EXISTS (
      SELECT 1 FROM bundle_claim existing
      WHERE existing.bundle = 'hya/session-fence'
        AND existing.claim_key = bundle_claim.claim_key
  );
