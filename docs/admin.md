# Admin panel backend

Everything here is also available from the `yonder` CLI (`config`,
`instance`, `user`, `domain-block`, `domain-allow`, `relay`, `emoji`,
`frontend`, `run-job`) — see `docs/cli.md`.

## Settings overlays

`GET /api/v1/yonder/admin/settings` lists every config key with
`toml_path`, `env`, `value`, `source` (`overlay`/`env`/`default`),
`default`, `requires_restart`, `sensitive`, `writable`. `?section=`
filters to a top-level section.

- `GET /api/v1/yonder/admin/settings/{key}` — one key (dotted TOML
  path in the URL segment).
- `PUT …/{key}` `{value}` — validate + store a `config_overlays` row;
  the effective config reloads immediately.
- `DELETE …/{key}` — remove the overlay (idempotent).

Read-only sections (`server`, `database`, `redis`, `jobs`) are listed
but reject writes with 403. Secret keys (`database.url` and
`redis.url`, which carry passwords, plus `auth.secret_key`,
`email.smtp_password`, `http.vapid_private_key`, the translation API
keys, the S3 credentials) are write-only: reads return
`set: true/false`, while `value` and `default` are `null`. Audit
details are redacted, and 422 messages for secret keys do not echo
the submitted value.

Overlay writes and reloads are serialized, so the live config always
reflects the latest stored overlays.

`requires_restart` marks keys consumed by startup-built structures
(CORS, rate-limit buckets, `MediaStore`, `Dispatcher`, `ApCore`, cron
schedules). Everything else takes effect live via the hot-swapped
`AppState::config()` snapshot.

The `[events]` section (feature flag, authoring limits, `map_provider`,
reminder sweep schedule, `[events.geocoding]` provider incl. the Google
API key) is overlay-writable; see [events.md](events.md).

## Audit log

`GET /api/v1/admin/audit_log` (admin-only; Mastodon's equivalent is
`/api/v1/admin/action_logs`). Filters: `action` (prefix),
`actor_account_id`, `target_type`, `target_id`, `since`/`until`
(RFC 3339). `max_id`/`min_id`/`limit` keyset-paginate (limit capped at 40);
`Link` headers carry cursors. A malformed `actor_account_id`, `target_id`,
`since` or `until` is a 422, not a dropped filter. `action` is a
literal prefix (`_` and `%` do not act as wildcards).

Each admin mutation writes one audit row after its effect. If the
process dies between the effect and the audit insert, the effect is
not audited. Effects and audit rows are not in one transaction
across the database, Redis and the job queue.

## Domain block CSV

