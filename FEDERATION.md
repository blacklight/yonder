# Federation

Yonder is an ActivityPub server (Mastodon-compatible API surface,
pubby-based actor/document serving). This file records what Yonder
federates, which FEPs it implements, and the event-specific
interoperability notes (FEP-8a8e).

## Implemented specifications

| Spec | Support |
|---|---|
| ActivityPub / ActivityStreams 2.0 | actors, objects, inbox/outbox, `Follow`/`Accept`/`Undo`, `Create`/`Update`/`Delete`/`Announce`, `Like`/`EmojiReaction` |
| WebFinger + HTTP Signatures (draft-cavage) | full, incl. Ed25519 key advertisement |
| Mastodon API | statuses, timelines, notifications, media, polls, follows, blocks/mutes, reports, markers, filters, push |
| FEP-0449 (quote controls) | quotes with consent |
| FEP-044f (QuoteRequest) | outbound quote requests |
| FEP-8a8e (FEP for Events) | implemented; live interop pending — see below |
| FEP-400e (collection consent) | `canCollect` advertisement, enforcement and withdrawal — see Collections below |
| Webmention | incoming verification + outgoing notifications |
| NodeInfo 2.0/2.1 | yes |


## Threadiverse groups

Yonder implements the Lemmy/Friendica-style group model with `Group`
actors. Local groups are provisioned as actor documents with
`attributedTo` pointing at their moderators collection,
`manuallyApprovesFollowers` reflecting the locked state, and web URLs
under `/c/{name}`.

### Outbound

- A top-level post targeting a group is a `Page` for Lemmy/PieFed/Mbin
  and other Threadiverse targets, or a titled `Note` for
  Friendica/unknown software. It carries `name`, the community in
  `audience`, and the community in `to`/`cc` according to visibility.
  Replies in group threads stay `Note`s and inherit the community
  audience/addressing.
- Posts accepted by a local group are amplified as
  `Announce{Create{object}}` signed by the group. Public posts use the
  Lemmy-shaped audience (`to: [group, Public]`, `cc: [group
  followers]`); private-community posts address the group followers
  collection instead of `Public`. Like Lemmy, a second compatibility
  Announce carrying the bare content object (`Announce{object}`) is
  sent under a distinct activity id so Mastodon-family servers that
  resolve `Announce.object` by id can dereference the post directly.
  Author `Update`/`Delete` activities
  are re-announced by the local group, and the group's local boost row
  is tombstoned on deletes.
- Mastodon renders a converted `Page` as its title, its `summary` and a
  link, and drops `content`. Mastodon also re-fetches a boosted object by
  URI rather than trusting the embedded copy in an `Announce`, so the
  canonical group `Page` carries the full rendered body in `summary`,
  after the content warning as a paragraph. Articles do the same, after
  their content warning and lede, and events carry the full description
  in their generated `summary`. Lemmy's `Page` has no `summary` field and
  ignores it.
- Deliveries to hosts whose NodeInfo `software.name` is Mastodon-family
  (`federation.mastodon_note_software`: `mastodon`, `fedibird`,
  `hometown`, `catodon`, `ecko`) carry a delivery-time `Note` variant of
  eligible objects (`Page`/`Article`/`Event` with a non-empty body) with
  the title folded into the content. The variant drops `summary`, because
  Mastodon treats a `Note`'s summary as a content warning. Mastodon fetches
  the object of an `Announce` by URI unless it already has the status, so
  the variant only changes what Mastodon renders for direct `Create`
  deliveries; boosts render the canonical full body. The object URL keeps
  serving the canonical document, and Lemmy/PieFed/Mbin/Friendica/unknown
  hosts receive it as-is.
- Remote authors posting directly to a local group are admitted only
  when the group is unlocked or they are approved followers, and when
  its posting policy allows them. Policy failures are answered with
  `Reject{Create}` signed by the group. A top-level post is a
  submission only when it addresses the group authoritatively — in
  `audience`, or in `to` (the Lemmy/Friendica form); a `cc`-only
  reference is a Mastodon-style passing mention, not a submission.
  Direct messages and passing mention-like replies are not submissions.
- Replies map into a community only through verified thread
  membership: the thread root must carry a `local`/`announce` association
  and the ancestor chain must be complete. An explicit community choice
  contradicting the thread's verified community (or made on a thread
  with no verified community) is rejected with a validation error rather
  than silently dropped. A bare community mention on a reply never
  targets the community — it stays a plain mention, and targeting input
  on replies is the explicit community picker or nothing. One
  consequence: a local author's own post into a *remote* community
  starts as an unverified `audience` claim, so its thread cannot take
  community-context replies until the community echoes it back with an
  Announce.

