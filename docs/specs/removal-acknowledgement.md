# Removal acknowledgement

How the service keeps a `social.source.removed.v1` fact and sends it again until Knowledge acknowledges it.
The events stream drops its oldest messages, so a deletion that is sent once can be lost.

## Resend

- A removal is due when it is published, not acknowledged, and was published longer ago than its wait. The wait is
  the resend delay before the first and the second copy, and doubles after each later copy up to the cap.
- The task `outbox_upkeep` makes a due removal unpublished every second, and the [relay](outbox-relay.md) sends the
  same document again with the same `Nats-Msg-Id`. The resend never stops because of the count.
- `resend_count` and `x_tombstone_resent_total` count the copies when they are queued. A row of any other subject is
  never sent again.
- A copy that the broker refuses is retried like any other message, and then also counts for the health of the relay.
- The database refuses to delete a removal that Knowledge has not acknowledged, whatever statement asks.

## Acknowledgement

- The service consumes `evt.knowledge.deletion.acknowledged.v1` through the durable `ratatoskr_x_deletion_acks`,
  which Edge provisions.
- The acknowledgement names the removal in `acknowledged_event_id`. When that is a removal row of the same
  tenant, the service sets `acknowledged_at` and `ack_outcome` (`applied` or `refused`) once, and the resend
  ends. A copy that still waits for the relay is not sent.
- `refused` also writes an ERROR log line with ids only and adds one to `x_tombstone_refused_total`: an
  operator has to look.
- An acknowledgement of another family, for an unknown row, for a row of another tenant or for an acknowledged row
  changes nothing and is acknowledged to the broker.
- A message that cannot be decoded, has another event type or a producer other than `ratatoskr-knowledge`, or
  carries an invalid payload is terminated.

## Readiness and metrics

Readiness does not depend on acknowledgements. `x_unacknowledged_tombstones` and
`x_oldest_unacknowledged_tombstone_age_seconds` show how many removals wait and for how long since the removal.

## Configuration

| Key | Default | Allowed |
|---|---|---|
| `RATATOSKR__TOMBSTONE__RESEND_AFTER_SECONDS` | 600 | 30 to 86400 |
| `RATATOSKR__TOMBSTONE__RESEND_CAP_SECONDS` | 21600 | at least the delay, at most 604800 |

A value outside its range is refused at load, with every violation reported.

Tests: `crates/x-persistence/tests/removal_ack.rs`,
`crates/x-persistence/tests/removal_delete_guard.rs`, `services/x/tests/deletion_acks.rs`.
