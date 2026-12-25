-- The owned first-version schema of ratatoskr-x, edited in place while the development status
-- forbids migrations. Columns are honest placeholders for plan item 1: identities, observation
-- timestamp names, and state vocabularies follow AGENTS.md; column detail grows with the
-- changes that need it. Everything lives inside x_archive and nothing references outside it.

CREATE SCHEMA IF NOT EXISTS x_archive;

CREATE TABLE IF NOT EXISTS x_archive.accounts (
    id               uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    -- Ratatoskr owner identity is distinct from the provider account id. It is
    -- required when emitting shared social contracts and scoping article work.
    internal_user_id uuid NOT NULL DEFAULT gen_random_uuid(),
    provider_user_id text NOT NULL UNIQUE,
    state            text NOT NULL DEFAULT 'connected'
        CHECK (state IN ('connected', 'refresh_required', 'reauth_required',
                         'revoked', 'suspended', 'paused')),
    -- What the user was last told about the bookmark sync, or null while nothing blocks it.
    sync_block       text
        CHECK (sync_block IN ('connection', 'app', 'credits', 'daily_limit', 'full_pass')),
    created_at       timestamptz NOT NULL DEFAULT now(),
    updated_at       timestamptz NOT NULL DEFAULT now()
);

CREATE TABLE IF NOT EXISTS x_archive.users (
    id           uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    provider_id  text NOT NULL UNIQUE,
    username     text,
    display_name text,
    parser_version integer NOT NULL,
    created_at   timestamptz NOT NULL DEFAULT now(),
    updated_at   timestamptz NOT NULL DEFAULT now()
);

CREATE TABLE IF NOT EXISTS x_archive.credentials (
    id                uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    account_id        uuid NOT NULL REFERENCES x_archive.accounts (id),
    encrypted_payload bytea NOT NULL,
    granted_scopes    text[] NOT NULL,
    status            text NOT NULL CHECK (status IN ('active', 'expired', 'revoked')),
    activation_outcome text NOT NULL DEFAULT 'accepted'
        CHECK (activation_outcome IN ('accepted', 'scope_downgrade',
                                      'provider_identity_mismatch')),
    expires_at        timestamptz,
    superseded_refresh_hash text,
    created_at        timestamptz NOT NULL DEFAULT now()
);

-- One-time PKCE authorization intents. The lookup key is the SHA-256 digest of
-- the OAuth state, so a database leak yields nothing directly usable; the code
-- verifier rests encrypted beside it until the intent is consumed or expires.
CREATE TABLE IF NOT EXISTS x_archive.oauth_intents (
    id                     uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    internal_user_id       uuid NOT NULL,
    account_id             uuid REFERENCES x_archive.accounts (id),
    purpose                text NOT NULL DEFAULT 'read_connection'
        CHECK (purpose IN ('read_connection', 'bookmark_write')),
    state_hash             text NOT NULL UNIQUE,
    code_verifier_encrypted bytea NOT NULL,
    nonce                  text NOT NULL,
    redirect_uri           text NOT NULL,
    requested_scopes       text[] NOT NULL,
    created_at             timestamptz NOT NULL,
    expires_at             timestamptz NOT NULL,
    consumed_at            timestamptz,
    CHECK ((purpose = 'read_connection' AND account_id IS NULL)
        OR (purpose = 'bookmark_write' AND account_id IS NOT NULL))
);

-- Fixed request-budget windows per account. Historical rows are immutable once
-- a later window exists; the gate charges usage before any provider call.
CREATE TABLE IF NOT EXISTS x_archive.api_budget_windows (
    account_id     uuid NOT NULL REFERENCES x_archive.accounts (id),
    budget_class   text NOT NULL DEFAULT 'read'
        CHECK (budget_class IN ('read', 'bookmark_write')),
    window_start   timestamptz NOT NULL,
    window_seconds integer NOT NULL CHECK (window_seconds > 0),
    request_cap    integer NOT NULL CHECK (request_cap > 0),
    used_requests  integer NOT NULL DEFAULT 0 CHECK (used_requests >= 0),
    PRIMARY KEY (account_id, budget_class, window_start)
);

-- What one UTC day may still cost at the provider, for the whole X app and not for one account: X
-- bills the app. A row is charged with the worst case of a page before its request leaves, and
-- corrected to what the answer held. A request without a readable answer keeps its worst case.
CREATE TABLE IF NOT EXISTS x_archive.provider_spend_days (
    day              date PRIMARY KEY,
    posts_used       bigint NOT NULL DEFAULT 0 CHECK (posts_used >= 0),
    cost_microusd    bigint NOT NULL DEFAULT 0 CHECK (cost_microusd >= 0),
    updated_at       timestamptz NOT NULL DEFAULT now()
);

