//! The read routes that Edge proxies under `/v1/x`, and the capability document beside them.
//!
//! The examples in `docs/examples/read-routes/` are compared with what the real handlers answer.
//! Set `RATATOSKR_X_UPDATE_EXAMPLES=1` to write them again after a deliberate change.

#![allow(
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    reason = "assertions in a test binary"
)]

use std::collections::BTreeSet;
use std::path::PathBuf;

use axum::body::{Body, to_bytes};
use axum::http::header::CACHE_CONTROL;
use axum::http::{Request, StatusCode};
use ratatoskr_error_contracts::ErrorEnvelope;
use ratatoskr_x::read_api::product_router;
use serde_json::{Value, json};
use tower::ServiceExt as _;
use uuid::Uuid;
use x_persistence::test_support::TestDatabase;

const OWNER: Uuid = Uuid::from_u128(0x018f_1a2b_3c4d_7e6f_8a9b_0c1d_2e3f_4a5b);
const OTHER: Uuid = Uuid::from_u128(0x018f_1a2b_3c4d_7e6f_8a9b_0c1d_2e3f_4a6c);
const CAPTURED: Uuid = Uuid::from_u128(0x0199_1000_0000_7000_8000_0000_0000_00c1);
const BOOKMARKED: Uuid = Uuid::from_u128(0x0199_1000_0000_7000_8000_0000_0000_00b1);
const POSTS: &str = "/v1/x/posts";

/// One disposable archive behind the real router.
struct Archive {
    test: TestDatabase,
}

impl Archive {
    async fn new() -> Self {
        let test = TestDatabase::create()
            .await
            .expect("the test database is created");
        Self { test }
    }

    async fn execute(&self, statement: &'static str) {
        sqlx::raw_sql(statement)
            .execute(self.test.database.pool())
            .await
            .expect("the synthetic rows are stored");
    }

    /// A captured post with a text of the browser, sent at `minute` past 06:00 and stored now.
    async fn capture(
        &self,
        owner: Uuid,
        source: Uuid,
        post: &str,
        minute: u32,
        text: Option<&str>,
    ) {
        let at = format!("2026-08-17T06:{minute:02}:00Z");
        sqlx::query(
            "insert into x_archive.explicit_sources (social_source_id, owner, provider_post_id, \
               acquisition, author_username, text, text_origin, text_issued_at, captured_at, \
               first_issued_at) \
             values ($1, $2, $3, case when $4::text is null then 'sent_link' \
               else 'browser_extension' end, 'fixture_author', $4, \
               case when $4 is not null then 'browser_extension' end, \
               case when $4 is not null then $5::timestamptz end, $5::timestamptz, $5::timestamptz)",
        )
        .bind(source)
        .bind(owner)
        .bind(post)
        .bind(text)
        .bind(at)
        .execute(self.test.database.pool())
        .await
        .expect("the captured post is stored");
    }

    /// A bookmarked post with the snapshot that was published for `owner`. Another account changed
    /// the shared row of the post after this owner saw it.
    async fn bookmark(&self, owner: Uuid, source: Uuid, post: &str) {
        let snapshot = json!({
            "external_post_id": post,
            "author": {"external_author_id": "77", "handle": "fixture_author"},
            "published_at": "2026-08-15T09:30:00Z",
            "text": "A bookmarked post.",
            "upstream_availability": "available",
        });
        sqlx::query(
            "with author as ( \
               insert into x_archive.users (provider_id, username, parser_version) \
               values ('77', 'renamed', 1) returning id \
             ), account as ( \
               insert into x_archive.accounts (internal_user_id, provider_user_id) \
               values ($1, 'provider-account') returning id \
             ), post as ( \
               insert into x_archive.posts (provider_id, author_user_id, text, parser_version) \
               select $3, id, 'A text of another account.', 1 from author returning id \
             ), bookmark as ( \
               insert into x_archive.bookmarks (account_id, post_id, first_observed_saved_at, \
                 last_observed_saved_at) \
               select account.id, post.id, '2026-08-17T06:30:05Z', '2026-08-18T06:30:05Z' \
                 from account, post \
             ) \
             insert into x_archive.social_sources (account_id, post_id, social_source_id, \
               current_content_digest, acquisition, saved_authority, captured_at, collected_at, \
               snapshot) \
             select account.id, post.id, $2, '{}', 'official_api', 'authoritative_platform_state', \
               '2026-08-17T06:30:05Z', '2026-08-17T06:30:00Z', $4::jsonb from account, post",
        )
        .bind(owner)
        .bind(source)
        .bind(post)
        .bind(snapshot.to_string())
        .execute(self.test.database.pool())
        .await
        .expect("the bookmarked post is stored");
    }

