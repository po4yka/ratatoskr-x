//! The state machine of a `social.source.removed.v1` outbox row after its first publication
//! (XR-021 CONTRACTS.md R5-11, rule 4).
//!
//! The events stream drops its oldest message after 7 days or at 1 GiB, so a removal that
//! Knowledge has not consumed in time would be lost once the relay marked it published. A removal
//! therefore stays on the outbox until Knowledge answers with `knowledge.deletion.acknowledged.v1`:
//! [`queue_due_again`] makes a due row unpublished, so the relay publishes the stored bytes again
//! under the same `Nats-Msg-Id`, and the consumer of the acknowledgement ends the cycle with
//! [`acknowledge`]. Rows of every other subject never use any of it.

use std::time::Duration;

use sqlx::types::Uuid;
use sqlx::{PgConnection, PgPool};

use crate::error::PersistenceError;

/// The only subject whose rows are kept and published again until they are acknowledged.
pub const REMOVAL_SUBJECT: &str = "evt.social.source.removed.v1";

/// How long a published removal waits for Knowledge before it is published again, and the longest
/// the wait between two copies grows to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResendPolicy {
    /// The delay before the first republish; each later delay doubles.
    pub after: Duration,
    /// The longest delay between two republishes.
    pub cap: Duration,
}

impl Default for ResendPolicy {
    /// The deployed defaults: a first copy after 600 s, the delay doubling up to 6 h.
    fn default() -> Self {
        Self::new(Duration::from_mins(10), Duration::from_hours(6))
    }
}

impl ResendPolicy {
    /// A policy from the resend delay and its cap.
    #[must_use]
    pub const fn new(after: Duration, cap: Duration) -> Self {
        Self { after, cap }
    }
}

/// What Knowledge did with a removal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AckOutcome {
    /// The removal was applied, or repeated one that had been.
    Applied,
    /// Knowledge refused it; the data stays there and an operator must look.
    Refused,
}

impl AckOutcome {
    /// The value stored in `ack_outcome`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Applied => "applied",
            Self::Refused => "refused",
        }
    }
}

/// Makes every due removal unpublished again and returns how many. A removal is due when it is
/// published, not acknowledged, and was published longer ago than its wait: `policy.after` before
/// the first and the second copy, then twice as long after each copy, up to `policy.cap`.
///
/// `enqueued_at` starts again too, because the relay measures from it how long a failing message
/// has been waiting.
///
/// # Errors
///
/// [`PersistenceError::Query`] when the update fails.
pub async fn queue_due_again(pool: &PgPool, policy: ResendPolicy) -> Result<u64, PersistenceError> {
    // The exponent is clamped at 30, far beyond the point where the cap wins, so an operator who
    // sets a tiny delay and lets a removal wait for years cannot overflow the arithmetic.
    let queued = sqlx::query(
        "update x_archive.outbox \
            set published_at = null, stream_sequence = null, attempt_count = 0, \
                last_error = null, enqueued_at = clock_timestamp(), \
                next_attempt_at = clock_timestamp(), resend_count = resend_count + 1 \
          where subject = $1 and acknowledged_at is null \
            and published_at <= clock_timestamp() - make_interval(secs => \
                least($2 * power(2::float8, least(greatest(resend_count - 1, 0), 30)::float8), $3))",
    )
    .bind(REMOVAL_SUBJECT)
    .bind(policy.after.as_secs_f64())
    .bind(policy.cap.as_secs_f64())
    .execute(pool)
    .await
    .map_err(PersistenceError::Query)?;
    Ok(queued.rows_affected())
}

/// Records Knowledge's answer on the removal `message_id` of the tenant `tenant` (the wire form of
/// the acknowledgement's `owner`). Returns whether a row changed: an unknown id, another tenant's
/// row, a row that is not a removal and an already acknowledged row change nothing.
///
/// A copy that still waits for the relay is not published any more.
///
/// # Errors
///
/// [`PersistenceError::Query`] when the update fails.
pub async fn acknowledge(
    connection: &mut PgConnection,
    message_id: Uuid,
    tenant: &str,
    outcome: AckOutcome,
) -> Result<bool, PersistenceError> {
    let changed = sqlx::query(
        "update x_archive.outbox \
            set acknowledged_at = clock_timestamp(), ack_outcome = $4, \
                published_at = case when undeliverable_at is null \
                                    then coalesce(published_at, clock_timestamp()) end \
          where message_id = $1 and subject = $2 and payload ->> 'tenant_id' = $3 \
            and acknowledged_at is null",
    )
    .bind(message_id)
    .bind(REMOVAL_SUBJECT)
    .bind(tenant)
    .bind(outcome.as_str())
    .execute(connection)
    .await
    .map_err(PersistenceError::Query)?;
    Ok(changed.rows_affected() == 1)
}

/// The removals Knowledge has not acknowledged yet.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Unacknowledged {
    /// How many there are.
    pub count: i64,
    /// Seconds since the oldest was queued, or zero when there is none.
    pub oldest_age_seconds: f64,
}

/// Counts the unacknowledged removals and ages the oldest.
///
/// # Errors
///
/// [`PersistenceError::Query`] when the read fails.
pub async fn unacknowledged_removals(pool: &PgPool) -> Result<Unacknowledged, PersistenceError> {
    let (count, oldest_age_seconds): (i64, f64) = sqlx::query_as(
        "select count(*), coalesce(extract(epoch from now() - \
                min((payload ->> 'occurred_at')::timestamptz)), 0)::float8 \
           from x_archive.outbox \
          where subject = $1 and acknowledged_at is null",
    )
    .bind(REMOVAL_SUBJECT)
    .fetch_one(pool)
    .await
    .map_err(PersistenceError::Query)?;
    Ok(Unacknowledged {
        count,
        oldest_age_seconds,
    })
}
