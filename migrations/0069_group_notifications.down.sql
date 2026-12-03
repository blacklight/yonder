-- Reverting 0069 fails if duplicate group-targeted rows exist under the
-- older, less specific dedupe key, or if rows still use the group types —
-- delete or migrate those rows first.

DROP INDEX IF EXISTS ix_notifications_dedupe;
CREATE UNIQUE INDEX ix_notifications_dedupe
    ON notifications (account_id, from_account_id, type,
                      COALESCE(status_id, migration_event_id, 0));

ALTER TABLE notifications DROP CONSTRAINT notifications_type_check;
ALTER TABLE notifications ADD CONSTRAINT notifications_type_check
    CHECK (type IN (
        'follow', 'follow_request', 'mention', 'favourite',
        'reblog', 'quote', 'poll', 'status', 'update',
        'emoji_reaction', 'admin.sign_up', 'moderation_warning',
        'admin.report', 'move',
        'pleroma:participation_request', 'pleroma:participation_accepted',
        'pleroma:event_update', 'pleroma:event_reminder'));
