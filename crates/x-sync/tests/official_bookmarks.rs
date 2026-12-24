//! The paid page source against a local stub server: what it sends, what it counts, and how each
//! refusal of X ends.

#![allow(
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "assertions in a test binary"
)]

use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde_json::json;
use wiremock::matchers::{header, method, path, query_param, query_param_is_missing};
use wiremock::{Mock, MockServer, ResponseTemplate};
use x_budget::gate::{BudgetClass, BudgetGate};
use x_budget::spend::{ResourcePrices, Spend, SpendGate};
use x_oauth::cipher::{Purpose, TokenCipher};
use x_oauth::payload::CredentialPayload;
use x_oauth::service::ConnectionService;
use x_oauth::token_client::TokenClient;
use x_persistence::credentials::{self, NewCredential};
use x_persistence::test_support::TestDatabase;
use x_sync::{
    BookmarkPage, BookmarkPageSource, BookmarkSourceConfigError, BookmarkSourceError,
    OfficialBookmarkAccess, OfficialBookmarkSettings, OfficialBookmarkSource,
};

const LIST: &str = "/2/users/1001/bookmarks";
const NOW: &str = "2026-12-24T12:00:00Z";
const PRICES: ResourcePrices = ResourcePrices {
    post_microusd: 1_000,
    user_microusd: 10_000,
    media_microusd: None,
};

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

/// A connected account, a stub of X and a fixed clock.
struct Stage {
    test: TestDatabase,
    x: MockServer,
    clock: Arc<TestClock>,
    account: uuid::Uuid,
}

impl Stage {
    async fn new() -> Self {
        Self::with_credential(
            &[
                "users.read",
                "tweet.read",
                "bookmark.read",
                "offline.access",
            ],
            "2026-12-24T13:00:00Z",
        )
        .await
    }

    async fn with_credential(scopes: &[&str], expires_at: &str) -> Self {
        let test = TestDatabase::create().await.expect("a disposable database");
        let account = test
            .seed_account_with_state("1001", "connected")
            .await
            .expect("the account seeds");
        let payload = CredentialPayload {
            access_token: "access-1".to_owned(),
            refresh_token: "refresh-1".to_owned(),
        };
        let scopes: Vec<String> = scopes.iter().map(|scope| (*scope).to_owned()).collect();
        credentials::insert_with_status(
            &test.database,
            &NewCredential {
                account_id: account,
                encrypted_payload: &cipher().seal(account, Purpose::Credential, &payload.encode()),
                granted_scopes: &scopes,
                expires_at: Some(expires_at.parse().expect("a fixed instant")),
            },
            "active",
        )
        .await
        .expect("the credential seeds");
        Self {
            test,
            x: MockServer::start().await,
            clock: Arc::new(TestClock(Mutex::new(NOW.parse().expect("a fixed instant")))),
            account,
        }
    }

    fn build(
        &self,
        page_size: u32,
        prices: ResourcePrices,
        limit: Spend,
    ) -> Result<OfficialBookmarkSource, BookmarkSourceConfigError> {
        let mut oauth = x_core::config::XConfig::default().oauth;
        oauth.token_url = format!("{}/2/oauth2/token", self.x.uri());
        oauth.client_id = Some("client".to_owned());
        oauth.client_secret = Some("secret".to_owned());
        let database = self.test.database.clone();
        let access = OfficialBookmarkAccess {
            database: database.clone(),
            cipher: cipher(),
            connections: ConnectionService::new(
                database.clone(),
                cipher(),
                TokenClient::new(&oauth).expect("an HTTP client"),
                self.clock.clone(),
                oauth,
            ),
            budget: BudgetGate::with_clock(
                database.clone(),
                BudgetClass::Read,
                100,
                900,
                self.clock.clone(),
            )
            .expect("a valid gate"),
            spend: SpendGate::new(database, limit, self.clock.clone()),
        };
        let settings = OfficialBookmarkSettings {
            api_base_url: self.x.uri(),
            page_size,
            prices,
            retry_delay: Duration::from_millis(1),
        };
        OfficialBookmarkSource::new(self.account, access, settings, self.clock.clone())
    }

