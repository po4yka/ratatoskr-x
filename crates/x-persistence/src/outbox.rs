//! The outbox and the inbox of this service on `ratatoskr-service-runtime` (XR-021 CONTRACTS.md
//! S02).
//!
//! Every row stores the COMPLETE canonical envelope under the envelope's own event or command id.
//! Callers pass their open transaction, so the fact and its row commit together.
//!
//! The relay of the crate publishes each row. It keeps every published row, because a removal that
//! Knowledge has not acknowledged must be published again. [`keep_up`] does what the relay then
//! leaves to the service: it queues a due removal again, refreshes the gauges and deletes the rows
//! that nothing needs any more.

use std::time::Duration;

use ratatoskr_event_envelope::{CommandEnvelope, EventEnvelope};
use ratatoskr_service_runtime::{
    Attempt, BoxError, Handler, Inbox, InboxProcessor, Outbox, OutboxMessage, Publisher, Relay,
    RelaySettings, SchemaName,
};
use sqlx::{PgConnection, PgPool};
use tokio::time::Instant;

use crate::database::Database;
use crate::error::PersistenceError;
use crate::removal_acknowledgement::{self as removal, ResendPolicy};

/// The wait between two passes of [`keep_up`].
const UPKEEP_INTERVAL: Duration = Duration::from_secs(1);

/// How long a published row stays: the 7 days for which the streams keep a message.
const KEEP_PUBLISHED: Duration = Duration::from_hours(7 * 24);

/// The wait after a deletion that left no old row.
const CLEANUP_INTERVAL: Duration = Duration::from_hours(1);

/// Old rows that one pass deletes.
const CLEANUP_BATCH: i64 = 100;

/// An envelope could not be queued: it could not be encoded, or the database refused the row.
#[derive(Debug, thiserror::Error)]
#[error("the outbox row could not be stored")]
pub struct OutboxError(#[from] sqlx::Error);

fn schema() -> Result<SchemaName, sqlx::Error> {
    SchemaName::parse("x_archive").map_err(|error| sqlx::Error::Configuration(error.into()))
}

/// The inbox of this service.
///
/// # Errors
/// `sqlx::Error` when the schema name is refused, which the tests rule out.
pub fn inbox() -> Result<Inbox, sqlx::Error> {
    Ok(Inbox::new(schema()?))
}

/// Applies each message of `durable` once with `handler`, in one transaction with its inbox row.
///
/// # Errors
/// `sqlx::Error` when the schema name is refused, which the tests rule out.
pub fn processor<H: Handler>(
    database: &Database,
    durable: &str,
    handler: H,
) -> Result<InboxProcessor<H>, sqlx::Error> {
    Ok(InboxProcessor::new(
        database.pool().clone(),
        inbox()?,
        durable,
        handler,
    ))
}

/// Queues one complete event envelope on the caller's transaction, on the subject of its type.
///
/// # Errors
/// [`OutboxError`] when the envelope cannot be encoded or the insert fails, for example because the
/// closed list of subjects does not hold the one of this event.
pub async fn enqueue_event(
    connection: &mut PgConnection,
    envelope: &EventEnvelope,
) -> Result<(), OutboxError> {
    enqueue(connection, OutboxMessage::event(envelope)).await
}

/// Queues one complete command envelope on the caller's transaction, on the subject of its type.
///
/// # Errors
/// As [`enqueue_event`].
pub async fn enqueue_command(
    connection: &mut PgConnection,
    envelope: &CommandEnvelope,
) -> Result<(), OutboxError> {
    enqueue(connection, OutboxMessage::command(envelope)).await
}

async fn enqueue<E: std::error::Error + Send + Sync + 'static>(
    connection: &mut PgConnection,
    message: Result<OutboxMessage, E>,
) -> Result<(), OutboxError> {
    let message = message.map_err(|error| sqlx::Error::Encode(error.into()))?;
    Outbox::new(schema()?).enqueue(connection, &message).await?;
    Ok(())
}

/// The relay that publishes the outbox of `database` over `publisher`.
///
/// A message that fails waits alone. `keep_published` is `None`: the deletion of the crate goes by
/// age alone, so it would also try to delete a removal that Knowledge has not acknowledged.
///
/// # Errors
/// `sqlx::Error` when the schema name is refused, which the tests rule out.
pub fn relay<P: Publisher>(database: &Database, publisher: P) -> Result<Relay<P>, sqlx::Error> {
    let settings = RelaySettings {
        keep_published: None,
        ..RelaySettings::default()
    };
    Ok(Relay::new(
        database.pool().clone(),
        Outbox::new(schema()?),
        publisher,
        settings,
    ))
}

/// Deletes up to `limit` rows that were published more than `age` ago, and returns how many. A
/// removal without an acknowledgement stays, whatever its age.
///
/// # Errors
/// [`PersistenceError::Query`] when the delete fails.
pub async fn delete_settled(
    pool: &PgPool,
    age: Duration,
    limit: i64,
) -> Result<u64, PersistenceError> {
    // Only a materialized query is certain to run once and so to keep the limit.
    let deleted = sqlx::query(
        "with old as materialized ( \
             select message_id from x_archive.outbox \
              where published_at < clock_timestamp() - make_interval(secs => $1) \
                and (subject <> $2 or acknowledged_at is not null) \
              limit $3 for update skip locked) \
         delete from x_archive.outbox as gone using old \
          where gone.message_id = old.message_id",
    )
    .bind(age.as_secs_f64())
    .bind(removal::REMOVAL_SUBJECT)
    .bind(limit)
    .execute(pool)
    .await
    .map_err(PersistenceError::Query)?;
    Ok(deleted.rows_affected())
}

/// Queues due removals again, refreshes the gauges and deletes old rows, until the shutdown.
///
/// # Errors
/// An error of the database. The supervisor starts the task again.
pub async fn keep_up(
    database: Database,
    policy: ResendPolicy,
    attempt: Attempt,
) -> Result<(), BoxError> {
    let pool = database.pool();
    let work = async {
        let mut clean_up_at = Instant::now();
        loop {
            let resent = removal::queue_due_again(pool, policy).await?;
            metrics::counter!("x_tombstone_resent_total").increment(resent);
            refresh_gauges(pool).await?;
            if clean_up_at <= Instant::now()
                && delete_settled(pool, KEEP_PUBLISHED, CLEANUP_BATCH).await? == 0
            {
                clean_up_at = Instant::now() + CLEANUP_INTERVAL;
            }
            attempt.component.ready();
            tokio::time::sleep(UPKEEP_INTERVAL).await;
        }
    };
    // Each statement is a transaction of its own, so the shutdown can end a pass anywhere.
    attempt
        .shutdown
        .run_until_cancelled(work)
        .await
        .unwrap_or(Ok(()))
}

/// The gauges never feed readiness: a Knowledge outage must not make X unready, and a restart
/// repairs no undeliverable message.
async fn refresh_gauges(pool: &PgPool) -> Result<(), BoxError> {
    let waiting = removal::unacknowledged_removals(pool).await?;
    metrics::gauge!("x_unacknowledged_tombstones").set(gauge(waiting.count));
    metrics::gauge!("x_oldest_unacknowledged_tombstone_age_seconds")
        .set(waiting.oldest_age_seconds);
    let mut connection = pool.acquire().await?;
    let stats = Outbox::new(schema()?).stats(&mut connection).await?;
    metrics::gauge!("x_outbox_undeliverable").set(gauge(stats.undeliverable));
    Ok(())
}

fn gauge(count: i64) -> f64 {
    u32::try_from(count).map_or(f64::from(u32::MAX), f64::from)
}
