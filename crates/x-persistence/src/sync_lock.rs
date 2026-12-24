//! One bookmark synchronization at a time for each account.

use sqlx::Connection as _;
use sqlx::types::Uuid;

use crate::database::Database;
use crate::error::PersistenceError;

/// Holds the synchronization lock of one account until it is released or dropped.
///
/// The lock belongs to a connection of its own, so `PostgreSQL` releases it also when the process
/// dies.
#[derive(Debug)]
pub struct AccountSyncLock {
    connection: sqlx::PgConnection,
}

impl AccountSyncLock {
    /// Takes the lock, or returns [`None`] when another process holds it.
    ///
    /// # Errors
    /// When the database cannot be reached.
    pub async fn try_acquire(
        database: &Database,
        account_id: Uuid,
    ) -> Result<Option<Self>, PersistenceError> {
        let mut connection = database
            .pool()
            .acquire()
            .await
            .map_err(PersistenceError::Query)?
            .detach();
        let acquired: bool =
            sqlx::query_scalar("select pg_try_advisory_lock(hashtextextended($1, 0))")
                .bind(format!("bookmark_sync:{account_id}"))
                .fetch_one(&mut connection)
                .await
                .map_err(PersistenceError::Query)?;
        if acquired {
            return Ok(Some(Self { connection }));
        }
        connection.close().await.map_err(PersistenceError::Query)?;
        Ok(None)
    }

    /// Releases the lock and closes its connection. The lock is free when this returns.
    ///
    /// # Errors
    /// When the database cannot be reached.
    pub async fn release(mut self) -> Result<(), PersistenceError> {
        // Closing alone is not enough: the server ends the session, and with it the lock, later.
        sqlx::query("select pg_advisory_unlock_all()")
            .execute(&mut self.connection)
            .await
            .map_err(PersistenceError::Query)?;
        self.connection
            .close()
            .await
            .map_err(PersistenceError::Query)
    }
}
