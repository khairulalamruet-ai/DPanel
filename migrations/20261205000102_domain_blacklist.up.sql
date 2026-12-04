-- T21.05: names no hosting account may add, kept by administrators.
--
-- `exact` closes one name; `suffix` closes a name and every name below it (`gov.bd` closes
-- `gov.bd` and `x.gov.bd`, not `xgov.bd`). Names are lower-case ASCII (IDNA). The older
-- `blocked_domains` setting of the domains module keeps working beside this list.
CREATE TABLE domain_blacklist (
    id          uuid        PRIMARY KEY DEFAULT uuidv7(),
    name        text        NOT NULL
        CONSTRAINT domain_blacklist_name_format CHECK (
            length(name) <= 253
            AND name ~ '^([a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?\.)*[a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?$'
        ),
    match       text        NOT NULL
        CONSTRAINT domain_blacklist_match CHECK (match IN ('exact', 'suffix')),
    reason      text        NOT NULL DEFAULT ''
        CONSTRAINT domain_blacklist_reason_len CHECK (length(reason) <= 500),
    created_by  uuid        REFERENCES accounts (id) ON DELETE SET NULL,
    created_at  timestamptz NOT NULL DEFAULT now()
);

CREATE UNIQUE INDEX domain_blacklist_key ON domain_blacklist (name, match);