### Inbound trust rules

A group `Announce` is **not** trusted as a plain boost of embedded
JSON:

1. Content objects are trusted inline only when the announcing group
   and the object share an origin. Otherwise the embedded bytes and
   Create envelope are discarded and the object id is refetched from
   its origin with a signed, bounded, SSRF-guarded GET. If the origin
   cannot be reached, nothing materializes. Deletion is sticky: an
   Announce naming a tombstoned object is dropped before any fetch or
   rewrite — including an `Announce{Update}` — so a removed post is
   never re-materialized or rewritten by a group.
2. Even after that decision, the object id and `attributedTo` author
   must share an origin, and the inner author's domain/account must not
   be suspended. A remote group cannot materialize or rewrite a local
   author identity. An already-materialized object may still be
   associated/boosted because its stored ownership is already verified;
   the embedded copy is not re-ingested, and because that copy is the
   announcing group's, its `to`/`cc` are not evidence of the author's
   addressing — a brand-new association starts with the
   private-community bit closed, and only a fresh author-signed ingest
   reopens it.
3. `Like`, `Dislike`, `Undo`, `Update`, `Delete`, `Block`,
   collection-management, moderation and unknown activities wrapped in
   an Announce are never reattributed to their inner actor and never
   produce content or boost rows. Votes only mark remote counters
   stale. `Update`/`Delete` apply only when the inner actor owns the
   stored object. A cross-origin Delete also requires a verified
   association between the target and the announcing group, plus
   explicit deletion proof from the origin: HTTP `410 Gone` or a
   canonical `Tombstone` document fetched without crossing to another
   origin. HTTP `404` and network failures are not deletion evidence
   because they can mean the object is hidden from this instance or
   temporarily unavailable.
4. `status_groups.source` records how a group association was proven:
   `local` for a post accepted by a local group, `announce` for the
   group's own signed amplification, and `audience` for an author claim
   alone. Only `local`/`announce` widen group-follower fan-out or
   private-community visibility; `audience` never does. If an object
   names several communities, the verified announcing community wins the
   single association slot when it is present in the object's own
   audience/addressing. A community does not amplify a remote object
   whose stored association already belongs to a different community.
5. Replays are idempotent. A live duplicate Announce is ignored, while
   a replay of an Announce id whose boost was tombstoned by
   `Undo{Announce}` does not resurrect the boost. A new Announce id can
   create a fresh boost for the same object. Locally stored group
   activity documents are immutable under their ActivityPub id, so a
   replay with altered embedded bytes cannot rewrite an activity that
   may already have been delivered.
6. Once the announcer is verified as a Group, the Announce never falls
   through to the ordinary boost path: an unfetchable, undetectable or
   unattributable payload is dropped instead of becoming a boost under
   the group's identity. Independently, the ordinary boost path only
   accepts world-readable (`public`/`unlisted`) targets and stores the
   target's visibility, so no remote Announce — group or person — can
   produce a boost of a followers-only or instance-local post.

Private-community posts are recognized when the group's stored
`followers` collection URL (read from its actor document, never
synthesized for remote groups) appears in the content object's `to` or
`cc`. The redistribution envelope of an Announce is never evidence: not
by itself, and not on an already-materialized object whose embedded
copy the announcing group controls. Authoritative author
`Create`/`Update` documents replace this write-time bit; Announce
bookkeeping does not reopen it after the collection is removed.
Private-community posts are visible to local
followers of the verified group through the same visibility predicate on
home, thread context, notifications, search and direct reads. That
grant ends when the group account is deleted or suspended; deleted or
suspended groups also do not fan out new group posts to their followers.

A verified group redistribution is also a delivery signal for Yonder's
local thread subscriptions: when it newly materializes a reply, local
users explicitly subscribed to that thread may receive a `status`
notification even if the object was published long ago. This never
widens visibility — subscriber, block, mute and audience checks still
apply — and redistribution never triggers author-inbox-only mention
notifications or ancestor-path fetching.

### Resolving remote communities

