-- T20.01: the IP list. One row per address a node has: found on its network interfaces by the
-- agent (`report_addresses`, origin `detected`) or entered by an administrator (`manual`).
-- Each node has at most one main address per family: the one domains get when nothing else is
-- chosen for them. A `locked` address is never handed out by itself; a `dedicated` one goes to
-- one account at most (T20.04). An address the node stops reporting is kept; `last_seen_at`
-- says when it was last there.
CREATE TABLE node_ips (
    id           uuid        PRIMARY KEY DEFAULT uuidv7(),
    node_id      uuid        NOT NULL REFERENCES nodes (id) ON DELETE CASCADE,
    address      inet        NOT NULL
        CONSTRAINT node_ips_address_host CHECK (masklen(address) = CASE WHEN family(address) = 4 THEN 32 ELSE 128 END),
    prefix       smallint    NOT NULL
        CONSTRAINT node_ips_prefix CHECK (prefix BETWEEN 1 AND CASE WHEN family(address) = 4 THEN 32 ELSE 128 END),
    interface    text
        CONSTRAINT node_ips_interface CHECK (interface IS NULL OR interface ~ '^[A-Za-z0-9_.:@-]{1,15}$'),
    kind         text        NOT NULL DEFAULT 'shared'
        CONSTRAINT node_ips_kind CHECK (kind IN ('shared', 'dedicated')),
    is_main      boolean     NOT NULL DEFAULT false,
    locked       boolean     NOT NULL DEFAULT false,
    enabled      boolean     NOT NULL DEFAULT true,
    note         text        NOT NULL DEFAULT ''
        CONSTRAINT node_ips_note_len CHECK (length(note) <= 500),
    origin       text        NOT NULL
        CONSTRAINT node_ips_origin CHECK (origin IN ('detected', 'manual')),
    last_seen_at timestamptz,
    created_at   timestamptz NOT NULL DEFAULT now(),
    updated_at   timestamptz NOT NULL DEFAULT now(),
    CONSTRAINT node_ips_node_address_key UNIQUE (node_id, address),
    -- The main address is in use by definition: it cannot be switched off or kept back.
    CONSTRAINT node_ips_main_usable CHECK (NOT is_main OR (enabled AND kind = 'shared'))
);

CREATE UNIQUE INDEX node_ips_one_main_idx ON node_ips (node_id, family(address)) WHERE is_main;
CREATE INDEX node_ips_address_idx ON node_ips (address);

CREATE TRIGGER node_ips_set_updated_at
    BEFORE UPDATE ON node_ips
    FOR EACH ROW EXECUTE FUNCTION set_updated_at();

-- The address a node connected from becomes its main address, unless it is one the node
-- cannot be reached on from outside (the control plane on the same machine).
INSERT INTO node_ips (node_id, address, prefix, is_main, origin)
SELECT id,
       host(public_ip)::inet,
       CASE WHEN family(public_ip) = 4 THEN 32 ELSE 128 END,
       true,
       'manual'
FROM nodes
WHERE public_ip IS NOT NULL
  AND status <> 'revoked'
  AND NOT (public_ip << '127.0.0.0/8'::inet OR public_ip = '::1'::inet
           OR public_ip << '169.254.0.0/16'::inet OR public_ip << 'fe80::/10'::inet);
