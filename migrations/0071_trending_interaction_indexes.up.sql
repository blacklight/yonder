-- Trending statuses rank interactions by creation time. The target-side
-- indexes already used for counts don't help the window scan, so keep
-- one recency index per interaction ledger and one partial index over
-- statuses that point at another object (boosts, quotes and replies).

CREATE INDEX ix_favourites_created ON favourites (created_at DESC);
CREATE INDEX ix_emoji_reactions_created ON emoji_reactions (created_at DESC);
CREATE INDEX ix_poll_votes_created ON poll_votes (created_at DESC);
CREATE INDEX ix_statuses_interaction_created ON statuses (created_at DESC)
    WHERE NOT tombstone
      AND (in_reply_to_id IS NOT NULL
           OR reblog_of_id IS NOT NULL
           OR quote_of_id IS NOT NULL);
