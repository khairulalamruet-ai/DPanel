-- API keys (T18.11): an account's keys for the REST API and the MCP endpoint. Only the SHA-256
-- of a key is kept; the key itself is shown once, when it is made.
CREATE TABLE api_keys (
    id             uuid        PRIMARY KEY DEFAULT uuidv7(),
    account_id     uuid        NOT NULL REFERENCES accounts (id) ON DELETE CASCADE,
    -- `api` keys are listed under API Keys, `mcp` keys under MCP Configuration; both reach the
    -- same API within what they may do.
    kind           text        NOT NULL CHECK (kind IN ('api', 'mcp')),
    name           text        NOT NULL CHECK (char_length(name) BETWEEN 1 AND 200),
    -- The first characters of the key, to recognise it in a list.
    prefix         text        NOT NULL CHECK (char_length(prefix) BETWEEN 4 AND 16),
    secret_sha256  bytea       NOT NULL UNIQUE CHECK (octet_length(secret_sha256) = 32),
    -- Every tool, or only the listed ones (operation ids of the API).
    all_tools      boolean     NOT NULL DEFAULT false,
    tools          text[]      NOT NULL DEFAULT '{}',
    -- Addresses or networks (CIDR) the key may be used from; empty is anywhere.
    allowed_ips    text[]      NOT NULL DEFAULT '{}',
    created_at     timestamptz NOT NULL DEFAULT now(),
    last_used_at   timestamptz,
    expires_at     timestamptz
);
CREATE INDEX api_keys_account_idx ON api_keys (account_id, created_at);

-- Whether the MCP endpoint answers at all (one row).
CREATE TABLE api_key_settings (
    id           boolean PRIMARY KEY DEFAULT true CHECK (id),
    mcp_enabled  boolean NOT NULL DEFAULT true
);
INSERT INTO api_key_settings DEFAULT VALUES;
