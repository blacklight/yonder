-- Older rows predate ingestion of the actor document's `discoverable`
-- flag. Project the stored documents into the column so a deployment
-- does not temporarily treat every already-known remote actor as
-- discoverable. Rows without a boolean flag keep their current value;
-- the refresh sweep will fill them in when their actor is re-fetched.
UPDATE accounts
   SET discoverable = (actor_data->>'discoverable')::boolean,
       updated_at = now()
 WHERE domain IS NOT NULL
   AND jsonb_typeof(actor_data->'discoverable') = 'boolean'
   AND discoverable IS DISTINCT FROM (actor_data->>'discoverable')::boolean;

-- The directory ranks accounts by their denormalized follower count.
-- The partial predicate keeps the index to actors that can pass the
-- endpoint's row-local eligibility gates; instance-, viewer- and
-- domain-dependent filters are applied after index access.
CREATE INDEX idx_accounts_directory_followers
    ON accounts (followers_count DESC, id DESC)
    WHERE suspended_at IS NULL
      AND deleted_at IS NULL
      AND limited_at IS NULL
      AND disabled_at IS NULL
      AND discoverable
      AND actor_type IN ('Person', 'Organization', 'Service');
