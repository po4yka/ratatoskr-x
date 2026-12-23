# Ratatoskr X

`ratatoskr-x` is the X account and bookmark archive bounded context for Ratatoskr. It authenticates a user through the official X OAuth flow, synchronizes bookmarks and bookmark folders, preserves normalized post content and media metadata, and publishes authoritative social-source events for indexing and analysis.

> **Status:** the service scaffold, official OAuth connection, bookmark add/remove write-back library service and official HTTP adapter, post normalization, complete and frequent bookmark scans, native-folder authority, the owner-scoped explicit browser-capture lane (queued intake, public app-only resolution with bounded retry, exactly-once reports), complete-envelope outbox facts relayed to JetStream, linked-article report consumption, Knowledge completion linkage, and the due-driven compliance/takedown application service are implemented. Knowledge owns analysis, embeddings, and search documents; X stores only exact `(social_source_id, content_digest)` completion linkage. The Field Theory import, shadow comparison and checklist run through the operator CLI `ratatoskr-x-transition`. The running service calls none of the OAuth connection, bookmark and folder sync, write-back, Knowledge completion consumption or compliance services yet, and the compliance adapter does not exist, so none of them is a live deployment claim.

> [!IMPORTANT]
> **Ratatoskr is in development.** No database holds data that has to survive a schema change.
> While this status holds, these two rules replace what the documents below plan:
>
> - the API and the database keep their first version. There is no `v2` and no later major
>   version.
> - the database has no migrations. One schema definition exists, and a schema change edits it in
>   place.
>
> Only the repository owner changes this status.

## Role in Ratatoskr

Unlike Instagram and Threads, X exposes an official user-authorized bookmark surface. Ratatoskr can therefore distinguish upstream bookmark state from a local explicit capture.

This service owns:

- X account identity;
- OAuth 2.0 Authorization Code with PKCE;
- encrypted access and refresh tokens;
- read-only bookmark synchronization;
- bookmark-folder synchronization;
- post, author, media, reply, quote, and repost representations;
- full bookmark snapshots and observed removals;
- provider rate-limit and cost budgets;
- optional bookmark write-back under separate consent;
- compliance revalidation and tombstones;
- migration from the legacy Field Theory bookmark pipeline.

It does not fetch linked articles, run LLM analyses, or own general Ratatoskr collections. Linked public URLs are delegated to `ratatoskr-extractor`; normalized source material is interpreted by `ratatoskr-knowledge`.

## Authorization model

The default connection is read-only and requests only the scopes required to identify the user and read posts/bookmarks, including offline access for background synchronization.

Write authority is separate. Adding or removing bookmarks through Ratatoskr requires a later explicit consent step and a dedicated write scope. A user who only wants local backup never needs to grant write access.

Credentials remain inside this service:

- access and refresh tokens are encrypted at rest;
- granted scopes and expiry are recorded explicitly;
- refresh and reauthorization state are auditable;
- token values never appear in events, logs, traces, or public responses;
- Platform, Telegram, Knowledge, and clients receive no plaintext X credential.

## Owned data model

The service owns the `x_archive.*` PostgreSQL schema defined in [`schema.sql`](schema.sql), applied in place with no migrations while development status forbids them. The first-version tables:

```text
accounts
users
credentials
oauth_intents
api_budget_windows
bookmark_write_authorizations
bookmark_write_consents
bookmark_write_operations
bookmark_write_audit_events
posts
post_relations
media
bookmarks
bookmark_folders
bookmark_folder_items
sync_runs
snapshots
snapshot_bookmark_items
bookmark_snapshot_authority
legacy_import_runs
legacy_import_items
legacy_shadow_reports
legacy_transition_approvals
snapshot_folder_membership_items
folder_membership_snapshot_authority
folder_membership_observations
folder_capability_limits
bookmark_incremental_state
bookmark_reconciliation_repairs
rate_limit_state
social_sources
social_source_revisions
knowledge_analysis_links
compliance_revalidation_ledger
tombstones
article_captures
post_article_links
outbox_events
inbox_events
explicit_captures
explicit_sources
```

Post and bookmark are separate entities. A post may exist without being bookmarked, and one bookmark may belong to several native folders.

### Observed bookmark time

X post creation time is not the same as bookmark creation time. Where the provider does not expose the exact save or removal timestamp, Ratatoskr uses honest observation fields:

```text
first_observed_saved_at
last_observed_saved_at
observed_removed_at
```

