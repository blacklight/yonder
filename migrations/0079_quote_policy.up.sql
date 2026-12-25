-- FEP-044f quote consent. Accounts carry the default policy applied to
-- newly authored posts; statuses carry the concrete policy chosen at
-- creation/edit time (NULL for remote rows and rows predating the
-- column). `quote_revocations` is the tombstone table Pubby's storage
-- adapter uses so a revoked authorization cannot be resurrected by a
-- redelivered QuoteRequest.
ALTER TABLE accounts ADD COLUMN quote_policy TEXT NOT NULL DEFAULT 'anyone'
    CHECK (quote_policy IN ('anyone','followers','local','mentioned','nobody'));

ALTER TABLE statuses ADD COLUMN quote_policy TEXT
    CHECK (quote_policy IN ('anyone','followers','local','mentioned','nobody'));

CREATE TABLE quote_revocations (
    authorization_id   TEXT PRIMARY KEY,
    authorization_data JSONB NOT NULL DEFAULT '{}'::jsonb,
    created_at         TIMESTAMPTZ NOT NULL DEFAULT now()
);
