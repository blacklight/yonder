-- Collection ids are part of public URLs (`/collections/{id}`,
-- `/ap/users/{name}/collections/{id}`). Sequential identity values are
-- enumerable, so mint them with the same snowflake generator every other
-- resource uses (0031). Ids stay BIGINT: no type or index churn.

ALTER TABLE collections
    ALTER COLUMN id DROP IDENTITY,
    ALTER COLUMN id SET DEFAULT timestamp_id('collections');
ALTER TABLE remote_collections
    ALTER COLUMN id DROP IDENTITY,
    ALTER COLUMN id SET DEFAULT timestamp_id('remote_collections');
ALTER TABLE collection_follows
    ALTER COLUMN id DROP IDENTITY,
    ALTER COLUMN id SET DEFAULT timestamp_id('collection_follows');
