//! Complete bookmark snapshots with durable checkpoints and atomic authority.

mod articles;
mod compliance;
mod envelopes;
mod explicit_intake;
mod explicit_sources;
mod folders;
mod incremental;
mod knowledge;
pub mod library;
mod listing;
mod notices;
mod official_bookmarks;
mod pages;
mod persist;
mod public_capture;
mod public_post;
mod restatement;
mod social_sources;
mod writeback;

#[cfg(feature = "test-support")]
pub mod test_support;

pub use articles::{
    ArticleCaptureError, ArticleCaptureService, ExtractorReportHandler, SelectedArticleUrl,
    select_external_expanded_urls,
};
pub use compliance::{
    ComplianceAvailability, ComplianceObservation, ComplianceRevalidationError,
    ComplianceRevalidationService, ComplianceRevalidationSource, ComplianceRunSummary,
    ComplianceSourceError,
};
pub use envelopes::QueueError;
pub use explicit_intake::{CaptureMethod, CaptureRequest, accept_capture, refuse_capture};
pub use public_capture::{
    CapturePolicy, CaptureRunSummary, PublicCaptureError, PublicCaptureWorker, PublicReader,
    PublicReaderError,
};
pub use public_post::{
    AppBearerResolver, PublicAnswer, PublicAuthor, PublicPost, PublicPostConfigError,
    PublicPostFailure, PublicPostResolver, ReturnedResources,
};

pub use listing::{RunTotals, run_totals};
pub use notices::{SyncBlock, note_lost_connections, note_sync_block};

pub use folders::{
    FolderCapability, FolderMembershipPage, FolderMembershipPageSource,
    FolderMembershipSourceError, FolderSnapshotOutcome, FolderSnapshotService, NativeFolder,
};
pub use incremental::{
    IncrementalOutcome, IncrementalScanService, SCHEDULED_BOOKMARK_SCAN_COMMAND, ScheduledScan,
};
pub use knowledge::{
    KnowledgeAnalysisAdmission, KnowledgeAnalysisService, KnowledgeIntegrationError,
};
pub use official_bookmarks::{
    BookmarkSourceConfigError, OfficialBookmarkAccess, OfficialBookmarkSettings,
    OfficialBookmarkSource,
};
pub use pages::{BookmarkPage, BookmarkPageSource, BookmarkSourceError, StopReason};
pub use restatement::{Restatement, RestatementError, restate_source};
pub use writeback::{
    BookmarkAction, BookmarkAdmissionRefusal, BookmarkDryRunOutcome, BookmarkDryRunResult,
    BookmarkMutationProvider, BookmarkProviderError, BookmarkProviderEvidence,
    BookmarkProviderSuccess, BookmarkWriteConsent, BookmarkWriteRequest, BookmarkWriteResult,
    BookmarkWriteStatus, BookmarkWritebackError, BookmarkWritebackService, ConsentSurfaceId,
    OfficialBookmarkProvider,
};

use std::sync::Arc;

use chrono::{DateTime, Utc};
use sqlx::types::Uuid;

use x_budget::gate::{BudgetError, BudgetGate, Clock};
use x_persistence::database::Database;
use x_persistence::sync_lock::AccountSyncLock;

use incremental::statistic;

pub(crate) use persist::{persist_media, persist_posts, persist_relations, persist_users};

/// The terminal result of one snapshot attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SnapshotOutcome {
    /// The run has a durable checkpoint but is not authoritative.
    Incomplete {
        /// The run to resume with the saved checkpoint.
        run_id: Uuid,
        /// Why it stopped.
        reason: StopReason,
    },
    /// The source listed all that it lists, which does not prove that nothing else is bookmarked.
    /// The observed bookmarks are stored, no bookmark is removed, and the authority is unchanged.
    Listed {
        /// The finished run.
        run_id: Uuid,
        /// Active bookmarks of the archive that the pass did not see.
        not_seen: i64,
    },
    /// A complete snapshot atomically became current account authority.
    Completed {
        /// The completed run.
        run_id: Uuid,
        /// The snapshot that now has absence authority.
        snapshot_id: Uuid,
    },
}

