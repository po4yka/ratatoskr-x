//! Safe, bounded incremental bookmark observations.

use std::sync::Arc;

use chrono::{DateTime, Utc};
use sqlx::types::Uuid;

use x_budget::gate::{BudgetError, BudgetGate, Clock};
use x_persistence::database::Database;

use crate::{
    BookmarkPage, BookmarkPageSource, SnapshotError, StopReason, exclusively, observed_at,
    persist_media, persist_posts, persist_relations, persist_users,
};

/// The terminal result of one incremental bookmark scan.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IncrementalOutcome {
    /// The scan reached a bookmark that a finished pass had stored, or the end of the list.
    Completed {
        /// The durable incremental run.
        run_id: Uuid,
        /// Whether the scan continued an interrupted run. Bookmarks that were added since that run
        /// started are then still unread.
        resumed: bool,
        /// Whether this was the first scan of the account and older bookmarks were left unread.
        older_unread: bool,
    },
    /// A bounded scan could not reach a known bookmark and needs a full pass.
    RequiresFullSnapshot {
        /// The non-authoritative incremental run that detected the gap.
        run_id: Uuid,
    },
    /// The scan stopped before a known bookmark. The next scan continues at its checkpoint.
    Incomplete {
        /// The stopped incremental run.
        run_id: Uuid,
        /// Why it stopped.
        reason: StopReason,
    },
}

/// The locally selected operation for a platform-scheduled bookmark command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScheduledScan {
    /// Start an observation-only bounded scan.
    Incremental,
    /// Start a complete authoritative snapshot.
    FullSnapshot,
}

/// The command type carried by the platform scheduler before it adds `cmd.`.
pub const SCHEDULED_BOOKMARK_SCAN_COMMAND: &str = "x.bookmarks.scan_requested.v1";

/// Coordinates bounded, observation-only bookmark scans.
#[derive(Clone)]
pub struct IncrementalScanService {
    database: Database,
    budget: BudgetGate,
    clock: Arc<dyn Clock>,
    page_cap: u32,
    request_cap: u32,
}

impl std::fmt::Debug for IncrementalScanService {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("IncrementalScanService")
            .finish_non_exhaustive()
    }
}

impl IncrementalScanService {
    /// Builds a bounded incremental scan service.
    #[must_use]
    pub fn new(
        database: Database,
        budget: BudgetGate,
        clock: Arc<dyn Clock>,
        page_cap: u32,
        request_cap: u32,
    ) -> Self {
        Self {
            database,
            budget,
            clock,
            page_cap,
            request_cap,
        }
    }

    /// Selects safe work for one platform-scheduler command.
    ///
    /// # Errors
    /// Returns an error for a command outside the platform command grammar.
    pub async fn scheduled_scan(
        &self,
        command_type: &str,
        account_id: Uuid,
    ) -> Result<ScheduledScan, SnapshotError> {
        if command_type != SCHEDULED_BOOKMARK_SCAN_COMMAND {
            return Err(SnapshotError::RunUnavailable);
        }
        let requires_full_snapshot = self.requires_full_snapshot(account_id).await?;
        Ok(if requires_full_snapshot {
            ScheduledScan::FullSnapshot
        } else {
            ScheduledScan::Incremental
        })
    }

    /// Runs one bounded incremental scan, or continues the last one when it was interrupted.
    ///
    /// # Errors
    /// [`SnapshotError::RunUnavailable`] when the account needs a full pass first,
    /// [`SnapshotError::AlreadyRunning`] when another pass of the account runs, and otherwise any
    /// budget, normalization or persistence failure.
    pub async fn run<S>(
        &self,
        account_id: Uuid,
        source: &S,
    ) -> Result<IncrementalOutcome, SnapshotError>
    where
        S: BookmarkPageSource,
    {
        exclusively(
            &self.database,
            account_id,
            self.run_exclusively(account_id, source),
        )
        .await
    }