-- OAuth permission and per-action user consent are separate gates. This row records only the
-- separately granted provider scope state; the encrypted token remains in credentials.
CREATE TABLE IF NOT EXISTS x_archive.bookmark_write_authorizations (
    account_id       uuid PRIMARY KEY REFERENCES x_archive.accounts (id),
    oauth_intent_id  uuid NOT NULL REFERENCES x_archive.oauth_intents (id),
    granted_scopes   text[] NOT NULL,
    status           text NOT NULL CHECK (status IN ('active', 'revoked')),
    authorized_at    timestamptz NOT NULL,
    revoked_at       timestamptz,
    updated_at       timestamptz NOT NULL DEFAULT now(),
    CHECK ((status = 'active' AND revoked_at IS NULL)
        OR (status = 'revoked' AND revoked_at IS NOT NULL))
);

-- One immutable approval capability, bound to exactly one owner/account/action/target/surface.
-- Dry runs may inspect it; at most one live operation consumes it.
CREATE TABLE IF NOT EXISTS x_archive.bookmark_write_consents (
    id                uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    account_id        uuid NOT NULL REFERENCES x_archive.accounts (id),
    internal_user_id  uuid NOT NULL,
    action            text NOT NULL CHECK (action IN ('add', 'remove')),
    provider_post_id  text NOT NULL CHECK (provider_post_id ~ '^[0-9]{1,19}$'),
    approved_at       timestamptz NOT NULL,
    expires_at        timestamptz NOT NULL,
    surface           text NOT NULL CHECK (surface ~ '^[a-z0-9][a-z0-9._-]{0,63}$'),
    consumed_at       timestamptz,
    created_at        timestamptz NOT NULL DEFAULT now(),
    CHECK (expires_at > approved_at)
);

-- One account-scoped idempotency claim. Provider bodies and credentials are deliberately absent;
-- only bounded request/result classification and provider request identity are retained.
CREATE TABLE IF NOT EXISTS x_archive.bookmark_write_operations (
    id                       uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    account_id               uuid NOT NULL REFERENCES x_archive.accounts (id),
    internal_user_id         uuid NOT NULL,
    consent_id               uuid REFERENCES x_archive.bookmark_write_consents (id),
    action                   text NOT NULL CHECK (action IN ('add', 'remove')),
    provider_post_id         text NOT NULL CHECK (provider_post_id ~ '^[0-9]{1,19}$'),
    execution_mode           text NOT NULL CHECK (execution_mode IN ('live', 'dry_run')),
    idempotency_digest       text NOT NULL,
    request_fingerprint      text NOT NULL,
    status                   text NOT NULL
        CHECK (status IN ('received', 'refused', 'dry_run', 'provider_in_flight',
                          'succeeded', 'failed', 'uncertain', 'projection_pending',
                          'reconciled_succeeded', 'reconciled_not_current')),
    outcome                  text,
    provider_request_id      text,
    rate_limit_reset_at      timestamptz,
    projection_observed_at   timestamptz,
    created_at               timestamptz NOT NULL DEFAULT now(),
    updated_at               timestamptz NOT NULL DEFAULT now(),
    UNIQUE (account_id, idempotency_digest)
);

-- Append-only application evidence. Details are a bounded classified object, never a raw provider
-- response, post body, or authorization header.
CREATE TABLE IF NOT EXISTS x_archive.bookmark_write_audit_events (
    id                    uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    account_id            uuid NOT NULL REFERENCES x_archive.accounts (id),
    operation_id          uuid REFERENCES x_archive.bookmark_write_operations (id),
    consent_id            uuid REFERENCES x_archive.bookmark_write_consents (id),
    internal_user_id      uuid NOT NULL,
    action                text NOT NULL CHECK (action IN ('add', 'remove')),
    provider_post_id      text NOT NULL CHECK (provider_post_id ~ '^[0-9]{1,19}$'),
    surface               text NOT NULL CHECK (surface ~ '^[a-z0-9][a-z0-9._-]{0,63}$'),
    event_class           text NOT NULL
        CHECK (event_class IN ('consent_recorded', 'request_received', 'gate_admitted',
                               'gate_refused', 'dry_run_completed', 'idempotent_replay',
                               'idempotency_conflict', 'budget_refused', 'provider_attempted',
                               'provider_classified', 'projection_reconciled',
                               'outcome_uncertain', 'operation_completed',
                               'snapshot_reconciled')),
    occurred_at           timestamptz NOT NULL,
    correlation_id        text,
    idempotency_digest    text,
    provider_request_id   text,
    details               jsonb NOT NULL DEFAULT '{}'::jsonb CHECK (jsonb_typeof(details) = 'object'),
    CHECK (operation_id IS NOT NULL OR consent_id IS NOT NULL)
);

