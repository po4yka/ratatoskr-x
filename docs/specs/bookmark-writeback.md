# Bookmark write-back

The only write that this service can make at X: add or remove one bookmark of a connected account, after an
explicit consent. The library implements this; the service does not offer it yet.

## Scope

- The only actions are add and remove, for one post of the connected account. There is no operation for a post, a
  like, a repost, a folder or a bulk change.
- The provider user id comes from the connected account. A request has no field for it.
- Source content, imported data, a local deletion and an automated analysis never create a write.

## Consent

- A consent names the user who approved, the account, the action, the post (a provider id of 1 to 19 digits), the time
  of approval and the surface where it happened. A surface matches `^[a-z0-9][a-z0-9._-]{0,63}$`. The consent holds no
  OAuth secret.
- It expires after a fixed lifetime that the caller of the library sets. A consent with a future approval time, or
  one that has already expired, is not recorded.
- Recording a consent never contacts X.
- One live operation can use it, once. When two operations race for one consent, at most one reaches the provider.
  The other gets `consent_required`. Planned: its record also ends as refused, with an audit entry; today it stays
  `received`.

## Admission

The gates run in this order, and the first refusal ends the request without contact to the provider:

| Gate | Refusal class |
|---|---|
| the account belongs to the user | `ownership_mismatch` |
| the account is `connected` | `connection_inactive` |
| a write authorization is active | `write_authorization_required` |
| the credential and the authorization both hold `users.read`, `tweet.read`, `bookmark.read`, `offline.access` and `bookmark.write` | `write_scope_required` |
| an unused, unexpired consent matches user, account, action and post | `consent_required` |
| the `bookmark_write` budget admits 1 request | `budget_exhausted`, with the reset time |

- No gate replaces another. A consent without the write authorization is refused, and so is the authorization
  without a consent.
- When the stored bookmark already has the requested state, the operation ends as already satisfied, before the
  budget gate. It uses no consent, no budget and no provider call.
- The budget is reserved just before the provider call. A refusal leaves the consent unused. Read allowance never
  pays for a write, and a write never uses it, see [api-budget](api-budget.md).

## Idempotency

- Each request carries a key of 1 to 256 bytes, unique within the account. Only its SHA-256 digest is stored. The key
  is bound, before the provider call, to a fingerprint of the user, the account, the action, the post, the consent and
  the mode (live or dry run).
- An exact retry of a finished operation returns the stored result. It uses no consent, no budget and no provider
  call, and adds one replay entry to the audit trail.
- The same key with another fingerprint is refused as a conflict, and the first operation does not change.
- Concurrent exact requests make at most one provider call. The second waits up to 5 seconds for the result, and then
  gets an "operation in progress" error.
- Planned: an exact retry of a refused or failed operation returns its stored result. Today it ends with the same
  "operation in progress" error, so a new attempt needs a new key.

## Dry run

- A dry run evaluates the same gates. It answers `would submit`, `would already satisfy` or `would refuse` with the
  refusal class, the evaluation time, the time of the bookmark observation that it used and the budget reset time.
- It uses no consent and no budget, never contacts X and changes no bookmark. The result is marked as advisory,
  because the state at X can change afterwards.
- Every dry run is audited. It uses its idempotency key; a repeated dry run needs a new one.

## Provider call

- `POST /2/users/{id}/bookmarks` adds and `DELETE /2/users/{id}/bookmarks/{post}` removes. The timeout is 30 seconds,
  the answer is limited to 64 KiB, and a call is never repeated automatically.
- The write is confirmed only when `data.bookmarked` in the answer has the expected value.

| Provider answer | Result |
|---|---|
| 401, 403 | authorization lost |
| 429 | rate limited, with the reset time from `x-rate-limit-reset` |
| other 4xx | definite refusal |
| no connection | transient failure before contact |
| 5xx, an unreadable or too large answer, a timeout after contact | uncertain |

- The value of `x-request-id` is kept only when it has at most 128 characters from `[A-Za-z0-9._:-]`.

## Result and local state

- After a confirmed write, the bookmark row, the operation and the audit entries change in one transaction. The row
  names the write operation and the observation time. That time is never shown as a save or removal time of X.
- When the post has no local row, or when a removed bookmark has none, the operation ends as `projection_pending`: X
  confirmed the write, and no post or bookmark is invented. No later step changes that status.
- An uncertain write stays `uncertain`, and an exact retry never repeats it. Only a later complete snapshot settles it,
  as `reconciled_succeeded` or `reconciled_not_current`, see [bookmark-snapshot](bookmark-snapshot.md).
- Planned: only a snapshot that started after the write settles it. Today the next one that completes does.
- Planned: an operation that a crash interrupted during the provider call becomes `uncertain`. Today it stays
  `provider_in_flight`, and no snapshot settles it.

## Audit

- These steps each add an entry: consent recorded, request received, gate admitted or refused, dry run, replay, key
  conflict, budget refusal, provider call, provider answer, bookmark update, uncertain outcome, final result and
  settlement by a snapshot.
- An entry holds the operation, the account, the user, the action, the post, the surface (`unknown` when no consent
  exists), the time, the correlation, the digest of the key and the bounded provider evidence of that step. A refused
  request and a dry run never show a provider call.
- The service never updates or deletes an entry. An entry never holds a token, an authorization header, a private post
  text or a raw provider answer.

Tests: `crates/x-sync/tests/bookmark_writeback/`, `crates/x-sync/tests/bookmark_provider.rs`.
