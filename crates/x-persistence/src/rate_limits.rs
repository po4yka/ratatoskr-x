//! The last stated rate limit of the bookmark list, for each account.

use sqlx::types::Uuid;
use sqlx::types::chrono::{DateTime, Utc};

use crate::error::PersistenceError;

/// Stores what an answer of the provider stated.
///
/// # Errors
/// When the statement fails.
pub async fn record(
    pool: &sqlx::PgPool,
    account_id: Uuid,
    remaining: i32,
    reset_at: DateTime<Utc>,
    now: DateTime<Utc>,
) -> Result<(), PersistenceError> {
    sqlx::query(
        "insert into x_archive.rate_limit_state (account_id, remaining, reset_at, updated_at) \
         values ($1, $2, $3, $4) on conflict (account_id) do update set \
         remaining = excluded.remaining, reset_at = excluded.reset_at, \
         updated_at = excluded.updated_at",
    )
    .bind(account_id)
    .bind(remaining)
    .bind(reset_at)
    .bind(now)
    .execute(pool)
    .await
    .map_err(PersistenceError::Query)?;
    Ok(())
}

/// Returns the reset time when the provider still refuses requests of the account at `now`.
///
/// # Errors
/// When the query fails.
pub async fn blocked_until(
    pool: &sqlx::PgPool,
    account_id: Uuid,
    now: DateTime<Utc>,
) -> Result<Option<DateTime<Utc>>, PersistenceError> {
    sqlx::query_scalar(
        "select reset_at from x_archive.rate_limit_state \
         where account_id = $1 and remaining <= 0 and reset_at > $2",
    )
    .bind(account_id)
    .bind(now)
    .fetch_optional(pool)
    .await
    .map_err(PersistenceError::Query)
}
