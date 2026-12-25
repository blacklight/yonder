-- FEP-044f revocation forwarding. A forwarded inbound activity keeps its
-- original remote actor in the payload, but the HTTP signature must come
-- from the local actor forwarding it. NULL means the activity actor signs
-- its own delivery.
ALTER TABLE deliveries ADD COLUMN signer_actor_id TEXT;
