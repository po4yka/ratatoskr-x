# X archive schema

The PostgreSQL schema `x_archive` that this service owns. `schema.sql` is its only definition; this file states the rules
that the tables must keep.

## Application

- `schema.sql` is edited in place. There are no migrations, no migration tooling and no migration table.
- Applying it to an empty database creates all objects inside `x_archive` and none outside. Applying it again succeeds
  and changes nothing.
- Every foreign key stays inside `x_archive`.
- Tests create a database with a unique name from the same file, through the administrative URL in
  `X_TEST_DATABASE_URL`, and drop it afterwards.

## Tables

| Area | Tables |
|---|---|
| accounts and OAuth | `accounts`, `credentials`, `oauth_intents`, `api_budget_windows`, `rate_limit_state` (not used yet) |
| content | `users`, `posts`, `post_relations`, `media` |
| bookmarks | `bookmarks`, `sync_runs`, `snapshots`, `snapshot_bookmark_items`, `bookmark_snapshot_authority`, `bookmark_incremental_state`, `bookmark_reconciliation_repairs` |
| folders | `bookmark_folders`, `bookmark_folder_items`, `snapshot_folder_membership_items`, `folder_membership_snapshot_authority`, `folder_membership_observations`, `folder_capability_limits` |
| write-back | `bookmark_write_authorizations`, `bookmark_write_consents`, `bookmark_write_operations`, `bookmark_write_audit_events` |
| sources | `social_sources`, `social_source_revisions`, `explicit_captures`, `explicit_sources`, `knowledge_analysis_links`, `article_captures`, `post_article_links` |
| compliance | `compliance_revalidation_ledger`, `tombstones` |
| legacy | `legacy_import_runs`, `legacy_import_items`, `legacy_shadow_reports`, `legacy_transition_approvals` |
| messaging | `outbox_events`, `inbox_events` |

## Accounts and OAuth

- An account carries the id of its Ratatoskr owner. Its state is `connected`, `refresh_required`, `reauth_required`,
  `revoked`, `suspended` or `paused`.
- A credential keeps the hash of the refresh token that the last rotation retired.
- An intent has the purpose `read_connection` or `bookmark_write`. Only a write intent names an account, and it must.
- A budget window is keyed by account, class (`read` or `bookmark_write`) and window start.

## Posts and media

- Provider ids are unique for accounts, users and posts, and for media within a post.
- `users`, `posts`, `post_relations` and `media` each carry a parser version that cannot be null.
- A post has a conversation id that can be null, public counts as nullable `bigint`, and the array of links that the
  provider expanded. A null count means that the provider stated none.

## Bookmarks

- A bookmark belongs to an account and is separate from the post, which accounts share.
- It holds the first and the last observation time. No column claims to be the save time at X or takes its value from the
  publication time.
- A removed bookmark keeps its row. Evidence from a complete snapshot and evidence from a confirmed write are separate
  columns. A later snapshot can change the current state, but it never deletes or changes write operations or audit
  entries.
- Each account has one current snapshot, one scan watermark, one flag that demands a full snapshot and the last scan
  outcome. The counts of a run cannot be negative.
- One repair exists for each snapshot and bookmark.

## Write-back

- A consent is bound to one user, account, action, post and surface. The digest of an idempotency key is unique within an
  account.
- No column holds a token or a post text. Audit entries are only added.

## Sources

- A source of an account has a stable id, a content digest and an explicit removal state. The pair of source and digest
  identifies a retained revision, and a Knowledge link refers to exactly one of them.
- An explicit capture keeps the command id, the operation id, the owner, the provider post id, the original permalink, the
  capture time, the browser provenance, the retry counters and `reported_at`. The provider post id is null only in an
  `unavailable` row.
- An explicit source is unique for an owner and a provider post, and holds only what the public request returned for that
  owner.
- An article capture is unique for an account and a canonical link. It holds the operation and correlation, the state
  `requested`, `completed` or `failed`, and an optional document id and Document IR BlobRef. Several posts can refer to it.
- Ledger rows and tombstones belong to an account and a source. They hold no credential and no provider content.

## Legacy evidence

Legacy rows keep digests, versions, counts, identity results and the owner approval for one account. They have no column for
a credential, a post text, a handle, a raw URL or a source path.

## Outbox

- The key is the id of the envelope, and it has no default. Only these event types are allowed:
  `platform.operation.reported.v1`, `social.source.captured.v1`, `social.source.updated.v1`, `social.source.removed.v1`,
  `content.capture.requested.v1`.
- A row records its publication attempts. `undeliverable_at` marks a row that the broker can never accept; the relay does
  not select it again.
- `acknowledged_at`, `ack_outcome` (`applied` or `refused`), `resend_count` (default 0) and `next_resend_at` record the
  acknowledgement of a removal, see [removal-acknowledgement](removal-acknowledgement.md).
- A trigger refuses to delete a `social.source.removed.v1` row without `acknowledged_at`. Every other row can be deleted.

Tests: `crates/x-persistence/tests/schema.rs`, `crates/x-persistence/tests/removal_delete_guard.rs`.
