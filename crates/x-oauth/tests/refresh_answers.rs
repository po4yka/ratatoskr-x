//! What each answer of the token endpoint does to the stored credential: only a rejected grant
//! ends it, and a temporary refusal or a wrong client registration leaves it usable.

#![allow(
    clippy::expect_used,
    clippy::panic,
    reason = "assertions in a test binary"
)]

use std::sync::Arc;

use x_oauth::cipher::{Purpose, TokenCipher};
use x_oauth::clock::SystemClock;
use x_oauth::error::FlowError;
use x_oauth::payload::CredentialPayload;
use x_oauth::service::ConnectionService;
use x_oauth::token_client::TokenClient;
use x_persistence::credentials::{self, NewCredential};
use x_persistence::test_support::TestDatabase;

/// What is stored after one refresh against a scripted answer.
struct Observed {
    result: Result<(), FlowError>,
    credential_status: String,
    account_state: Option<String>,
    payload: CredentialPayload,
    superseded_refresh_hash: Option<String>,
}

async fn refresh_against(status: u16, body: &str) -> Observed {
    let test = TestDatabase::create().await.expect("a disposable database");
    let server = wiremock::MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .respond_with(wiremock::ResponseTemplate::new(status).set_body_string(body))
        .mount(&server)
        .await;
    let cipher = TokenCipher::new(&[43u8; 32]).expect("a valid test key");
    let mut oauth = x_core::config::XConfig::default().oauth;
    oauth.token_url = format!("{}/2/oauth2/token", server.uri());
    oauth.client_id = Some("test-client-id".to_owned());
    oauth.client_secret = Some("test-client-secret".to_owned());
    let account = test
        .seed_account_with_state("1001", "connected")
        .await
        .expect("the account seeds");
    let stored = CredentialPayload {
        access_token: "stored-access".to_owned(),
        refresh_token: "stored-refresh".to_owned(),
    };
    credentials::insert_with_status(
        &test.database,
        &NewCredential {
            account_id: account,
            encrypted_payload: &cipher.seal(account, Purpose::Credential, &stored.encode()),
            granted_scopes: &["bookmark.read".to_owned()],
            expires_at: None,
        },
        "active",
    )
    .await
    .expect("the credential seeds");

    let result = ConnectionService::new(
        test.database.clone(),
        cipher.clone(),
        TokenClient::new(&oauth).expect("an HTTP client"),
        Arc::new(SystemClock),
        oauth,
    )
    .refresh(account, None)
    .await;

    let row = credentials::latest_for_account(&test.database, account)
        .await
        .expect("the credential is readable")
        .expect("the credential is kept");
    let account_state = credentials::account_state(&test.database, account)
        .await
        .expect("the account is readable");
    test.cleanup().await.expect("cleanup drops the database");
    let opened = cipher
        .open(account, Purpose::Credential, &row.encrypted_payload)
        .expect("the envelope opens");
    Observed {
        result,
        credential_status: row.status,
        account_state,
        payload: CredentialPayload::decode(&opened).expect("the payload decodes"),
        superseded_refresh_hash: row.superseded_refresh_hash,
    }
}

#[tokio::test]
async fn a_temporary_refusal_keeps_the_credential() {
    for (status, body) in [
        (429, r#"{"title":"Too Many Requests"}"#),
        (408, ""),
        (500, "<html>error</html>"),
        (503, r#"{"error":"temporarily_unavailable"}"#),
        // A gateway in front of the provider says nothing about the grant.
        (403, "<html>blocked</html>"),
    ] {
        let seen = refresh_against(status, body).await;
        assert!(
            matches!(seen.result, Err(FlowError::TemporarilyUnavailable)),
            "{status}: {:?}",
            seen.result
        );
        assert_eq!(seen.credential_status, "active", "{status}");
        assert_eq!(seen.account_state.as_deref(), Some("connected"), "{status}");
        assert_eq!(seen.payload.refresh_token, "stored-refresh", "{status}");
    }
}

#[tokio::test]
async fn a_refused_client_registration_keeps_the_credential() {
    for error in ["invalid_client", "unauthorized_client"] {
        let seen = refresh_against(401, &format!(r#"{{"error":"{error}"}}"#)).await;
        assert!(
            matches!(seen.result, Err(FlowError::ClientRejected)),
            "{error}: {:?}",
            seen.result
        );
        assert_eq!(seen.credential_status, "active");
        assert_eq!(seen.account_state.as_deref(), Some("connected"));
    }
}

#[tokio::test]
async fn a_rejected_grant_ends_the_credential() {
    // X answers a refresh token that it does not know with `invalid_request`.
    for error in ["invalid_grant", "invalid_request"] {
        let seen = refresh_against(400, &format!(r#"{{"error":"{error}"}}"#)).await;
        assert!(
            matches!(seen.result, Err(FlowError::UpstreamInvalidation)),
            "{error}: {:?}",
            seen.result
        );
        assert_eq!(seen.credential_status, "expired");
        assert_eq!(seen.account_state.as_deref(), Some("reauth_required"));
    }
}

#[tokio::test]
async fn an_answer_without_a_refresh_token_keeps_the_current_one() {
    let seen = refresh_against(200, r#"{"access_token":"new-access","expires_in":7200}"#).await;
    seen.result.expect("the refresh succeeds");
    assert_eq!(seen.payload.access_token, "new-access");
    assert_eq!(seen.payload.refresh_token, "stored-refresh");
    assert_eq!(
        seen.superseded_refresh_hash, None,
        "a token that is still in use is not retired"
    );
}
