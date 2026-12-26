-- Reply consent policies. Mirrors the quote-policy columns (0079):
-- accounts carry the default policy applied to newly authored posts;
-- statuses carry the concrete policy chosen at creation/edit time (NULL
-- for remote rows and rows predating the column).
ALTER TABLE accounts ADD COLUMN reply_policy TEXT NOT NULL DEFAULT 'anyone'
    CHECK (reply_policy IN ('anyone','followers','local','mentioned','nobody'));

ALTER TABLE statuses ADD COLUMN reply_policy TEXT
    CHECK (reply_policy IN ('anyone','followers','local','mentioned','nobody'));
