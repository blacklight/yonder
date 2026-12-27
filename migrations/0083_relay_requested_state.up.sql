-- FEP-ae0c relay follow handshake: `authorize` now sends the Follow
-- activity to the relay and moves it to `requested` until the relay's
-- Accept (→ `accepted`) or Reject (→ `rejected`) arrives. Fan-out still
-- gates on `accepted`.

ALTER TABLE relays DROP CONSTRAINT relays_state_check;
ALTER TABLE relays ADD CONSTRAINT relays_state_check
    CHECK (state IN ('pending', 'requested', 'accepted', 'rejected'));
