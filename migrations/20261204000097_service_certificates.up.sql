-- T05.24: the certificates of a node's services (the panel's own names, the mail server, the
-- file server's FTPS). An administrator chooses where each comes from; the choice goes to the
-- node (`set_service_certificate`) whenever `version` is ahead of `applied_version`, and the
-- node reports what each service has (the `reported_*` columns). No row: nothing chosen, the
-- node's own default (the panel's names get the web server's certificate, the mail and file
-- servers a self-signed one).
CREATE TABLE service_certificates (
    node_id uuid NOT NULL REFERENCES nodes (id) ON DELETE CASCADE,
    service text NOT NULL CHECK (service IN ('panel', 'mail', 'ftp')),
    source text CHECK (source IN ('automatic', 'custom', 'self_signed')),
    host text CHECK (host IS NULL OR host ~ '^[a-z0-9*][a-z0-9.-]{0,252}$'),
    -- An uploaded certificate, and its key sealed with the master key.
    chain_pem text CHECK (chain_pem IS NULL OR length(chain_pem) <= 65536),
    private_key_enc bytea,
    version integer NOT NULL DEFAULT 0,
    applied_version integer NOT NULL DEFAULT 0,
    error text CHECK (error IS NULL OR length(error) <= 500),
    changed_at timestamptz NOT NULL DEFAULT now(),
    reported_source text CHECK (reported_source IS NULL OR reported_source IN ('automatic', 'custom', 'self_signed')),
    reported_host text CHECK (reported_host IS NULL OR length(reported_host) <= 253),
    issuer text CHECK (issuer IS NULL OR length(issuer) <= 256),
    not_before timestamptz,
    not_after timestamptz,
    key_type text CHECK (key_type IS NULL OR key_type ~ '^[a-z0-9]{1,16}$'),
    names text[] NOT NULL DEFAULT '{}' CHECK (cardinality(names) <= 100),
    reported_error text CHECK (reported_error IS NULL OR length(reported_error) <= 500),
    reported_at timestamptz,
    PRIMARY KEY (node_id, service),
    CHECK (source IS DISTINCT FROM 'custom' OR (chain_pem IS NOT NULL AND private_key_enc IS NOT NULL)),
    CHECK (source IS DISTINCT FROM 'self_signed' OR host IS NOT NULL)
);
