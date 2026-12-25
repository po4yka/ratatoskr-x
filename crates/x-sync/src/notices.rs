//! What a user is told about the bookmark sync: one notification when something new blocks it, and
//! none for a pass that meets the same block again.

use chrono::{DateTime, Utc};
use ratatoskr_identifiers::{Extensions, NotificationId, SafeMessage};
use ratatoskr_notification_contracts::{
    NOTIFICATION_CLASS_REGISTRY_VERSION, NotificationClass, NotificationRaised,
};
use sqlx::types::Uuid;
use x_persistence::database::Database;

use crate::envelopes::{EnvelopeFacts, QueueError, entity, queue_event, tenant};
use crate::{SnapshotError, StopReason};

/// Why the bookmark sync of an account cannot go on until a limit renews or somebody acts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum SyncBlock {
    /// X accepts the grant no more, or it lacks a scope.
    Connection,
    /// X refuses the keys of the app.
    App,
    /// The credits or the spending limit at X are used up.
    Credits,
    /// The daily limit of this service is used up.
    DailyLimit,
    /// A scan reached no known bookmark, so the whole list has to be read.
    FullPass,
}

impl SyncBlock {
    /// The block behind a stopped pass, or [`None`] when the stop says nothing lasting: the next
    /// pass can go on.
    #[must_use]
    pub const fn of(reason: StopReason) -> Option<Self> {
        match reason {
            StopReason::GrantRevoked | StopReason::PermissionRefused => Some(Self::Connection),
            StopReason::ClientRejected => Some(Self::App),
            StopReason::CreditsExhausted => Some(Self::Credits),
            StopReason::DailyLimit { .. } => Some(Self::DailyLimit),
            _ => None,
        }
    }

    const fn as_str(self) -> &'static str {
        match self {
            Self::Connection => "connection",
            Self::App => "app",
            Self::Credits => "credits",
            Self::DailyLimit => "daily_limit",
            Self::FullPass => "full_pass",
        }
    }

    const fn class(self) -> NotificationClass {
        match self {
            Self::Credits | Self::DailyLimit => NotificationClass::BudgetReached,
            Self::Connection | Self::App | Self::FullPass => NotificationClass::OperationFailed,
        }
    }

    const fn title(self) -> &'static str {
        match self {
            Self::Connection => "X needs a new connection",
            Self::App => "X refuses the keys of the app",
            Self::Credits => "The credits of the X app are used up",
            Self::DailyLimit => "The daily limit for X is used up",
            Self::FullPass => "Some X bookmarks were not read",
        }
    }

    const fn message(self) -> &'static str {
        match self {
            Self::Connection => {
                "X no longer accepts the connection of your account. Ask the operator to connect it \
                 again. Until then your new bookmarks are not read."
            }
            Self::App => {
                "Your new bookmarks are not read until the operator corrects the client id and the \
                 client secret of the X app."
            }
            Self::Credits => {
                "Your new bookmarks are not read until the operator adds credits or raises the \
                 spending limit in the X console."
            }
            Self::DailyLimit => {
                "Your new bookmarks are read on a later day, when the limit has room again. Until \
                 then a link to a post can be saved without its text."
            }
            Self::FullPass => {
                "Too many bookmarks are new since the last sync. The operator has to run a full \
                 pass, which costs money."
            }
        }
    }
}

/// Stores what blocks the sync of an account now, or that nothing does. The user gets one
/// notification when a block is new, in the same transaction.
///
/// # Errors
/// [`SnapshotError`] when a statement fails.
pub async fn note_sync_block(
    database: &Database,
    account_id: Uuid,
    block: Option<SyncBlock>,
    now: DateTime<Utc>,
) -> Result<(), SnapshotError> {
    let mut transaction = database
        .pool()
        .begin()
        .await
        .map_err(SnapshotError::Query)?;
    let changed: Option<Uuid> = sqlx::query_scalar(
        "update x_archive.accounts set sync_block = $2 \
          where id = $1 and sync_block is distinct from $2 returning internal_user_id",
    )
    .bind(account_id)
    .bind(block.map(SyncBlock::as_str))
    .fetch_optional(&mut *transaction)
    .await
    .map_err(SnapshotError::Query)?;
    if let Some((owner, block)) = changed.zip(block) {
        let id = Uuid::now_v7();
        let text = |text: &str| SafeMessage::parse(text).map_err(QueueError::from);
        let payload = NotificationRaised {
            notification_id: NotificationId(id),
            class_registry_version: NOTIFICATION_CLASS_REGISTRY_VERSION,
            class: block.class(),
            recipient: tenant(owner),
            title: text(block.title())?,
            message: Some(text(block.message())?),
            operation_ref: None,
            analysis_ref: None,
            priority_hint: None,
            quiet_hours: None,
            extensions: Extensions::new(),
        };
        let aggregate = entity("notification", id)?;
        let facts = EnvelopeFacts {
            correlation: aggregate.clone(),
            aggregate,
            causation: None,
            owner,
            occurred_at: now,
        };
        queue_event(&mut transaction, facts, &payload).await?;
    }
    transaction.commit().await.map_err(SnapshotError::Query)
}

/// Tells each user whose connection X refused and who was not told yet. A refresh of a token can
/// store the refusal outside a sync, and such an account is connected no more, so no sync reaches
/// it.
///
/// # Errors
/// As [`note_sync_block`].
pub async fn note_lost_connections(
    database: &Database,
    now: DateTime<Utc>,
) -> Result<(), SnapshotError> {
    let lost: Vec<Uuid> = sqlx::query_scalar(
        "select id from x_archive.accounts where state = 'reauth_required' order by id",
    )
    .fetch_all(database.pool())
    .await
    .map_err(SnapshotError::Query)?;
    for account in lost {
        note_sync_block(database, account, Some(SyncBlock::Connection), now).await?;
    }
    Ok(())
}