`!name@domain` (in search or in a mention) is explicit community
intent. Resolution first queries WebFinger for `acct:!name@domain` —
the form Lemmy/PieFed use to disambiguate a community from a
same-named user — then falls back to `acct:name@domain`. On **both**
resources only a `rel=self` link whose `properties` type is `Group` is
ever bound: an unmarked link is indistinguishable from the same-named
user, so community intent fails closed rather than risking a binding
to a person. This is safe in practice because Lemmy has marked every
`rel=self` link with its actor type since early 2023, and PieFed
follows the same convention. Communities on hosts that emit
no type marker are unreachable through `!` resolution; their canonical
URLs still resolve through ordinary URL lookup. Plain `@name@domain`
lookups are unaffected and keep the document-order selection. The type
marker was added to Lemmy in
[LemmyNet/lemmy#2746](https://github.com/LemmyNet/lemmy/pull/2746)
(commit
[`0db3fc0`](https://github.com/LemmyNet/lemmy/commit/0db3fc0b2da1850017092d2d8cec4a97f9ada9f8),
February 2023), resolving
[LemmyNet/lemmy#2037](https://github.com/LemmyNet/lemmy/issues/2037).

When a remote host serves a user and a community under the same acct,
the first materialized actor keeps `name@domain`. The colliding actor
is still stored under its canonical actor URL, but with a deterministic
disambiguated username such as `name.2`; that disambiguated handle is
the handle clients see. Group-aware WebFinger resolution can still find
the community from `!name@domain`, but cached handle lookups match the
stored username, so `!name@domain` does not bind the cached row directly
and re-runs WebFinger before binding the canonical actor URL. This is
the deliberate remote-collision default until the open Q7 policy is
decided; it never makes the second actor answer the bare `@name@domain`
acct.

A community mention written with the instance's own host —
`!name@<this-instance>` — folds into the local namespace. It resolves
and targets the local `name` community rather than a remote row with
`domain=<self>`.

### Mastodon compatibility notes

For Mastodon-family servers (and other non-group-aware ActivityPub
implementations) the group model degrades to the account model: the
group is a profile, a top-level group post is a status with no parent,
and a group reply is a reply to its parent status. Group output is
entirely `Announce` redistribution — the group actor never authors
content itself — with two consequences worth knowing:

- **Home timeline delivery works.** Mastodon home timelines include
  boosts from followed accounts, so a Mastodon user following a Yonder
  group sees group posts as ordinary boosted statuses attributed to
  their original authors.
- **Bell subscriptions never fire.** Mastodon's "notify me when this
  account posts" subscription only triggers for original posts — never
  for boosts or replies. This is enforced in
  [`FeedInsertWorker#notify?`](https://github.com/mastodon/mastodon/blob/main/app/workers/feed_insert_worker.rb),
  which returns early when the status is a reblog or a reply to someone
  other than the author (user-facing writeup:
  [Fedi.Tips](https://fedi.tips/how-to-be-notified-when-someone-posts-on-mastodon/)).
  Since a group profile's output is boosts-only, a bell subscription on
  it produces no notifications at all. This is inherent to the
  group-as-profile mapping: Lemmy communities are also pure-announcer
  profiles, so they are expected to expose the same behaviour. It cannot
  be fixed at the protocol level without breaking author attribution;
  it is documented rather than worked around.
- **Blocking/muting/reports are account-shaped** and behave exactly as
  they do for any other profile.

## Collections

Yonder federates user-curated collections of posts (the feature is
gated by `collections.enabled`, default off). Everything below only
applies when the gate is on; when it is off the API and the AP routes
are 404 and inbound collection activities fall back to the generic
unhandled-interaction recording.

### Document shape and namespace

A collection is served as an `OrderedCollection` at
`/ap/users/{username}/collections/{id}` with `attributedTo`, `name`,
`summary`, `sensitive`, `published`, `updated`, `totalItems`,
`curation` (only `closed` in v1) and `first`/`last` page links. Pages
(`?page=N`, 20 items) are `OrderedCollectionPage` documents whose
`orderedItems` are status URI strings — never embedded objects — so
receivers always dereference posts from their origin. Lifecycle
`Create`/`Update` activities additionally embed up to 200 item URIs as
inline `orderedItems`; that bounded copy is the replication artifact
for rate-limited add bursts, while ordinary HTTP dereferencing remains
paged.

Collection ids are snowflakes for collections created after migration
`0077`. Collections that existed before it keep their sequential ids,
which stay enumerable. They are not re-keyed automatically: the id is
part of the document URI that remote servers have already cached and
referenced, so re-keying breaks those references. Re-keying an existing
collection needs an explicit decision and a redirect plan.

Extension terms
live in the `https://w3id.org/yonder/ns#` namespace (prefix `yonder`):
`curation`, `collectionVisibility`, `collections` and
`sourceCollections`. The actor document advertises
`collections` — an `OrderedCollection` index of the owner's `public`
collection ids — and its collection consent policy (see `canCollect`
below). A Yonder instance consumes that advertisement for discovery:
rendering a remote profile fetches the index (signed), caches each
listed document through the same ingest path as pull subscribe, and
serves the visible cached rows on the profile's Collections tab. The
index is refetched at most once per hour; an incomplete refresh (a
fetch failure, or more than five stale documents in one view) is
retried after five minutes, and a profile view refreshes at most five
documents, so anonymous profile views cannot drive unbounded outbound
requests. Origins the instance suspends or does not federate with
(including allowlist misses) are never contacted, and suspended owners
are hidden. An unreachable or non-Yonder origin yields an empty tab
rather than an error. Collections are also searchable:
`type=collections` (and untyped text search) matches local
`title`/`description` and cached remote `title`/`summary` under the
same visibility rules as the collections API — the recorded hint for
remote rows, plus the owner's state, suspended domains and the
federation allowlist. Only collections this instance has already seen
(profile discovery, a subscription or a push) are searchable.

Serving rules: `public` collections are anonymous-readable (or
signed-fetch when `federation.authorized_fetch` is on);
`followers_only` collections require a verified HTTP signature whose
signer is an accepted follower of the owner or a Tier-A subscriber —
any other signer, including a remote instance actor, gets 404;
`local` and `private` collections are always 404 on the AP route.
Remote signers are never shown `followers_only`/`private`/`direct`
items: they are filtered out of both `orderedItems` and `totalItems`.

### `Add`/`Remove` outbound and the delivery ledger

Adding a post to a federated (`public`/`followers_only`) collection
sends `Add{actor: owner, object: status URI, target: collection id}`
to the owner's remote follower inboxes plus the accepted Tier-A
subscriber inboxes, deduplicated by shared inbox. Only
`public`/`unlisted` posts are pushed — anything else goes to no remote
recipient because receivers could not dereference it. The post
author's inbox is added when the author is remote and in the
collection's audience. Every recipient inbox is recorded in a delivery
ledger whether or not the activity is sent, and `Remove` (same shape)
goes to exactly the ledger inboxes of that item, after which those
rows are cleared. `Add` is rate-limited: beyond 10 distinct posts per
collection per minute the burst is folded into one debounced `Update`
of the collection document 60 seconds later (ledger rows are still
recorded, so a later narrowing is exact). That document carries the
bounded inline item list described above, so Yonder receivers can
materialize folded adds without needing to re-fetch a possibly
followers-only document. `Remove` is never rate-limited.

### Receive rules

Inbound `Add`/`Remove` are only routed to the collection pipeline
when the target is a known remote collection owned by the signer, or —
for `Remove` — a local collection URL (the author-withdrawal path: the
post's author may withdraw their post from someone else's collection,
and only the author's `Remove` is honoured). Everything else,
including `Add`s from non-owners or for unknown collections, falls
through to the unhandled-interaction recording. Routed activities are
processed asynchronously in a job, never inline in the inbox handler.

### Lifecycle activities

`Create`/`Update`/`Delete` of the collection document are sent to the
same recipient set. `Create` is emitted the first time a collection
reaches a federated visibility (and sets `published`); later
transitions are `Update`s. `to` is the Public URI only for `public`
collections, otherwise the owner's followers collection. `Delete`
additionally goes to every ledger inbox and clears the ledger.
Widening a collection never re-`Add`s existing items — peers learn
them from the document; narrowing to `private`/`local` sends `Remove`
for every ledger item, and narrowing `public` → `followers_only` sends
`Remove` only to the ledger inboxes no longer in the audience. A post
that is tombstoned or becomes too narrow for a collection is removed
from it with the same ledger-exact `Remove`.

### Follow tiers

Two subscription transports federate:

- **Tier A (`yonder`)** — a `Follow` whose object is the collection
  document itself. Remote follows are accepted (`Accept`) for `public`
  and `followers_only` collections without requiring a follow of the
  owner actor; `local`/`private` collections, suspended actors and
  blocked owner/signer pairs are answered with `Reject`. `Undo` of the
  follow removes the subscription, and a block in either direction
  severs existing collection subscriptions in both directions.
  Outbound Tier-A follows settle when the remote `Accept` arrives.
- **Tier B (`actor`)** — a plain actor `Follow` of the collection
  owner, flagged internally as `collection_only`. Ordinary posts of
  the owner stay out of the follower's home timeline and
  notifications; only collection boosts (below) surface. A later
  normal follow clears the flag, and unfollowing flips it back while
  the subscription remains; removing the last subscription severs the
  edge with the usual `Undo`.

Account migration is deliberately not transitive for collections in v1:
collection objects remain anchored to their original owner actor, and
`collection_only` edges are not rewritten as ordinary follows. Once a verified
move finishes migrating ordinary followers, any remaining collection-only edge
to the origin is terminated instead: the derived actor-transport subscriptions
are removed with it and therefore render as unsubscribed rather than silently
inert. The subscriber can follow the collection again at its new owner or
location once the remote server republishes it.

### Boosts and the annotation

A verified inbound `Add` creates a plain `Announce` boost for every
local account with a matching accepted Tier-A or Tier-B subscription,
provided the added target is `public`/`unlisted` and the subscriber
can load it. A plain owner follow never auto-boosts. When a pushed
collection `Create`/`Update` carries inline items, items that join the
membership are boosted the same way — this is how adds folded by the
burst limit catch up. An item boosts once its status is local, and only
items that joined through a pushed document are eligible: items already
cached (by a pull or an earlier push) are not boosted, and a retried or
replayed revision does not rewrite membership, so an owner `Remove`
made in between stays effective. Pull refreshes never create boosts. The boost
status entity carries a `yonder.collections` annotation
(`[{id|uri, title}]`) naming the source collection while the viewer
may access it, and the item is cached against the remote collection.

### `canCollect` (FEP-400e)

Authors control whether their posts may be collected through the
`can_collect` setting (`everyone`/`followers`/`nobody`, default
`everyone`). The actor document advertises it as
`interactionPolicy.canCollect.automaticApproval` (the Pixelfed
`canCollect` term): the Public URI for `everyone`, the followers
collection URL for `followers`, the actor id for `nobody`. Shared
collections refuse adds that violate the author's policy; `private`
collections and one's own posts are exempt. When the policy tightens —
locally through the settings API, or because a remote actor document
re-ingest reads a stricter value — a reconciliation sweep removes the
author's items from every shared collection (with the ledger-exact
`Remove`) and notifies the affected collection owners; a daily sweep
covers the `followers` policy when the collection owner stops
following the author. A remote `manualApproval`-only policy is stored
as `nobody`. Inbound author `Remove`s against local collections are
the withdrawal path; outbound withdrawals send `Remove` to the remote
owner's inbox.

### Visibility transitions

Collection visibility is ordered `private` < `followers_only` <
`local` < `public`, and a collection may never be wider than its
posts: adding a too-narrow post is refused, widening a collection with
non-conforming items is refused with the failing status ids, and a
post whose visibility narrows (or that is tombstoned) is swept out of
every collection that can no longer hold it.

### Pixelfed interop

Pull ingest understands both `OrderedCollection` and Pixelfed's
`PostCollection` documents: a remote collection can be followed by URI
(`pull` transport), is fetched with signed, SSRF-guarded GETs, walks
`first`/`next` pages under hard caps (10 pages, 200 items, 100 items
per author), and requires page links and redirects to stay on the
collection's origin. Ingest materializes only verified statuses fetched
from their origin, and is refreshed when older than 24 h with hash-based
change detection (unchanged lists skip the item replacement). Pixelfed
**push** ingest — inbound `Add`/`Remove`/`Update` for a collection
whose stored type is `PostCollection` — is **off by default** (the
`collections.pixelfed_push` flag) and those activities are left to the
unhandled-interaction recording while it is off.

## FEP-8a8e: Events

### Outbound

- Events are `Event` objects: `name`, generated `summary` (preamble +
  full description — the rendered, sanitized `content_html`, never raw
  markdown, because Mastodon-style clients render the summary in
  place of the content for non-Note types; images are dropped), `startTime`/`endTime` in the event's IANA `timezone`,
  `displayEndTime`, `eventStatus` + iCal `status` companions,
  `previousStartTime` on reschedules, `location` (array of `Place` /
  `VirtualLocation` with `sc:address` parts), `isOnline`, `category`
  (string or array), `joinMode`
  (`free|restricted|external|invite`), `externalParticipationUrl`,
  `maximumAttendeeCapacity`/`remainingAttendeeCapacity`,
  `requiredJoinVisibility` (organizer) for approval-gated events,
  banner as `image`, flyer as attachment, `Link` attachments for the
  permalink and the per-event ICS feed (`mediaType:
  text/calendar` — clients that can't render events still get copy /
  download affordances), and `attendees`/`organizers` collection
  stubs on the object.
- The actor document advertises `upcomingEvents`
  (`/ap/users/{u}/collections/upcoming_events` — OrderedCollection,
  ascending by `startTime`, public/unlisted only, postponed excluded).
- RSVP activities: `Join{object: event, participationMessage?}`,
  `Leave`, `Accept`/`Reject`/`Ignore`/`TentativeAccept` (both
  Mobilizon-style join answers and Friendica-style invite answers),
  and `Invite{object: event, to: [invitee]}` for invitees-only
  events. All carry the FEP-8a8e `@context`.
- Audience: participants are added to the `cc` of event `Update`s;
  `Invite`s are addressed to the invitee only. DM invites are `direct`
  Notes mentioning the invitees, carrying `yonder:inviteTo` and
  `catodon:inviteTo` with the event URI (Catodon interop).

### Inbound

- `Event` objects from Mobilizon, Gancio, WordPress Event Bridge and
  Nicolex/pleroma-style payloads are parsed leniently (string-or-array
  `category`, `ical:status` fallback, all-null `PostalAddress`
  handling, group `attributedTo` ownership) and materialized into
  structured side tables; unknown category tokens are preserved.
- RSVP activities drive the same state machine as the local API:
  `Join`/`Leave`/`Accept`/`Reject`/`TentativeAccept`/`Invite` on local
  events, with `Accept`/`Reject` responses published back for remote
  joins where the join mode calls for it.
- Two invite mechanisms inbound: Friendica/Hubzilla `Invite{Event}`
  (organizer-authorized, `invited` rows) and Catodon `inviteTo` DMs —
  `Create` notes carrying `yonder:inviteTo`/`catodon:inviteTo` write
  `invited` rows for their local mentions, parking in
  `event_pending_dm_invites` until the event federates.
- `Update` on a known event re-syncs the side tables, notifies local
  participants (`update` + `pleroma:event_update`) and re-arms
  reminders only when `startTime` actually moved. `Delete` tombstones
  and notifies before the scrub.
- `attachment[]` `Link` entries promote to virtual locations only when
  the event is online or has no physical location; calendar feeds
  (`text/calendar`, `.ics`) never promote, and a link matching the
  object's own `url`/`id` is dropped (it duplicates the permalink).
- An event's `summary` never becomes a content warning: it is the
  machine-generated when/where/description preamble (Yonder and Gancio
  emit it for Mastodon-style clients), which the event card already
  renders structured — the text is kept in `statuses.summary` for
  search only. Notes keep the usual summary-as-CW behaviour.

### JSON-LD context

Event documents and RSVP activities use pubby's AP context with the
FEP-8a8e / schema.org terms merged into its object member
(`fep8a8e:`, `sc:` → `http://schema.org/`, `mz:`, `ical:`). Activity
Streams terms (`location`, `Place`, `latitude`, `longitude`,
`startTime`, `endTime`, `name`) are never redefined, and
`https://schema.org` is never included as a context URL.

### Known interop caveats

- `previousStartTime` is emitted as `xsd:dateTime`; the FEP's example
  JSON-LD context types it as `@vocab` — Yonder follows the FEP text
  and the upstream context is expected to be corrected.
- Calendar `ATTENDEE`/`ORGANIZER` values use `https://` actor URIs
  rather than `mailto:` cal-addresses; RFC 5545 clients generally
  accept URIs, but import behaviour varies (see `docs/events.md`).
- `upcomingEvents` lists at most 200 nearest upcoming events with no
  pagination, and is cached: an event can remain listed until the
  cache entry expires after it ends. Actor documents never return
  `304` (the injected property invalidates pubby's validator).
- Live interop checks against Mastodon, Mobilizon, Gancio, Friendica,
  Akkoma, Nicolex/pl-fe and WordPress Event Bridge are still pending —
  the checklist lives in the project notes (`32-events/interop.md`)
  and is to be filled in on a deployed instance.
