# Explicit capture

How a post that a user saved, with the browser extension or by sending its link, becomes a preserved source:
intake of the command, the text, the paid read of a link, retry, publication and the end of the operation that the
user sees. The lane belongs to one owner and never exposes what another account synchronized. The running service does
this.

## Intake

- The command `social.capture.requested.v1` arrives on `cmd.x.capture.requested.v1` through the durable
  `ratatoskr_x_browser_capture`. It has provider X, saved authority `explicit_user_capture` and one of two acquisitions:
  `browser_extension`, or `sent_link` for a link that the user sent through the bot, the web client or a phone. It is a
  statement of local intent, never an X bookmark.
- A permalink counts when its path holds `status` or `statuses` followed by an id of 1 to 19 digits, on
  exactly one of these hosts: `x.com`, `www.x.com`, `mobile.x.com`, `twitter.com`, `www.twitter.com`,
  `mobile.twitter.com`. A first path segment of 1 to 15 letters, digits and underscores, other than `i`, is the handle
  of the author.
- One transaction writes the inbox row, the capture and everything in this table. No request goes to X in it.

| Command | Reports of the operation |
|---|---|
| The archive knows a text of the post for this owner, from this command or from before | `queued` with the stage `capture_queued`, then `running` with the stage `analysis` and the result `social.post`. The fact carries `operation_id`, and Knowledge ends the operation |
| No text is known | `queued`; the [worker](#a-link-without-a-text) ends the operation |
| A permalink without a status id | one `failed` report `social.source.unavailable`, not retryable. The capture is stored as `unavailable` |
| A command that Platform issued at or before the time when X said that the post is [deleted](#deletion-by-the-provider) | the same |
| Another acquisition or authority, with a known owner and operation | the same report and no capture. The delivery is terminated after the commit |
| No tenant, another provider, or a payload that does not decode | no report and no capture. Terminated at the broker |

- A redelivered command adds no capture row and no outbox row, also after the inbox has forgotten it.
- After a database failure the broker delivers the command again.

## Text

- Only a `browser_extension` command gives a text: the one that the page showed. A text in a `sent_link` command is
  ignored. A text of white space only counts as no text. Another text is stored as it came.
- A capture with a text costs nothing: X is not asked, then or later.
- A text of the API wins over a text of the browser, whichever comes first.
- Of two texts of the browser, the one whose command Platform issued later (`issued_at` of the envelope) is current. A
  command that waited in the bus does not take back a newer text. `captured_at` can be the clock of a browser and
  orders nothing.
- A capture without a text never removes a known text.
- A text belongs to the owner whose capture gave it. No other owner sees it, and no log, metric or error holds it.

## A link without a text

A worker takes the queued captures, 8 in a pass and a pass every 2 seconds.

1. When this owner has a text for the post by now, the operation is handed over with it. A text is never paid for twice,
   so an edit of the post at X is not noticed.
2. Without a bearer token, or without room in the [daily limit](live-bookmark-source.md#daily-limit), nothing is sent.
   The link is preserved and the operation ends as `succeeded` / `capture_preserved` / `social.post`. The user can add
   the text with the extension, and a later capture of the link asks X again.
3. Otherwise the highest cost of one read, one post and one user, is charged to the daily limit, and the post is read.

A text that this owner only has through bookmark synchronization does not count as known here, because this lane never
reads those tables. Such a link is read once more.

## Paid read

- The request is `GET /2/tweets?ids=<id>` with the app-only bearer token, the expansion `author_id` and fixed field
  lists. Media and referred posts are not requested, because X bills each expanded object and the source keeps none of
  them. The request carries no cookie and no user credential. Redirects are not followed.
- Limits: 3 seconds to connect, 10 seconds in total, a body of at most 1 MiB.
- After a readable answer the charge becomes the posts and users that it held. An answer without success, one that
  names only errors, and a failed connection are free. A lost or unreadable answer keeps its highest cost.
- The bearer token never appears in debug output, errors or logs.

| Provider answer | Class |
|---|---|
| the post | read |
| `resource-not-found` | Deleted |
| `not-authorized-for-resource`, `resource-unavailable`, `client-forbidden`, any other error, a malformed or too large body, a post with another id, a post that the social contract cannot represent | Inaccessible |
| HTTP 402 | no credits; logs an error |
| HTTP 408, 429, 3xx, 5xx, a timeout or a transport error | Transient |
| HTTP 401 or 403 for the whole request | Transient; also raises `x_public_capture_credential_rejected_total` and logs an error |

A post that the contract cannot represent (empty text, a control character, a handle outside the grammar)
ends that capture only. The worker and the other captures continue.

## Outcome

| Class | Last report of X |
|---|---|
| read | `running`, stage `analysis`, result `social.post` that points at `social_source:<id>`. Knowledge ends the operation |
| no credits, fifth Transient | `succeeded`, stage `capture_preserved`, the same result: the link is preserved without a text |
| Deleted | `failed`, `social.source.deleted`, not retryable |
| Inaccessible | `failed`, `social.source.unavailable`, not retryable |

- Only an answer of X about the post ends as `failed`. When X gives no text for another reason, a rejected bearer token
  included, the user keeps the link and can capture it again.
- Exactly one of these reports exists for each operation. The marker `reported_at` is set in the transaction
  that writes the report. When two workers race for one capture, it is resolved once.
- Every finished capture, `resolved` or `unavailable`, gets `next_attempt_at` equal to `reported_at` in that
  same transaction, so a finished row never looks like a pending retry.

## Retry

- After transient failure `n`, the next attempt waits `min(30 s * 4^(n-1), 30 min)`: 30 seconds, 2 minutes,
  8 minutes, 30 minutes. The fifth failure ends the attempts and preserves the link. Permanent classes end at once. Each attempt passes the daily
  limit again.
- A worker holds a claimed capture for 120 seconds. After that, another worker can take it.
- At a shutdown the worker finishes the capture that it resolves and starts no other.

## Preserved sources

- A source belongs to one owner and one provider post. Two owners who capture the same public post get
  different `social_source_id` values, and each gets only their own events.
- `first_issued_at` is the time when Platform issued the first command for the post, and the place of the source in
  [the list](read-routes.md). It is set with the source and never changed. A command that failed or that is older than a
  deletion does not count, and one that arrives after the source exists changes nothing.
- A link without a text is a source without a fact: no consumer hears of it. The first fact with a text is
  `social.source.captured.v1`, and each later one is `social.source.updated.v1`.
- Every capture of a post with a known text publishes a fact with its `operation_id`, also when nothing changed.
  Without it nobody would end the operation. The content digest covers the provider id and the text alone, so an
  unchanged text gives the same digest and no second analysis.
- The fact keeps the acquisition and the capture time of the capture that gave the text, and
  `saved_authority = explicit_user_capture`.
- `permalink` is `https://x.com/<handle>/status/<id>`, or `https://x.com/i/status/<id>` when no handle is known. A text
  of the browser has no `author`, because the contract needs the provider id of the author and the browser gives none.
- The lane publishes only what the captures of this owner gave: the answer of the public request and the text of the
  own browser. It never reads the posts, users, accounts, bookmarks or social sources of account synchronization. A
  protected post that was synchronized for another account ends as `social.source.unavailable`: no explicit source, no
  social event, and the shared post row is untouched.

## Deletion by the provider

- When a post resolves as Deleted, one transaction stores the time under the owner and the post, deletes the
  owner's source row, queues one `social.source.removed.v1` when a fact about the source was published, and writes the
  terminal report. The removal has producer `ratatoskr-x`, tenant `user:<owner>`, aggregate `social_source:<id>` and
  reason `retention_policy`, because the contract has no value for a deletion by the provider.
- X is asked only for a post without a known text. So this lane notices no deletion of a post whose text it has.
- Neither an Inaccessible answer nor exhausted retries remove anything, because only a deletion is authoritative. The
  source of another owner is never touched.
- A command that Platform issued before that time and that arrives later is refused. A later one captures the post again
  as a new source with a new id.
- [removal-acknowledgement](removal-acknowledgement.md) says how the removal reaches Knowledge.

## Configuration

Keys after `RATATOSKR__PUBLIC_CAPTURE__`:

| Key | Default and rule |
|---|---|
| `BEARER_TOKEN_PATH` | none; an absolute path; read once at start. Without it the service runs and reads no post. A file that is absent, unreadable or empty stops the start with exit code 78 |
| `POST_PRICE_MICROUSD`, `USER_PRICE_MICROUSD` | none; millionths of a US dollar; required with a bearer token |
| `API_BASE_URL` | `https://api.x.com`; `https` only |
| `MAX_ATTEMPTS`, `BATCH_SIZE`, `POLL_INTERVAL_SECONDS` | 5, 8 and 2; each at least 1 |
| `EXTRA_CA_FILE` | optional; an absolute path to a readable PEM file with at least one certificate, checked at load |

- With a bearer token, `RATATOSKR__LIVE_BOOKMARKS__DAILY_POST_LIMIT` and `DAILY_COST_LIMIT_MICROUSD` are required too,
  and the day must admit one read. Otherwise the start stops with exit code 78.
- The prices are not those of the bookmarks: a captured post is no owned read. The X documentation stated $0.005 for a
  post and $0.010 for a user on 2026-12-24, so a read costs at most $0.015.

The certificates of `EXTRA_CA_FILE` are trusted in addition to the host trust store, never instead of it, and
only by the public-capture client. Without the key nothing changes.

Tests: `crates/x-capture/tests/`, `crates/x-sync/tests/public_post.rs`, `crates/x-sync/tests/public_capture/`,
`services/x/tests/explicit_capture_e2e.rs`, `services/x/tests/smoke.rs`.
