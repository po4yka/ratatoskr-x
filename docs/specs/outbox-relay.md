# Outbox and background tasks

How rows of `x_archive.outbox` reach the broker, how messages come back, and how the service reacts when a
background task stops. The relay, the inbox, the consumers, the supervision and the readiness come from the crate
`ratatoskr-service-runtime`. `docs/specs/service-runtime.md` of `ratatoskr-contracts` describes them. This file
says how this service uses them.

## Rows

- Every row holds a complete canonical envelope: an `EventEnvelope` for operation reports, notifications and
  social source facts, a `CommandEnvelope` with `ContentCaptureRequested` for a linked article.
- The `message_id` equals the envelope id and goes out as `Nats-Msg-Id`. The producer is `ratatoskr-x` and the
  tenant is `user:<owner>`.
- `occurred_at` of a social fact is the time at which the service writes the fact. It is neither the time of the
  capture nor the publication time of the post.
- The linked-article command uses the SHA-256 of the capture id as its idempotency key.
- The database accepts only six subjects: `evt.platform.operation.reported.v1`,
  `evt.platform.notification.raised.v1`, `evt.social.source.captured.v1`, `evt.social.source.updated.v1`,
  `evt.social.source.removed.v1` and `cmd.content.capture.requested.v1`.

## Publishing

- The relay uses the defaults of the crate with the independent order: a message that fails waits alone, and later
  messages are still published. So a `queued` report can arrive after the terminal report of its operation.
- The relay deletes nothing (`keep_published: None`), because a removal that Knowledge has not acknowledged
  must stay. The task `outbox_upkeep` deletes a published row after 7 days, and a removal only after its
  [acknowledgement](removal-acknowledgement.md).
- `x_outbox_undeliverable` shows how many messages are larger than the broker accepts. An operator has to
  look at them: they are never sent.

## Tasks

| Component of `/health/ready` | Task |
|---|---|
| `outbox_upkeep` | queues due removals again, refreshes the gauges and deletes old rows, every second |
| `public_capture` | resolves [explicit captures](explicit-capture.md) |
| `bus` | the first connection to the broker |
| `outbox` | the relay |
| `ratatoskr_x_browser_capture` (the configured name) | the capture commands |
| `ratatoskr_x_extractor_reports` | the reports for [linked articles](linked-article-capture.md) |
| `ratatoskr_x_deletion_acks` | the [acknowledgements](removal-acknowledgement.md) of Knowledge |

- The last four appear with the first connection to the broker.
- A task that stops logs its error, withdraws readiness and starts again in the same process, after 1 second at
  first and at most 30 seconds. The process does not exit for it.
- The relay is not ready while the oldest pending message has 3 failed attempts, or has failed and is older than 300
  seconds.
- A consumer whose durable is missing or differs from its specification (one filter, explicit
  acknowledgement, a wait of 30 seconds) is not ready, and starts when Edge corrects the durable.
- A message that a handler cannot process because of the database is delivered again.

Tests: `crates/x-persistence/tests/messaging_tables.rs`, `services/x/tests/smoke.rs`,
`services/x/tests/bus_identity.rs`, `services/x/tests/extractor_reports.rs`.
