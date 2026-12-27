# Social source publication

The `social.source.*` events that this service writes for preserved X posts. Consumers can replay them without
reading the X schema. This file covers posts from account synchronization;
[explicit-capture](explicit-capture.md) covers posts that a user saved with the browser extension or as a link.

## Events

- The first preservation of a post emits `social.source.captured.v1`. A material change emits one
  `social.source.updated.v1`. Both carry the full current SocialSource snapshot, never a delta or a local
  projection.
- The envelopes are built with the pinned `ratatoskr-social-contracts` revision, and the tests validate them
  against the committed fixtures of that revision.
- A synchronized post counts as changed when its content digest changes. The digest is SHA-256 over the provider id, the
  text (the long text when there is one), the publication time, the availability, the author, the expanded
  links and the provenance.
- Planned: publish a change back to an earlier version. The schema stores a digest once for each source, so today
  that transaction, with the whole page, fails and stores nothing.
- `occurred_at` is the time at which the service writes the event. `captured_at` in the payload keeps the time of
  the observation or the capture.
- Envelope timestamps are RFC 3339 in UTC with `Z`.

## Identity and provenance

- The last published snapshot is stored with the source, for the [read routes](read-routes.md). It goes away with the
  removal of the source.
- A source belongs to one account and one post. Its `social_source_id` is a stable UUID that Ratatoskr
  assigns; it is not the X post id.
- A source from bookmark synchronization has acquisition `official_api` and saved authority
  `authoritative_platform_state`. An explicit capture keeps `browser_extension` or `sent_link` and
  `explicit_user_capture` from its command and claims no bookmark membership. It publishes only what the captures of
  that owner gave, never a row synchronized for another account.
- A fact of an explicit capture carries the `operation_id` that waits for its analysis and names the command as its
  cause. A fact of the synchronization has neither.
- The capture time is the instant of the observation. The publication time of the post is never used for it.
- `upstream_availability` is `available` for an active post, `deleted_upstream` for a deleted one and
  `unavailable` for every other state.

## Atomicity and replay

- The source, its revision and its outbox event commit together, in the transaction that stores the page. If
  the outbox record cannot be written, neither the change nor the event exists.
- An unchanged observation of the synchronization keeps one source and adds no event. A new capture of a post whose
  text is known adds an `updated` event for its operation. A redelivered command adds none. A [restatement](#restatement)
  adds one.
- Sources are published for each stored bookmark page, before the snapshot completes, because the content of
  a page is valid also when the snapshot fails.
- A source that was removed emits no later captured or updated event, see
  [compliance-revalidation](compliance-revalidation.md).
- Folder snapshots publish no sources.

## Restatement

`POST /internal/library/restatements` on the product listener states one unchanged source again. Edge calls it on
the same host when the owner brings a deleted item back to the library, after `POST /internal/library/returns` of Knowledge.
Knowledge kept nothing of the item and only consumes the fact. The body is
`{"owner": "<user id>", "family": "social", "source_id": "<social_source_id>"}`, and an unknown member is refused.

| Answer | Meaning |
|---|---|
| `200` `{"state":"stated"}` | One `social.source.updated.v1` with the present snapshot is in the outbox |
| `200` `{"state":"unavailable"}` | The source is there, but its account is disconnected (`revoked`), or nobody has read the text of the link |
| `404` `x.library.source_not_found` | The source is unknown, of another owner, or was removed. The three look the same |
| `400` `x.library.invalid_request` | The body, or the family |
| `503` `x.archive.unavailable` | The database failed. The caller tries again |

- The fact is the ordinary one with a new event id. Its snapshot is the last published one of a synchronized post, and the
  one that the captures of the owner give for a captured post. It names no operation and no cause.
- A second call states the source a second time. No source and no revision changes, so the next synchronization publishes
  what it would have published anyway.
- No request goes to X.
- A captured post depends on no account. An account in another state than `revoked` lets its posts go out, because the owner
  took nothing back.
- The route answers only a peer on this host. Any other peer gets the answer of an unknown route, and Edge does not proxy
  the path.

Tests: `crates/x-sync/tests/social_sources.rs`, `crates/x-sync/tests/social_source_events.rs`,
`services/x/tests/library_restatements.rs`.