It never invents precise `saved_at` or `unsaved_at` values.

## Bookmark synchronization

The sync model combines frequent partial scans and periodic full snapshots.

### Frequent scan

- enumerate the newest bookmark pages within a configured budget;
- upsert new posts, bookmarks, media, and changed metadata;
- update last-observed timestamps;
- never infer removal from an incomplete traversal.

### Full snapshot

- enumerate every bookmark page successfully;
- record a snapshot identity and completion boundary;
- only after complete success, mark previously present but now absent bookmarks as removed;
- reconcile native folder membership through its own complete snapshot authority;
- preserve warnings if one optional enrichment fails.

Invariant:

> A partial bookmark scan can add or update state but cannot prove that a bookmark was removed.

This protects local history from pagination errors, cost limits, rate limits, and interrupted jobs.

## Native folders and Ratatoskr collections

X bookmark folders are upstream state. Ratatoskr collections and tags are local organization. They remain separate many-to-many relationships.

A post can simultaneously:

- be bookmarked in X;
- belong to one or more X folders;
- carry local Ratatoskr tags;
- belong to local collections;
- have a user note;
- be linked to an extracted external article.

Folder reconciliation must never overwrite local organization. A folder entity is observed only from a supported provider operation; bookmark presence, a local tag, or a local collection never creates one. Each native folder's membership has a separate staged snapshot and authority pointer: a complete traversal atomically replaces that folder's current membership, while a failed, truncated, cancelled, or rate-limited traversal leaves its previous authority intact. Added and absent memberships are retained as observations linked to the completing snapshot.

If the provider does not expose folder listing or membership reading for the connected account, Ratatoskr records that operation's capability limit and makes no empty-folder, membership-removal, or successful-snapshot claim. This is different from an observed empty complete result.

Bookmark saved state and native folder membership are therefore consistent in their authority discipline but independent in meaning: a normalized post can be bookmarked, belong to one or more native folders, and belong to local collections or tags in any combination.

## Post normalization

The normalized representation preserves:

- canonical post identity and URL;
- author identity and handle;
- regular and long-form text when available;
- publication and edit metadata;
- reply, quote, and repost relationships;
- media metadata and blob references where storage is permitted;
- resolved URL entities;
- provider-specific raw response references;
- upstream availability state.

The service publishes a common `SocialSource` contract with:

```text
platform = X
acquisition = OfficialApi
saved_authority = AuthoritativePlatformState
```

Provider-specific fields that cannot be represented in the common contract remain available through raw blob references and typed extension metadata.

## Linked articles

A post and an external article remain distinct sources:

```text
X post
├── normalized social source -> Knowledge
└── expanded external URL    -> Extractor -> Knowledge
```

Knowledge may produce a composite analysis that explicitly separates the post's claims from the article's content and preserves provenance for both.

`social.source.captured.v1` and `social.source.updated.v1` are the agreed Knowledge analysis
requests. X deduplicates them by source revision, accepts
`knowledge.analysis.completed.v1`, and links the result to that exact retained digest. Search
documents remain Knowledge-owned; X does not persist Knowledge-private analysis or search IDs.

## Compliance revalidation

`ComplianceRevalidationService` is a bounded, due-driven application seam. For each unremoved
account source whose last ledger entry predates the caller's due instant, it reserves one unit from
the existing provider-request budget and asks an official-provider adapter for a closed availability
classification. Every attempted check appends non-sensitive evidence to
`compliance_revalidation_ledger`; ambiguous, failed, scope-lost, and rate-limited checks are
`indeterminate` and have no takedown authority.

An authoritative deleted, protected, suspended-author, or unavailable result atomically updates
provider availability, marks the account source removed, records one source tombstone, and enqueues
the shared `social.source.removed.v1` fact with `reason = retention_policy`. Knowledge consumes that
fact to delete or tombstone its analysis, embedding, and search projection. Normal source
observations and delayed Knowledge completions cannot reactivate a removed source.

What runs today is the outbox relay (it delivers the stored facts to JetStream), the explicit
capture lane and the extractor-report consumer. This compliance and bookmark lane is dormant: no
service path syncs bookmarks, so there are no account sources to revalidate, and nothing calls
`ComplianceRevalidationService`. The service therefore never produces a removal from this lane; a
future runtime scheduler must call it periodically. The explicit lane has its own, narrower removal
rule: a re-capture that finds the post deleted removes the owner's explicit source (see
"Explicit browser capture"). Retention of normalized or raw provider bytes remains governed by
separate provider/legal policy; a tombstone does not assert an unconditional right to retain those
bytes.