CREATE TABLE IF NOT EXISTS x_archive.posts (
    id             uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    provider_id    text NOT NULL UNIQUE,
    author_user_id uuid NOT NULL REFERENCES x_archive.users (id),
    text           text NOT NULL DEFAULT '',
    long_text      text,
    -- Provider-expanded URL entities are retained as normalized metadata so
    -- explicit and bookmark capture paths observe the same article links.
    expanded_urls  jsonb NOT NULL DEFAULT '[]'::jsonb
        CHECK (jsonb_typeof(expanded_urls) = 'array'),
    language       text,
    published_at   timestamptz,
    edited_at      timestamptz,
    -- Linkage evidence, not a foreign key: thread reconstruction joins on it
    -- without trusting referential integrity.
    conversation_provider_id text,
    -- Public metric counts as last observed; NULL means the provider never
    -- stated a value. Absence is not zero.
    like_count       bigint,
    retweet_count    bigint,
    reply_count      bigint,
    quote_count      bigint,
    bookmark_count   bigint,
    impression_count bigint,
    parser_version   integer NOT NULL,
    availability   text NOT NULL DEFAULT 'active'
        CHECK (availability IN ('active', 'deleted', 'protected', 'author_suspended',
                                'unavailable', 'unknown')),
    raw_blob_ref   text,
    created_at     timestamptz NOT NULL DEFAULT now(),
    updated_at     timestamptz NOT NULL DEFAULT now()
);

CREATE TABLE IF NOT EXISTS x_archive.post_relations (
    id                     uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    post_id                uuid NOT NULL REFERENCES x_archive.posts (id) ON DELETE CASCADE,
    related_post_provider_id text NOT NULL,
    relation               text NOT NULL CHECK (relation IN ('reply', 'quote', 'repost')),
    -- Unconstrained by design: the referenced post may be absent from the same
    -- batch, so this column keys provider identity, not local rows.
    parser_version         integer NOT NULL,
    UNIQUE (post_id, related_post_provider_id, relation)
);

CREATE TABLE IF NOT EXISTS x_archive.media (
    id          uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    post_id     uuid NOT NULL REFERENCES x_archive.posts (id) ON DELETE CASCADE,
    provider_id text NOT NULL,
    kind        text CHECK (kind IN ('photo', 'video', 'animated_gif')),
    metadata    jsonb NOT NULL DEFAULT '{}',
    -- Metadata references only; media bytes are never downloaded here.
    blob_ref    text,
    parser_version integer NOT NULL,
    UNIQUE (post_id, provider_id)
);

CREATE TABLE IF NOT EXISTS x_archive.bookmarks (
    id                    uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    account_id            uuid NOT NULL REFERENCES x_archive.accounts (id),
    post_id               uuid NOT NULL REFERENCES x_archive.posts (id),
    -- Observation names are deliberate: X exposes no authoritative save or removal time.
    first_observed_saved_at timestamptz NOT NULL DEFAULT now(),
    last_observed_saved_at  timestamptz NOT NULL DEFAULT now(),
    observed_removed_at     timestamptz,
    observed_removed_snapshot_id uuid,
    -- Provider-confirmed writes are observation evidence distinct from full-snapshot authority.
    last_write_operation_id uuid REFERENCES x_archive.bookmark_write_operations (id),
    last_write_observed_at timestamptz,
    observed_removed_write_operation_id uuid
        REFERENCES x_archive.bookmark_write_operations (id),
    last_incremental_run_id uuid,
    -- True once the pass that stored this bookmark finished. An incremental scan stops only at such a
    -- bookmark: below one that an interrupted scan stored there can still be unread bookmarks.
    scan_settled          boolean NOT NULL DEFAULT false,
    UNIQUE (account_id, post_id)
);

CREATE TABLE IF NOT EXISTS x_archive.bookmark_folders (
    id          uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    account_id  uuid NOT NULL REFERENCES x_archive.accounts (id),
    provider_id text NOT NULL,
    name        text,
    UNIQUE (account_id, provider_id)
);

CREATE TABLE IF NOT EXISTS x_archive.bookmark_folder_items (
    folder_id uuid NOT NULL REFERENCES x_archive.bookmark_folders (id) ON DELETE CASCADE,
    post_id   uuid NOT NULL REFERENCES x_archive.posts (id),
    first_observed_in_folder_at timestamptz NOT NULL DEFAULT now(),
    observed_removed_from_folder_at timestamptz,
    observed_removed_snapshot_id uuid,
    PRIMARY KEY (folder_id, post_id)
);

CREATE TABLE IF NOT EXISTS x_archive.sync_runs (
    id         uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    account_id uuid REFERENCES x_archive.accounts (id),
    run_type   text NOT NULL
        CHECK (run_type IN ('incremental', 'full', 'folder_listing', 'folder_membership',
                            'compliance_revalidation')),
    state      text NOT NULL CHECK (state IN ('running', 'completed', 'failed', 'cancelled')),
    checkpoint text,
    pages_fetched integer NOT NULL DEFAULT 0 CHECK (pages_fetched >= 0),
    items_observed integer NOT NULL DEFAULT 0 CHECK (items_observed >= 0),
    added_count integer NOT NULL DEFAULT 0 CHECK (added_count >= 0),
    retained_count integer NOT NULL DEFAULT 0 CHECK (retained_count >= 0),
    removed_count integer NOT NULL DEFAULT 0 CHECK (removed_count >= 0),
    -- Posts that X returned and billed, but that could not be stored or published.
    skipped_count integer NOT NULL DEFAULT 0 CHECK (skipped_count >= 0),
    -- Why an unfinished run stopped. Null while it runs, after it finished, and after a local failure.
    stop_reason text
        CHECK (stop_reason IN ('request_cap', 'budget_exhausted', 'daily_limit', 'rate_limited',
                               'credits_exhausted', 'grant_revoked', 'permission_refused',
                               'client_rejected', 'continuation_rejected', 'provider_unavailable')),
    started_at timestamptz NOT NULL DEFAULT now(),
    finished_at timestamptz
);

