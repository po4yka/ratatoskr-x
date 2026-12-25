//! `ratatoskr-x-bookmarks` end to end against a stub of X that serves a synthetic bookmark list.

#![allow(
    clippy::expect_used,
    clippy::panic,
    reason = "assertions in a test binary"
)]

use std::sync::{Arc, Mutex};

use chrono::{DateTime, Utc};
use ratatoskr_x::bookmarks::{self, BookmarkCommandError, Command, Invocation, Report, UsageError};
use serde_json::json;
use wiremock::matchers::{path, path_regex};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};
use x_core::config::{SecretKey, XConfig};
use x_oauth::cipher::{Purpose, TokenCipher};
use x_oauth::payload::CredentialPayload;
use x_persistence::credentials::{self, NewCredential};
use x_persistence::test_support::TestDatabase;

const KEY: &str = "Ly8vLy8vLy8vLy8vLy8vLy8vLy8vLy8vLy8vLy8vLy8";

#[derive(Debug)]
struct TestClock(Mutex<DateTime<Utc>>);

impl TestClock {
    fn read(&self) -> DateTime<Utc> {
        *self.0.lock().expect("an uncontended clock")
    }
}

impl x_budget::gate::Clock for TestClock {
    fn now(&self) -> DateTime<Utc> {
        self.read()
    }
}

impl x_oauth::clock::Clock for TestClock {
    fn now(&self) -> DateTime<Utc> {
        self.read()
    }
}

/// The bookmark list of the stub, newest first. A continuation token is the id of the last post of
/// the page before it.
#[derive(Clone, Default)]
struct List(Arc<Mutex<Vec<u32>>>);

impl List {
    fn add(&self, newest_first: impl IntoIterator<Item = u32>) {
        let mut list = self.0.lock().expect("an uncontended list");
        let older = std::mem::take(&mut *list);
        list.extend(newest_first);
        list.extend(older);
    }

    fn answer(&self, request: &Request) -> ResponseTemplate {
        let query = |name: &str| {
            request
                .url
                .query_pairs()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.into_owned())
        };
        let size: usize = query("max_results")
            .and_then(|size| size.parse().ok())
            .expect("the page size is sent");
        let after: Option<u32> = query("pagination_token").and_then(|token| token.parse().ok());
        let list = self.0.lock().expect("an uncontended list");
        let start = after.map_or(0, |after| {
            1 + list
                .iter()
                .position(|id| *id == after)
                .expect("the token was issued")
        });
        let page: Vec<u32> = list.iter().skip(start).take(size).copied().collect();
        let mut meta = json!({"result_count": page.len()});
        if start + page.len() < list.len()
            && let (Some(last), Some(meta)) = (page.last(), meta.as_object_mut())
        {
            meta.insert("next_token".to_owned(), json!(last.to_string()));
        }
        let posts: Vec<_> = page
            .iter()
            .map(|id| {
                json!({"id": id.to_string(), "text": format!("post {id}"), "author_id": "9",
                       "created_at": "2026-08-01T12:00:00Z"})
            })
            .collect();
        ResponseTemplate::new(200).set_body_json(json!({
            "data": posts,
            "includes": {"users": [{"id": "9", "name": "Author", "username": "author"}]},
            "meta": meta
        }))
    }
}

async fn connect_account(test: &TestDatabase, provider_user_id: &str) {
    let account = test
        .seed_account_with_state(provider_user_id, "connected")
        .await
        .expect("the account seeds");
    let payload = CredentialPayload {
        access_token: "access".to_owned(),
        refresh_token: "refresh".to_owned(),
    };
    let sealed = TokenCipher::from_secret_key(&SecretKey::from(KEY))
        .expect("a valid test key")
        .seal(account, Purpose::Credential, &payload.encode());
    credentials::insert_with_status(
        &test.database,
        &NewCredential {
            account_id: account,
            encrypted_payload: &sealed,
            granted_scopes: &["users.read", "tweet.read", "bookmark.read"].map(str::to_owned),
            expires_at: None,
        },
        "active",
    )
    .await
    .expect("the credential seeds");
}

struct Stage {
    test: TestDatabase,
    x: MockServer,
    list: List,
    clock: Arc<TestClock>,
    config: XConfig,
}

