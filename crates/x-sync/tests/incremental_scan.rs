//! Safe incremental bookmark scans against a disposable `PostgreSQL` database.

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
    BookmarkPage, BookmarkPageSource, BookmarkSourceError, IncrementalOutcome,
    IncrementalScanService, SCHEDULED_BOOKMARK_SCAN_COMMAND, ScheduledScan, StopReason,
};

#[derive(Debug)]
struct FakeClock {
    instant: DateTime<Utc>,
}

impl Clock for FakeClock {
    fn now(&self) -> DateTime<Utc> {
        self.instant
    }
}

#[derive(Debug)]
struct FakeBookmarkPageSource {
    calls: Mutex<Vec<Option<String>>>,
    pages: Mutex<VecDeque<Result<BookmarkPage, BookmarkSourceError>>>,
}

impl FakeBookmarkPageSource {
    fn new(pages: Vec<Result<BookmarkPage, BookmarkSourceError>>) -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
            pages: Mutex::new(pages.into()),
        }
    }

    fn calls(&self) -> Vec<Option<String>> {
        self.calls
            .lock()
            .expect("calls mutex is not poisoned")
            .clone()
    }
}

impl BookmarkPageSource for FakeBookmarkPageSource {
    fn fetch_page<'a>(
        &'a self,
        continuation: Option<&'a str>,
    ) -> Pin<Box<dyn Future<Output = Result<BookmarkPage, BookmarkSourceError>> + Send + 'a>> {
        self.calls
            .lock()
            .expect("calls mutex is not poisoned")
            .push(continuation.map(ToOwned::to_owned));
        let page = self
            .pages
            .lock()
            .expect("pages mutex is not poisoned")
            .pop_front()
            .expect("the harness supplied a response for every request");
        Box::pin(async move { page })
    }
}

fn page(post_id: &str, next_token: Option<&str>) -> BookmarkPage {
    let json = format!(
        r#"{{"data":[{{"id":"{post_id}","text":"bookmark {post_id}","author_id":"author-1","created_at":"2026-08-01T12:00:00Z"}}],"includes":{{"users":[{{"id":"author-1","name":"Author","username":"author"}}]}}}}"#
    );
    let envelope = serde_json::from_str(&json).expect("the synthetic official payload decodes");
    BookmarkPage::new(envelope, next_token.map(ToOwned::to_owned))
}

fn service(database: x_persistence::database::Database) -> IncrementalScanService {
    let instant = "2026-08-20T12:00:00Z"
        .parse()
        .expect("the fixture instant parses");
    let clock: Arc<dyn Clock> = Arc::new(FakeClock { instant });
    let budget = BudgetGate::with_clock(
        database.clone(),
        BudgetClass::Read,
        10,
        3_600,
        Arc::clone(&clock),
    )
    .expect("the budget gate accepts the fixture configuration");
    IncrementalScanService::new(database, budget, clock, 3, 3)
}

/// Runs the first scan of the account, which makes `known` a bookmark that later scans stop at.
async fn seed_known_bookmark(service: &IncrementalScanService, account: uuid::Uuid) {
    let outcome = service
        .run(
            account,
            &FakeBookmarkPageSource::new(vec![Ok(page("known", Some("older")))]),
        )
        .await
        .expect("the first scan completes");
    assert!(
        matches!(
            outcome,
            IncrementalOutcome::Completed {
                older_unread: true,
                ..
            }
        ),
        "the first scan reads one page and says that older bookmarks are unread: {outcome:?}"
    );
}