## Write-back

The callable write-back service and official adapter support only adding and removing bookmarks for
the connected account. Each live action requires a separately activated `bookmark.write` grant and
one immutable, expiring consent bound to owner, account, action, target, approval time, and trusted
surface. The request also carries an account-scoped idempotency key whose raw value is never stored.

Execution reserves only the hard `bookmark_write` budget class immediately before provider contact.
Dry run reuses the local admission evaluator but does not consume consent, charge budget, contact X,
or change bookmark state. Confirmed writes update a known bookmark projection with distinct write
observation evidence; an unknown post remains `projection_pending`. Ambiguous provider outcomes are
durably `uncertain`, never retried blindly, and only a complete successful snapshot may reconcile
them. The append-only audit history records every reached gate, provider, projection, replay, and
terminal stage without tokens, raw bodies, authorization headers, or post content.

Capability boundary:

- no posting, liking, reposting, folder mutation, bulk mutation, or source-content-triggered write;
- no external runtime/API/UI caller is included in this repository-local change;
- a later cross-repository change must define that authenticated consent-recording surface before
  users can exercise the capability outside Rust callers/tests.

## Compliance and upstream availability

Provider content may later become deleted, protected, suspended, or otherwise unavailable. The local archive records upstream state separately from local preservation:

```text
active
deleted
protected
author_suspended
unavailable
unknown
```

The compliance service updates authoritative API-derived projections according to provider policy while preserving local audit and snapshot records under the configured retention rules.

## Rate limits and cost budgets

The connector stores account-level provider limits and uses bounded concurrency. Synchronization policy accounts for:

- endpoint-specific rate limits;
- reset timestamps and `Retry-After` behavior;
- per-run request budgets;
- full-snapshot age;
- folder-enrichment cost;
- retry backoff;
- one account's failure not blocking another account.

The service reports when a snapshot is delayed by budget or provider limits rather than silently presenting stale state as current.

## Commands and events

