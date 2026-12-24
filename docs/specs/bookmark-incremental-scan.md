# Bookmark incremental scan

A short scan of the newest bookmarks of an account. It improves freshness only: a complete snapshot stays the
single authority for absence and repair, see [bookmark-snapshot](bookmark-snapshot.md). The command
`ratatoskr-x-bookmarks sync` runs it, see [live-bookmark-source](live-bookmark-source.md).

## Where a scan stops

- A bookmark is known when the pass that stored it finished (`bookmarks.scan_settled`). A scan reads pages until the
  last post of a page, in the order of X, is a known bookmark, or until the list ends.
- The first scan of an account, without a known bookmark, reads one page and reports that older bookmarks are unread.
  A full pass reads them.
- A scan adds or refreshes the bookmarks that it sees and never infers a removal. Bookmarks that it did not see stay
  unchanged.
- Bookmarks of an interrupted scan are stored but not known: below them there can be unread ones. They become known
  when that scan finishes.
- The next scan continues an interrupted one at its saved token. A rejected token is dropped, and the next scan starts at
  the newest bookmark.

The stop relies on the list being ordered by the time of the bookmark, newest first. X calls the list "most recent" and
promises no more. A stop at a known bookmark can therefore miss:

- bookmarks older than the first page of the first scan, until a full pass reads them;
- a new bookmark below an old one that the user removed and saved again, when the old one is the last post of a page;
- new bookmarks beyond the 800 that X lists;
- any bookmark that X inserts out of order;
- changes of posts that are further down, and every removal.

## Limits

- The scan has its own cap on pages and its own cap on requests for each run. The caller sets both.
- Before each provider call the scan checks both caps and then reserves 1 request from the read budget, see
  [api-budget](api-budget.md). After a refusal it makes no further call.

| Stop | `last_outcome` | Full snapshot required |
|---|---|---|
| a known bookmark, the end of the list, or the first page of a first scan | `completed` | no |
| page cap before a known bookmark | `gap` | yes |
| request cap | `request_cap` | no |
| read budget refused | `budget_exhausted` | no |
| a refusal of the source | the reason in [live-bookmark-source](live-bookmark-source.md), such as `daily_limit` | no |

The run stores the same reason in `stop_reason` and keeps its token, except after a gap. A local failure, such as a
database error, marks the run failed without a reason.

After a gap, every later incremental scan of the account is refused before any provider call, until a full pass clears
the demand.

## Scheduler command

- `x.bookmarks.scan_requested.v1` asks for a scan of one account. It selects the incremental scan, or the full
  snapshot when the account requires one. Another command type is refused.
- Planned: no consumer and no broker permission for this command exist yet.

Test: `crates/x-sync/tests/incremental_scan.rs`.
