# Legacy Field Theory transition

How an operator imports old bookmark history from Field Theory or the retired monolith, compares it with an official
snapshot and records the decision of the owner. The history stays marked as a legacy observation and never becomes
provider authority. [The runbook](../cutover/field-theory.md) gives the commands.

## Operator command

- The binary `ratatoskr-x-transition` has the commands `preflight`, `import`, `shadow-report`, `checklist` and
  `record-approval`. The running service never starts them.
- It exits with 0 on success, 2 on a wrong command line and 1 on any other failure. `--output` creates a new file with
  mode 0600 and never overwrites one.

## Sources

| Source kind | Accepted shape |
|---|---|
| `monolith-csv` | the CSV export of the retired monolith with its nine exact headers |
| `field-theory-jsonl` | Field Theory JSONL v1 with a closed list of fields |
| `field-theory-sqlite` | Field Theory SQLite schema v6 with the exact columns, opened read-only |

- The operator names one file. Neighbouring files are not read.
- The whole source is validated before the first write to the database. One invalid row refuses the batch.
- Limits: 64 MiB, 100,000 rows, 1,000,000 bytes for one text and a JSON depth of 32.
- Cookies, OAuth tokens, browser sessions, authorization headers and other credentials are never read, copied, stored,
  reported or logged. A field with such a name refuses the import, and the error names only the field.
- The source file never changes. A file that changes while it is read is refused.

## Ownership

- An import needs an existing account, chosen by the operator, and an approval of the owner that is bound to the digest
  of the source.
- Before it writes, the service asks `GET /2/users/me` with the current OAuth connection of the account. The answer must
  equal the stored provider user id.
- Without an approval, without that answer or with another id, the import is refused and no other owner is assumed.
- Ownership is never inferred from post authors, handles, URLs, legacy request ids, file ownership, credentials in the
  source or the number of accounts.

## Imported records

- The provider post id of a row identifies the post. A canonical status URL is only a second hint. When both exist and
  differ, both are kept, the row is an `identity_conflict` and no bookmark changes. A row with neither is `unmapped`.
- Each row keeps the source kind and version, the original record key, a digest of the source row, the observation times,
  the legacy categories and folders, the importer parser version and the provenance `legacy-import`.
- The publication time stays apart from the observed save times. An ordering key and an old Field Theory date are never
  shown as the exact save time at X.
- An author without a provider id stays unresolved. No user is created from a handle.
- An import writes posts and legacy evidence. It creates no authoritative bookmark, no folder membership and no event,
  and it never changes a post that came from the official API.

## Repeating an import

- An import is one transaction. After a failure no row is visible, and a corrected retry needs no cleanup.
- The same source for the same account and parser version returns the first run and adds nothing.
- The report counts inserted, matched, updated, conflicted, rejected and unmapped rows.

## Shadow comparison

- It compares one completed import with the current complete official snapshot of the same account. A partial, failed,
  cancelled, truncated or otherwise incomplete snapshot is refused, and no verdict is recorded.
- It classifies matches by id, matches by URL, records that exist only in the legacy source or only in the snapshot,
  identity conflicts, unmapped rows and differences in content, category or folder.
- The report has a fixed order and is bound to both inputs by digest. It holds no post text, handle, raw URL, credential
  or source path.
- It changes no bookmark. Legacy data never proves that a bookmark is absent.

## Cutover decision

- The checklist is bound to the import, the snapshot, the digest of the shadow report and the account. It covers the
  privacy review, the rollback steps and the workspace changeset.
- An approval or a rejection is recorded only from explicit evidence of the owner for the digest of the current
  checklist. A stale or different digest is refused.
- An approved decision makes the transition `reviewable`. A new import, snapshot, report or checklist returns it to
  `owner_review_required`.
- Approval deletes no legacy evidence and changes no routing or schedule. Only a separately approved workspace changeset
  does that, and the same holds for a rollback.
- Imported history, official observations, reports and approvals stay available through cutover and rollback.

Tests: `crates/x-sync/tests/legacy_sources.rs`, `crates/x-sync/tests/legacy_import.rs`,
`crates/x-sync/tests/legacy_shadow.rs`, `services/x/tests/transition_cli.rs`.
