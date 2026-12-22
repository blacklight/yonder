-- Collections — user-curated federated collections of posts.
--
-- `collections` and `collection_items` are the local curated sets.
-- `collection_federation` is the delivery ledger: one row per item and
-- recipient inbox that has seen (or must be told to forget) that item.
-- `remote_collections` caches pull-ingested remote documents, while
-- `collection_follows` records both local and remote subscriptions.
-- `status_collection_refs` annotates a boost with the collection it came
-- from without widening the `statuses` row.

CREATE TABLE collections (
    id           BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    account_id   BIGINT NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    title        TEXT NOT NULL CHECK (char_length(title) BETWEEN 1 AND 500),
    description  TEXT,
    visibility   TEXT NOT NULL CHECK (visibility IN ('private','local','followers_only','public')),
    curation     TEXT NOT NULL DEFAULT 'closed' CHECK (curation IN ('closed','open','curated')),
    sensitive    BOOLEAN NOT NULL DEFAULT false,
    published_at TIMESTAMPTZ,
    created_at   TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at   TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX ix_collections_account ON collections (account_id);

CREATE TABLE collection_items (
    collection_id       BIGINT NOT NULL REFERENCES collections(id) ON DELETE CASCADE,
    status_id           BIGINT NOT NULL REFERENCES statuses(id) ON DELETE CASCADE,
    added_by_account_id BIGINT NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    added_at            TIMESTAMPTZ NOT NULL DEFAULT now(),
    state               TEXT NOT NULL DEFAULT 'approved' CHECK (state IN ('approved','pending')),
    UNIQUE (collection_id, status_id)
);
CREATE INDEX ix_collection_items_status ON collection_items (status_id);

CREATE TABLE collection_federation (
    collection_id   BIGINT NOT NULL REFERENCES collections(id) ON DELETE CASCADE,
    status_id       BIGINT NOT NULL REFERENCES statuses(id) ON DELETE CASCADE,
    recipient_inbox TEXT NOT NULL,
    sent_at         TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (collection_id, status_id, recipient_inbox)
);
CREATE INDEX ix_collection_federation_item ON collection_federation (collection_id, status_id);

-- Reserved for the phase-2 collaborator flow; v1 only keeps the schema.
CREATE TABLE collection_collaborators (
    collection_id BIGINT NOT NULL REFERENCES collections(id) ON DELETE CASCADE,
    account_id    BIGINT NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    created_at    TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (collection_id, account_id)
);

CREATE TABLE remote_collections (
    id               BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    uri              TEXT NOT NULL UNIQUE,
    owner_account_id BIGINT NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    doc_type         TEXT NOT NULL,
    title            TEXT,
    summary          TEXT,
    sensitive        BOOLEAN NOT NULL DEFAULT false,
    visibility_hint  TEXT NOT NULL DEFAULT 'public'
        CHECK (visibility_hint IN ('public','followers_only')),
    total_items      INT,
    fetched_at       TIMESTAMPTZ,
    etag             TEXT,
    remote_updated   TIMESTAMPTZ,
    remote_hash      TEXT
);

CREATE TABLE remote_collection_items (
    remote_collection_id BIGINT NOT NULL REFERENCES remote_collections(id) ON DELETE CASCADE,
    status_id            BIGINT REFERENCES statuses(id) ON DELETE SET NULL,
    remote_status_uri    TEXT NOT NULL,
    position             INT NOT NULL,
    UNIQUE (remote_collection_id, remote_status_uri)
);

CREATE TABLE collection_follows (
    id                   BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    account_id           BIGINT NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    collection_id        BIGINT REFERENCES collections(id) ON DELETE CASCADE,
    remote_collection_id BIGINT REFERENCES remote_collections(id) ON DELETE CASCADE,
    transport            TEXT NOT NULL CHECK (transport IN ('yonder','actor','pull')),
    accepted_at          TIMESTAMPTZ,
    created_at           TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (account_id, collection_id),
    UNIQUE (account_id, remote_collection_id),
    CHECK ((collection_id IS NULL) <> (remote_collection_id IS NULL))
);
CREATE INDEX ix_collection_follows_collection ON collection_follows (collection_id);
CREATE INDEX ix_collection_follows_remote_collection ON collection_follows (remote_collection_id);

CREATE TABLE status_collection_refs (
    status_id            BIGINT NOT NULL REFERENCES statuses(id) ON DELETE CASCADE,
    collection_id        BIGINT REFERENCES collections(id) ON DELETE CASCADE,
    remote_collection_id BIGINT REFERENCES remote_collections(id) ON DELETE CASCADE,
    created_at           TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (status_id, collection_id),
    UNIQUE (status_id, remote_collection_id),
    CHECK ((collection_id IS NULL) <> (remote_collection_id IS NULL))
);
CREATE INDEX ix_status_collection_refs_collection ON status_collection_refs (collection_id);
CREATE INDEX ix_status_collection_refs_remote_collection ON status_collection_refs (remote_collection_id);

ALTER TABLE follows ADD COLUMN collection_only BOOLEAN NOT NULL DEFAULT false;
ALTER TABLE follow_requests ADD COLUMN collection_only BOOLEAN NOT NULL DEFAULT false;

ALTER TABLE accounts ADD COLUMN can_collect TEXT NOT NULL DEFAULT 'everyone'
    CHECK (can_collect IN ('everyone','followers','nobody'));
