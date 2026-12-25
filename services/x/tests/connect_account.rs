//! `ratatoskr-x-bookmarks connect` and `disconnect` through the real binary, against a stub of X.
//!
//! The test plays the owner: it reads the printed address and answers with the address that a
//! browser would show after the consent.

#![allow(
    clippy::expect_used,
    clippy::panic,
    reason = "assertions in a test binary"
)]

use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::process::{Command, Stdio};

use serde_json::json;
use wiremock::matchers::{body_string_contains, header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};
use x_core::config::SecretKey;
use x_oauth::cipher::{Purpose, TokenCipher};
use x_oauth::payload::CredentialPayload;
use x_persistence::test_support::TestDatabase;

const KEY: &str = "Ly8vLy8vLy8vLy8vLy8vLy8vLy8vLy8vLy8vLy8vLy8";
const REDIRECT: &str = "http://127.0.0.1:8917/callback";
const CODE: &str = "synthetic-authorization-code";
const SCOPES: &str = "users.read tweet.read bookmark.read offline.access";
const OWNER: uuid::Uuid = uuid::Uuid::from_u128(0x0a11_ce00);
const STRANGER: uuid::Uuid = uuid::Uuid::from_u128(0x0b0b);

/// Turns the state of the printed address into the line that the owner pastes.
type Reply = fn(&str) -> String;

struct Stage {
    test: TestDatabase,
    x: MockServer,
}

/// What one run of the command printed, and how it ended.
struct Ended {
    code: Option<i32>,
    output: String,
}

impl Stage {
    async fn new() -> Self {
        Self {
            test: TestDatabase::create().await.expect("a disposable database"),
            x: MockServer::start().await,
        }
    }