The `/admin/domain-blocks` panel can export the current instance blocklist
and import a CSV back. The wire endpoints are
`GET /api/v1/admin/domain_blocks/export` and
`POST /api/v1/admin/domain_blocks/import`; the CSV is Mastodon-compatible
and also accepts the headerless domain lists commonly used with
Pleroma/Akkoma. The same import is available to operators as
`yonder domain-block import <PATH> [--overwrite]`. The panel can also
fetch public limitations from another instance's `domain_blocks` endpoint —
or Pleroma/Akkoma instance metadata — and lets the operator choose rows,
severity and public reason in a modal before importing. See
[moderation.md](moderation.md#instance-domain-blocks) for the exact format
and merge semantics.

## Domain allow CSV

The federation allowlist has the same transfer surface:
`GET /api/v1/admin/domain_allows/export` and
`POST /api/v1/admin/domain_allows/import` (Mastodon's `#domain`-headed
CSV; headerless domain lists are accepted too). While any allow entry
exists the instance only federates with the listed servers, and the
allowlist is mutually exclusive with the domain blocklist — writes on
either side are refused while the other is in use. These endpoints expose
only `domain_allows` rows; entries configured directly through
`federation.allowed_instances` still enforce but are not listed or
exported. See [moderation.md](moderation.md#federation-allowlist).

## Relays

`GET`/`POST /api/v1/admin/relays`, `POST /api/v1/admin/relays/{id}/authorize`,
`DELETE /api/v1/admin/relays/{id}` — Mastodon-style relay
subscriptions (FEP-ae0c). Rows carry `id`, `inbox_url`, `state`,
`created_at` and `updated_at`; the list and the `authorize` response
also carry `follow_delivery` — the delivery-ledger status of the in-flight
Follow (`state`: `pending`/`sent`/`failed`, `attempts`,
`next_attempt_at`, `last_error`; null when there is no Follow or no
ledger row yet). The relay protocol state and the Follow's transport
state are orthogonal: a `requested` relay can be queued for delivery,
delivered and awaiting the relay's answer, retrying after a transient
failure, or permanently refused (e.g. HTTP 403 from a relay that does
not allow this instance) — the admin UI composes the two.

Lifecycle: a new relay is `pending`; `authorize` sends a `Follow`
(object = the Public pseudo-collection, no addressing) from the
instance actor to the relay inbox and moves the relay to `requested`.
The relay's `Accept` — matched against the stored
`follow_activity_id`, and only honored from the relay inbox's own
authority — moves it to `accepted`, where public-post fan-out starts
(`federation.allow_relays` gates globally); its `Reject` moves it to
`rejected`. `authorize` also works on a `requested` relay (re-send the
Follow — the relay may have missed the first one) and on a `rejected`
relay (retry after the relay changed its mind); each attempt carries a
fresh Follow URI, so a stale response cannot settle the new request.
Removing a subscribed relay sends `Undo(Follow)` (the original Follow
embedded) to the relay inbox best-effort.

Deliveries to an accepted relay's inbox carry an LD-Signature
(`RsaSignature2017`) signed by the delivering local actor for the
relayable activity types (`Create`, `Update`, `Delete`, `Move`), so
the relay can attribute the content without refetching.

## Account index and provisioning

`GET /api/v1/admin/accounts` (moderator+) is Mastodon's admin account
index: `origin` (`local`|`remote`), `status` (`active`|`pending`|
`disabled`|`silenced`|`suspended`) and the individual flags
(`local`, `remote`, `staff`, `suspended`, `disabled`, `silenced`,
`pending`, `active`) AND together; `username`, `display_name`,
`email` are escaped case-insensitive substring matches (`%`/`_`
match literally), `by_domain` is exact, `role` (Yonder extension) is
exact, and `search` (Yonder extension) ORs one term across username,
display name and email. Unknown `origin`/`status`/`role` values are
422s — a dropped filter would widen the result set. Rows are
`Admin::Account` entities newest-first; `max_id`/`min_id`/`limit`
keyset-paginate and `Link` headers carry cursors (filters included).

`POST /api/v1/admin/accounts` (admin-only) creates a local account —
the API twin of `yonder user create`. Body: `username`, `email`,
`password`, optional `role` (`user` default), `skip_verification`
(implied for staff roles), `locale`. Registration mode does not
apply; the response is the new `Admin::Account`.

`DELETE /api/v1/admin/accounts/{id}` (admin-only) is the REST alias
for `action` with `type: "delete"` — same last-active-admin guard,
same audit row, same immediate-purge pipeline. Self-targets are
rejected (422).

## User actions

`POST /api/v1/admin/accounts/{id}/action` now also accepts
`disable_2fa`, `verify_email`, `require_password_reset`.
`POST …/reset_password` returns a one-time link (mailed when
`email.send_password_reset` is on); `POST …/email_reset` always mails
it (payload `force` bypasses the class flag). Both are moderator+ and
reject self-targets. Moderators cannot mint links for admins or
moderators (403), and suspended or deleted accounts are rejected
(422). `send_email_notification` on the action endpoint now enqueues
the `account_status` mail.

The SPA serves `/auth/password-reset/{token}` as the redemption page.
It submits the token and a replacement password to
`POST /api/v1/accounts/password_reset`; the endpoint is anonymous,
validates the password before consuming the Redis token, rotates the
hash, clears `users.require_password_reset`, and revokes every existing
token and session for the account. Tokens are single-use.

Known gaps:

- `users.require_password_reset` is set by the action but not enforced
  at login. Login enforcement belongs to epic 07.
- Reset tokens ride in the queued `EmailSend` job payload until it
  runs (same pattern as registration verify-email). Accepted for now.

## Email

`GET`/`PUT /api/v1/yonder/admin/email_templates/{kind}` for
`verify_email`/`password_reset`/`welcome`/`account_status` (seeded by
migration 0021; `{{var}}` placeholders). `POST …/email/test` `{to?}`
sends inline through the SMTP transport. `EmailSend` is the real
handler now (lettre + SMTP), honouring `send_welcome`,
`send_verification`, `send_password_reset`, `send_account_status`.

Template vars: a template-shaped payload's non-envelope fields are
flattened into vars, plus `instance_name`, `user_handle` (the bare
username) and `user_display_name` (the display name, falling back to
the username — greetings should use it). Subject
and text render raw; `html_body` renders with entity-escaped values
(the template itself is trusted). Mail with an `html_body` goes out as
`multipart/alternative` carrying both the text and HTML parts. The
SMTP transport is cached per config — callers that pass a changed
`email.*` config get a fresh transport — and a warning is logged when
credentials would be sent with `smtp_tls` off. `smtp_tls` is
`"off"`/`"starttls"`/`"implicit"` (booleans map to off/starttls for
compatibility); `"implicit"` is TLS-on-connect for SMTPS servers on
port 465, `"starttls"` is the plaintext-upgrade mode for port 587. A
failed `account_status` enqueue after a moderation action is logged
but not retried.

## WebPush keys

`POST /api/v1/yonder/admin/webpush/generate_keys` mints a VAPID P-256
pair, stores it as `http.vapid_public_key`/`http.vapid_private_key`
overlays, and returns the public key. Rotation invalidates existing
push subscriptions' encryption, and `webpush_subject` must be set for
delivery (RFC 8292 `sub` claim). With all three configured, the
notification fanout enqueues `WebPushSend` jobs that deliver
RFC 8291 `aes128gcm`-encrypted payloads to each subscription's
endpoint, honoring its `data.alerts`/`data.policy`; endpoints that
answer 400/401/403/404/410 are pruned. The same mint-and-store path is
available offline as `yonder webpush generate-keys --store`; a bare
`yonder webpush generate-keys` only prints a pair (private half on
stderr) for manual install via `config.toml`, env vars, or
`yonder config set` — useful before the server has ever run.

## Frontend

`GET`/`PUT /api/v1/yonder/admin/frontend` reads/sets
`admin.default_frontend` via the overlay path.
