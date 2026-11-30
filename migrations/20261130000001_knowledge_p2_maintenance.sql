-- Knowledge base P2 maintenance: manual chunk revisions with local index refresh,
-- version-scoped FAQ entries, and external source incremental sync with delete policies.
-- All invariants and transitions are enforced in Rust transactions (no DB functions/triggers).

CREATE TABLE knowledge_chunk_revisions (
    id uuid PRIMARY KEY,
    chunk_id uuid NOT NULL,
    product_version_id uuid NOT NULL,
    document_id uuid NOT NULL,
    revision_no integer NOT NULL CHECK (revision_no > 0),
    original_content text NOT NULL,
    previous_content text NOT NULL,
    revised_content text NOT NULL,
    reason text NOT NULL DEFAULT '',
    editor_user_id uuid NOT NULL REFERENCES platform_users (id),
    index_refresh_status text NOT NULL DEFAULT 'refreshed'
        CHECK (index_refresh_status IN ('pending', 'refreshed', 'failed')),
    refresh_error text,
    created_at timestamptz NOT NULL DEFAULT now(),
    UNIQUE (chunk_id, revision_no),
    FOREIGN KEY (chunk_id, product_version_id, document_id)
        REFERENCES knowledge_chunks (id, product_version_id, document_id)
        ON DELETE CASCADE
);
CREATE INDEX knowledge_chunk_revisions_chunk_idx
    ON knowledge_chunk_revisions (chunk_id, revision_no DESC);

CREATE TABLE knowledge_faq_entries (
    id uuid PRIMARY KEY,
    product_version_id uuid NOT NULL REFERENCES knowledge_product_versions (id) ON DELETE CASCADE,
    document_id uuid NOT NULL,
    chunk_id uuid NOT NULL,
    question text NOT NULL,
    answer text NOT NULL,
    standard_citations jsonb NOT NULL DEFAULT '[]'::jsonb,
    enabled boolean NOT NULL DEFAULT true,
    created_by uuid NOT NULL REFERENCES platform_users (id),
    created_at timestamptz NOT NULL DEFAULT now(),
    updated_at timestamptz NOT NULL DEFAULT now(),
    FOREIGN KEY (document_id, product_version_id)
        REFERENCES knowledge_documents (id, product_version_id) ON DELETE CASCADE,
    FOREIGN KEY (chunk_id, product_version_id, document_id)
        REFERENCES knowledge_chunks (id, product_version_id, document_id) ON DELETE CASCADE
);
CREATE INDEX knowledge_faq_entries_version_idx
    ON knowledge_faq_entries (product_version_id, enabled);

CREATE TABLE knowledge_sync_sources (
    id uuid PRIMARY KEY,
    product_version_id uuid NOT NULL REFERENCES knowledge_product_versions (id) ON DELETE CASCADE,
    source_key text NOT NULL,
    display_name text NOT NULL,
    delete_policy text NOT NULL DEFAULT 'disable'
        CHECK (delete_policy IN ('disable', 'soft_delete', 'retain')),
    cursor text NOT NULL DEFAULT '',
    last_synced_at timestamptz,
    created_at timestamptz NOT NULL DEFAULT now(),
    updated_at timestamptz NOT NULL DEFAULT now(),
    UNIQUE (product_version_id, source_key)
);

CREATE TABLE knowledge_sync_items (
    id uuid PRIMARY KEY,
    sync_source_id uuid NOT NULL REFERENCES knowledge_sync_sources (id) ON DELETE CASCADE,
    product_version_id uuid NOT NULL REFERENCES knowledge_product_versions (id) ON DELETE CASCADE,
    external_id text NOT NULL,
    content_sha256 text NOT NULL CHECK (content_sha256 ~ '^[0-9a-f]{64}$'),
    document_id uuid,
    status text NOT NULL DEFAULT 'active'
        CHECK (status IN ('active', 'replaced', 'deleted_disabled', 'deleted_soft', 'deleted_retained')),
    visibility_reason text NOT NULL DEFAULT 'active_source_item',
    last_cursor text NOT NULL DEFAULT '',
    updated_at timestamptz NOT NULL DEFAULT now(),
    UNIQUE (sync_source_id, external_id),
    FOREIGN KEY (document_id, product_version_id)
        REFERENCES knowledge_documents (id, product_version_id) ON DELETE SET NULL
);
CREATE INDEX knowledge_sync_items_source_idx
    ON knowledge_sync_items (sync_source_id, status);