    /// A source of pages of 10 posts: 10 posts and 110000 millionths of a dollar at worst.
    fn source(&self) -> OfficialBookmarkSource {
        self.build(10, PRICES, spend(1_000, 10_000_000))
            .expect("valid settings")
    }

    async fn answers(&self, answer: ResponseTemplate) {
        Mock::given(method("GET"))
            .and(path(LIST))
            .respond_with(answer)
            .mount(&self.x)
            .await;
    }

    async fn requests(&self) -> usize {
        self.x
            .received_requests()
            .await
            .expect("recording is on")
            .iter()
            .filter(|request| request.url.path() == LIST)
            .count()
    }

    async fn used(&self) -> Spend {
        let used: Option<(i64, i64)> =
            sqlx::query_as("select posts_used, cost_microusd from x_archive.provider_spend_days")
                .fetch_optional(self.test.database.pool())
                .await
                .expect("the count is readable");
        used.map_or_else(Spend::default, |(posts, cost)| spend(posts, cost))
    }

    async fn account_state(&self) -> Option<String> {
        credentials::account_state(&self.test.database, self.account)
            .await
            .expect("the account is readable")
    }
}

const fn spend(posts: i64, cost_microusd: i64) -> Spend {
    Spend {
        posts,
        cost_microusd,
    }
}

fn cipher() -> TokenCipher {
    TokenCipher::new(&[47u8; 32]).expect("a valid test key")
}

fn post(id: &str, author: &str) -> serde_json::Value {
    json!({"id": id, "text": format!("post {id}"), "author_id": author,
           "created_at": "2026-08-01T12:00:00Z"})
}

fn list(posts: &[serde_json::Value], users: &[&str], next: Option<&str>) -> ResponseTemplate {
    let users: Vec<_> = users
        .iter()
        .map(|id| json!({"id": id, "name": "Author", "username": "author"}))
        .collect();
    let mut meta = json!({"result_count": posts.len()});
    if let Some(next) = next {
        meta["next_token"] = json!(next);
    }
    ResponseTemplate::new(200)
        .set_body_json(json!({"data": posts, "includes": {"users": users}, "meta": meta}))
}

fn instant(text: &str) -> DateTime<Utc> {
    text.parse().expect("a fixed instant")
}

fn refusal(result: Result<BookmarkPage, BookmarkSourceError>) -> BookmarkSourceError {
    result.expect_err("X refused the page")
}

#[tokio::test]
async fn a_page_is_requested_with_the_users_token_and_counted_as_returned() {
    let stage = Stage::new().await;
    Mock::given(method("GET"))
        .and(path(LIST))
        .and(header("authorization", "Bearer access-1"))
        .and(query_param("max_results", "10"))
        .and(query_param("expansions", "author_id"))
        .and(query_param_is_missing("media.fields"))
        .and(query_param_is_missing("pagination_token"))
        .respond_with(list(
            &[post("5", "9"), post("3", "9"), post("4", "8")],
            &["9", "8"],
            Some("opaque+/=token"),
        ))
        .mount(&stage.x)
        .await;
    Mock::given(method("GET"))
        .and(path(LIST))
        .and(query_param("pagination_token", "opaque+/=token"))
        .respond_with(list(&[], &[], None))
        .mount(&stage.x)
        .await;
    let source = stage.source();
    source.fetch_page(None).await.expect("the first page");
    let after_first = stage.used().await;
    source
        .fetch_page(Some("opaque+/=token"))
        .await
        .expect("an empty page is an answer");
    let after_second = stage.used().await;
    stage.test.cleanup().await.expect("cleanup");

    assert_eq!(after_first, spend(3, 23_000), "3 posts and 2 users");
    assert_eq!(after_second, after_first, "an empty page costs nothing");
    assert!(!source.proves_list_end());
}