    /// X grants `scopes` for the next code, and `provider_user` is signed in. The round names the
    /// tokens, so a test can tell the grants apart.
    async fn grants(&self, round: &str, scopes: &str, provider_user: &str) {
        self.x.reset().await;
        Mock::given(method("POST"))
            .and(path("/2/oauth2/token"))
            .and(body_string_contains("grant_type=authorization_code"))
            .and(body_string_contains(format!("code={CODE}")))
            .and(body_string_contains(
                "redirect_uri=http%3A%2F%2F127.0.0.1%3A8917%2Fcallback",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "token_type": "bearer", "expires_in": 7200, "scope": scopes,
                "access_token": format!("synthetic-access-{round}"),
                "refresh_token": format!("synthetic-refresh-{round}")
            })))
            .mount(&self.x)
            .await;
        Mock::given(method("GET"))
            .and(path("/2/users/me"))
            .and(header(
                "authorization",
                format!("Bearer synthetic-access-{round}").as_str(),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(
                json!({"data": {"id": provider_user, "name": "Owner", "username": "owner"}}),
            ))
            .mount(&self.x)
            .await;
    }

    /// Runs `connect` for `user`. `reply` turns the state of the printed address into the line that
    /// the owner pastes.
    fn connect(&self, user: uuid::Uuid, reply: impl FnOnce(&str) -> String) -> Ended {
        self.run("connect", user, reply)
    }

    fn run(&self, command: &str, user: uuid::Uuid, reply: impl FnOnce(&str) -> String) -> Ended {
        let base = TestDatabase::admin_url();
        let (base, _) = base.rsplit_once('/').expect("the url has a database");
        let mut child = Command::new(env!("CARGO_BIN_EXE_ratatoskr-x-bookmarks"))
            .args([command, &user.to_string()])
            .env(
                "RATATOSKR__DATABASE__URL",
                format!("{base}/{}", self.test.name()),
            )
            .env("RATATOSKR__OAUTH__CLIENT_ID", "client")
            .env("RATATOSKR__OAUTH__CLIENT_SECRET", "synthetic-secret")
            .env("RATATOSKR__OAUTH__REDIRECT_URI", REDIRECT)
            .env(
                "RATATOSKR__OAUTH__TOKEN_URL",
                format!("{}/2/oauth2/token", self.x.uri()),
            )
            .env(
                "RATATOSKR__OAUTH__REVOCATION_URL",
                format!("{}/2/oauth2/revoke", self.x.uri()),
            )
            .env("RATATOSKR__SECURITY__TOKEN_ENCRYPTION_KEY", KEY)
            .env("NO_PROXY", "127.0.0.1")
            .env("RUST_LOG", "trace")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("the binary launches");
        let mut stdout = BufReader::new(child.stdout.take().expect("a pipe"));
        let mut output = String::new();
        let state = loop {
            let mut line = String::new();
            if stdout.read_line(&mut line).expect("readable output") == 0 {
                break None;
            }
            output.push_str(&line);
            if line.contains("/i/oauth2/authorize?") {
                break Some(authorize_state(line.trim()));
            }
        };
        let mut stdin = child.stdin.take().expect("a pipe");
        if let Some(state) = state {
            writeln!(stdin, "{}", reply(&state)).expect("the reply is written");
        }
        drop(stdin);
        stdout.read_to_string(&mut output).expect("readable output");
        let ended = child.wait_with_output().expect("the process ends");
        output.push_str(&String::from_utf8_lossy(&ended.stderr));
        for secret in [
            CODE,
            "synthetic-secret",
            "synthetic-access",
            "synthetic-refresh",
            "code_verifier",
        ] {
            assert!(!output.contains(secret), "{secret} is printed: {output}");
        }
        Ended {
            code: ended.status.code(),
            output,
        }
    }

    /// Owner, provider user and state of each account.
    async fn accounts(&self) -> Vec<(uuid::Uuid, String, String)> {
        sqlx::query_as(
            "select internal_user_id, provider_user_id, state from x_archive.accounts \
             order by provider_user_id",
        )
        .fetch_all(self.test.database.pool())
        .await
        .expect("the accounts are readable")
    }

    /// The access token of the one active credential, and how many others still hold tokens.
    async fn credentials(&self) -> (String, i64) {
        let (account, sealed): (uuid::Uuid, Vec<u8>) = sqlx::query_as(
            "select account_id, encrypted_payload from x_archive.credentials \
             where status = 'active'",
        )
        .fetch_one(self.test.database.pool())
        .await
        .expect("exactly one active credential");
        let opened = TokenCipher::from_secret_key(&SecretKey::from(KEY))
            .expect("a test key")
            .open(account, Purpose::Credential, &sealed)
            .expect("the envelope is bound to the account");
        let others = sqlx::query_scalar(
            "select count(*) from x_archive.credentials \
             where status <> 'active' and encrypted_payload <> ''::bytea",
        )
        .fetch_one(self.test.database.pool())
        .await
        .expect("the credentials are readable");
        let payload = CredentialPayload::decode(&opened).expect("a token pair");
        (payload.access_token, others)
    }

    async fn requests(&self) -> usize {
        self.x
            .received_requests()
            .await
            .expect("recording is on")
            .len()
    }
}

/// Checks the printed address and returns its state.
fn authorize_state(address: &str) -> String {
    let address = reqwest::Url::parse(address).expect("one address on its own line");
    let query = |name: &str| {
        address
            .query_pairs()
            .find(|(key, _)| key == name)
            .map_or_default(|(_, value)| value.into_owned())
    };
    assert_eq!(query("scope"), SCOPES);
    assert_eq!(query("redirect_uri"), REDIRECT);
    assert_eq!(query("code_challenge_method"), "S256");
    query("state")
}

fn accepted(state: &str) -> String {
    format!("{REDIRECT}?state={state}&code={CODE}")
}

