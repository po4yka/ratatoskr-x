//! The worker for captures without a text (XR-021 CONTRACTS.md S10 CD2, CD5 and CD6).
//!
//! The intake leaves a link of an unknown post as a queued `explicit_captures` row that names its
//! owner. This worker claims due rows, asks the injected [`PublicPostResolver`] for the post (a
//! paid, app-only call that returns only what any reader may see), and commits exactly one outcome
//! per capture in one transaction. It asks only while the daily limit has room, and never for a
//! post whose text this owner already has. Without a reader or without room the link is preserved.
//!
//! The worker never reads rows another tenant's sync produced. Its tables are keyed by the owner.

use std::sync::Arc;

use chrono::{DateTime, Duration, Utc};
use ratatoskr_identifiers::{CommandId, OperationId};
use ratatoskr_service_runtime::{Attempt, BoxError};
use ratatoskr_social_contracts::{
    SocialContractError, SourceUnavailability, preserved_report, unavailable_report,
};
use sqlx::types::Uuid;
use sqlx::{Postgres, Transaction};
use tokio_util::sync::CancellationToken;
use x_budget::gate::Clock;
use x_budget::spend::{ResourcePrices, Spend, SpendError, SpendGate};
use x_persistence::database::Database;
use x_persistence::outbox::OutboxError;

use crate::SnapshotError;
use crate::envelopes::QueueError;
use crate::explicit_intake::finish;
use crate::explicit_sources::{
    Capture, answer_from_archive, lock_owner_post, queue_report, remove_deleted, save_link,
    save_post,
};
use crate::public_post::{PublicPost, PublicPostFailure, PublicPostResolver};

/// How long a claimed capture stays invisible to other workers while it is being resolved.
const LEASE: Duration = Duration::seconds(120);
/// The first retry delay; each further transient failure multiplies it by four.
const FIRST_RETRY_SECONDS: i64 = 30;
/// No retry waits longer than this.
const MAX_RETRY_SECONDS: i64 = 30 * 60;

/// Retry and batching limits of the worker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CapturePolicy {
    /// Resolution attempts before a transient failure becomes terminal.
    pub max_attempts: u32,
    /// Captures claimed per pass.
    pub batch_size: u32,
}

impl CapturePolicy {
    /// A policy with the given limits.
    #[must_use]
    pub const fn new(max_attempts: u32, batch_size: u32) -> Self {
        Self {
            max_attempts,
            batch_size,
        }
    }
}

/// What one worker pass did.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CaptureRunSummary {
    /// Captures this pass claimed.
    pub claimed: u32,
    /// Captures whose post has a text, with their operation handed over to Knowledge.
    pub handed_over: u32,
    /// Captures preserved as a link, without a text.
    pub links: u32,
    /// Captures that ended with a terminal unavailable report.
    pub unavailable: u32,
    /// Captures left queued for a later retry.
    pub deferred: u32,
}