#[tokio::test]
async fn media_is_requested_only_with_a_price_and_then_counted() {
    let stage = Stage::new().await;
    Mock::given(method("GET"))
        .and(query_param("expansions", "author_id,attachments.media_keys"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [post("5", "9")],
            "includes": {
                "users": [{"id": "9", "name": "Author", "username": "author"}],
                "media": [{"media_key": "m1", "type": "photo"}, {"media_key": "m2", "type": "photo"}]
            },
            "meta": {"result_count": 1}
        })))
        .mount(&stage.x)
        .await;
    let prices = ResourcePrices {
        media_microusd: Some(5_000),
        ..PRICES
    };
    let source = stage
        .build(10, prices, spend(1_000, 10_000_000))
        .expect("valid settings");
    source.fetch_page(None).await.expect("a page");
    let used = stage.used().await;
    stage.test.cleanup().await.expect("cleanup");
    assert_eq!(used, spend(1, 21_000));
}

#[tokio::test]
async fn the_daily_limit_stops_before_the_request() {
    let stage = Stage::new().await;
    stage
        .answers(list(&[post("5", "9")], &["9"], Some("next")))
        .await;
    // Room for one worst case and nine posts: after one real post, a second worst case still fits.
    let source = stage
        .build(10, PRICES, spend(11, 10_000_000))
        .expect("valid settings");
    source.fetch_page(None).await.expect("fits");
    source.fetch_page(Some("next")).await.expect("fits");
    let refused = refusal(source.fetch_page(Some("next")).await);
    let (requests, used) = (stage.requests().await, stage.used().await);
    stage.test.cleanup().await.expect("cleanup");

    assert!(
        matches!(refused, BookmarkSourceError::DailyLimit { resets_at }
            if resets_at == instant("2026-12-25T00:00:00Z")),
        "{refused:?}"
    );
    assert_eq!(requests, 2, "the third request never left");
    assert_eq!(used.posts, 2);
}

#[tokio::test]
async fn an_answer_that_may_be_billed_keeps_its_worst_case_and_is_not_repeated() {
    for answer in [
        ResponseTemplate::new(200).set_body_string("{\"data\": ["),
        // A 200 answer without a count is not a bookmark list.
        ResponseTemplate::new(200).set_body_json(json!({"errors": [{"title": "Not Found"}]})),
    ] {
        let stage = Stage::new().await;
        stage.answers(answer).await;
        let refused = refusal(stage.source().fetch_page(None).await);
        let (requests, used) = (stage.requests().await, stage.used().await);
        stage.test.cleanup().await.expect("cleanup");
        assert!(matches!(refused, BookmarkSourceError::Unavailable));
        assert_eq!(requests, 1);
        assert_eq!(used, spend(10, 110_000));
    }
}

#[tokio::test]
async fn a_server_fault_is_repeated_twice_and_costs_nothing() {
    let stage = Stage::new().await;
    stage.answers(ResponseTemplate::new(503)).await;
    let refused = refusal(stage.source().fetch_page(None).await);
    let (requests, used) = (stage.requests().await, stage.used().await);
    let repeated: i64 = sqlx::query_scalar(
        "select coalesce(sum(used_requests), 0)::bigint from x_archive.api_budget_windows",
    )
    .fetch_one(stage.test.database.pool())
    .await
    .expect("the budget is readable");
    stage.test.cleanup().await.expect("cleanup");
    assert!(matches!(refused, BookmarkSourceError::Unavailable));
    assert_eq!(requests, 3);
    assert_eq!(used, Spend::default());
    assert_eq!(
        repeated, 2,
        "each repeated request takes from the account budget"
    );
}

#[tokio::test]
async fn a_server_fault_that_passes_returns_the_page() {
    let stage = Stage::new().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(500))
        .up_to_n_times(1)
        .mount(&stage.x)
        .await;
    stage.answers(list(&[post("5", "9")], &["9"], None)).await;
    let page = stage.source().fetch_page(None).await;
    stage.test.cleanup().await.expect("cleanup");
    page.expect("the second request succeeds");
}

