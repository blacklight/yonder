# Instance metadata & the `/about` page

Public instance information and the SPA's `/about` surface — all
anonymous-eligible.

## Endpoints

- `GET /api/v1/instance` — Mastodon's v1 shape: `uri`, `title`,
  `description`, `short_description`, `email`, `version`,
  `urls.streaming_api`, `stats` (`user_count`, `status_count`,
  `domain_count`), scalar `registrations`/`approval_required`/
  `invites_enabled`, `configuration`, `contact_account`, `rules`,
  `thumbnail` (URL string, null when unset), plus the Akkoma-style
  `pleroma` capability block.
- `GET /api/v2/instance` — the v2 shape: `domain` instead of `uri`,
  `source_url`, `registrations` as an object, `usage.users.active_month`
  (local authors with a status in the last 30 days), `thumbnail` as a
  Mastodon-4.x `{url, blurhash, versions}` object, `icon` as a
  `[{src, size}]` list, `contact` `{email, account, name, url}`.
- `GET /api/v1/instance/extended_description` — the long-form
  `instance.extended_description` text; 404 when unset (Mastodon
  semantics).
- `GET /api/v1/instance/peers` — known remote domains, gated by
  `instance.peers_api_enabled` (404 when off).
- `GET /api/v1/instance/domain_blocks` — public moderated-servers
  listing (`domain`, `severity`, `comment`), gated by
  `instance.expose_moderated_instances` (404 when off). The SPA hides
  the section on a 404.

Both entities also carry a `yonder` extension block. It exposes
`single_user` (see below), feature gates such as `events_enabled`,
`groups_enabled`, `directory_enabled` and `directory_local_enabled`,
and the events geocoding/map provider choices. The Akkoma-style
`pleroma.features` list gains `"events"` when `[events] enabled` — the
SPA hides the composer event type, the `/events` navigation entry and
the profile Events tab when it's absent (and `yonder.events_enabled`
mirrors the flag for programmatic checks). See [events.md](events.md)
for the `[events]` configuration surface and [profile.md](profile.md)
for the directory semantics.

## Instance statistics

`stats.user_count`, `stats.status_count` and `stats.domain_count` are
shared through the `instance:stats` Redis cache entry rather than
recounted for every request. The `InstanceStatsRefresh` job
(`instance.stats_refresh_schedule`, default `0 */3 * * *`) recomputes
them every three hours when the schedule is enabled; the cached value
is kept for four hours so queueing and retry delay does not push the
count back onto a request. Setting the schedule to `""` disables the
pre-calculation — a cache miss still computes the same query inline as
a fallback.
`yonder run-job instance_stats_refresh` forces a refresh immediately.

## Domains: the acct domain vs the federation origin

`instance.domain` and `federation.base_url` can name different hosts —
the Mastodon `WEB_DOMAIN`/`LOCAL_DOMAIN` split.

- **`instance.domain`** is the *acct identity*: local handles render as
  `@user@{instance.domain}`, WebFinger answers `acct:` resources for it,
  and it feeds `uri`/`domain` on the instance entities,
  `urls.streaming_api`, the WebAuthn `rp_id` and the TOTP enrollment
  issuer. It is a bare hostname (no scheme, no path) — Yonder does not
  require it to be the host the app is served on.
- **`federation.base_url`** is the *federation origin*: actor ids,
  inbox/outbox endpoints and object URLs are minted under it
  (`{base}/ap/users/{username}`, `{base}/ap/actor`, …). It defaults to
  `https://{instance.domain}`; set it explicitly whenever the two
  differ, and for `http` dev or containerized setups.

Example — app served on `social.example.com`, handles advertised as
`@user@example.com`:

```toml
[instance]
domain = "example.com"

[federation]
base_url = "https://social.example.com"
```

With that split:

- WebFinger for `acct:alice@example.com` is answered at
  `https://example.com/.well-known/webfinger`, but the actor document
  it links to lives at `https://social.example.com/ap/users/alice`.
  The reverse proxy must therefore forward `/.well-known/webfinger`
  (plus `/.well-known/host-meta`, `/.well-known/nodeinfo` and
  `/nodeinfo/*` for compatibility) on the handle domain to Yonder.
