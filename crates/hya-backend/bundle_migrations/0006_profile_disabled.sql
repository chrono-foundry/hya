CREATE TABLE IF NOT EXISTS bundle_profile_disabled (
    profile TEXT NOT NULL,
    bundle_id TEXT NOT NULL,
    PRIMARY KEY (profile, bundle_id)
) WITHOUT ROWID;
-- Notices for the user, shown and removed by the next `hya bundle` command.
CREATE TABLE IF NOT EXISTS bundle_notice (
    id INTEGER PRIMARY KEY,
    text TEXT NOT NULL
);
