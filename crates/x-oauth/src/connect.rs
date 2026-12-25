//! The read connection from the consent address to the stored credential.

use x_persistence::credentials;
use x_persistence::oauth_intents::{self, NewIntent};
use x_persistence::read_connections;

use crate::callback::{AcceptedCallback, CallbackResolution, resolve_callback, state_digest};
use crate::cipher::Purpose;
use crate::error::FlowError;
use crate::intent::{AuthorizationIntent, IntentPurpose, authorization_url};
use crate::payload::CredentialPayload;
use crate::pkce;
use crate::scope;
use crate::service::{ConnectionService, observed_grant};

/// The code and the state of the address that the browser was redirected to.
pub struct RedirectedAddress {
    code: String,
    state: String,
}

impl std::fmt::Debug for RedirectedAddress {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("RedirectedAddress([redacted])")
    }
}

impl RedirectedAddress {
    /// Reads one pasted address and checks that it is the configured redirect address.
    ///
    /// # Errors
    /// [`FlowError::ConsentRefused`] when the address carries an error of X, and
    /// [`FlowError::UnusableCallback`] when it is another address or does not hold exactly one code
    /// and one state.
    pub fn parse(redirect_uri: &str, pasted: &str) -> Result<Self, FlowError> {
        let unusable = |_| FlowError::UnusableCallback;
        let expected = reqwest::Url::parse(redirect_uri).map_err(|_| FlowError::Configuration)?;
        let address = reqwest::Url::parse(pasted.trim()).map_err(unusable)?;
        if address.origin() != expected.origin() || address.path() != expected.path() {
            return Err(FlowError::UnusableCallback);
        }
        let only = |name: &str| {
            let mut values = address.query_pairs().filter(|(key, _)| key == name);
            match (values.next(), values.next()) {
                (Some((_, value)), None) if !value.is_empty() => Some(value.into_owned()),
                _ => None,
            }
        };
        if only("error").is_some() {
            return Err(FlowError::ConsentRefused);
        }
        match (only("code"), only("state")) {
            (Some(code), Some(state)) => Ok(Self { code, state }),
            _ => Err(FlowError::UnusableCallback),
        }
    }
}

impl ConnectionService {
    /// Stores a new read intent of `internal_user_id` and returns the address where X asks for the
    /// consent.
    ///
    /// # Errors
    /// When the client or the redirect address is not configured, or when the intent cannot be
    /// stored.
    pub async fn begin_read_connection(
        &self,
        internal_user_id: uuid::Uuid,
    ) -> Result<String, FlowError> {
        let intent = AuthorizationIntent::issue();
        let address = authorization_url(&self.oauth, &intent, IntentPurpose::ReadConnection)?;
        let redirect_uri = self
            .oauth
            .redirect_uri
            .as_deref()
            .ok_or(FlowError::Configuration)?;
        let (purpose, account_id) = IntentPurpose::ReadConnection.persistence_binding();
        let now = self.clock.now();
        let lifetime = std::time::Duration::from_secs(self.oauth.intent_ttl_seconds);
        oauth_intents::insert_intent(
            &self.db,
            &NewIntent {
                internal_user_id,
                account_id,
                purpose,
                state_hash: &state_digest(&intent.state),
                code_verifier_encrypted: &self.cipher.seal(
                    internal_user_id,
                    Purpose::IntentVerifier,
                    intent.code_verifier.as_bytes(),
                ),
                nonce: &pkce::generate_state(),
                redirect_uri,
                requested_scopes: &self.oauth.read_scopes,
                created_at: now,
                expires_at: now + lifetime,
            },
        )
        .await
        .map_err(Self::persistence)?;
        Ok(address)
    }