    async fn run_exclusively<S>(
        &self,
        account_id: Uuid,
        source: &S,
    ) -> Result<IncrementalOutcome, SnapshotError>
    where
        S: BookmarkPageSource,
    {
        if self.requires_full_snapshot(account_id).await? {
            return Err(SnapshotError::RunUnavailable);
        }
        let first_scan = !self.has_settled_bookmark(account_id).await?;
        let mut run = self.load_or_create_run(account_id).await?;
        let mut pages_fetched = 0;

        loop {
            if pages_fetched >= self.page_cap {
                self.mark_gap(account_id, run.id).await?;
                return Ok(IncrementalOutcome::RequiresFullSnapshot { run_id: run.id });
            }
            if pages_fetched >= self.request_cap {
                return self.stop_run(&run, StopReason::RequestCap).await;
            }
            match self.budget.reserve(account_id, 1).await {
                Ok(_) => {}
                Err(BudgetError::Exhausted { reset_at }) => {
                    let reason = StopReason::BudgetExhausted {
                        resets_at: reset_at,
                    };
                    return self.stop_run(&run, reason).await;
                }
                Err(error) => {
                    self.mark_failed(run.id).await?;
                    return Err(SnapshotError::Budget(error));
                }
            }
            let page = match source.fetch_page(run.checkpoint.as_deref()).await {
                Ok(page) => page,
                Err(error) => match StopReason::try_from(error) {
                    Ok(reason) => return self.stop_run(&run, reason).await,
                    Err(error) => {
                        self.mark_failed(run.id).await?;
                        return Err(error);
                    }
                },
            };
            let accept_empty = !source.proves_list_end();
            let finished = match self
                .observe_page(&run, &page, first_scan, accept_empty)
                .await
            {
                Ok(finished) => finished,
                Err(error) => {
                    self.mark_failed(run.id).await?;
                    return Err(error);
                }
            };
            pages_fetched += 1;
            if finished {
                return Ok(IncrementalOutcome::Completed {
                    run_id: run.id,
                    resumed: run.resumed,
                    older_unread: first_scan && page.next_token.is_some(),
                });
            }
            run.checkpoint = page.next_token;
        }
    }

    async fn requires_full_snapshot(&self, account_id: Uuid) -> Result<bool, SnapshotError> {
        let state: Option<bool> = sqlx::query_scalar(
            "select requires_full_snapshot from x_archive.bookmark_incremental_state \
             where account_id = $1",
        )
        .bind(account_id)
        .fetch_optional(self.database.pool())
        .await
        .map_err(SnapshotError::Query)?;
        Ok(state.unwrap_or(false))
    }

    async fn has_settled_bookmark(&self, account_id: Uuid) -> Result<bool, SnapshotError> {
        sqlx::query_scalar(
            "select exists(select 1 from x_archive.bookmarks where account_id = $1 \
               and scan_settled and observed_removed_at is null)",
        )
        .bind(account_id)
        .fetch_one(self.database.pool())
        .await
        .map_err(SnapshotError::Query)
    }

    /// Continues the newest incremental run when it stopped with a checkpoint. A read page is paid
    /// for, so an interrupted scan does not start again at the newest bookmark.
    async fn load_or_create_run(&self, account_id: Uuid) -> Result<Run, SnapshotError> {
        let interrupted: Option<(Uuid, String, Option<String>)> = sqlx::query_as(
            "select id, state, checkpoint from x_archive.sync_runs \
             where account_id = $1 and run_type = 'incremental' \
             order by started_at desc, id desc limit 1",
        )
        .bind(account_id)
        .fetch_optional(self.database.pool())
        .await
        .map_err(SnapshotError::Query)?;
        if let Some((id, state, Some(checkpoint))) = interrupted
            && state != "completed"
        {
            sqlx::query(
                "update x_archive.sync_runs set state = 'running', finished_at = null, \
                 stop_reason = null where id = $1",
            )
            .bind(id)
            .execute(self.database.pool())
            .await
            .map_err(SnapshotError::Query)?;
            return Ok(Run {
                id,
                account_id,
                checkpoint: Some(checkpoint),
                resumed: true,
            });
        }
        let id = sqlx::query_scalar(
            "insert into x_archive.sync_runs (account_id, run_type, state) \
             values ($1, 'incremental', 'running') returning id",
        )
        .bind(account_id)
        .fetch_one(self.database.pool())
        .await
        .map_err(SnapshotError::Query)?;
        Ok(Run {
            id,
            account_id,
            checkpoint: None,
            resumed: false,
        })
    }

