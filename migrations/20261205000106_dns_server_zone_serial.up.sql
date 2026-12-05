-- T21.07: the SOA serial each DNS server reported right after the panel last pushed a zone
-- there; a different serial later means the zone was changed on that server.
ALTER TABLE dns_server_zones ADD COLUMN serial bigint;
