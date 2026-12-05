-- T21.08: the DNSSEC keys of zones.
--
-- The DNS server makes a key and signs with it; the panel keeps a copy of each key, its
-- private part sealed with the master key (associated data: `dns_key:<zone id>:<dnskey>`), so
-- the same key can be put on another server of a cluster or on a server that lost the zone.
-- `dnskey` (the DNSKEY record's data) is the key's identity on every server.
CREATE TABLE dns_keys (
    id               uuid        PRIMARY KEY DEFAULT uuidv7(),
    zone_id          uuid        NOT NULL REFERENCES dns_zones (id) ON DELETE CASCADE,
    key_type         text        NOT NULL
        CONSTRAINT dns_keys_type CHECK (key_type IN ('ksk', 'zsk', 'csk')),
    algorithm        text        NOT NULL
        CONSTRAINT dns_keys_algorithm CHECK (
            algorithm IN ('RSASHA256', 'RSASHA512', 'ECDSAP256SHA256', 'ECDSAP384SHA384')),
    active           boolean     NOT NULL,
    key_tag          integer     NOT NULL
        CONSTRAINT dns_keys_key_tag CHECK (key_tag BETWEEN 0 AND 65535),
    dnskey           text        NOT NULL
        CONSTRAINT dns_keys_dnskey_len CHECK (length(dnskey) <= 2000),
    ds               text[]      NOT NULL DEFAULT '{}',
    private_key_enc  bytea       NOT NULL,
    created_at       timestamptz NOT NULL DEFAULT now()
);

CREATE UNIQUE INDEX dns_keys_zone_dnskey_key ON dns_keys (zone_id, dnskey);