CREATE TABLE IF NOT EXISTS x_archive.snapshots (
    id           uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    sync_run_id  uuid NOT NULL REFERENCES x_archive.sync_runs (id),
    folder_id    uuid REFERENCES x_archive.bookmark_folders (id),
    complete     boolean NOT NULL DEFAULT false,
    completed_at timestamptz,
    page_count   integer NOT NULL DEFAULT 0
);

DO $$
BEGIN
    IF NOT EXISTS (
        SELECT 1 FROM pg_constraint
        WHERE conname = 'bookmarks_observed_removed_snapshot_id_fkey'
          AND conrelid = 'x_archive.bookmarks'::regclass
    ) THEN
        ALTER TABLE x_archive.bookmarks
            ADD CONSTRAINT bookmarks_observed_removed_snapshot_id_fkey
            FOREIGN KEY (observed_removed_snapshot_id) REFERENCES x_archive.snapshots (id);
    END IF;
END $$;

-- Candidate membership is durable while a full snapshot is resumable, but it
-- has no current-state authority until the completion transaction swaps it in.
CREATE TABLE IF NOT EXISTS x_archive.snapshot_bookmark_items (
    snapshot_id uuid NOT NULL REFERENCES x_archive.snapshots (id),
    post_id     uuid NOT NULL REFERENCES x_archive.posts (id),
    observed_at timestamptz NOT NULL,
    PRIMARY KEY (snapshot_id, post_id)
);

-- Exactly one complete snapshot is current for each account. The final
-- reconciliation transaction changes this pointer only after all rows and
-- statistics for that snapshot are durable.
CREATE TABLE IF NOT EXISTS x_archive.bookmark_snapshot_authority (
    account_id  uuid PRIMARY KEY REFERENCES x_archive.accounts (id),
    snapshot_id uuid NOT NULL REFERENCES x_archive.snapshots (id),
    updated_at  timestamptz NOT NULL DEFAULT now()
);

-- A folder membership snapshot stages candidate posts for exactly one native
-- folder. The staged rows carry no current-state authority before completion.
CREATE TABLE IF NOT EXISTS x_archive.snapshot_folder_membership_items (
    snapshot_id uuid NOT NULL REFERENCES x_archive.snapshots (id),
    post_id     uuid NOT NULL REFERENCES x_archive.posts (id),
    observed_at timestamptz NOT NULL,
    PRIMARY KEY (snapshot_id, post_id)
);

-- Exactly one completed membership snapshot is current for each native folder.
CREATE TABLE IF NOT EXISTS x_archive.folder_membership_snapshot_authority (
    folder_id    uuid PRIMARY KEY REFERENCES x_archive.bookmark_folders (id) ON DELETE CASCADE,
    snapshot_id  uuid NOT NULL REFERENCES x_archive.snapshots (id),
    updated_at   timestamptz NOT NULL DEFAULT now()
);

-- Membership changes are immutable observations, not destructive row diffs.
CREATE TABLE IF NOT EXISTS x_archive.folder_membership_observations (
    snapshot_id uuid NOT NULL REFERENCES x_archive.snapshots (id),
    folder_id   uuid NOT NULL REFERENCES x_archive.bookmark_folders (id) ON DELETE CASCADE,
    post_id     uuid NOT NULL REFERENCES x_archive.posts (id),
    kind        text NOT NULL CHECK (kind IN ('added', 'removed')),
    observed_at timestamptz NOT NULL,
    PRIMARY KEY (snapshot_id, folder_id, post_id, kind)
);

-- A provider capability limit is evidence that the service could not observe
-- an operation. It is not an empty folder or membership snapshot.
CREATE TABLE IF NOT EXISTS x_archive.folder_capability_limits (
    account_id  uuid NOT NULL REFERENCES x_archive.accounts (id),
    capability  text NOT NULL CHECK (capability IN ('listing', 'membership')),
    last_run_id uuid NOT NULL REFERENCES x_archive.sync_runs (id),
    recorded_at timestamptz NOT NULL,
    PRIMARY KEY (account_id, capability)
);

DO $$
BEGIN
    IF NOT EXISTS (
        SELECT 1 FROM pg_constraint
        WHERE conname = 'bookmark_folder_items_observed_removed_snapshot_id_fkey'
          AND conrelid = 'x_archive.bookmark_folder_items'::regclass
    ) THEN
        ALTER TABLE x_archive.bookmark_folder_items
            ADD CONSTRAINT bookmark_folder_items_observed_removed_snapshot_id_fkey
            FOREIGN KEY (observed_removed_snapshot_id) REFERENCES x_archive.snapshots (id);
    END IF;