    async fn request(&self, request: Request<Body>) -> (StatusCode, Value) {
        let response = product_router(self.test.database.clone(), false)
            .oneshot(request)
            .await
            .expect("the router answers");
        assert_eq!(
            response.headers().get(CACHE_CONTROL).map(AsRef::as_ref),
            Some(b"no-store".as_slice()),
            "every answer is no-store"
        );
        let status = response.status();
        let body = to_bytes(response.into_body(), 1 << 20)
            .await
            .expect("the body arrives");
        (
            status,
            serde_json::from_slice(&body).expect("the body is JSON"),
        )
    }

    async fn get(&self, owner: Uuid, uri: &str) -> (StatusCode, Value) {
        self.request(
            Request::get(uri)
                .header("x-ratatoskr-user-id", owner.to_string())
                .body(Body::empty())
                .expect("the request builds"),
        )
        .await
    }

    async fn items(&self, owner: Uuid, uri: &str) -> Vec<Value> {
        let (status, body) = self.get(owner, uri).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body["items"].as_array().expect("a list").clone()
    }

    async fn cleanup(self) {
        self.test
            .cleanup()
            .await
            .expect("the test database is dropped");
    }
}

fn refused(answer: &(StatusCode, Value), status: StatusCode, code: &str) {
    let envelope: ErrorEnvelope =
        serde_json::from_value(answer.1.clone()).expect("a contract error envelope");
    assert_eq!(
        (answer.0, envelope.code.to_string()),
        (status, code.to_owned())
    );
    assert_eq!(
        envelope.retryable,
        status == StatusCode::SERVICE_UNAVAILABLE
    );
}

#[allow(
    clippy::disallowed_methods,
    reason = "a switch of the test and not of the service"
)]
fn matches_example(name: &str, answer: &Value) {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../docs/examples/read-routes")
        .join(name);
    let rendered = serde_json::to_string_pretty(answer).expect("the answer renders") + "\n";
    if std::env::var_os("RATATOSKR_X_UPDATE_EXAMPLES").is_some() {
        std::fs::create_dir_all(path.parent().expect("a directory")).expect("the directory exists");
        std::fs::write(&path, &rendered).expect("the example is written");
    }
    let stored = std::fs::read_to_string(&path).expect("the example exists");
    assert_eq!(stored, rendered, "{name} differs from the handler");
}

/// The owner has a bookmarked post, a captured post with a text and a link without one.
async fn library() -> Archive {
    let archive = Archive::new().await;
    archive
        .bookmark(OWNER, BOOKMARKED, "1957000000000000101")
        .await;
    archive
        .capture(
            OWNER,
            CAPTURED,
            "1957000000000000102",
            45,
            Some("A captured post."),
        )
        .await;
    archive
        .capture(
            OWNER,
            Uuid::from_u128(0xc2),
            "1957000000000000103",
            10,
            None,
        )
        .await;
    archive
}

