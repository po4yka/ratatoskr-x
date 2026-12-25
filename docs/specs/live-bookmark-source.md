# Live bookmark source

How the bookmark list of a connected account is read through the paid X API, what limits the money, and what a
pass over that list may conclude. The program `ratatoskr-x-bookmarks` runs it, by hand or once a day from a
[timer](#schedule). The service does not.

## Commands

| Command | Effect |
|---|---|
| `connect <user-uuid>` | connects the X account of a user, see [oauth-connection](oauth-connection.md#the-connect-command) |
| `disconnect <user-uuid>` | ends that connection, see [oauth-connection](oauth-connection.md#the-disconnect-command) |
| `sync` | one [incremental scan](bookmark-incremental-scan.md); a second one from the newest bookmark follows after a continued scan and after a rejected token |
| `estimate`, `full-pass` | prints the highest cost of a full pass, the days it takes and the use of today; sends nothing to X |
| `full-pass --yes` | reads the whole list, or continues an interrupted full pass |

`--account <uuid>` names the account. Without it `sync` reads each connected account, one after the other: a stop of one
does not keep the next from its turn, and the exit status is the highest one. The other commands need the name only
when several accounts are connected. Only one pass of an account runs at a time; a second one ends at once with 75.

| Exit status | Meaning |
|---|---|
| 0 | finished |
| 75 | stopped by a limit, a rejected token or a provider failure; the same command goes on later |
| 77 | stopped until the owner acts: grant, permission, X app, credits, no connected account, or a full pass is due |
| 78 | the configuration lacks a key or holds an unusable value |
| 64, 1 | wrong usage; any other failure |

## Schedule

`ratatoskr-x-bookmarks.timer` starts `sync` once in each UTC day, at 21:17 UTC plus up to 20 minutes. A run that the host
missed is made up at the next boot, so that UTC day can have two. The unit counts 75 and 77 as success; 78 and 1 leave
it failed. It is never restarted, because a repeated run pays again.

What a run costs, with a page of 20 posts, $0.001 for a post and $0.010 for an author:

| Run | At most |
|---|---|
| nothing is new: one page | $0.22, or $0.04 when X bills an author as an owned read |
| each further page of new bookmarks | the same again |
| 30 days with one run a day and nothing new | $6.60, or $1.20 |

- X bills one post or author once in a UTC day. A second run on one day would cost little, but the count of this service
  knows no repetition and would charge the page to the daily limit again. That is the reason for one run a day.
- With pages of 100 posts, a run without news would cost up to $1.10, and 30 days $33.00.
- The run is late in the day, because captured links use the same limit and come first this way. When they have used the
  day, the sync stops with 75 and the next run goes on.
- A failure of X costs the bookmarks one day of delay and nothing else.

## Notifications

The user of an account gets one `platform.notification.raised.v1` when something new blocks `sync`, and none for a run
that meets the same block again. `accounts.sync_block` keeps what the user was told. A finished pass and a new connection
clear it.

| Block | Cause | Class |
|---|---|---|
| `connection` | `grant_revoked` or `permission_refused`, also when a refresh outside `sync` stored it | `operation_failed` |
| `app` | `client_rejected` | `operation_failed` |
| `credits` | `credits_exhausted` | `budget_reached` |
| `daily_limit` | `daily_limit` | `budget_reached` |
| `full_pass` | a scan reached no known bookmark, so a full pass is due | `operation_failed` |

- Any other stop, such as `rate_limited` or `provider_unavailable`, changes nothing: the next run goes on.
- The text names no handle, no post and no amount. The relay of the service sends it, so the service has to run.
- A stop of `full-pass` raises none, because an operator reads its output.

## Request

- `GET /2/users/{id}/bookmarks` with the user's access token. `{id}` is the numeric provider id of the account.
- `max_results` is the configured page size. The expansion `author_id` is always requested, because a post is stored
  only with its author. Media is requested only when a media price is configured. Referred posts are never
  expanded: X can bill each expanded object.
- The token is refreshed when it expires within 60 seconds, and once after a 401 answer, see
  [oauth-connection](oauth-connection.md).
- Redirects are not followed. The answer is limited to 16 MiB and the whole request to 30 seconds.

## Daily limit

- The limit has two parts, posts and money, and covers one UTC day of the whole X app, because X bills the app. The
  count is stored in `provider_spend_days`.
- Before each request its worst case is charged in one statement under a row lock: a full page, each post by another
  author, and four media objects for each post when media is requested. When either part does not fit, nothing is
  charged and nothing is sent. A restart and a second worker see the same count.
- After a readable answer the charge becomes what the answer held: its posts, users and media. An answer without
  success is free, because X bills only answers that return data. A lost, broken or unreadable answer keeps its worst
  case, and the request is not repeated.
- The source refuses to exist without a price for a post and for a user, or when a day cannot admit one page.
- The count is an estimate from configured prices. X removes repeated reads within a UTC day from the bill, and the
  count does not.
- The reads of captured links ([explicit-capture](explicit-capture.md#paid-read)) use the same count and the same two
  limits, with their own prices. Whoever comes first uses the day: a long pass over the bookmarks can leave no room for
  a link, and the link is then preserved without a text.

## Results

| Answer | Result | Sent again |
|---|---|---|
| 200 | the page | |
| 401, also after a refresh, or a rejected refresh | `grant_revoked`; the account becomes `reauth_required` | once, after the refresh |
| 403, or a stored grant without `users.read`, `tweet.read` or `bookmark.read` | `permission_refused` | no |
| 402, or a problem type that ends in `/usage-capped` or `/credits` | `credits_exhausted` | no |
| 429 | `rate_limited` until the reset time | no |
| 400 for a request with a continuation token | `continuation_rejected` | no |
| 408, 5xx, or no connection | `provider_unavailable` | twice, after 2 and 4 seconds |
| anything else, a timeout or an unreadable answer | `provider_unavailable` | no |
| the token endpoint rejects the X app | `client_rejected` | no |

- `x-rate-limit-remaining` and `x-rate-limit-reset` of each answer are stored. While nothing remains, a request is
  refused locally until the reset. A 429 without a reset time uses `retry-after`, and otherwise 15 minutes.
- Each request takes 1 from the read budget of the account, see [api-budget](api-budget.md), and each repeated request
  passes the daily limit again.
- One post that cannot be stored does not lose the page: it is left out and counted in `skipped_count` of the run. The
  same holds for a post without its author in the answer, and for a post that X names only in `errors` because its
  account is suspended, deleted or protected. None of them stops the pass or counts as removed: a bookmark that the
  archive already holds stays as it is.

## What the list proves

The X documentation says that the endpoint returns the 800 most recent bookmarked posts. It states no order beyond
that, no time of a bookmark, and that a short page is not the end of the list. Users have reported that X ended longer
lists after two or three pages of 100 posts; a page size of 90 avoided that for them.

- The end of this list is therefore no proof that nothing else is bookmarked. A finished full pass stores what it saw,
  reports how many bookmarks of the archive it did not see, and removes none. Its snapshot stays incomplete, and it
  settles no uncertain write. **Removals at X are not detected through this source.**
- The bookmark time is not in the API and is not derived from anything.

## What the owner sets up

1. An X app in the X developer console, owned by the X user whose bookmarks are read. Only then can the lower "Owned
   Reads" price apply. Type: a confidential client ("Web App"), because the token request carries the client secret.
2. OAuth 2.0 with the scopes `users.read`, `tweet.read`, `bookmark.read` and `offline.access`, and a redirect address
   that equals `RATATOSKR__OAUTH__REDIRECT_URI` exactly, for example `http://127.0.0.1:8917/callback`. X accepts
   `http` for `127.0.0.1` and not for `localhost`. Nothing has to listen there.
3. Credits, and a spending limit for the billing cycle in the X console. It is the only limit that X enforces itself.
4. The connection: `ratatoskr-x-bookmarks connect <user-uuid>`, see
   [oauth-connection](oauth-connection.md#the-connect-command).
5. The timer: `systemctl enable --now ratatoskr-x-bookmarks.timer`, after the connection.
6. The keys below. Compare the first days with the usage page of the X console and correct the prices.

Keys after `RATATOSKR__LIVE_BOOKMARKS__`; money is in millionths of a US dollar:

| Key | Default | Meaning |
|---|---|---|
| `DAILY_POST_LIMIT` | none, required | posts for each UTC day, for bookmarks and captured links together |
| `DAILY_COST_LIMIT_MICROUSD` | none, required | money for each UTC day, for both together |
| `POST_PRICE_MICROUSD` | none, required | one returned post |
| `USER_PRICE_MICROUSD` | none, required | one returned author |
| `MEDIA_PRICE_MICROUSD` | none | one returned media object; without it, posts are stored without media |
| `PAGE_SIZE` | 20 | posts for each request, 1 to 100. A larger page makes a run without news dearer |
| `API_BASE_URL` | `https://api.x.com` | `https` only |

Also required: `RATATOSKR__OAUTH__CLIENT_ID`, `RATATOSKR__OAUTH__CLIENT_SECRET` and
`RATATOSKR__SECURITY__TOKEN_ENCRYPTION_KEY`.

Prices that the X documentation stated on 2026-12-24: a post $0.005, a user $0.010, and $0.001 for each resource of an
owned read, which includes this endpoint. X announced in October 2026 that expanded objects are billed as well. Whether
the authors of an owned read cost $0.001 or $0.010 is not documented, so $0.010 is the safe value for a user.

Tests: `crates/x-sync/tests/official_bookmarks.rs`, `crates/x-sync/tests/bookmark_listing.rs`,
`crates/x-budget/tests/spend.rs`, `services/x/tests/bookmarks.rs`, `services/x/tests/deploy_files.rs`.
