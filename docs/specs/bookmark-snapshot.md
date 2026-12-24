# Bookmark snapshot

How a complete pass over the official bookmark list of an account becomes the authoritative bookmark state.
Only a complete pass over a list that proves its end shows that a bookmark is gone. The official X list does not prove
it, see [live-bookmark-source](live-bookmark-source.md), so no production source gives a snapshot authority today.

## Enumeration

- Before each page the run reserves 1 request from the read budget of the account, see
  [api-budget](api-budget.md). When the budget refuses, no request is made for that page.
- One transaction stores a normalized page: its posts, users, media and relations, the staged bookmark
  membership and the continuation token. Only then is the next page requested.
- The continuation token is opaque. It is stored and sent back unchanged, and never parsed.
- A run that fails, runs out of budget or finds the provider unavailable is recorded as failed. It keeps its
  checkpoint and staged records and gets no authority. A resumed run asks for the stored token first, does not
  duplicate staged membership and removes nothing that it did not see.
- Normalization refuses a page without posts, so a snapshot that meets an empty page cannot complete, see
  [post-normalization](post-normalization.md).
- Only one pass of an account, full or incremental, runs at a time.
- A post that the shared social contract cannot express is stored without a source event and counted in
  `skipped_count`.

## A list that does not prove its end

- The bookmarks of each page are stored with that page, and an empty page is accepted.
- The last page finishes the run. The snapshot stays incomplete, the authority does not move, no bookmark is removed and
  no uncertain write is settled. The pass reports how many active bookmarks it did not see.
- It clears the demand for a full snapshot, and its bookmarks become known to the incremental scan.

## Authority

- The previous authoritative set stays visible until every page is received, validated and staged.
- One serializable transaction then does all of this:
  - marks the snapshot complete and makes it the authoritative snapshot of the account;
  - reconciles the current bookmarks;
  - stores the counts of added, retained and removed bookmarks;
  - clears the demand for a full snapshot, see [bookmark-incremental-scan](bookmark-incremental-scan.md);
  - records the drift repairs;
  - settles uncertain writes, see [bookmark-writeback](bookmark-writeback.md).
- A reader sees the old set or the new set, never a mix. The authority never points at an incomplete snapshot.
- A bookmark that an incremental scan had seen and the snapshot does not contain is recorded as one repair of
  kind `incremental_drift` for that snapshot. A repeated reconciliation adds no second repair.

## Bookmark records

- Each active bookmark refers to a normalized post.
- `first_observed_saved_at` is set once and kept. `last_observed_saved_at` moves to the time of the latest
  observation. The save time is never taken from the publication time of the post.
- A bookmark that is absent from a complete snapshot keeps its row. The row gets `observed_removed_at`, the
  completion time, and a reference to the snapshot. Nothing is deleted.
- An incomplete snapshot sets no removal time and deletes no bookmark.

Test: `crates/x-sync/tests/bookmark_snapshot.rs`.