#[tokio::test]
async fn the_list_and_one_post_match_the_examples() {
    let archive = library().await;
    let (status, list) = archive.get(OWNER, POSTS).await;
    assert_eq!(status, StatusCode::OK);
    matches_example("posts.json", &list);
    let (status, post) = archive.get(OWNER, &format!("{POSTS}/{BOOKMARKED}")).await;
    assert_eq!(status, StatusCode::OK);
    matches_example("post.json", &post);
    // What the examples have to show, whoever wrote them.
    let sources: Vec<_> = list["items"].as_array().expect("a list").iter().collect();
    assert_eq!(sources[0]["source_id"], json!(CAPTURED));
    assert_eq!(sources[0]["bookmark"], Value::Null);
    assert_eq!(sources[1]["source_id"], json!(BOOKMARKED));
    assert_eq!(sources[2]["excerpt"], Value::Null);
    assert_eq!(sources[2]["availability"]["state"], "unknown");
    assert_eq!(post["text"], "A bookmarked post.");
    archive.cleanup().await;
}

#[tokio::test]
async fn a_post_of_another_user_is_as_absent_as_a_missing_one() {
    let archive = library().await;
    assert_eq!(archive.items(OTHER, POSTS).await, Vec::<Value>::new());
    for source in [CAPTURED, BOOKMARKED, Uuid::from_u128(1)] {
        let answer = archive.get(OTHER, &format!("{POSTS}/{source}")).await;
        refused(&answer, StatusCode::NOT_FOUND, "x.post.not_found");
    }
    archive.cleanup().await;
}

#[tokio::test]
async fn a_walk_meets_each_post_once() {
    let archive = Archive::new().await;
    for number in 0..7_u32 {
        // Three pairs share an instant, and the newer post comes first.
        archive
            .capture(
                OWNER,
                Uuid::from_u128(u128::from(number) + 1),
                &format!("{}", 98 + number),
                number / 2,
                Some("text"),
            )
            .await;
    }
    let mut seen = Vec::new();
    let mut uri = format!("{POSTS}?limit=2");
    loop {
        let (status, page) = archive.get(OWNER, &uri).await;
        assert_eq!(status, StatusCode::OK, "{page}");
        for item in page["items"].as_array().expect("a list") {
            seen.push(item["permalink"].as_str().expect("an address").to_owned());
        }
        let Some(cursor) = page["next_cursor"].as_str() else {
            break;
        };
        uri = format!("{POSTS}?limit=2&cursor={cursor}");
    }
    let expected: Vec<_> = (98..105)
        .rev()
        .map(|post| format!("https://x.com/fixture_author/status/{post}"))
        .collect();
    assert_eq!(seen, expected);
    archive.cleanup().await;
}

#[tokio::test]
async fn an_excerpt_is_short_and_one_post_is_whole() {
    let archive = Archive::new().await;
    let text = "ж".repeat(300);
    archive.capture(OWNER, CAPTURED, "7", 0, Some(&text)).await;
    let items = archive.items(OWNER, POSTS).await;
    assert_eq!(items[0]["excerpt"], json!("ж".repeat(280)));
    assert!(items[0].get("text").is_none());
    let (_, post) = archive.get(OWNER, &format!("{POSTS}/{CAPTURED}")).await;
    assert_eq!(post["text"], json!(text));
    assert!(post.get("excerpt").is_none());
    archive.cleanup().await;
}

#[tokio::test]
async fn a_removed_bookmark_stays_and_a_removed_source_goes() {
    let archive = library().await;
    archive
        .execute("update x_archive.bookmarks set observed_removed_at = '2026-08-19T00:00:00Z'")
        .await;
    let uri = format!("{POSTS}/{BOOKMARKED}");
    let (_, post) = archive.get(OWNER, &uri).await;
    assert_eq!(
        post["bookmark"]["observed_removed_at"],
        "2026-08-19T00:00:00Z"
    );
    archive
        .execute(
            "update x_archive.social_sources set removed_at = now(), snapshot = null, \
             removal_reason = 'retention_policy'",
        )
        .await;
    refused(
        &archive.get(OWNER, &uri).await,
        StatusCode::NOT_FOUND,
        "x.post.not_found",
    );
    assert_eq!(archive.items(OWNER, POSTS).await.len(), 2);
    archive.cleanup().await;
}