- Both names count as "this instance" for `/@user@domain` profile
  paths and local-URL detection (`activitypub::own_domain`), so either
  spelling resolves. Feed discovery (`<link rel="alternate">`) and
  `rel="me"` injection match `instance.domain` only.
- `urls.streaming_api` on both instance entities is derived from
  `federation.base_url` — the host actually serving the app — with the
  scheme remapped `https`→`wss`/`http`→`ws`, so clients dial the
  federation origin, not the handle domain.

Caveats:

- Actor ids are provisioned once, at account creation, from
  `base_url`; changing it later does not rekey existing actors — pick
  the origin before users register.
- `yonder instance set-domain` (and `config set instance.domain`)
  change only the acct domain.

## Single-user redirect

`instance.single_user` puts the instance in personal-instance mode:
when it names a valid local username, visitors **without a working
session** who open `/` are redirected to that profile
(`/@<user>`) instead of the public landing feed. Signed-in users keep
the normal home timeline, and only the root route is affected — every
other public page (`/explore`, `/tags/…`, `/about`, permalinks) still
works anonymously.

The value must pass the same username rules as registration
(`[a-zA-Z0-9_]`, length ≤ `content.max_username_length`, not reserved);
blank/whitespace clears the setting. It is admin-writable through the
settings overlay like any other `instance.*` key, and it is exposed to
the SPA as `yonder.single_user` (`null` when unset) so the redirect
decision is made client-side — page loads carry no bearer token, so
the server cannot distinguish a signed-in browser from an anonymous
one.

## `rules` and `contact`

`instance.rules` is a string list in config but serializes as
Mastodon Rule entities (`{"id": "1", "text": "…"}`) in both versions —
that is the shape registration forms and the `/about` page number.

`instance.contact_url` pointing at a local profile
(`{base}/@user` or `{base}/users/{user}` on this instance's own host)
resolves to a full Account entity for `contact.account` (v2) /
`contact_account` (v1). Remote or unparseable values leave it `null`;
the v2 `contact.name`/`contact.url`/`contact.email` extensions still
let the page render an "administered by" block.

## Branding assets

`instance.logo_path` and `instance.banner_path` are filesystem paths
(e.g. `/var/lib/yonder/logo.png`), not media-store keys. They are
served at `GET /api/v1/instance/logo` and `GET /api/v1/instance/banner`
— read off disk per request so an overlay path change or a replaced
file takes effect without a restart. Only known image extensions get
an image MIME (png/jpg/jpeg/webp/gif/svg/avif/ico; anything else is
`application/octet-stream`), SVGs are sandboxed with
`Content-Security-Policy: default-src 'none'`, and responses cache for
5 minutes (`public, max-age=300` — the URL is stable while the file
beneath it may change, so never `immutable`). Unset or unreadable
paths 404, and the entities only advertise asset URLs that resolve.

## The `/about` page

`frontend/src/pages/AboutPage.vue` follows Mastodon's layout:

- **Hero** — `thumbnail.url` banner, `icon[0].src` logo, title +
  domain, `short_description`/`description` tagline, and a
  sign-up/sign-in CTA shown to anonymous visitors while
  `registrations.enabled` (closed-registration instances keep the
  sign-in link only).
- **Stats band** — `usage.users.active_month` followed by the v1
  `stats` counters.
- **About this server** — `extended_description` when configured,
  falling back to the short description. Both pass through
  `sanitizeHtml` before rendering.
- **Server rules** — numbered list from `rules`.
- **Administered by** — the resolved `contact.account` rendered as a
  profile link with avatar, else the configured
  `contact.name`/`contact.url`/`contact.email`.
- **Moderated servers** — the public `domain_blocks` listing with
  localized severity labels (`noop`/`silence`/`suspend`), hidden when
  the endpoint 404s.
- **Footer** — `version`, `languages` and the `source_url` link.
