# Read routes

What a user can read from the archive: the posts that they bookmarked or captured. The product listener
(`RATATOSKR__API__LISTEN_ADDR`, default `127.0.0.1:8094`) serves them under the prefix `/v1/x` for Platform's Edge, which
proxies the path unchanged. The route in Edge belongs to `ratatoskr-platform`.

## Caller

- Edge authenticates the user and names them in the header `x-ratatoskr-user-id`, a UUID. A missing, repeated or
  malformed header is `401`.
- The listener trusts the header, so its address has to be loopback. Another address stops the start with exit code 78.
  Edge removes any `x-ratatoskr-` header that a client sends.
- Every query names the user. A post of another user and one that does not exist give the same `404`.

## Routes

| Route | Answer | Example |
|---|---|---|
| `GET /v1/x/posts` | A list of posts, newest `collected_at` first | [posts.json](../examples/read-routes/posts.json) |
| `GET /v1/x/posts/{source_id}` | One post | [post.json](../examples/read-routes/post.json) |
| `GET /v1/capabilities` | [What this service offers](#capabilities) | |

- Nothing else answers a user. Another path is `404` and another method on a route is `405`. The listener also has the
  internal route of a [restatement](social-source-publication.md#restatement), for a caller on this host.
- Every answer has `Cache-Control: no-store`.
- A time is a contract `WireTimestamp`: RFC 3339 in UTC with `Z`.
- Each example is the answer of the real handler to synthetic rows. A test fails when a file and the handler differ.

## Lists

- A list is `{"items": […], "next_cursor": "…"}`. `next_cursor` is `null` on the last page.
- `limit` is 1 to 100, default 25. `cursor` is opaque and belongs to the list that returned it.
- Of posts with one `collected_at`, the one with the larger post id comes first. X gives larger ids to newer posts.
- The cursor names the time, the post id and the source of the last row. None of them changes, so a full walk visits each
  row once, also while a scan writes. A row that arrives during a walk appears in it only if its place is still ahead.
- An unknown or repeated parameter, a value outside its rule and a cursor that does not decode are `400`. The route for
  one post takes no parameter.
- A page is one query, whatever its size. It sorts the posts of the one user.

## A post

| Member | Meaning |
|---|---|
| `source_id` | The `social_source_id` of the published facts |
| `permalink` | `https://x.com/<handle>/status/<id>`, or `https://x.com/i/status/<id>` when no handle is known |
| `author` | The handle that X or the captured link gave, or `null` |
| `published_at` | When the author published the post, or `null` when X did not say it to this user |
| `excerpt` | In a list: the first 280 characters of the text, or `null` |
| `text` | In one post: the whole text, or `null` for a link that nobody has read |
| `collected_at` | For a bookmark, the start of the scan that found it. For a capture, the time when Platform issued the first command for the post, so a backlog on the bus does not change the order. It never changes |
| `media` | Always empty. No fact of a source names its media yet |
| `acquisition` | `method` and `saved_authority` of the published facts: `official_api` with `authoritative_platform_state`, or `browser_extension` or `sent_link` with `explicit_user_capture` |
| `bookmark` | For a bookmark, `first_observed_saved_at`, `last_observed_saved_at` and `observed_removed_at`. For a capture `null` |
| `availability` | `available` with `observed_at`, or `unknown` with `null` for a link that nobody has read |

- X does not say when the user saved a bookmark. The three times are observations of a scan, and `collected_at` is no save
  time either: all bookmarks that one scan found have the same one.
- `observed_at` is `last_observed_saved_at` of a bookmark, and for a capture the time when Platform issued the command that
  gave the text. `available` says nothing about now.
- A post that the user bookmarked and also captured is two items with two `source_id` values, because they are separate
  proofs with separate facts.
- A bookmarked post shows the snapshot that was last published for this user. The archive shares its post records
  between accounts, and the routes never show a text from them: another account can have read one that this user may not.
- A bookmark whose removal was observed stays in the list with `observed_removed_at`. A post leaves the list when its
  source is removed.
- A bookmarked post that the social contract cannot represent has no source and is not listed.
- A text is plain text, not markup. A client escapes it before it shows it.

## Capabilities

`GET /v1/capabilities` needs no user and answers `{"service": "x", "capabilities": […]}`.

| Name | Meaning |
|---|---|
| `posts.read` | The routes above exist |
| `capture.text` | A capture can bring the text of the post, and then costs nothing |
| `capture.link` | A link without a text is read through the paid API ([explicit-capture](explicit-capture.md#a-link-without-a-text)). Present only with a bearer token. The daily limit can still be used up |

## Refusals

Every refusal is a contract error envelope with a fixed sentence.

| Status | Code |
|---|---|
| `400` | `x.request.invalid` |
| `401` | `x.request.unauthenticated` |
| `404` | `x.post.not_found`, `x.route.not_found` |
| `405` | `x.request.method_not_allowed` |
| `503` | `x.archive.unavailable`, retryable |

No answer holds a credential, a digest, an account id of X, an identifier of Knowledge, or an error text of X or the
database.

Tests: `services/x/tests/read_routes.rs`, `services/x/tests/product_listener.rs`, `crates/x-sync/tests/incremental_scan.rs`.
`RATATOSKR_X_UPDATE_EXAMPLES=1` writes the examples again.
