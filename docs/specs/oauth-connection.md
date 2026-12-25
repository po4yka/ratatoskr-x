# OAuth connection

How a Ratatoskr user connects an X account with the OAuth 2.0 authorization code flow and PKCE, how the tokens
are stored, refreshed and revoked, and how the separate permission to change bookmarks is granted. The library
implements this. The commands `connect` and `disconnect` of `ratatoskr-x-bookmarks` run the read connection. The service
has no route for it, and nothing runs the permission to change bookmarks yet.

## The connect command

`ratatoskr-x-bookmarks connect <user-uuid>` connects the X account of one Ratatoskr user, or connects it again, for
example after `reauth_required`.

1. It stores an intent and prints the authorization URL. The owner opens it in a browser that is signed in to X.
2. X redirects the browser to `REDIRECT_URI`, a loopback address where nothing has to listen. The browser shows an
   error page.
3. The owner pastes the whole address on standard input. X accepts the code for 30 seconds only; a late code needs a new
   run. The command never takes the address as an argument, because it holds the code.
4. The command checks the address, the state, the grant and the X user, and stores the credential.

- The pasted address must have the scheme, host, port and path of `REDIRECT_URI` and hold exactly one code and one state.
  Anything else, and a state that is not of this user, ends without contact to X.
- Neither the output nor an error holds the code, the verifier, a token or the client secret. The terminal itself shows
  the pasted address; the code in it works once, for 30 seconds, and only with the stored verifier.
- `CLIENT_ID`, `CLIENT_SECRET`, `REDIRECT_URI` and the encryption key are required; a missing one ends with status 78
  before the owner is asked.
- Status 0 is connected. Status 75 means run it again: a wrong address, a late or rejected code, an expired intent, or X
  not available. Status 77 means that the owner must change something: declined consent, a missing scope, another X
  user, or a rejected X app.
- The check of the X user is one `GET /2/users/me`. X can bill it as one user read. The daily limit of
  [live-bookmark-source](live-bookmark-source.md) does not count it.

## The disconnect command

`ratatoskr-x-bookmarks disconnect <user-uuid>` ends the connection as [Revocation](#revocation) says. The archive keeps
the posts and bookmarks, and a later `connect` of the same X account continues them.

- It needs the same keys as `connect`; a missing one ends with status 78 and changes nothing.
- Status 0 means that no token is stored any more, also when the user has no account. When X did not confirm, the output
  says so and names the page of X where the owner removes the app.

## Configuration

Keys after `RATATOSKR__OAUTH__`:

| Key | Default |
|---|---|
| `CLIENT_ID`, `CLIENT_SECRET`, `REDIRECT_URI` | none; without them the flow ends with a typed configuration error |
| `AUTHORIZE_URL` | `https://x.com/i/oauth2/authorize` |
| `TOKEN_URL` | `https://api.x.com/2/oauth2/token` |
| `REVOCATION_URL` | `https://api.x.com/2/oauth2/revoke` |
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
- Only a read intent is accepted. After the exchange `GET /2/users/me` names the X user, and the account belongs to the
  user of the intent. The first connection creates the account.
- A user has the account of one X user. Another X user is refused, and so is an X user whose account belongs to another
  Ratatoskr user. The stored connection stays as it was.
- On success the token pair is stored encrypted, with the exact granted scopes and the expiry, and the account
  becomes `connected`. In the same transaction the tokens of all earlier credentials are erased, and a permission to
  change bookmarks ends, because the new grant does not hold it. An answer without a scope parameter means that the
  requested scopes were granted (RFC 6749).
- When a requested scope is missing from the grant, the connection fails with an error that names every missing
  scope. No credential becomes active. When the user has an account, the observed scopes are kept for audit in a row
  without tokens. The same row records another X user.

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

- One transaction erases every stored payload of the account, also of expired and replaced credentials, ends the
  permission to change bookmarks, and makes the account `revoked`. It waits for a refresh that is running.
- Then both tokens of each erased payload go to the revocation endpoint. A failure there restores nothing and is not
  tried again, because the tokens are gone.
- The result says whether X confirmed all of them. It did not when X was not reached, when it refused, or when a payload
  could not be decrypted. The grant can then still exist at X until the owner removes the app there.
- Revoking an account without a stored token makes it `revoked` without contact to X.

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

Tests: `services/x/tests/connect_account.rs`, `crates/x-oauth/tests/`, `crates/x-persistence/tests/oauth_intents_repo.rs`.
