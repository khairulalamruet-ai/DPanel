DROP TRIGGER IF EXISTS dns_zones_tenant_of_domain ON dns_zones;
DROP FUNCTION IF EXISTS dns_zones_tenant_of_domain();
-- DNS-only zones cannot exist without the column; they go (the server forgets them).
DELETE FROM dns_zones WHERE domain_id IS NULL;
ALTER TABLE dns_zones ALTER COLUMN domain_id SET NOT NULL;
DROP INDEX IF EXISTS dns_zones_tenant_idx;
ALTER TABLE dns_zones DROP COLUMN IF EXISTS tenant_id;
