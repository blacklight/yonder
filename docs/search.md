# Search

Mastodon-compatible search over accounts, statuses and hashtags —
trigram matching by default, remote FQN/URL lookup with caching, and
the social-graph/discoverability filters applied everywhere.

## Endpoints

| Route | Auth | Notes |
|---|---|---|
| `GET /api/v2/search` | optional | v2 shapes (Tag objects) |
| `GET /api/v1/search` | optional | v1 shapes (hashtags as strings) |

Parameters: `q` (required), `type` (`accounts` / `statuses` /
`hashtags`; `groups` is a Yonder extension), `resolve`, `following`,
`account_id`, `group` (Yonder extension), `offset`, `limit`
(default 20, max 40), `exclude_unreviewed` (accepted, no-op).
Pagination is **offset-based** — no `Link` headers.

- Anonymous search is allowed when `search.unauthenticated_enabled`
  (default `true`); authenticated callers need the `read:search` scope
  (base `read` covers it).
- Rate-limited under the `search` bucket.
- **Autocomplete** is the same endpoint — the frontend calls
  `?type=accounts|hashtags&limit=5&resolve=false`; account and tag
  matching runs in prefix mode when `type` is set and `q` is a plain
  word.

## Query classification (`q`)

| Shape | Kind | Behavior |
|---|---|---|
| `https://…` | URL | Local/known-row lookup, then remote fetch per `resolve` |
| `@user@domain` / `user@domain` / `!group@domain` | FQN | Exact account match, then WebFinger resolve per `resolve` (`!` restricts results to Group actors) |
| `#tag` | Hashtag | Exact tag match (prefix in autocomplete mode) |
| anything else | Text | Substring match across all three buckets |

## Remote lookup and caching

Remote resolution requires the full gate chain: **authenticated
caller + `resolve=true` + `search.remote_fetch` + federation up**
(`state.ap`). Mastodon ignores `resolve` for anonymous callers, and so
does Yonder. Under an active federation allowlist, non-listed domains
are additionally excluded from cached results and cannot be resolved.

- **FQN** (`@user@domain` or `!group@domain`): the cached `accounts`
  row wins when present; otherwise WebFinger via pubby's SSRF-guarded
  client, a bare `accounts` stub upsert (shared with mention resolution
  in `activitypub::lookup`), and a `RemoteActorFetch` job to enrich it.
  A `!`-prefixed query is community intent: it restricts account
  results to Group actors on every path — the cached exact match never
  surfaces a same-named user, and the WebFinger resolution binds only
  `rel=self` links whose properties mark them `Group` (on both the
  `acct:!name@domain` and plain `acct:name@domain` resources), failing
  closed when no link is marked. The same sigil rule applies to partial
  account text queries (autocomplete): `!ru` is matched as `ru` and
  restricted to Group actors rather than literally matching a leading
  exclamation mark. A query consisting only of the sigil (`!`) is a
  422 validation error rather than an empty-term all-groups search.
  Pubby answers `https://{domain}/@{username}` when WebFinger fails —
  that fabricated guess is treated as a miss: no stub row, and the
  failure is negatively cached.