impl Stage {
    /// Pages of 2 posts, and `daily_posts` for each day.
    async fn new(daily_posts: u32) -> Self {
        let test = TestDatabase::create().await.expect("a disposable database");
        connect_account(&test, "1001").await;
        let x = MockServer::start().await;
        let list = List::default();
        let served = list.clone();
        Mock::given(path_regex("^/2/users/[0-9]+/bookmarks$"))
            .respond_with(move |request: &Request| served.answer(request))
            .mount(&x)
            .await;
        let mut config = XConfig::default();
        config.security.token_encryption_key = Some(SecretKey::from(KEY));
        config.oauth.client_id = Some("client".to_owned());
        config.oauth.client_secret = Some("secret".to_owned());
        config.live_bookmarks.api_base_url = x.uri();
        config.live_bookmarks.page_size = 2;
        config.live_bookmarks.daily_post_limit = Some(daily_posts);
        config.live_bookmarks.daily_cost_limit_microusd = Some(5_000_000);
        config.live_bookmarks.post_price_microusd = Some(1_000);
        config.live_bookmarks.user_price_microusd = Some(10_000);
        Self {
            test,
            x,
            list,
            clock: Arc::new(TestClock(Mutex::new(
                "2026-12-24T12:00:00Z".parse().expect("a fixed instant"),
            ))),
            config,
        }
    }

    async fn run(&self, command: Command) -> Result<Report, BookmarkCommandError> {
        let invocation = Invocation {
            command,
            account: None,
        };
        bookmarks::run(
            &self.config,
            &self.test.database,
            self.clock.clone(),
            invocation,
        )
        .await
    }

    fn next_day(&self) {
        *self.clock.0.lock().expect("clock") += chrono::TimeDelta::days(1);
    }

    async fn change(&self, statement: &'static str) {
        sqlx::raw_sql(statement)
            .execute(self.test.database.pool())
            .await
            .expect("the rows change");
    }

    /// The class and the title of each raised notification, oldest first.
    async fn notifications(&self) -> Vec<(String, String)> {
        sqlx::query_as(
            "select payload #>> '{payload,class}', payload #>> '{payload,title}' \
               from x_archive.outbox \
              where subject = 'evt.platform.notification.raised.v1' order by position",
        )
        .fetch_all(self.test.database.pool())
        .await
        .expect("the outbox is readable")
    }

    async fn requests(&self) -> usize {
        self.x
            .received_requests()
            .await
            .expect("recording is on")
            .len()
    }

    async fn archived(&self) -> Vec<u32> {
        let ids: Vec<String> = sqlx::query_scalar(
            "select post.provider_id from x_archive.bookmarks bookmark \
             join x_archive.posts post on post.id = bookmark.post_id \
             where bookmark.observed_removed_at is null order by post.provider_id::int",
        )
        .fetch_all(self.test.database.pool())
        .await
        .expect("the bookmarks are readable");
        ids.iter()
            .map(|id| id.parse().expect("a numeric id"))
            .collect()
    }
}

#[tokio::test]
async fn a_sync_reads_new_bookmarks_only() {
    let stage = Stage::new(1_000).await;
    stage.list.add((1..=6).rev());
    let first = stage.run(Command::Sync).await.expect("runs");
    let after_first = (stage.requests().await, stage.archived().await);
    stage.list.add([9, 8, 7]);
    let second = stage.run(Command::Sync).await.expect("runs");
    let after_second = (stage.requests().await, stage.archived().await);
    stage.test.cleanup().await.expect("cleanup");

    assert_eq!(first.exit_code, 0);
    assert!(
        first.text.contains("older bookmarks unread"),
        "{}",
        first.text
    );
    assert_eq!(after_first, (1, vec![5, 6]));
    assert_eq!(second.exit_code, 0, "{}", second.text);
    assert_eq!(
        after_second,
        (3, vec![5, 6, 7, 8, 9]),
        "9 8, then 7 6, where 6 is known"
    );
}

