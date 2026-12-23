# Folder snapshot

Snapshots of native X bookmark folders and their members. They are separate from bookmarks and from local
collections. The library implements membership snapshots; the service does not start them yet.

## Capability limits

- When the provider does not offer folder listing or membership reading, the service records that limit
  (`listing` or `membership`) for the account, and the run ends with it.
- A limit creates no folder, no membership, no removal and no successful snapshot. The earlier authority stays.
- Planned: reading the list of folders. Today the service can only record that listing is not available.

## Membership snapshots

- Each page reserves 1 request from the read budget. An unfinished run continues from its stored token for the
  same account and folder.
- The members of a folder are staged apart from bookmark snapshots. Only a complete pass makes the staged set
  authoritative for that folder, in one transaction. A reader sees the old set or the new set, never a mix, and
  the authority never points at an incomplete snapshot.
- The difference to the previous set is recorded as `added` and `removed` observations that name the completing
  snapshot. A member that left the folder keeps its row with a removal time, so history is not deleted.
- A run that is incomplete, failed, truncated, cancelled or stopped by a capability limit records no removal.

## Separation

- Folder membership is never inferred from a bookmark, a local Ratatoskr collection or a tag. A post can be a
  bookmark, a member of native folders and part of a local collection, each independently.
- Folder snapshots do not change bookmark state, and bookmark snapshots do not change folders.
- The name of a folder can change; its provider id identifies it.

Test: `crates/x-sync/tests/folder_snapshot.rs`.
