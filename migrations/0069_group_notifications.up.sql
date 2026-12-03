-- Migration 0069: group-targeted follow notifications.
--
-- Relationship events aimed at a Group actor are delivered to its local
-- owner/moderators. They need distinct types from personal follows and a
-- target account reference naming the group. The dedupe key includes that
-- target so the same requester following two groups moderated by the same
-- person produces one notification per group.

ALTER TABLE notifications DROP CONSTRAINT notifications_type_check;
ALTER TABLE notifications ADD CONSTRAINT notifications_type_check
    CHECK (type IN (
        'follow', 'follow_request', 'group_follow', 'group_follow_request',
        'mention', 'favourite', 'reblog', 'quote', 'poll', 'status', 'update',
        'emoji_reaction', 'admin.sign_up', 'moderation_warning',
        'admin.report', 'move',
        'pleroma:participation_request', 'pleroma:participation_accepted',
        'pleroma:event_update', 'pleroma:event_reminder'));

DROP INDEX IF EXISTS ix_notifications_dedupe;
CREATE UNIQUE INDEX ix_notifications_dedupe
    ON notifications (account_id, from_account_id, type,
                      COALESCE(status_id, migration_event_id, 0),
                      COALESCE(target_account_id, 0));