END $$;

-- Head scans are observation-only. They stop at a bookmark with `scan_settled`, not at an invented
-- bookmark time, and a detected gap requires a full pass next.
CREATE TABLE IF NOT EXISTS x_archive.bookmark_incremental_state (
    account_id                  uuid PRIMARY KEY REFERENCES x_archive.accounts (id),
    requires_full_snapshot      boolean NOT NULL DEFAULT false,
    last_outcome                text NOT NULL DEFAULT 'idle'
        CHECK (last_outcome IN ('idle', 'completed', 'gap', 'request_cap', 'budget_exhausted',
                                'daily_limit', 'rate_limited', 'credits_exhausted',
                                'grant_revoked', 'permission_refused', 'client_rejected',
                                'continuation_rejected', 'provider_unavailable', 'full_snapshot_required')),
    last_incremental_run_id     uuid REFERENCES x_archive.sync_runs (id),
    updated_at                  timestamptz NOT NULL DEFAULT now()
);

-- A full snapshot may correct an active observation made by a prior head scan.
-- The completing snapshot and bookmark identify one durable repair, so commit
-- recovery and reconciliation retries cannot manufacture duplicate evidence.
CREATE TABLE IF NOT EXISTS x_archive.bookmark_reconciliation_repairs (
    snapshot_id  uuid NOT NULL REFERENCES x_archive.snapshots (id),
    bookmark_id  uuid NOT NULL REFERENCES x_archive.bookmarks (id),
    reason       text NOT NULL CHECK (reason IN ('incremental_drift')),
    recorded_at  timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (snapshot_id, bookmark_id)
);

DO $$
BEGIN
    IF NOT EXISTS (
        SELECT 1 FROM pg_constraint
        WHERE conname = 'bookmarks_last_incremental_run_id_fkey'
          AND conrelid = 'x_archive.bookmarks'::regclass
    ) THEN
        ALTER TABLE x_archive.bookmarks
            ADD CONSTRAINT bookmarks_last_incremental_run_id_fkey
            FOREIGN KEY (last_incremental_run_id) REFERENCES x_archive.sync_runs (id);
    END IF;
END $$;

-- The rate limit of the bookmark list as the last answer of X stated it.
CREATE TABLE IF NOT EXISTS x_archive.rate_limit_state (
    account_id uuid PRIMARY KEY REFERENCES x_archive.accounts (id),
    remaining  integer,
    reset_at   timestamptz,
    updated_at timestamptz NOT NULL DEFAULT now()
);

-- A social source is an account-library record, rather than a global X post
-- attribute: one provider post may be captured by several Ratatoskr owners.
CREATE TABLE IF NOT EXISTS x_archive.social_sources (
    id                    uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    account_id            uuid NOT NULL REFERENCES x_archive.accounts (id),
    post_id               uuid NOT NULL REFERENCES x_archive.posts (id),
    social_source_id      uuid NOT NULL UNIQUE DEFAULT gen_random_uuid(),
    current_content_digest jsonb NOT NULL,
    acquisition           text NOT NULL CHECK (acquisition IN ('official_api', 'browser_extension')),
    saved_authority       text NOT NULL CHECK (saved_authority IN ('authoritative_platform_state',
                                                                     'explicit_user_capture')),
    captured_at           timestamptz NOT NULL,
    -- The start of the run that first saw the post. It orders the list of the owner and never
    -- changes.
    collected_at          timestamptz NOT NULL DEFAULT now(),
    -- The last published snapshot. The read routes use it and not x_archive.posts, which another
    -- account can change to a text that this owner may not read.
    snapshot              jsonb,
    removed_at            timestamptz,
    removal_reason        text CHECK (removal_reason IN ('retention_policy')),
    created_at            timestamptz NOT NULL DEFAULT now(),
    updated_at            timestamptz NOT NULL DEFAULT now(),
    UNIQUE (account_id, post_id),
    UNIQUE (account_id, social_source_id),
    CHECK ((removed_at IS NULL) = (removal_reason IS NULL)),
    CHECK (removed_at IS NULL OR snapshot IS NULL)
);

-- Retained source revisions are the durable basis for idempotent captured and
-- updated event selection. The event itself remains in the transactional outbox.
CREATE TABLE IF NOT EXISTS x_archive.social_source_revisions (
    id                uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    social_source_id  uuid NOT NULL REFERENCES x_archive.social_sources (social_source_id)
        ON DELETE CASCADE,
    content_digest    jsonb NOT NULL,
    captured_at       timestamptz NOT NULL,
    acquisition       text NOT NULL CHECK (acquisition IN ('official_api', 'browser_extension')),
    saved_authority   text NOT NULL CHECK (saved_authority IN ('authoritative_platform_state',
                                                                'explicit_user_capture')),
    created_at        timestamptz NOT NULL DEFAULT now(),
    UNIQUE (social_source_id, content_digest)
);

