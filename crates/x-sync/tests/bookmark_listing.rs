//! A full pass over a list that does not prove its end stores what it saw and removes nothing.

#![allow(
    clippy::expect_used,
    clippy::panic,
    reason = "assertions in a test binary"
)]

use std::collections::VecDeque;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use chrono::{DateTime, Utc};
use x_budget::gate::{BudgetClass, BudgetGate, Clock};
use x_persistence::test_support::TestDatabase;
use x_sync::{
    BookmarkPage, BookmarkPageSource, BookmarkSnapshotService, BookmarkSourceError,
    IncrementalOutcome, IncrementalScanService, SnapshotOutcome, StopReason,
};

struct FixedClock(DateTime<Utc>);

impl Clock for FixedClock {
    fn now(&self) -> DateTime<Utc> {
        self.0
    }
}

/// Scripted pages of a source that says whether its end is a proof.
struct ScriptedSource {
    proves_end: bool,
    pages: Mutex<VecDeque<Result<BookmarkPage, BookmarkSourceError>>>,
    calls: Mutex<Vec<Option<String>>>,
}

impl ScriptedSource {
    fn new(proves_end: bool, pages: Vec<Result<BookmarkPage, BookmarkSourceError>>) -> Self {
        Self {
            proves_end,
            pages: Mutex::new(pages.into()),
            calls: Mutex::default(),
        }
    }
}

impl BookmarkPageSource for ScriptedSource {
    fn fetch_page<'a>(
        &'a self,
        continuation: Option<&'a str>,
    ) -> Pin<Box<dyn Future<Output = Result<BookmarkPage, BookmarkSourceError>> + Send + 'a>> {
        self.calls
            .lock()
            .expect("calls")
            .push(continuation.map(ToOwned::to_owned));
        let page = self
            .pages
            .lock()
            .expect("pages")
            .pop_front()
            .expect("a scripted page");
        Box::pin(async move { page })
    }

    fn proves_list_end(&self) -> bool {
        self.proves_end
    }
}

fn page(ids: &[&str], next: Option<&str>) -> BookmarkPage {
    let posts: Vec<serde_json::Value> = ids
        .iter()
        .map(|id| {
            serde_json::json!({"id": id, "text": format!("bookmark {id}"), "author_id": "9",
                               "created_at": "2026-08-01T12:00:00Z"})
        })
        .collect();
    let envelope = serde_json::from_value(serde_json::json!({
        "data": posts, "includes": {"users": [{"id": "9", "name": "Author", "username": "author"}]}
    }))
    .expect("the synthetic payload decodes");
    BookmarkPage::new(envelope, next.map(ToOwned::to_owned))
}

fn gate(test: &TestDatabase) -> (BudgetGate, Arc<dyn Clock>) {
    let clock: Arc<dyn Clock> = Arc::new(FixedClock(
        "2026-08-20T12:00:00Z".parse().expect("a fixed instant"),
    ));
    let gate = BudgetGate::with_clock(
        test.database.clone(),
        BudgetClass::Read,
        100,
        3_600,
        Arc::clone(&clock),
    )
    .expect("a valid gate");
    (gate, clock)
}

fn full(test: &TestDatabase) -> BookmarkSnapshotService {
    let (gate, clock) = gate(test);
    BookmarkSnapshotService::new(test.database.clone(), gate, clock)
}

fn incremental(test: &TestDatabase) -> IncrementalScanService {
    let (gate, clock) = gate(test);
    IncrementalScanService::new(test.database.clone(), gate, clock, 10, 10)
}

async fn active(test: &TestDatabase, account: uuid::Uuid) -> Vec<String> {
    sqlx::query_scalar(
        "select post.provider_id from x_archive.bookmarks bookmark \
         join x_archive.posts post on post.id = bookmark.post_id \
         where bookmark.account_id = $1 and bookmark.observed_removed_at is null \
         order by post.provider_id",
    )
    .bind(account)
    .fetch_all(test.database.pool())
    .await
    .expect("the bookmarks are readable")
}

