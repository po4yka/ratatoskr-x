//! The lock that keeps one bookmark pass per account.

#![allow(
    clippy::expect_used,
    clippy::panic,
    reason = "assertions in a test binary"
)]

use x_persistence::sync_lock::AccountSyncLock;
use x_persistence::test_support::TestDatabase;

#[tokio::test]
async fn a_held_lock_refuses_and_a_released_lock_is_free_at_once() {
    let test = TestDatabase::create().await.expect("a disposable database");
    let account = sqlx::types::Uuid::from_u128(7);
    let acquire = || AccountSyncLock::try_acquire(&test.database, account);
    // An open connection asks at once. A new one would connect first and hide a late release.
    let mut observer = test.database.pool().acquire().await.expect("a connection");
    let mut held = 0;
    for _ in 0..30 {
        let lock = acquire()
            .await
            .expect("the database answers")
            .expect("the lock is free");
        lock.release().await.expect("the lock is released");
        held += sqlx::query_scalar::<_, i64>(
            "select count(*) from pg_locks where locktype = 'advisory' \
             and database = (select oid from pg_database where datname = current_database())",
        )
        .fetch_one(&mut *observer)
        .await
        .expect("the locks are readable");
        // Let a late release finish, so that each round measures only itself.
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    let lock = acquire().await.expect("the database answers");
    let second = acquire().await.expect("the database answers");
    let refused = lock.is_some() && second.is_none();
    drop((lock, second, observer));
    test.cleanup().await.expect("cleanup");
    assert_eq!(held, 0, "locks that outlived their release in 30 rounds");
    assert!(refused, "a held lock refuses a second pass");
}
