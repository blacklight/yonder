# Social graph

Follows, follow requests, blocks, mutes, per-user domain blocks,
lists, private notes, subscribe-on-post and follower/following
counters — the Mastodon-compatible relationship layer.

## Data model

All tables come from migration `0004`; `0016` adds behavior only:

- `follows` — accepted follows. `show_reblogs` (hide-boosts) and
  `notify` (notify-on-post) reconcile on re-follow.
- `follow_requests` — pending requests (locked local accounts, or
  outbound remote follows awaiting `Accept`). `activity` keeps the raw
  `Follow` for pubby's `Accept`/`Reject` helpers.
- `blocks`, `mutes` (`hide_notifications`, `expires_at`),
  `account_domain_blocks`, `subscriptions`, `account_notes`,
  `lists` + `list_accounts`.

## Counters

`accounts.followers_count`/`following_count` for **local** accounts are
owned by the `follows` triggers in `0016` — every writer (REST,
pubby's storage adapter for inbound Follow/Undo, imports, cascaded
deletes) stays correct with no app code. The migration backfills a
one-shot recount; `social::counters::recount` is the repair tool.

Remote accounts' counts come from their actor documents:
`upsert_remote_account` maps `followersCount`/`followingCount`/
`statusesCount` on every fetch (best-effort).

## Federation

- Outbound follows are real AP: `Follow` through `delivery::publish`,
  `Undo(Follow)` on unfollow. Remote `Accept`/`Reject` settle via
  pubby's `on_follow_response` (with a shared-inbox fallback in
  `interactions::inbound`).
- An unanswered outbound remote `Follow` is retransmitted after two
  minutes with a fresh activity id, then every two minutes up to five
  total wire sends. The self-chaining `outbound_follow_retry` job is
  conditional on the pending row's current activity id, so `Accept`,
  `Reject`, unfollow or a user re-follow stops the chain. Retry ids are
  deterministic per chain link; duplicate or retried jobs converge
  through the delivery ledger instead of posting twice. This covers
  first-contact federation loss (Lemmy initializes new-instance
  federation cursors after already-queued activities). Worker startup
  also scans still-pending remote rows, recovering rows that predate
  the mechanism or whose delayed chain was lost; payload dedupe keeps
  live chains singular. Locked **local** follow requests never use this
  path. Withdrawing a pending remote follow terminally cancels its
  still-queued `Follow` deliveries before publishing `Undo{Follow}`, so
  a slow copy or retransmission cannot resurrect the withdrawal.
- Inbound `Follow` is pubby-native (auto-accept, or stored request for
  locked accounts). The `on_activity` hook enqueues a delayed
  `FollowEvent` job that reads which row landed and emits `follow` or
  `follow_request` — the hook runs before pubby stores, so the event
  can't be decided inline. When the target is a local Group actor the
  event fans out to its live local owner/moderators as the Yonder
  extension types `group_follow`/`group_follow_request`, with the group
  in the notification entity's `target`; the fan-out job revalidates
  that the recipient still moderates that group. Dedupe includes the
  target, so one requester following two groups moderated by the same
  person produces one notification per group.
- `Block`/`Undo(Block)` are hand-built (pubby has no builder) and
  published to remote targets. An inbound `Block` severs the
  relationship between the blocked local account and the remote
  blocker in both directions (follows and pending requests).
- Authorize/reject of remote follow requests runs through
  `pubby_sdk::follows::{accept,reject}_follow_request`; the
  `DeliverFn` wrapper stores the `Accept`/`Reject` in `activities`
  before the delivery ledger enqueues it (the ledger only delivers
  stored activities).

## Semantics

- `admin.unfollow_blocked` (default true): blocking deletes `follows`
  and `follow_requests` in both directions.
- `admin.blockers_visible` (default false): when off, `blocked_by` is
  masked in Relationship entities so a blocked user doesn't learn who
  blocked them.
- Blocks forbid follows in both directions (checked in
  `relationships::follow`); mute-with-`duration` sets `expires_at`,
  expired mutes stop matching at read time.
- Notes are private by construction: joined only into the *author's*
  Relationship render.
- `hide_network` (Mastodon `hide_collections`) empties public
  followers/following lists for non-owner viewers.
- Remote accounts' followers/following listings are synced
  best-effort from the remote `followers`/`following` collections on
  first read and hourly thereafter (`remote_network_edges` /
  `remote_network_syncs`, migrations 0025-0026). The sync walks `next`
  page links up to a 400-member cap, so deeper pages paginate locally.
  Members materialize as `accounts` rows — the first page's worth
  inline (bounded concurrency), the rest as stubs enriched by
  `RemoteActorFetch` jobs (a bounded subset; deeper stubs enrich
  lazily on profile reads). Local `follows` edges the remote list
  omits are appended; when the remote collection can't be fetched the
  listing falls back to those local rows. A failed sync backdates its
  marker to retry after ~5 minutes rather than a full TTL.
- Remote counters live on their own cadence: actor documents carry no
  `*Count` fields on Mastodon-style servers, so `followers_count` and
  `following_count` come from the listing sync's `totalItems`, while
  `RemoteActorFetch` (enqueued on stale profile reads — gated by the
  `counters` sync marker, not just `actor_cache` freshness) also reads
  the `outbox` collection's `totalItems` into `statuses_count`.

## Yonder extension

`POST/DELETE /api/v1/accounts/{id}/subscribe` — subscribe to an
account's posts without following (`subscriptions` table). Exposed as
`subscribing` on the Relationship entity. Mastodon clients use
`follow {notify: true}` instead (`notifying`); epic 16's `status`
fanout reads both.

## Endpoints

| Method | Path | Scope |
|---|---|---|
| POST/DELETE | `/api/v1/accounts/{id}/follow` `/unfollow` | `write:follows` |
| POST | `/api/v1/follows` (deprecated, `uri`) | `write:follows` |
| GET | `/api/v1/accounts/relationships?id[]=` | `read:follows` |
| GET | `/api/v1/accounts/{id}/followers` `/following` | public |
| POST | `/api/v1/accounts/{id}/note` (`comment`) | `write:accounts` |
| POST/DELETE | `/api/v1/accounts/{id}/subscribe` | `write:follows` |
| GET | `/api/v1/follow_requests`; POST `/{id}/authorize` `/{id}/reject` | `read/write:follows` |
| POST/DELETE | `/api/v1/accounts/{id}/block` `/mute` | `write:blocks`/`write:mutes` |
| GET | `/api/v1/blocks` `/mutes` | `read:blocks`/`read:mutes` |
| GET/POST/DELETE | `/api/v1/domain_blocks` (`domain`) | `read/write:blocks` |
| GET/POST | `/api/v1/lists`; GET/PUT/DELETE `/{id}` | `read/write:lists` |
| GET/POST/DELETE | `/api/v1/lists/{id}/accounts` (`account_ids[]`) | `read/write:lists` |
| GET | `/api/v1/accounts/{id}/lists` | `read:lists` |

Writes carry the `relation` rate-limit bucket; list endpoints are
`max_id`/`since_id`/`limit` + `Link`-header paginated.

The SPA exposes the three per-user lists under **Settings →
Moderation** (`/settings/moderation`) — muted users, blocked users
and blocked instances, with unmute/unblock actions and a "block an
instance" form.