- **URL** (`https://…`): local `@{user}`/`@{user}/{id}` and
  `/ap/users/…` path shapes resolve directly (a local miss never
  triggers a remote fetch); cached remote rows match `statuses.uri`/
  `url` or `accounts.actor_id`/`url`; unknown remote URLs take a
  **signed GET** (instance-actor key material, so `authorized_fetch`
  servers answer). The fetch follows validated redirects, and trust
  is evaluated against the URL that *served* the document — the last
  redirect hop — so domain-split servers that redirect web permalinks
  to their canonical AP domain (e.g. a blog domain 302ing to the
  fediverse domain) resolve on first lookup. A fetched document is
  only trusted when it provably belongs to the host it came from:
  actor documents must have `id` on the serving origin (a redirected
  alias like a renamed profile's old `/@user` URL qualifies); notes
  must have `id` on the serving origin and an `attributedTo` on that
  same origin. A redirect landing back on this instance resolves
  locally instead of materializing our own objects as remote. Actor
  rows key on the document's claimed `id` — a row stored under a stale
  or fabricated URI is rekeyed onto the canonical `id` (or releases
  the claimed username when the canonical row already exists), so a
  later fetch of the real actor URI can't collide with a phantom
  alias. Trusted actors go through
  `upsert_remote_actor_row`; trusted objects (the same set the
  inbound pipeline materializes: `Note`/`Question`/`Article`/`Page`
  plus `Audio`/`Video`/`Event`) are wrapped in a synthetic `Create`
  and run through the inbound `posts::remote` pipeline — the instance
  "learning" a post behaves exactly like receiving the `Create` in
  the inbox. When the fetched document is itself an *activity* (some
  servers — Songhive/Funkwhale `/activities/…` URLs — serve a
  `Create`/`Listen` rather than the bare object), an inline `object`
  is descended one level under the same trust rules.
- **Threadiverse permalinks**: Lemmy/PieFed comment permalinks of the
  exact numeric shape `/post/{post}/{comment}` are rewritten to
  `/comment/{comment}` and that AP spelling is fetched before the
  original URL. The shape rule is host-agnostic — Yonder does not
  require the host to identify as Lemmy or PieFed first.
  `/c/{name}`, `/u/{name}`, `/post/{id}` and
  `/comment/{id}` pass through unchanged. When neither the rewritten
  nor original URL serves a materializable AP document, the original
  is fetched once as HTML and
  `<link rel="alternate" type="application/activity+json">` is parsed.
  The alternate must use HTTP(S), share the fetched page's **origin**
  (scheme, host and port), not point back at this instance, and pass
  the same domain-block check; it is then fetched through the signed,
  SSRF-guarded client under the response-size cap. All of these remote
  attempts share one 4-second interactive wall-clock budget, so a dead
  host cannot multiply the lookup latency by the length of the
  fallback chain.
- The signed fetch is triggered by an authenticated query, so the
  instance actor's signature is disclosed to any host a user names;
  targets are bounded by the federation client's SSRF guard
  (`federation.allow_private_targets` must stay off in production)
  and the `search` rate-limit bucket.
- **Negative lookups** (failed fetches, unresolvable FQNs, non-entity
  or untrusted documents) are cached in Redis
  (`search:neglookup:*`) for 10 minutes. Remote URL lookups are also
  suppressed while the domain's bulk federation circuit is open, before
  any signed or unsigned fetch is attempted. A URL lookup whose fallback
  chain is cut short by the shared 4-second deadline is not cached as a
  negative: one or more attempts may not have completed, so an immediate
  retry is allowed to resume the full chain.
- Resolved hits bypass the discoverability filters (an exact FQN/URL
  is an explicit ask) but never the social-graph exclusions or the
  group-only filter: a blocked/muted/domain-blocked or suspended actor
  is filtered even from an exact URL lookup, and a resolved Person is
  not returned by `type=groups`/`group=true`. A first-time remote group
  resolved only through WebFinger is stored as `Person` until the actor
  enrichment job runs, so it is not returned by a group-only query in
  that interim state. The resolved status still
  passes the caller visibility check before it's returned. Lookups are
  single-hit: they answer page one only (`offset > 0` → empty).

## Filtering

Every query composes:

- **Liveness**: `accounts.suspended_at`/`deleted_at` hidden
  everywhere; `domain_blocks` with `action='suspend'` hides remote
  actors everywhere and `limit`/`remove_from_timeline` hides their
  statuses (public-scope semantics, same as timelines).
- **Social graph** (authenticated viewers): blocks in either
  direction, unexpired mutes, per-user `account_domain_blocks`.
- **Discoverability**: `accounts.discoverable = false` hides accounts
  from text search — except accounts the caller follows and exact
  FQN/URL matches. (`users.indexable` is the search-*engine* opt-out —
  it does not affect this instance's own search.)
- **Author opt-out**: `users.include_public_posts_in_search = false`
  hides that author's statuses from everyone but the author themself.
- **Visibility**: anonymous callers see `public`/`unlisted` only;
  viewers additionally see `local` posts and `followers_only`/`private`
  from authors they follow and `direct` posts that mention them.
  Reblogs are excluded from text matching (the original is searchable
  itself).
- **Group-only accounts**: `type=groups` or `group=true` restricts
  account results to Group actors (`actor_type='Group'`). `type=groups`
  is a Yonder extension that folds into the accounts bucket, so
  Mastodon clients can keep using `type=accounts` unchanged. `group`
  only applies when account results are requested; with
  `type=statuses` or `type=hashtags` it has no effect. Group-only FQN
  resolution uses the same fail-closed Group-only WebFinger binding as
  a `!` query, even when the query is written in the plain `@` form.

## Matching details

- **Accounts**: substring `ILIKE` over `username` and `display_name`
  (trigram indexes). A bare plausible domain (`example.com`) also
  exact-matches `accounts.domain`; domain *substring* matching is
  deliberately not done — at fediverse scale it matched hundreds of
  thousands of cached remote actors. Autocomplete (`type=accounts`)
  uses case-insensitive `lower(...) LIKE 'q%'` prefix matching backed
  by btree pattern indexes (migration 0056). Ranking: exact username
  first, locals before remotes, then `similarity()` over username +
  display name. A leading `@` on a text query is stripped (Mastodon's
  behavior).
- **Statuses**: `ILIKE '%q%'` over `content` and `spoiler_text`
  (trigram indexes from migration 0003). `content` holds plain text
  for every row — for remote statuses it's `source.content`, or the
  object's HTML converted to text when no `source` is present.
  `account_id` scopes the search to one author (404 for a missing
  account).
- **Hashtags**: `lower(tags.name)` — exact for text queries, prefix
  (`text_pattern_ops` index, migration 0018) in autocomplete mode.
  Tags only surface when the caller can see ≥1 carrying status.

## Index backend

`search::index::SearchIndex` is the pluggable seam
(`search_accounts`/`search_statuses`/`index_*`/`remove_*`). Two
backends exist:

- **`PostgresIndex`** (default): delegates to the trigram/`ILIKE`
  queries above; `index_*`/`remove_*` are no-ops — the DB *is* the
  index.
- **`ElasticsearchIndex`**: selected automatically when
  `search.elasticsearch_url` is set (plain ES or OpenSearch — the wire
  protocol is identical). It serves `search_accounts`/`search_statuses`
  by querying ES for candidate ids, then re-running the same Postgres
  query restricted to `id = ANY($n)` — **Postgres remains the
  authorization authority**: liveness, visibility, blocks/mutes,
  domain blocks, discoverability and author opt-out are all enforced
  there, so the index can never leak a document Postgres would hide.
  Hashtags always use the Postgres path.

### ES indices

Two indices are created lazily on first use (and by the backfill job):

| Index | Doc id | Text fields |
|---|---|---|
| `{prefix}-statuses` | status id | `content`, `spoiler_text` |
| `{prefix}-accounts` | account id | `username`, `display_name`, `domain` |

`{prefix}` is `search.elasticsearch_index_prefix` (default `yonder`).
Docs also carry filterable metadata (`account_id`, `visibility`,
`tombstone`, `reblog_of_id`, `created_at`) for future query tuning.

### Keeping the index in sync

Every committed status/account write enqueues a
`search_index_sync` job (`{"entity","id","op":"index"|"remove"}`) on
the `bulk` queue — enqueueing is best-effort and never fails the
write; the job is idempotent (re-indexing is an upsert, removal of a
missing doc is a no-op). Covered paths: local create/edit/publish/
tombstone, remote materialize/update/delete, webmention replies,
registration, profile updates, remote actor upserts (incl. stubs) and
account purge. The job is a no-op unless `elasticsearch_url` is set.

### Bulk backfill

`SearchIndexBackfill` (`search_index_backfill`) cursor-paginates
statuses/accounts in batches of 500 and `_bulk`-indexes them, then
re-enqueues itself until done. Seed or rebuild with:

```sh
yonder run-job search_index_backfill --payload '{"entity":"all"}'
# or one entity at a time:
yonder run-job search_index_backfill --payload '{"entity":"statuses"}'
yonder run-job search_index_backfill --payload '{"entity":"accounts"}'
```

`{"entity":"all"}` is safe to re-run — it is the reconciliation path.
Set `search.reindex_schedule` (5-field cron, e.g. `"0 5 * * *"`) to
enqueue a full backfill periodically and catch any write path the
sync hooks miss (e.g. imports). The schedule is only registered when
`elasticsearch_url` is configured.

ES is a *candidate pre-filter*, not the result set: matching is
`multi_match`/`match` scoring capped at `MAX_CANDIDATES` (5000), after
which Postgres applies all filters and ordering. On a very large
corpus a query can under-return (candidates are top-N by score) —
raise it in code if needed; correctness never depends on ES alone.

## Response shape

`{ "accounts": [], "statuses": [], "hashtags": [] }` — Account and
Status are the standard entities; v2 hashtags are Tag objects with an
empty `history` (trending is epic 20) plus a `yonder.statuses_count`
extension carrying the lifetime count of statuses the caller can see.
