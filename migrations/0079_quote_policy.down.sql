DROP TABLE IF EXISTS quote_revocations;
ALTER TABLE statuses DROP COLUMN IF EXISTS quote_policy;
ALTER TABLE accounts DROP COLUMN IF EXISTS quote_policy;
