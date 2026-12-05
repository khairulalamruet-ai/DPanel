-- T21.06: more DNS servers. The panel pushes every zone to each enabled one
-- through its PowerDNS API (no AXFR/NOTIFY); all are equal, the role is only shown.

-- The cluster's switch: off, zones go only to the DNS server of the settings.
CREATE TABLE dns_cluster (
    singleton  boolean     PRIMARY KEY DEFAULT true
        CONSTRAINT dns_cluster_one_row CHECK (singleton),
    enabled    boolean     NOT NULL DEFAULT false,
    updated_at timestamptz NOT NULL DEFAULT now()
);
INSERT INTO dns_cluster (singleton, enabled) VALUES (true, false);

CREATE TABLE dns_servers (
    id              uuid        PRIMARY KEY DEFAULT uuidv7(),
    name            text        NOT NULL
        CONSTRAINT dns_servers_name_len CHECK (length(name) BETWEEN 1 AND 100),
    -- The name server's own name (ns2.example.net), shown only.
    hostname        text
        CONSTRAINT dns_servers_hostname_len CHECK (length(hostname) BETWEEN 1 AND 253),
    api_url         text        NOT NULL
        CONSTRAINT dns_servers_api_url CHECK (api_url ~ '^https?://[^/?#@\s]+$' AND length(api_url) <= 300),
    server_id       text        NOT NULL DEFAULT 'localhost'
        CONSTRAINT dns_servers_server_id CHECK (server_id ~ '^[A-Za-z0-9._-]{1,64}$'),
    -- The API key, sealed with the master key (context dns_server:<id>).
    api_key_enc     bytea       NOT NULL,
    role            text        NOT NULL DEFAULT 'secondary'
        CONSTRAINT dns_servers_role CHECK (role IN ('primary', 'secondary')),
    enabled         boolean     NOT NULL DEFAULT true,
    -- Why it is off: an administrator, or too many failures in a row.
    disabled_reason text
        CONSTRAINT dns_servers_disabled_reason CHECK (disabled_reason IN ('admin', 'failures')),
    -- Failures in a row that turn it off; NULL: never.
    failure_limit   integer     DEFAULT 10
        CONSTRAINT dns_servers_failure_limit CHECK (failure_limit BETWEEN 1 AND 10000),
    failures        integer     NOT NULL DEFAULT 0,
    -- The last health check: NULL before the first.
    healthy         boolean,
    version         text
        CONSTRAINT dns_servers_version_len CHECK (length(version) <= 200),
    latency_ms      integer,
    last_error      text
        CONSTRAINT dns_servers_last_error_len CHECK (length(last_error) <= 1000),
    checked_at      timestamptz,
    created_at      timestamptz NOT NULL DEFAULT now(),
    updated_at      timestamptz NOT NULL DEFAULT now()
);
CREATE UNIQUE INDEX dns_servers_name_key ON dns_servers (lower(name));
CREATE UNIQUE INDEX dns_servers_api_key ON dns_servers (api_url, server_id);
CREATE TRIGGER dns_servers_set_updated_at
    BEFORE UPDATE ON dns_servers
    FOR EACH ROW EXECUTE FUNCTION set_updated_at();

-- What each server has of each zone.
CREATE TABLE dns_server_zones (
    server_id      uuid        NOT NULL REFERENCES dns_servers (id) ON DELETE CASCADE,
    zone_id        uuid        NOT NULL REFERENCES dns_zones (id) ON DELETE CASCADE,
    -- The zone's revision the server has (NULL: never pushed there).
    revision       bigint,
    -- The name servers it was pushed with.
    ns_digest      text,
    status         text        NOT NULL DEFAULT 'pending'
        CONSTRAINT dns_server_zones_status CHECK (status IN ('pending', 'active', 'error')),
    -- The revision the last failed push was for.
    tried_revision bigint,
    last_error     text
        CONSTRAINT dns_server_zones_last_error_len CHECK (length(last_error) <= 1000),
    changed_at     timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (server_id, zone_id)
);
CREATE INDEX dns_server_zones_zone_idx ON dns_server_zones (zone_id);

-- Zones deleted in the panel, to remove from each server.
CREATE TABLE dns_server_removals (
    server_id uuid        NOT NULL REFERENCES dns_servers (id) ON DELETE CASCADE,
    name      text        NOT NULL,
    queued_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (server_id, name)
);

CREATE FUNCTION dns_zones_queue_server_removal() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO dns_server_removals (server_id, name)
    SELECT s.id, OLD.name FROM dns_servers s
    ON CONFLICT DO NOTHING;
    RETURN OLD;
END
$$;
CREATE TRIGGER dns_zones_queue_server_removal
    AFTER DELETE ON dns_zones
    FOR EACH ROW EXECUTE FUNCTION dns_zones_queue_server_removal();

-- A zone's revision goes up whenever its records or its DNSSEC keys change, so each
-- server's copy can be told apart from the latest.
ALTER TABLE dns_zones ADD COLUMN revision bigint NOT NULL DEFAULT 1;

CREATE FUNCTION dns_zones_bump_revision() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF TG_OP = 'DELETE' THEN
        UPDATE dns_zones SET revision = revision + 1
        WHERE id IN (SELECT DISTINCT zone_id FROM old_rows);
    ELSE
        UPDATE dns_zones SET revision = revision + 1
        WHERE id IN (SELECT DISTINCT zone_id FROM new_rows);
    END IF;
    RETURN NULL;
END
$$;
CREATE TRIGGER dns_records_bump_revision_insert
    AFTER INSERT ON dns_records REFERENCING NEW TABLE AS new_rows
    FOR EACH STATEMENT EXECUTE FUNCTION dns_zones_bump_revision();
CREATE TRIGGER dns_records_bump_revision_update
    AFTER UPDATE ON dns_records REFERENCING NEW TABLE AS new_rows
    FOR EACH STATEMENT EXECUTE FUNCTION dns_zones_bump_revision();
CREATE TRIGGER dns_records_bump_revision_delete
    AFTER DELETE ON dns_records REFERENCING OLD TABLE AS old_rows
    FOR EACH STATEMENT EXECUTE FUNCTION dns_zones_bump_revision();
CREATE TRIGGER dns_keys_bump_revision_insert
    AFTER INSERT ON dns_keys REFERENCING NEW TABLE AS new_rows
    FOR EACH STATEMENT EXECUTE FUNCTION dns_zones_bump_revision();
CREATE TRIGGER dns_keys_bump_revision_update
    AFTER UPDATE ON dns_keys REFERENCING NEW TABLE AS new_rows
    FOR EACH STATEMENT EXECUTE FUNCTION dns_zones_bump_revision();
CREATE TRIGGER dns_keys_bump_revision_delete
    AFTER DELETE ON dns_keys REFERENCING OLD TABLE AS old_rows
    FOR EACH STATEMENT EXECUTE FUNCTION dns_zones_bump_revision();