-- Knowledge owns analysis bodies, embeddings, and search documents. X retains only the
-- privacy-safe completion linkage published by the shared social analysis contract.
CREATE TABLE IF NOT EXISTS x_archive.knowledge_analysis_links (
    id                uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    inbox_event_id    text NOT NULL UNIQUE,
    social_source_id  uuid NOT NULL,
    content_digest    jsonb NOT NULL,
    completed_at      timestamptz NOT NULL,
    received_at       timestamptz NOT NULL DEFAULT now(),
    FOREIGN KEY (social_source_id, content_digest)
        REFERENCES x_archive.social_source_revisions (social_source_id, content_digest),
    UNIQUE (social_source_id, content_digest),
    CHECK (jsonb_typeof(content_digest) = 'object')
);

-- Append-only non-sensitive evidence for official-provider compliance checks. An indeterminate
-- result deliberately has no absence or takedown authority.
CREATE TABLE IF NOT EXISTS x_archive.compliance_revalidation_ledger (
    id                  uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    account_id          uuid NOT NULL,
    post_id             uuid NOT NULL REFERENCES x_archive.posts (id),
    social_source_id    uuid NOT NULL,
    provider_request_id text,
    outcome             text NOT NULL
        CHECK (outcome IN ('available', 'deleted', 'protected', 'author_suspended',
                           'unavailable', 'indeterminate')),
    failure_class       text
        CHECK (failure_class IN ('rate_limited', 'authorization_lost', 'provider_failure',
                                 'invalid_evidence')),
    checked_at          timestamptz NOT NULL,
    created_at          timestamptz NOT NULL DEFAULT now(),
    FOREIGN KEY (account_id, social_source_id)
        REFERENCES x_archive.social_sources (account_id, social_source_id),
    CHECK ((outcome = 'indeterminate') = (failure_class IS NOT NULL))
);

CREATE INDEX IF NOT EXISTS compliance_revalidation_due_idx
    ON x_archive.compliance_revalidation_ledger (account_id, social_source_id, checked_at DESC);

-- One account-source takedown points to the authoritative provider observation that caused it.
-- Provider content and credentials do not belong in this row.
CREATE TABLE IF NOT EXISTS x_archive.tombstones (
    id                uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    account_id        uuid NOT NULL,
    social_source_id  uuid NOT NULL UNIQUE,
    post_provider_id  text NOT NULL,
    reason            text NOT NULL
        CHECK (reason IN ('deleted', 'protected', 'author_suspended', 'unavailable')),
    revalidation_id   uuid NOT NULL UNIQUE
        REFERENCES x_archive.compliance_revalidation_ledger (id),
    recorded_at       timestamptz NOT NULL,
    FOREIGN KEY (account_id, social_source_id)
        REFERENCES x_archive.social_sources (account_id, social_source_id)
);

-- X owns the request and result linkage for an external article, while the
-- extractor owns fetching and producing the document itself. A capture is
-- deduplicated per owner and canonical external URL, never globally.
CREATE TABLE IF NOT EXISTS x_archive.article_captures (
    id                 uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    account_id         uuid NOT NULL REFERENCES x_archive.accounts (id),
    normalized_url     text NOT NULL,
    original_url       text NOT NULL,
    correlation_id     text NOT NULL UNIQUE,
    state              text NOT NULL DEFAULT 'requested'
        CHECK (state IN ('requested', 'completed', 'failed')),
    document_id        text,
    document_ir_blob   jsonb,
    completed_at       timestamptz,
    created_at         timestamptz NOT NULL DEFAULT now(),
    updated_at         timestamptz NOT NULL DEFAULT now(),
    UNIQUE (account_id, normalized_url)
);

-- Each source post retains its own evidence link to a deduplicated article
-- capture, so a single extractor outcome can be projected back to every post.
CREATE TABLE IF NOT EXISTS x_archive.post_article_links (
    social_source_id  uuid NOT NULL REFERENCES x_archive.social_sources (social_source_id)
        ON DELETE CASCADE,
    article_capture_id uuid NOT NULL REFERENCES x_archive.article_captures (id)
        ON DELETE CASCADE,
    linked_at          timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (social_source_id, article_capture_id)
);