#[tokio::test]
async fn a_finished_list_without_proof_removes_nothing_and_takes_no_authority() {
    let test = TestDatabase::create().await.expect("a disposable database");
    let account = test.seed_account("1").await.expect("the account seeds");
    let proven = ScriptedSource::new(true, vec![Ok(page(&["a", "b"], None))]);
    let SnapshotOutcome::Completed { snapshot_id, .. } = full(&test)
        .run(account, &proven, None)
        .await
        .expect("the first pass completes")
    else {
        panic!("a proven list completes");
    };
    let listed = ScriptedSource::new(
        false,
        vec![Ok(page(&["c"], Some("next"))), Ok(page(&["b"], None))],
    );
    let outcome = full(&test).run(account, &listed, None).await.expect("runs");
    let authority: uuid::Uuid = sqlx::query_scalar(
        "select snapshot_id from x_archive.bookmark_snapshot_authority where account_id = $1",
    )
    .bind(account)
    .fetch_one(test.database.pool())
    .await
    .expect("the authority is readable");
    let complete: i64 =
        sqlx::query_scalar("select count(*) from x_archive.snapshots where complete")
            .fetch_one(test.database.pool())
            .await
            .expect("the snapshots are readable");
    let bookmarks = active(&test, account).await;
    test.cleanup().await.expect("cleanup drops the database");

    assert!(
        matches!(outcome, SnapshotOutcome::Listed { not_seen: 1, .. }),
        "{outcome:?}"
    );
    assert_eq!(
        authority, snapshot_id,
        "the proven snapshot keeps authority"
    );
    assert_eq!(complete, 1);
    assert_eq!(bookmarks, ["a", "b", "c"], "`a` was not listed and stays");
}

#[tokio::test]
async fn an_interrupted_list_keeps_its_bookmarks_visible_and_continues() {
    let test = TestDatabase::create().await.expect("a disposable database");
    let account = test.seed_account("1").await.expect("the account seeds");
    let resets_at = "2026-08-21T00:00:00Z".parse().expect("a fixed instant");
    let first = ScriptedSource::new(
        false,
        vec![
            Ok(page(&["a"], Some("second"))),
            Err(BookmarkSourceError::DailyLimit { resets_at }),
        ],
    );
    let stopped = full(&test).run(account, &first, None).await.expect("runs");
    let visible = active(&test, account).await;
    let unfinished = full(&test)
        .unfinished_run(account)
        .await
        .expect("the runs are readable");
    let second = ScriptedSource::new(false, vec![Ok(page(&[], None))]);
    let outcome = full(&test)
        .run(account, &second, unfinished)
        .await
        .expect("an empty last page ends a list without proof");
    let afterwards = full(&test)
        .unfinished_run(account)
        .await
        .expect("the runs are readable");
    // Its bookmarks are now known, so a scan stops at them.
    let scan = ScriptedSource::new(false, vec![Ok(page(&["b", "a"], Some("older")))]);
    let scanned = incremental(&test).run(account, &scan).await.expect("runs");
    test.cleanup().await.expect("cleanup drops the database");

    let SnapshotOutcome::Incomplete { run_id, reason } = stopped else {
        panic!("the limit stops the pass: {stopped:?}");
    };
    assert_eq!(reason, StopReason::DailyLimit { resets_at });
    assert_eq!(visible, ["a"]);
    assert_eq!(unfinished, Some(run_id));
    assert_eq!(
        *second.calls.lock().expect("calls"),
        vec![Some("second".to_owned())]
    );
    assert!(matches!(
        outcome,
        SnapshotOutcome::Listed { not_seen: 0, .. }
    ));
    assert_eq!(afterwards, None);
    assert!(
        matches!(
            scanned,
            IncrementalOutcome::Completed {
                older_unread: false,
                ..
            }
        ),
        "{scanned:?}"
    );
}

#[tokio::test]
async fn a_post_that_the_contract_cannot_express_does_not_stop_the_pass() {
    let test = TestDatabase::create().await.expect("a disposable database");
    let account = test.seed_account("1").await.expect("the account seeds");
    let oversized = "x".repeat(2_000_000);
    let value = serde_json::json!({
        "data": [
            {"id": "a", "text": "short", "author_id": "9", "created_at": "2026-08-01T12:00:00Z"},
            {"id": "b", "text": oversized, "author_id": "9", "created_at": "2026-08-01T12:00:00Z"}
        ],
        "includes": {"users": [{"id": "9", "name": "Author", "username": "author"}]}
    });
    let envelope = serde_json::from_value(value).expect("the payload decodes");
    let source = ScriptedSource::new(false, vec![Ok(BookmarkPage::new(envelope, None))]);
    let outcome = full(&test).run(account, &source, None).await;
    let skipped: i32 = sqlx::query_scalar("select skipped_count from x_archive.sync_runs")
        .fetch_one(test.database.pool())
        .await
        .expect("the run is readable");
    let sources: i64 = sqlx::query_scalar("select count(*) from x_archive.social_sources")
        .fetch_one(test.database.pool())
        .await
        .expect("the sources are readable");
    let bookmarks = active(&test, account).await;
    test.cleanup().await.expect("cleanup drops the database");

    assert!(
        matches!(outcome, Ok(SnapshotOutcome::Listed { .. })),
        "{outcome:?}"
    );
    assert_eq!(
        bookmarks,
        ["a", "b"],
        "the post and its bookmark are stored"
    );
    assert_eq!((skipped, sources), (1, 1));
}
