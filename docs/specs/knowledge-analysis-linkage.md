# Knowledge analysis linkage

How a source revision asks Knowledge for an analysis, and what this service keeps when the analysis is done. The
analysis, its embeddings and its search documents belong to Knowledge.

## Request

- A `social.source.captured.v1` or `social.source.updated.v1` event is the complete request for an analysis.
  `docs/specs/social-analysis-intake.md` of `ratatoskr-workspace` defines it. There is no second command.
- At most one request exists for each `(social_source_id, content_digest)`. When two transactions preserve the same
  revision at the same time, both succeed and end on one revision and one event.

## Completion

The library implements this part. The service does not consume completions yet, and its broker identity has no
permission for them.

- Only `knowledge.analysis.completed.v1` from `ratatoskr-knowledge` is accepted. The owner, the source and the
  content digest must match a revision that this service retains for a source from account synchronization.
- The stored link holds the event id, the source id, the digest, the completion time and the receive time. It never
  holds model output, a Knowledge run id, an embedding id or a search-document id.
- The inbox record and the link commit together. A redelivery, or a second completion for a linked revision, adds no
  link.
- A completion for another owner, an unknown source, an unknown digest or a removed source is rejected. It leaves no
  link and no applied inbox record.

## Current and historical

- A link is current when its digest equals the current digest of the source. Otherwise it is historical. No other
  marker exists.
- A completion for an older retained digest is linked to its own revision and is never shown as the current one. When
  a source changes, its earlier link stays and becomes historical.
- Knowledge owns the search inputs, the search documents, the embeddings and the execution of deletions.

Test: `crates/x-sync/tests/knowledge_integration.rs`.