#[tokio::test]
async fn a_rate_limit_is_kept_and_refuses_locally_until_its_reset() {
    let reset = instant("2026-12-24T12:10:00Z");
    let stage = Stage::new().await;
    Mock::given(method("GET"))
        .respond_with(
            ResponseTemplate::new(429)
                .insert_header("x-rate-limit-remaining", "0")
                .insert_header("x-rate-limit-reset", reset.timestamp().to_string().as_str()),
        )
        .up_to_n_times(1)
        .mount(&stage.x)
        .await;
    stage.answers(list(&[], &[], None)).await;
    let first = refusal(stage.source().fetch_page(None).await);
    // Another process sees the same limit.
    let second = refusal(stage.source().fetch_page(None).await);
    let requests = stage.requests().await;
    *stage.clock.0.lock().expect("clock") = reset;
    let after_reset = stage.source().fetch_page(None).await;
    let used = stage.used().await;
    stage.test.cleanup().await.expect("cleanup");

    for refused in [first, second] {
        assert!(
            matches!(refused, BookmarkSourceError::RateLimited { resets_at } if resets_at == reset),
            "{refused:?}"
        );
    }
    assert_eq!(requests, 1);
    after_reset.expect("the limit has reset");
    assert_eq!(used, Spend::default());
}

#[tokio::test]
async fn the_last_allowed_request_stops_the_next_one() {
    let stage = Stage::new().await;
    stage
        .answers(
            list(&[post("5", "9")], &["9"], Some("next"))
                .insert_header("x-rate-limit-remaining", "0")
                .insert_header(
                    "x-rate-limit-reset",
                    instant("2026-12-24T12:05:00Z")
                        .timestamp()
                        .to_string()
                        .as_str(),
                ),
        )
        .await;
    let source = stage.source();
    source
        .fetch_page(None)
        .await
        .expect("the page is delivered");
    let refused = refusal(source.fetch_page(Some("next")).await);
    let requests = stage.requests().await;
    stage.test.cleanup().await.expect("cleanup");
    assert!(matches!(refused, BookmarkSourceError::RateLimited { .. }));
    assert_eq!(requests, 1);
}

#[tokio::test]
async fn each_refusal_of_x_has_its_own_result() {
    type Expected = fn(&BookmarkSourceError) -> bool;
    let capped = json!({"type": "https://api.x.com/2/problems/usage-capped"});
    let cases: [(ResponseTemplate, Option<&str>, Expected); 7] = [
        (ResponseTemplate::new(402), None, |error| {
            matches!(error, BookmarkSourceError::CreditsExhausted)
        }),
        (
            ResponseTemplate::new(429).set_body_json(&capped),
            None,
            |error| matches!(error, BookmarkSourceError::CreditsExhausted),
        ),
        (
            ResponseTemplate::new(403).set_body_json(&capped),
            None,
            |error| matches!(error, BookmarkSourceError::CreditsExhausted),
        ),
        (ResponseTemplate::new(403), None, |error| {
            matches!(error, BookmarkSourceError::PermissionRefused)
        }),
        (ResponseTemplate::new(400), Some("token"), |error| {
            matches!(error, BookmarkSourceError::ContinuationRejected)
        }),
        (ResponseTemplate::new(400), None, |error| {
            matches!(error, BookmarkSourceError::Unavailable)
        }),
        (
            ResponseTemplate::new(429).insert_header("retry-after", "120"),
            None,
            |error| {
                matches!(error, BookmarkSourceError::RateLimited { resets_at }
                    if *resets_at == instant("2026-12-24T12:02:00Z"))
            },
        ),
    ];
    for (index, (answer, continuation, expected)) in cases.into_iter().enumerate() {
        let stage = Stage::new().await;
        stage.answers(answer).await;
        let refused = refusal(stage.source().fetch_page(continuation).await);
        let (requests, used, connection) = (
            stage.requests().await,
            stage.used().await,
            stage.account_state().await,
        );
        stage.test.cleanup().await.expect("cleanup");
        assert!(expected(&refused), "case {index}: {refused:?}");
        assert_eq!(requests, 1, "case {index}");
        assert_eq!(used, Spend::default(), "case {index}: a refusal is free");
        assert_eq!(connection.as_deref(), Some("connected"), "case {index}");
    }
}

