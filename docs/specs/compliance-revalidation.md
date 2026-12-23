# Compliance revalidation

Periodic checks that a preserved X post may still be kept, and the takedown when it may not. The library
implements this for sources from account synchronization; the service does not start it yet, and the adapter
that asks X does not exist yet. Explicit captures are not checked.

## Selection

- One call covers one account. It checks at most the given number of sources, and only sources that are not
  removed and whose last check is missing or older than the given due time. Sources that were never checked
  come first, then the oldest checks.
- Each check reserves 1 request from the read budget before the provider call, see
  [api-budget](api-budget.md). When the budget refuses, the call stops.

## Ledger

- Every check adds one ledger row for the account and the source: the time, the provider request id when there
  is one, and the outcome.
- Outcomes are `available`, `deleted`, `protected`, `author_suspended`, `unavailable` and `indeterminate`. An
  `indeterminate` row also has one failure class: `rate_limited`, `authorization_lost`, `provider_failure` or
  `invalid_evidence`.
- A row never holds a credential, a bearer header, a post body, a username or a URL.
- An indeterminate check changes nothing else: the source, the tombstones and the outbox stay as they were.

## Takedown

- `deleted`, `protected`, `author_suspended` and `unavailable` are authoritative. One transaction then:
  - adds the ledger row;
  - updates the availability of the post;
  - marks the source of the account as removed;
  - writes one tombstone for the source;
  - queues one `social.source.removed.v1` with `reason = "retention_policy"`.
- The exact provider reason stays in the ledger and the tombstone. The shared event says only that the library
  removed the source; it does not claim a deletion by the provider.
- The event makes Knowledge delete its analysis, embedding and search projection, see
  [removal-acknowledgement](removal-acknowledgement.md).
- A second check of a removed source can add a ledger row, but never a second tombstone or removal event.

## After removal

- A later bookmark observation emits no captured or updated event for a removed source.
- A later Knowledge completion for it creates no link, see
  [knowledge-analysis-linkage](knowledge-analysis-linkage.md).

Test: `crates/x-sync/tests/compliance_revalidation.rs`.
