# Interactions

Social interactions on statuses — favourites, boosts, bookmarks,
quotes, custom emoji reactions and pins — plus the matching
ActivityPub activities.

## Storage

Boosts are `statuses` rows with `reblog_of_id` set (Mastodon
semantics); the boost row's `uri` *is* the Announce activity id.
`uix_statuses_reblog` enforces at most one *live* boost per
(booster, target) — tombstones are excluded, so an unreblog
followed by a re-boost mints a fresh row (fresh id and Announce
uri) instead of resurrecting a dead one.
Quotes use `quote_of_id` (+ `quotes_count`) with a `quote_uri`
fallback for remote targets not materialized yet. Quote consent is
account- and post-scoped: `accounts.quote_policy` stores the default
(`anyone` unless changed), `statuses.quote_policy` stores the concrete
policy chosen when a local post is authored or edited, and
`quote_revocations` stores tombstones for revoked authorizations so a
redelivered request cannot resurrect them. Pending targets
are resolved *actively*: ingest (and reads of a still-pending status)
enqueue a `RemoteStatusFetch` job that signed-GETs the URI and
materializes the object through the same pipeline as an inbound
`Create`, honoring `domain_blocks` and the search resolver's
same-origin trust rule; the stored `quote_uri` is then back-filled to
`quote_of_id` and `quotes_count` bumps. The job is deduped per URI by
a Redis marker — repeat ingests and re-reads don't pile up fetches.
`favourites.activity_uri` and
`emoji_reactions.activity_uri` record the sent activity id so
`Undo(*)` rebuilds the inner activity from the `activities` ledger
(with a deterministic rebuild fallback).

## Endpoints

- `POST /api/v1/statuses/{id}/favourite|unfavourite`,
  `GET /api/v1/favourites`, `GET …/favourited_by`
- `POST /api/v1/statuses/{id}/reblog|unreblog`,
  `GET …/reblogged_by` — `public|unlisted` targets only (422
  otherwise); optional `visibility` param (`public|unlisted`,
  accepted in the body or query string).
  For remote statuses, `favourited_by`/`reblogged_by` proxy the
  remainder of the origin's `likes`/`shares` collection page-by-page
  once local rows under-fill (Redis-cached pages, account stubs — no
  per-like rows are written).
- `POST /api/v1/statuses/{id}/bookmark|unbookmark`,
  `GET /api/v1/bookmarks` — silent: no AP, no notification.
- `GET /api/v1/statuses/{id}/quotes` — posts quoting the target,
  newest first; each row is filtered through `can_see` for the
  viewer (anonymous viewers see the public subset).
- `POST /api/v1/statuses` with `quote_id` — appends the Pleroma `RE:`
  link to the rendered HTML, stamps all FEP-0449 quote fields on the
  object and sends a FEP-044f `QuoteRequest` to remote quoted authors
  (never blocking on the answer). When the quoted author accepts, the
  `QuoteAuthorization` URI is stored on the status and an `Update`
  carrying `quoteAuthorization` is published so Mastodon-family
  instances can leave the quote pending.
- `quote_policy` on status create/edit — the per-post FEP-044f consent
  policy (`anyone`, `followers`, `local`, `mentioned` or `nobody`). A
  policy-only edit is a valid partial edit and re-publishes the object
  `Update` because the advertised `interactionPolicy` changed. The
  status entity exposes both `yonder.quote_policy` and
  `yonder.effective_quote_policy`.
- `GET /api/v1/yonder/quote_authorizations` and
  `POST /api/v1/yonder/quote_authorizations/revoke` — list and revoke
  the stamps issued by the caller. Revocation applies to every stored
  stamp for the same quoting/quoted pair (pre-deterministic ids and
  redeliveries can duplicate them) and queues the FEP-044f `Delete`
  through the durable federation ledger. When the quote post is not
  materialized locally, the original inbound `QuoteRequest` is used to
  recover its author/audience before falling back to a signed remote
  object fetch.
