-- Revert the auto-delete keep thresholds.
ALTER TABLE users
    DROP COLUMN auto_delete_min_favourites;

ALTER TABLE users
    DROP COLUMN auto_delete_min_reblogs;