/// Why a worker pass could not finish.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum PublicCaptureError {
    /// A database statement failed.
    #[error("a public capture database statement failed")]
    Query(#[source] sqlx::Error),
    /// The social snapshot of the resolved post could not be built.
    #[error(transparent)]
    Snapshot(#[from] SnapshotError),
    /// A social event or report envelope could not be built.
    #[error(transparent)]
    Queue(#[from] QueueError),
    /// An operation report could not be built.
    #[error(transparent)]
    Report(#[from] SocialContractError),
    /// A report could not be queued.
    #[error(transparent)]
    Outbox(#[from] OutboxError),
    /// The count of the daily limit could not be read or written.
    #[error(transparent)]
    Spend(#[from] SpendError),
}

/// Why paid reads of captured posts cannot be made.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum PublicReaderError {
    /// A price is zero, so a read would not count.
    #[error("a paid read of a captured post needs a price for a post and for a user")]
    PriceMissing,
    /// The daily limit cannot admit one read, so no text would ever be read.
    #[error(
        "the daily limit is below one read of a captured post: \
         {posts} post and {cost_microusd} millionths of a US dollar"
    )]
    LimitBelowOneRead {
        /// The posts of one read.
        posts: i64,
        /// The highest cost of one read.
        cost_microusd: i64,
    },
}

/// The paid way to the text of a captured post: the call and the daily limit that it is charged to.
#[derive(Clone)]
pub struct PublicReader {
    resolver: Arc<dyn PublicPostResolver>,
    spend: SpendGate,
    prices: ResourcePrices,
    worst_case: Spend,
}

impl std::fmt::Debug for PublicReader {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PublicReader")
            .field("spend", &self.spend)
            .field("prices", &self.prices)
            .finish_non_exhaustive()
    }
}

impl PublicReader {
    /// Builds the reader. `spend` is the limit of the whole X app, the same one that the bookmark
    /// pages use.
    ///
    /// # Errors
    /// [`PublicReaderError`] when a read would not be counted or could never be admitted.
    pub fn new(
        resolver: Arc<dyn PublicPostResolver>,
        spend: SpendGate,
        prices: ResourcePrices,
    ) -> Result<Self, PublicReaderError> {
        if prices.post_microusd == 0 || prices.user_microusd == 0 {
            return Err(PublicReaderError::PriceMissing);
        }
        let worst_case = prices.worst_case(1);
        let limit = spend.limit();
        if limit.posts < worst_case.posts || limit.cost_microusd < worst_case.cost_microusd {
            return Err(PublicReaderError::LimitBelowOneRead {
                posts: worst_case.posts,
                cost_microusd: worst_case.cost_microusd,
            });
        }
        Ok(Self {
            resolver,
            spend,
            prices,
            worst_case,
        })
    }

    /// Reads one post. [`None`] means that the day has no room for the read, and nothing was sent.
    async fn read(
        &self,
        provider_post_id: &str,
    ) -> Result<Option<Result<PublicPost, PublicPostFailure>>, SpendError> {
        let reservation = match self.spend.reserve(self.worst_case).await {
            Ok(reservation) => reservation,
            Err(SpendError::LimitReached { .. }) => return Ok(None),
            Err(error) => return Err(error),
        };
        let answer = self.resolver.resolve(provider_post_id).await;
        // Without a count X may have billed the read, so the worst case stays charged.
        if let Some(returned) = answer.returned {
            let actual = self.prices.cost(returned.posts, returned.users, 0);
            self.spend.settle(reservation, actual).await?;
        }
        Ok(Some(answer.outcome))
    }
}

type ClaimedRow = (
    Uuid,
    String,
    Uuid,
    Uuid,
    String,
    Option<String>,
    String,
    DateTime<Utc>,
    DateTime<Utc>,
    i32,
);

/// A capture claimed for resolution.
struct ClaimedCapture {
    capture: Capture,
    attempts: i32,
}

impl TryFrom<ClaimedRow> for ClaimedCapture {
    type Error = QueueError;

    fn try_from(row: ClaimedRow) -> Result<Self, QueueError> {
        let (
            id,
            command_id,
            operation_id,
            owner,
            provider_post_id,
            author_handle,
            acquisition,
            captured_at,
            issued_at,
            attempts,
        ) = row;
        Ok(Self {
            capture: Capture {
                id,
                command_id: CommandId::parse(&command_id)?,
                operation_id: OperationId(operation_id),
                owner,
                provider_post_id,
                author_handle,
                acquisition,
                captured_at,
                issued_at,
            },
            attempts,
        })
    }
}

/// How one claimed capture went on.
enum Progress {
    HandedOver,
    Link,
    Unavailable,
    Deferred,
}

/// Resolves queued explicit captures and reports each exactly once.
#[derive(Clone)]
pub struct PublicCaptureWorker {
    database: Database,
    reader: Option<PublicReader>,
    clock: Arc<dyn Clock>,
    policy: CapturePolicy,
}

impl std::fmt::Debug for PublicCaptureWorker {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PublicCaptureWorker")
            .field("policy", &self.policy)
            .finish_non_exhaustive()
    }
}

impl PublicCaptureWorker {
    /// Builds the worker over its database, clock and policy. Without a `reader` it asks X nothing
    /// and preserves each link as it is.
    #[must_use]
    pub fn new(
        database: Database,
        reader: Option<PublicReader>,
        clock: Arc<dyn Clock>,
        policy: CapturePolicy,
    ) -> Self {
        Self {
            database,
            reader,
            clock,
            policy,
        }
    }

    /// Claims the captures that are due and commits one outcome for each.
    ///
    /// # Errors
    /// [`PublicCaptureError`] when a statement or an envelope fails. A capture whose outcome did
    /// not commit stays queued and becomes due again when its lease ends. A resolved post the
    /// social contract cannot represent is not an error of the pass: that capture ends
    /// unavailable.
    pub async fn run_due_once(&self) -> Result<CaptureRunSummary, PublicCaptureError> {
        self.pass(&CancellationToken::new()).await
    }

