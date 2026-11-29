-- Session fences name the bundle holding them (`metadata.holder`), so a bundle
-- recovers and counts only its own; every fence so far is `hya/multi-agent`'s.
UPDATE bundle_claim
SET metadata = json_set(metadata, '$.holder', 'hya/multi-agent')
WHERE bundle = 'hya/session-fence' AND json_extract(metadata, '$.holder') IS NULL;