/// The provider ids of the active bookmarks, with whether a later scan may stop at each.
async fn active_bookmarks(test: &TestDatabase, account: uuid::Uuid) -> Vec<(String, bool)> {
    sqlx::query_as(
        "select post.provider_id, bookmark.scan_settled from x_archive.bookmarks bookmark \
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
async fn a_scan_stops_at_a_known_bookmark() {
    let test = TestDatabase::create().await.expect("a disposable database");
    let account = test.seed_account("1").await.expect("the account seeds");
    let service = service(test.database.clone());
    seed_known_bookmark(&service, account).await;
    let source = FakeBookmarkPageSource::new(vec![
        Ok(page("new", Some("next"))),
        Ok(page("known", Some("older"))),
    ]);

    let outcome = service.run(account, &source).await.expect("completes");
    let bookmarks = active_bookmarks(&test, account).await;
    test.cleanup().await.expect("cleanup drops the database");

    assert!(
        matches!(
            outcome,
            IncrementalOutcome::Completed {
                older_unread: false,
                resumed: false,
                ..
            }
        ),
        "{outcome:?}"
    );
    assert_eq!(source.calls(), vec![None, Some("next".to_owned())]);
    assert_eq!(
        bookmarks,
        vec![("known".to_owned(), true), ("new".to_owned(), true)]
    );
}

#[tokio::test]
async fn an_interrupted_scan_continues_and_its_new_bookmarks_stop_no_scan() {
    let test = TestDatabase::create().await.expect("a disposable database");
    let account = test.seed_account("1").await.expect("the account seeds");
    let service = service(test.database.clone());
    seed_known_bookmark(&service, account).await;
    let resets_at: DateTime<Utc> = "2026-08-21T00:00:00Z".parse().expect("a fixed instant");
    let interrupted = FakeBookmarkPageSource::new(vec![
        Ok(page("newest", Some("second-page"))),
        Err(BookmarkSourceError::DailyLimit { resets_at }),
    ]);

    let stopped = service
        .run(account, &interrupted)
        .await
        .expect("a reached limit is a recorded outcome");
    let after_stop = active_bookmarks(&test, account).await;
    let (stop_reason, last_outcome): (Option<String>, String) = sqlx::query_as(
        "select run.stop_reason, state.last_outcome \
         from x_archive.bookmark_incremental_state state \
         join x_archive.sync_runs run on run.id = state.last_incremental_run_id \
         where state.account_id = $1",
    )
    .bind(account)
    .fetch_one(test.database.pool())
    .await
    .expect("the state is readable");
    let next_day = FakeBookmarkPageSource::new(vec![
        Ok(page("middle", Some("third-page"))),
        Ok(page("known", Some("older"))),
    ]);
    let resumed = service.run(account, &next_day).await.expect("completes");
    let after_resume = active_bookmarks(&test, account).await;
    test.cleanup().await.expect("cleanup drops the database");

    assert!(
        matches!(
            stopped,
            IncrementalOutcome::Incomplete { reason: StopReason::DailyLimit { resets_at: at }, .. }
                if at == resets_at
        ),
        "{stopped:?}"
    );
    assert_eq!(stop_reason.as_deref(), Some("daily_limit"));
    assert_eq!(last_outcome, "daily_limit");
    assert_eq!(
        after_stop,
        vec![("known".to_owned(), true), ("newest".to_owned(), false)],
        "a later scan must not stop above the unread gap"
    );
    assert_eq!(
        next_day.calls(),
        vec![
            Some("second-page".to_owned()),
            Some("third-page".to_owned())
        ],
        "a page that is paid for is not read again"
    );
    assert!(
        matches!(resumed, IncrementalOutcome::Completed { resumed: true, .. }),
        "{resumed:?}"
    );
    assert!(after_resume.iter().all(|(_, settled)| *settled));
}

#[tokio::test]
async fn a_rejected_token_makes_the_next_scan_start_at_the_newest_bookmark() {
    let test = TestDatabase::create().await.expect("a disposable database");
    let account = test.seed_account("1").await.expect("the account seeds");
    let service = service(test.database.clone());
    seed_known_bookmark(&service, account).await;
    let rejected = FakeBookmarkPageSource::new(vec![
        Ok(page("new", Some("expires"))),
        Err(BookmarkSourceError::ContinuationRejected),
    ]);
    let stopped = service.run(account, &rejected).await.expect("recorded");
    let restarted =
        FakeBookmarkPageSource::new(vec![Ok(page("new", Some("next"))), Ok(page("known", None))]);
    let outcome = service.run(account, &restarted).await.expect("completes");
    test.cleanup().await.expect("cleanup drops the database");

    assert!(matches!(
        stopped,
        IncrementalOutcome::Incomplete {
            reason: StopReason::ContinuationRejected,
            ..
        }
    ));
    assert!(matches!(
        outcome,
        IncrementalOutcome::Completed { resumed: false, .. }
    ));
    assert_eq!(restarted.calls(), vec![None, Some("next".to_owned())]);
}

#[tokio::test]
async fn the_end_of_the_list_completes_a_scan_and_removes_nothing() {
    let test = TestDatabase::create().await.expect("a disposable database");
    let account = test.seed_account("1").await.expect("the account seeds");
    let service = service(test.database.clone());
    seed_known_bookmark(&service, account).await;
    let source = FakeBookmarkPageSource::new(vec![Ok(page("new", None))]);

    let outcome = service.run(account, &source).await.expect("completes");
    let bookmarks = active_bookmarks(&test, account).await;
    test.cleanup().await.expect("cleanup drops the database");

    assert!(matches!(outcome, IncrementalOutcome::Completed { .. }));
    assert_eq!(bookmarks.len(), 2, "the bookmark that X did not list stays");
}

#[tokio::test]
async fn a_second_pass_of_the_account_is_refused_while_one_runs() {
    let test = TestDatabase::create().await.expect("a disposable database");
    let account = test.seed_account("1").await.expect("the account seeds");
    let lock = x_persistence::sync_lock::AccountSyncLock::try_acquire(&test.database, account)
        .await
        .expect("the database answers")
        .expect("the lock is free");
    let source = FakeBookmarkPageSource::new(vec![]);
    let refused = service(test.database.clone()).run(account, &source).await;
    lock.release().await.expect("the lock is released");
    let source = FakeBookmarkPageSource::new(vec![Ok(page("new", None))]);
    let admitted = service(test.database.clone()).run(account, &source).await;
    test.cleanup().await.expect("cleanup drops the database");

    assert!(matches!(
        refused,
        Err(x_sync::SnapshotError::AlreadyRunning)
    ));
    assert!(admitted.is_ok(), "{admitted:?}");
}

#[tokio::test]
async fn page_bound_gap_requires_a_full_rescan() {
    let test = TestDatabase::create().await.expect("a disposable database");
    let account = test
        .seed_account("incremental-gap-account")
        .await
        .expect("the account seeds");
    seed_known_bookmark(&service(test.database.clone()), account).await;
    let source =
        FakeBookmarkPageSource::new(vec![Ok(page("new", Some("next"))), Ok(page("known", None))]);
    let instant = "2026-08-20T12:00:00Z"
        .parse()
        .expect("the fixture instant parses");
    let clock: Arc<dyn Clock> = Arc::new(FakeClock { instant });
    let budget = BudgetGate::with_clock(
        test.database.clone(),
        BudgetClass::Read,
        10,
        3_600,
        Arc::clone(&clock),
    )
    .expect("the budget gate accepts the fixture configuration");

    let outcome = IncrementalScanService::new(test.database.clone(), budget, clock, 1, 3)
        .run(account, &source)
        .await
        .expect("a bounded gap is a recorded outcome");
    let requires_full_snapshot: bool = sqlx::query_scalar(
        "select requires_full_snapshot from x_archive.bookmark_incremental_state where account_id = $1",
    )
    .bind(account)
    .fetch_one(test.database.pool())
    .await
    .expect("the incremental state is readable");

    test.cleanup().await.expect("cleanup drops the database");

    assert!(matches!(
        outcome,
        IncrementalOutcome::RequiresFullSnapshot { .. }
    ));
    assert!(
        requires_full_snapshot,
        "a bounded scan gap requires a full rescan"
    );
    assert_eq!(
        source.calls(),
        vec![None],
        "the page cap prevents another request"
    );
}

#[tokio::test]
async fn budget_refusal_stops_before_incremental_provider_contact() {
    let test = TestDatabase::create().await.expect("a disposable database");
    let account = test
        .seed_account("incremental-budget-account")
        .await
        .expect("the account seeds");
    let instant = "2026-08-20T12:00:00Z"
        .parse()
        .expect("the fixture instant parses");
    let clock: Arc<dyn Clock> = Arc::new(FakeClock { instant });
    let budget = BudgetGate::with_clock(
        test.database.clone(),
        BudgetClass::Read,
        1,
        3_600,
        Arc::clone(&clock),
    )
    .expect("the budget gate accepts the fixture configuration");
    budget
        .reserve(account, 1)
        .await
        .expect("the fixture spends the only request");
    let source = FakeBookmarkPageSource::new(vec![Ok(page("must-not-fetch", None))]);

    let outcome = IncrementalScanService::new(test.database.clone(), budget, clock, 3, 1)
        .run(account, &source)
        .await;

    test.cleanup().await.expect("cleanup drops the database");

    assert!(outcome.is_ok(), "budget refusal is a recorded scan outcome");
    assert!(
        source.calls().is_empty(),
        "budget refusal precedes provider contact"
    );
}

#[tokio::test]
async fn scheduled_scan_command_uses_the_platform_type_grammar() {
    let test = TestDatabase::create().await.expect("a disposable database");
    let account = test
        .seed_account("scheduled-incremental-account")
        .await
        .expect("the account seeds");
    sqlx::query(
        "insert into x_archive.bookmark_incremental_state (account_id, requires_full_snapshot) \
         values ($1, true)",
    )
    .bind(account)
    .execute(test.database.pool())
    .await
    .expect("the escalation state seeds");

    let selected = service(test.database.clone())
        .scheduled_scan(SCHEDULED_BOOKMARK_SCAN_COMMAND, account)
        .await
        .expect("the platform command type is accepted");
    test.cleanup().await.expect("cleanup drops the database");

    assert_eq!(selected, ScheduledScan::FullSnapshot);
}

#[tokio::test]
async fn a_source_keeps_the_text_of_its_owner_and_the_start_of_the_run_that_found_it() {
    let Ok(test) = TestDatabase::create().await else {
        return;
    };
    let database = &test.database;
    let account = test
        .seed_account("library-owner")
        .await
        .expect("the account is seeded");
    let service = service(database.clone());
    seed_known_bookmark(&service, account).await;
    // The scan stops after its first page, and a later process continues the run.
    for outcome in [
        vec![
            Ok(page("newer", Some("two"))),
            Err(BookmarkSourceError::Unavailable),
        ],
        vec![Ok(page("older", Some("three"))), Ok(page("known", None))],
    ] {
        service
            .run(account, &FakeBookmarkPageSource::new(outcome))
            .await
            .expect("the scan ends");
    }
    sqlx::query("update x_archive.posts set text = 'a text of another account'")
        .execute(database.pool())
        .await
        .expect("the shared rows change");
    let found: Vec<(String, String, bool)> = sqlx::query_as(
        "select post.provider_id, source.snapshot ->> 'text', \
           source.collected_at = (select max(started_at) from x_archive.sync_runs) \
         from x_archive.social_sources source \
         join x_archive.posts post on post.id = source.post_id order by post.provider_id",
    )
    .fetch_all(database.pool())
    .await
    .expect("the sources are readable");
    assert_eq!(
        found,
        [("known", false), ("newer", true), ("older", true)].map(|(id, last_run)| (
            id.to_owned(),
            format!("bookmark {id}"),
            last_run
        ))
    );
    test.cleanup().await.expect("the test database is dropped");
}