#[tokio::test]
async fn a_reached_limit_stops_the_sync_and_the_next_day_continues_it() {
    let stage = Stage::new(3).await;
    stage.list.add([1]);
    stage.run(Command::Sync).await.expect("the first scan runs");
    stage.next_day();
    stage.list.add((2..=5).rev());
    // Page 5 4 uses 2 of 3 posts, and the worst case of the next page does not fit.
    let stopped = stage.run(Command::Sync).await.expect("a stop is a report");
    let repeated = stage.run(Command::Sync).await.expect("a stop is a report");
    let requests_of_the_day = stage.requests().await - 1;
    stage.next_day();
    stage.list.add([6]);
    let resumed = stage.run(Command::Sync).await.expect("runs");
    let archived = stage.archived().await;
    stage.next_day();
    let settled = stage.run(Command::Sync).await.expect("runs");
    let everything = stage.archived().await;
    stage.test.cleanup().await.expect("cleanup");

    for report in [&stopped, &repeated] {
        assert_eq!(report.exit_code, 75);
        assert!(
            report
                .text
                .contains("stopped: daily_limit until 2026-12-26T00:00:00Z"),
            "{}",
            report.text
        );
    }
    assert_eq!(requests_of_the_day, 1);
    assert_eq!(
        archived,
        [1, 2, 3, 4, 5],
        "the interrupted scan went on at 3"
    );
    assert_eq!(resumed.exit_code, 75, "{}", resumed.text);
    assert_eq!(settled.exit_code, 0, "{}", settled.text);
    assert_eq!(everything, [1, 2, 3, 4, 5, 6]);
}

#[tokio::test]
async fn an_estimate_sends_nothing_and_a_confirmed_pass_reads_the_list() {
    let stage = Stage::new(1_000).await;
    stage.list.add((1..=5).rev());
    let estimate = stage.run(Command::Estimate).await.expect("runs");
    let sent_by_estimate = stage.requests().await;
    let pass = stage.run(Command::FullPass).await.expect("runs");
    let after_pass = (stage.requests().await, stage.archived().await);
    // The owner removed 5 at X. The next pass does not list it, which proves nothing here.
    stage.list.0.lock().expect("list").retain(|id| *id != 5);
    let second = stage.run(Command::FullPass).await.expect("runs");
    let archived = stage.archived().await;
    stage.test.cleanup().await.expect("cleanup");

    assert_eq!(sent_by_estimate, 0);
    assert!(
        estimate.text.contains("at most $8.80")
            && estimate.text.contains("The posts alone cost $0.80")
            && estimate.text.contains("at most 2 days"),
        "{}",
        estimate.text
    );
    assert_eq!(pass.exit_code, 0);
    assert_eq!(after_pass, (3, vec![1, 2, 3, 4, 5]));
    assert!(
        second.text.contains("did not list 1 bookmarks"),
        "{}",
        second.text
    );
    assert_eq!(archived, [1, 2, 3, 4, 5]);
}

#[tokio::test]
async fn posts_that_x_withholds_do_not_stop_a_pass_and_stay_archived() {
    let stage = Stage::new(1_000).await;
    stage.list.add((1..=6).rev());
    stage.run(Command::FullPass).await.expect("runs");
    // X now withholds the author of 5 and the post 6, then a whole page (4 and 3).
    let post = |id: &str, author: &str| json!({"id": id, "text": "post", "author_id": author, "created_at": "2026-08-01T12:00:00Z"});
    let problem = |kind: &str, id: &str| json!({"resource_type": kind, "resource_id": id});
    let users = json!({"users": [{"id": "9", "name": "Author", "username": "author"}]});
    let pages = [
        json!({"data": [post("7", "9"), post("5", "404")], "includes": users,
               "errors": [problem("user", "404"), problem("tweet", "6")],
               "meta": {"result_count": 2, "next_token": "a"}}),
        json!({"errors": [problem("tweet", "4"), problem("tweet", "3")],
               "meta": {"result_count": 0, "next_token": "b"}}),
        json!({"data": [post("2", "9"), post("1", "9")], "includes": users,
               "meta": {"result_count": 2}}),
    ];
    stage.x.reset().await;
    for page in pages {
        Mock::given(path("/2/users/1001/bookmarks"))
            .respond_with(ResponseTemplate::new(200).set_body_json(page))
            .up_to_n_times(1)
            .mount(&stage.x)
            .await;
    }
    let pass = stage.run(Command::FullPass).await.expect("runs");
    let archived = stage.archived().await;
    stage.test.cleanup().await.expect("cleanup");

    assert_eq!(pass.exit_code, 0, "{}", pass.text);
    assert!(
        pass.text
            .contains("3 pages, 3 posts, 4 posts not stored or not published"),
        "{}",
        pass.text
    );
    assert_eq!(archived, [1, 2, 3, 4, 5, 6, 7]);
}

