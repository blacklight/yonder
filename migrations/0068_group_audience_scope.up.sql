-- Group-targeted restricted visibilities need an explicit audience
-- anchor: `author` keeps Mastodon's author-follower/instance meaning,
-- `community` anchors on the target community, and `combined` is the
-- explicit union of both follower sets. Public/unlisted rows leave the
-- dimension NULL because it has no effect on their audience.
--
-- Legacy private group rows whose object really named the community
-- followers collection are interpreted as community-scoped: that was
-- the documented wire intent even though the old local read/fan-out
-- gates still admitted author followers. Rows without that evidence
-- keep the author-scoped fallback. Legacy local rows remain
-- instance-wide (`author`).
ALTER TABLE status_groups
    ADD COLUMN audience_scope TEXT
    CHECK (audience_scope IN ('author', 'community', 'combined'));

UPDATE status_groups sg
SET audience_scope = CASE
    WHEN sg.followers_addressed THEN 'community'
    ELSE 'author'
END
FROM statuses s
WHERE s.id = sg.status_id
  AND s.visibility IN ('followers_only', 'private');

UPDATE status_groups sg
SET audience_scope = 'author'
FROM statuses s
WHERE s.id = sg.status_id
  AND s.visibility = 'local';
