-- 0065_groups — Threadiverse groups/communities schema.
--
-- Trust invariant: `status_groups.source` distinguishes group-confirmed
-- links (`local`, written by Yonder for a local group; `announce`, the
-- group's own signed Announce) from author claims (`audience`). Only
-- verified links may drive fan-out, forum listings or visibility
-- widening; an `audience` row is a claim and never does.
--
-- Existing remote group content is deliberately not backfilled: the
-- `audience` property was never stored before this schema, so guessing
-- from mentions would misattribute posts. Such content re-materializes
-- on Update/refetch.
--
-- Boost re-creation after an Undo/Announce tombstone relies on the
-- partial `uix_statuses_reblog` index from migration 0038
-- (`WHERE reblog_of_id IS NOT NULL AND NOT tombstone`), which allows a
-- fresh boost row for the same target once the earlier row is a
-- tombstone.

ALTER TABLE accounts ADD COLUMN actor_type TEXT NOT NULL DEFAULT 'Person';
-- `type` may be a string or an array (`["Person","Group"]`). `->>` on an
-- array returns its JSON text rather than NULL, so the elements are
-- matched instead. Priority order: Group > Organization > Service >
-- Application > Person — the Rust ingest path must use the same order.
-- NOTE: this is a single full-table UPDATE with a correlated subquery.
-- On a large instance it holds a write lock on `accounts` for its whole
-- duration (roughly a few minutes per million rows on commodity
-- hardware); schedule accordingly.
UPDATE accounts a SET actor_type = COALESCE((
    SELECT t FROM jsonb_array_elements_text(
        CASE WHEN jsonb_typeof(a.actor_data->'type') = 'array' THEN a.actor_data->'type'
             ELSE jsonb_build_array(a.actor_data->>'type') END) AS t
    WHERE t IN ('Group','Organization','Service','Application','Person')
    ORDER BY array_position(ARRAY['Group','Organization','Service','Application','Person'], t)
    LIMIT 1), 'Person')
WHERE a.actor_data <> '{}'::jsonb;

ALTER TABLE accounts ADD CONSTRAINT ck_accounts_actor_type
    CHECK (actor_type IN ('Person','Service','Application','Group','Organization'));
CREATE INDEX ix_accounts_group ON accounts (id) WHERE actor_type = 'Group';

-- Local group settings (remote groups have no row here).
CREATE TABLE groups (
    account_id        BIGINT PRIMARY KEY REFERENCES accounts(id) ON DELETE CASCADE,
    -- The owner lives in group_moderators(role='owner') only: one source of truth.
    posting_policy    TEXT NOT NULL DEFAULT 'anyone'
                        CHECK (posting_policy IN ('anyone','members','moderators')),
    -- Mirrors Lemmy's `post_downvotes`/`comment_downvotes`.
    downvote_policy   TEXT NOT NULL DEFAULT 'all'
                        CHECK (downvote_policy IN ('all','local','subscribed','disabled')),
    rules             TEXT CHECK (char_length(rules) <= 20000),
    created_at        TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at        TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE TABLE group_moderators (
    group_account_id BIGINT NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    account_id       BIGINT NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    role             TEXT NOT NULL DEFAULT 'moderator'
                       CHECK (role IN ('owner','moderator')),
    created_at       TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (group_account_id, account_id)
);
CREATE UNIQUE INDEX uix_group_owner ON group_moderators (group_account_id)
    WHERE role = 'owner';
-- The "Only mine" filter looks up groups by moderator.
CREATE INDEX ix_group_moderators_account ON group_moderators (account_id);

-- Which group a status belongs to. One row per status; the group may be
-- remote (announced or audience) or local. Boosts owned by a group are
-- themselves linked so the group's own rows carry the context too.
CREATE TABLE status_groups (
    status_id  BIGINT PRIMARY KEY REFERENCES statuses(id) ON DELETE CASCADE,
    group_id   BIGINT NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    -- How the association was established. Only 'announce' and 'local'
    -- are verified by the group itself; 'audience' is the author's claim.
    source     TEXT NOT NULL CHECK (source IN ('local','announce','audience')),
    -- Whether the group's stored followers collection URL appeared in the
    -- object's `to`/`cc` at write time. Statuses store no raw addressing,
    -- so the private-community visibility rule cannot recompute it later.
    followers_addressed BOOLEAN NOT NULL DEFAULT false,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX ix_status_groups_group ON status_groups (group_id, status_id);

-- "Follow thread" / "Subscribe to updates".
CREATE TABLE thread_subscriptions (
    account_id     BIGINT NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    root_status_id BIGINT NOT NULL REFERENCES statuses(id) ON DELETE CASCADE,
    in_timeline    BOOLEAN NOT NULL DEFAULT true,
    notify         BOOLEAN NOT NULL DEFAULT true,
    created_at     TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (account_id, root_status_id)
);
CREATE INDEX ix_thread_subscriptions_root ON thread_subscriptions (root_status_id);

-- The Threads list reports replies since the last visit; without a read
-- marker it can only report a total reply count.
ALTER TABLE thread_subscriptions
    ADD COLUMN last_seen_status_id BIGINT REFERENCES statuses(id) ON DELETE SET NULL;

-- Downvotes mirror `favourites` exactly: a snowflake id for cursor
-- pagination and `activity_uri` for `Undo{Dislike}`.
CREATE TABLE downvotes (
    id           BIGINT PRIMARY KEY DEFAULT timestamp_id('downvotes'),
    account_id   BIGINT NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    status_id    BIGINT NOT NULL REFERENCES statuses(id) ON DELETE CASCADE,
    activity_uri TEXT,
    created_at   TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (account_id, status_id)
);
CREATE INDEX ix_downvotes_status ON downvotes (status_id);

-- Additive counters: `downvotes_count` is maintained like
-- `favourites_count`; `remote_downvotes_count` is lazily fetched.
-- `remote_counts_stale` marks a row whose cached origin totals may omit
-- votes announced after the snapshot; the lazy count refresh treats it
-- as due without NULLing the last fetched snapshot.
ALTER TABLE statuses
    ADD COLUMN downvotes_count INT NOT NULL DEFAULT 0,
    ADD COLUMN remote_downvotes_count INT,
    ADD COLUMN remote_counts_stale BOOLEAN NOT NULL DEFAULT false;

-- Observed settings of *remote* groups; a local group keeps them in
-- `groups`. Cached, nullable, refreshed lazily.
CREATE TABLE remote_group_settings (
    account_id      BIGINT PRIMARY KEY REFERENCES accounts(id) ON DELETE CASCADE,
    downvote_policy TEXT CHECK (downvote_policy IN ('all','local','subscribed','disabled')),
    fetched_at      TIMESTAMPTZ,
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now()
);
