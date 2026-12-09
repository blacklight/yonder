-- Federation allowlist (features/federation-allowlist).
--
-- Allowlist mode is the inverse of `domain_blocks`: when any allow
-- entry exists (here or in `federation.allowed_instances`), only the
-- listed domains federate and every other instance is treated as
-- blocked. Running an allowlist alongside `domain_blocks` rows is an
-- ambiguous configuration and is rejected at startup and on writes
-- (see `moderation::allowlist`).
--
-- Shape mirrors `domain_blocks` minus the severity machinery — an
-- allow entry has no degrees: a domain is either federated with or
-- it is not.

CREATE TABLE domain_allows (
    id                   BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    domain               TEXT NOT NULL UNIQUE,
    created_by_account_id BIGINT REFERENCES accounts(id) ON DELETE SET NULL,
    created_at           TIMESTAMPTZ NOT NULL DEFAULT now()
);
