# CHANGELOG

## Unreleased

### Added

- `settings`: Retroactive auto-deletion of old posts — the per-user
  `scheduled_deletion_days` setting now also sweeps already-old posts
  (daily cron `content.auto_delete_sweep_schedule`, default
  `0 4 * * *`), stamping eligible rows into the existing
  `scheduled_deletion_at` pipeline so deletion stays batched and
  federates a normal `Delete`. Keep rules spare pinned posts, posts
  bookmarked by or collected by local accounts, long-form `Article`
  posts, and posts whose favourites/boosts counts reach the new
  optional `auto_delete_min_favourites`/`auto_delete_min_reblogs`
  thresholds (yonder settings, `null` = no threshold). Boosts, direct
  messages and remote posts are never candidates, and the deletion
  job re-checks the keep rules against the author's current settings
  before tombstoning.

## 1.1.4

### Added

- `relays`: Implement the Mastodon-style relay client protocol
  (FEP-ae0c) — `authorize` now sends a `Follow` (object = the Public
  pseudo-collection) from the instance actor to the relay inbox and
  moves the relay to `requested`; the relay's `Accept`/`Reject` settles
  it to `accepted`/`rejected` (matched against the stored Follow, and
  only honored from the relay inbox's own authority), and only
  `accepted` relays receive public-post fan-out. `authorize` can
  re-send the Follow on a `requested` or `rejected` relay, each attempt
  with a fresh Follow URI; a failed delivery enqueue rolls the relay
  back to `pending`. Removing a subscribed relay sends `Undo(Follow)`
  best-effort. Deliveries to an accepted relay's inbox carry an
  LD-Signature (`RsaSignature2017`, via pubby-sdk 0.7.12) signed by the
  delivering local actor for the relayable types
  (`Create`/`Update`/`Delete`/`Move`). The admin relay list and the
  `authorize` response carry
  `follow_delivery` — the delivery-ledger status of the in-flight
  Follow (`state`/`attempts`/`next_attempt_at`/`last_error`) — so a
  `requested` relay shows whether the Follow is queued, awaiting the
  relay's answer, retrying, or permanently refused.
- `quotes`: Add consent-respecting quote policies (FEP-044f) — a default
  policy in settings, a per-post composer override editable after posting,
  policy advertisement on federated objects, accept/reject decisions for
  inbound quote requests, and revocation of issued quote authorizations from
  the settings page.
- `replies`: Add consent-respecting reply policies — the same five-level
  vocabulary as the quote policies (`anyone`/`followers`/`local`/`mentioned`/
  `nobody`) as an account default and per-post override, enforced with strict
  rejection at C2S submission (422) and by silently dropping unauthorized
  inbound federated replies at materialization. Local posts advertise
  `interactionPolicy.canReply` (GoToSocial's reply vocabulary) and the status
  entity exposes the viewer-relative `interaction_policy.can_reply` decision,
  which grays the Reply button out with an explanation on click. Reply
  policies are disabled for direct posts (the audience is the mentions),
  webmention replies go through the same gate evaluated as the pseudo-actor,
  and scheduled replies are re-gated at publish time — a denial consumes the
  scheduled row and notifies the author (`scheduled_reply_denied`).
- `frontend`: Add custom CSS for the SPA through the new `instance.custom_css`
  config key and the admin settings panel, injected after the factory
  stylesheets so it wins the cascade and escaped so it cannot break out of
  the `<style>` element
  ([`ce7fd4c`](https://git.platypush.tech/blacklight/yonder/commit/ce7fd4cba7d64868a010a4864e3d2ebe086593cc)).

### Fixed

- `federation`: Register `POST /ap/actor/inbox` — the instance actor's
  personal inbox, which the actor document advertises. Relays that
  auto-accept the FEP-ae0c Follow handshake (yukimochi Activity-Relay
  and forks) deliver their `Accept` there, not to the shared inbox; the
  missing route answered 405, leaving those relays subscribed and
  forwarding content while the local subscription stayed `requested`
  forever.
- `quotes`: Enforce the quoted post's quote policy when a local user quotes
  a local post — the C2S path never went through the federated
  `QuoteRequest` decision, so `followers`/`nobody` policies were ignored
  for same-instance quotes. The status entity now also carries the
  Mastodon-4.5 `quote_approval` summary (viewer-relative `current_user`),
  and the quote button grays out with an explanation on click when the
  policy blocks the viewer.
- `replies`: A reply or quote interaction whose object never materialized
  no longer notifies the target's author. The notification fan-out used to
  fall back to the target status, so the author of a `nobody`-policy post
  was told about a federated reply the reply gate had (correctly) dropped —
  a notification pointing at their own post with no reply under it.
- `webmentions`: Render local author avatars in outgoing Webmention author
  cards and route Webmention source pages to the canonical status URL
  ([`698eae7`](https://git.platypush.tech/blacklight/yonder/commit/698eae71ee1a3c3584e77f7fd501b3f84cfbfc8c)).
- `frontend`: Size portrait media by its aspect ratio instead of cropping it
  top and bottom to the column width
  ([`bdbf771`](https://git.platypush.tech/blacklight/yonder/commit/bdbf77141b0c17cda4e6460ce7b8cb41d65db2b2)).
- `compose`: Caption the composer dropdowns (visibility, quote policy,
  audience, language, post type, content type), whose meaning was previously
  only available on hover
  ([`0d1670e`](https://git.platypush.tech/blacklight/yonder/commit/0d1670ed061eef847527fc45f6ead8a0a51f1cf9)).
- `migrations`: Restore migration 0039's original checksum, which a
  comment-only edit had changed and which made the web server refuse to
  start against databases where the migration was already applied
  ([`3d8f83d`](https://git.platypush.tech/blacklight/yonder/commit/3d8f83d94e0f2229de402f53c8c0358406096000)).
- `frontend`: Keep the blockquote quote bar inside the quote's box instead
  of spilling past its bottom edge, one full-height bar per paragraph
  ([`ae15367`](https://git.platypush.tech/blacklight/yonder/commit/ae1536733caf033f7b347d2b141b43b49c7d1736)).
- `admin`: Render the relay list as cards — URL and state chip on the head
  line, the Follow delivery hint below, and the action buttons stacked
  vertically — so long relay URLs no longer collapse to one character per
  line and the layout wraps naturally on mobile
  ([`82c55ff`](https://git.platypush.tech/blacklight/yonder/commit/82c55ffe94bfa6bda10274a70a30edc1e8525f2b)).

## 1.1.3

### Added

- `collections`: Add federated post collections — collection CRUD, archive
  transfer, and the web collections UI, plus federation of collection
  documents, item Add/Remove activities, lifecycle updates, tiered
  subscriptions, and Pixelfed-compatible pull ingest
  ([`bd78ac2`](https://git.platypush.tech/blacklight/yonder/commit/bd78ac236f062d591db63958beffdfe1c5671690)).
- `collections`: Make collections discoverable and searchable — remote
  profiles discover collections through the actor-advertised collections
  index, `type=collections` and text search match local collection titles
  and descriptions, and new collections mint Snowflake ids
  ([#4](https://git.platypush.tech/blacklight/yonder/issues/4)).
  ([`9cd2a7c`](https://git.platypush.tech/blacklight/yonder/commit/9cd2a7c1aef1101472198561c672e753573961c5))
- Strip tracking parameters (`utm_*` and friends) from post links, inbound
  and outbound — local submits, stored remote content, and link-preview
  fetches no longer carry campaign trackers or click IDs
  ([`90a50ca`](https://git.platypush.tech/blacklight/yonder/commit/90a50cad32451393f8d7111368f077b72ead181d)).

### Fixed

- `db`: Replace the `OR`-based account lookup with indexed probes, fixing
  pool-timeout 500s under federation load, and report an unreachable remote
  outbox as 502 Upstream instead of a 500
  ([`2d52c50`](https://git.platypush.tech/blacklight/yonder/commit/2d52c50ea7a89d3a5556b03549e3800eb0694584)).
- `urls`: Match tracker parameters after form-style decoding of query keys,
  so obfuscated tracker keys are still stripped while surviving query
  segments are preserved byte-for-byte
  ([`d4a97ac`](https://git.platypush.tech/blacklight/yonder/commit/d4a97ac2264c53aa19d9d32c9678d248580a989b)).
- `posts`: Strip trackers from URL-shaped anchor text, so remote content
  whose anchor text is the URL (Mastodon's invisible-span markup) no longer
  displays `utm_*` next to a clean href, including rows stored before the
  fix
  ([`bcfb9fc`](https://git.platypush.tech/blacklight/yonder/commit/bcfb9fca3b701d00ed41f783602a69870556a1d9)).
- `embed`: Strip Mastodon's leading "RE:" quote marker without consuming
  the body or trailing hashtag links
  ([`0a72472`](https://git.platypush.tech/blacklight/yonder/commit/0a72472a2735fbc4ea78a39c8e2b229433f33006)).
- Avoid an extra allocation when stripping anchor-text trackers
  ([`718b439`](https://git.platypush.tech/blacklight/yonder/commit/718b4390b9b4da20bce7fbbb1d3b67de2cd86d76)).
- `collections`: Key collection boosts on membership instead of document
  resolution, so pull-cached backlog never boosts, owner removals survive
  redelivery, and pending boosts settle without replaying the snapshot
  ([`707ae1a`](https://git.platypush.tech/blacklight/yonder/commit/707ae1a306f96361bf65e0e48143fe8066c60e77)).
- `collections`: Make remote collections discoverable and counted — remote
  profile cards render as links to their detail page, the items count no
  longer reads as "no items" between document refreshes, and cached remote
  collections are searchable under the recorded visibility hint
  ([#4](https://git.platypush.tech/blacklight/yonder/issues/4)).
  ([`d1287c9`](https://git.platypush.tech/blacklight/yonder/commit/d1287c982ee52df048ac1a94f9442bb36def2dbf))

## 1.1.2

### Added

- `settings`: Add a content filters management page
  ([`237e460`](https://git.platypush.tech/blacklight/yonder/commit/237e460c58229e542e9f4bbe75d1b274241aaa8e)).
- `router`: Restore scroll position when navigating back and forth
  ([`88b6a26`](https://git.platypush.tech/blacklight/yonder/commit/88b6a269f49dbaddab86cc31a7d89fcb1aa1d803)).
- Add an interaction-ranked trending posts timeline: public posts ranked by
  distinct engagement signals over a configurable six-hour window, made the
  anonymous landing timeline and the first tab of Explore
  ([`769a7a1`](https://git.platypush.tech/blacklight/yonder/commit/769a7a1081c02494624be4163b19cfff586c37ad)).
- Add a public profile directory (`GET /api/v1/directory` and a `/directory`
  page) sorted by follower count, with instance-level and per-account opt-in
  gates
  ([`8d8a287`](https://git.platypush.tech/blacklight/yonder/commit/8d8a2879917a8cc07858c76c23cfd722d3056cef)).
- `frontend`: Compact large follower, following, and status counts ("12.3k",
  "123M") on the profile page, the profile directory, and group member
  counts
  ([`278a6cb`](https://git.platypush.tech/blacklight/yonder/commit/278a6cb8b81d41837a7b1a778dfbcbcbb546c3a8)).
- `directory`: Exclude bot accounts from the profile directory by default,
  with an "Exclude bots" toggle next to the page-size control
  ([`bb44dd6`](https://git.platypush.tech/blacklight/yonder/commit/bb44dd6fdef55a193701c220bf814a6ffe5837a8)).
- `directory`: Exclude configured domains
  (`instance.directory_excluded_domains`) from the profile directory,
  editable from the admin general settings
  ([`b9aed73`](https://git.platypush.tech/blacklight/yonder/commit/b9aed7392c9b6eba643dc6828ab4fb1791aa1faa)).

### Fixed

- `frontend`: Adjust mobile margins for events status cards
  ([`9a8d386`](https://git.platypush.tech/blacklight/yonder/commit/9a8d3869e040e9ac2f4bab37d370b9b4eba69e50)).
- `deps`: Upgrade pubby-sdk to 0.7.3 — forwarded activities carrying an
  embedded proof (LD-Signature or FEP-8b32) are now accepted instead of
  being dropped, restoring forwarded federation content
  ([`4ef2ba1`](https://git.platypush.tech/blacklight/yonder/commit/4ef2ba1d02f658850b9ee66f9f96b1060c99af50)).
- `activitypub`: Defer verification when a key or actor document cannot
  be fetched at receipt, instead of rejecting the delivery permanently
  ([`fbd9153`](https://git.platypush.tech/blacklight/yonder/commit/fbd91534506d17a6258511e8dd00fab1601e17df)).
- `deps`: Upgrade pubby-sdk to 0.7.6 — LD-Signatures with a
  fragment-less `creator` (the PeerTube and Wafrn signing style) are no
  longer rejected as "not owned"; forwarded PeerTube and Wafrn content
  is no longer dropped
  ([`e06105b`](https://git.platypush.tech/blacklight/yonder/commit/e06105bbda06fa583bb3b1a83e9424862eebc18e)).
- `deps`: Upgrade pubby-sdk to 0.7.7 — dual-signed activities (an
  LD-Signature and a FEP-8b32 integrity proof on the same document, the
  Hubzilla style) are no longer rejected
  ([`db27bbc`](https://git.platypush.tech/blacklight/yonder/commit/db27bbcb5e17fbf9666521b8e335790e0433e6f6)).
- `activitypub`: Use the async document-cache single-flight on request paths,
  so a burst of concurrent requests for the same cold permalink no longer
  pins every worker thread and stalls timelines and notifications
  ([`b556722`](https://git.platypush.tech/blacklight/yonder/commit/b556722f18f77605cac065f468d2373222c2d26e)).
- `cli`: Report the position and key of configuration load errors instead of
  a generic "Internal server error"
  ([`b84b0a1`](https://git.platypush.tech/blacklight/yonder/commit/b84b0a17e7e0356f3fa183d7593192503b0b720e)).
- `activitypub`: Merge alias-keyed duplicate remote actor rows into their
  canonical row and repair existing duplicates, removing phantom duplicate
  directory and search results
  ([`984c056`](https://git.platypush.tech/blacklight/yonder/commit/984c056a4f9ecb736cc3eb22ff4e9f09832dd0bc)).

### Changed

- `activitypub`: Receipt-side signature rejections and deferrals now log
  the activity id, so retried deliveries can be correlated
  ([`f624f28`](https://git.platypush.tech/blacklight/yonder/commit/f624f2813edbb2bd53d8d74569537458f8fdc546)).
- `deps`: Upgrade pubby-sdk to 0.7.5 — signature verification failures
  now name the proof creator and the claimed actor
  ([`80adbad`](https://git.platypush.tech/blacklight/yonder/commit/80adbad195e138d1c4114feaa4d2065c0f3a7bab)).
- `activitypub`: Capture the signed body (capped at 64 KiB) when an
  embedded proof fails cryptographically, for offline diagnosis
  ([`3213ed1`](https://git.platypush.tech/blacklight/yonder/commit/3213ed18d81a9292a8281c53767ba4085c08dbfd)).
- `events`: Improve the mobile edge-to-edge layout of event status cards
  ([`45daf00`](https://git.platypush.tech/blacklight/yonder/commit/45daf0041cdc7ccb521bf0ecba914f5bccdcb6ec)).

## 1.1.1

### Added

- `activitypub`: Deliver a delivery-time `Note` variant of eligible group
  `Page`/`Article`/`Event` objects to Mastodon-family servers, folding the
  title into the body so converted objects no longer federate as empty
  title-and-link stubs.
  ([`0050de5`](https://git.platypush.tech/blacklight/yonder/commit/0050de5676786274b0023582ca840d2eaad1f5e4))
- Add a federation allowlist: when active, Yonder federates only with the
  listed servers. Entries can be managed through the admin API, CSV
  import/export, and `yonder domain-allow`, and are enforced across inbox,
  delivery, peers, follows, webmentions, and search
  ([#9](https://git.platypush.tech/blacklight/yonder/issues/9)).
  ([`e6cf9f2`](https://git.platypush.tech/blacklight/yonder/commit/e6cf9f2505a3ae5c1c0b03c93e67a42b08381326))

### Fixed

- `activitypub`: Include the full body in ActivityPub summaries for
  converted objects and populate canonical group `Page` summaries, so
  Mastodon-family servers no longer render truncated or empty previews.
  ([`7ad40bd`](https://git.platypush.tech/blacklight/yonder/commit/7ad40bdb334c62b639038719d60b2d4388fba40e),
  [`2fb7f51`](https://git.platypush.tech/blacklight/yonder/commit/2fb7f51f27f27a373a89875f8cbc0cb33999a21f))

### Changed

- `docs`: Expand the README with features introduced in the last two
  releases.
  ([`5d30f4f`](https://git.platypush.tech/blacklight/yonder/commit/5d30f4f4493f24c3ca7159c6d210aca02106ad60))

## 1.1.0

### Added

- `events`: FEP-8a8e event support — events as first-class statuses
  (`statuses.object_type = 'Event'`) with structured side tables, lenient
  inbound parsing (Mobilizon, Gancio, WordPress Event Bridge, Nicolex
  shapes), local authoring/editing from the composer and the
  Nicolex-compatible `/api/v1/pleroma/events` adapter, a yonder-native RSVP
  API sharing the §7.1 state machine with inbound
  `Join`/`Leave`/`Accept`/`Reject`/`TentativeAccept`/`Invite` activities,
  `pleroma:*` event notifications with a reminder sweep and stale-remote
  refresh jobs, ICS export (per-event, anonymous profile feed, token-gated
  personalized subscription), and discovery (`/api/v1/yonder/events` with
  category/hashtag/online/near-me filters, the `/events` and
  `/events/discover` pages, the profile Events tab, and the actor
  `upcomingEvents` collection).
  ([`5ca6b36`](https://git.platypush.tech/blacklight/yonder/commit/5ca6b36ad9f6f499444120a221cab5a9c570c7af),
  [`278b972`](https://git.platypush.tech/blacklight/yonder/commit/278b972da80c4cc178c6cc2dcad41a3b6ca1ca51),
  [`1200a2f`](https://git.platypush.tech/blacklight/yonder/commit/1200a2f9d677faca87bdcc2d424fc143b000f7a4),
  [`95da0f6`](https://git.platypush.tech/blacklight/yonder/commit/95da0f68898d2b00457e485976c8c44145636b10))
- `events`: Support remote invitees end to end — remote accounts can be
  invited and answer invitations, large snowflake ids are preserved as
  strings, and invite pickers resolve handles and render account chips.
  ([`33bfda1`](https://git.platypush.tech/blacklight/yonder/commit/33bfda16a34a6e605e20c13ff78a362a847666f1))
- `events`: Add Catodon-style direct-message invitations for events of any
  visibility, inbound DM invite tracking, and Font Awesome icons for event
  categories.
  ([`5ef5fc5`](https://git.platypush.tech/blacklight/yonder/commit/5ef5fc52484766da13f9f313dc496a03a703e5f1))
- `embeds`: Render event metadata in embedded statuses and hide interactive
  RSVP, map, and organizer controls in embed contexts.
  ([`8562b60`](https://git.platypush.tech/blacklight/yonder/commit/8562b60fd31bcef88600e1e057e78d30052d8d42))
- `search`: Add an optional Elasticsearch/OpenSearch backend with
  synchronization jobs, bulk backfill, reconciliation scheduling, and
  automatic Postgres fallback that preserves visibility and discoverability
  rules.
  ([`1bad7a3`](https://git.platypush.tech/blacklight/yonder/commit/1bad7a32afcfba9cc6ca45aa47dfc4ea9fe8077b))
- `search`: Add shared autocomplete suggestions with keyboard navigation in
  the layout and search page.
  ([`2eb49a4`](https://git.platypush.tech/blacklight/yonder/commit/2eb49a4a4ff10eda6ebaa2c50779087339a3192d))
- `moderation`: Add Mastodon-compatible domain-block import/export through
  the admin API, UI, and CLI, including remote-instance discovery, severity
  overrides, additive merging, and opt-in overwrite
  ([#10](https://git.platypush.tech/blacklight/yonder/issues/10)).
  ([`a3e0b90`](https://git.platypush.tech/blacklight/yonder/commit/a3e0b90922457bc37b2d669ddb2afb1c28cb5132))
- `groups`: Add local and federated communities with group actor documents,
  posting and announce federation, moderation and ownership transfer, a
  communities directory, and composer/channel UI.
  ([`e8ba4c4`](https://git.platypush.tech/blacklight/yonder/commit/e8ba4c40d874a0cc1a12b1dd0a57af9d114a3f5b),
  [`3ac8f19`](https://git.platypush.tech/blacklight/yonder/commit/3ac8f193ed147f8ae4770179868134e33eba74e7),
  [`3226c39`](https://git.platypush.tech/blacklight/yonder/commit/3226c3948b6d6d408397fda73316aaab958b3089),
  [`f5623e0`](https://git.platypush.tech/blacklight/yonder/commit/f5623e0f90b6e6315055041c009d616c3f1d158a),
  [`d4c45d4`](https://git.platypush.tech/blacklight/yonder/commit/d4c45d4e687dc1d0262aa75ad8059866f54a84a3))
- `groups`: Add Threadiverse semantics — restricted post audiences,
  Lemmy/PieFed thread hydration, downvotes and vote switching, batched
  group/thread status entities, and Mastodon-family account-model
  interoperability.
  ([`391b538`](https://git.platypush.tech/blacklight/yonder/commit/391b5380f517f120cc4ebdf73920731331917fae),
  [`eb043de`](https://git.platypush.tech/blacklight/yonder/commit/eb043de38baccceab09c1c3966cf73b1818c4283),
  [`0a069f8`](https://git.platypush.tech/blacklight/yonder/commit/0a069f860b683389529ccd5fef64ee64d4348372),
  [`39ba4a6`](https://git.platypush.tech/blacklight/yonder/commit/39ba4a63e436249f01274788814875a09b9d4355),
  [`a702307`](https://git.platypush.tech/blacklight/yonder/commit/a70230775cb9aebdaad1c5839b2b010fdd8ea827))
- `threads`: Add thread subscriptions with subscriber timelines and
  notifications, backlog cursors, orphan rekeying, and stale-thread refresh.
  ([`3683ef8`](https://git.platypush.tech/blacklight/yonder/commit/3683ef8195a72b65051ff6ccadcc59d45ef60195))
- `search`: Add a groups-only filter, `!group@domain` tokens, and
  Lemmy/PieFed permalink resolution for Threadiverse objects.
  ([`1fdd36b`](https://git.platypush.tech/blacklight/yonder/commit/1fdd36bbaee854db09abad9aa5679daad4f604ba))

### Fixed

- `federation`: Fetch remote ActivityPub objects with exactly
  `Accept: application/activity+json` and require pubby-sdk 0.7.1. Lemmy
  does not reliably negotiate multi-type Accept headers and can return its
  HTML frontend instead of the requested object.
- `groups`: Reconcile stored, verified group Announces when an
  announced object materializes late. The reconciliation upgrades the
  author-audience association to `announce`, restores the missing group
  boost, and is also attempted lazily during community reply validation,
  repairing threads whose root fetch initially failed.
- `groups`: Accept Mastodon's de facto Group distribution addressing —
  the group actor plus its followers collection in `cc` — as a top-level
  community submission, while still treating a `cc` reference to the
  group actor alone as a non-amplifying mention. This lets stock Mastodon
  posts mentioning a Yonder community be admitted and announced instead
  of silently remaining ordinary mentions.
- `groups`: Notify community owners and moderators with group-targeted
  `group_follow`/`group_follow_request` notification types instead of
  person-centric follow notices. The notification entity's `target` names the
  community, follow-request actions use the group moderation endpoints, and
  notification dedupe distinguishes multiple communities managed by the same
  moderator.
  ([`4513609`](https://git.platypush.tech/blacklight/yonder/commit/4513609fdb1700f745e89a104ea2334a6c880fc1))
- `federation`: Retransmit unanswered outbound remote `Follow` activities
  every two minutes, up to five total wire sends, and recover still-pending
  rows at worker startup. This repairs first-contact federation loss (notably
  Lemmy initializing a newly discovered instance's queue cursor after already
  queued `Accept{Follow}` activities) without retrying manual-approval
  servers indefinitely. Withdrawing a pending remote follow also cancels
  still-queued `Follow` deliveries before publishing `Undo{Follow}`.
  ([`3683631`](https://git.platypush.tech/blacklight/yonder/commit/3683631934b05fe8de4d12741b569193ca003b68))
- `events`: Fix event location handling end to end — the composer hydrates
  the §9.2 nested `address` object on edit (the flat fields never matched, so
  saves could wipe locations), the status card renders place addresses, links
  them to OpenStreetMap or Google Maps (`[events] map_provider`), offers an
  embedded OSM preview, and shows Copy link / Download calendar actions for
  clients without event support. Event `Link` attachments now carry the
  permalink and ICS feed; calendar links never promote to virtual locations
  on ingest. Composer place locations get address autocomplete via
  `[events.geocoding]` (Nominatim or Google with `google_api_key`)
  at `GET /api/v1/yonder/geocoding/search`.
  ([`ec4fbe5`](https://git.platypush.tech/blacklight/yonder/commit/ec4fbe577ad019d204bc85389881a5bcbd85d2a3))
- `events`: Repair event discovery near-me queries and anonymous discovery
  access, calendar-feed ambiguity, partial-edit timezone/duration handling,
  and visibility inheritance on edits.
  ([`e9136eb`](https://git.platypush.tech/blacklight/yonder/commit/e9136eba6f37ab8d268c5bfbabf8fc8a9482ea2d))
- `events`: Keep remote event summaries out of content warnings so
  Yonder-to-Yonder and Gancio events no longer render collapsed behind
  generated logistics text.
  ([`b1b2576`](https://git.platypush.tech/blacklight/yonder/commit/b1b2576536751984d0e5e4ffa89dd3a2e81ee37e))
- `events`: Fix RSVP and organizer decisions on remote events by resolving
  remote organizers correctly and federating accept/reject decisions only
  when the local event author can sign them.
  ([`9189600`](https://git.platypush.tech/blacklight/yonder/commit/9189600892d8da6b37e008ef94d12951e497bc2d))
- `events`: Render sanitized HTML excerpts and configured map links in
  ActivityPub event summaries instead of raw Markdown.
  ([`cadcbef`](https://git.platypush.tech/blacklight/yonder/commit/cadcbefb9fe5dd39fe4524e7fe588ed9aecb5869))
- `jobs`: Allow state-derived incoming and outgoing webmention jobs to bypass
  remote-job dedupe so deliveries and retractions are not dropped.
  ([`ef23a81`](https://git.platypush.tech/blacklight/yonder/commit/ef23a81151530eaa4abe4912b4358748a51b7964))
- `jobs`: Bind reminder-sweep and transfer-cleanup interval parameters
  correctly so reminder and stuck-transfer maintenance jobs run reliably.
  ([`ce5d987`](https://git.platypush.tech/blacklight/yonder/commit/ce5d98755baccf1c31bf8f62fadf81f78c0665d3))
- `groups`: Preserve the original community audience when author-deleted
  statuses federate, so remote communities receive lifecycle deletes.
  ([`a629a0a`](https://git.platypush.tech/blacklight/yonder/commit/a629a0a236266c2a70e73e9668fd6a7ee2defdce))
- `compose`: Preserve group thread type, title, and channel state when
  editing an existing post.
  ([`1590ab1`](https://git.platypush.tech/blacklight/yonder/commit/1590ab1a9751bc303c1181057853c6843ac823e3))
- `groups`: Tombstone group-owned boosts whose targets were author-deleted
  and clean their links, notifications, and fan-out.
  ([`2eafb42`](https://git.platypush.tech/blacklight/yonder/commit/2eafb42c8ffefd26491aeee019c399c4a5751ed3))
- `groups`: Serialize vote audiences as strings, restoring upvote/downvote
  federation with Lemmy groups.
  ([`63ac3de`](https://git.platypush.tech/blacklight/yonder/commit/63ac3debf224891a3f3b94f1ce1cec86bd096291))
- `groups`: Accept trusted group-announced votes on local statuses while
  falling back to stale remote counters outside the trust gate.
  ([`eeb99ce`](https://git.platypush.tech/blacklight/yonder/commit/eeb99ce1c3a29b5dd299f76cd65699a20b7f03c7))
- `auth`: Add the password-reset page to the single-page application.
  ([`b6d7e77`](https://git.platypush.tech/blacklight/yonder/commit/b6d7e77896030802e12ed038efd2026c6041165f))

### Changed

- `instance`: Precompute instance statistics in a configurable background job
  and avoid JSON inbox scans when filtering established remote accounts.
  ([`64bc991`](https://git.platypush.tech/blacklight/yonder/commit/64bc991d5512fd1afbd1adf68aa63b2b92507e60))

### Security

- Sanitize remote-controlled ActivityPub URLs before rendering or opening
  them, and keep phantom remote domains out of instance statistics, peers,
  and account search.
  ([`9f169fe`](https://git.platypush.tech/blacklight/yonder/commit/9f169fe8475aa2c44d72a511c5cf4d85126d041a))
- `activitypub`: Verify inbox HTTP signatures at receipt, rejecting permanent
  signature failures immediately while deferring only transient key-fetch
  errors.
  ([`5ee94ac`](https://git.platypush.tech/blacklight/yonder/commit/5ee94acc040f0eb02abfda8dd3d2df788b179266))

## 1.0.10

### Added

- `jobs`: Split remote-fetch work off `default` into dedicated
  `remote_status` (quote/pin/media refresh fetches), `remote`
  (actor/network/media/Webmention fetches) and `remote_bulk` (large
  remote walks) queues, and give status publishing its own `publish`
  lane — slow or broken federation remotes can no longer starve
  user-visible quote resolution, scheduled posts or interactive work.
- `jobs`: Per-queue consumer counts (`jobs.*_concurrency` overrides;
  `remote` defaults to 2× `concurrency`), an optional global
  in-flight cap for remote queues (`jobs.remote_max_in_flight`),
  periodic queue-depth logging, and Redis dedupe of identical
  remote-queue jobs so repeated read/ingest triggers can't stack
  duplicates.
- `jobs`: Source-side backpressure for remote work — a per-domain
  enqueue budget (`jobs.remote_enqueue_per_domain_per_minute`) and a
  per-domain circuit breaker
  (`jobs.remote_circuit_failure_threshold` /
  `jobs.remote_circuit_cooldown_seconds`) that pauses fetches to a
  domain after consecutive failures.
- `activitypub`: Add a C2S outbox (`POST /ap/users/{username}/outbox`)
  for Like/Announce/Follow/Create/Undo activities, plus OAuth
  discovery (RFC 8414) and dynamic client registration (RFC 7591), so
  compatible clients can publish and interact over ActivityPub
  ([`11ccece`](https://git.platypush.tech/blacklight/yonder/commit/11ccecec83d82b95356c75297b0a3c1f916824bf)).

### Fixed

- `federation`: Give user-visible status fetches their own remote-gate
  budget and circuit, and negative-cache failed signature actor
  lookups — bulk remote churn no longer starves quote/pin resolution,
  and `/ap` object requests stop paying the full remote-fetch timeout
  for unreachable actors
  ([`511946c`](https://git.platypush.tech/blacklight/yonder/commit/511946c5b71a43591b807182cc73f3eb613b2b5f)).
- Keep timelines, status pages and profiles responsive when federation
  is slow: bound inline thread-context expansion and account-lookup
  WebFinger by their real deadlines, resolve missed remote handles in
  the background via a new `remote_actor_resolve` job, and give the
  in-process worker its own database pool
  ([`a9f6893`](https://git.platypush.tech/blacklight/yonder/commit/a9f6893fb8155db6157b225f2c9ea9e6ce11a1a4)).

### Changed

- `search`: Speed up account matching — drop domain substring
  matching for exact-match plausible domains only, and back
  username/display-name autocomplete with prefix `LIKE` plus new
  btree pattern indexes (migration 0056)
  ([`7281475`](https://git.platypush.tech/blacklight/yonder/commit/7281475d0b0bc4072dbde0797b6f0f93fe2c2b)).
- `api`: Cache `/api/v1/instance` stats and `/api/v1/instance/peers`
  in Redis with a database fallback
  ([`cce6447`](https://git.platypush.tech/blacklight/yonder/commit/cce6447ed52135d7942bd4924d3a08095ec2b15c)).

## 1.0.9

### Added

- `notifications`: Add Followers and Follow Requests filters to the
  notifications page; the requests tab only appears for locked accounts
  ([`3fb843d`](https://git.platypush.tech/blacklight/yonder/commit/3fb843ddad11a7fe149eeb019928e77c6b0bd08a)).
- `cli`: Add a `remote_network_sync` job command for running remote
  follower/following syncs on demand
  ([`44a72dd`](https://git.platypush.tech/blacklight/yonder/commit/44a72dda19b02358b8cc56b62bbeda48068543b5)).

### Fixed

- `federation`: Project cached remote actor documents into `accounts`
  and stop `upsert_remote_stub` from enqueueing `RemoteActorFetch` for
  accounts that already carry an actor document — a cache hit no longer
  leaves a bare stub profile, and routine remote activity can't flood
  the default queue with redundant actor fetches
  ([`9a66dcc`](https://git.platypush.tech/blacklight/yonder/commit/9a66dcc828cc086efb221ee503c72306857a67f5)).
- `emoji`, `posts`: A stray `<` with no closing `>` in a note or post
  body no longer spins forever in the emoji and mention/hashtag
  rendering pass, which pinned a server worker thread per request
  ([`f7a1176`](https://git.platypush.tech/blacklight/yonder/commit/f7a117660b3eeebb181d0069c375f9315224bbd9)).
- `timelines`: Home-timeline fan-out runs on its own `timeline` queue
  instead of behind remote actor fetches on `default`, so new posts no
  longer appear minutes late when remote fetches back up
  ([`3109294`](https://git.platypush.tech/blacklight/yonder/commit/31092949c155097a7c3205880b22cb31a8084085)).
- `federation`: Remote actor fetches whose host doesn't resolve or
  presents an expired/mismatched/unknown-issuer TLS certificate are
  treated as gone instead of retried for the full retry budget
  ([`3109294`](https://git.platypush.tech/blacklight/yonder/commit/31092949c155097a7c3205880b22cb31a8084085)).
- `accounts`: Serve cached remote followers/following edges immediately
  and refresh them via a new `remote_network_sync` job instead of
  fetching the remote collection inline — profile network reads no
  longer block on the remote instance (previously seconds, up to ~13s)
  ([`7a6d468`](https://git.platypush.tech/blacklight/yonder/commit/7a6d468d8cd0d4fbd17a843383a1a30ca94da83a)).
- `auth`: Run argon2id password hashing/verification on tokio's blocking
  pool (`verify_password_async`/`hash_password_async`) — login,
  registration, password change/reset, account move/cancel and 2FA
  re-auth no longer occupy runtime worker threads for hundreds of ms
  per attempt
  ([`7a6d468`](https://git.platypush.tech/blacklight/yonder/commit/7a6d468d8cd0d4fbd17a843383a1a30ca94da83a)).
- `federation`: Settle outbound follows from unaddressed shared-inbox
  `Accept`/`Reject` activities — remotes that omit local `to`/`cc`
  (e.g. Flipboard) previously left requests pending forever
  ([`a3913bb`](https://git.platypush.tech/blacklight/yonder/commit/a3913bb4f5489511735eea7f91d7f2507141d0da)).
- `federation`: Settle outbound follows when `Accept`/`Reject` reference
  the `Follow` by id instead of embedding it (e.g. tags.pub) — the
  reference is resolved against locally published activities only
  ([`3f79f80`](https://git.platypush.tech/blacklight/yonder/commit/3f79f80637ae4977273b6fa88d30ba3b505e6553)).
- `deps`: Upgraded pubby-sdk to 0.6.19 (RFC 9421 `@target-uri`
  signatures, standalone `CryptographicKey` keyIds, non-canonical PEM)
  ([`3f79f80`](https://git.platypush.tech/blacklight/yonder/commit/3f79f80637ae4977273b6fa88d30ba3b505e6553)).
- `activitypub`: Route `POST /inbox` to the shared inbox handler and
  include the `Follow` activity id in `Undo` activities, so unfollows
  reference the original follow
  ([`a98898e`](https://git.platypush.tech/blacklight/yonder/commit/a98898ebdc1304993385496658a28cdcaae27d0a)).
- `compose`: Seed replies with the parent's content warning and track
  it in the draft, preserving user edits across reseeds
  ([`5ac80d7`](https://git.platypush.tech/blacklight/yonder/commit/5ac80d7799853bfdc3750d6aec00465b556dbd54)).
- `polls`: Ingest remote poll votes from `Create` activities and
  self-heal tallies — votes are summed from option tallies, local
  votes survive remote re-ingest, and ballots no longer emit
  notifications
  ([`4573083`](https://git.platypush.tech/blacklight/yonder/commit/45730830cfb57fa6a9940a2458dbe90bda46257c),
  [`c15e092`](https://git.platypush.tech/blacklight/yonder/commit/c15e09291e6f1c8a87b70b3f97be1c585f2473ac),
  [`f458253`](https://git.platypush.tech/blacklight/yonder/commit/f4582533597a996bf0ba02f805228e9f144d60c3),
  [`67f8f2a`](https://git.platypush.tech/blacklight/yonder/commit/67f8f2a59c38270250e5cab53f62d1126063931b)).
- `jobs`: Notification fan-out runs on its own `notifications` queue
  instead of sharing `default` with remote actor and network fetches,
  so a backlog of slow remote jobs no longer delays notifications by
  hours
  ([`e624076`](https://git.platypush.tech/blacklight/yonder/commit/e624076d7adb70803515df9734b755104125dacd)).
- `notifications`: Notifications linked to a status are now deleted
  when the status is deleted — local and remote deletes, unreblogs and
  webmention retractions no longer leave recipients with notifications
  pointing at a gone post
  ([`b4f4986`](https://git.platypush.tech/blacklight/yonder/commit/b4f49867219ee610f89927dc48401e4de185be29)).

## 1.0.8

### Fixed

- `federation`: Run synchronous pubby calls (`dispatch_multi`,
  `process_inbox_activity`, actor/object fetches, deliveries) on tokio's
  blocking pool via `spawn_blocking` instead of `block_in_place` — enough
  concurrent blocking remote fetches could occupy every runtime worker
  thread and freeze `serve`/`worker` until restart
- `search`: Scope the `indexable = false` opt-out to search-engine
  indexing surfaces only — it no longer hides the account or its
  statuses from the instance's own search; account discovery is
  governed by `discoverable` alone and status search by
  `include_public_posts_in_search`, matching Mastodon's `noindex`
  semantics

## 1.0.7

### Added

- `docs`: Document the domain-split configuration — `instance.domain`
  is the acct/WebFinger identity (`@user@domain`) while
  `federation.base_url` is the origin actor/object IRIs are minted
  under; `config.toml.example` and the config field docs now say so
  ([`9fc1c56`](https://git.platypush.tech/blacklight/yonder/commit/9fc1c56ef4b9067c9bc5ba304bfa9b577013bea4)).
- `federation.signature_scheme` (`"draft-cavage"` default, or `"rfc9421"`)
  selects the wire format for outbound signed requests — deliveries and
  object/actor fetches. Inbound requests are verified in either format
  ([`d4de0da`](https://git.platypush.tech/blacklight/yonder/commit/d4de0da2e19ead53449cc84aa6cb5b51c62f7d8a)).
- Per-actor Ed25519 keys: each local account and the instance actor get an
  Ed25519 key (migration 0053, generated on first load for existing rows).
  It is advertised in `additionalPublicKeys` and signs RFC 9421 deliveries
  and object fetches when `federation.signature_scheme = "rfc9421"`
  ([`d4de0da`](https://git.platypush.tech/blacklight/yonder/commit/d4de0da2e19ead53449cc84aa6cb5b51c62f7d8a)).
- `statuses`: Add `local` visibility — posts marked `local` are readable
  only by accounts logged on this instance (never anonymous or remote
  viewers) and never federate; replies and quotes of `local` posts stay
  instance-scoped, and the composer, default-visibility setting and
  status cards expose the new audience
  ([`4577f22`](https://git.platypush.tech/blacklight/yonder/commit/4577f22be8f81d073c3215ef0ee0fe209ae56a62)).
- Honor `indexable = false` (the profile search-engine opt-out) on
  every indexing surface: profile, follow-list, status and embed pages
  carry `<meta name="robots" content="noindex">` — injected into the
  served HTML and set client-side for JS-rendering crawlers — public
  profile/hashtag feeds drop the author's items, status text search
  hides their posts (still findable by the author), and outgoing
  webmention source documents get the tag
  ([`60d140d`](https://git.platypush.tech/blacklight/yonder/commit/60d140d2e76e0e1ef8c75a3954ee56c200004c42)).

### Fixed

- `instance`: `urls.streaming_api` on the v1/v2 instance entities is
  now derived from `federation.base_url` (scheme remapped to
  `ws`/`wss`) instead of `instance.domain` — domain-split deployments
  advertise the host that actually serves `/api/v1/streaming`, and
  non-default ports/schemes are expressed correctly
  ([`9fc1c56`](https://git.platypush.tech/blacklight/yonder/commit/9fc1c56ef4b9067c9bc5ba304bfa9b577013bea4)).

## 1.0.6

### Fixed

- `blocks`: Enforce per-user account and domain blocks across reads —
  blocked or domain-blocked accounts are now hidden from status views,
  timelines, interaction lists, follow listings, notifications,
  conversations and ActivityPub object serving, and their inbound
  Like/Announce/EmojiReact activities no longer apply
  ([`95aeef7`](https://git.platypush.tech/blacklight/yonder/commit/95aeef77a88c6eebb7d2cb12a352bef596153fa4)).

## 1.0.5

### Added

- `instance`: Add `instance.single_user` personal-instance mode — visitors
  without a working session who open `/` are redirected to the configured
  local profile (`/@user`); signed-in users keep the normal home timeline.
  Exposed to the SPA as `yonder.single_user` on the instance entities
  ([`9f049a0`](https://git.platypush.tech/blacklight/yonder/commit/9f049a0d3b07bbb60647c7f2ea2f57ea96271d99)).

### Fixed

- `math`: Fix posts containing math delimiters and non-ASCII text
  panicking — the failure also wedged retries on a stale idempotency
  reservation, now treated as abandoned after 15 minutes
  ([`b6097fa`](https://git.platypush.tech/blacklight/yonder/commit/b6097fa48dad896a748db7e67a861b8e72066c14)).
- `http`: Emit absolute URLs in pagination `Link` headers — clients like
  Phanpy (masto.js) parse link targets with `new URL()` and rejected
  Yonder's relative paths, failing to load timelines
  ([`cd06edb`](https://git.platypush.tech/blacklight/yonder/commit/cd06edbf2533f0cf675c82fe54d5620190d97b27)).
- `math`: Use paper-style numbered links (`(1)`, `(2)`, …) as the
  fallback for rendered formulas instead of the raw LaTeX link text, and
  apply the formula styles globally so quotes, embeds and conversations
  render — and hide — them consistently
  ([`44d3293`](https://git.platypush.tech/blacklight/yonder/commit/44d32934f5eeb8570e71170a753aa5b318287666)).

### Changed

- `docs`: Update the table of contents in `README.md` and `INSTALL.md`
  ([`f18d79d`](https://git.platypush.tech/blacklight/yonder/commit/f18d79d60f3e266a331e253d2a3d8a83b808e903)).

## 1.0.4

### Added

- `markdown`: Render inline `![alt](url)` images in posts and federate them
  as ActivityPub image attachments
  ([`599cda5`](https://git.platypush.tech/blacklight/yonder/commit/599cda5e79feda652fb69d7ae2fdb213551bd4b7)).
- `math`: Render LaTeX formulas (`$…$`, `$$…$$`, `\(…\)`, `\[…\]`) to inline
  images through a configurable external renderer command — real LaTeX
  (tectonic/pdflatex), MathJax or KaTeX all work via the stdin→PNG contract.
  Formulas become real media attachments that federate as standard images
  to clients without formula support, with a linked LaTeX-source fallback
  for clients that strip `<img>`; formula rows are hidden from the
  on-screen media gallery since they already render inline. Disabled by
  default — see `[math]` in `config.toml.example`
  ([`b2c871f`](https://git.platypush.tech/blacklight/yonder/commit/b2c871ff02dc7d7abee6d7adb884d8ac0bf8a277)).

### Fixed

- `timelines`: Keep local statuses visible when domain blocks are present
  ([`aa01f58`](https://git.platypush.tech/blacklight/yonder/commit/aa01f5846a7ff76a1b8650a9b67b48db9b91e7d5)).
- `status`: Keep media and link previews behind content warnings
  ([`e5f82b5`](https://git.platypush.tech/blacklight/yonder/commit/e5f82b51fd696adda47172a6d06a083a5d36edb9)).
- `previews`: Reject media URLs as embed players
  ([`3136813`](https://git.platypush.tech/blacklight/yonder/commit/31368135d3907c7280c80ab710abd053c4fca2c8)).
- `ap`: Treat type-only `Image`, `Video`, and `Audio` ActivityPub attachments
  as media kinds, preserving inline images from SocialHome/PyFed
  ([`994f2c3`](https://git.platypush.tech/blacklight/yonder/commit/994f2c3be8a9d9bc8f5436656745d90f12077c3e)).
- `math`: Fix multi-line `$$…$$` formulas rendering as literal LaTeX or
  corrupted single lines — formulas are now extracted from the raw source
  before Markdown/plain-text rendering, preserving `aligned` environments,
  `\\` row separators and backslash spacing commands verbatim.

### Changed

- `docs`: Move the installation guide to `INSTALL.md`
  ([`5d358c1`](https://git.platypush.tech/blacklight/yonder/commit/5d358c1456cd0ab1d35bb5fe58f18d59f88649b5)).

## 1.0.3

### Added

- `layout`: Add a Compose shortcut to the middle of the mobile bottom
  navigation bar, replacing the duplicate profile link
  ([`f9e0e70`](https://git.platypush.tech/blacklight/yonder/commit/f9e0e7013fe28f67684f91541d0cff5ee3455ac1),
  [`d704211`](https://git.platypush.tech/blacklight/yonder/commit/d7042112c9021bc15fc497a8edfea181d57d8ca6)).
- `ci`: Build release artifacts once per tag and publish a GitHub release
  ([`681b00e`](https://git.platypush.tech/blacklight/yonder/commit/681b00e59d10b27098f9f29e5577742582ee835c)).

### Fixed

- `theme`: Persist the theme toggle via the settings store
  ([`c57a12d`](https://git.platypush.tech/blacklight/yonder/commit/c57a12d5a047babc36d7ba0816b43ca815c9f9cf)).
- `oauth`: Accept a trailing slash on `/oauth/authorize`
  ([`3e25778`](https://git.platypush.tech/blacklight/yonder/commit/3e257789d51b377c7abf662fc0283194a19f1fd7)).

### Changed

- `docs`: Add an architecture overview and link it from the README
  ([`81f9f88`](https://git.platypush.tech/blacklight/yonder/commit/81f9f887c67d35c97fbfbddaa37122d2d320b966)).

## 1.0.1

### Added

- Publish `quoteAuthorization` when accepting a `QuoteRequest`
  ([`d924240`](https://git.platypush.tech/blacklight/yonder/commit/d9242404276dc876fbf3d9e98d2d27926d63e746)).

### Fixed

- `compose`: Show an "Updated" toast with an Open link after edits
  ([`cdb29eb`](https://git.platypush.tech/blacklight/yonder/commit/cdb29eba11785e5a8a546292a0fcd1b2995ed301)).
- `auth`: Sync settings on restore to apply compose defaults
  ([`6c94cd7`](https://git.platypush.tech/blacklight/yonder/commit/6c94cd720ede0a9e5956b5a3d025644c5d2316f9)).

## 1.0.0

First public release of Yonder! 🎉
