CREATE TABLE IF NOT EXISTS bundle_profile_disabled (
    profile TEXT NOT NULL,
    bundle_id TEXT NOT NULL,
    PRIMARY KEY (profile, bundle_id)
) WITHOUT ROWID;
DROP TABLE IF EXISTS bundle_disabled;
