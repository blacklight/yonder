-- Repair group amplifications whose target was already author-deleted.
-- A group boost is the group's redistribution row rather than a user
-- reading position, so it must not remain visible as a missing-target
-- placeholder after the original is tombstoned. Ordinary user boosts
-- are deliberately untouched.

WITH doomed AS (
    SELECT b.id, b.reblog_of_id
    FROM statuses b
    JOIN accounts a ON a.id = b.account_id
    JOIN statuses t ON t.id = b.reblog_of_id
    WHERE a.actor_type = 'Group'
      AND NOT b.tombstone
      AND t.tombstone
),
tombstoned AS (
    UPDATE statuses b
    SET tombstone = true, updated_at = now()
    FROM doomed d
    WHERE b.id = d.id
    RETURNING b.id, b.reblog_of_id
),
deleted_links AS (
    DELETE FROM status_groups sg
    USING tombstoned u
    WHERE sg.status_id = u.id
    RETURNING sg.status_id
),
deleted_notifications AS (
    DELETE FROM notifications n
    USING tombstoned u
    WHERE n.status_id = u.id
    RETURNING n.id
),
counts AS (
    SELECT reblog_of_id, count(*)::int AS n
    FROM tombstoned
    GROUP BY reblog_of_id
)
UPDATE statuses t
SET reblogs_count = GREATEST(t.reblogs_count - counts.n, 0)
FROM counts
WHERE t.id = counts.reblog_of_id;