#[tokio::test]
async fn a_request_outside_its_rule_is_refused() {
    let archive = library().await;
    let (_, page) = archive.get(OWNER, &format!("{POSTS}?limit=1")).await;
    let cursor = page["next_cursor"].as_str().expect("a cursor").to_owned();
    for query in [
        "limit=0".to_owned(),
        "limit=101".to_owned(),
        "limit=+5".to_owned(),
        "limit=1&limit=2".to_owned(),
        "cursor=nothing".to_owned(),
        format!("cursor={}", cursor.to_uppercase()),
        format!("cursor={cursor}&cursor={cursor}"),
        "owner=1".to_owned(),
    ] {
        let answer = archive.get(OWNER, &format!("{POSTS}?{query}")).await;
        refused(&answer, StatusCode::BAD_REQUEST, "x.request.invalid");
    }
    for uri in [
        format!("{POSTS}/not-an-id"),
        format!("{POSTS}/{CAPTURED}?limit=1"),
    ] {
        let answer = archive.get(OWNER, &uri).await;
        refused(&answer, StatusCode::BAD_REQUEST, "x.request.invalid");
    }
    refused(
        &archive.get(OWNER, "/v1/x/accounts").await,
        StatusCode::NOT_FOUND,
        "x.route.not_found",
    );
    let post = Request::post(POSTS).body(Body::empty()).expect("a request");
    refused(
        &archive.request(post).await,
        StatusCode::METHOD_NOT_ALLOWED,
        "x.request.method_not_allowed",
    );
    archive.cleanup().await;
}

#[tokio::test]
async fn a_request_names_its_user_exactly_once() {
    let archive = library().await;
    let owner = OWNER.to_string();
    for users in [vec![], vec!["somebody"], vec![&*owner, &*owner]] {
        let mut request = Request::get(POSTS);
        for user in users {
            request = request.header("x-ratatoskr-user-id", user);
        }
        let request = request.body(Body::empty()).expect("a request");
        refused(
            &archive.request(request).await,
            StatusCode::UNAUTHORIZED,
            "x.request.unauthenticated",
        );
    }
    archive.cleanup().await;
}

#[tokio::test]
async fn a_database_failure_is_retryable_and_says_nothing_of_the_database() {
    let archive = library().await;
    archive.test.database.pool().close().await;
    let answer = archive.get(OWNER, POSTS).await;
    refused(
        &answer,
        StatusCode::SERVICE_UNAVAILABLE,
        "x.archive.unavailable",
    );
    assert_eq!(answer.1["message"], "The archive cannot answer now.");
    archive.cleanup().await;
}

#[tokio::test]
async fn the_capability_document_says_whether_a_link_can_be_read() {
    let archive = Archive::new().await;
    let mut documents = Vec::new();
    for reads_links in [false, true] {
        let response = product_router(archive.test.database.clone(), reads_links)
            .oneshot(
                Request::get("/v1/capabilities")
                    .body(Body::empty())
                    .expect("a request"),
            )
            .await
            .expect("the router answers");
        assert_eq!(response.status(), StatusCode::OK);
        let body = to_bytes(response.into_body(), 1 << 16)
            .await
            .expect("a body");
        documents.push(serde_json::from_slice::<Value>(&body).expect("JSON"));
    }
    assert_eq!(
        documents,
        [
            json!({"service": "x", "capabilities": ["posts.read", "capture.text"]}),
            json!({"service": "x", "capabilities": ["posts.read", "capture.text", "capture.link"]}),
        ]
    );
    let names: BTreeSet<_> = documents[1]["capabilities"]
        .as_array()
        .expect("a list")
        .iter()
        .map(Value::to_string)
        .collect();
    assert_eq!(names.len(), 3);
    archive.cleanup().await;
}
