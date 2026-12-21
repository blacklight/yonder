-- Restore sequential identity columns. Values already minted keep their
-- snowflake ids; only future inserts return to sequential numbering.

ALTER TABLE collections
    ALTER COLUMN id DROP DEFAULT,
    ALTER COLUMN id ADD GENERATED ALWAYS AS IDENTITY;
ALTER TABLE remote_collections
    ALTER COLUMN id DROP DEFAULT,
    ALTER COLUMN id ADD GENERATED ALWAYS AS IDENTITY;
ALTER TABLE collection_follows
    ALTER COLUMN id DROP DEFAULT,
    ALTER COLUMN id ADD GENERATED ALWAYS AS IDENTITY;
