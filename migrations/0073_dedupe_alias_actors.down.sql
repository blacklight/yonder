-- The merge is not reversible: the deleted duplicate rows and their
-- repointed references cannot be reconstructed. The down migration only
-- drops the indexes this migration added.
DROP INDEX IF EXISTS ix_accounts_url;
DROP INDEX IF EXISTS ix_statuses_in_reply_to_account;
DROP INDEX IF EXISTS ix_accounts_moved_to_account;
DROP INDEX IF EXISTS ix_remote_network_edges_member;