    /// Runs a pass every `interval` until the shutdown, which ends a pass after the capture that is
    /// being resolved. The captures behind it stay queued and are due again when their lease ends.
    ///
    /// # Errors
    /// As [`Self::run_due_once`]. The supervisor starts the task again.
    pub async fn keep_resolving(
        &self,
        interval: std::time::Duration,
        attempt: Attempt,
    ) -> Result<(), BoxError> {
        while !attempt.shutdown.is_cancelled() {
            self.pass(&attempt.shutdown).await?;
            attempt.component.ready();
            let _ = attempt
                .shutdown
                .run_until_cancelled(tokio::time::sleep(interval))
                .await;
        }
        Ok(())
    }

    async fn pass(
        &self,
        stop: &CancellationToken,
    ) -> Result<CaptureRunSummary, PublicCaptureError> {
        let claimed = self.claim_due().await?;
        let mut summary = CaptureRunSummary {
            claimed: u32::try_from(claimed.len()).unwrap_or(u32::MAX),
            ..CaptureRunSummary::default()
        };
        for capture in claimed {
            if stop.is_cancelled() {
                break;
            }
            match self.answer(&capture).await? {
                Progress::HandedOver => summary.handed_over += 1,
                Progress::Link => summary.links += 1,
                Progress::Unavailable => summary.unavailable += 1,
                Progress::Deferred => summary.deferred += 1,
            }
        }
        Ok(summary)
    }

    /// Brings one capture as far as it can go now.
    async fn answer(&self, claimed: &ClaimedCapture) -> Result<Progress, PublicCaptureError> {
        let capture = &claimed.capture;
        // The text can have come from the browser, or for an earlier link, since the intake.
        if self.hand_over(capture, None).await? {
            return Ok(Progress::HandedOver);
        }
        let read = match &self.reader {
            Some(reader) => reader.read(&capture.provider_post_id).await?,
            None => None,
        };
        let Some(outcome) = read else {
            return self.preserve_link(capture).await;
        };
        match outcome {
            Ok(post) if post.provider_id == capture.provider_post_id => {
                match self.hand_over(capture, Some(&post)).await {
                    Ok(_) => Ok(Progress::HandedOver),
                    // A post the shared social contract cannot represent (empty text, a control
                    // character, a handle outside the grammar) is data a user can influence, so it
                    // ends this one capture. The transaction rolled back when it was dropped.
                    Err(PublicCaptureError::Snapshot(SnapshotError::Contract(_))) => {
                        tracing::warn!(
                            capture_id = %capture.id,
                            "the resolved post does not satisfy the social contract"
                        );
                        self.terminate(capture, SourceUnavailability::Inaccessible)
                            .await
                    }
                    Err(error) => Err(error),
                }
            }
            // A different post than the one asked for is never published.
            Ok(_) | Err(PublicPostFailure::Inaccessible) => {
                self.terminate(capture, SourceUnavailability::Inaccessible)
                    .await
            }
            Err(PublicPostFailure::Deleted) => {
                self.terminate(capture, SourceUnavailability::Deleted).await
            }
            // The credits or the limit of the X account are used: the same as the own limit.
            Err(PublicPostFailure::CreditsExhausted) => self.preserve_link(capture).await,
            Err(PublicPostFailure::Transient) if self.has_attempts_left(claimed) => {
                self.defer(claimed).await
            }
            Err(PublicPostFailure::Transient) => {
                self.terminate(capture, SourceUnavailability::Transient)
                    .await
            }
        }
    }

    fn has_attempts_left(&self, capture: &ClaimedCapture) -> bool {
        u32::try_from(capture.attempts.saturating_add(1))
            .is_ok_and(|made| made < self.policy.max_attempts)
    }

    async fn claim_due(&self) -> Result<Vec<ClaimedCapture>, PublicCaptureError> {
        let now = self.clock.now();
        let rows: Vec<ClaimedRow> = sqlx::query_as(
            "with due as ( \
               select capture_id from x_archive.explicit_captures \
                where status = 'accepted' and provider_post_id is not null \
                  and next_attempt_at <= $1 \
                order by next_attempt_at, capture_id \
                limit $2 for update skip locked) \
             update x_archive.explicit_captures capture set next_attempt_at = $3 \
               from due where capture.capture_id = due.capture_id \
             returning capture.capture_id, capture.command_id, capture.operation_id, \
                       capture.owner, capture.provider_post_id, capture.author_handle, \
                       capture.acquisition, capture.captured_at, capture.issued_at, \
                       capture.attempts",
        )
        .bind(now)
        .bind(i64::from(self.policy.batch_size))
        .bind(now + LEASE)
        .fetch_all(self.database.pool())
        .await
        .map_err(PublicCaptureError::Query)?;
        rows.into_iter()
            .map(|row| ClaimedCapture::try_from(row).map_err(PublicCaptureError::from))
            .collect()
    }

