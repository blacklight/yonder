DROP INDEX IF EXISTS idx_accounts_directory_followers;
-- Projection-only repair: the pre-backfill values cannot be
-- reconstructed, so leave them in place (see 0028 for the same
-- migration pattern).
SELECT 1;