The service exchanges these contracts today. [`docs/ARCHITECTURE.md`](docs/ARCHITECTURE.md#x-bus-subjects) lists the subjects and durables:

```text
consumes   social.capture.requested.v1
consumes   platform.operation.reported.v1        (from the extractor)
consumes   knowledge.deletion.acknowledged.v1
publishes  platform.operation.reported.v1
publishes  social.source.captured.v1
publishes  social.source.updated.v1
publishes  social.source.removed.v1
publishes  content.capture.requested.v1
```

`KnowledgeAnalysisService` accepts `knowledge.analysis.completed.v1`, but the service binary does not consume it yet.

Events are idempotent under at-least-once delivery. Duplicate page or snapshot processing converges on the same post and bookmark records.

### Explicit browser-capture command

Platform routes an explicit X permalink through the provider-only JetStream subject `cmd.x.capture.requested.v1`. The X service accepts only the canonical `SocialCaptureRequested` command with `provider = x`, `acquisition = browser_extension`, and `saved_authority = explicit_user_capture`, and a command without a tenant is refused as a poison command because the lane is owner-scoped. This is local user intent, never an X native bookmark or Saved claim.

In one transaction the consumer claims the command in the inbox, stores an `explicit_captures` row that names the owner (the command tenant), the operation and the status id of the permalink, and queues a `platform.operation.reported.v1` report with status `queued` and stage `capture_queued`. Status ids are read from the six hosts Platform accepts: `x.com`, `www.x.com`, `mobile.x.com`, `twitter.com`, `www.twitter.com`, and `mobile.twitter.com`. A permalink that names no status is stored as `unavailable` with a terminal `failed` report in the same transaction, so the operation never hangs.

A separate worker (`PublicCaptureWorker`) then resolves the post with the official app-only call `GET /2/tweets?ids=<status id>` and a bearer token. It never reads posts, users, accounts or bookmarks that another tenant's sync stored: the shared `x_archive.posts` row is per provider id and may hold text only a different account was allowed to read, so the explicit lane publishes exactly what the public call returned for this owner. The result is stored in `explicit_sources`, keyed by `(owner, provider_post_id)`, so two tenants capturing one public post get distinct `social_source_id`s and each receives only their own `social.source.captured.v1` and `social.source.updated.v1` events. A repeated capture of the same post by the same owner re-resolves it, emits an update only when the content digest changed, and always reports success.

Every capture ends with exactly one terminal report, written in the same transaction as its outcome and guarded by `reported_at`:

| Resolution | Terminal report | Retried |
| --- | --- | --- |
| the post | `succeeded`, stage `capture_preserved`, result `social.post` pointing at `social_source:<id>` | no |
| deleted (`resource-not-found`) | `failed`, code `social.source.deleted`, not retryable; when the owner already preserved the post, the same transaction deletes the owner's `explicit_sources` row and queues one `social.source.removed.v1` (reason `retention_policy`, because the closed contract reasons have no provider-deleted value) | no |
| protected, unavailable or forbidden (`not-authorized-for-resource`, `resource-unavailable`, `client-forbidden`), malformed, or a post the shared social contract cannot represent (empty text, a control character, a handle or display name outside the grammar) | `failed`, code `social.source.unavailable`, not retryable | no |
| HTTP 402, 408, 429, 5xx, timeout or transport error | after the fifth attempt, `failed`, code `social.source.unavailable`, retryable | 30 s, 2 min, 8 min, 30 min |
| HTTP 401 or 403 for the whole request | treated as transient and counted in `x_public_capture_credential_rejected_total` | as above |

A protected or restricted post is therefore reported honestly as unavailable and removes nothing: the app-only token cannot tell the two apart, so only an authoritative deletion removes a source. No removed marker is kept, so a later capture of a restored post preserves it as a new source. A first capture of a deleted post has nothing to remove. A protected post is never served from another account's data. The credential-free `publish.twitter.com` oEmbed fallback is not implemented: `PublicPostResolver` is the seam for it.

`deploy/systemd/x.conf.example` ships the operator example for this lane and the bus (listener, bus URL, NKey seed path, bearer token path and the tuning values above); a test loads it through the configuration loader so it cannot rot. The worker needs an X developer app with read access. Provision its app-only bearer token as a file and point `RATATOSKR__PUBLIC_CAPTURE__BEARER_TOKEN_PATH` at the absolute path; the token is read once at startup and never logged. The service has a broker consumer, so it refuses to start (exit code 78) without the token rather than reporting ready while it cannot complete captures. `RATATOSKR__PUBLIC_CAPTURE__API_BASE_URL` (https only, default `https://api.x.com`), `MAX_ATTEMPTS` (5), `BATCH_SIZE` (8) and `POLL_INTERVAL_SECONDS` (2) tune the lane. `RATATOSKR__PUBLIC_CAPTURE__EXTRA_CA_FILE` is an optional absolute path to a PEM file whose certificates the public-capture client trusts in addition to the host trust store (the platform verifier is kept, never replaced). It exists for two uses: an operator behind a TLS-inspecting proxy, and the native smoke, which serves a loopback HTTPS fake whose certificate a throwaway CA issued so the success leg can run without changing the machine's trust settings. The path is validated at load (absolute, readable, at least one certificate), it applies to that client only, and leaving it unset changes nothing. A capture that ends terminally (`resolved` or `unavailable`) has its `next_attempt_at` set to its `reported_at`, so a finished row never reads like a pending retry.

Every `x_archive.outbox_events` row is a complete canonical envelope whose id is the row id: an `EventEnvelope` for `platform.operation.reported.v1` and `social.source.captured|updated|removed.v1`, and a `CommandEnvelope` carrying `ContentCaptureRequested` for `content.capture.requested.v1`. One relay publishes the unpublished rows in creation order to `evt.<event_type>` (and `cmd.content.capture.requested.v1`) with `Nats-Msg-Id` set to the row id, and sets `published_at` only after the JetStream acknowledgement. A failed publish records `attempt_count`, a content-free `last_error` class and a `next_attempt_at` backoff so a failing row never starves later rows (a pass stops at the first failed publish and logs its class; the later rows go out on the next pass). Because a failing head row is backed off while later rows still publish, a `queued` report can arrive after the same operation's terminal report, and a consumer must ignore a stale `queued` once a terminal one exists. A denied publish is only visible in the NATS server log, so an acknowledgement timeout means: check the NATS server log for a `Publish Violation`. A relay that keeps running but cannot publish leaves readiness: `/health/ready` answers `503` while a publishable row has been refused three times (or refused once and is older than 300 seconds) and recovers when no such row is left, and `x_outbox_relay_unhealthy_total{class}` counts the transition. The relay never stops or exits the process for it. A body larger than the connected server's `max_payload` (less 1 KiB) can never be delivered, so the relay sets `undeliverable_at` on the row, counts it in `x_outbox_undeliverable_total{class}`, never selects it again, and publishes the next row in the same pass; an undeliverable row never counts against readiness. The deployed ACL for the X identity is the single reviewed stanza in `platform/deploy/nats/ratatoskr.conf`; `deploy/nats/identity.conf` is this service's copy of it, which `services/x/tests/bus_identity.rs` enforces on a private broker. The stanza lets the identity subscribe only to `_INBOX_x.>`, so `services/x/src/bus.rs::connect_bus`, the one function that opens the broker connection, sets the inbox prefix `_INBOX_x`. A build without the prefix cannot complete a JetStream request under that ACL (the call times out), so reload NATS and deploy the services of one snapshot together.

The service also consumes the extractor's `platform.operation.reported.v1` through the Edge-provisioned durable `ratatoskr_x_extractor_reports` and completes linked-article captures; reports from other producers or for unknown operations are acknowledged and ignored. Any of the bus tasks (the three consumers, the capture worker and the relay) returning before an orderly shutdown flips `/health/ready` to `503` and ends the process with a failure exit code.

A `social.source.removed.v1` fact is kept until Knowledge acknowledges it (XR-021 CONTRACTS.md R5-11). The `ratatoskr_events` stream drops its oldest messages after 7 days or at 1 GiB, so marking a removal published at the JetStream acknowledgement is not enough. When the relay marks a removal published it arms `next_resend_at = published_at + RATATOSKR__TOMBSTONE__RESEND_AFTER_SECONDS` (default 600, allowed 30 to 86400). A due unacknowledged removal is published again, byte for byte, under the same `Nats-Msg-Id`, and its next wait doubles up to `RATATOSKR__TOMBSTONE__RESEND_CAP_SECONDS` (default 21600, at least the first delay, at most 604800); it never stops by count. The events stream collapses a repeated message id inside its 120 second duplicate window, so a delay below that is a no-op at the broker and the 600 second default is deliberate. The service consumes `knowledge.deletion.acknowledged.v1` through the Edge-provisioned durable `ratatoskr_x_deletion_acks` (filter `evt.knowledge.deletion.acknowledged.v1`, explicit acks, 30 second ack wait) and sets `acknowledged_at` and `ack_outcome` on the removal whose id and tenant match. A `refused` outcome also stops the resend, raises an ERROR log line with ids only and increments `x_tombstone_refused_total`: the data stays in Knowledge and an operator must look. An acknowledgement that names no removal of this service is acknowledged and ignored, and a message that is not a valid acknowledgement from `ratatoskr-knowledge` is terminated. `x_unacknowledged_tombstones` and `x_oldest_unacknowledged_tombstone_age_seconds` are served on the operator listener; readiness does not depend on them, because a Knowledge outage must not make X unready. A `before delete` trigger on `x_archive.outbox_events` refuses to delete a removal that has no `acknowledged_at`.

Platform pre-provisions the fixed `ratatoskr_x_browser_capture` pull durable. X connects with its own NKey seed path (`RATATOSKR__BUS__NKEY_SEED_PATH`) and requires a credential-free `RATATOSKR__BUS__URL`; its identity may read consumer information, pull only the durables named in the ACL, and acknowledge only its deliveries. It has no `$JS.API.>` permission and cannot create a consumer with another provider's filter. A missing or mismatched durable prevents readiness rather than silently dropping browser captures.

The operator listener (`/health/live`, `/health/ready`, `/metrics`, `/version`) defaults to `127.0.0.1:9087`, a host-only allocation; port `8080` belongs to the Edge public API.

## Legacy migration

The legacy Field Theory system reads a SQLite database and Markdown library without authenticating to X. Migration treats those records as historical observations:

```text
acquisition = LegacyImport
saved_authority = LegacyObservation
```

Field Theory categories become local tags or migration metadata, not native X folders. The migration process:

1. imports legacy rows and preserves external IDs;
2. deduplicates by canonical post identity or URL;
3. records provenance and original category;
4. runs the official connector in shadow mode;
5. performs the first complete authoritative snapshot;
6. reconciles overlaps without erasing legacy evidence;
7. retires the SQLite dependency after validation.

## Security invariants

1. X tokens remain inside this service.
2. Read-only connection does not imply write consent.
3. Partial scans never confirm removal.
4. Native folders never overwrite local collections.
5. Linked articles are extracted by the generic extractor, not by undocumented X scraping.
6. Raw provider data is treated as untrusted input.
7. Private or protected content access is never bypassed.
8. Every provider mutation is explicit, idempotent, and audited.
9. Search and analysis consumers receive normalized data, not provider credentials.

## Observability

The service exports these metrics today:

```text
x_outbox_relay_unhealthy_total
x_outbox_undeliverable_total
x_public_capture_credential_rejected_total
x_tombstone_refused_total
x_tombstone_resent_total
x_unacknowledged_tombstones
x_oldest_unacknowledged_tombstone_age_seconds
```

Metrics for bookmark sync, folders, budgets and compliance arrive when the service runs those paths. `docs/ARCHITECTURE.md` (Observability) lists the planned names.

Every sync run records mode, pages, cursors, request budget, completeness, warnings, and state transitions.

## Non-goals

- Generic public-web scraping.
- Article extraction or browser automation.
- LLM analysis, embeddings, or search ownership.
- Treating local collections as X folders.
- Automatic write access during initial connection.
- Inferring exact save/removal times unavailable from the provider.
- Keeping the legacy Field Theory database as a permanent runtime dependency.

## Initial milestones

1. Define account, credential, post, bookmark, folder, and snapshot schemas. *(done)*
2. Implement OAuth PKCE and encrypted refresh-token storage. *(done)*
3. Implement read-only bookmark pagination and post normalization. *(library services done)*
4. Add periodic complete snapshots and removal reconciliation. *(library services done; no
   scheduler)*
5. Add native folder synchronization. *(library services done; no scheduler)*
6. Publish normalized social-source events. *(done)*
7. Delegate linked articles to Extractor. *(durable request/result linkage done)*
8. Integrate Knowledge analysis linkage and compliance revalidation. *(application services done;
   runtime scheduling and completion consumption pending)*
9. Add separately consented idempotent bookmark write-back. *(library service done; no external
   caller)*
10. Import Field Theory data and run shadow comparison. *(operator CLI done; no cutover)*

## Workspace integration

`ratatoskr-workspace` pins this service (`workspace.toml` entry `x` in the `social` profile, with the commit in `workspace.lock`) and its harness checks it against the rest of the fleet: the operator listener `9087` in the port allocation table, the X stanza and the three Edge-provisioned durables `ratatoskr_x_browser_capture`, `ratatoskr_x_extractor_reports` and `ratatoskr_x_deletion_acks` in the bus ACL and durable checks. No composed Compose profile starts this service yet, and the cross-service evidence is the native smoke of changeset XR-021, which has reached the provider boundary of the explicit capture lane but not its success leg against X itself: that needs the owner's app-only credential. The service stays independently testable with recorded provider fixtures, a `wiremock` X API, and a loopback HTTPS fake with a throwaway CA.

### Deployment

The host runs one PostgreSQL database, `ratatoskr`, and every service connects to it as its own role. Provision this service in this order: Platform's `01-database-and-roles.sql`, the first Edge start, Platform's `02-grants.sql`, then `deploy/postgres/role.sql` of this repository as a PostgreSQL administrator (it creates `ratatoskr_x` without a password, with `connect` and `create` on `ratatoskr`; set the password with `\password ratatoskr_x`), then the NKey seed at `/etc/ratatoskr/x.nkey`, the bearer token file, `/etc/ratatoskr/x.conf` from `deploy/systemd/x.conf.example`, and the public key of the X stanza in the NATS `authorization.users` list. The service creates its `x_archive` schema from `schema.sql` at start.

## Project status

Plan items 1–9 in `docs/IMPLEMENTATION_PLAN.md` have durable application behavior and tests.
For item 8, this means revision-deduplicated SocialSource requests, exact Knowledge completion
linkage, the revalidation ledger, and replay-safe takedown outbox state. It does not mean live
periodic execution of the compliance service: that requires a runtime scheduler and an
official-provider compliance adapter, and no service path syncs bookmarks yet. The outbox relay and
the explicit capture lane do run.

For item 9, write-back is a callable library service with an official adapter, and no HTTP, message or
UI surface invokes it. For item 10, the operator CLI `ratatoskr-x-transition` imports Field Theory
evidence, compares it with a complete official snapshot and records the owner's approval. The cutover
itself remains planned and needs a workspace changeset; see `docs/cutover/field-theory.md`.
