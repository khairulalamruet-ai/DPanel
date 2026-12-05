-- T21.01: DNS-only zones. An administrator can make a zone for a name that is not a domain
-- of the panel: no site, no mail, no certificate, only DNS. Such a zone has no domain and
-- belongs to a hosting account directly; every zone now names its account, so what works
-- on an account's zones (backups, moves, address changes) finds both kinds.
ALTER TABLE dns_zones ADD COLUMN tenant_id uuid REFERENCES tenants (id) ON DELETE CASCADE;
UPDATE dns_zones z SET tenant_id = d.tenant_id FROM domains d WHERE d.id = z.domain_id;
ALTER TABLE dns_zones ALTER COLUMN tenant_id SET NOT NULL;
ALTER TABLE dns_zones ALTER COLUMN domain_id DROP NOT NULL;
CREATE INDEX dns_zones_tenant_idx ON dns_zones (tenant_id);

-- The zone of a domain belongs to the domain's account, whatever the writer said.
CREATE FUNCTION dns_zones_tenant_of_domain() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF NEW.domain_id IS NOT NULL THEN
        SELECT d.tenant_id INTO NEW.tenant_id FROM domains d WHERE d.id = NEW.domain_id;
    END IF;
    RETURN NEW;
END
$$;
CREATE TRIGGER dns_zones_tenant_of_domain
    BEFORE INSERT OR UPDATE OF domain_id, tenant_id ON dns_zones
    FOR EACH ROW EXECUTE FUNCTION dns_zones_tenant_of_domain();
