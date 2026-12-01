-- A mailbox's old mail (a Maildir packed as tar.gz), uploaded in chunks and then fetched by the
-- node, which puts the messages into the mailbox (import_mail).
CREATE TABLE mail_imports (
    id              uuid        PRIMARY KEY DEFAULT uuidv7(),
    tenant_id       uuid        NOT NULL REFERENCES tenants (id) ON DELETE CASCADE,
    mailbox_id      uuid        NOT NULL REFERENCES mailboxes (id) ON DELETE CASCADE,
    -- After `queued`, how it goes is the operation's status.
    status          text        NOT NULL DEFAULT 'uploading'
        CHECK (status IN ('uploading', 'queued', 'cancelled', 'failed')),
    size_bytes      bigint      NOT NULL CHECK (size_bytes > 0),
    received_bytes  bigint      NOT NULL DEFAULT 0 CHECK (received_bytes >= 0),
    next_chunk      integer     NOT NULL DEFAULT 0 CHECK (next_chunk >= 0),
    sha256          text        NOT NULL CHECK (sha256 ~ '^[0-9a-f]{64}$'),
    -- The node's download credential: its hash, and the token sealed until the node has it.
    token_hash      bytea,
    sealed_token    bytea,
    operation_id    uuid        REFERENCES operations (id) ON DELETE SET NULL,
    error           text        CHECK (length(error) <= 500),
    created_at      timestamptz NOT NULL DEFAULT now(),
    updated_at      timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX mail_imports_tenant_idx ON mail_imports (tenant_id, created_at DESC);
