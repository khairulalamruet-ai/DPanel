-- T20.02: the address a domain is served on, per family (T20.04 hands them out). NULL: the main
-- address of its node. An address a domain uses cannot be removed.
ALTER TABLE domains
    ADD COLUMN ipv4_id uuid REFERENCES node_ips (id) ON DELETE RESTRICT,
    ADD COLUMN ipv6_id uuid REFERENCES node_ips (id) ON DELETE RESTRICT;

CREATE INDEX domains_ipv4_idx ON domains (ipv4_id) WHERE ipv4_id IS NOT NULL;
CREATE INDEX domains_ipv6_idx ON domains (ipv6_id) WHERE ipv6_id IS NOT NULL;
