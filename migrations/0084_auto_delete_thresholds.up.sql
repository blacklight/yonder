-- Auto-deletion of old posts: per-user keep thresholds.
--
-- `users.auto_delete_min_favourites` / `users.auto_delete_min_reblogs`
-- — "keep posts with at least N favourites / N boosts" when the daily
-- sweep stamps old posts of users with `scheduled_deletion_days > 0`.
--
-- NULL = no threshold, so no backfill or default is added; the API
-- layer validates the 0..=1,000,000 range — the CHECK only guards
-- non-negative rows written outside it.

ALTER TABLE users
    ADD COLUMN auto_delete_min_favourites INT CHECK (auto_delete_min_favourites >= 0),
    ADD COLUMN auto_delete_min_reblogs INT CHECK (auto_delete_min_reblogs >= 0);
