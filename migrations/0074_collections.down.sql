ALTER TABLE accounts DROP COLUMN IF EXISTS can_collect;
ALTER TABLE follow_requests DROP COLUMN IF EXISTS collection_only;
ALTER TABLE follows DROP COLUMN IF EXISTS collection_only;

DROP TABLE IF EXISTS status_collection_refs;
DROP TABLE IF EXISTS collection_follows;
DROP TABLE IF EXISTS remote_collection_items;
DROP TABLE IF EXISTS remote_collections;
DROP TABLE IF EXISTS collection_collaborators;
DROP TABLE IF EXISTS collection_federation;
DROP TABLE IF EXISTS collection_items;
DROP TABLE IF EXISTS collections;
