//! States one unchanged source again.
//!
//! A synchronization that sees the same content publishes nothing, and a capture publishes only for
//! an operation. Knowledge deletes what it holds when the owner deletes the item from the library, so
//! it needs the present snapshot again when the owner brings the item back. Nothing is asked of X, and
//! no source and no revision changes.

use chrono::{DateTime, Utc};
use ratatoskr_social_contracts::SocialSourceSnapshot;
use sqlx::types::{Json, Uuid};
use sqlx::{Postgres, Transaction};
use x_persistence::database::Database;

use crate::SnapshotError;
use crate::explicit_sources::{lock_owner_post, published_snapshot};
use crate::public_capture::PublicCaptureError;
use crate::social_sources::{SourceFact, lock_source, queue_source_event};

/// What came of a request to state one source again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Restatement {
    /// One `social.source.updated.v1` with the present snapshot is queued.
    Stated,
    /// The source is there, but nothing about it may go out now: its text is not known, or its owner
    /// disconnected the account.
    Unavailable,
    /// The source is unknown, of another owner, or was removed.
    NotFound,
}

/// Why a source could not be stated again. Nothing is queued then.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum RestatementError {
    /// A query failed.
    #[error("a source could not be read")]
    Query(#[from] sqlx::Error),
    /// A synchronized source could not be locked, or its event could not be queued.
    #[error(transparent)]
    Synchronized(#[from] SnapshotError),
    /// A captured source could not be read.
    #[error(transparent)]
    Captured(#[from] PublicCaptureError),
}

/// Queues the present snapshot of one source of `owner` again, synchronized or captured. The fact
/// names no operation, because no operation waits for it.
///
/// # Errors
/// [`RestatementError`] when the database fails or a stored value does not fit the contracts.
pub async fn restate_source(
    database: &Database,
    owner: Uuid,
    source_id: Uuid,
    now: DateTime<Utc>,
) -> Result<Restatement, RestatementError> {
    let mut transaction = database.pool().begin().await?;
    let snapshot = match synchronized(&mut transaction, owner, source_id).await? {
        Found::Nothing => captured(&mut transaction, owner, source_id).await?,
        found => found,
    };
    let snapshot = match snapshot {
        Found::Nothing => return Ok(Restatement::NotFound),
        Found::Withheld => return Ok(Restatement::Unavailable),
        Found::Published(snapshot) => *snapshot,
    };
    queue_source_event(
        &mut transaction,
        owner,
        SourceFact::Updated,
        snapshot,
        now,
        None,
    )
    .await?;
    transaction.commit().await?;
    Ok(Restatement::Stated)
}

/// What the archive holds of one source.
enum Found {
    Nothing,
    Withheld,
    Published(Box<SocialSourceSnapshot>),
}

/// The state of the account, whether the source was removed, and the last published snapshot.
type SynchronizedRow = (String, bool, Option<Json<SocialSourceSnapshot>>);

async fn synchronized(
    transaction: &mut Transaction<'_, Postgres>,
    owner: Uuid,
    source_id: Uuid,
) -> Result<Found, RestatementError> {
    let place: Option<(Uuid, Uuid)> = sqlx::query_as(
        "select source.account_id, source.post_id from x_archive.social_sources source \
         join x_archive.accounts account on account.id = source.account_id \
         where source.social_source_id = $1 and account.internal_user_id = $2",
    )
    .bind(source_id)
    .bind(owner)
    .fetch_optional(&mut **transaction)
    .await?;
    let Some((account_id, post_id)) = place else {
        return Ok(Found::Nothing);
    };
    lock_source(transaction, account_id, post_id).await?;
    // The lock keeps a synchronization out, and the row lock a takedown.
    let (account, removed, snapshot): SynchronizedRow = sqlx::query_as(
        "select account.state, source.removed_at is not null, source.snapshot \
           from x_archive.social_sources source \
           join x_archive.accounts account on account.id = source.account_id \
          where source.social_source_id = $1 for update of source",
    )
    .bind(source_id)
    .fetch_one(&mut **transaction)
    .await?;
    Ok(match snapshot {
        _ if removed => Found::Nothing,
        Some(Json(snapshot)) if account != "revoked" => Found::Published(Box::new(snapshot)),
        _ => Found::Withheld,
    })
}

async fn captured(
    transaction: &mut Transaction<'_, Postgres>,
    owner: Uuid,
    source_id: Uuid,
) -> Result<Found, RestatementError> {
    let select = "select provider_post_id from x_archive.explicit_sources \
                  where social_source_id = $1 and owner = $2";
    let post: Option<String> = sqlx::query_scalar(select)
        .bind(source_id)
        .bind(owner)
        .fetch_optional(&mut **transaction)
        .await?;
    let Some(post) = post else {
        return Ok(Found::Nothing);
    };
    lock_owner_post(transaction, owner, &post).await?;
    // A deletion can have come before the lock, and a new capture of the post has another id.
    let still: Option<String> = sqlx::query_scalar(select)
        .bind(source_id)
        .bind(owner)
        .fetch_optional(&mut **transaction)
        .await?;
    if still.is_none() {
        return Ok(Found::Nothing);
    }
    let snapshot = published_snapshot(transaction, owner, &post).await?;
    Ok(snapshot.map_or(Found::Withheld, |snapshot| {
        Found::Published(Box::new(snapshot))
    }))
}
