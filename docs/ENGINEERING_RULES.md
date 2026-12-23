# X connector engineering rules

This file holds the detailed rules that `AGENTS.md` points to. Read the section for the subsystem you
change. `AGENTS.md` (Invariants) comes first when the two seem to differ. The specs under
`openspec/specs/` state the behaviour that exists today; a rule here that no spec or code covers yet
still binds the change that adds the behaviour.

## OAuth and credentials

- Use OAuth 2.0 Authorization Code with PKCE. Validate the `state`, the PKCE verifier and challenge,
  the redirect binding and the authenticated internal user.
- The default connection requests only `users.read`, `tweet.read`, `bookmark.read` and
  `offline.access`. `bookmark.write` belongs to the separate write consent, and an existing read
  connection is no reason to request it.
- Record the exact granted scopes, and detect a missing or downgraded scope.
- Rotate and revoke credentials explicitly, and audit credential changes and external mutations.
- Redact provider errors before a user sees them.

Current behaviour: [`oauth-connection`](../openspec/specs/oauth-connection/spec.md).

## Synchronization

- Record the type of each sync run: incremental scan, full snapshot, folder listing, folder
  membership or compliance revalidation.
- A frequent scan reads a bounded number of pages and upserts what it sees. Make every rerun
  idempotent.
- Bound the pages, items, time, concurrency and credit cost of a run.
- Do not declare a full snapshot successful until every expected page is processed and validated. An
  optimization of pagination has to keep this rule and invariant 1 of `AGENTS.md`.
- Provider pagination tokens are opaque. Do not parse or build one.
- Refresh post content separately from bookmark-state reconciliation when practical.
- Keep enough metadata to diagnose a change in the shape of an API response.
- Reconcile the folder list and each folder's membership separately, and keep the account that owns a
  native folder. A partial folder scan removes no membership.
- Do not create native folder membership from a local tag or collection. A post can be in several
  local collections whatever its X folder state is.
- If X supplies an authoritative save or removal time one day, add explicit authority fields and
  change the shared contract. Do not change the meaning of an existing observation field.

Current behaviour: [`bookmark-snapshot`](../openspec/specs/bookmark-snapshot/spec.md),
[`bookmark-incremental-scan`](../openspec/specs/bookmark-incremental-scan/spec.md) and
[`folder-snapshot`](../openspec/specs/folder-snapshot/spec.md).

## Rate limits and budgets

- Respect endpoint-specific, user and app limits, and honour reset times and `Retry-After`.
- Bound concurrent requests per account and globally. Choose backoff and circuit breaking by failure
  class.
- Record the provider request IDs and rate metadata that a diagnosis needs, and track usage or credit
  where X charges for it.
- Do not fetch an unchanged referenced post or its media again without need.
- A sync plan has to be aware of its cost, and the cost has to be observable.

Current behaviour: [`api-budget`](../openspec/specs/api-budget/spec.md).

## Posts, media and links

- Keep X SDK and HTTP types inside adapters.
- Key X users, posts, media and folders by namespaced provider ID. Usernames, display names and post
  URLs are mutable attributes.
- Model reply, quote and repost relations explicitly, and do not fold a quoted or replied-to post into
  the bookmark record. Account-specific bookmark state stays separate from shared post content.
- Normalize author identity, text including long-form text, publication time, relations, entities and
  resolved URLs, media metadata, language and availability.
- Keep the original provider payload apart from the normalized projection when policy permits, and
  keep a reference to it when it is retained. Do not discard an unknown provider field without a
  retention decision.
- HTML rendered by x.com is not a source.
- Do not download media or an external article body without an explicit product and storage policy.
- A bookmarked post and the article it links to are separate sources. Request extraction with the
  expanded canonical URL, the originating post ID, the operation and correlation IDs, the owner and
  the capture or sync provenance. This service does not fetch the article. Knowledge can later
  combine the two, and it keeps the claims of the post apart from the content of the article.

Current behaviour: [`post-normalization`](../openspec/specs/post-normalization/spec.md) and
[`linked-article-capture`](../openspec/specs/linked-article-capture/spec.md).

## Write-back

- Keep the write surface narrower than read sync: add and remove a bookmark. A native folder mutation
  is not implemented; one that is added needs the write scope, explicit intent, idempotency and audit.
- Persist the provider request and result evidence, record who or what asked for the write, and
  reconcile provider state after a mutation.
- Report a truthful partial success when the provider mutation succeeds and local indexing fails.

Current behaviour: [`bookmark-writeback`](../openspec/specs/bookmark-writeback/spec.md).

## Compliance

- Revalidate content according to policy and provider requirements.
- Stop serving provider content when policy requires it. Keep the audit and backup evidence that
  policy permits, and the tombstone metadata that explains the local disappearance.
- Tell provider deletion apart from a temporary API failure and from a lost scope.
- Publish the removal or availability change so that downstream projections and indexes can clean up.

Current behaviour: [`compliance-revalidation`](../openspec/specs/compliance-revalidation/spec.md).

## Legacy import

- Mark the acquisition as a legacy import, and keep the original IDs, timestamps, categories and raw
  row evidence where that is safe.
- A legacy category is not a native X folder.
- Deduplicate against provider post IDs and canonical URLs with a documented precedence.
- Run a successful full API snapshot before any authoritative removal.
- Report counts, conflicts and unmapped records. Keep the import idempotent and restartable.

Current behaviour:
[`legacy-field-theory-transition`](../openspec/specs/legacy-field-theory-transition/spec.md). The
operator procedure is [`cutover/field-theory.md`](cutover/field-theory.md).

## Persistence and events

- `schema.sql` is the only schema definition. Unique constraints enforce account and provider object
  identity.
- Keep post content revisions separable from account bookmark state. Commit snapshot completion and
  absence authority in one transaction.
- A schema change keeps observation and compliance history representable.
- Store secrets and large raw payloads through protected mechanisms, not inline in a projection.
- Give the service the least database and network privilege that it needs.
- Use the contract types of `ratatoskr-contracts`, the transactional outbox, inbox deduplication and
  correlation and causation IDs.
- `services/x/src/bus.rs` (`connect_bus`) is the one function that opens the broker connection,
  because the broker ACL allows only the inbox prefix that it sets. `deploy/nats/identity.conf` is a
  copy of the stanza that `ratatoskr-platform` owns, so change the two together.

Current behaviour: [`x-archive-schema`](../openspec/specs/x-archive-schema/spec.md),
[`social-source-publication`](../openspec/specs/social-source-publication/spec.md), the section
"Explicit browser-capture command" of [`README.md`](../README.md#explicit-browser-capture-command) and
the subject table in [`ARCHITECTURE.md`](ARCHITECTURE.md#x-bus-subjects).

## Telemetry

Cover the parts of this list that a change touches:

- sync type, duration, pages, item counts, completeness and authority;
- additions, updates, removals and folder reconciliation;
- rate-limit, usage and credit state, and provider latency and failure class;
- OAuth refresh and reauthorization state, without token values;
- compliance revalidation, tombstones and linked-article requests;
- inbox and outbox lag and duplicates;
- correlation, account, sync-run and operation IDs in a non-sensitive form.
