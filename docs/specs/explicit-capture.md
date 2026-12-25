# Explicit capture

How a post that a user saved with the browser extension becomes a preserved source: intake of the command,
resolution through the public app-only X API, retry, publication and the report that the user sees. The lane
belongs to one owner and never exposes what another account synchronized. The running service does this.

## Intake

- The command `social.capture.requested.v1` arrives on `cmd.x.capture.requested.v1` through the durable
  `ratatoskr_x_browser_capture`. Only provider X with acquisition `browser_extension` and saved authority
  `explicit_user_capture` is accepted. It is a statement of local intent, never an X bookmark.
- A permalink counts when its path holds `status` or `statuses` followed by an id of 1 to 19 digits, on
  exactly one of these hosts: `x.com`, `www.x.com`, `mobile.x.com`, `twitter.com`, `www.twitter.com`,
  `mobile.twitter.com`.
- One transaction claims the command in the inbox, stores a capture row and queues a
  `platform.operation.reported.v1` report with status `queued` and stage `capture_queued`. The row holds the
  owner (the command tenant), the operation id, the provider post id and status `accepted`.
- A permalink without a status id is stored as `unavailable`, with the terminal `failed` report (code
  `social.source.unavailable`, not retryable) in the same transaction.
- A redelivered command adds no capture row and no outbox row, also after the inbox has forgotten it.
- A command without a tenant, with another provider or provenance, or with an invalid payload is poison and
  is terminated. After a database failure the broker delivers the command again.

## Resolution

- The request is `GET /2/tweets?ids=<id>` with the app-only bearer token, the expansions
  `author_id,attachments.media_keys,referenced_tweets.id` and fixed field lists. It carries no cookie and no
  user credential. Redirects are not followed.
- Limits: 3 seconds to connect, 10 seconds in total, a body of at most 1 MiB.
- The bearer token never appears in debug output, errors or logs.

| Provider answer | Class |
|---|---|
| the post | preserved |
| `resource-not-found` | Deleted |
| `not-authorized-for-resource`, `resource-unavailable`, `client-forbidden`, any other error, a malformed or too large body, a post with another id, a post that the social contract cannot represent | Inaccessible |
| HTTP 402, 408, 429, 3xx, 5xx, a timeout or a transport error | Transient |
| HTTP 401 or 403 for the whole request | Transient; also raises `x_public_capture_credential_rejected_total` and logs an error |

A post that the contract cannot represent (empty text, a control character, a handle outside the grammar)
ends that capture only. The worker and the other captures continue.

## Outcome

| Class | Terminal report |
|---|---|
| preserved | `succeeded`, stage `capture_preserved`, result `social.post` that points at `social_source:<id>` |
| Deleted | `failed`, `social.source.deleted`, not retryable |
| Inaccessible | `failed`, `social.source.unavailable`, not retryable |
| fifth Transient | `failed`, `social.source.unavailable`, retryable |

- Exactly one terminal report exists for each operation. The marker `reported_at` is set in the transaction
  that writes the report. When two workers race for one capture, it is resolved once.
- Every finished capture, `resolved` or `unavailable`, gets `next_attempt_at` equal to `reported_at` in that
  same transaction, so a finished row never looks like a pending retry.

## Retry

- After transient failure `n`, the next attempt waits `min(30 s * 4^(n-1), 30 min)`: 30 seconds, 2 minutes,
  8 minutes, 30 minutes. The fifth failure is terminal. Permanent classes end at once.
- A worker holds a claimed capture for 120 seconds. After that, another worker can take it.
- At a shutdown the worker finishes the capture that it resolves and starts no other.

## Preserved sources

- A source belongs to one owner and one provider post. Two owners who capture the same public post get
  different `social_source_id` values, and each gets only their own events.
- The first capture emits `social.source.captured.v1`. A later capture by the same owner resolves the post
  again and emits `social.source.updated.v1` only when the content digest changed. An unchanged capture adds
  no social event, but its operation still ends `succeeded` and points at the existing source.
- The lane publishes only what the public request returned. It never reads the posts, users, accounts,
  bookmarks or social sources of account synchronization. A protected post that was synchronized for another
  account ends as `social.source.unavailable`: no explicit source, no social event, and the shared post row
  is untouched.

## Deletion by the provider

- When a post resolves as Deleted and the owner has already preserved it, one transaction deletes the
  owner's source row, queues exactly one `social.source.removed.v1` and writes the terminal report. The
  removal has producer `ratatoskr-x`, tenant `user:<owner>`, aggregate `social_source:<id>` and reason
  `retention_policy`, because the contract has no value for a deletion by the provider.
- A first capture of a deleted post removes nothing. Neither does an Inaccessible answer or exhausted
  retries, because only a deletion is authoritative. The source of another owner is never touched.
- When the post becomes available again, a later capture preserves it as a new source with a new id.
- [removal-acknowledgement](removal-acknowledgement.md) says how the removal reaches Knowledge.

## Configuration

Keys after `RATATOSKR__PUBLIC_CAPTURE__`:

| Key | Default and rule |
|---|---|
| `BEARER_TOKEN_PATH` | an absolute path; read once at start. Without the token the service refuses to start with exit code 78 |
| `API_BASE_URL` | `https://api.x.com`; `https` only |
| `MAX_ATTEMPTS`, `BATCH_SIZE`, `POLL_INTERVAL_SECONDS` | 5, 8 and 2; each at least 1 |
| `EXTRA_CA_FILE` | optional; an absolute path to a readable PEM file with at least one certificate, checked at load |

The certificates of `EXTRA_CA_FILE` are trusted in addition to the host trust store, never instead of it, and
only by the public-capture client. Without the key nothing changes.

Tests: `crates/x-capture/tests/browser_command.rs`, `crates/x-capture/tests/persistence.rs`,
`crates/x-sync/tests/public_post.rs`, `crates/x-sync/tests/public_capture/`,
`services/x/tests/explicit_capture_e2e.rs`.