#[tokio::test(flavor = "multi_thread")]
async fn the_owner_connects_and_connects_again() {
    let stage = Stage::new().await;
    stage.grants("first", SCOPES, "1001").await;
    let first = stage.connect(OWNER, accepted);
    let after_first = (stage.accounts().await, stage.credentials().await);
    sqlx::query(
        "update x_archive.accounts set state = 'reauth_required', sync_block = 'connection'",
    )
    .execute(stage.test.database.pool())
    .await
    .expect("the account changes");
    // The first grant was extended with the permission to change bookmarks.
    sqlx::query(
        "insert into x_archive.bookmark_write_authorizations \
         (account_id, oauth_intent_id, granted_scopes, status, authorized_at) \
         select account.id, intent.id, array['bookmark.write'], 'active', now() \
         from x_archive.accounts account, x_archive.oauth_intents intent",
    )
    .execute(stage.test.database.pool())
    .await
    .expect("the write authorization seeds");
    stage.grants("second", SCOPES, "1001").await;
    let second = stage.connect(OWNER, accepted);
    let after_second = (stage.accounts().await, stage.credentials().await);
    let write_authority: Vec<String> =
        sqlx::query_scalar("select status from x_archive.bookmark_write_authorizations")
            .fetch_all(stage.test.database.pool())
            .await
            .expect("the write authorization is readable");
    let block: Option<String> = sqlx::query_scalar("select sync_block from x_archive.accounts")
        .fetch_one(stage.test.database.pool())
        .await
        .expect("one account");
    stage.test.cleanup().await.expect("cleanup");

    let connected = vec![(OWNER, "1001".to_owned(), "connected".to_owned())];
    assert_eq!(first.code, Some(0), "{}", first.output);
    assert!(first.output.contains("30 seconds"), "{}", first.output);
    assert_eq!(
        after_first,
        (connected.clone(), ("synthetic-access-first".to_owned(), 0))
    );
    assert_eq!(second.code, Some(0), "{}", second.output);
    assert_eq!(
        after_second,
        (connected, ("synthetic-access-second".to_owned(), 0)),
        "one account, and the tokens of the first grant are erased"
    );
    assert_eq!(write_authority, ["revoked"], "the new grant is read-only");
    assert_eq!(block, None, "the user is told of the next lost connection");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_owner_disconnects_and_connects_again() {
    let stage = Stage::new().await;
    let unknown = stage.run("disconnect", OWNER, |_| String::new());
    stage.grants("first", SCOPES, "1001").await;
    stage.connect(OWNER, accepted);
    // No answer of the stub matches the revocation, so X does not confirm it.
    let refused = stage.run("disconnect", OWNER, |_| String::new());
    let after_refused = stage.accounts().await;
    stage.grants("second", SCOPES, "1001").await;
    stage.connect(OWNER, accepted);
    Mock::given(method("POST"))
        .and(path("/2/oauth2/revoke"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"revoked": true})))
        .expect(2)
        .mount(&stage.x)
        .await;
    let confirmed = stage.run("disconnect", OWNER, |_| String::new());
    let held: i64 = sqlx::query_scalar(
        "select count(*) from x_archive.credentials where encrypted_payload <> ''::bytea",
    )
    .fetch_one(stage.test.database.pool())
    .await
    .expect("the credentials are readable");
    let after_confirmed = stage.accounts().await;
    stage.test.cleanup().await.expect("cleanup");

    let revoked = vec![(OWNER, "1001".to_owned(), "revoked".to_owned())];
    assert_eq!(unknown.code, Some(0), "{}", unknown.output);
    assert!(
        unknown.output.contains("no X account"),
        "{}",
        unknown.output
    );
    assert_eq!(refused.code, Some(0), "{}", refused.output);
    assert!(
        refused.output.contains("x.com/settings/connected_apps"),
        "{}",
        refused.output
    );
    assert_eq!(after_refused, revoked);
    assert_eq!(confirmed.code, Some(0), "{}", confirmed.output);
    assert!(
        confirmed.output.contains("revoked at X"),
        "{}",
        confirmed.output
    );
    assert_eq!((held, after_confirmed), (0, revoked));
}

