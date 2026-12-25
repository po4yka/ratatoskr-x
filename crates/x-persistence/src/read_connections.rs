//! Storage of a read connection: the account of a user, and its one active credential.

use sqlx::types::Uuid;
use sqlx::types::chrono::{DateTime, Utc};

use crate::database::Database;
use crate::error::PersistenceError;

/// The account that a new grant belongs to, inside the transaction that will store the grant.
///
/// Dropping it stores nothing, a new account included.
#[derive(Debug)]
pub struct PendingConnection {
    transaction: sqlx::Transaction<'static, sqlx::Postgres>,
    /// The account. An encrypted credential is bound to this id.
    pub account_id: Uuid,
}

/// Finds or creates the account of one user for one provider identity.
///
/// Returns [`None`] when the user already has an account of another provider identity, or when the
/// identity belongs to another user.
///
/// # Errors
/// When a query fails.
pub async fn bind_account(
    db: &Database,
    internal_user_id: Uuid,
    provider_user_id: &str,
) -> Result<Option<PendingConnection>, PersistenceError> {
    let mut transaction = db.pool().begin().await.map_err(PersistenceError::Query)?;
    // Two connects of one user must not both find no account.
    sqlx::query("select pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("x_connect:{internal_user_id}"))
        .execute(&mut *transaction)
        .await
        .map_err(PersistenceError::Query)?;
    let accounts: Vec<(Uuid, String)> = sqlx::query_as(
        "select id, provider_user_id from x_archive.accounts where internal_user_id = $1",
    )
    .bind(internal_user_id)
    .fetch_all(&mut *transaction)
    .await
    .map_err(PersistenceError::Query)?;
    let known = accounts
        .iter()
        .find(|(_, identity)| identity == provider_user_id)
        .map(|(id, _)| *id);
    let account_id = match known {
        Some(id) => Some(id),
        None if !accounts.is_empty() => None,
        None => sqlx::query_scalar(
            "insert into x_archive.accounts (internal_user_id, provider_user_id) values ($1, $2) \
             on conflict (provider_user_id) do nothing returning id",
        )
        .bind(internal_user_id)
        .bind(provider_user_id)
        .fetch_optional(&mut *transaction)
        .await
        .map_err(PersistenceError::Query)?,
    };
    Ok(account_id.map(|account_id| PendingConnection {
        transaction,
        account_id,
    }))
}

impl PendingConnection {
    /// Stores the grant as the only credential of the account, and marks the account connected.
    ///
    /// The tokens of every earlier credential are erased. A bookmark-write authorization ends too,
    /// because the new grant does not hold its scope.
    ///
    /// # Errors
    /// When a statement or the commit fails. Nothing is stored then.
    pub async fn store(
        mut self,
        encrypted_payload: &[u8],
        granted_scopes: &[String],
        expires_at: DateTime<Utc>,
        now: DateTime<Utc>,
    ) -> Result<(), PersistenceError> {
        // A refresh locks the credential before the account, so this does the same.
        sqlx::query(
            "update x_archive.credentials set encrypted_payload = ''::bytea, \
             status = case when status = 'active' then 'revoked' else status end \
             where account_id = $1",
        )
        .bind(self.account_id)
        .execute(&mut *self.transaction)
        .await
        .map_err(PersistenceError::Query)?;
        sqlx::query(
            "insert into x_archive.credentials \
             (account_id, encrypted_payload, granted_scopes, status, expires_at) \
             values ($1, $2, $3, 'active', $4)",
        )
        .bind(self.account_id)
        .bind(encrypted_payload)
        .bind(granted_scopes)
        .bind(expires_at)
        .execute(&mut *self.transaction)
        .await
        .map_err(PersistenceError::Query)?;
        sqlx::query(
            "update x_archive.bookmark_write_authorizations \
             set status = 'revoked', revoked_at = $2, updated_at = $2 \
             where account_id = $1 and status = 'active'",
        )
        .bind(self.account_id)
        .bind(now)
        .execute(&mut *self.transaction)
        .await
        .map_err(PersistenceError::Query)?;
        crate::credentials::set_account_state_tx(
            &mut self.transaction,
            self.account_id,
            "connected",
            now,
        )
        .await?;
        self.transaction
            .commit()
            .await
            .map_err(PersistenceError::Query)
    }
}

/// The account of one user, when there is one.
///
/// # Errors
/// When the query fails.
pub async fn account_of_user(
    db: &Database,
    internal_user_id: Uuid,
) -> Result<Option<Uuid>, PersistenceError> {
    sqlx::query_scalar(
        "select id from x_archive.accounts where internal_user_id = $1 \
         order by created_at, id limit 1",
    )
    .bind(internal_user_id)
    .fetch_optional(db.pool())
    .await
    .map_err(PersistenceError::Query)
}
