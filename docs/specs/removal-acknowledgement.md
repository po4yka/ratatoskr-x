# Removal acknowledgement

How the service keeps a `social.source.removed.v1` fact and sends it again until Knowledge acknowledges it.
The events stream drops its oldest messages, so a deletion that is sent once can be lost.

## Resend

- When the relay marks a removal published, it sets `next_resend_at` to the publish time plus the resend
  delay. A row of any other type gets no `next_resend_at` and is never sent again.
- A pass selects each removal that is published, has no `acknowledged_at`, and whose `next_resend_at` and
  `next_attempt_at` are due. It publishes the stored bytes unchanged with the row id as `Nats-Msg-Id`.
- After the broker accepts the copy, `resend_count` grows by one and `next_resend_at` becomes now plus the
  smaller of the cap and the delay times two to the power of the previous `resend_count`. The resend never
  stops because of the count. `x_tombstone_resent_total` counts the copies.
- A refused copy follows the normal failure backoff through `next_attempt_at`. It changes neither
  `published_at`, `resend_count` nor `next_resend_at`.
- An unacknowledged removal has no effect on relay health.
- The database refuses to delete a removal that Knowledge has not acknowledged, whatever statement asks.

## Acknowledgement

- The service consumes `evt.knowledge.deletion.acknowledged.v1` through the durable
  `ratatoskr_x_deletion_acks`, which Edge provisions. The consumer refuses to start when the durable has
  another filter or an ack wait other than 30 seconds.
- The acknowledgement names the removal in `acknowledged_event_id`. When that is a removal row of the same
  tenant, the service sets `acknowledged_at` and `ack_outcome` (`applied` or `refused`) once, and the resend
  ends.
- `refused` also writes an ERROR log line without content and adds one to `x_tombstone_refused_total`: an
  operator has to look.
- An acknowledgement for an unknown row, a row of another tenant or an already acknowledged row changes
  nothing and is acknowledged to the broker.
- A message that cannot be decoded, has another event type or a producer other than `ratatoskr-knowledge`, or
  carries an invalid payload is terminated. A database error is negatively acknowledged with a 2 second delay.

## Readiness and metrics

Readiness does not depend on acknowledgements. `x_unacknowledged_tombstones` and
`x_oldest_unacknowledged_tombstone_age_seconds` show how many removals wait and for how long.

## Configuration

| Key | Default | Allowed |
|---|---|---|
| `RATATOSKR__TOMBSTONE__RESEND_AFTER_SECONDS` | 600 | 30 to 86400 |
| `RATATOSKR__TOMBSTONE__RESEND_CAP_SECONDS` | 21600 | at least the delay, at most 604800 |

A value outside its range is refused at load, with every violation reported.

Tests: `crates/x-capture/tests/removal_resend.rs`, `crates/x-persistence/tests/removal_ack.rs`,
`crates/x-persistence/tests/removal_delete_guard.rs`, `services/x/tests/deletion_acks.rs`.
