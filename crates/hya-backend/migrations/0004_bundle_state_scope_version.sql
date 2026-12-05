-- Injective `(bundle, scope, key)` identity and monotonic `version` column for
-- real optimistic-concurrency CAS on `bundle_state`.
CREATE TABLE bundle_state_v2 (
    bundle     TEXT NOT NULL CHECK (length(bundle) > 0),
    scope      TEXT NOT NULL DEFAULT '',
    key        TEXT NOT NULL CHECK (length(key) > 0),
    value      BLOB NOT NULL,
    version    INTEGER NOT NULL DEFAULT 1 CHECK (version >= 1),
    updated_at INTEGER NOT NULL,
    PRIMARY KEY (bundle, scope, key)
) WITHOUT ROWID;

INSERT INTO bundle_state_v2 (bundle, scope, key, value, version, updated_at)
SELECT
    bundle,
    CASE
        WHEN instr(key, ':') > 1 AND length(substr(key, instr(key, ':') + 1)) > 0
        THEN substr(key, 1, instr(key, ':') - 1)
        ELSE ''
    END,
    CASE
        WHEN instr(key, ':') > 1 AND length(substr(key, instr(key, ':') + 1)) > 0
        THEN substr(key, instr(key, ':') + 1)
        ELSE key
    END,
    value,
    1,
    updated_at
FROM bundle_state;

DROP TABLE bundle_state;
ALTER TABLE bundle_state_v2 RENAME TO bundle_state;