    /// Stores one page and returns whether the scan is finished with it. The page, its checkpoint
    /// and the completion commit together.
    async fn observe_page(
        &self,
        run: &Run,
        page: &BookmarkPage,
        first_scan: bool,
        accept_empty: bool,
    ) -> Result<bool, SnapshotError> {
        let normalized = page.normalize(accept_empty)?;
        let observation_time = observed_at(self.clock.as_ref());
        let mut transaction = self
            .database
            .pool()
            .begin()
            .await
            .map_err(SnapshotError::Query)?;
        // Before the upsert, which would make a bookmark of this page look known.
        let reached_known =
            is_settled_bookmark(&mut transaction, run.account_id, page.last_post_id()).await?;
        let users = persist_users(&mut transaction, normalized.users()).await?;
        let posts = persist_posts(&mut transaction, normalized.posts(), &users).await?;
        persist_relations(&mut transaction, normalized.relations(), &posts).await?;
        persist_media(&mut transaction, normalized.media(), &posts).await?;
        let unpublished = crate::social_sources::publish_bookmark_sources(
            &mut transaction,
            run.account_id,
            run.id,
            posts.values().copied(),
            observation_time,
        )
        .await?;
        upsert_observed_bookmarks(
            &mut transaction,
            run.account_id,
            Some(run.id),
            posts.values().copied(),
            observation_time,
        )
        .await?;
        sqlx::query(
            "update x_archive.sync_runs set checkpoint = $2, pages_fetched = pages_fetched + 1, \
             items_observed = items_observed + $3, skipped_count = skipped_count + $4 \
             where id = $1",
        )
        .bind(run.id)
        .bind(&page.next_token)
        .bind(statistic(posts.len())?)
        .bind(statistic(page.skipped + unpublished)?)
        .execute(&mut *transaction)
        .await
        .map_err(SnapshotError::Query)?;
        let finished = reached_known || first_scan || page.next_token.is_none();
        if finished {
            complete_run(&mut transaction, run, observation_time).await?;
        }
        transaction.commit().await.map_err(SnapshotError::Query)?;
        Ok(finished)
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

    async fn mark_gap(&self, account_id: Uuid, run_id: Uuid) -> Result<(), SnapshotError> {
        let observed_at = observed_at(self.clock.as_ref());
        let mut transaction = self
            .database
            .pool()
            .begin()
            .await
            .map_err(SnapshotError::Query)?;
        sqlx::query(
            "update x_archive.sync_runs set state = 'failed', finished_at = $2, checkpoint = null \
             where id = $1",
        )
        .bind(run_id)
        .bind(observed_at)
        .execute(&mut *transaction)
        .await
        .map_err(SnapshotError::Query)?;
        sqlx::query(
            "insert into x_archive.bookmark_incremental_state \
             (account_id, requires_full_snapshot, last_outcome, last_incremental_run_id, updated_at) \
             values ($1, true, 'gap', $2, $3) on conflict (account_id) do update set \
             requires_full_snapshot = true, last_outcome = 'gap', \
             last_incremental_run_id = excluded.last_incremental_run_id, updated_at = excluded.updated_at",
        )
        .bind(account_id)
        .bind(run_id)
        .bind(observed_at)
        .execute(&mut *transaction)
        .await
        .map_err(SnapshotError::Query)?;
        transaction.commit().await.map_err(SnapshotError::Query)
    }

    async fn stop_run(
        &self,
        run: &Run,
        reason: StopReason,
    ) -> Result<IncrementalOutcome, SnapshotError> {
        let observed_at = observed_at(self.clock.as_ref());
        let mut transaction = self
            .database
            .pool()
            .begin()
            .await
            .map_err(SnapshotError::Query)?;
        record_stop(&mut transaction, run.id, reason, observed_at).await?;
        record_outcome(&mut transaction, run, reason.as_str(), observed_at).await?;
        transaction.commit().await.map_err(SnapshotError::Query)?;
        Ok(IncrementalOutcome::Incomplete {
            run_id: run.id,
            reason,
        })
    }
}

#[derive(Debug)]
struct Run {
    id: Uuid,
    account_id: Uuid,
    checkpoint: Option<String>,
    resumed: bool,
}

/// Whether `provider_post_id` is an active bookmark that a finished pass stored.
async fn is_settled_bookmark(
    transaction: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    account_id: Uuid,
    provider_post_id: Option<&str>,
) -> Result<bool, SnapshotError> {
    sqlx::query_scalar(
        "select exists(select 1 from x_archive.bookmarks bookmark \
           join x_archive.posts post on post.id = bookmark.post_id \
           where bookmark.account_id = $1 and post.provider_id = $2 \
             and bookmark.scan_settled and bookmark.observed_removed_at is null)",
    )
    .bind(account_id)
    .bind(provider_post_id)
    .fetch_one(&mut **transaction)
    .await
    .map_err(SnapshotError::Query)
}

/// Marks the run complete and its bookmarks as places where a later scan may stop.
async fn complete_run(
    transaction: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    run: &Run,
    completed_at: DateTime<Utc>,
) -> Result<(), SnapshotError> {
    sqlx::query(
        "update x_archive.sync_runs set state = 'completed', finished_at = $2, checkpoint = null \
         where id = $1",
    )
    .bind(run.id)
    .bind(completed_at)
    .execute(&mut **transaction)
    .await
    .map_err(SnapshotError::Query)?;
    sqlx::query(
        "update x_archive.bookmarks set scan_settled = true \
         where account_id = $1 and last_incremental_run_id = $2 and observed_removed_at is null",
    )
    .bind(run.account_id)
    .bind(run.id)
    .execute(&mut **transaction)
    .await
    .map_err(SnapshotError::Query)?;
    record_outcome(transaction, run, "completed", completed_at).await
}

async fn record_outcome(
    transaction: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    run: &Run,
    outcome: &str,
    observed_at: DateTime<Utc>,
) -> Result<(), SnapshotError> {
    sqlx::query(
        "insert into x_archive.bookmark_incremental_state \
         (account_id, last_outcome, last_incremental_run_id, updated_at) \
         values ($1, $2, $3, $4) on conflict (account_id) do update set \
         last_outcome = excluded.last_outcome, \
         last_incremental_run_id = excluded.last_incremental_run_id, \
         updated_at = excluded.updated_at",
    )
    .bind(run.account_id)
    .bind(outcome)
    .bind(run.id)
    .bind(observed_at)
    .execute(&mut **transaction)
    .await
    .map_err(SnapshotError::Query)?;
    Ok(())
}

/// Records why a run stopped. A rejected continuation token is dropped, because no later request
/// can use it.
pub(crate) async fn record_stop(
    connection: &mut sqlx::PgConnection,
    run_id: Uuid,
    reason: StopReason,
    stopped_at: DateTime<Utc>,
) -> Result<(), SnapshotError> {
    sqlx::query(
        "update x_archive.sync_runs set state = 'failed', finished_at = $2, stop_reason = $3, \
         checkpoint = case when $3 = 'continuation_rejected' then null else checkpoint end \
         where id = $1",
    )
    .bind(run_id)
    .bind(stopped_at)
    .bind(reason.as_str())
    .execute(connection)
    .await
    .map_err(SnapshotError::Query)?;
    Ok(())
}

/// Converts a count of one page to the integer that the statistics columns hold.
pub(crate) fn statistic(count: usize) -> Result<i32, SnapshotError> {
    i32::try_from(count).map_err(|_| SnapshotError::StatisticsOverflow)
}

/// Stores what a page showed: these posts are bookmarked now. `run_id` is null for a full pass.
pub(crate) async fn upsert_observed_bookmarks<I>(
    transaction: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    account_id: Uuid,
    run_id: Option<Uuid>,
    post_ids: I,
    observed_at: DateTime<Utc>,
) -> Result<(), SnapshotError>
where
    I: IntoIterator<Item = Uuid>,
{
    for post_id in post_ids {
        sqlx::query(
            "insert into x_archive.bookmarks (account_id, post_id, first_observed_saved_at, \
             last_observed_saved_at, observed_removed_at, observed_removed_snapshot_id, \
             last_incremental_run_id) values ($1, $2, $3, $3, null, null, $4) \
             on conflict (account_id, post_id) do update set \
             last_observed_saved_at = excluded.last_observed_saved_at, observed_removed_at = null, \
             observed_removed_snapshot_id = null, last_incremental_run_id = \
               coalesce(excluded.last_incremental_run_id, bookmarks.last_incremental_run_id), \
             scan_settled = bookmarks.scan_settled and bookmarks.observed_removed_at is null",
        )
        .bind(account_id)
        .bind(post_id)
        .bind(observed_at)
        .bind(run_id)
        .execute(&mut **transaction)
        .await
        .map_err(SnapshotError::Query)?;
    }
    Ok(())
}
