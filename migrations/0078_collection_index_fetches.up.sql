-- Last outcome of fetching a remote owner's `{actor}/collections` index.
-- Profile views consult it before any signed outbound request, so
-- anonymous traffic cannot make the instance refetch an index on every
-- request: successes are reused for the discovery TTL, failures for a
-- shorter negative TTL.

CREATE TABLE collection_index_fetches (
    owner_account_id BIGINT PRIMARY KEY REFERENCES accounts(id) ON DELETE CASCADE,
    fetched_at       TIMESTAMPTZ NOT NULL DEFAULT now(),
    ok               BOOLEAN NOT NULL
);