#[tokio::test]
async fn a_missing_limit_or_account_sends_nothing() {
    let mut stage = Stage::new(1_000).await;
    stage.config.live_bookmarks.daily_post_limit = Some(1);
    let small = stage.run(Command::Sync).await;
    stage.config.live_bookmarks.daily_post_limit = None;
    let missing = stage.run(Command::Sync).await;
    stage.config.live_bookmarks.daily_post_limit = Some(1_000);
    sqlx::query("update x_archive.accounts set state = 'reauth_required'")
        .execute(stage.test.database.pool())
        .await
        .expect("the account changes");
    let disconnected = stage.run(Command::Sync).await;
    let requests = stage.requests().await;
    stage.test.cleanup().await.expect("cleanup");

    let codes = [small, missing, disconnected]
        .map(|result| result.expect_err("the command is refused").exit_code());
    assert_eq!(codes, [78, 78, 77]);
    assert_eq!(requests, 0);
}

#[tokio::test]
async fn a_refused_permission_asks_the_owner() {
    let stage = Stage::new(1_000).await;
    sqlx::query("update x_archive.credentials set granted_scopes = array['users.read']")
        .execute(stage.test.database.pool())
        .await
        .expect("the credential changes");
    let report = stage.run(Command::Sync).await.expect("a stop is a report");
    stage.test.cleanup().await.expect("cleanup");
    assert_eq!(report.exit_code, 77);
    assert!(
        report.text.contains("permission_refused"),
        "{}",
        report.text
    );
}

fn notification(class: &str, title: &str) -> (String, String) {
    (class.to_owned(), title.to_owned())
}

#[tokio::test]
async fn a_used_limit_is_told_once_until_a_sync_finishes() {
    let limit = || notification("budget_reached", "The daily limit for X is used up");
    let mut stage = Stage::new(1_000).await;
    stage.list.add([1]);
    stage.run(Command::Sync).await.expect("runs");
    let finished = stage.notifications().await;
    stage.config.live_bookmarks.daily_post_limit = Some(3);
    stage.next_day();
    stage.list.add((2..=5).rev());
    for _ in 0..2 {
        let stopped = stage.run(Command::Sync).await.expect("a stop is a report");
        assert_eq!(stopped.exit_code, 75);
    }
    let told = stage.notifications().await;
    // The next day is stopped by the limit as well, and then a sync finishes.
    stage.next_day();
    stage.run(Command::Sync).await.expect("runs");
    let next_day = stage.notifications().await;
    stage.next_day();
    let finishing = stage.run(Command::Sync).await.expect("runs");
    stage.next_day();
    stage.list.add((6..=9).rev());
    stage.run(Command::Sync).await.expect("runs");
    let told_again = stage.notifications().await;
    stage.test.cleanup().await.expect("cleanup");

    assert_eq!(finished, []);
    assert_eq!(told, [limit()]);
    assert_eq!(next_day, [limit()], "the state did not change");
    assert_eq!(finishing.exit_code, 0, "{}", finishing.text);
    assert_eq!(told_again, [limit(), limit()]);
}

#[tokio::test]
async fn used_credits_are_told_and_a_failure_of_x_is_not() {
    let stage = Stage::new(1_000).await;
    let mut told = Vec::new();
    for status in [400, 402, 500, 402] {
        stage.x.reset().await;
        Mock::given(path("/2/users/1001/bookmarks"))
            .respond_with(ResponseTemplate::new(status).set_body_json(json!({})))
            .mount(&stage.x)
            .await;
        stage.run(Command::Sync).await.expect("a stop is a report");
        told.push(stage.notifications().await.len());
    }
    let notifications = stage.notifications().await;
    stage.test.cleanup().await.expect("cleanup");
    assert_eq!(told, [0, 1, 1, 1], "a failure of X changes no state");
    assert_eq!(
        notifications,
        [notification(
            "budget_reached",
            "The credits of the X app are used up"
        )]
    );
}

