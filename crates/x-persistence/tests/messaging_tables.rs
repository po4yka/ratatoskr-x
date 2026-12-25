//! The outbox and the inbox of `schema.sql` are the tables that `ratatoskr-service-runtime` reads
//! and writes. The crate never applies its definition, so a new revision of it must be copied.

#![allow(clippy::expect_used, reason = "assertions in a test binary")]

use ratatoskr_service_runtime::SchemaName;
use sqlx::AssertSqlSafe;
use sqlx::postgres::PgPool;
use x_persistence::test_support::TestDatabase;

/// What this service adds to the tables of the crate.
const OWN: [&str; 8] = [
    "column outbox.acknowledged_at ",
    "column outbox.ack_outcome ",
    "column outbox.resend_count ",
    "constraint outbox.outbox_ack_outcome_is_known ",
    "constraint outbox.outbox_only_removals_are_acknowledged ",
    "constraint outbox.outbox_resend_count_is_not_negative ",
    "constraint outbox.outbox_subject_is_known ",
    "CREATE INDEX outbox_unacknowledged_idx ",
];

/// The columns, the constraints and the indexes of the two tables in `schema`, without the name of
/// the schema.
async fn definition(pool: &PgPool, schema: &str) -> Vec<String> {
    let lines: Vec<String> = sqlx::query_scalar(
        "select format('column %s.%s %s null=%s default=%s identity=%s', table_name, column_name, \
         data_type, is_nullable, column_default, is_identity) from information_schema.columns \
         where table_schema = $1 and table_name in ('outbox', 'inbox') \
         union all \
         select format('constraint %s.%s %s', r.relname, c.conname, pg_get_constraintdef(c.oid)) \
         from pg_constraint c join pg_class r on r.oid = c.conrelid \
         where r.relnamespace = $1::regnamespace and r.relname in ('outbox', 'inbox') \
           and c.contype <> 'n' \
         union all \
         select indexdef from pg_indexes where schemaname = $1 \
         and tablename in ('outbox', 'inbox') \
         order by 1",
    )
    .bind(schema)
    .fetch_all(pool)
    .await
    .expect("the catalog reads");
    lines
        .into_iter()
        .map(|line| line.replace(&format!("{schema}."), ""))
        .collect()
}

#[tokio::test]
async fn schema_holds_the_tables_of_the_runtime_crate() {
    let test = TestDatabase::create().await.expect("a test database");
    let pool = test.database.pool();
    let reference = SchemaName::parse("reference").expect("a schema name");
    sqlx::raw_sql(AssertSqlSafe(format!(
        "create schema {reference}; {}",
        reference.table_definitions()
    )))
    .execute(pool)
    .await
    .expect("the tables of the crate apply");

    let (own, shared): (Vec<_>, Vec<_>) = definition(pool, "x_archive")
        .await
        .into_iter()
        .partition(|line| OWN.iter().any(|prefix| line.starts_with(prefix)));
    let wanted = definition(pool, "reference").await;
    assert!(wanted.len() > 20, "the reference tables exist: {wanted:?}");
    assert_eq!(shared, wanted);
    assert_eq!(own.len(), OWN.len(), "{own:?}");
    test.cleanup().await.expect("cleanup drops");
}