- `PUT|POST /api/v1/pleroma/statuses/{id}/reactions/{emoji}`,
  `DELETE` same, `GET …/reactions` — unicode emoji or `:shortcode:`
  resolved through `custom_emojis` (unknown → 422).
- `POST /api/v1/statuses/{id}/pin|unpin` — own non-`direct` statuses,
  capped by `content.max_pinned_posts`; reflected in
  `/ap/users/{u}/collections/featured` (public/unlisted pins only).
  Inbound, `RemoteActorFetch` syncs each actor's `featured`
  collection into `status_pins` in collection order (a remote unpin
  propagates on refresh); items we haven't materialized park in
  `remote_pin_refs` and back-fill once their `RemoteStatusFetch`
  lands, so remote pinned posts surface on profiles like local ones.

List endpoints paginate with `max_id`/`min_id`/`limit` + `Link`
headers (`http::paginate`).

## Inbound

`interactions::inbound` runs in the `on_activity` hook (after
signature verification, before pubby's dispatch):

| Activity | Effect | Disposition |
|---|---|---|
| `Like` / `Announce` | normalized rows + counters | `PassThrough` (pubby keeps its `interactions` bookkeeping + `on_interaction_received` fan-out) |
| `Undo(Like/Announce)` | row removal + counter decrement | `PassThrough` |
| `EmojiReact` / `Undo(EmojiReact)` | `emoji_reactions` rows | `Handled` (pubby ignores the type) |
| `Accept(QuoteRequest)` | `QuoteAuthorization` recorded; matching local quote enqueues the approval stamp + `Update` | `Handled` |

Inbound `QuoteRequest`s are decided inside pubby's `quote_policy`
hook rather than this table: `anyone` approves, `followers` requires a
follower of the quoted author, `local` requires an actor on the same instance authority,
`mentioned` requires a mention in the quoted post, and `nobody`
rejects. The author always approves their own request; resolution or
database failures fail closed. The same matrix is enforced
synchronously on the C2S path for **local** quote targets
(`interactions::quote::ensure_c2s_policy`): a local quote never takes
the federated `QuoteRequest` round-trip, so without it the policy hook
would never run. Remote targets stay best-effort — the outbound
`QuoteRequest` is answered by the remote author's server. Pubby's `on_quote_rejected` and
`on_quote_revoked` callbacks remove matching local stamps and enqueue
the stamp-removal `Update` only when the responder is the quoted
author itself. When the revoked quote post is local, the inbound
`Delete(QuoteAuthorization)` is also forwarded verbatim to the remote
followers and mentioned actors that plausibly received the quote (the
revoking actor excluded); the delivery ledger's signer override makes
the local quote author sign those forwarded copies.

Guards: only *local* statuses are touched; actors blocked by the
target's author drop silently. `Undo` arms inspect the inner type —
`Undo(Follow)` and friends stay with pubby.

## Notification events

Interactions *emit events*, never write `notifications` rows: local
actions enqueue `NotificationFanout` with
`{type, from_account_id, status_id, account_id}` plus an optional
`target_account_id` for contextual targets such as moderated groups
(suppressed for self-interactions, remote recipients and blocked actors);
inbound
Like/Announce/quote Creates flow through pubby's
`on_interaction_received`; `EmojiReact` enqueues the same payload
explicitly. Epic 16 owns the job. Bookmarks emit nothing.

## Entity additions

`reblogged`/`favourited`/`bookmarked`/`pinned` viewer flags, `reblog`
nesting (boost rows render the original, one level), `quote_id` +
`quote: {state, quoted_status}` (Mastodon 4.4),
`quote_approval` (the Mastodon-4.5 summary: `automatic`/`manual`
policy lists in Mastodon's vocabulary — Yonder's `local`/`mentioned`
map to `unsupported_policy` — plus the viewer-relative
`current_user` of `automatic`/`denied` on local statuses and
`unknown` on remote ones, where the outbound `QuoteRequest` decides),
`yonder.quote_policy`/`yonder.effective_quote_policy`, and
`pleroma.emoji_reactions` (`{name, count, me, url}`).
