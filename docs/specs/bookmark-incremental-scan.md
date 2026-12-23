# Bookmark incremental scan

A short scan of the newest bookmarks of an account. It improves freshness only: a complete snapshot stays the
single authority for absence and repair, see [bookmark-snapshot](bookmark-snapshot.md). The library implements
this; the service does not start it yet.

## Watermark

- The watermark is one provider post id from the first, newest page of the last successful scan: the id that
  sorts first as text on that page. A scan reads pages until one contains the watermark. The first scan of an
  account, without a watermark, reads one page.
- A scan adds or refreshes the bookmarks that it sees and never infers a removal. Bookmarks that it did not
  see stay unchanged.
- The watermark moves only when the scan completes. A failed, cancelled or refused scan keeps the old one.
- Planned: the watermark is the newest bookmark that the scan saw. The order of the provider is lost today, because
  normalization sorts the posts by id.

## Limits

- The scan has its own cap on pages and its own cap on requests for each run. The caller sets both, and must
  keep them below what a full snapshot uses.
- Before each provider call the scan checks both caps and then reserves 1 request from the read budget, see
  [api-budget](api-budget.md). After a refusal it makes no further call.

| Stop reason | Outcome | Watermark | Full snapshot required |
|---|---|---|---|
| the watermark was reached | `completed` | moves | no |
| page cap before the watermark | `gap` | kept | yes |
| request cap | `request_cap` | kept | no |
| read budget refused | `budget_exhausted` | kept | no |
| provider failure, or the last page without the watermark | the run fails | kept | no |

After a gap, every later incremental scan of the account is refused before any provider call, until a complete
snapshot clears the demand.

Planned: every scan that ends without proof that it reached the watermark demands a full snapshot, also after the
request cap and after the last page.

## Scheduler command

- `x.bookmarks.scan_requested.v1` asks for a scan of one account. It selects the incremental scan, or the full
  snapshot when the account requires one. Another command type is refused.
- Planned: no consumer and no broker permission for this command exist yet.

Test: `crates/x-sync/tests/incremental_scan.rs`.