async fn mount_refresh(stage: &Stage, answer: ResponseTemplate) {
    Mock::given(method("POST"))
        .and(path("/2/oauth2/token"))
        .respond_with(answer)
        .mount(&stage.x)
        .await;
}

fn refreshed() -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(json!({
        "access_token": "access-2", "refresh_token": "refresh-2", "expires_in": 7200
    }))
}

#[tokio::test]
async fn an_expiring_token_is_refreshed_before_the_request() {
    let stage = Stage::with_credential(
        &["users.read", "tweet.read", "bookmark.read"],
        "2026-12-24T12:00:30Z",
    )
    .await;
    mount_refresh(&stage, refreshed()).await;
    Mock::given(path(LIST))
        .and(header("authorization", "Bearer access-2"))
        .respond_with(list(&[], &[], None))
        .mount(&stage.x)
        .await;
    let page = stage.source().fetch_page(None).await;
    let requests = stage.requests().await;
    stage.test.cleanup().await.expect("cleanup");
    page.expect("the new token is accepted");
    assert_eq!(requests, 1);
}

#[tokio::test]
async fn a_refused_token_is_refreshed_once() {
    let stage = Stage::new().await;
    mount_refresh(&stage, refreshed()).await;
    Mock::given(path(LIST))
        .and(header("authorization", "Bearer access-2"))
        .respond_with(list(&[], &[], None))
        .mount(&stage.x)
        .await;
    stage.answers(ResponseTemplate::new(401)).await;
    let page = stage.source().fetch_page(None).await;
    let requests = stage.requests().await;
    stage.test.cleanup().await.expect("cleanup");
    page.expect("the new token is accepted");
    assert_eq!(requests, 2);
}

#[tokio::test]
async fn a_revoked_grant_asks_for_a_new_connection() {
    // X refuses the refresh, or it refuses the token that the refresh returned.
    let rejected = ResponseTemplate::new(400).set_body_json(json!({"error": "invalid_request"}));
    for (answer, requests) in [(rejected, 1), (refreshed(), 2)] {
        let stage = Stage::new().await;
        mount_refresh(&stage, answer).await;
        stage.answers(ResponseTemplate::new(401)).await;
        let refused = refusal(stage.source().fetch_page(None).await);
        let again = refusal(stage.source().fetch_page(None).await);
        let (sent, connection) = (stage.requests().await, stage.account_state().await);
        stage.test.cleanup().await.expect("cleanup");
        assert!(matches!(refused, BookmarkSourceError::GrantRevoked));
        assert!(matches!(again, BookmarkSourceError::GrantRevoked));
        assert_eq!(sent, requests, "a disconnected account sends nothing");
        assert_eq!(connection.as_deref(), Some("reauth_required"));
    }
}

#[tokio::test]
async fn a_failed_refresh_keeps_the_connection() {
    let client = ResponseTemplate::new(401).set_body_json(json!({"error": "unauthorized_client"}));
    for (answer, client_rejected) in [(client, true), (ResponseTemplate::new(503), false)] {
        let stage = Stage::new().await;
        mount_refresh(&stage, answer).await;
        stage.answers(ResponseTemplate::new(401)).await;
        let refused = refusal(stage.source().fetch_page(None).await);
        let connection = stage.account_state().await;
        stage.test.cleanup().await.expect("cleanup");
        assert_eq!(
            matches!(refused, BookmarkSourceError::ClientRejected),
            client_rejected,
            "{refused:?}"
        );
        assert_eq!(connection.as_deref(), Some("connected"));
    }
}

