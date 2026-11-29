-- Session fences name the bundle holding them (`metadata.holder`), so a bundle
-- recovers and counts only its own; scope strictly to fence rows carrying
-- `root_session_id` whose holder is unset.
UPDATE bundle_claim
SET metadata = json_set(metadata, '$.holder', 'hya/multi-agent')
WHERE bundle = 'hya/session-fence'
  AND json_valid(metadata)
  AND json_extract(metadata, '$.root_session_id') IS NOT NULL
  AND json_extract(metadata, '$.holder') IS NULL;