-- Every payload is the COMPLETE canonical envelope (an EventEnvelope, or a CommandEnvelope for
-- content.capture.requested.v1), and `message_id` is the envelope's own event or command id: the
-- relay publishes `payload` with `message_id` as the broker deduplication id (XR-021 CONTRACTS.md
-- S02).
--
-- The columns up to undeliverable_at, their constraints and outbox_unpublished_idx are the
-- definition of ratatoskr-service-runtime (crates/service-runtime/sql/messaging.sql in
-- ratatoskr-contracts); crates/x-persistence/tests/messaging_tables.rs compares them. The other
-- columns, constraints, the second index and the trigger belong to this service.
CREATE TABLE IF NOT EXISTS x_archive.outbox (
    message_id       uuid        PRIMARY KEY,
    position         bigint      GENERATED ALWAYS AS IDENTITY,
    subject          text        NOT NULL,
    payload          jsonb       NOT NULL,
    enqueued_at      timestamptz NOT NULL DEFAULT clock_timestamp(),
    attempt_count    integer     NOT NULL DEFAULT 0,
    next_attempt_at  timestamptz NOT NULL DEFAULT clock_timestamp(),
    claimed_by       uuid,
    claimed_until    timestamptz,
    published_at     timestamptz,
    stream_sequence  bigint,
    last_error       text,
    undeliverable_at timestamptz,
    -- Removal acknowledgement (XR-021 CONTRACTS.md R5-11). Only `evt.social.source.removed.v1` rows
    -- use these three columns. The `ratatoskr_events` stream drops its oldest messages, so a removal
    -- that Knowledge has not acknowledged is published again, unchanged: the service sets
    -- `published_at` back to null when a copy is due and counts it in `resend_count`. `ack_outcome`
    -- records what Knowledge did (`refused` ends the resend too, and an operator must look).
    acknowledged_at  timestamptz,
    ack_outcome      text,
    resend_count     integer     NOT NULL DEFAULT 0,

    CONSTRAINT outbox_subject_is_a_message_subject
        CHECK (subject ~ '^(cmd|evt)(\.[a-z][a-z0-9_-]*){2,}\.v[1-9][0-9]*$'),
    CONSTRAINT outbox_payload_is_an_object
        CHECK (jsonb_typeof(payload) = 'object'),
    CONSTRAINT outbox_attempt_count_is_not_negative
        CHECK (attempt_count >= 0),
    CONSTRAINT outbox_claim_is_whole
        CHECK ((claimed_by IS NULL) = (claimed_until IS NULL)),
    CONSTRAINT outbox_last_error_is_a_class
        CHECK (last_error ~ '^[a-z][a-z0-9_]{0,63}$'),
    CONSTRAINT outbox_has_one_final_state
        CHECK (published_at IS NULL OR undeliverable_at IS NULL),
    CONSTRAINT outbox_subject_is_known
        CHECK (subject IN ('evt.platform.operation.reported.v1',
                           'evt.platform.notification.raised.v1',
                           'evt.social.source.captured.v1',
                           'evt.social.source.updated.v1',
                           'evt.social.source.removed.v1',
                           'cmd.content.capture.requested.v1')),
    CONSTRAINT outbox_ack_outcome_is_known
        CHECK (ack_outcome IN ('applied', 'refused')),
    CONSTRAINT outbox_resend_count_is_not_negative
        CHECK (resend_count >= 0),
    CONSTRAINT outbox_only_removals_are_acknowledged
        CHECK (subject = 'evt.social.source.removed.v1'
               OR (acknowledged_at IS NULL AND ack_outcome IS NULL AND resend_count = 0))
);

CREATE INDEX IF NOT EXISTS outbox_unpublished_idx ON x_archive.outbox (position)
    WHERE published_at IS NULL AND undeliverable_at IS NULL;

-- A removal that Knowledge has not acknowledged is the only copy of the deletion this service can
-- send again (XR-021 CONTRACTS.md R5-11), so no statement may delete it: not a retention sweep, not
-- a privacy deletion. A sweep adds the predicate
-- `(subject <> 'evt.social.source.removed.v1' OR acknowledged_at IS NOT NULL)`.
CREATE OR REPLACE FUNCTION x_archive.refuse_unacknowledged_removal_delete()
RETURNS trigger
LANGUAGE plpgsql
AS $$
BEGIN
    IF OLD.subject = 'evt.social.source.removed.v1' AND OLD.acknowledged_at IS NULL THEN
        RAISE EXCEPTION 'outbox row % is a removal that Knowledge has not acknowledged',
            OLD.message_id
            USING ERRCODE = 'restrict_violation';
    END IF;
    RETURN OLD;
END
$$;

DROP TRIGGER IF EXISTS outbox_keep_unacknowledged_removal ON x_archive.outbox;
CREATE TRIGGER outbox_keep_unacknowledged_removal
    BEFORE DELETE ON x_archive.outbox
    FOR EACH ROW EXECUTE FUNCTION x_archive.refuse_unacknowledged_removal_delete();

-- The resend pass and the tombstone gauges read only the removals Knowledge has not acknowledged.
CREATE INDEX IF NOT EXISTS outbox_unacknowledged_idx ON x_archive.outbox (published_at)
    WHERE acknowledged_at IS NULL AND subject = 'evt.social.source.removed.v1';

-- Consumer deduplication under at-least-once delivery, as ratatoskr-service-runtime defines it. Rows
-- older than 8 days are deleted, so no table may refer to one.
CREATE TABLE IF NOT EXISTS x_archive.inbox (
    consumer    text        NOT NULL,
    message_id  uuid        NOT NULL,
    subject     text        NOT NULL,
    outcome     text        NOT NULL,
    consumed_at timestamptz NOT NULL DEFAULT clock_timestamp(),

    CONSTRAINT inbox_message_is_consumed_once
        PRIMARY KEY (consumer, message_id),
    CONSTRAINT inbox_outcome_is_known
        CHECK (outcome IN ('applied', 'skipped', 'rejected'))
);

