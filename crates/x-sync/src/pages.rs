//! The boundary between a bookmark pass and the source of its pages.

use std::future::Future;
use std::pin::Pin;

use chrono::{DateTime, Utc};
use x_normalize::dto::Envelope;
use x_normalize::normalize::{NormalizedBatch, normalize};

use crate::SnapshotError;

/// One page returned by the supported official-provider bookmark endpoint.
#[derive(Debug, Clone)]
pub struct BookmarkPage {
    pub(crate) envelope: Envelope,
    pub(crate) next_token: Option<String>,
    pub(crate) skipped: usize,
}

impl BookmarkPage {
    /// Builds one provider page from its official API envelope and opaque continuation token.
    #[must_use]
    pub fn new(envelope: Envelope, next_token: Option<String>) -> Self {
        Self {
            envelope,
            next_token,
            skipped: 0,
        }
    }

    /// Records how many posts of the answer the source left out because they were unusable.
    #[must_use]
    pub fn with_skipped(mut self, skipped: usize) -> Self {
        self.skipped = skipped;
        self
    }

    /// The provider id of the last post in the order of the provider.
    pub(crate) fn last_post_id(&self) -> Option<&str> {
        self.envelope.posts().last()?.id.as_deref()
    }

    /// Normalizes the page. Only a pass without absence authority may accept an empty one.
    pub(crate) fn normalize(&self, accept_empty: bool) -> Result<NormalizedBatch, SnapshotError> {
        if accept_empty && self.envelope.posts().is_empty() {
            return Ok(NormalizedBatch::default());
        }
        Ok(normalize(&self.envelope)?)
    }
}

/// A bounded source of official API bookmark pages.
pub trait BookmarkPageSource: Send + Sync {
    /// Fetches the page named by `continuation`, which must be passed through unchanged.
    fn fetch_page<'a>(
        &'a self,
        continuation: Option<&'a str>,
    ) -> Pin<Box<dyn Future<Output = Result<BookmarkPage, BookmarkSourceError>> + Send + 'a>>;

    /// Whether a page without a continuation token proves that every bookmark was listed.
    ///
    /// Only such a source can show that a bookmark is gone. A source that limits its list, or that
    /// can end it early, must return `false`.
    fn proves_list_end(&self) -> bool {
        true
    }
}

/// A non-sensitive source failure that leaves the pass resumable.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum BookmarkSourceError {
    /// The provider did not return the requested page.
    #[error("the bookmark provider did not return a page")]
    Unavailable,
    /// The provider allows no further request before the reset time.
    #[error("the rate limit of the bookmark provider is exhausted")]
    RateLimited {
        /// When the provider accepts requests again.
        resets_at: DateTime<Utc>,
    },
    /// The local daily limit has no room for another page.
    #[error("the daily limit for paid reads is reached")]
    DailyLimit {
        /// When the local limit starts again.
        resets_at: DateTime<Utc>,
    },
    /// The request budget of the account has no room for a repeated request.
    #[error("the request budget of the account is exhausted")]
    BudgetExhausted {
        /// When the budget window ends.
        resets_at: DateTime<Utc>,
    },
    /// The X app has no credits left, or its spending limit is reached.
    #[error("the provider refuses further paid reads for the X app")]
    CreditsExhausted,
    /// The user's grant no longer works, so the account must be connected again.
    #[error("the grant of the X account is no longer valid")]
    GrantRevoked,
    /// The grant works but does not permit reading bookmarks.
    #[error("the grant of the X account does not permit reading bookmarks")]
    PermissionRefused,
    /// The provider rejects the client id or secret of the X app.
    #[error("the provider rejected the client registration of the X app")]
    ClientRejected,
    /// The provider no longer accepts the continuation token.
    #[error("the provider rejected the continuation token")]
    ContinuationRejected,
    /// A local operation failed, such as a database query or the opening of a credential.
    #[error("the bookmark source failed locally")]
    Local(#[source] Box<dyn std::error::Error + Send + Sync>),
}

/// Why a pass stopped before its end. The pass can go on later.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum StopReason {
    /// The run used its own number of requests.
    RequestCap,
    /// The request budget of the account is exhausted until the given time.
    BudgetExhausted {
        /// When the budget window ends.
        resets_at: DateTime<Utc>,
    },
    /// The daily limit for paid reads is reached until the given time.
    DailyLimit {
        /// When the limit starts again.
        resets_at: DateTime<Utc>,
    },
    /// The provider allows no request until the given time.
    RateLimited {
        /// When the provider accepts requests again.
        resets_at: DateTime<Utc>,
    },
    /// The X app has no credits left, or its spending limit is reached.
    CreditsExhausted,
    /// The account must be connected again.
    GrantRevoked,
    /// The grant does not permit reading bookmarks.
    PermissionRefused,
    /// The client id or secret of the X app is wrong.
    ClientRejected,
    /// The saved continuation token no longer works; the next pass starts at the newest bookmark.
    ContinuationRejected,
    /// The provider failed, or did not answer.
    ProviderUnavailable,
}

impl StopReason {
    /// The stable value stored with the run.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::RequestCap => "request_cap",
            Self::BudgetExhausted { .. } => "budget_exhausted",
            Self::DailyLimit { .. } => "daily_limit",
            Self::RateLimited { .. } => "rate_limited",
            Self::CreditsExhausted => "credits_exhausted",
            Self::GrantRevoked => "grant_revoked",
            Self::PermissionRefused => "permission_refused",
            Self::ClientRejected => "client_rejected",
            Self::ContinuationRejected => "continuation_rejected",
            Self::ProviderUnavailable => "provider_unavailable",
        }
    }

    /// When the pass can go on, if the reason names a time.
    #[must_use]
    pub const fn resets_at(self) -> Option<DateTime<Utc>> {
        match self {
            Self::BudgetExhausted { resets_at }
            | Self::DailyLimit { resets_at }
            | Self::RateLimited { resets_at } => Some(resets_at),
            _ => None,
        }
    }
}

impl TryFrom<BookmarkSourceError> for StopReason {
    type Error = SnapshotError;

    fn try_from(error: BookmarkSourceError) -> Result<Self, SnapshotError> {
        Ok(match error {
            BookmarkSourceError::Unavailable => Self::ProviderUnavailable,
            BookmarkSourceError::RateLimited { resets_at } => Self::RateLimited { resets_at },
            BookmarkSourceError::DailyLimit { resets_at } => Self::DailyLimit { resets_at },
            BookmarkSourceError::BudgetExhausted { resets_at } => {
                Self::BudgetExhausted { resets_at }
            }
            BookmarkSourceError::CreditsExhausted => Self::CreditsExhausted,
            BookmarkSourceError::GrantRevoked => Self::GrantRevoked,
            BookmarkSourceError::PermissionRefused => Self::PermissionRefused,
            BookmarkSourceError::ClientRejected => Self::ClientRejected,
            BookmarkSourceError::ContinuationRejected => Self::ContinuationRejected,
            BookmarkSourceError::Local(source) => return Err(SnapshotError::Source(source)),
        })
    }
}