#[tokio::test(flavor = "multi_thread")]
async fn another_x_user_or_another_owner_changes_nothing() {
    let stage = Stage::new().await;
    stage.grants("first", SCOPES, "1001").await;
    stage.connect(OWNER, accepted);
    stage.grants("other-x-user", SCOPES, "2002").await;
    let other_x_user = stage.connect(OWNER, accepted);
    stage.grants("other-owner", SCOPES, "1001").await;
    let other_owner = stage.connect(STRANGER, accepted);
    let after = (stage.accounts().await, stage.credentials().await);
    stage.test.cleanup().await.expect("cleanup");

    assert_eq!(other_x_user.code, Some(77), "{}", other_x_user.output);
    assert_eq!(other_owner.code, Some(77), "{}", other_owner.output);
    assert_eq!(
        after,
        (
            vec![(OWNER, "1001".to_owned(), "connected".to_owned())],
            ("synthetic-access-first".to_owned(), 0)
        )
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_smaller_grant_connects_nothing_and_names_the_scope() {
    let stage = Stage::new().await;
    stage
        .grants("small", "users.read tweet.read offline.access", "1001")
        .await;
    let ended = stage.connect(OWNER, accepted);
    let accounts = stage.accounts().await;
    stage.test.cleanup().await.expect("cleanup");
    assert_eq!(ended.code, Some(77), "{}", ended.output);
    assert!(ended.output.contains("bookmark.read"), "{}", ended.output);
    assert_eq!(accounts, []);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_wrong_answer_of_the_browser_sends_nothing_to_x() {
    let stage = Stage::new().await;
    stage.grants("unused", SCOPES, "1001").await;
    let replies: [(Reply, i32); 6] = [
        (|_| accepted("another-state"), 75),
        (|state| format!("{REDIRECT}?state={state}"), 75),
        (
            |state| format!("https://x.example/callback?state={state}&code={CODE}"),
            75,
        ),
        (
            |state| format!("{REDIRECT}?state={state}&code={CODE}&code=b"),
            75,
        ),
        (|_| String::new(), 75),
        (
            |state| format!("{REDIRECT}?state={state}&error=access_denied"),
            77,
        ),
    ];
    let ended: Vec<_> = replies
        .into_iter()
        .map(|(reply, code)| (stage.connect(OWNER, reply), code))
        .collect();
    let requests = stage.requests().await;
    let accounts = stage.accounts().await;
    stage.test.cleanup().await.expect("cleanup");
    for (ended, code) in ended {
        assert_eq!(ended.code, Some(code), "{}", ended.output);
    }
    assert_eq!(requests, 0);
    assert_eq!(accounts, []);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_code_that_x_rejects_can_be_tried_again() {
    let stage = Stage::new().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(400).set_body_json(json!({
            "error": "invalid_request", "error_description": "synthetic"
        })))
        .mount(&stage.x)
        .await;
    let late = stage.connect(OWNER, accepted);
    stage.grants("retry", SCOPES, "1001").await;
    let again = stage.connect(OWNER, accepted);
    stage.test.cleanup().await.expect("cleanup");
    assert_eq!(late.code, Some(75), "{}", late.output);
    assert!(
        late.output.contains("authorization code"),
        "{}",
        late.output
    );
    assert_eq!(again.code, Some(0), "{}", again.output);
}

#[test]
fn a_missing_key_or_a_wrong_command_line_never_asks_for_consent() {
    let run = |arguments: &[&str]| {
        let output = Command::new(env!("CARGO_BIN_EXE_ratatoskr-x-bookmarks"))
            .args(arguments)
            .stdin(Stdio::null())
            .output()
            .expect("the binary runs");
        (
            output.status.code(),
            String::from_utf8_lossy(&output.stderr).into_owned(),
        )
    };
    let owner = OWNER.to_string();
    let (code, stderr) = run(&["connect", &owner]);
    assert_eq!(code, Some(78), "{stderr}");
    for key in [
        "oauth.client_id",
        "oauth.client_secret",
        "oauth.redirect_uri",
        "security.token_encryption_key",
    ] {
        assert!(stderr.contains(key), "{key}: {stderr}");
    }
    let pasted = format!("{REDIRECT}?code={CODE}");
    for wrong in [
        vec!["connect"],
        vec!["connect", "someone"],
        vec!["disconnect"],
        vec!["connect", &owner, &pasted],
        vec!["connect", &pasted],
    ] {
        let (code, stderr) = run(&wrong);
        assert_eq!(code, Some(64), "{wrong:?}");
        assert!(!stderr.contains(CODE), "{stderr}");
    }
}
