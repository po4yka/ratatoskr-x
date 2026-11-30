//! The disposable-database harness. Compiled only under `test-support`, which no service
//! binary enables.

use std::time::Duration;

use crate::database::Database;
use crate::error::PersistenceError;

/// How long administrative one-shot connections may take to establish.
const ADMIN_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// The administrative connection the harness uses to create and drop databases.
pub const ADMIN_URL_ENV: &str = "X_TEST_DATABASE_URL";

/// Connections each disposable database pool may hold during a test.
const TEST_POOL_SIZE: u32 = 2;

/// A uniquely named database built from `schema.sql` and removed on [`TestDatabase::cleanup`].
#[derive(Debug)]
pub struct TestDatabase {
    /// A bounded pool already connected to the disposable database.
    pub database: Database,
    name: String,
}

impl TestDatabase {
    /// The administrative URL the harness uses, overridable from the environment.
    ///
    /// # Panics
    /// Never; falls back to the documented loopback default.
    #[must_use]
    #[allow(clippy::disallowed_methods, reason = "test-only environment override")]
    pub fn admin_url() -> String {
        std::env::var(ADMIN_URL_ENV)
            .unwrap_or_else(|_| "postgres://x:x@127.0.0.1:5432/x".to_owned())
    }

    /// Creates a uniquely named database from `template0` with ICU collation, connects to it,
    /// and applies the schema.
    ///
    /// # Errors
    /// When the administrative connection, database creation, pool, or schema application fails.
    pub async fn create() -> Result<Self, PersistenceError> {
        let admin_url = Self::admin_url();
        let base = admin_url
            .rsplit_once('/')
            .map(|(base, _)| base.to_owned())
            .ok_or_else(|| {
                PersistenceError::Connect(sqlx::Error::Configuration(
                    "the administrative URL has no database path".into(),
                ))
            })?;

        let admin = sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .acquire_timeout(ADMIN_CONNECT_TIMEOUT)
            .connect(&admin_url)
            .await
            .map_err(PersistenceError::Connect)?;

        let name = format!("ratatoskr_x_test_{}", uuid::Uuid::now_v7().simple());
        // A database name cannot be a bind parameter. `name` is the fixed prefix and a v7 UUID made
        // just above, so no input reaches this text.
        let created = sqlx::query(sqlx::AssertSqlSafe(format!(
            r#"create database "{name}" template template0 locale_provider icu icu_locale 'und-x-icu' encoding 'UTF8'"#
        )))
        .execute(&admin)
        .await;
        admin.close().await;
        created.map_err(PersistenceError::Query)?;

        let database = Database::connect(&format!("{base}/{name}"), TEST_POOL_SIZE).await?;
        database.apply_schema().await?;
        Ok(Self { database, name })
    }

    /// The generated database name.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Seeds one `x_archive.accounts` row, returning its generated id.
    ///
    /// # Errors
    /// When the insert fails.
    pub async fn seed_account(
        &self,
        provider_user_id: &str,
    ) -> Result<sqlx::types::Uuid, PersistenceError> {
        let row: (sqlx::types::Uuid,) = sqlx::query_as(
            "insert into x_archive.accounts (provider_user_id) values ($1) returning id",
        )
        .bind(provider_user_id)
        .fetch_one(self.database.pool())
        .await
        .map_err(PersistenceError::Query)?;
        Ok(row.0)
    }

    /// Seeds one `x_archive.accounts` row with an explicit state vocabulary value,
    /// returning its generated id.
    ///
    /// # Errors
    /// When the insert fails, including a CHECK rejection.
    pub async fn seed_account_with_state(
        &self,
        provider_user_id: &str,
        state: &str,
    ) -> Result<sqlx::types::Uuid, PersistenceError> {
        let row: (sqlx::types::Uuid,) = sqlx::query_as(
            "insert into x_archive.accounts (provider_user_id, state) values ($1, $2) returning id",
        )
        .bind(provider_user_id)
        .bind(state)
        .fetch_one(self.database.pool())
        .await
        .map_err(PersistenceError::Query)?;
        Ok(row.0)
    }

    /// Closes the pool and drops the database with `FORCE`.
    ///
    /// # Errors
    /// When the drop fails; the pool is closed regardless.
    pub async fn cleanup(self) -> Result<(), PersistenceError> {
        self.database.pool().close().await;
        let admin = sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .acquire_timeout(ADMIN_CONNECT_TIMEOUT)
            .connect(&Self::admin_url())
            .await
            .map_err(PersistenceError::Connect)?;
        // A database name cannot be a bind parameter. `self.name` is set only by `create`, from a
        // fixed prefix and a v7 UUID.
        let dropped = sqlx::query(sqlx::AssertSqlSafe(format!(
            r#"drop database if exists "{}" with (force)"#,
            self.name
        )))
        .execute(&admin)
        .await;
        admin.close().await;
        dropped.map_err(PersistenceError::Query)?;
        Ok(())
    }
}
