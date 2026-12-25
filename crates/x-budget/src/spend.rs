//! The daily limit in posts and in money that stops a paid read before it is sent.
//!
//! X bills each resource that it returns, so a page has a worst case and not a fixed price. The gate
//! commits that worst case durably before the request leaves, and the caller corrects it once the
//! answer is counted. The limit covers the whole X app, because X bills the app and not an account.

use std::sync::Arc;

use chrono::{DateTime, Days, NaiveDate, NaiveTime, Utc};

use x_persistence::database::Database;
use x_persistence::provider_spend;

pub use x_persistence::provider_spend::Spend;

use crate::gate::Clock;

/// Prices in millionths of a US dollar for each returned resource.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResourcePrices {
    /// One post of the list.
    pub post_microusd: u32,
    /// One author that the answer carries beside the posts.
    pub user_microusd: u32,
    /// One media object. [`None`] means that media is not requested at all.
    pub media_microusd: Option<u32>,
}

/// X attaches at most four media objects to a post.
const MEDIA_PER_POST: i64 = 4;

impl ResourcePrices {
    /// The most that one answer with up to `posts` posts can cost: each post by another author and
    /// with the largest number of media objects.
    #[must_use]
    pub fn worst_case(&self, posts: u32) -> Spend {
        self.cost(
            i64::from(posts),
            i64::from(posts),
            i64::from(posts) * MEDIA_PER_POST,
        )
    }

    /// The price of an answer with exactly these resources.
    #[must_use]
    pub fn cost(&self, posts: i64, users: i64, media: i64) -> Spend {
        Spend {
            posts,
            cost_microusd: posts * i64::from(self.post_microusd)
                + users * i64::from(self.user_microusd)
                + media * i64::from(self.media_microusd.unwrap_or_default()),
        }
    }
}

/// Why a paid request may not be sent.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum SpendError {
    /// The day has no room for the worst case of the request.
    #[error("the daily limit for paid reads is reached")]
    LimitReached {
        /// The next UTC midnight, when the limit starts again.
        resets_at: DateTime<Utc>,
    },
    /// The durable count could not be read or written.
    #[error(transparent)]
    Persistence(#[from] x_persistence::error::PersistenceError),
}

/// A committed charge that waits for the real usage.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use = "a reservation that is not settled keeps its worst case"]
pub struct SpendReservation {
    day: NaiveDate,
    charged: Spend,
}

/// Admits paid requests while the current UTC day has room for them.
#[derive(Clone)]
pub struct SpendGate {
    database: Database,
    limit: Spend,
    clock: Arc<dyn Clock>,
}

impl std::fmt::Debug for SpendGate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SpendGate")
            .field("limit", &self.limit)
            .finish_non_exhaustive()
    }
}

impl SpendGate {
    /// Builds a gate with a daily `limit` in posts and in money.
    #[must_use]
    pub fn new(database: Database, limit: Spend, clock: Arc<dyn Clock>) -> Self {
        Self {
            database,
            limit,
            clock,
        }
    }

    /// Commits `worst_case` to the current UTC day before the request is sent.
    ///
    /// # Errors
    /// [`SpendError::LimitReached`] when either limit would be exceeded; nothing is charged then.
    pub async fn reserve(&self, worst_case: Spend) -> Result<SpendReservation, SpendError> {
        let now = self.clock.now();
        let day = now.date_naive();
        if provider_spend::charge(self.database.pool(), day, worst_case, self.limit).await? {
            Ok(SpendReservation {
                day,
                charged: worst_case,
            })
        } else {
            Err(SpendError::LimitReached {
                resets_at: next_midnight(now),
            })
        }
    }

    /// Replaces the worst case with what the answer held. The default [`Spend`] releases a request
    /// that X answered without data, which X does not bill.
    ///
    /// # Errors
    /// [`SpendError::Persistence`] when the count cannot be written; the worst case then stays.
    pub async fn settle(
        &self,
        reservation: SpendReservation,
        actual: Spend,
    ) -> Result<(), SpendError> {
        provider_spend::correct(
            self.database.pool(),
            reservation.day,
            reservation.charged,
            actual,
        )
        .await?;
        Ok(())
    }

    /// What the current UTC day has committed so far.
    ///
    /// # Errors
    /// [`SpendError::Persistence`] when the count cannot be read.
    pub async fn used_today(&self) -> Result<Spend, SpendError> {
        let day = self.clock.now().date_naive();
        Ok(provider_spend::used(self.database.pool(), day).await?)
    }

    /// The configured daily limit.
    #[must_use]
    pub fn limit(&self) -> Spend {
        self.limit
    }
}

/// The first instant of the UTC day after `now`.
fn next_midnight(now: DateTime<Utc>) -> DateTime<Utc> {
    now.date_naive()
        .checked_add_days(Days::new(1))
        .map_or(now, |day| day.and_time(NaiveTime::MIN).and_utc())
}
