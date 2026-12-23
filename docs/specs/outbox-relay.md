# Outbox relay

How rows of `x_archive.outbox_events` reach the broker, how extractor reports come back, and how the service
reacts when a bus task stops.

## Rows

- Every row holds a complete canonical envelope: an `EventEnvelope` for operation reports and social source
  facts, a `CommandEnvelope` with `ContentCaptureRequested` for a linked article.
- The row id equals the envelope id. The producer is `ratatoskr-x` and the tenant is `user:<owner>`.
- The linked-article command has the aggregate `operation:<capture id>`, and its idempotency key is the
  SHA-256 of the capture id.
- The database accepts only five event types: `platform.operation.reported.v1`,
  `social.source.captured.v1`, `social.source.updated.v1`, `social.source.removed.v1` and
  `content.capture.requested.v1`.

## Publishing

- Events go to `evt.<event type>`, the command goes to `cmd.content.capture.requested.v1`. The
  `Nats-Msg-Id` header is the row id.
- A pass takes at most 32 due rows, oldest first by creation time and id. Passes run every second. The
  relay waits 5 seconds for each acknowledgement and sets `published_at` only after it.
- A failed publish leaves the row unpublished and records the attempt, a safe error class
  (`publish_failed`, `ack_rejected`, `ack_timeout`) and a backoff: 20 s, 40 s, 80 s, 160 s, then 5 minutes.
- The pass ends at the first such failure. The failed row then waits for its backoff, so the next pass
  publishes the later rows and one bad row does not block them.
- An event type without a subject stops the relay and makes readiness false.

## Oversize bodies

- A body larger than the connected server's `max_payload` minus 1 KiB is refused with the class
  `payload_too_large` and is not published.
- The relay sets `undeliverable_at` at once, adds one to the attempt count and goes on with the next row in
  the same pass. The row is never selected again and does not count toward relay health.
- `x_outbox_undeliverable_total{class}` counts these rows.

## Relay health

- The relay is unhealthy while an unpublished, deliverable row has at least 3 failed attempts, or has at
  least one failed attempt and is older than 300 seconds. It is healthy again when no such row is left.
- `/health/ready` answers 503 while the relay is unhealthy. The relay keeps running and the process does not
  exit. `x_outbox_relay_unhealthy_total{class}` counts the changes to unhealthy.

## Extractor reports

- The service consumes `evt.platform.operation.reported.v1` through the durable
  `ratatoskr_x_extractor_reports` (30 second ack wait) and completes the matching linked-article capture,
  see [linked-article-capture](linked-article-capture.md).
- An invalid report, a report for an unknown operation and a report from another producer are acknowledged
  and ignored. A database error is negatively acknowledged with a 2 second delay.

## A stopped bus task

When the capture consumer, the extractor-report consumer, the deletion-acknowledgement consumer, the capture
worker or the relay returns before an orderly shutdown, `/health/ready` answers 503 and the process exits
with an error 2 seconds later. An orderly shutdown gives the tasks 10 seconds to finish.

Tests: `crates/x-capture/tests/outbox_relay.rs`, `services/x/tests/extractor_reports.rs`,
`services/x/tests/bus_identity.rs`.
