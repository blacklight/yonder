-- Collection search matches `title`/`description` with ILIKE '%…%'.
-- `pg_trgm` is installed by 0001, so trigram GIN indexes serve those
-- substring scans instead of a sequential scan of `collections`.

CREATE INDEX ix_collections_title_trgm ON collections USING gin (title gin_trgm_ops);
CREATE INDEX ix_collections_description_trgm ON collections USING gin (description gin_trgm_ops);
