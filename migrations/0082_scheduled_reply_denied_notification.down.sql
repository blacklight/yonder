-- Reverting fails if rows still use the type — delete them first.

ALTER TABLE notifications DROP CONSTRAINT notifications_type_check;
ALTER TABLE notifications ADD CONSTRAINT notifications_type_check
    CHECK (type IN (
        'follow', 'follow_request', 'group_follow', 'group_follow_request',
        'mention', 'favourite', 'reblog', 'quote', 'poll', 'status', 'update',
        'emoji_reaction', 'admin.sign_up', 'moderation_warning',
        'admin.report', 'move',
        'pleroma:participation_request', 'pleroma:participation_accepted',
        'pleroma:event_update', 'pleroma:event_reminder'));