#[tokio::test]
async fn a_lost_connection_is_told_once_whoever_noticed_it() {
    let stage = Stage::new(1_000).await;
    // Another command stored the refusal of X and ended before it could tell the user.
    stage
        .change("update x_archive.accounts set state = 'reauth_required'")
        .await;
    for _ in 0..2 {
        let error = stage.run(Command::Sync).await.expect_err("no account");
        assert_eq!(error.exit_code(), 77);
    }
    let told = stage.notifications().await;
    let envelope: serde_json::Value = sqlx::query_scalar(
        "select payload || jsonb_build_object('owner', \
           (select 'user:' || internal_user_id from x_archive.accounts)) \
         from x_archive.outbox",
    )
    .fetch_one(stage.test.database.pool())
    .await
    .expect("one row");
    // The operator ended the next connection on purpose.
    stage
        .change("update x_archive.accounts set state = 'revoked', sync_block = null")
        .await;
    let _ = stage.run(Command::Sync).await;
    let after_disconnect = stage.notifications().await.len();
    stage.test.cleanup().await.expect("cleanup");

    assert_eq!(
        told,
        [notification("operation_failed", "X needs a new connection")]
    );
    assert_eq!(after_disconnect, 1);
    assert_eq!(envelope["tenant_id"], envelope["owner"]);
    assert_eq!(envelope["payload"]["recipient"], envelope["owner"]);
    assert_eq!(envelope["producer"], "ratatoskr-x");
}

#[tokio::test]
async fn a_sync_without_an_account_reads_every_connected_one() {
    let stage = Stage::new(1_000).await;
    stage.list.add([2, 1]);
    connect_account(&stage.test, "1002").await;
    stage
        .change(
            "update x_archive.credentials set granted_scopes = array['users.read'] \
                  where account_id = (select id from x_archive.accounts \
                                       where provider_user_id = '1001')",
        )
        .await;
    let report = stage.run(Command::Sync).await.expect("runs");
    let accounts: Vec<String> = sqlx::query_scalar(
        "select distinct account.provider_user_id from x_archive.bookmarks bookmark \
           join x_archive.accounts account on account.id = bookmark.account_id",
    )
    .fetch_all(stage.test.database.pool())
    .await
    .expect("the bookmarks are readable");
    let estimate = stage.run(Command::Estimate).await;
    let told = stage.notifications().await;
    stage.test.cleanup().await.expect("cleanup");

    assert_eq!(accounts, ["1002"], "one account does not stop the next");
    assert_eq!(report.exit_code, 77, "{}", report.text);
    assert_eq!(
        estimate
            .expect_err("an estimate is for one account")
            .exit_code(),
        64
    );
    assert_eq!(
        told,
        [notification("operation_failed", "X needs a new connection")]
    );
}

#[test]
fn a_full_pass_needs_its_confirmation() {
    let parse = |line: &str| {
        let arguments: Vec<String> = line.split_whitespace().map(str::to_owned).collect();
        Invocation::parse(&arguments)
    };
    let command = |line: &str| parse(line).map(|invocation| invocation.command);
    assert_eq!(command("sync"), Ok(Command::Sync));
    assert_eq!(command("estimate"), Ok(Command::Estimate));
    assert_eq!(command("full-pass"), Ok(Command::Estimate));
    assert_eq!(command("full-pass --yes"), Ok(Command::FullPass));
    let account = uuid::Uuid::from_u128(7);
    assert_eq!(
        parse(&format!("full-pass --account {account} --yes")),
        Ok(Invocation {
            command: Command::FullPass,
            account: Some(account)
        })
    );
    for wrong in [
        "",
        "sync --yes",
        "estimate --yes",
        "full-pass --yes --yes",
        "sync --account",
        "sync --account x",
        "read",
    ] {
        assert_eq!(parse(wrong), Err(UsageError), "{wrong}");
    }
}
