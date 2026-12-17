-- Remote actors are reachable under several URI forms: the canonical
-- AP id (`/users/X`) and the profile URL (`/@X`), which Mastodon-family
-- servers both serve the actor document from. A row minted through the
-- alias form (a mention href, a stub insert) duplicates the canonical
-- row and, having lost the `(username, domain)` race, lives under a
-- disambiguated name (`X.2`, `X.alias`) while refresh sweeps keep it
-- populated — visible as duplicate directory/search results.
--
-- Merge every alias-keyed row into the canonical row it duplicates:
-- repoint the references such rows carry, delete them, and let the
-- canonical rows reclaim the plain names the duplicates were holding.
-- Keep the table list in sync with
-- `activitypub::storage::merge_alias_actor_row`.
--
-- Pair detection: a phantom is a row whose actor_id equals another
-- same-domain row's url. When several rows share that url, the
-- canonical-keyed one (actor_id <> url) wins, then the oldest.

-- The DELETE of each alias row cascades or nulls through the columns
-- below, once per deleted row. None of them is indexed, and an
-- unindexed scan of remote_network_edges (55M rows) costs about a
-- minute, so index them before any delete runs. The indexes also make
-- ordinary remote account deletion cheap.
SET LOCAL maintenance_work_mem = '1GB';

CREATE INDEX IF NOT EXISTS ix_remote_network_edges_member
    ON remote_network_edges (member_account_id);

CREATE INDEX IF NOT EXISTS ix_accounts_moved_to_account
    ON accounts (moved_to_account_id)
    WHERE moved_to_account_id IS NOT NULL;

CREATE INDEX IF NOT EXISTS ix_statuses_in_reply_to_account
    ON statuses (in_reply_to_account_id)
    WHERE in_reply_to_account_id IS NOT NULL;

CREATE INDEX IF NOT EXISTS ix_accounts_url
    ON accounts (url)
    WHERE domain IS NOT NULL;

-- A canonical candidate that is itself an alias of another row is
-- skipped, so a chain of aliases merges into a row that is not deleted
-- by the same run.
CREATE TEMP TABLE dedupe_pairs ON COMMIT DROP AS
SELECT DISTINCT ON (a2.id)
       a2.id AS alias_id, a1.id AS canon_id
FROM accounts a1
JOIN accounts a2
  ON a2.domain = a1.domain
 AND a2.actor_id = a1.url
 AND a1.id <> a2.id
WHERE NOT EXISTS (
    SELECT 1 FROM accounts x
     WHERE x.domain = a1.domain
       AND x.url = a1.actor_id
       AND x.id <> a1.id)
ORDER BY a2.id, (a1.actor_id = a1.url), a1.id;

-- Unique-keyed tables: drop rows that would collide with the
-- canonical twin's row, then repoint the rest.
DELETE FROM status_mentions m
  USING dedupe_pairs p, status_mentions c
 WHERE m.account_id = p.alias_id
   AND c.status_id = m.status_id
   AND c.account_id = p.canon_id;

UPDATE status_mentions m
   SET account_id = p.canon_id
  FROM dedupe_pairs p
 WHERE m.account_id = p.alias_id;

DELETE FROM favourites m
  USING dedupe_pairs p, favourites c
 WHERE m.account_id = p.alias_id
   AND c.status_id = m.status_id
   AND c.account_id = p.canon_id;

UPDATE favourites f
   SET account_id = p.canon_id
  FROM dedupe_pairs p
 WHERE f.account_id = p.alias_id;

DELETE FROM status_pins m
  USING dedupe_pairs p, status_pins c
 WHERE m.account_id = p.alias_id
   AND c.status_id = m.status_id
   AND c.account_id = p.canon_id;

UPDATE status_pins s
   SET account_id = p.canon_id
  FROM dedupe_pairs p
 WHERE s.account_id = p.alias_id;

DELETE FROM remote_network_syncs m
  USING dedupe_pairs p, remote_network_syncs c
 WHERE m.account_id = p.alias_id
   AND c.direction = m.direction
   AND c.account_id = p.canon_id;

UPDATE remote_network_syncs s
   SET account_id = p.canon_id
  FROM dedupe_pairs p
 WHERE s.account_id = p.alias_id;

DELETE FROM remote_network_edges m
  USING dedupe_pairs p, remote_network_edges c
 WHERE m.member_account_id = p.alias_id
   AND c.account_id = m.account_id
   AND c.direction = m.direction
   AND c.member_account_id = p.canon_id;

UPDATE remote_network_edges e
   SET member_account_id = p.canon_id
  FROM dedupe_pairs p
 WHERE e.member_account_id = p.alias_id;

DELETE FROM remote_network_edges m
  USING dedupe_pairs p, remote_network_edges c
 WHERE m.account_id = p.alias_id
   AND c.member_account_id = m.member_account_id
   AND c.direction = m.direction
   AND c.account_id = p.canon_id;

UPDATE remote_network_edges e
   SET account_id = p.canon_id
  FROM dedupe_pairs p
 WHERE e.account_id = p.alias_id;

DELETE FROM follow_requests m
  USING dedupe_pairs p, follow_requests c
 WHERE m.target_account_id = p.alias_id
   AND c.account_id = m.account_id
   AND c.target_account_id = p.canon_id;

UPDATE follow_requests f
   SET target_account_id = p.canon_id
  FROM dedupe_pairs p
 WHERE f.target_account_id = p.alias_id;

-- Constraint-free references update in place.
UPDATE statuses s
   SET account_id = p.canon_id
  FROM dedupe_pairs p
 WHERE s.account_id = p.alias_id;

UPDATE statuses s
   SET in_reply_to_account_id = p.canon_id
  FROM dedupe_pairs p
 WHERE s.in_reply_to_account_id = p.alias_id;

UPDATE media_attachments m
   SET account_id = p.canon_id
  FROM dedupe_pairs p
 WHERE m.account_id = p.alias_id;

UPDATE notifications n
   SET from_account_id = p.canon_id
  FROM dedupe_pairs p
 WHERE n.from_account_id = p.alias_id;

UPDATE private_history_messages h
   SET sender_account_id = p.canon_id
  FROM dedupe_pairs p
 WHERE h.sender_account_id = p.alias_id;

-- Anything not repointed above cascades away with the row.
DELETE FROM accounts a
  USING dedupe_pairs p
 WHERE a.id = p.alias_id;

-- The duplicates often held the plain username (the canonical row was
-- the one disambiguated). Reclaim it: the document's
-- `preferredUsername` is the actor's real name, applied only when no
-- other row on the domain holds it — the same guarded rename the
-- ingest upsert performs.
UPDATE accounts a
   SET username = left(a.actor_data->>'preferredUsername', 200),
       updated_at = now()
  FROM dedupe_pairs p
 WHERE a.id = p.canon_id
   AND a.actor_data->>'preferredUsername' IS NOT NULL
   AND a.username IS DISTINCT FROM left(a.actor_data->>'preferredUsername', 200)
   AND NOT EXISTS (
       SELECT 1 FROM accounts o
        WHERE o.id <> a.id
          AND lower(o.username) = lower(left(a.actor_data->>'preferredUsername', 200))
          AND lower(COALESCE(o.domain, '')) = lower(COALESCE(a.domain, '')));
