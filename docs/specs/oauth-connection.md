# OAuth connection

How a Ratatoskr user connects an X account with the OAuth 2.0 authorization code flow and PKCE, how the tokens
are stored, refreshed and revoked, and how the separate permission to change bookmarks is granted. The library
implements this. The service has no route for it yet; `ratatoskr-x-bookmarks` uses only the refresh.

## Configuration

Keys after `RATATOSKR__OAUTH__`:

| Key | Default |
|---|---|
| `CLIENT_ID`, `CLIENT_SECRET`, `REDIRECT_URI` | none; without them the flow ends with a typed configuration error |
| `AUTHORIZE_URL` | `https://x.com/i/oauth2/authorize` |
| `TOKEN_URL`, `REVOCATION_URL` | `https://api.x.com/2/oauth2/token` |
| `READ_SCOPES` | `users.read tweet.read bookmark.read offline.access` |
| `INTENT_TTL_SECONDS` | 600 |

The encryption key is `RATATOSKR__SECURITY__TOKEN_ENCRYPTION_KEY`, base64url of exactly 32 bytes.

## Authorization intent

- Each request creates a new random `state`, a nonce and a PKCE verifier. The challenge is the base64url form of
  the SHA-256 digest of the verifier (RFC 7636, `S256`).
- One intent record belongs to the requesting user. It holds a creation time, an expiry, the redirect URI and the
  requested scopes. The state is stored only as a SHA-256 hash and the verifier only encrypted.
- The authorization URL carries the client id, the redirect URI, `response_type=code`, the challenge, the method
  `S256`, the state and the requested scopes in their configured order. The verifier never appears in it.
- The default flow requests exactly the configured read scopes and never a write scope.

## Callback

| Presented state | Result |
|---|---|
| matches no intent | unmatched; no record changes |
| the intent has expired | expired; the intent can never be used |
| a live, unused intent | accepted once; returns the user of the intent and the verifier, and marks the intent used |
| an intent that was used before | replayed; rejected |

Only an accepted callback can go on to the exchange.

## Code exchange

- The exchange sends the code and the verifier to the token endpoint. The timeout is 30 seconds and the answer is
  limited to 64 KiB.
- On success the token pair is stored encrypted, with the exact granted scopes and the expiry, and the account
  becomes `connected`. An answer without a scope parameter means that the requested scopes were granted (RFC 6749).
- When a requested scope is missing from the grant, the connection fails with an error that names every missing
  scope. No credential becomes active. The observed scopes are kept for audit in a row without tokens.
- Planned: the exchange checks that the intent is a read intent and that the account belongs to its user. Today it
  trusts the account that the caller passes.

## Encryption at rest

- Tokens and verifiers are sealed with AES-256-GCM and a new random nonce each time. The envelope starts with a
  format-version marker.
- An envelope is bound to one owner and one purpose: a credential to its account, a verifier to its user. It opens
  only for the same owner and purpose.
- Opening fails with a typed error and gives no plaintext: an authentication error for changed bytes or another key,
  a binding error for another owner or purpose, and a version error, without an attempt to decrypt, for an unknown
  version marker.
- A missing or malformed key is a typed key error. No fallback key is generated. The key is never written to the
  database or a log.

## Refresh

Refreshes of one account run one after another. The credential row stays locked during the provider call, so
concurrent refreshes each use the token that is current at their turn.

| Situation | Result |
|---|---|
| success | both tokens are replaced together; the hash of the retired refresh token is kept |
| the presented token matches the retired hash | reuse: the stored tokens are erased, the credential is `revoked`, the account is `reauth_required` |
| the presented token matches neither token | refused as stale; the credential stays active and unchanged |
| the credential is not active | refused without contact to the provider |
| 400 or 401 with `invalid_grant` or `invalid_request` | the credential is `expired` and keeps its payload; the account is `reauth_required` |
| 400 or 401 with `invalid_client` or `unauthorized_client` | a typed error about the X app; nothing changes |
| any other refusal, such as 429, 5xx or a gateway page | a typed transient error; nothing changes |
| the call fails at the transport level | a typed transient error; nothing changes |

- `invalid_request` counts as a rejected grant because X answers an unknown refresh token with it.
- An answer without a new refresh token keeps the current one, and no hash is retired.

## Revocation

- Revoking sends the current access token to the revocation endpoint. Any complete answer is enough, also a refusal.
  Then the stored payload is emptied, and the credential and the account become `revoked`.
- Planned: the local tokens are erased whether or not the provider confirms. Today, when the endpoint cannot be
  reached, the call fails and nothing is erased; the caller must repeat it.
- Planned: revocation erases every stored payload of the account. Today it erases only the newest active credential.
  A credential that expired, that a write grant replaced or that a second connection left behind keeps its
  encrypted tokens.
- Revoking an account without an active credential succeeds without contact to the provider and changes nothing.

## Permission to change bookmarks

- This is a separate flow with its own intent. The intent is bound to an existing account and its owner, and requests
  the configured read scopes plus exactly `bookmark.write`: no posting, liking, reposting, folder, direct-message or
  follow scope. The default flow does not change.
- The callback has the same protection of state, expiry, replay, redirect, PKCE, storage and diagnostics as the read
  flow.
- After the exchange the service asks `GET /2/users/me` who granted access. The provider user, the owner and the
  account must match the intent.
- Planned: compare the signed-in user with the user of the intent. The library returns the user of the intent and
  leaves the comparison to its caller, which does not exist yet.
- A complete, matching grant replaces the credential of the account and activates the separate bookmark-write
  authorization in one transaction.
- When a scope is missing or the provider identity differs, no write authorization becomes active and the read
  credential stays in place. A row without tokens records `scope_downgrade` or `provider_identity_mismatch` and the
  observed scopes.
- The authorization alone permits no write; every write also needs a consent, see
  [bookmark-writeback](bookmark-writeback.md).

## Diagnostics

Errors, operator messages and debug output never contain a token, a verifier or a decrypted payload.

Tests: `crates/x-oauth/tests/`, `crates/x-persistence/tests/oauth_intents_repo.rs`.