/// Failures that prevent the snapshot runner from recording an outcome.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum SnapshotError {
    /// The source run is not resumable for the supplied account.
    #[error("the requested bookmark snapshot run is unavailable")]
    RunUnavailable,
    /// Another pass of the same account runs now.
    #[error("another bookmark pass of this account is running")]
    AlreadyRunning,
    /// The bookmark source failed for a local reason.
    #[error("the bookmark source failed locally")]
    Source(#[source] Box<dyn std::error::Error + Send + Sync>),
    /// The account lock could not be taken.
    #[error(transparent)]
    Persistence(#[from] x_persistence::error::PersistenceError),
    /// A durable budget operation failed unexpectedly.
    #[error(transparent)]
    Budget(#[from] BudgetError),
    /// The official provider payload could not be normalized.
    #[error(transparent)]
    Normalize(#[from] x_normalize::error::NormalizeError),
    /// A normalized record could not be represented by the pinned shared contract.
    #[error("a normalized source does not satisfy the shared social contract")]
    Contract(#[source] serde_json::Error),
    /// A database query failed.
    #[error("a bookmark snapshot database query failed")]
    Query(#[source] sqlx::Error),
    /// The source event could not be built or queued as a complete envelope.
    #[error(transparent)]
    Queue(#[from] QueueError),
    /// A linked-article capture could not be recorded or queued.
    #[error(transparent)]
    Article(#[from] ArticleCaptureError),
    /// A normalized post did not have its required normalized author row.
    #[error("a normalized post had no persisted author row")]
    PersistedAuthorMissing,
    /// A database count cannot fit in the schema's bounded integer statistics fields.
    #[error("bookmark snapshot statistics exceed the supported range")]
    StatisticsOverflow,
}

/// Coordinates one account's full bookmark snapshot.
#[derive(Clone)]
pub struct BookmarkSnapshotService {
    database: Database,
    budget: BudgetGate,
    clock: Arc<dyn Clock>,
}

impl std::fmt::Debug for BookmarkSnapshotService {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("BookmarkSnapshotService")
            .finish_non_exhaustive()
    }
}

impl BookmarkSnapshotService {
    /// Builds a snapshot service over the existing durable budget and database boundaries.
    #[must_use]
    pub fn new(database: Database, budget: BudgetGate, clock: Arc<dyn Clock>) -> Self {
        Self {
            database,
            budget,
            clock,
        }
    }

    /// Starts a fresh full snapshot or resumes the named unfinished run.
    ///
    /// A source or budget-exhaustion outcome is persisted as a resumable
    /// incomplete run. Other failures are returned after the run is marked
    /// failed, and none can acquire absence authority.
    ///
    /// # Errors
    /// Returns an error when normalization, persistence, the durable budget,
    /// or the selected resumable run cannot be used.
    pub async fn run<S>(
        &self,
        account_id: Uuid,
        source: &S,
        resume_run_id: Option<Uuid>,
    ) -> Result<SnapshotOutcome, SnapshotError>
    where
        S: BookmarkPageSource,
    {
        exclusively(
            &self.database,
            account_id,
            self.run_exclusively(account_id, source, resume_run_id),
        )
        .await
    }

    /// The newest full pass of the account that stopped with a checkpoint.
    ///
    /// # Errors
    /// When the query fails.
    pub async fn unfinished_run(&self, account_id: Uuid) -> Result<Option<Uuid>, SnapshotError> {
        listing::unfinished_run(self.database.pool(), account_id).await
    }

    async fn run_exclusively<S>(
        &self,
        account_id: Uuid,
        source: &S,
        resume_run_id: Option<Uuid>,
    ) -> Result<SnapshotOutcome, SnapshotError>
    where
        S: BookmarkPageSource,
    {
        let mut run = self.load_or_create_run(account_id, resume_run_id).await?;

        loop {
            if let Err(error) = self.budget.reserve(account_id, 1).await {
                if let BudgetError::Exhausted { reset_at } = error {
                    let reason = StopReason::BudgetExhausted {
                        resets_at: reset_at,
                    };
                    return self.stop_run(run.id, reason).await;
                }
                self.mark_failed(run.id).await?;
                return Err(SnapshotError::Budget(error));
            }

            let page = match source.fetch_page(run.checkpoint.as_deref()).await {
                Ok(page) => page,
                Err(error) => match StopReason::try_from(error) {
                    Ok(reason) => return self.stop_run(run.id, reason).await,
                    Err(error) => {
                        self.mark_failed(run.id).await?;
                        return Err(error);
                    }
                },
            };
            let next_token = page.next_token.clone();
            let observation_time = observed_at(self.clock.as_ref());

            let list_end_is_proof = source.proves_list_end();
            let not_seen = match self
                .stage_page(&run, page, observation_time, list_end_is_proof)
                .await
            {
                Ok(not_seen) => not_seen,
                Err(error) => {
                    self.mark_failed(run.id).await?;
                    return Err(error);
                }
            };
            if let Some(not_seen) = not_seen {
                return Ok(SnapshotOutcome::Listed {
                    run_id: run.id,
                    not_seen,
                });
            }
            run.checkpoint = next_token;

            if run.checkpoint.is_none() {
                self.complete_run(account_id, &run).await?;
                return Ok(SnapshotOutcome::Completed {
                    run_id: run.id,
                    snapshot_id: run.snapshot_id,
                });
            }
        }
    }

    async fn load_or_create_run(
        &self,
        account_id: Uuid,
        resume_run_id: Option<Uuid>,
    ) -> Result<Run, SnapshotError> {
        match resume_run_id {
            Some(run_id) => self.resume_run(account_id, run_id).await,
            None => self.create_run(account_id).await,
        }
    }

    async fn create_run(&self, account_id: Uuid) -> Result<Run, SnapshotError> {
        let mut transaction = self
            .database
            .pool()
            .begin()
            .await
            .map_err(SnapshotError::Query)?;
        let run_id: Uuid = sqlx::query_scalar(
            "insert into x_archive.sync_runs (account_id, run_type, state) \
             values ($1, 'full', 'running') returning id",
        )
        .bind(account_id)
        .fetch_one(&mut *transaction)
        .await
        .map_err(SnapshotError::Query)?;
        let snapshot_id: Uuid = sqlx::query_scalar(
            "insert into x_archive.snapshots (sync_run_id) values ($1) returning id",
        )
        .bind(run_id)
        .fetch_one(&mut *transaction)
        .await
        .map_err(SnapshotError::Query)?;
        transaction.commit().await.map_err(SnapshotError::Query)?;

        Ok(Run {
            id: run_id,
            account_id,
            snapshot_id,
            checkpoint: None,
        })
    }

    async fn resume_run(&self, account_id: Uuid, run_id: Uuid) -> Result<Run, SnapshotError> {
        let row: Option<(Uuid, Option<String>)> = sqlx::query_as(
            "select snapshot.id, run.checkpoint \
             from x_archive.sync_runs run \
             join x_archive.snapshots snapshot on snapshot.sync_run_id = run.id \
             where run.id = $1 and run.account_id = $2 and run.run_type = 'full' \
               and run.state in ('running', 'failed')",
        )
        .bind(run_id)
        .bind(account_id)
        .fetch_optional(self.database.pool())
        .await
        .map_err(SnapshotError::Query)?;
        let Some((snapshot_id, checkpoint)) = row else {
            return Err(SnapshotError::RunUnavailable);
        };
        sqlx::query(
            "update x_archive.sync_runs set state = 'running', finished_at = null, \
             stop_reason = null where id = $1",
        )
        .bind(run_id)
        .execute(self.database.pool())
        .await
        .map_err(SnapshotError::Query)?;

        Ok(Run {
            id: run_id,
            account_id,
            snapshot_id,
            checkpoint,
        })
    }

    /// Stores one page. The last page of a list that is no proof also finishes its run in the same
    /// transaction, and the count of bookmarks that the pass did not see is returned.
    async fn stage_page(
        &self,
        run: &Run,
        page: BookmarkPage,
        observed_at: DateTime<Utc>,
        list_end_is_proof: bool,
    ) -> Result<Option<i64>, SnapshotError> {
        let normalized = page.normalize(!list_end_is_proof)?;
        let item_count = statistic(normalized.posts().len())?;
        let mut transaction = self
            .database
            .pool()
            .begin()
            .await
            .map_err(SnapshotError::Query)?;
        let users = persist_users(&mut transaction, normalized.users()).await?;
        let posts = persist_posts(&mut transaction, normalized.posts(), &users).await?;
        persist_relations(&mut transaction, normalized.relations(), &posts).await?;
        persist_media(&mut transaction, normalized.media(), &posts).await?;
        let unpublished = social_sources::publish_bookmark_sources(
            &mut transaction,
            run.account_id,
            run.id,
            posts.values().copied(),
            observed_at,
        )
        .await?;
        for post_id in posts.values() {
            sqlx::query(
                "insert into x_archive.snapshot_bookmark_items (snapshot_id, post_id, observed_at) \
                 values ($1, $2, $3) on conflict (snapshot_id, post_id) do update \
                 set observed_at = excluded.observed_at",
            )
            .bind(run.snapshot_id)
            .bind(*post_id)
            .bind(observed_at)
            .execute(&mut *transaction)
            .await
            .map_err(SnapshotError::Query)?;
        }
        sqlx::query(
            "update x_archive.sync_runs set checkpoint = $2, pages_fetched = pages_fetched + 1, \
             items_observed = items_observed + $3, skipped_count = skipped_count + $4 \
             where id = $1 and state = 'running'",
        )
        .bind(run.id)
        .bind(&page.next_token)
        .bind(item_count)
        .bind(statistic(page.skipped + unpublished)?)
        .execute(&mut *transaction)
        .await
        .map_err(SnapshotError::Query)?;
        let mut not_seen = None;
        if !list_end_is_proof {
            // The page is paid for, so its bookmarks are visible before the pass ends.
            incremental::upsert_observed_bookmarks(
                &mut transaction,
                run.account_id,
                None,
                posts.values().copied(),
                observed_at,
            )
            .await?;
            if page.next_token.is_none() {
                not_seen = Some(listing::finish(&mut transaction, run, observed_at).await?);
            }
        }
        transaction.commit().await.map_err(SnapshotError::Query)?;
        Ok(not_seen)
    }

    async fn stop_run(
        &self,
        run_id: Uuid,
        reason: StopReason,
    ) -> Result<SnapshotOutcome, SnapshotError> {
        let mut connection = self
            .database
            .pool()
            .acquire()
            .await
            .map_err(SnapshotError::Query)?;
        let stopped_at = observed_at(self.clock.as_ref());
        incremental::record_stop(&mut connection, run_id, reason, stopped_at).await?;
        Ok(SnapshotOutcome::Incomplete { run_id, reason })
    }

    async fn mark_failed(&self, run_id: Uuid) -> Result<(), SnapshotError> {
        sqlx::query(
            "update x_archive.sync_runs set state = 'failed', finished_at = $2 where id = $1",
        )
        .bind(run_id)
        .bind(observed_at(self.clock.as_ref()))
        .execute(self.database.pool())
        .await
        .map_err(SnapshotError::Query)?;
        Ok(())
    }

    async fn complete_run(&self, account_id: Uuid, run: &Run) -> Result<(), SnapshotError> {
        let completed_at = observed_at(self.clock.as_ref());
        let mut transaction = self
            .database
            .pool()
            .begin()
            .await
            .map_err(SnapshotError::Query)?;
        lock_finalization(&mut transaction, account_id, run).await?;
        let statistics =
            reconcile_bookmarks(&mut transaction, account_id, run, completed_at).await?;
        reconcile_uncertain_bookmark_writes(&mut transaction, account_id, run, completed_at)
            .await?;
        record_completion(&mut transaction, run, completed_at, statistics).await?;
        listing::settle_items(&mut transaction, run, completed_at).await?;
        replace_authority(&mut transaction, account_id, run.snapshot_id, completed_at).await?;
        transaction.commit().await.map_err(SnapshotError::Query)?;
        Ok(())
    }
}

#[derive(Debug)]
struct Run {
    id: Uuid,
    account_id: Uuid,
    snapshot_id: Uuid,
    checkpoint: Option<String>,
}

#[derive(Debug, Clone, Copy)]
struct ReconciliationStatistics {
    added: i32,
    retained: i32,
    removed: i32,
}

async fn lock_finalization(
    transaction: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    account_id: Uuid,
    run: &Run,
) -> Result<(), SnapshotError> {
    sqlx::query("set transaction isolation level serializable")
        .execute(&mut **transaction)
        .await
        .map_err(SnapshotError::Query)?;
    sqlx::query("select pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(account_id.to_string())
        .execute(&mut **transaction)
        .await
        .map_err(SnapshotError::Query)?;
    let current: Option<(bool, String)> = sqlx::query_as(
        "select snapshot.complete, run.state from x_archive.snapshots snapshot \
         join x_archive.sync_runs run on run.id = snapshot.sync_run_id \
         where snapshot.id = $1 and run.id = $2 and run.account_id = $3 for update",
    )
    .bind(run.snapshot_id)
    .bind(run.id)
    .bind(account_id)
    .fetch_optional(&mut **transaction)
    .await
    .map_err(SnapshotError::Query)?;
    if matches!(current, Some((false, state)) if state == "running") {
        Ok(())
    } else {
        Err(SnapshotError::RunUnavailable)
    }
}

async fn reconcile_bookmarks(
    transaction: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    account_id: Uuid,
    run: &Run,
    completed_at: DateTime<Utc>,
) -> Result<ReconciliationStatistics, SnapshotError> {
    let added_count: i64 = sqlx::query_scalar(
        "select count(*) from x_archive.snapshot_bookmark_items item \
         left join x_archive.bookmarks bookmark on bookmark.account_id = $1 \
           and bookmark.post_id = item.post_id and bookmark.observed_removed_at is null \
         where item.snapshot_id = $2 and bookmark.id is null",
    )
    .bind(account_id)
    .bind(run.snapshot_id)
    .fetch_one(&mut **transaction)
    .await
    .map_err(SnapshotError::Query)?;
    let retained_count: i64 = sqlx::query_scalar(
        "select count(*) from x_archive.snapshot_bookmark_items item \
         join x_archive.bookmarks bookmark on bookmark.account_id = $1 \
           and bookmark.post_id = item.post_id and bookmark.observed_removed_at is null \
         where item.snapshot_id = $2",
    )
    .bind(account_id)
    .bind(run.snapshot_id)
    .fetch_one(&mut **transaction)
    .await
    .map_err(SnapshotError::Query)?;
    upsert_active_bookmarks(transaction, account_id, run.snapshot_id).await?;
    let removed_count =
        record_absent_bookmarks(transaction, account_id, run.snapshot_id, completed_at).await?;

    Ok(ReconciliationStatistics {
        added: i32::try_from(added_count).map_err(|_| SnapshotError::StatisticsOverflow)?,
        retained: i32::try_from(retained_count).map_err(|_| SnapshotError::StatisticsOverflow)?,
        removed: i32::try_from(removed_count).map_err(|_| SnapshotError::StatisticsOverflow)?,
    })
}

async fn upsert_active_bookmarks(
    transaction: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    account_id: Uuid,
    snapshot_id: Uuid,
) -> Result<(), SnapshotError> {
    sqlx::query(
        "insert into x_archive.bookmarks (account_id, post_id, first_observed_saved_at, \
         last_observed_saved_at, observed_removed_at, observed_removed_snapshot_id) \
         select $1, item.post_id, item.observed_at, item.observed_at, null, null \
         from x_archive.snapshot_bookmark_items item where item.snapshot_id = $2 \
         on conflict (account_id, post_id) do update set \
         last_observed_saved_at = excluded.last_observed_saved_at, observed_removed_at = null, \
         observed_removed_snapshot_id = null, last_incremental_run_id = null, \
         scan_settled = bookmarks.scan_settled and bookmarks.observed_removed_at is null",
    )
    .bind(account_id)
    .bind(snapshot_id)
    .execute(&mut **transaction)
    .await
    .map_err(SnapshotError::Query)?;
    Ok(())
}

async fn record_absent_bookmarks(
    transaction: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    account_id: Uuid,
    snapshot_id: Uuid,
    completed_at: DateTime<Utc>,
) -> Result<u64, SnapshotError> {
    let removed_bookmarks: Vec<(Uuid, Option<Uuid>)> = sqlx::query_as(
        "update x_archive.bookmarks bookmark set observed_removed_at = $3, \
         observed_removed_snapshot_id = $2 where bookmark.account_id = $1 \
         and bookmark.observed_removed_at is null and not exists ( \
           select 1 from x_archive.snapshot_bookmark_items item \
           where item.snapshot_id = $2 and item.post_id = bookmark.post_id
         ) returning bookmark.id, bookmark.last_incremental_run_id",
    )
    .bind(account_id)
    .bind(snapshot_id)
    .bind(completed_at)
    .fetch_all(&mut **transaction)
    .await
    .map_err(SnapshotError::Query)?;
    for (bookmark_id, incremental_run_id) in &removed_bookmarks {
        if incremental_run_id.is_none() {
            continue;
        }
        sqlx::query(
            "insert into x_archive.bookmark_reconciliation_repairs (snapshot_id, bookmark_id, reason) \
             values ($1, $2, 'incremental_drift') on conflict (snapshot_id, bookmark_id) do nothing",
        )
        .bind(snapshot_id)
        .bind(bookmark_id)
        .execute(&mut **transaction)
        .await
        .map_err(SnapshotError::Query)?;
    }
    u64::try_from(removed_bookmarks.len()).map_err(|_| SnapshotError::StatisticsOverflow)
}

async fn reconcile_uncertain_bookmark_writes(
    transaction: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    account_id: Uuid,
    run: &Run,
    completed_at: DateTime<Utc>,
) -> Result<(), SnapshotError> {
    let operations: Vec<(Uuid, String, bool)> = sqlx::query_as(
        "select operation.id, operation.action, exists( \
           select 1 from x_archive.snapshot_bookmark_items item \
           join x_archive.posts post on post.id = item.post_id \
           where item.snapshot_id = $2 and post.provider_id = operation.provider_post_id \
         ) \
         from x_archive.bookmark_write_operations operation \
         where operation.account_id = $1 and operation.status = 'uncertain' \
         for update",
    )
    .bind(account_id)
    .bind(run.snapshot_id)
    .fetch_all(&mut **transaction)
    .await
    .map_err(SnapshotError::Query)?;
    for (operation_id, action, present) in operations {
        let requested_state_is_current =
            (action == "add" && present) || (action == "remove" && !present);
        let status = if requested_state_is_current {
            "reconciled_succeeded"
        } else {
            "reconciled_not_current"
        };
        let outcome = if present {
            "complete_snapshot_present"
        } else {
            "complete_snapshot_absent"
        };
        sqlx::query(
            "update x_archive.bookmark_write_operations \
             set status = $2, outcome = $3, projection_observed_at = $4, updated_at = $4 \
             where id = $1 and status = 'uncertain'",
        )
        .bind(operation_id)
        .bind(status)
        .bind(outcome)
        .bind(completed_at)
        .execute(&mut **transaction)
        .await
        .map_err(SnapshotError::Query)?;
        sqlx::query(
            "insert into x_archive.bookmark_write_audit_events \
             (id, account_id, operation_id, consent_id, internal_user_id, action, provider_post_id, \
              surface, event_class, occurred_at, correlation_id, idempotency_digest, \
              provider_request_id, details) \
             select encode(set_byte(uuid_send(gen_random_uuid()), 0, 8), 'hex')::uuid, \
                    operation.account_id, operation.id, operation.consent_id, \
                    operation.internal_user_id, operation.action, operation.provider_post_id, \
                    consent.surface, 'snapshot_reconciled', $2, operation.id::text, \
                    operation.idempotency_digest, \
                    operation.provider_request_id, \
                    jsonb_build_object('snapshot_id', $3::text, 'result', $4::text) \
             from x_archive.bookmark_write_operations operation \
             join x_archive.bookmark_write_consents consent on consent.id = operation.consent_id \
             where operation.id = $1",
        )
        .bind(operation_id)
        .bind(completed_at)
        .bind(run.snapshot_id.to_string())
        .bind(status)
        .execute(&mut **transaction)
        .await
        .map_err(SnapshotError::Query)?;
    }
    Ok(())
}

async fn record_completion(
    transaction: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    run: &Run,
    completed_at: DateTime<Utc>,
    statistics: ReconciliationStatistics,
) -> Result<(), SnapshotError> {
    sqlx::query(
        "update x_archive.sync_runs set state = 'completed', finished_at = $2, \
         added_count = $3, retained_count = $4, removed_count = $5, checkpoint = null \
         where id = $1",
    )
    .bind(run.id)
    .bind(completed_at)
    .bind(statistics.added)
    .bind(statistics.retained)
    .bind(statistics.removed)
    .execute(&mut **transaction)
    .await
    .map_err(SnapshotError::Query)?;
    sqlx::query(
        "update x_archive.snapshots set complete = true, completed_at = $2, \
         page_count = (select pages_fetched from x_archive.sync_runs where id = $1) \
         where id = $3",
    )
    .bind(run.id)
    .bind(completed_at)
    .bind(run.snapshot_id)
    .execute(&mut **transaction)
    .await
    .map_err(SnapshotError::Query)?;
    Ok(())
}

async fn replace_authority(
    transaction: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    account_id: Uuid,
    snapshot_id: Uuid,
    completed_at: DateTime<Utc>,
) -> Result<(), SnapshotError> {
    sqlx::query(
        "insert into x_archive.bookmark_snapshot_authority (account_id, snapshot_id, updated_at) \
         values ($1, $2, $3) on conflict (account_id) do update set \
         snapshot_id = excluded.snapshot_id, updated_at = excluded.updated_at",
    )
    .bind(account_id)
    .bind(snapshot_id)
    .bind(completed_at)
    .execute(&mut **transaction)
    .await
    .map_err(SnapshotError::Query)?;
    Ok(())
}

/// Runs `pass` while no other pass of the account runs in any process.
pub(crate) async fn exclusively<T>(
    database: &Database,
    account_id: Uuid,
    pass: impl Future<Output = Result<T, SnapshotError>>,
) -> Result<T, SnapshotError> {
    let Some(lock) = AccountSyncLock::try_acquire(database, account_id).await? else {
        return Err(SnapshotError::AlreadyRunning);
    };
    let outcome = pass.await;
    // The outcome is already stored. A lock that cannot be released ends with its connection.
    if lock.release().await.is_err() {
        tracing::warn!(%account_id, "the bookmark pass lock was not released explicitly");
    }
    outcome
}

/// Returns an observation timestamp through the service's injected clock.
fn observed_at(clock: &dyn Clock) -> DateTime<Utc> {
    clock.now()
}
