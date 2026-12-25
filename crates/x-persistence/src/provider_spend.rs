//! The posts and the money that one UTC day has already committed at the provider.
//!
//! All SQL for `x_archive.provider_spend_days` lives here. The caller names the day from its own
//! clock and passes the limits, so a changed limit applies to the very next charge.

use sqlx::types::chrono::NaiveDate;

use crate::error::PersistenceError;

/// One amount of provider usage: posts and their price in millionths of a US dollar.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Spend {
    /// Billable posts.
    pub posts: i64,
    /// Money in millionths of a US dollar, for every billable resource and not only for posts.
    pub cost_microusd: i64,
}

/// Charges `amount` to `day` when the day stays within `limit`, and returns whether it did.
///
/// The row lock serializes concurrent workers, and the charge commits before the caller sends its
/// request.
///
/// # Errors
/// When a statement fails or the transaction cannot commit.
pub async fn charge(
    pool: &sqlx::PgPool,
    day: NaiveDate,
    amount: Spend,
    limit: Spend,
) -> Result<bool, PersistenceError> {
    let mut transaction = pool.begin().await.map_err(PersistenceError::Query)?;
    sqlx::query(
        "insert into x_archive.provider_spend_days (day) values ($1) on conflict (day) do nothing",
    )
    .bind(day)
    .execute(&mut *transaction)
    .await
    .map_err(PersistenceError::Query)?;
    // One statement compares and adds under the row lock, so two workers cannot both pass.
    let charged = sqlx::query(
        "update x_archive.provider_spend_days \
         set posts_used = posts_used + $2, cost_microusd = cost_microusd + $3, updated_at = now() \
         where day = $1 and posts_used + $2 <= $4 and cost_microusd + $3 <= $5",
    )
    .bind(day)
    .bind(amount.posts)
    .bind(amount.cost_microusd)
    .bind(limit.posts)
    .bind(limit.cost_microusd)
    .execute(&mut *transaction)
    .await
    .map_err(PersistenceError::Query)?
    .rows_affected()
        == 1;
    transaction
        .commit()
        .await
        .map_err(PersistenceError::Query)?;
    Ok(charged)
}

/// Replaces an earlier charge of `day` with what the provider really returned.
///
/// # Errors
/// When the statement fails.
pub async fn correct(
    pool: &sqlx::PgPool,
    day: NaiveDate,
    charged: Spend,
    actual: Spend,
) -> Result<(), PersistenceError> {
    sqlx::query(
        "update x_archive.provider_spend_days \
         set posts_used = greatest(posts_used - $2 + $3, 0), \
             cost_microusd = greatest(cost_microusd - $4 + $5, 0), updated_at = now() \
         where day = $1",
    )
    .bind(day)
    .bind(charged.posts)
    .bind(actual.posts)
    .bind(charged.cost_microusd)
    .bind(actual.cost_microusd)
    .execute(pool)
    .await
    .map_err(PersistenceError::Query)?;
    Ok(())
}

/// Reads what `day` has committed so far.
///
/// # Errors
/// When the query fails.
pub async fn used(pool: &sqlx::PgPool, day: NaiveDate) -> Result<Spend, PersistenceError> {
    let row: Option<(i64, i64)> = sqlx::query_as(
        "select posts_used, cost_microusd from x_archive.provider_spend_days where day = $1",
    )
    .bind(day)
    .fetch_optional(pool)
    .await
    .map_err(PersistenceError::Query)?;
    Ok(
        row.map_or_else(Spend::default, |(posts, cost_microusd)| Spend {
            posts,
            cost_microusd,
        }),
    )
}
