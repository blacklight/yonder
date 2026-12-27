-- Restore the manual-accept state machine. Rows in `requested` have a
-- Follow in flight; map them back to `pending` so the old constraint
-- accepts them.

UPDATE relays SET state = 'pending' WHERE state = 'requested';

ALTER TABLE relays DROP CONSTRAINT relays_state_check;
ALTER TABLE relays ADD CONSTRAINT relays_state_check
    CHECK (state IN ('pending', 'accepted', 'rejected'));
