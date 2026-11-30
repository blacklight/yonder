-- Refuse to drop the schema while local group accounts exist. Local
-- actors carry no `actor_data`, so re-running the up backfill cannot
-- recover their type: a round trip would turn them into Person accounts
-- with no `users` row. Tombstoned groups count too. Delete the groups
-- (or convert them) before reverting. The guard runs first, so a refusal
-- rolls back with nothing dropped.
DO $$
BEGIN
    IF EXISTS (SELECT 1 FROM accounts WHERE actor_type = 'Group' AND domain IS NULL) THEN
        RAISE EXCEPTION 'migration 0065 down refused: local group accounts exist';
    END IF;
END
$$;

DROP TABLE IF EXISTS remote_group_settings;
ALTER TABLE statuses
    DROP COLUMN IF EXISTS remote_counts_stale,
    DROP COLUMN IF EXISTS remote_downvotes_count,
    DROP COLUMN IF EXISTS downvotes_count;
DROP TABLE IF EXISTS downvotes;
DROP TABLE IF EXISTS thread_subscriptions;
DROP TABLE IF EXISTS status_groups;
DROP TABLE IF EXISTS group_moderators;
DROP TABLE IF EXISTS groups;
DROP INDEX IF EXISTS ix_accounts_group;
ALTER TABLE accounts DROP CONSTRAINT IF EXISTS ck_accounts_actor_type;
ALTER TABLE accounts DROP COLUMN IF EXISTS actor_type;
