//! The end of a full pass, and what a pass over a list without proof of its end may conclude.

use chrono::{DateTime, Utc};
use sqlx::types::Uuid;
use x_persistence::database::Database;

use crate::{Run, SnapshotError};

/// Finishes a pass whose list does not prove that nothing else is bookmarked.
///
/// The snapshot stays incomplete, the authority stays where it was, and no bookmark and no uncertain
/// write is judged by its absence. Returns how many active bookmarks the pass did not see.
pub(crate) async fn finish(
    transaction: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    run: &Run,
    finished_at: DateTime<Utc>,
) -> Result<i64, SnapshotError> {
    sqlx::query(
        "update x_archive.sync_runs set state = 'completed', finished_at = $2, checkpoint = null \
         where id = $1",
    )
    .bind(run.id)
    .bind(finished_at)
    .execute(&mut **transaction)
    .await
    .map_err(SnapshotError::Query)?;
    settle_items(transaction, run, finished_at).await?;
    sqlx::query_scalar(
        "select count(*) from x_archive.bookmarks bookmark where bookmark.account_id = $1 \
           and bookmark.observed_removed_at is null and not exists ( \
             select 1 from x_archive.snapshot_bookmark_items item \
             where item.snapshot_id = $2 and item.post_id = bookmark.post_id)",
    )
    .bind(run.account_id)
    .bind(run.snapshot_id)
    .fetch_one(&mut **transaction)
    .await
    .map_err(SnapshotError::Query)
}

/// Makes the bookmarks of a finished full pass known to incremental scans, ends the demand for a
/// full pass, and drops the checkpoint of an interrupted scan that the pass has overtaken.
pub(crate) async fn settle_items(
    transaction: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    run: &Run,
    finished_at: DateTime<Utc>,
) -> Result<(), SnapshotError> {
    sqlx::query(
        "update x_archive.bookmarks bookmark set scan_settled = true \
         from x_archive.snapshot_bookmark_items item \
         where bookmark.account_id = $1 and item.snapshot_id = $2 \
           and item.post_id = bookmark.post_id and bookmark.observed_removed_at is null",
    )
    .bind(run.account_id)
    .bind(run.snapshot_id)
    .execute(&mut **transaction)
    .await
    .map_err(SnapshotError::Query)?;
    sqlx::query(
        "update x_archive.sync_runs set checkpoint = null \
         where account_id = $1 and run_type = 'incremental' and checkpoint is not null",
    )
    .bind(run.account_id)
    .execute(&mut **transaction)
    .await
    .map_err(SnapshotError::Query)?;
    sqlx::query(
        "update x_archive.bookmark_incremental_state set requires_full_snapshot = false, \
         last_outcome = 'idle', updated_at = $2 where account_id = $1",
    )
    .bind(run.account_id)
    .bind(finished_at)
    .execute(&mut **transaction)
    .await
    .map_err(SnapshotError::Query)?;
    Ok(())
}

/// The newest full pass of the account, when it stopped with a checkpoint.
pub(crate) async fn unfinished_run(
    pool: &sqlx::PgPool,
    account_id: Uuid,
) -> Result<Option<Uuid>, SnapshotError> {
    let newest: Option<(Uuid, bool)> = sqlx::query_as(
        "select id, state in ('running', 'failed') and checkpoint is not null \
         from x_archive.sync_runs where account_id = $1 and run_type = 'full' \
         order by started_at desc, id desc limit 1",
    )
    .bind(account_id)
    .fetch_optional(pool)
    .await
    .map_err(SnapshotError::Query)?;
    Ok(newest.and_then(|(id, resumable)| resumable.then_some(id)))
}

/// What one bookmark run has read so far.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RunTotals {
    /// Stored pages.
    pub pages: i32,
    /// Posts of those pages.
    pub posts: i32,
    /// Posts that X returned, but that could not be stored or published.
    pub skipped: i32,
}

/// Reads the counts of one run.
///
/// # Errors
/// When the run does not exist or the query fails.
pub async fn run_totals(database: &Database, run_id: Uuid) -> Result<RunTotals, SnapshotError> {
    let (pages, posts, skipped) = sqlx::query_as(
        "select pages_fetched, items_observed, skipped_count from x_archive.sync_runs \
         where id = $1",
    )
    .bind(run_id)
    .fetch_one(database.pool())
    .await
    .map_err(SnapshotError::Query)?;
    Ok(RunTotals {
        pages,
        posts,
        skipped,
    })
}