    /// Finishes the read connection of `internal_user_id` with the address that the browser was
    /// redirected to, and returns the connected account.
    ///
    /// # Errors
    /// When the state matches no live intent of this user, and for each refusal of
    /// [`ConnectionService::exchange_code`].
    pub async fn finish_read_connection(
        &self,
        internal_user_id: uuid::Uuid,
        redirected: &RedirectedAddress,
    ) -> Result<uuid::Uuid, FlowError> {
        let resolution = resolve_callback(
            &self.db,
            &self.cipher,
            self.clock.as_ref(),
            &redirected.state,
        )
        .await?;
        let accepted = match resolution {
            CallbackResolution::Accepted(accepted) => accepted,
            CallbackResolution::Expired => return Err(FlowError::ExpiredCallbackIntent),
            CallbackResolution::Replayed => return Err(FlowError::ReplayedCallbackState),
            CallbackResolution::Unmatched => return Err(FlowError::UnknownCallbackState),
        };
        if accepted.internal_user_id != internal_user_id {
            return Err(FlowError::UnknownCallbackState);
        }
        self.exchange_code(&accepted, &redirected.code).await
    }

    /// Exchanges the code of an accepted read intent, checks the grant and the X user, and stores
    /// the encrypted credential. Returns the account, which the first connection creates.
    ///
    /// # Errors
    /// [`FlowError::Configuration`] for an intent of another purpose, [`FlowError::CodeRejected`]
    /// when X does not accept the code, [`FlowError::Downgrade`] when a requested scope is missing,
    /// [`FlowError::ProviderIdentityMismatch`] when the user has an account of another X user or the
    /// X user belongs to another user, and any transport, persistence or cipher fault.
    pub async fn exchange_code(
        &self,
        accepted: &AcceptedCallback,
        code: &str,
    ) -> Result<uuid::Uuid, FlowError> {
        if accepted.purpose != IntentPurpose::ReadConnection {
            return Err(FlowError::Configuration);
        }
        let redirect_uri = self
            .oauth
            .redirect_uri
            .as_deref()
            .filter(|uri| !uri.is_empty())
            .ok_or(FlowError::Configuration)?;
        let tokens = self
            .client
            .exchange_code(code, redirect_uri, &accepted.code_verifier)
            .await
            .map_err(|error| match error {
                FlowError::UpstreamInvalidation => FlowError::CodeRejected,
                other => other,
            })?;
        let granted = observed_grant(tokens.scope.as_deref(), &accepted.requested_scopes);
        let missing = scope::missing_scopes(&accepted.requested_scopes, &granted);
        if !missing.is_empty() {
            self.record_rejected_grant(accepted, &granted, "scope_downgrade")
                .await?;
            return Err(FlowError::Downgrade {
                missing_scopes: missing,
            });
        }
        let provider_user_id = self
            .client
            .authenticated_user_id(&tokens.access_token)
            .await
            .map_err(|error| match error {
                // The token is new, so a refusal here says nothing about the grant.
                FlowError::UpstreamInvalidation => FlowError::TemporarilyUnavailable,
                other => other,
            })?;
        let Some(pending) =
            read_connections::bind_account(&self.db, accepted.internal_user_id, &provider_user_id)
                .await
                .map_err(Self::persistence)?
        else {
            self.record_rejected_grant(accepted, &granted, "provider_identity_mismatch")
                .await?;
            return Err(FlowError::ProviderIdentityMismatch);
        };
        let account_id = pending.account_id;
        let payload = CredentialPayload {
            access_token: tokens.access_token,
            refresh_token: tokens.refresh_token,
        };
        let sealed = self
            .cipher
            .seal(account_id, Purpose::Credential, &payload.encode());
        let now = self.clock.now();
        let expires_at = now + std::time::Duration::from_secs(tokens.expires_in);
        pending
            .store(&sealed, &granted, expires_at, now)
            .await
            .map_err(Self::persistence)?;
        Ok(account_id)
    }

    /// Keeps the scopes of a refused grant for audit, without tokens. A user without an account has
    /// no row to attach them to.
    async fn record_rejected_grant(
        &self,
        accepted: &AcceptedCallback,
        granted: &[String],
        outcome: &str,
    ) -> Result<(), FlowError> {
        let account = read_connections::account_of_user(&self.db, accepted.internal_user_id)
            .await
            .map_err(Self::persistence)?;
        if let Some(account_id) = account {
            credentials::insert_rejected_grant(&self.db, account_id, granted, outcome)
                .await
                .map_err(Self::persistence)?;
        }
        Ok(())
    }
}