    /// Leaves the capture queued with the next backoff delay.
    async fn defer(&self, claimed: &ClaimedCapture) -> Result<Progress, PublicCaptureError> {
        let delay = retry_delay(claimed.attempts.saturating_add(1));
        sqlx::query(
            "update x_archive.explicit_captures \
                set attempts = attempts + 1, next_attempt_at = $2 \
              where capture_id = $1 and status = 'accepted' and reported_at is null",
        )
        .bind(claimed.capture.id)
        .bind(self.clock.now() + delay)
        .execute(self.database.pool())
        .await
        .map_err(PublicCaptureError::Query)?;
        Ok(Progress::Deferred)
    }

    /// Starts the transaction that ends `capture`, alone with the source of its owner.
    async fn begin(
        &self,
        capture: &Capture,
    ) -> Result<Transaction<'static, Postgres>, PublicCaptureError> {
        let mut transaction = self
            .database
            .pool()
            .begin()
            .await
            .map_err(PublicCaptureError::Query)?;
        lock_owner_post(&mut transaction, capture.owner, &capture.provider_post_id).await?;
        Ok(transaction)
    }

    /// Ends the capture as unavailable and queues its one terminal report. Only a deletion removes
    /// what the owner has.
    async fn terminate(
        &self,
        capture: &Capture,
        reason: SourceUnavailability,
    ) -> Result<Progress, PublicCaptureError> {
        let now = self.clock.now();
        let mut transaction = self.begin(capture).await?;
        if finish(&mut transaction, capture, None, 1, now).await? {
            if reason == SourceUnavailability::Deleted {
                remove_deleted(&mut transaction, capture, now).await?;
            }
            let report = unavailable_report(capture.operation_id, reason)?;
            queue_report(&mut transaction, capture, &report).await?;
        }
        commit(transaction).await?;
        Ok(Progress::Unavailable)
    }

    /// Preserves the link alone and ends its operation: X has no text for it now, and the user can
    /// add one with the browser extension.
    async fn preserve_link(&self, capture: &Capture) -> Result<Progress, PublicCaptureError> {
        let now = self.clock.now();
        let mut transaction = self.begin(capture).await?;
        let source_id = save_link(&mut transaction, capture).await?;
        // Another worker that finished the capture leaves nothing for this one to commit.
        if finish(&mut transaction, capture, Some(source_id), 1, now).await? {
            let report = preserved_report(capture.operation_id, source_id)?;
            queue_report(&mut transaction, capture, &report).await?;
            commit(transaction).await?;
        }
        Ok(Progress::Link)
    }

    /// Publishes the source of the owner, with the text of `post` or with the known one, and hands
    /// the operation over. Returns `false` when no text is known.
    async fn hand_over(
        &self,
        capture: &Capture,
        post: Option<&PublicPost>,
    ) -> Result<bool, PublicCaptureError> {
        let now = self.clock.now();
        let mut transaction = self.begin(capture).await?;
        if let Some(post) = post {
            save_post(&mut transaction, capture, post).await?;
        }
        let Some(source_id) = answer_from_archive(&mut transaction, capture, now).await? else {
            return Ok(false);
        };
        // Another worker that finished the capture leaves nothing for this one to commit.
        if finish(&mut transaction, capture, Some(source_id), 1, now).await? {
            commit(transaction).await?;
        }
        Ok(true)
    }
}

async fn commit(transaction: Transaction<'_, Postgres>) -> Result<(), PublicCaptureError> {
    transaction
        .commit()
        .await
        .map_err(PublicCaptureError::Query)
}

/// The delay before attempt `failures + 1`: 30 s, 2 min, 8 min, then 30 min.
fn retry_delay(failures: i32) -> Duration {
    let exponent = u32::try_from(failures.saturating_sub(1))
        .unwrap_or(0)
        .min(8);
    let seconds = FIRST_RETRY_SECONDS.saturating_mul(4_i64.pow(exponent));
    Duration::seconds(seconds.min(MAX_RETRY_SECONDS))
}