#[tokio::test]
async fn a_missing_scope_is_refused_without_a_request() {
    let stage = Stage::with_credential(&["users.read", "tweet.read"], "2026-12-24T13:00:00Z").await;
    let refused = refusal(stage.source().fetch_page(None).await);
    let requests = stage.requests().await;
    stage.test.cleanup().await.expect("cleanup");
    assert!(matches!(refused, BookmarkSourceError::PermissionRefused));
    assert_eq!(requests, 0);
}

#[tokio::test]
async fn unusable_posts_are_paid_for_and_do_not_lose_the_page() {
    let stage = Stage::new().await;
    stage
        .answers(list(
            &[
                post("5", "9"),
                // The author is not in the answer, for example because X suspended the account.
                post("6", "404"),
                json!({"id": "7", "text": "no author or time"}),
                json!({"id": 8, "text": ["an unknown shape"]}),
            ],
            &["9"],
            None,
        ))
        .await;
    let page = stage.source().fetch_page(None).await.expect("a page");
    let used = stage.used().await;
    stage.test.cleanup().await.expect("cleanup");
    let shown = format!("{page:?}");
    assert!(shown.contains("skipped: 3"), "{shown}");
    assert_eq!(used, spend(4, 14_000));
}

#[tokio::test]
async fn posts_that_only_the_errors_name_are_counted() {
    let problem = |kind: &str, id: &str| {
        json!({"resource_type": kind, "resource_id": id, "value": id, "title": "Not Found Error",
               "type": "https://api.twitter.com/2/problems/resource-not-found"})
    };
    let stage = Stage::new().await;
    stage
        .answers(ResponseTemplate::new(200).set_body_json(json!({
            "data": [post("5", "9"), post("6", "404")],
            "includes": {"users": [{"id": "9", "name": "Author", "username": "author"}]},
            "errors": [
                // The author of 6, which is counted as a post without its author.
                problem("user", "404"),
                problem("tweet", "7"),
                problem("tweet", "7"),
                problem("post", "8"),
                json!({"value": "10", "title": "Not Found Error"}),
                // 5 is in the answer, so nothing is missing.
                problem("tweet", "5"),
            ],
            "meta": {"result_count": 2}
        })))
        .await;
    let page = stage.source().fetch_page(None).await.expect("a page");
    let used = stage.used().await;
    stage.test.cleanup().await.expect("cleanup");
    let shown = format!("{page:?}");
    assert!(shown.contains("skipped: 4"), "6, 7, 8 and 10: {shown}");
    assert_eq!(
        used,
        spend(2, 12_000),
        "a post that X withheld is not billed"
    );
}

#[tokio::test]
async fn settings_without_a_working_limit_are_refused() {
    let stage = Stage::new().await;
    let free = ResourcePrices {
        post_microusd: 0,
        ..PRICES
    };
    let wide = spend(1_000, 10_000_000);
    let results = [
        stage.build(10, free, wide),
        stage.build(0, PRICES, wide),
        stage.build(101, PRICES, wide),
        stage.build(10, PRICES, spend(9, 10_000_000)),
        stage.build(10, PRICES, spend(1_000, 109_999)),
    ];
    let accepted = stage.build(10, PRICES, spend(10, 110_000)).is_ok();
    stage.test.cleanup().await.expect("cleanup");
    let [no_price, empty, large, posts, money] = results;
    assert!(matches!(
        no_price,
        Err(BookmarkSourceConfigError::PriceMissing)
    ));
    assert!(matches!(empty, Err(BookmarkSourceConfigError::PageSize)));
    assert!(matches!(large, Err(BookmarkSourceConfigError::PageSize)));
    for below in [posts, money] {
        assert!(matches!(
            below,
            Err(BookmarkSourceConfigError::LimitBelowOnePage { .. })
        ));
    }
    assert!(accepted, "a limit of exactly one page is enough");
}
