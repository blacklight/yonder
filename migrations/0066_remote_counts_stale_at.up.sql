-- When a remote count snapshot was marked stale. The lazy count
-- refresh compares its probe start against this timestamp, so a vote
-- announced while the probe was in flight keeps the row stale instead
-- of being silently erased by the snapshot write.
ALTER TABLE statuses ADD COLUMN remote_counts_stale_at timestamptz;

-- Pre-existing stale marks have an unknown set time; dating them to
-- the migration keeps them clearable by the next refresh (the previous
-- unconditional-clear behavior).
UPDATE statuses SET remote_counts_stale_at = now() WHERE remote_counts_stale;