-- An explicit browser capture is local user intent, not a native X bookmark, and it belongs to
-- the tenant that named the permalink. `command_id` is retained separately from the inbox so the
-- domain record explains which at-least-once delivery created it without implying provider Saved
-- authority. `owner` comes from the command's tenant (a command without one is a poison command),
-- and the row is also the retry ledger of the public resolution worker: `attempts` counts the
-- transient failures so far, `next_attempt_at` is when the next try is due (and, while a worker
-- holds the row, the end of its lease; a finished row, resolved or unavailable, has it equal to
-- `reported_at`, so it never reads as a pending retry), and `reported_at` is set in the same statement that inserts
-- the one terminal operation report, so a redelivery or a crash can only ever report once.
-- `provider_post_id` is NULL only for a permalink that names no status; that row is terminal
-- `unavailable` from the moment it is stored.
CREATE TABLE IF NOT EXISTS x_archive.explicit_captures (
    capture_id         uuid PRIMARY KEY,
    command_id         text NOT NULL UNIQUE,
    operation_id       uuid NOT NULL,
    owner              uuid NOT NULL,
    provider_post_id   text CHECK (provider_post_id ~ '^[0-9]{1,19}$'),
    author_handle      text,
    original_permalink text NOT NULL,
    captured_at        timestamptz NOT NULL,
    -- When Platform issued the command. It orders the captures of one post, and `captured_at` does
    -- not, because that can be the clock of a browser.
    issued_at          timestamptz NOT NULL,
    acquisition        text NOT NULL CHECK (acquisition IN ('browser_extension', 'sent_link')),
    saved_authority    text NOT NULL CHECK (saved_authority = 'explicit_user_capture'),
    status             text NOT NULL DEFAULT 'accepted'
        CHECK (status IN ('accepted', 'resolved', 'unavailable')),
    attempts           integer NOT NULL DEFAULT 0 CHECK (attempts >= 0),
    next_attempt_at    timestamptz NOT NULL DEFAULT now(),
    social_source_id   uuid,
    reported_at        timestamptz,
    created_at         timestamptz NOT NULL DEFAULT now(),
    CHECK (provider_post_id IS NOT NULL OR status = 'unavailable')
);

CREATE INDEX IF NOT EXISTS explicit_captures_due_idx
    ON x_archive.explicit_captures (next_attempt_at)
    WHERE status = 'accepted';

CREATE INDEX IF NOT EXISTS explicit_captures_post_idx
    ON x_archive.explicit_captures (owner, provider_post_id);

-- What one owner captured of one post: the text that the paid app-only call returned for this
-- owner, or the text that the browser of this owner showed, or only the link. It is deliberately
-- NOT derived from x_archive.posts: that table is shared per provider id across accounts, and
-- an owner must only ever receive what their own capture gave. The pair
-- (owner, provider_post_id) is the identity, so two tenants capturing one public post get
-- distinct `social_source_id`s and each only their own events.
--
-- `text_issued_at` is the time of the command that gave the text. Without a digest no fact about
-- the source was published yet.
CREATE TABLE IF NOT EXISTS x_archive.explicit_sources (
    social_source_id      uuid PRIMARY KEY,
    owner                 uuid NOT NULL,
    provider_post_id      text NOT NULL CHECK (provider_post_id ~ '^[0-9]{1,19}$'),
    acquisition           text NOT NULL CHECK (acquisition IN ('browser_extension', 'sent_link')),
    author_provider_id    text,
    author_username       text,
    author_display_name   text,
    text                  text,
    long_text             text,
    text_origin           text CHECK (text_origin IN ('official_api', 'browser_extension')),
    text_issued_at        timestamptz,
    published_at          timestamptz,
    expanded_urls         jsonb NOT NULL DEFAULT '[]'::jsonb,
    current_content_digest jsonb,
    captured_at           timestamptz NOT NULL,
    -- When Platform issued the first command for the post that was stored before this row and that
    -- did not fail. No later capture changes it: it is the place of the post in a list.
    first_issued_at       timestamptz NOT NULL,
    created_at            timestamptz NOT NULL DEFAULT now(),
    updated_at            timestamptz NOT NULL DEFAULT now(),
    UNIQUE (owner, provider_post_id),
    CHECK ((text IS NULL) = (text_origin IS NULL)),
    CHECK ((text IS NULL) = (text_issued_at IS NULL)),
    CHECK (text IS NOT NULL OR current_content_digest IS NULL)
);

-- When X said that a captured post is deleted. A capture command that Platform issued before that
-- time and that arrives later is refused.
CREATE TABLE IF NOT EXISTS x_archive.explicit_source_removals (
    owner              uuid NOT NULL,
    provider_post_id   text NOT NULL CHECK (provider_post_id ~ '^[0-9]{1,19}$'),
    removed_at         timestamptz NOT NULL,
    PRIMARY KEY (owner, provider_post_id)
);
